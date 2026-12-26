//! WebUI pairing codes, persisted browser sessions, and per-session foreground presence.

use super::*;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const DEFAULT_PAIR_TTL_SECS: u64 = 600;
const MIN_PAIR_TTL_SECS: u64 = 30;
const MAX_PAIR_TTL_SECS: u64 = 3600;
const MAX_PENDING_PAIR_CODES: usize = 64;
const MAX_DEVICE_LABEL_CHARS: usize = 120;
const PAIR_CODE_LEN: usize = 8;
const PAIR_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

const PAIR_RATE_WINDOW_MS: u64 = 60_000;
const PAIR_MAX_FAILED_ATTEMPTS: usize = 5;
const PAIR_GLOBAL_MAX_FAILED_ATTEMPTS: usize = 30;
const PAIR_LOCKOUT_MS: u64 = 60_000;
const PAIR_MAX_IP_BUCKETS: usize = 256;
const DEFAULT_WEB_SERVER_PORT: u16 = 7421;
const DEFAULT_WEB_SERVER_BIND: &str = "127.0.0.1";

pub const VAULT_CLOUDFLARE_NAMESPACE: &str = "cloudflare_tunnel";
pub const VAULT_CLOUDFLARE_SCOPE: &str = "default";
pub const VAULT_CLOUDFLARE_TOKEN_KEY: &str = "tunnel_token";

/// Reads the persisted Cloudflare Named Tunnel token directly from `<home>`'s Vault.
pub fn load_cloudflare_tunnel_token_from_home(
    home: &Path,
) -> Result<Option<zeroize::Zeroizing<String>>> {
    let store = canban_storage::Store::open(home)?;
    canban_storage::vault::get(
        store.db().conn,
        home,
        VAULT_CLOUDFLARE_NAMESPACE,
        VAULT_CLOUDFLARE_SCOPE,
        VAULT_CLOUDFLARE_TOKEN_KEY,
    )
}

/// Controllable lifecycle seam for the managed Mobile WebUI HTTP/WebSocket gateway.
/// Implemented by `canban-web::LiveWebGatewayController` in production and mockable in DST.
pub trait WebGatewayController: Send + Sync {
    fn status(&self) -> canban_types::WebServerStatus;
    fn start(
        &self,
        cfg: canban_types::WebServerStartConfig,
    ) -> anyhow::Result<canban_types::WebServerStatus>;
    fn stop(&self) -> anyhow::Result<canban_types::WebServerStatus>;
    /// Called after the Cloudflare Named Tunnel Vault token is updated or cleared.
    fn on_cloudflare_token_changed(&self) {}
}

pub(crate) fn default_stopped_web_server_status() -> canban_types::WebServerStatus {
    canban_types::WebServerStatus {
        running: false,
        port: DEFAULT_WEB_SERVER_PORT,
        bind_addr: DEFAULT_WEB_SERVER_BIND.to_owned(),
        url: None,
        tailscale_serve: false,
        tailscale_url: None,
        cloudflare_tunnel: false,
        cloudflare_state: canban_types::CloudflareTunnelState::Stopped,
        cloudflare_url: None,
        cloudflare_error: None,
        cloudflared_available: false,
        cloudflare_token_configured: false,
        error: None,
    }
}

#[derive(Clone, Debug)]
struct PendingPairCode {
    code_hash: [u8; 32],
    expires_at: u64,
}

#[derive(Default)]
struct IpRateState {
    failed_attempts: Vec<u64>,
    locked_until: u64,
    last_seen_ms: u64,
}

#[derive(Default)]
struct WebPairingState {
    entries: Vec<PendingPairCode>,
    ip_buckets: BTreeMap<String, IpRateState>,
    global_failed_attempts: Vec<u64>,
    global_locked_until: u64,
}

#[derive(Default)]
pub(crate) struct WebPairingStore {
    state: Mutex<WebPairingState>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PairConsumeOutcome {
    Matched,
    Invalid,
    RateLimited { retry_after_secs: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebSessionPresence {
    pub foreground: bool,
    pub updated_at: u64,
}

#[derive(Default)]
pub(crate) struct WebPresenceStore {
    sessions: Mutex<BTreeMap<String, WebSessionPresence>>,
}

fn normalize_pair_code(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

fn sha256_bytes(input: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(input);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn sha256_hex(input: &[u8]) -> String {
    let digest = Sha256::digest(input);
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

fn generate_pair_code(id_gen: &dyn canban_types::IdGen) -> String {
    // Derive uniform full-entropy bytes by hashing two independent tokens rather than
    // indexing UUIDv4 version/variant nibble bytes directly.
    let entropy = format!("{}:{}", id_gen.next_token(), id_gen.next_token());
    let bytes = sha256_bytes(entropy.as_bytes());
    let mut code = String::with_capacity(PAIR_CODE_LEN);
    for &b in bytes.iter().take(PAIR_CODE_LEN) {
        code.push(PAIR_ALPHABET[(b & 0x1f) as usize] as char);
    }
    code
}

fn normalize_client_ip(raw: Option<&str>) -> String {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return "unknown".to_owned();
    };
    if let Ok(ip) = trimmed.parse::<std::net::IpAddr>() {
        return ip.to_string();
    }
    let sanitized: String = trimmed
        .chars()
        .filter(|c| !c.is_control() && !c.is_whitespace())
        .take(64)
        .collect::<String>()
        .to_ascii_lowercase();
    if sanitized.is_empty() {
        "unknown".to_owned()
    } else {
        sanitized
    }
}

impl WebPairingStore {
    pub(crate) fn create(
        &self,
        id_gen: &dyn canban_types::IdGen,
        now_ms: u64,
        ttl_secs: u64,
    ) -> (String, u64) {
        let ttl_ms = ttl_secs.saturating_mul(1000);
        let expires_at = now_ms.saturating_add(ttl_ms);
        let code = generate_pair_code(id_gen);
        let code_hash = sha256_bytes(normalize_pair_code(&code).as_bytes());
        let mut guard = self.state.lock().unwrap();
        guard.entries.retain(|entry| entry.expires_at > now_ms);
        if guard.entries.len() >= MAX_PENDING_PAIR_CODES {
            let excess = guard.entries.len() + 1 - MAX_PENDING_PAIR_CODES;
            guard.entries.drain(0..excess);
        }
        guard.entries.push(PendingPairCode {
            code_hash,
            expires_at,
        });
        (code, expires_at)
    }

    pub(crate) fn consume(
        &self,
        raw_code: &str,
        client_ip: Option<&str>,
        now_ms: u64,
    ) -> PairConsumeOutcome {
        let mut guard = self.state.lock().unwrap();
        let window_start = now_ms.saturating_sub(PAIR_RATE_WINDOW_MS);

        // First prune expired pairing codes and expired rate-limit state.
        guard.entries.retain(|entry| entry.expires_at > now_ms);
        guard.global_failed_attempts.retain(|&ts| ts > window_start);
        if now_ms >= guard.global_locked_until {
            guard.global_locked_until = 0;
        }
        guard.ip_buckets.retain(|_, bucket| {
            bucket.failed_attempts.retain(|&ts| ts > window_start);
            if now_ms >= bucket.locked_until {
                bucket.locked_until = 0;
            }
            !bucket.failed_attempts.is_empty() || bucket.locked_until > now_ms
        });

        // If no active pairing code exists, fail fast without incrementing lockout counters
        // so background internet scanners cannot lock out the owner.
        if guard.entries.is_empty() {
            return PairConsumeOutcome::Invalid;
        }

        let ip_key = normalize_client_ip(client_ip);
        let ip_locked_until = guard
            .ip_buckets
            .get(&ip_key)
            .map(|b| b.locked_until)
            .unwrap_or(0);
        let effective_locked_until = guard.global_locked_until.max(ip_locked_until);
        if now_ms < effective_locked_until {
            let remaining_ms = effective_locked_until.saturating_sub(now_ms);
            return PairConsumeOutcome::RateLimited {
                retry_after_secs: remaining_ms.div_ceil(1000).max(1),
            };
        }

        let normalized = normalize_pair_code(raw_code);
        let matched_index = if normalized.is_empty() {
            None
        } else {
            let target_hash = sha256_bytes(normalized.as_bytes());
            let mut found = None;
            for (idx, entry) in guard.entries.iter().enumerate() {
                if ct_eq_32(&entry.code_hash, &target_hash) {
                    found = Some(idx);
                }
            }
            found
        };

        if let Some(idx) = matched_index {
            guard.entries.remove(idx);
            guard.ip_buckets.remove(&ip_key);
            PairConsumeOutcome::Matched
        } else {
            let mut triggered_lockout = false;
            guard.global_failed_attempts.push(now_ms);
            if guard.global_failed_attempts.len() >= PAIR_GLOBAL_MAX_FAILED_ATTEMPTS {
                guard.global_locked_until = now_ms.saturating_add(PAIR_LOCKOUT_MS);
                guard.global_failed_attempts.clear();
                triggered_lockout = true;
            }
            if !guard.ip_buckets.contains_key(&ip_key)
                && guard.ip_buckets.len() >= PAIR_MAX_IP_BUCKETS
                && let Some(oldest_key) = guard
                    .ip_buckets
                    .iter()
                    .min_by_key(|(_, b)| b.last_seen_ms)
                    .map(|(k, _)| k.clone())
            {
                guard.ip_buckets.remove(&oldest_key);
            }
            let bucket = guard.ip_buckets.entry(ip_key).or_default();
            bucket.last_seen_ms = now_ms;
            bucket.failed_attempts.push(now_ms);
            if bucket.failed_attempts.len() >= PAIR_MAX_FAILED_ATTEMPTS {
                bucket.locked_until = now_ms.saturating_add(PAIR_LOCKOUT_MS);
                bucket.failed_attempts.clear();
                triggered_lockout = true;
            }
            if triggered_lockout {
                return PairConsumeOutcome::RateLimited {
                    retry_after_secs: PAIR_LOCKOUT_MS.div_ceil(1000),
                };
            }
            PairConsumeOutcome::Invalid
        }
    }
}

impl WebPresenceStore {
    pub(crate) fn set(&self, session_id: &str, foreground: bool, now_ms: u64) {
        let mut guard = self.sessions.lock().unwrap();
        guard.insert(
            session_id.to_owned(),
            WebSessionPresence {
                foreground,
                updated_at: now_ms,
            },
        );
    }

    pub(crate) fn remove(&self, session_id: &str) {
        self.sessions.lock().unwrap().remove(session_id);
    }

    pub(crate) fn has_foreground(&self) -> bool {
        self.sessions.lock().unwrap().values().any(|p| p.foreground)
    }

    pub(crate) fn has_foreground_session(&self, session_id: &str) -> bool {
        self.sessions
            .lock()
            .unwrap()
            .get(session_id)
            .is_some_and(|p| p.foreground)
    }
}

impl AppServer {
    pub fn set_web_presence(&self, session_id: &str, foreground: bool) {
        self.transport
            .web_presence
            .set(session_id, foreground, self.now_ms());
    }

    pub fn has_foreground_web_session(&self) -> bool {
        self.transport.web_presence.has_foreground()
    }

    pub fn has_foreground_web_session_id(&self, session_id: &str) -> bool {
        self.transport
            .web_presence
            .has_foreground_session(session_id)
    }

    pub fn set_web_gateway_controller(&self, controller: Arc<dyn WebGatewayController>) {
        *self.transport.web_gateway_controller.lock().unwrap() = Some(controller);
    }

    pub fn set_cloudflare_tunnel_token(&self, token: &str) -> Result<()> {
        let trimmed = token.trim();
        ensure!(
            !trimmed.is_empty(),
            "Cloudflare Tunnel token must not be empty"
        );
        ensure!(
            !trimmed.chars().any(|c| c.is_control() || c.is_whitespace()),
            "Cloudflare Tunnel token must not contain whitespace or control characters"
        );
        let now_ms = self.now_ms();
        let fs_sync = self.platform.fs_durability == canban_context::FsDurability::Full;
        let vault_id_gen = self.vault_id_gen();
        let _ = canban_storage::vault::load_or_create_master_key_with_sync_and_id_gen(
            &self.home,
            fs_sync,
            vault_id_gen,
        )?;
        self.store.lock().unwrap().write(|db| {
            canban_storage::vault::put_with_options(
                db.conn,
                &self.home,
                canban_storage::vault::VaultKey::new(
                    VAULT_CLOUDFLARE_NAMESPACE,
                    VAULT_CLOUDFLARE_SCOPE,
                    VAULT_CLOUDFLARE_TOKEN_KEY,
                ),
                trimmed,
                now_ms,
                canban_storage::vault::VaultWriteOptions::new(fs_sync, vault_id_gen),
            )?;
            Ok(())
        })
    }

    pub fn clear_cloudflare_tunnel_token(&self) -> Result<()> {
        self.store.lock().unwrap().write(|db| {
            canban_storage::vault::delete(
                db.conn,
                VAULT_CLOUDFLARE_NAMESPACE,
                VAULT_CLOUDFLARE_SCOPE,
                VAULT_CLOUDFLARE_TOKEN_KEY,
            )?;
            Ok(())
        })
    }

    pub fn has_cloudflare_tunnel_token(&self) -> bool {
        let Ok(store) = self.store.lock() else {
            return false;
        };
        canban_storage::vault::list_meta(
            store.db().conn,
            VAULT_CLOUDFLARE_NAMESPACE,
            VAULT_CLOUDFLARE_SCOPE,
        )
        .ok()
        .is_some_and(|meta| meta.contains_key(VAULT_CLOUDFLARE_TOKEN_KEY))
    }

    pub fn load_cloudflare_tunnel_token(&self) -> Result<Option<zeroize::Zeroizing<String>>> {
        let store = self.store.lock().unwrap();
        canban_storage::vault::get(
            store.db().conn,
            &self.home,
            VAULT_CLOUDFLARE_NAMESPACE,
            VAULT_CLOUDFLARE_SCOPE,
            VAULT_CLOUDFLARE_TOKEN_KEY,
        )
    }

    pub(super) fn web_cloudflare_token_set_rpc(&self, p: Value) -> Result<Value> {
        let token = p["token"].as_str().context("token is required")?;
        self.set_cloudflare_tunnel_token(token)?;
        let ctrl = self
            .transport
            .web_gateway_controller
            .lock()
            .unwrap()
            .clone();
        if let Some(c) = ctrl {
            c.on_cloudflare_token_changed();
        }
        Ok(json!({ "configured": true }))
    }

    pub(super) fn web_cloudflare_token_clear_rpc(&self) -> Result<Value> {
        self.clear_cloudflare_tunnel_token()?;
        let ctrl = self
            .transport
            .web_gateway_controller
            .lock()
            .unwrap()
            .clone();
        if let Some(c) = ctrl {
            c.on_cloudflare_token_changed();
        }
        Ok(json!({ "configured": false }))
    }

    pub(super) fn web_server_status_rpc(&self) -> Result<Value> {
        let ctrl = self
            .transport
            .web_gateway_controller
            .lock()
            .unwrap()
            .clone();
        let status = match ctrl {
            Some(c) => c.status(),
            None => {
                let mut st = default_stopped_web_server_status();
                st.cloudflare_token_configured = self.has_cloudflare_tunnel_token();
                st
            }
        };
        Ok(serde_json::to_value(status)?)
    }

    pub(super) fn web_server_start_rpc(&self, p: Value) -> Result<Value> {
        let cfg = canban_types::WebServerStartConfig {
            port: p
                .get("port")
                .and_then(Value::as_u64)
                .and_then(|v| u16::try_from(v).ok()),
            tailscale_serve: p
                .get("tailscale_serve")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            cloudflare_tunnel: p.get("cloudflare_tunnel").and_then(Value::as_bool),
            cloudflare_url: p
                .get("cloudflare_url")
                .and_then(Value::as_str)
                .map(str::to_owned),
        };
        let ctrl = self
            .transport
            .web_gateway_controller
            .lock()
            .unwrap()
            .clone()
            .context("WebUI gateway controller is not configured on this daemon")?;
        let status = ctrl.start(cfg)?;
        Ok(serde_json::to_value(status)?)
    }

    pub(super) fn web_server_stop_rpc(&self) -> Result<Value> {
        let ctrl = self
            .transport
            .web_gateway_controller
            .lock()
            .unwrap()
            .clone();
        let status = match ctrl {
            Some(c) => c.stop()?,
            None => {
                let mut st = default_stopped_web_server_status();
                st.cloudflare_token_configured = self.has_cloudflare_tunnel_token();
                st
            }
        };
        Ok(serde_json::to_value(status)?)
    }

    pub(super) fn web_pair_create_rpc(&self, p: Value) -> Result<Value> {
        let ttl_secs = p["ttl_secs"]
            .as_u64()
            .unwrap_or(DEFAULT_PAIR_TTL_SECS)
            .clamp(MIN_PAIR_TTL_SECS, MAX_PAIR_TTL_SECS);
        let now_ms = self.now_ms();
        let (code, expires_at) =
            self.transport
                .web_pairing
                .create(self.platform.id_gen.as_ref(), now_ms, ttl_secs);
        Ok(json!({
            "code": code,
            "expires_at": expires_at,
            "ttl_secs": ttl_secs,
            "host_name": network::hostname_with(self.platform.exec_runner.as_ref()),
        }))
    }

    pub(super) fn web_pair_exchange_rpc(&self, p: Value) -> Result<Value> {
        let code = p["code"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("code is required")?;
        let device_label: String = p["device_label"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Web Browser")
            .chars()
            .take(MAX_DEVICE_LABEL_CHARS)
            .collect();
        let client_ip = p["client_ip"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let now_ms = self.now_ms();
        match self.transport.web_pairing.consume(code, client_ip, now_ms) {
            PairConsumeOutcome::Matched => {}
            PairConsumeOutcome::Invalid => bail!("Invalid or expired pairing code"),
            PairConsumeOutcome::RateLimited { retry_after_secs } => {
                bail!("Too many failed pairing attempts; retry in {retry_after_secs}s")
            }
        }
        let session_id = format!("ws_{}", self.platform.id_gen.next_id());
        let token = format!(
            "{}{}",
            self.platform.id_gen.next_token(),
            self.platform.id_gen.next_token()
        );
        let token_hash = sha256_hex(token.as_bytes());
        let session = self.store.lock().unwrap().write(|db| {
            canban_storage::web_sessions::insert(
                db.conn,
                &session_id,
                &token_hash,
                &device_label,
                now_ms,
            )
        })?;
        Ok(json!({
            "session": session,
            "token": token,
            "host_name": network::hostname_with(self.platform.exec_runner.as_ref()),
        }))
    }

    pub(super) fn web_session_verify_rpc(&self, p: Value) -> Result<Value> {
        let host_name = network::hostname_with(self.platform.exec_runner.as_ref());
        let Some(token) = p["token"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(json!({
                "authenticated": false,
                "host_name": host_name,
            }));
        };
        let touch = p["touch"].as_bool().unwrap_or(true);
        let token_hash = sha256_hex(token.as_bytes());
        let now_ms = self.now_ms();
        let session = if touch {
            self.store.lock().unwrap().write_silent(|db| {
                match canban_storage::web_sessions::find_active_by_hash(db.conn, &token_hash)? {
                    Some(mut info) => {
                        canban_storage::web_sessions::touch(db.conn, &info.id, now_ms)?;
                        info.last_seen_at = now_ms;
                        Ok(Some(info))
                    }
                    None => Ok(None),
                }
            })?
        } else {
            let store = self.store.lock().unwrap();
            canban_storage::web_sessions::find_active_by_hash(store.db().conn, &token_hash)?
        };
        match session {
            Some(info) => Ok(json!({
                "authenticated": true,
                "session": info,
                "host_name": host_name,
            })),
            None => Ok(json!({
                "authenticated": false,
                "host_name": host_name,
            })),
        }
    }

    pub(super) fn web_session_list_rpc(&self, p: Value) -> Result<Value> {
        let include_revoked = p["include_revoked"].as_bool().unwrap_or(false);
        let sessions = {
            let store = self.store.lock().unwrap();
            canban_storage::web_sessions::list(store.db().conn, include_revoked)?
        };
        Ok(json!({ "sessions": sessions }))
    }

    pub(super) fn web_session_revoke_rpc(&self, p: Value) -> Result<Value> {
        let now_ms = self.now_ms();
        let id = p["id"].as_str().map(str::trim).filter(|s| !s.is_empty());
        let token = p["token"].as_str().map(str::trim).filter(|s| !s.is_empty());
        ensure!(
            id.is_some() || token.is_some(),
            "Either id or token is required"
        );
        let (revoked, revoked_id) = self.store.lock().unwrap().write(|db| {
            let (ok, sid) = if let Some(session_id) = id {
                let ok = canban_storage::web_sessions::revoke_by_id(db.conn, session_id, now_ms)?;
                (ok, Some(session_id.to_owned()))
            } else {
                let hash = sha256_hex(token.unwrap().as_bytes());
                let found_id = canban_storage::web_sessions::find_active_by_hash(db.conn, &hash)?
                    .map(|s| s.id);
                let ok = canban_storage::web_sessions::revoke_by_hash(db.conn, &hash, now_ms)?;
                (ok, found_id)
            };
            if let Some(ref sid) = sid {
                canban_storage::web_push::delete_by_session(db.conn, sid)?;
            }
            Ok((ok, sid))
        })?;
        if let Some(sid) = revoked_id {
            self.transport.web_presence.remove(&sid);
            if revoked {
                self.emit_web_session_revoked(&sid);
            }
        }
        Ok(json!({ "revoked": revoked }))
    }

    pub(super) fn web_presence_set_rpc(&self, p: Value) -> Result<Value> {
        let session_id = p["session_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("session_id is required")?;
        let foreground = p["foreground"]
            .as_bool()
            .context("foreground boolean is required")?;
        let active = {
            let store = self.store.lock().unwrap();
            canban_storage::web_sessions::is_active(store.db().conn, session_id)?
        };
        ensure!(active, "Web session is revoked or unknown");
        self.set_web_presence(session_id, foreground);
        Ok(json!({ "ok": true }))
    }
}
