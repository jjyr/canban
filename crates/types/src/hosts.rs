use super::*;

pub const DEFAULT_DAEMON_PORT: u16 = 7680;

/// Human-readable display label for the local machine (`"This Mac"` on macOS,
/// `"This Linux"` on Linux).
#[cfg(target_os = "macos")]
pub const LOCAL_HOST_NAME: &str = "This Mac";

#[cfg(not(target_os = "macos"))]
pub const LOCAL_HOST_NAME: &str = "This Linux";

fn default_daemon_port() -> u16 {
    DEFAULT_DAEMON_PORT
}

fn default_enabled() -> bool {
    true
}

fn default_trust_tailscale_self() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ServerListenConfig {
    #[serde(default)]
    pub tailscale: bool,
    #[serde(default = "default_daemon_port")]
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listen: Option<String>,
    #[serde(default = "default_trust_tailscale_self")]
    pub trust_tailscale_self: bool,
}

impl Default for ServerListenConfig {
    fn default() -> Self {
        Self {
            tailscale: false,
            port: DEFAULT_DAEMON_PORT,
            listen: None,
            trust_tailscale_self: true,
        }
    }
}

pub const PAIRING_CODE_PREFIX: &str = "pair_";

pub fn is_pairing_code(token: &str) -> bool {
    token.trim().starts_with(PAIRING_CODE_PREFIX)
}

/// Validates syntactic form of a 32-byte unpadded base64url Noise X25519 public key (43 chars).
pub fn is_valid_noise_pubkey_b64(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.len() == 43
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PairedDevice {
    pub id: String,
    pub name: String,
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<u64>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub auth_kind: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pubkey_fingerprint: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiscoveredCanbanHost {
    pub name: String,
    pub addr: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_id: Option<String>,
    #[serde(default)]
    pub os: String,
    #[serde(default)]
    pub rtt_ms: u64,
    #[serde(default)]
    pub linked_on_host: bool,
    #[serde(default)]
    pub is_tailscale: bool,
}

impl ServerListenConfig {
    pub fn tcp_enabled(&self) -> bool {
        self.tailscale || self.listen.as_deref().is_some_and(|s| !s.trim().is_empty())
    }

    pub fn trust_tailscale_self_enabled(&self) -> bool {
        self.trust_tailscale_self && self.tcp_enabled()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HostTransport {
    Local,
    Tcp {
        addr: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        server_pubkey: Option<String>,
        #[serde(default)]
        tailscale_auth: bool,
    },
    Ssh {
        target: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remote_home: Option<String>,
    },
}

impl HostTransport {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Local => "Local socket",
            Self::Tcp { .. } => "Tailscale / TCP",
            Self::Ssh { .. } => "SSH tunnel",
        }
    }

    pub fn endpoint_display(&self) -> String {
        match self {
            Self::Local => "~/.canban/app.sock".into(),
            Self::Tcp { addr, .. } => addr.clone(),
            Self::Ssh {
                target,
                remote_home: Some(h),
            } => format!("{target}:{h}"),
            Self::Ssh {
                target,
                remote_home: None,
            } => target.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedHost {
    pub id: String,
    pub name: String,
    pub transport: HostTransport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_id: Option<String>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub added_at: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostsFile {
    #[serde(default)]
    pub hosts: Vec<SavedHost>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum HostConnectionState {
    #[default]
    Connecting,
    Connected {
        #[serde(default)]
        rtt_ms: u64,
        #[serde(default)]
        api_version: u32,
        #[serde(default)]
        version: String,
        #[serde(default)]
        platform: String,
    },
    Updating {
        #[serde(default)]
        version: String,
    },
    Reconnecting {
        #[serde(default)]
        attempt: u32,
        #[serde(default)]
        error: String,
    },
    ApiMismatch {
        server_api: u32,
        app_api: u32,
        #[serde(default)]
        version: String,
    },
    AuthFailed {
        error: String,
    },
    KeyMismatch {
        #[serde(default)]
        expected_fingerprint: String,
        #[serde(default)]
        actual_fingerprint: String,
        error: String,
    },
    Offline {
        error: String,
        #[serde(default)]
        cached_at: Option<u64>,
    },
}

impl HostConnectionState {
    pub fn is_connected(&self) -> bool {
        matches!(self, Self::Connected { .. })
    }

    pub fn is_updating(&self) -> bool {
        matches!(self, Self::Updating { .. })
    }

    pub fn short_status(&self) -> String {
        match self {
            Self::Connecting => "Connecting…".into(),
            Self::Connected { rtt_ms, .. } => {
                if *rtt_ms == 0 {
                    "Connected".into()
                } else {
                    format!("Connected · {rtt_ms}ms")
                }
            }
            Self::Updating { version } => {
                let ver = version.trim();
                if ver.is_empty() {
                    "Updating daemon…".into()
                } else {
                    format!("Updating to {ver}…")
                }
            }
            Self::Reconnecting { attempt, .. } => {
                if *attempt <= 1 {
                    "Reconnecting…".into()
                } else {
                    format!("Reconnecting (#{attempt})…")
                }
            }
            Self::ApiMismatch {
                server_api,
                app_api,
                ..
            } => format!("API mismatch (v{server_api} vs App v{app_api})"),
            Self::AuthFailed { .. } => "Authentication required".into(),
            Self::KeyMismatch { .. } => "Host key changed".into(),
            Self::Offline {
                cached_at: Some(_), ..
            } => "Offline · Cached".into(),
            Self::Offline {
                cached_at: None, ..
            } => "Offline".into(),
        }
    }

    pub fn error_detail(&self) -> Option<&str> {
        match self {
            Self::Reconnecting { error, .. }
            | Self::AuthFailed { error }
            | Self::KeyMismatch { error, .. }
            | Self::Offline { error, .. }
                if !error.is_empty() =>
            {
                Some(error.as_str())
            }
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostSummary {
    pub id: String,
    pub name: String,
    pub is_local: bool,
    pub transport_label: String,
    pub endpoint_label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_pubkey_fingerprint: Option<String>,
    pub connection: HostConnectionState,
    #[serde(default)]
    pub active_agents: usize,
    #[serde(default)]
    pub max_agents: usize,
    #[serde(default)]
    pub project_count: usize,
    #[serde(default)]
    pub reconnect_count: u32,
    #[serde(default)]
    pub last_synced_at: Option<u64>,
    #[serde(default)]
    pub pending_mutations: usize,
    #[serde(default)]
    pub sync_conflicts: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_retry_at: Option<u64>,
}

impl HostSummary {
    pub fn is_connected(&self) -> bool {
        self.is_local || self.connection.is_connected()
    }

    pub fn is_updating(&self) -> bool {
        !self.is_local && self.connection.is_updating()
    }

    pub fn is_offline(&self) -> bool {
        !self.is_connected()
    }

    pub fn needs_attention(&self) -> bool {
        matches!(
            self.connection,
            HostConnectionState::ApiMismatch { .. }
                | HostConnectionState::AuthFailed { .. }
                | HostConnectionState::KeyMismatch { .. }
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TailscalePeer {
    pub hostname: String,
    pub dns_name: String,
    pub ips: Vec<String>,
    pub os: String,
    pub online: bool,
}

impl TailscalePeer {
    pub fn preferred_ip(&self) -> Option<&str> {
        self.ips
            .iter()
            .find(|ip| ip.contains('.'))
            .or_else(|| self.ips.first())
            .map(String::as_str)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SshHostEntry {
    pub alias: String,
    pub hostname: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
}

impl SshHostEntry {
    pub fn target_spec(&self) -> String {
        match &self.user {
            Some(u) if !u.is_empty() && !self.alias.contains('@') => {
                format!("{}@{}", u, self.alias)
            }
            _ => self.alias.clone(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiscoveryCatalog {
    pub tailscale_available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailscale_self_ip: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailscale_self_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tailscale_error: Option<String>,
    #[serde(default)]
    pub tailscale_peers: Vec<TailscalePeer>,
    #[serde(default)]
    pub ssh_hosts: Vec<SshHostEntry>,
}

/// Returns `true` for Tailscale CGNAT (`100.64.0.0/10`) and ULA (`fd7a:115c:a1e0::/48`) IPs.
pub fn is_tailscale_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let octets = v4.octets();
            octets[0] == 100 && (octets[1] & 0b1100_0000) == 64
        }
        std::net::IpAddr::V6(v6) => {
            let segs = v6.segments();
            segs[0] == 0xfd7a && segs[1] == 0x115c && segs[2] == 0xa1e0
        }
    }
}

/// Extracts the host/IP component from `host:port`, `[ipv6]:port`, or `canban://...` strings.
pub fn extract_daemon_host(addr: &str) -> &str {
    let trimmed = addr
        .trim()
        .strip_prefix("tcp://")
        .or_else(|| addr.trim().strip_prefix("canban://"))
        .unwrap_or(addr.trim())
        .trim_end_matches('/');
    if let Some(rest) = trimmed.strip_prefix('[')
        && let Some((host, _)) = rest.split_once(']')
    {
        return host;
    }
    if let Some((host, port_str)) = trimmed.rsplit_once(':')
        && !host.contains(':')
        && port_str.parse::<u16>().is_ok()
    {
        return host;
    }
    trimmed
}

/// Returns `true` when `addr` targets a `.ts.net` MagicDNS hostname or Tailscale IP address.
pub fn is_tailscale_addr(addr: &str) -> bool {
    let host = extract_daemon_host(addr);
    if host.eq_ignore_ascii_case("ts.net") || host.to_ascii_lowercase().ends_with(".ts.net") {
        return true;
    }
    host.parse::<std::net::IpAddr>().is_ok_and(is_tailscale_ip)
}

/// Format a copyable pairing URI (`canban://<addr>?pk=<server_pubkey>#<pairing_code>`).
pub fn format_pairing_uri(addr: &str, server_pubkey: &str, code: &str) -> String {
    let norm = normalize_daemon_addr(addr);
    let pk = server_pubkey.trim();
    if pk.is_empty() {
        format!("canban://{norm}#{}", code.trim())
    } else {
        format!("canban://{norm}?pk={pk}#{}", code.trim())
    }
}

/// Parse `canban://host:port?pk=<server_pubkey>#<pairing_code>`, `tcp://...`, or `host:port?pk=...#code`.
/// If `:port` is omitted, defaults to `DEFAULT_DAEMON_PORT`.
/// Non-Tailscale endpoints MUST include a valid `?pk=<server_pubkey>` query parameter.
pub fn parse_pairing_uri(raw: &str) -> Option<(String, Option<String>, String)> {
    let trimmed = raw.trim();
    let (before_frag, code_part) = trimmed.split_once('#')?;
    let code = code_part.trim();
    if !is_pairing_code(code) || code.len() < PAIRING_CODE_PREFIX.len() + 16 {
        return None;
    }
    let without_scheme = before_frag
        .strip_prefix("canban://")
        .or_else(|| before_frag.strip_prefix("tcp://"))
        .unwrap_or(before_frag);
    let (host_part, query_opt) = match without_scheme.split_once('?') {
        Some((h, q)) => (h.trim().trim_end_matches('/'), Some(q)),
        None => (without_scheme.trim().trim_end_matches('/'), None),
    };
    if host_part.is_empty() || host_part.eq_ignore_ascii_case("pair") {
        return None;
    }
    let mut server_pubkey = None;
    if let Some(query) = query_opt {
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = pair.split_once('=')?;
            match k {
                "pk" => {
                    let pk = v.trim();
                    if !is_valid_noise_pubkey_b64(pk) {
                        return None;
                    }
                    server_pubkey = Some(pk.to_owned());
                }
                "v" | "a" => return None,
                _ => {}
            }
        }
    }
    let addr = normalize_daemon_addr(host_part);
    if addr.is_empty() {
        return None;
    }
    if !is_tailscale_addr(&addr) && server_pubkey.is_none() {
        return None;
    }
    Some((addr, server_pubkey, code.to_owned()))
}

/// Normalize `host` or `host:port` (including IPv6 `[::1]` / `[::1]:7680`) to `host:port`.
pub fn normalize_daemon_addr(raw: &str) -> String {
    let s = raw
        .trim()
        .strip_prefix("tcp://")
        .or_else(|| raw.trim().strip_prefix("canban://"))
        .unwrap_or(raw.trim())
        .trim_end_matches('/');
    if s.is_empty() {
        return String::new();
    }
    if s.starts_with('[') {
        if s.contains("]:") {
            return s.to_owned();
        }
        return format!("{s}:{DEFAULT_DAEMON_PORT}");
    }
    if let Some((_, port_str)) = s.rsplit_once(':')
        && !s[..s.len() - port_str.len() - 1].contains(':')
        && port_str.parse::<u16>().is_ok()
    {
        return s.to_owned();
    }
    if s.contains(':') {
        format!("[{s}]:{DEFAULT_DAEMON_PORT}")
    } else {
        format!("{s}:{DEFAULT_DAEMON_PORT}")
    }
}

pub const QUALIFIED_HOST_PREFIX: &str = "host::";

pub fn qualify_host_id(host_id: &str, raw_id: &str) -> String {
    if split_qualified_host_id(raw_id).is_some() {
        return raw_id.to_owned();
    }
    format!("{QUALIFIED_HOST_PREFIX}{host_id}::{raw_id}")
}

pub fn split_qualified_host_id(id: &str) -> Option<(&str, &str)> {
    id.strip_prefix(QUALIFIED_HOST_PREFIX)?.split_once("::")
}

pub fn unqualified_entity_id(id: &str) -> &str {
    split_qualified_host_id(id).map_or(id, |(_, raw)| raw)
}

fn is_id_json_key(key: &str) -> bool {
    key == "id"
        || key == "terminal"
        || key == "target_id"
        || key == "merging_cards"
        || key.ends_with("_id")
        || key.ends_with("_ids")
}

/// Unwraps `host::<host_id>::<raw_id>` identifiers inside RPC params before forwarding to `host_id`.
pub fn strip_qualified_host_ids(value: &mut serde_json::Value, host_id: &str) {
    match value {
        serde_json::Value::Array(arr) => {
            for item in arr {
                strip_qualified_host_ids(item, host_id);
            }
        }
        serde_json::Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if is_id_json_key(k) {
                    strip_id_value(v, host_id);
                } else if matches!(
                    v,
                    serde_json::Value::Object(_) | serde_json::Value::Array(_)
                ) {
                    strip_qualified_host_ids(v, host_id);
                }
            }
        }
        _ => {}
    }
}

fn strip_id_value(value: &mut serde_json::Value, host_id: &str) {
    match value {
        serde_json::Value::String(s) => {
            if let Some((h, raw)) = split_qualified_host_id(s)
                && h == host_id
            {
                *s = raw.to_owned();
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                strip_id_value(item, host_id);
            }
        }
        serde_json::Value::Object(_) => strip_qualified_host_ids(value, host_id),
        _ => {}
    }
}

/// Re-qualifies ID fields in a remote host's JSON response whenever the entity is known to be
/// qualified in `entity_hosts` or represents a remote `__global` schedule/workflow identifier.
pub fn qualify_remote_value_ids(
    value: &mut serde_json::Value,
    host_id: &str,
    entity_hosts: &BTreeMap<String, String>,
) {
    match value {
        serde_json::Value::Array(arr) => {
            for item in arr {
                qualify_remote_value_ids(item, host_id, entity_hosts);
            }
        }
        serde_json::Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if is_id_json_key(k) {
                    qualify_id_value(v, host_id, entity_hosts);
                } else if matches!(
                    v,
                    serde_json::Value::Object(_) | serde_json::Value::Array(_)
                ) {
                    qualify_remote_value_ids(v, host_id, entity_hosts);
                }
            }
        }
        _ => {}
    }
}

fn is_remote_global_qualified_target(raw: &str) -> bool {
    raw.starts_with("schedule:__global:")
        || raw.starts_with("scheduled:__global:")
        || raw.starts_with("__global:")
}

fn qualify_id_value(
    value: &mut serde_json::Value,
    host_id: &str,
    entity_hosts: &BTreeMap<String, String>,
) {
    match value {
        serde_json::Value::String(s) => {
            if s.is_empty() || split_qualified_host_id(s).is_some() {
                return;
            }
            let q = qualify_host_id(host_id, s);
            if entity_hosts.get(&q).map(String::as_str) == Some(host_id)
                || is_remote_global_qualified_target(s)
            {
                *s = q;
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                qualify_id_value(item, host_id, entity_hosts);
            }
        }
        serde_json::Value::Object(_) => qualify_remote_value_ids(value, host_id, entity_hosts),
        _ => {}
    }
}

#[derive(Default)]
struct IdTable {
    map: std::collections::HashMap<String, String>,
}

impl IdTable {
    fn remap(&self, id: &mut String) {
        if let Some(mapped) = self.map.get(id.as_str()) {
            *id = mapped.clone();
        }
    }

    fn remap_opt(&self, id: &mut Option<String>) {
        if let Some(cur) = id.as_deref()
            && let Some(mapped) = self.map.get(cur)
        {
            *id = Some(mapped.clone());
        }
    }

    fn get(&self, raw: &str) -> Option<&str> {
        self.map.get(raw).map(String::as_str)
    }

    fn qualify(&mut self, host_id: &str, raw_id: &str) -> String {
        self.map
            .entry(raw_id.to_owned())
            .or_insert_with(|| qualify_host_id(host_id, raw_id))
            .clone()
    }
}

/// Coordinates collision planning across entity collections that share a single
/// ID namespace (e.g. `terminals` and terminal-backed `scheduled_runs`,
/// `configuration_sessions`, and `merge_batches`).
struct SharedIdNamespace<'a> {
    host_id: &'a str,
    existing: std::collections::HashSet<&'a str>,
    table: IdTable,
}

impl<'a> SharedIdNamespace<'a> {
    fn new(host_id: &'a str, existing: impl IntoIterator<Item = &'a str>) -> Self {
        Self {
            host_id,
            existing: existing.into_iter().collect(),
            table: IdTable::default(),
        }
    }

    fn plan_shared<T>(
        &mut self,
        existing: &[T],
        remote: &[T],
        id_of: impl Fn(&T) -> &str,
        force_qualify: impl Fn(&T) -> bool,
    ) -> IdTable {
        let own_existing: std::collections::HashSet<&str> = existing.iter().map(&id_of).collect();
        let mut table = IdTable::default();
        for item in remote {
            let raw_id = id_of(item);
            if force_qualify(item)
                || own_existing.contains(raw_id)
                || self.existing.contains(raw_id)
            {
                let q = self.table.qualify(self.host_id, raw_id);
                table.map.insert(raw_id.to_owned(), q);
            }
        }
        table
    }

    fn finish<T>(mut self, remote: &[T], id_of: impl Fn(&T) -> &str) -> IdTable {
        for item in remote {
            let raw_id = id_of(item);
            if self.existing.contains(raw_id) {
                self.table.qualify(self.host_id, raw_id);
            }
        }
        self.table
    }
}

/// Encapsulates multi-host entity ownership registration, collision detection,
/// deterministic `qualify_host_id` remapping, and remap-table recording.
struct HostMergeContext<'a> {
    host_id: &'a str,
    entity_hosts: &'a mut BTreeMap<String, String>,
}

impl<'a> HostMergeContext<'a> {
    fn new(host_id: &'a str, entity_hosts: &'a mut BTreeMap<String, String>) -> Self {
        Self {
            host_id,
            entity_hosts,
        }
    }

    fn register_ids<T>(&mut self, items: &[T], id_of: impl Fn(&T) -> &str) {
        for item in items {
            self.entity_hosts
                .insert(id_of(item).to_owned(), self.host_id.to_owned());
        }
    }

    fn register_hosted_ids<T>(
        &mut self,
        items: &mut [T],
        host_of: impl Fn(&mut T) -> &mut String,
        id_of: impl Fn(&T) -> &str,
    ) {
        for item in items {
            let host = host_of(item);
            if host.is_empty() {
                *host = self.host_id.to_owned();
            }
            self.entity_hosts
                .insert(id_of(item).to_owned(), self.host_id.to_owned());
        }
    }

    fn claim_owner(&mut self, id: &str) {
        self.entity_hosts
            .entry(id.to_owned())
            .or_insert_with(|| self.host_id.to_owned());
    }

    fn plan_ids<T>(
        &self,
        existing: &[T],
        remote: &[T],
        id_of: impl Fn(&T) -> &str,
        force_qualify: impl Fn(&T) -> bool,
    ) -> IdTable {
        let existing_ids: std::collections::HashSet<&str> = existing.iter().map(&id_of).collect();
        let mut table = IdTable::default();
        for item in remote {
            let raw_id = id_of(item);
            if force_qualify(item) || existing_ids.contains(raw_id) {
                table.qualify(self.host_id, raw_id);
            }
        }
        table
    }

    fn merge_into<T>(
        &mut self,
        target: &mut Vec<T>,
        remote: Vec<T>,
        id_mut: impl Fn(&mut T) -> &mut String,
        mut remap: impl FnMut(&mut T),
        mut table: Option<&mut IdTable>,
    ) {
        let existing: std::collections::HashSet<String> =
            target.iter_mut().map(|item| id_mut(item).clone()).collect();
        for mut item in remote {
            remap(&mut item);
            let id = id_mut(&mut item);
            if existing.contains(id.as_str()) {
                let q = qualify_host_id(self.host_id, id);
                let raw = std::mem::replace(id, q.clone());
                if let Some(table) = table.as_deref_mut() {
                    table.map.insert(raw, q);
                }
            }
            let final_id = id_mut(&mut item).clone();
            self.claim_owner(&final_id);
            if !existing.contains(&final_id) {
                target.push(item);
            }
        }
    }

    fn merge_entities<T>(
        &mut self,
        target: &mut Vec<T>,
        remote: Vec<T>,
        id_mut: impl Fn(&mut T) -> &mut String,
        remap: impl FnMut(&mut T),
    ) {
        self.merge_into(target, remote, id_mut, remap, None);
    }

    fn merge_mapped_entities<T>(
        &mut self,
        target: &mut Vec<T>,
        remote: Vec<T>,
        id_mut: impl Fn(&mut T) -> &mut String,
        remap: impl FnMut(&mut T),
    ) -> IdTable {
        let mut table = IdTable::default();
        self.merge_into(target, remote, id_mut, remap, Some(&mut table));
        table
    }

    fn apply_planned_entities<T>(
        &mut self,
        target: &mut Vec<T>,
        remote: Vec<T>,
        table: &IdTable,
        id_mut: impl Fn(&mut T) -> &mut String,
        mut remap: impl FnMut(&mut T),
    ) {
        for mut item in remote {
            remap(&mut item);
            let id = id_mut(&mut item);
            table.remap(id);
            self.claim_owner(id);
            target.push(item);
        }
    }
}

fn resolve_runtime_id(
    entity_hosts: &BTreeMap<String, String>,
    host_id: &str,
    raw_id: &str,
    term_map: &std::collections::HashMap<String, String>,
) -> String {
    if let Some(mapped) = term_map.get(raw_id) {
        return mapped.clone();
    }
    let qualified = qualify_host_id(host_id, raw_id);
    if entity_hosts.get(&qualified).map(String::as_str) == Some(host_id)
        || entity_hosts
            .get(raw_id)
            .is_some_and(|owner| owner != host_id)
    {
        qualified
    } else {
        raw_id.to_owned()
    }
}

/// Merge one or more remote host snapshots into a base snapshot, qualifying colliding IDs.
pub fn merge_host_snapshots(
    mut base: Snapshot,
    remotes: impl IntoIterator<Item = (Snapshot, HostSummary)>,
) -> Snapshot {
    for (remote, summary) in remotes {
        base.merge_remote_snapshot(remote, summary);
    }
    base
}

impl Snapshot {
    pub fn register_host_entities(&mut self, host_id: &str) {
        for pa in &mut self.pending_actions {
            if pa.host_id.is_empty() || (pa.host_id == "local" && host_id != "local") {
                pa.host_id = host_id.to_owned();
            }
        }

        let mut ctx = HostMergeContext::new(host_id, &mut self.client.entity_hosts);
        ctx.register_hosted_ids(&mut self.workflow_sources, |s| &mut s.host_id, |s| &s.id);
        ctx.register_hosted_ids(&mut self.workflow_revisions, |r| &mut r.host_id, |r| &r.id);
        ctx.register_hosted_ids(&mut self.schedule_states, |s| &mut s.host_id, |s| &s.id);
        ctx.register_hosted_ids(&mut self.scheduled_runs, |r| &mut r.host_id, |r| &r.id);

        ctx.register_ids(&self.projects, |p| &p.id);
        ctx.register_ids(&self.cards, |c| &c.id);
        ctx.register_ids(&self.terminals, |t| &t.id);
        ctx.register_ids(&self.worktrees, |w| &w.id);
        ctx.register_ids(&self.workflow_runs, |r| &r.id);
        ctx.register_ids(&self.configuration_sessions, |cs| &cs.id);
        ctx.register_ids(&self.merge_batches, |mb| &mb.id);
        ctx.register_ids(&self.github_issues, |gi| &gi.id);
        ctx.register_ids(&self.card_reads, |cr| &cr.id);
        ctx.register_ids(&self.reminders, |rem| &rem.id);
        ctx.register_ids(&self.reports, |rep| &rep.id);
        ctx.register_ids(&self.notes, |n| &n.id);
        ctx.register_ids(&self.notices, |n| &n.id);
        ctx.register_ids(&self.artifacts, |a| &a.id);
        ctx.register_ids(&self.conversations, |c| &c.id);
        ctx.register_ids(&self.questions, |q| &q.id);
        ctx.register_ids(&self.note_events, |e| &e.id);
        ctx.register_ids(&self.review_drafts, |rd| &rd.card_id);
        ctx.register_ids(&self.event_subscriptions, |s| &s.id);
        ctx.register_ids(&self.bots, |b| &b.id);
        ctx.register_ids(&self.bot_schedules, |bs| &bs.id);
        ctx.register_ids(&self.chat_threads, |t| &t.id);
        ctx.register_ids(&self.pending_actions, |pa| &pa.id);
        ctx.register_ids(&self.acp_sessions, |s| &s.id);
        ctx.register_ids(&self.channel_accounts, |ca| &ca.id);
        ctx.register_ids(&self.channel_bindings, |cb| &cb.id);
        ctx.register_ids(&self.channel_pairings, |cp| &cp.id);
        ctx.register_ids(&self.prompt_snippets, |ps| &ps.id);
        ctx.register_ids(&self.queued_workflows, |qw| &qw.thread_id);
    }

    pub fn merge_remote_snapshot(&mut self, mut remote: Snapshot, summary: HostSummary) {
        let host_id = summary.id.clone();
        let host_offline = summary.is_offline();
        remote.register_host_entities(&host_id);
        self.client.host_summaries.insert(host_id.clone(), summary);

        let mut ctx = HostMergeContext::new(&host_id, &mut self.client.entity_hosts);

        // 1. Projects, worktrees, and workflow definitions
        let project_map =
            ctx.merge_mapped_entities(&mut self.projects, remote.projects, |p| &mut p.id, |_| {});
        let worktree_map = ctx.merge_mapped_entities(
            &mut self.worktrees,
            remote.worktrees,
            |w| &mut w.id,
            |w| project_map.remap(&mut w.project_id),
        );
        let workflow_revision_map = ctx.plan_ids(
            &self.workflow_revisions,
            &remote.workflow_revisions,
            |wr| &wr.id,
            |wr| wr.project_id == GLOBAL_PROJECT_ID,
        );
        ctx.apply_planned_entities(
            &mut self.workflow_revisions,
            remote.workflow_revisions,
            &workflow_revision_map,
            |wr| &mut wr.id,
            |wr| {
                if wr.host_id.is_empty() {
                    wr.host_id = host_id.clone();
                }
                project_map.remap(&mut wr.project_id);
            },
        );
        ctx.merge_entities(
            &mut self.workflow_sources,
            remote.workflow_sources,
            |ws| &mut ws.id,
            |ws| {
                if ws.host_id.is_empty() {
                    ws.host_id = host_id.clone();
                }
                if ws.project_id == GLOBAL_PROJECT_ID {
                    ws.id = qualify_host_id(&host_id, &ws.id);
                }
                project_map.remap(&mut ws.project_id);
                workflow_revision_map.remap(&mut ws.revision_id);
            },
        );

        // 2. Pre-pass shared-ID and mutually referenced entities (`scheduled_runs`,
        // `configuration_sessions`, `merge_batches`, `terminals`, `schedule_states`,
        // `workflow_runs`, `chat_threads`) so cross-references and `id == terminal.id`
        // joins stay aligned.
        let mut terminal_ns =
            SharedIdNamespace::new(&host_id, self.terminals.iter().map(|t| t.id.as_str()));
        let scheduled_run_map = terminal_ns.plan_shared(
            &self.scheduled_runs,
            &remote.scheduled_runs,
            |sr| &sr.id,
            |sr| sr.project_id == GLOBAL_PROJECT_ID,
        );
        let config_session_map = terminal_ns.plan_shared(
            &self.configuration_sessions,
            &remote.configuration_sessions,
            |cs| &cs.id,
            |cs| cs.project_id == GLOBAL_PROJECT_ID,
        );
        let merge_batch_map = terminal_ns.plan_shared(
            &self.merge_batches,
            &remote.merge_batches,
            |mb| &mb.id,
            |_| false,
        );
        let terminal_map = terminal_ns.finish(&remote.terminals, |t| &t.id);
        let schedule_map = ctx.plan_ids(
            &self.schedule_states,
            &remote.schedule_states,
            |ss| &ss.id,
            |ss| ss.project_id == GLOBAL_PROJECT_ID,
        );
        let workflow_run_map = ctx.plan_ids(
            &self.workflow_runs,
            &remote.workflow_runs,
            |r| &r.id,
            |_| false,
        );
        let chat_thread_map = ctx.plan_ids(
            &self.chat_threads,
            &remote.chat_threads,
            |t| &t.id,
            |_| false,
        );

        // 3. Cards (remaps project, schedule_source, and human_gate in a single pass)
        let card_map = ctx.merge_mapped_entities(
            &mut self.cards,
            remote.cards,
            |c| &mut c.id,
            |c| {
                project_map.remap(&mut c.project_id);
                if let Some(ref mut ss_ref) = c.schedule_source {
                    schedule_map.remap(&mut ss_ref.schedule_id);
                    scheduled_run_map.remap(&mut ss_ref.run_id);
                }
                if let Some(ref mut gate) = c.human_gate {
                    terminal_map.remap_opt(&mut gate.terminal_id);
                }
            },
        );

        // 4. Workflow runs, schedules, terminals, and terminal-backed sessions
        ctx.apply_planned_entities(
            &mut self.workflow_runs,
            remote.workflow_runs,
            &workflow_run_map,
            |r| &mut r.id,
            |r| {
                project_map.remap(&mut r.project_id);
                card_map.remap_opt(&mut r.card_id);
                terminal_map.remap_opt(&mut r.terminal_id);
            },
        );
        ctx.apply_planned_entities(
            &mut self.schedule_states,
            remote.schedule_states,
            &schedule_map,
            |ss| &mut ss.id,
            |ss| {
                if ss.host_id.is_empty() {
                    ss.host_id = host_id.clone();
                }
                project_map.remap(&mut ss.project_id);
                scheduled_run_map.remap_opt(&mut ss.last_run_id);
            },
        );
        ctx.apply_planned_entities(
            &mut self.scheduled_runs,
            remote.scheduled_runs,
            &scheduled_run_map,
            |sr| &mut sr.id,
            |sr| {
                if sr.host_id.is_empty() {
                    sr.host_id = host_id.clone();
                }
                project_map.remap(&mut sr.project_id);
                schedule_map.remap(&mut sr.schedule_id);
                card_map.remap_opt(&mut sr.card_id);
                workflow_run_map.remap_opt(&mut sr.workflow_run_id);
                terminal_map.remap_opt(&mut sr.terminal_id);
            },
        );
        ctx.apply_planned_entities(
            &mut self.terminals,
            remote.terminals,
            &terminal_map,
            |t| &mut t.id,
            |t| {
                card_map.remap_opt(&mut t.origin_card_id);
                if let Some(ref mut a) = t.agent {
                    project_map.remap(&mut a.project_id);
                    card_map.remap(&mut a.card_id);
                    workflow_run_map.remap_opt(&mut a.workflow_run_id);
                    terminal_map.remap_opt(&mut a.terminal);
                }
            },
        );
        for mut tc in remote.terminal_contexts {
            terminal_map.remap(&mut tc.terminal_id);
            project_map.remap_opt(&mut tc.project_id);
            card_map.remap_opt(&mut tc.card_id);
            worktree_map.remap_opt(&mut tc.worktree_id);
            self.terminal_contexts.push(tc);
        }
        for mut mc in remote.merging_cards {
            card_map.remap(&mut mc);
            if !self.merging_cards.contains(&mc) {
                self.merging_cards.push(mc);
            }
        }
        ctx.apply_planned_entities(
            &mut self.configuration_sessions,
            remote.configuration_sessions,
            &config_session_map,
            |cs| &mut cs.id,
            |cs| project_map.remap(&mut cs.project_id),
        );
        ctx.apply_planned_entities(
            &mut self.merge_batches,
            remote.merge_batches,
            &merge_batch_map,
            |mb| &mut mb.id,
            |mb| {
                project_map.remap(&mut mb.project_id);
                chat_thread_map.remap_opt(&mut mb.thread_id);
                for item in &mut mb.items {
                    card_map.remap(&mut item.card_id);
                    workflow_run_map.remap(&mut item.workflow_run_id);
                }
            },
        );

        // 5. Card-scoped records, notes, and auxiliary maps
        ctx.merge_entities(
            &mut self.card_reads,
            remote.card_reads,
            |cr| &mut cr.id,
            |cr| {
                project_map.remap(&mut cr.project_id);
                card_map.remap(&mut cr.card_id);
            },
        );
        ctx.merge_entities(
            &mut self.github_issues,
            remote.github_issues,
            |gi| &mut gi.id,
            |gi| project_map.remap(&mut gi.project_id),
        );
        for (mut cid, summary) in remote.card_summaries {
            card_map.remap(&mut cid);
            self.card_summaries.entry(cid).or_insert(summary);
        }
        ctx.merge_entities(
            &mut self.reminders,
            remote.reminders,
            |r| &mut r.id,
            |r| {
                project_map.remap(&mut r.project_id);
                card_map.remap(&mut r.card_id);
            },
        );
        for sid in remote.sound_event_ids {
            if !self.sound_event_ids.contains(&sid) {
                self.sound_event_ids.push(sid);
            }
        }
        ctx.merge_entities(
            &mut self.reports,
            remote.reports,
            |r| &mut r.id,
            |r| {
                project_map.remap(&mut r.project_id);
                card_map.remap(&mut r.card_id);
                terminal_map.remap_opt(&mut r.terminal_id);
                workflow_run_map.remap_opt(&mut r.workflow_run_id);
            },
        );
        let note_map = ctx.merge_mapped_entities(
            &mut self.notes,
            remote.notes,
            |n| &mut n.id,
            |n| {
                project_map.remap(&mut n.project_id);
                for cid in &mut n.card_ids {
                    card_map.remap(cid);
                }
            },
        );
        ctx.merge_entities(
            &mut self.notices,
            remote.notices,
            |n| &mut n.id,
            |n| {
                project_map.remap(&mut n.project_id);
                card_map.remap(&mut n.card_id);
            },
        );
        ctx.merge_entities(
            &mut self.artifacts,
            remote.artifacts,
            |a| &mut a.id,
            |a| {
                project_map.remap(&mut a.project_id);
                card_map.remap(&mut a.card_id);
            },
        );
        ctx.merge_entities(
            &mut self.conversations,
            remote.conversations,
            |c| &mut c.id,
            |c| {
                project_map.remap(&mut c.project_id);
                card_map.remap(&mut c.card_id);
            },
        );
        ctx.merge_entities(
            &mut self.questions,
            remote.questions,
            |q| &mut q.id,
            |q| {
                project_map.remap(&mut q.project_id);
                card_map.remap(&mut q.card_id);
                terminal_map.remap_opt(&mut q.terminal_id);
            },
        );
        ctx.merge_entities(
            &mut self.note_events,
            remote.note_events,
            |ne| &mut ne.id,
            |ne| {
                project_map.remap(&mut ne.project_id);
                note_map.remap(&mut ne.note_id);
                card_map.remap_opt(&mut ne.card_id);
            },
        );
        let existing_review_drafts: std::collections::HashSet<String> = self
            .review_drafts
            .iter()
            .map(|d| d.card_id.clone())
            .collect();
        for mut rd in remote.review_drafts {
            card_map.remap(&mut rd.card_id);
            if existing_review_drafts.contains(&rd.card_id) {
                continue;
            }
            ctx.claim_owner(&rd.card_id);
            self.review_drafts.push(rd);
        }
        for mut status in remote.reclaim_status {
            terminal_map.remap(&mut status.terminal_id);
            if !self
                .reclaim_status
                .iter()
                .any(|existing| existing.terminal_id == status.terminal_id)
            {
                self.reclaim_status.push(status);
            }
        }
        for (mut cid, mark) in remote.client.pending_sync {
            card_map.remap(&mut cid);
            self.client.pending_sync.entry(cid).or_insert(mark);
        }
        for (mut k, v) in remote.github_sync {
            project_map.remap(&mut k);
            self.github_sync.entry(k).or_insert(v);
        }
        for (key, entries) in remote.scoped_env {
            if let Some(pid) = key.strip_prefix("project:") {
                let target_pid = project_map.get(pid).unwrap_or(pid);
                self.scoped_env
                    .entry(Self::project_env_key(target_pid))
                    .or_insert(entries);
            } else if let Some(pid) = key.strip_prefix("agent:") {
                self.scoped_env
                    .entry(Self::agent_env_key(&host_id, pid))
                    .or_insert(entries);
            }
        }
        ctx.merge_entities(
            &mut self.event_subscriptions,
            remote.event_subscriptions,
            |sub| &mut sub.id,
            |sub| {
                project_map.remap_opt(&mut sub.selector.project_id);
                card_map.remap_opt(&mut sub.selector.card_id);
                if let SubscriptionTarget::Workflow { card_id, .. } = &mut sub.target {
                    card_map.remap_opt(card_id);
                }
            },
        );

        // 6. Bots, chat threads, ACP sessions, pending actions, channels, and workflows
        let remap_resource_ref = |r: &mut ResourceRef| {
            project_map.remap_opt(&mut r.scope_id);
            card_map.remap(&mut r.id);
            merge_batch_map.remap(&mut r.id);
            workflow_run_map.remap(&mut r.id);
            config_session_map.remap(&mut r.id);
            project_map.remap(&mut r.id);
        };

        let bot_map = ctx.merge_mapped_entities(
            &mut self.bots,
            remote.bots,
            |b| &mut b.id,
            |b| {
                if b.scope == BotScope::Project {
                    project_map.remap_opt(&mut b.scope_id);
                }
            },
        );
        ctx.apply_planned_entities(
            &mut self.chat_threads,
            remote.chat_threads,
            &chat_thread_map,
            |t| &mut t.id,
            |t| {
                project_map.remap_opt(&mut t.scope_id);
                bot_map.remap_opt(&mut t.bot_id);
                match &mut t.owner {
                    ThreadOwner::Bot { bot_id } => bot_map.remap(bot_id),
                    ThreadOwner::Resource(r) => remap_resource_ref(r),
                }
            },
        );
        let acp_session_map = ctx.merge_mapped_entities(
            &mut self.acp_sessions,
            remote.acp_sessions,
            |s| &mut s.id,
            |s| {
                chat_thread_map.remap(&mut s.thread_id);
                match &mut s.owner {
                    ThreadOwner::Bot { bot_id } => bot_map.remap(bot_id),
                    ThreadOwner::Resource(r) => remap_resource_ref(r),
                }
            },
        );
        ctx.merge_entities(
            &mut self.pending_actions,
            remote.pending_actions,
            |pa| &mut pa.id,
            |pa| {
                if pa.host_id.is_empty() || pa.host_id == "local" {
                    pa.host_id = host_id.clone();
                }
                pa.host_offline = host_offline;
                chat_thread_map.remap(&mut pa.thread_id);
                bot_map.remap_opt(&mut pa.bot_id);
                project_map.remap_opt(&mut pa.scope_id);
                acp_session_map.remap_opt(&mut pa.acp_session_id);
                if let Some(ref mut r) = pa.resource_ref {
                    remap_resource_ref(r);
                }
            },
        );
        ctx.merge_entities(
            &mut self.bot_schedules,
            remote.bot_schedules,
            |bs| &mut bs.id,
            |bs| {
                bot_map.remap(&mut bs.bot_id);
                project_map.remap_opt(&mut bs.scope_id);
            },
        );
        let channel_account_map = ctx.merge_mapped_entities(
            &mut self.channel_accounts,
            remote.channel_accounts,
            |ca| &mut ca.id,
            |ca| bot_map.remap(&mut ca.default_bot_id),
        );
        ctx.merge_entities(
            &mut self.channel_bindings,
            remote.channel_bindings,
            |cb| &mut cb.id,
            |cb| {
                channel_account_map.remap(&mut cb.account_id);
                bot_map.remap(&mut cb.bot_id);
            },
        );
        ctx.merge_entities(
            &mut self.channel_pairings,
            remote.channel_pairings,
            |cp| &mut cp.id,
            |cp| channel_account_map.remap(&mut cp.account_id),
        );
        let has_local_host = self.client.host_summaries.contains_key("local");
        let existing_global_ids: std::collections::BTreeSet<String> = if has_local_host {
            std::collections::BTreeSet::new()
        } else {
            self.prompt_snippets
                .iter()
                .filter(|ps| ps.scope == PromptSnippetScope::Global)
                .map(|ps| ps.id.clone())
                .collect()
        };
        let remote_snippets: Vec<_> = remote
            .prompt_snippets
            .into_iter()
            .filter(|ps| {
                if has_local_host {
                    // Desktop replicates Global snippets bidirectionally into `"local"`, so remote
                    // hosts contribute only their Project-scoped snippets to the merged view.
                    ps.scope == PromptSnippetScope::Project
                } else {
                    // Pure-remote clients (Mobile) keep Project snippets and deduplicate Global
                    // snippets across connected remote hosts.
                    ps.scope == PromptSnippetScope::Project || !existing_global_ids.contains(&ps.id)
                }
            })
            .collect();
        ctx.merge_entities(
            &mut self.prompt_snippets,
            remote_snippets,
            |ps| &mut ps.id,
            |ps| {
                if ps.scope == PromptSnippetScope::Project {
                    project_map.remap_opt(&mut ps.project_id);
                }
            },
        );
        ctx.merge_entities(
            &mut self.queued_workflows,
            remote.queued_workflows,
            |qw| &mut qw.thread_id,
            |qw| {
                project_map.remap(&mut qw.project_id);
                card_map.remap_opt(&mut qw.card_id);
                if let Some(mapped_tid) = chat_thread_map.get(&qw.thread_id) {
                    qw.thread_id = mapped_tid.to_owned();
                } else if let Some(raw_cid) = qw.thread_id.strip_prefix("thread:card:")
                    && let Some(mapped_cid) = card_map.get(raw_cid)
                {
                    qw.thread_id = format!("thread:card:{mapped_cid}");
                }
            },
        );
        for mut mw in remote.manual_workflows {
            if mw.project_id != GLOBAL_PROJECT_ID {
                project_map.remap(&mut mw.project_id);
            }
            let dup = self.manual_workflows.iter().any(|existing| {
                existing.project_id == mw.project_id
                    && existing.workflow_id == mw.workflow_id
                    && existing.entry == mw.entry
            });
            if !dup {
                self.manual_workflows.push(mw);
            }
        }
        for mut ap in remote.project_autopilots {
            project_map.remap(&mut ap.project_id);
            bot_map.remap(&mut ap.bot_id);
            if let Some(mapped_tid) = chat_thread_map.get(&ap.thread_id) {
                ap.thread_id = mapped_tid.to_owned();
            } else {
                ap.thread_id = autopilot_thread_id(&ap.project_id);
            }
            for cid in &mut ap.active_card_ids {
                card_map.remap(cid);
            }
            ctx.claim_owner(&ap.thread_id);
            if let Some(existing) = self
                .project_autopilots
                .iter_mut()
                .find(|existing| existing.project_id == ap.project_id)
            {
                *existing = ap;
            } else {
                self.project_autopilots.push(ap);
            }
        }
    }

    pub fn host_of<'a>(&'a self, entity_id: &str) -> &'a str {
        self.client.resolve_host(entity_id).unwrap_or("local")
    }

    pub fn project_host<'a>(&'a self, project_id: &str) -> &'a str {
        self.host_of(project_id)
    }

    pub fn schedule_host<'a>(&'a self, schedule_id: &str) -> &'a str {
        if let Some(st) = self
            .schedule_states
            .iter()
            .find(|s| s.id == schedule_id && !s.host_id.is_empty())
        {
            return st.host_id.as_str();
        }
        self.host_of(schedule_id)
    }

    pub fn workflow_source_host<'a>(&'a self, source_id: &str) -> &'a str {
        if let Some(ws) = self
            .workflow_sources
            .iter()
            .find(|s| s.id == source_id && !s.host_id.is_empty())
        {
            return ws.host_id.as_str();
        }
        self.host_of(source_id)
    }

    pub fn has_duplicate_project_name(&self, project_id: &str) -> bool {
        let Some(target) = self
            .projects
            .iter()
            .find(|p| p.id == project_id)
            .map(|p| p.name.trim())
        else {
            return false;
        };
        self.projects
            .iter()
            .filter(|p| p.name.trim() == target)
            .count()
            > 1
    }

    pub fn project_host_badge(&self, project_id: &str) -> Option<String> {
        let hid = self.project_host(project_id);
        if self.has_duplicate_project_name(project_id)
            || (hid != "local" && self.has_remote_hosts())
        {
            Some(self.host_display_name(hid).to_owned())
        } else {
            None
        }
    }

    pub fn project_display_name(&self, project_id: &str) -> String {
        let Some(p) = self.projects.iter().find(|p| p.id == project_id) else {
            return project_id.to_owned();
        };
        if let Some(badge) = self.project_host_badge(project_id) {
            format!("{} · {badge}", p.name)
        } else {
            p.name.clone()
        }
    }

    pub fn card_host<'a>(&'a self, card_id: &str) -> &'a str {
        if let Some(h) = self.client.host_for(card_id) {
            return h;
        }
        if let Some((h, _)) = split_qualified_host_id(card_id) {
            if h == "local" {
                return "local";
            }
            if let Some((k, _)) = self.client.host_summaries.get_key_value(h) {
                return k.as_str();
            }
        }
        if let Some(card) = self.cards.iter().find(|c| c.id == card_id) {
            return self.project_host(&card.project_id);
        }
        "local"
    }

    pub fn terminal_host<'a>(&'a self, terminal_id: &str) -> &'a str {
        if let Some(h) = self.client.host_for(terminal_id) {
            return h;
        }
        if let Some((h, _)) = split_qualified_host_id(terminal_id) {
            if h == "local" {
                return "local";
            }
            if let Some((k, _)) = self.client.host_summaries.get_key_value(h) {
                return k.as_str();
            }
        }
        if let Some(t) = self.terminals.iter().find(|t| t.id == terminal_id)
            && let Some(pid) = self.terminal_project_id(t)
        {
            return self.project_host(pid);
        }
        "local"
    }

    pub fn host_summary(&self, host_id: &str) -> Option<&HostSummary> {
        self.client.summary_for_host(host_id)
    }

    pub fn host_display_name<'a>(&'a self, host_id: &'a str) -> &'a str {
        if host_id.is_empty() || host_id == "local" {
            return self
                .client
                .summary_for_host("local")
                .map(|h| h.name.as_str())
                .filter(|name| !name.is_empty())
                .unwrap_or(LOCAL_HOST_NAME);
        }
        self.client
            .summary_for_host(host_id)
            .map(|h| h.name.as_str())
            .unwrap_or(host_id)
    }

    pub fn is_host_offline(&self, host_id: &str) -> bool {
        if host_id.is_empty() || host_id == "local" {
            return false;
        }
        self.client
            .summary_for_host(host_id)
            .is_some_and(HostSummary::is_offline)
    }

    pub fn has_remote_hosts(&self) -> bool {
        self.client.has_remote_hosts()
    }

    /// Apply a bounded runtime state refresh while preserving durable workspace state
    /// and valid `started_at` timestamps backfilled during the full `app.state` fetch.
    pub fn apply_runtime_state(&mut self, mut runtime: RuntimeState) {
        for next in &mut runtime.terminals {
            let Some(next_agent) = &mut next.agent else {
                continue;
            };
            if next_agent
                .started_at
                .is_some_and(|ts| ts > 1_000_000_000_000)
            {
                continue;
            }
            if let Some(prev_started) = self
                .terminals
                .iter()
                .find(|prev| prev.id == next.id)
                .and_then(|prev| prev.agent.as_ref())
                .filter(|prev_agent| prev_agent.number == next_agent.number)
                .and_then(|prev_agent| prev_agent.started_at)
                .filter(|&ts| ts > 1_000_000_000_000)
            {
                next_agent.started_at = Some(prev_started);
            }
        }

        let prev_terminal_ids: Vec<String> = self.terminals.iter().map(|t| t.id.clone()).collect();
        let next_terminal_ids: std::collections::HashSet<&str> =
            runtime.terminals.iter().map(|t| t.id.as_str()).collect();
        let retained_non_terminal_ids: std::collections::HashSet<&str> = self
            .projects
            .iter()
            .map(|p| p.id.as_str())
            .chain(self.cards.iter().map(|c| c.id.as_str()))
            .chain(self.worktrees.iter().map(|w| w.id.as_str()))
            .chain(self.workflow_runs.iter().map(|r| r.id.as_str()))
            .chain(self.workflow_sources.iter().map(|s| s.id.as_str()))
            .chain(self.workflow_revisions.iter().map(|r| r.id.as_str()))
            .chain(self.configuration_sessions.iter().map(|c| c.id.as_str()))
            .chain(self.merge_batches.iter().map(|b| b.id.as_str()))
            .chain(self.schedule_states.iter().map(|s| s.id.as_str()))
            .chain(self.scheduled_runs.iter().map(|r| r.id.as_str()))
            .chain(self.bots.iter().map(|b| b.id.as_str()))
            .chain(self.bot_schedules.iter().map(|s| s.id.as_str()))
            .chain(self.chat_threads.iter().map(|t| t.id.as_str()))
            .chain(self.pending_actions.iter().map(|p| p.id.as_str()))
            .chain(self.acp_sessions.iter().map(|s| s.id.as_str()))
            .chain(self.channel_accounts.iter().map(|a| a.id.as_str()))
            .chain(self.channel_bindings.iter().map(|b| b.id.as_str()))
            .chain(self.channel_pairings.iter().map(|p| p.id.as_str()))
            .collect();

        for old_id in prev_terminal_ids {
            if !next_terminal_ids.contains(old_id.as_str())
                && !retained_non_terminal_ids.contains(old_id.as_str())
            {
                self.client.entity_hosts.remove(&old_id);
            }
        }
        for (tid, host) in runtime.terminal_hosts {
            self.client.entity_hosts.entry(tid).or_insert(host);
        }
        for (host_id, active) in runtime.host_active_agents {
            if let Some(summary) = self.client.host_summaries.get_mut(&host_id) {
                summary.active_agents = active;
            }
        }

        self.terminals = runtime.terminals;
        self.terminal_contexts = runtime.terminal_contexts;
        self.reclaim_status = runtime.reclaim_status;
        self.merging_cards = runtime.merging_cards;
        self.active_reviews = runtime.active_reviews;
    }
}

impl RuntimeState {
    pub fn register_host(&mut self, host_id: &str) {
        let host = if host_id.is_empty() { "local" } else { host_id };
        for t in &self.terminals {
            self.terminal_hosts
                .entry(t.id.clone())
                .or_insert_with(|| host.to_owned());
        }
    }

    pub fn merge_remote(&mut self, remote: RuntimeState, host_id: &str) {
        let empty = BTreeMap::new();
        self.merge_remote_with_owners(remote, host_id, &empty);
    }

    pub fn merge_remote_for_snapshot(
        &mut self,
        remote: RuntimeState,
        host_id: &str,
        snapshot: Option<&Snapshot>,
    ) {
        if let Some(s) = snapshot {
            self.merge_remote_with_owners(remote, host_id, &s.client.entity_hosts);
        } else {
            self.merge_remote(remote, host_id);
        }
    }

    pub fn merge_remote_with_owners(
        &mut self,
        mut remote: RuntimeState,
        host_id: &str,
        entity_hosts: &BTreeMap<String, String>,
    ) {
        use std::collections::{HashMap, HashSet};

        remote.register_host(host_id);
        let existing_terminals: HashSet<String> =
            self.terminals.iter().map(|t| t.id.clone()).collect();
        let mut term_map: HashMap<String, String> = HashMap::new();

        for t in &remote.terminals {
            let q = qualify_host_id(host_id, &t.id);
            if existing_terminals.contains(&t.id)
                || entity_hosts.get(&q).map(String::as_str) == Some(host_id)
                || entity_hosts
                    .get(&t.id)
                    .is_some_and(|owner| owner != host_id)
            {
                term_map.insert(t.id.clone(), q);
            }
        }

        for (raw_tid, host) in remote.terminal_hosts {
            let tid = resolve_runtime_id(entity_hosts, host_id, &raw_tid, &term_map);
            self.terminal_hosts.entry(tid).or_insert(host);
        }
        self.host_active_agents.extend(remote.host_active_agents);

        for mut t in remote.terminals {
            t.id = resolve_runtime_id(entity_hosts, host_id, &t.id, &term_map);
            if let Some(ref mut cid) = t.origin_card_id {
                *cid = resolve_runtime_id(entity_hosts, host_id, cid, &term_map);
            }
            if let Some(ref mut a) = t.agent {
                a.project_id = resolve_runtime_id(entity_hosts, host_id, &a.project_id, &term_map);
                a.card_id = resolve_runtime_id(entity_hosts, host_id, &a.card_id, &term_map);
                if let Some(ref mut wrid) = a.workflow_run_id {
                    *wrid = resolve_runtime_id(entity_hosts, host_id, wrid, &term_map);
                }
                if let Some(ref mut term) = a.terminal {
                    *term = resolve_runtime_id(entity_hosts, host_id, term, &term_map);
                }
            }
            if !existing_terminals.contains(&t.id) {
                self.terminals.push(t);
            }
        }

        for mut ctx in remote.terminal_contexts {
            ctx.terminal_id =
                resolve_runtime_id(entity_hosts, host_id, &ctx.terminal_id, &term_map);
            if let Some(ref mut pid) = ctx.project_id {
                *pid = resolve_runtime_id(entity_hosts, host_id, pid, &term_map);
            }
            if let Some(ref mut cid) = ctx.card_id {
                *cid = resolve_runtime_id(entity_hosts, host_id, cid, &term_map);
            }
            if let Some(ref mut wid) = ctx.worktree_id {
                *wid = resolve_runtime_id(entity_hosts, host_id, wid, &term_map);
            }
            self.terminal_contexts.push(ctx);
        }

        for mut status in remote.reclaim_status {
            status.terminal_id =
                resolve_runtime_id(entity_hosts, host_id, &status.terminal_id, &term_map);
            if !self
                .reclaim_status
                .iter()
                .any(|existing| existing.terminal_id == status.terminal_id)
            {
                self.reclaim_status.push(status);
            }
        }

        for mc in remote.merging_cards {
            let mapped = resolve_runtime_id(entity_hosts, host_id, &mc, &term_map);
            if !self.merging_cards.contains(&mapped) {
                self.merging_cards.push(mapped);
            }
        }

        for mut ar in remote.active_reviews {
            ar.card_id = resolve_runtime_id(entity_hosts, host_id, &ar.card_id, &term_map);
            if !self
                .active_reviews
                .iter()
                .any(|existing| existing.run_id == ar.run_id)
            {
                self.active_reviews.push(ar);
            }
        }
    }
}

#[cfg(test)]
mod host_tests {
    use super::*;

    #[test]
    fn pairing_uri_round_trips_and_normalizes_default_ports() {
        let code = "pair_0123456789abcdef0123456789abcdef";
        let pk = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let uri = format_pairing_uri("100.84.12.5:7680", pk, code);
        assert_eq!(uri, format!("canban://100.84.12.5:7680?pk={pk}#{code}"));
        assert_eq!(
            parse_pairing_uri(&uri),
            Some(("100.84.12.5:7680".into(), Some(pk.into()), code.into()))
        );
        assert_eq!(
            parse_pairing_uri(&format!("100.84.12.5#{code}")),
            Some(("100.84.12.5:7680".into(), None, code.into()))
        );
        // Non-Tailscale URI without `?pk=` MUST be rejected.
        assert_eq!(
            parse_pairing_uri(&format!("canban://192.168.1.20:7680#{code}")),
            None
        );
        assert_eq!(
            parse_pairing_uri(&format!("canban://192.168.1.20:7680?pk={pk}#{code}")),
            Some(("192.168.1.20:7680".into(), Some(pk.into()), code.into()))
        );
        assert_eq!(parse_pairing_uri("canban://100.84.12.5#short"), None);
    }
}
