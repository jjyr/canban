use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use canban_exec::{CommandRunner, CommandSpec, HERDR_TERMINAL_SCOPE_ENV_KEYS};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::AsyncReadExt,
    process::{Child, ChildStdin, ChildStdout},
    sync::Mutex,
    task::JoinHandle,
};

use crate::{
    codex_app_server::CodexAppServerSession,
    normalize::{AgentRunControlAction, ChildTranscriptPage},
    pi_rpc::PiRpcSession,
    protocol::{
        AcpEvent, AcpInitializeParams, AcpInitializeResult, AcpJsonRpcId, AcpMcpServerConfig,
        AcpMcpServerEnv, AcpPermissionResponse, AcpSessionCancelParams, AcpSessionLoadParams,
        AcpSessionLoadResult, AcpSessionNewParams, AcpSessionNewResult, AcpSessionPromptParams,
        AcpSessionPromptResult, AcpSessionSetModeParams, AcpSessionSetModelParams,
    },
    stdio::AcpStdioClient,
    transport::{AgentTransport, BoxFuture, StructuredSession},
};

/// Environment variables stripped from every ACP agent subprocess environment so untrusted
/// agent shell commands cannot discover `app.sock` or steal scoped MCP credentials.
pub const STRIPPED_ACP_ENV_KEYS: [&str; 5] = [
    "CANBAN_HOME",
    "CANBAN_ENDPOINT",
    "CANBAN_CLI",
    "CANBAN_MCP_TOKEN",
    "CANBAN_MCP_ENDPOINT",
];

const STDERR_DRAIN_CHUNK: usize = 2048;

/// Supported Phase 1 ACP agent backends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpBackendKind {
    Agy,
    Codex,
    Pi,
}

impl AcpBackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Agy => "agy",
            Self::Codex => "codex",
            Self::Pi => "pi",
        }
    }

    pub fn default_program(self) -> &'static str {
        match self {
            Self::Agy => "agy",
            Self::Codex => "codex",
            Self::Pi => "pi",
        }
    }

    pub fn default_args(self) -> &'static [&'static str] {
        match self {
            Self::Agy => &["acp", "--stdio"],
            Self::Codex => &["app-server"],
            Self::Pi => &["--mode", "rpc"],
        }
    }

    /// Returns `true` when this backend supports `_meta.antigravity.systemPrompt.append`.
    pub fn supports_system_prompt_meta(self) -> bool {
        matches!(self, Self::Agy)
    }

    /// Ordered workspace-relative directories where this ACP backend discovers
    /// project-scoped skills (`<dir>/<skill>/SKILL.md`), highest priority first.
    pub fn project_skill_dirs(self) -> &'static [&'static str] {
        <Self as crate::skills::AcpSkillDiscovery>::project_skill_dirs(&self)
    }

    /// Builds the optional `_meta` payload for ACP `session/new` and `session/load`.
    pub fn build_session_meta(self, system_prompt_append: Option<&str>) -> Option<Value> {
        let prompt = system_prompt_append?.trim();
        if prompt.is_empty() || !self.supports_system_prompt_meta() {
            return None;
        }
        Some(json!({
            "antigravity": {
                "systemPrompt": {
                    "append": prompt,
                }
            }
        }))
    }
}

/// Configuration for injecting the built-in `canban mcp` stdio bridge into ACP `mcpServers`.
///
/// `CANBAN_MCP_TOKEN` and `CANBAN_MCP_ENDPOINT` are placed ONLY inside `mcpServers[].env`,
/// never in the ACP agent subprocess environment.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpBridgeConfig {
    pub canban_bin: String,
    pub mcp_token: String,
    pub mcp_endpoint: String,
    pub server_name: String,
}

impl std::fmt::Debug for McpBridgeConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpBridgeConfig")
            .field("canban_bin", &self.canban_bin)
            .field("mcp_token", &"[REDACTED]")
            .field("mcp_endpoint", &self.mcp_endpoint)
            .field("server_name", &self.server_name)
            .finish()
    }
}

impl McpBridgeConfig {
    pub fn new(
        canban_bin: impl Into<String>,
        mcp_token: impl Into<String>,
        mcp_endpoint: impl Into<String>,
    ) -> Self {
        Self {
            canban_bin: canban_bin.into(),
            mcp_token: mcp_token.into(),
            mcp_endpoint: mcp_endpoint.into(),
            server_name: "canban".to_owned(),
        }
    }

    pub fn to_acp_mcp_server(&self) -> AcpMcpServerConfig {
        AcpMcpServerConfig {
            name: self.server_name.clone(),
            command: self.canban_bin.clone(),
            args: vec!["mcp".to_owned()],
            env: vec![
                AcpMcpServerEnv {
                    name: "CANBAN_MCP_TOKEN".to_owned(),
                    value: self.mcp_token.clone(),
                },
                AcpMcpServerEnv {
                    name: "CANBAN_MCP_ENDPOINT".to_owned(),
                    value: self.mcp_endpoint.clone(),
                },
            ],
        }
    }
}

/// Launch specification for an ACP agent session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpLaunchConfig {
    pub backend: AcpBackendKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program_override: Option<String>,
    /// Arguments emitted BEFORE `backend.default_args()` (e.g. `agy --settings '{...}' acp --stdio`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pre_args: Vec<String>,
    #[serde(default)]
    pub extra_args: Vec<String>,
    pub cwd: PathBuf,
    #[serde(default)]
    pub extra_env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_bridge: Option<McpBridgeConfig>,
    #[serde(default)]
    pub extra_mcp_servers: Vec<AcpMcpServerConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt_append: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
}

impl AcpLaunchConfig {
    pub fn new(backend: AcpBackendKind, cwd: impl Into<PathBuf>) -> Self {
        Self {
            backend,
            program_override: None,
            pre_args: Vec::new(),
            extra_args: Vec::new(),
            cwd: cwd.into(),
            extra_env: BTreeMap::new(),
            mcp_bridge: None,
            extra_mcp_servers: Vec::new(),
            system_prompt_append: None,
            model: None,
            mode: None,
            reasoning_effort: None,
        }
    }

    pub fn program(&self) -> &str {
        self.program_override
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| self.backend.default_program())
    }

    /// Returns `true` when this launch targets OpenAI's native `codex app-server` protocol
    /// rather than standard ACP stdio (e.g. an explicit `codex-acp` override).
    pub fn uses_codex_app_server(&self) -> bool {
        if self.backend != AcpBackendKind::Codex {
            return false;
        }
        let stem = Path::new(self.program())
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        !stem.eq_ignore_ascii_case("codex-acp")
    }

    /// Returns `true` when this launch targets Pi's native `pi --mode rpc` JSONL protocol
    /// rather than the external `pi-acp` ACP stdio adapter.
    pub fn uses_pi_rpc(&self) -> bool {
        if self.backend != AcpBackendKind::Pi {
            return false;
        }
        let stem = Path::new(self.program())
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        !stem.eq_ignore_ascii_case("pi-acp")
    }

    /// Builds the sanitized [`CommandSpec`] for spawning the ACP backend subprocess.
    ///
    /// Guarantees that `CANBAN_HOME`, `CANBAN_ENDPOINT`, `CANBAN_CLI`, `CANBAN_MCP_TOKEN`,
    /// `CANBAN_MCP_ENDPOINT`, and Herdr terminal scope keys are stripped from the subprocess env.
    pub fn to_command_spec(&self) -> CommandSpec {
        let default_args: &[&str] = if (self.backend == AcpBackendKind::Codex
            && !self.uses_codex_app_server())
            || (self.backend == AcpBackendKind::Pi && !self.uses_pi_rpc())
        {
            &[]
        } else {
            self.backend.default_args()
        };
        let mut spec = CommandSpec::new(self.program())
            .args(self.pre_args.iter().cloned())
            .args(default_args.iter().copied())
            .args(self.extra_args.iter().cloned())
            .cwd(self.cwd.clone());

        for key in STRIPPED_ACP_ENV_KEYS
            .iter()
            .chain(HERDR_TERMINAL_SCOPE_ENV_KEYS.iter())
        {
            spec = spec.env_remove(*key);
        }

        for (key, value) in &self.extra_env {
            if is_stripped_acp_env_key(key) {
                continue;
            }
            spec = spec.env(key.clone(), value.clone());
        }

        spec
    }

    /// Builds the `mcpServers` list passed to ACP `session/new` and `session/load`.
    pub fn mcp_servers(&self) -> Vec<AcpMcpServerConfig> {
        let mut servers = Vec::with_capacity(
            self.extra_mcp_servers.len() + usize::from(self.mcp_bridge.is_some()),
        );
        if let Some(bridge) = &self.mcp_bridge {
            servers.push(bridge.to_acp_mcp_server());
        }
        servers.extend(self.extra_mcp_servers.iter().cloned());
        servers
    }

    /// Builds `session/new` parameters including `mcpServers` and backend-appropriate `_meta`.
    pub fn session_new_params(&self) -> AcpSessionNewParams {
        AcpSessionNewParams {
            cwd: self.cwd.to_string_lossy().into_owned(),
            mcp_servers: self.mcp_servers(),
            meta: self
                .backend
                .build_session_meta(self.system_prompt_append.as_deref()),
        }
    }

    /// Builds `session/load` parameters including `mcpServers` and backend-appropriate `_meta`.
    pub fn session_load_params(&self, session_id: impl Into<String>) -> AcpSessionLoadParams {
        AcpSessionLoadParams {
            session_id: session_id.into(),
            cwd: self.cwd.to_string_lossy().into_owned(),
            mcp_servers: self.mcp_servers(),
            meta: self
                .backend
                .build_session_meta(self.system_prompt_append.as_deref()),
        }
    }
}

fn is_stripped_acp_env_key(key: &str) -> bool {
    STRIPPED_ACP_ENV_KEYS.contains(&key) || HERDR_TERMINAL_SCOPE_ENV_KEYS.contains(&key)
}

#[derive(Debug)]
enum SpawnedClient {
    Acp(AcpStdioClient<ChildStdout, ChildStdin>),
    CodexAppServer(CodexAppServerSession<ChildStdout, ChildStdin>),
    PiRpc(PiRpcSession<ChildStdout, ChildStdin>),
}

/// Live ACP session backed by a spawned child process and either [`AcpStdioClient`] or
/// [`CodexAppServerSession`].
pub struct SpawnedAcpSession {
    client: SpawnedClient,
    child: Mutex<Child>,
    stderr_task: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for SpawnedAcpSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpawnedAcpSession")
            .field("client", &self.client)
            .finish_non_exhaustive()
    }
}

impl Drop for SpawnedAcpSession {
    fn drop(&mut self) {
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
    }
}

impl SpawnedAcpSession {
    pub fn client(&self) -> Option<&AcpStdioClient<ChildStdout, ChildStdin>> {
        match &self.client {
            SpawnedClient::Acp(c) => Some(c),
            SpawnedClient::CodexAppServer(_) | SpawnedClient::PiRpc(_) => None,
        }
    }

    /// Terminates the underlying ACP child process.
    pub async fn kill(&self) -> Result<()> {
        let mut child = self.child.lock().await;
        child
            .kill()
            .await
            .context("failed to kill ACP child process")
    }
}

impl StructuredSession for SpawnedAcpSession {
    fn initialize(
        &self,
        params: AcpInitializeParams,
    ) -> BoxFuture<'_, Result<AcpInitializeResult>> {
        match &self.client {
            SpawnedClient::Acp(c) => Box::pin(c.initialize(params)),
            SpawnedClient::CodexAppServer(c) => Box::pin(c.initialize(params)),
            SpawnedClient::PiRpc(c) => Box::pin(c.initialize(params)),
        }
    }

    fn session_new(
        &self,
        params: AcpSessionNewParams,
    ) -> BoxFuture<'_, Result<AcpSessionNewResult>> {
        match &self.client {
            SpawnedClient::Acp(c) => Box::pin(c.session_new(params)),
            SpawnedClient::CodexAppServer(c) => Box::pin(c.session_new(params)),
            SpawnedClient::PiRpc(c) => Box::pin(c.session_new(params)),
        }
    }

    fn session_load(
        &self,
        params: AcpSessionLoadParams,
    ) -> BoxFuture<'_, Result<AcpSessionLoadResult>> {
        match &self.client {
            SpawnedClient::Acp(c) => Box::pin(c.session_load(params)),
            SpawnedClient::CodexAppServer(c) => Box::pin(c.session_load(params)),
            SpawnedClient::PiRpc(c) => Box::pin(c.session_load(params)),
        }
    }

    fn session_prompt(
        &self,
        params: AcpSessionPromptParams,
    ) -> BoxFuture<'_, Result<AcpSessionPromptResult>> {
        match &self.client {
            SpawnedClient::Acp(c) => Box::pin(c.session_prompt(params)),
            SpawnedClient::CodexAppServer(c) => Box::pin(c.session_prompt(params)),
            SpawnedClient::PiRpc(c) => Box::pin(c.session_prompt(params)),
        }
    }

    fn session_cancel(&self, params: AcpSessionCancelParams) -> BoxFuture<'_, Result<()>> {
        match &self.client {
            SpawnedClient::Acp(c) => Box::pin(c.session_cancel(params)),
            SpawnedClient::CodexAppServer(c) => Box::pin(c.session_cancel(params)),
            SpawnedClient::PiRpc(c) => Box::pin(c.session_cancel(params)),
        }
    }

    fn supports_native_steer(&self) -> bool {
        match &self.client {
            SpawnedClient::Acp(c) => c.supports_native_steer(),
            SpawnedClient::CodexAppServer(c) => c.supports_native_steer(),
            SpawnedClient::PiRpc(c) => c.supports_native_steer(),
        }
    }

    fn session_steer(
        &self,
        params: crate::protocol::AcpSessionSteerParams,
    ) -> BoxFuture<'_, Result<crate::protocol::AcpSessionSteerResult>> {
        match &self.client {
            SpawnedClient::Acp(c) => Box::pin(c.session_steer(params)),
            SpawnedClient::CodexAppServer(c) => Box::pin(c.session_steer(params)),
            SpawnedClient::PiRpc(c) => Box::pin(c.session_steer(params)),
        }
    }

    fn session_set_model(&self, params: AcpSessionSetModelParams) -> BoxFuture<'_, Result<()>> {
        match &self.client {
            SpawnedClient::Acp(c) => Box::pin(c.session_set_model(params)),
            SpawnedClient::CodexAppServer(c) => Box::pin(c.session_set_model(params)),
            SpawnedClient::PiRpc(c) => Box::pin(c.session_set_model(params)),
        }
    }

    fn session_set_mode(&self, params: AcpSessionSetModeParams) -> BoxFuture<'_, Result<()>> {
        match &self.client {
            SpawnedClient::Acp(c) => Box::pin(c.session_set_mode(params)),
            SpawnedClient::CodexAppServer(c) => Box::pin(c.session_set_mode(params)),
            SpawnedClient::PiRpc(c) => Box::pin(c.session_set_mode(params)),
        }
    }

    fn set_reasoning_effort(&self, effort: Option<String>) -> BoxFuture<'_, Result<()>> {
        match &self.client {
            SpawnedClient::Acp(c) => Box::pin(c.set_reasoning_effort(effort)),
            SpawnedClient::CodexAppServer(c) => Box::pin(c.set_reasoning_effort(effort)),
            SpawnedClient::PiRpc(c) => Box::pin(c.set_reasoning_effort(effort)),
        }
    }

    fn respond_permission(
        &self,
        request_id: AcpJsonRpcId,
        response: AcpPermissionResponse,
    ) -> BoxFuture<'_, Result<()>> {
        match &self.client {
            SpawnedClient::Acp(c) => Box::pin(c.respond_permission(request_id, response)),
            SpawnedClient::CodexAppServer(c) => {
                Box::pin(c.respond_permission(request_id, response))
            }
            SpawnedClient::PiRpc(c) => Box::pin(c.respond_permission(request_id, response)),
        }
    }

    fn next_event(&self) -> BoxFuture<'_, Option<AcpEvent>> {
        match &self.client {
            SpawnedClient::Acp(c) => Box::pin(c.next_event()),
            SpawnedClient::CodexAppServer(c) => Box::pin(c.next_event()),
            SpawnedClient::PiRpc(c) => Box::pin(c.next_event()),
        }
    }

    fn try_next_event(&self) -> Option<AcpEvent> {
        match &self.client {
            SpawnedClient::Acp(c) => c.try_next_event(),
            SpawnedClient::CodexAppServer(c) => c.try_next_event(),
            SpawnedClient::PiRpc(c) => c.try_next_event(),
        }
    }

    fn fetch_child_transcript(
        &self,
        child_session_id: &str,
        cursor: Option<&str>,
        limit: usize,
    ) -> BoxFuture<'_, Result<ChildTranscriptPage>> {
        let child_session_id = child_session_id.to_owned();
        let cursor = cursor.map(str::to_owned);
        Box::pin(async move {
            match &self.client {
                SpawnedClient::Acp(c) => {
                    StructuredSession::fetch_child_transcript(
                        c,
                        &child_session_id,
                        cursor.as_deref(),
                        limit,
                    )
                    .await
                }
                SpawnedClient::CodexAppServer(c) => {
                    StructuredSession::fetch_child_transcript(
                        c,
                        &child_session_id,
                        cursor.as_deref(),
                        limit,
                    )
                    .await
                }
                SpawnedClient::PiRpc(c) => {
                    StructuredSession::fetch_child_transcript(
                        c,
                        &child_session_id,
                        cursor.as_deref(),
                        limit,
                    )
                    .await
                }
            }
        })
    }

    fn control_child(
        &self,
        child_session_id: &str,
        action: AgentRunControlAction,
    ) -> BoxFuture<'_, Result<Value>> {
        self.control_child_with_meta(child_session_id, action, None)
    }

    fn control_child_with_meta(
        &self,
        child_session_id: &str,
        action: AgentRunControlAction,
        meta: Option<serde_json::Value>,
    ) -> BoxFuture<'_, Result<Value>> {
        let child_session_id = child_session_id.to_owned();
        Box::pin(async move {
            match &self.client {
                SpawnedClient::Acp(c) => {
                    StructuredSession::control_child_with_meta(c, &child_session_id, action, meta)
                        .await
                }
                SpawnedClient::CodexAppServer(c) => {
                    StructuredSession::control_child_with_meta(c, &child_session_id, action, meta)
                        .await
                }
                SpawnedClient::PiRpc(c) => {
                    StructuredSession::control_child_with_meta(c, &child_session_id, action, meta)
                        .await
                }
            }
        })
    }

    fn kill(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move { SpawnedAcpSession::kill(self).await })
    }
}

/// Process-based [`AgentTransport`] that resolves and launches ACP backends strictly via
/// `canban-exec` (`CommandRunner` + `canban_exec::command_with_env`).
#[derive(Clone)]
pub struct AcpProcessTransport {
    runner: Arc<dyn CommandRunner>,
}

impl std::fmt::Debug for AcpProcessTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpProcessTransport")
            .field("is_system", &self.runner.is_system())
            .finish()
    }
}

impl AcpProcessTransport {
    pub fn new(runner: Arc<dyn CommandRunner>) -> Self {
        Self { runner }
    }

    /// Spawns the configured ACP backend subprocess and attaches an [`AcpStdioClient`].
    pub fn spawn(&self, config: &AcpLaunchConfig) -> Result<SpawnedAcpSession> {
        let spec = config.to_command_spec();
        if !self.runner.is_system() {
            bail!(
                "cannot spawn OS ACP subprocess '{}' with non-system CommandRunner; \
                 connect AcpStdioClient over duplex streams in simulation",
                spec.program
            );
        }

        let resolved = self
            .runner
            .find_executable_with_env(&spec.program, &spec.env_set)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| spec.program.clone());

        let mut std_cmd = canban_exec::command_with_env(&resolved, &spec.env_set);
        std_cmd.args(&spec.args);
        if let Some(cwd) = &spec.cwd {
            std_cmd.current_dir(cwd);
        }
        for key in &spec.env_remove {
            std_cmd.env_remove(key);
        }
        canban_exec::strip_herdr_terminal_scope_env(&mut std_cmd);
        std_cmd.envs(&spec.env_set);

        let mut tokio_cmd = tokio::process::Command::from(std_cmd);
        tokio_cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = tokio_cmd
            .spawn()
            .with_context(|| format!("failed to spawn ACP backend '{}'", spec.program))?;

        let stdin = child
            .stdin
            .take()
            .context("spawned ACP child missing piped stdin")?;
        let stdout = child
            .stdout
            .take()
            .context("spawned ACP child missing piped stdout")?;
        let stderr = child.stderr.take();

        let stderr_task = stderr.map(|mut err_pipe| {
            tokio::spawn(async move {
                let mut buf = [0u8; STDERR_DRAIN_CHUNK];
                while let Ok(n) = err_pipe.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                }
            })
        });

        let client = if config.uses_codex_app_server() {
            SpawnedClient::CodexAppServer(CodexAppServerSession::new(stdout, stdin))
        } else if config.uses_pi_rpc() {
            SpawnedClient::PiRpc(PiRpcSession::new(stdout, stdin))
        } else {
            SpawnedClient::Acp(AcpStdioClient::new_for_backend(
                stdout,
                stdin,
                config.backend,
            ))
        };
        Ok(SpawnedAcpSession {
            client,
            child: Mutex::new(child),
            stderr_task,
        })
    }
}

impl AgentTransport for AcpProcessTransport {
    fn backend_name(&self) -> &str {
        "acp-stdio"
    }

    fn connect(
        &self,
        config: &AcpLaunchConfig,
    ) -> BoxFuture<'_, Result<Arc<dyn StructuredSession>>> {
        let config = config.clone();
        Box::pin(async move {
            let session = self.spawn(&config)?;
            Ok(Arc::new(session) as Arc<dyn StructuredSession>)
        })
    }
}
