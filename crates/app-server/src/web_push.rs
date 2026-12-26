//! RFC 8030 / 8291 / 8292 Web Push delivery, VAPID ES256 signing, `aes128gcm` encryption,
//! SSRF-hardened endpoint validation, and injectable [`WebPushTransport`] for DST.

use super::*;
use anyhow::anyhow;
use base64::Engine as _;
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use ring::{
    aead, agreement, hkdf,
    rand::{SecureRandom, SystemRandom},
    signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair},
};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;
use url::{Host, Url};

const VAPID_SUBJECT: &str = "https://canban.app";
const VAPID_EXP_SECS: u64 = 12 * 60 * 60;
const WEB_PUSH_TTL_SECS: u64 = 86_400;
const MAX_CONSECUTIVE_FAILURES: u32 = 5;
const MAX_USER_AGENT_CHARS: usize = 256;
const MAX_ENDPOINT_CHARS: usize = 2048;

/// HTTP POST request produced by the Web Push sender and handed to [`WebPushTransport`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WebPushHttpRequest {
    pub endpoint: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// Outcome returned by [`WebPushTransport::send`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebPushSendOutcome {
    Delivered,
    /// HTTP 404 or 410: subscription is permanently gone and must be pruned.
    Gone,
    /// HTTP 429: push service rate-limited the request.
    RateLimited {
        retry_after_ms: Option<u64>,
    },
    /// Any other non-2xx status or network/transport failure.
    TransientError(String),
}

/// Injectable Web Push HTTP transport boundary (production uses [`UreqWebPushTransport`],
/// DST injects a deterministic fake via [`AppServer::set_web_push_transport`]).
pub trait WebPushTransport: Send + Sync {
    fn send(&self, req: WebPushHttpRequest) -> WebPushSendOutcome;
}

/// DNS resolver wrapper that rejects any resolution containing private, loopback,
/// link-local, CGNAT, or otherwise disallowed IP addresses (prevents DNS rebinding SSRF).
#[derive(Debug, Default)]
struct SafePublicResolver {
    inner: ureq::unversioned::resolver::DefaultResolver,
}

impl ureq::unversioned::resolver::Resolver for SafePublicResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> std::result::Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        let host = uri.host();
        let resolved = self.inner.resolve(uri, config, timeout)?;
        for addr in &resolved {
            if !is_resolved_push_ip_permitted(host, addr.ip()) {
                return Err(ureq::Error::Other(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "Resolved push endpoint IP address is not permitted",
                ))));
            }
        }
        Ok(resolved)
    }
}

/// Production Web Push HTTP transport backed by `ureq`.
pub struct UreqWebPushTransport {
    agent: ureq::Agent,
}

impl Default for UreqWebPushTransport {
    fn default() -> Self {
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(10)))
            .http_status_as_error(false)
            .max_redirects(0)
            .build();
        Self {
            agent: ureq::Agent::with_parts(
                config,
                ureq::unversioned::transport::DefaultConnector::default(),
                SafePublicResolver::default(),
            ),
        }
    }
}

impl WebPushTransport for UreqWebPushTransport {
    fn send(&self, req: WebPushHttpRequest) -> WebPushSendOutcome {
        let mut builder = self.agent.post(&req.endpoint);
        for (name, value) in &req.headers {
            builder = builder.header(name, value);
        }
        match builder.send(&req.body[..]) {
            Ok(mut resp) => {
                let status = resp.status().as_u16();
                match status {
                    200..=299 => WebPushSendOutcome::Delivered,
                    404 | 410 => WebPushSendOutcome::Gone,
                    429 => {
                        let retry_after_ms = resp
                            .headers()
                            .get("retry-after")
                            .and_then(|v| v.to_str().ok())
                            .and_then(|s| s.trim().parse::<u64>().ok())
                            .map(|secs| secs.saturating_mul(1000));
                        WebPushSendOutcome::RateLimited { retry_after_ms }
                    }
                    code => {
                        let detail = resp
                            .body_mut()
                            .read_to_string()
                            .ok()
                            .map(|s| s.trim().chars().take(160).collect::<String>())
                            .filter(|s| !s.is_empty());
                        let msg = match detail {
                            Some(d) => format!("HTTP {code}: {d}"),
                            None => format!("HTTP {code}"),
                        };
                        WebPushSendOutcome::TransientError(msg)
                    }
                }
            }
            Err(err) => WebPushSendOutcome::TransientError(err.to_string()),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct WebPushDeliveryStats {
    pub attempted: usize,
    pub delivered: usize,
    pub suppressed: usize,
    pub pruned: usize,
    pub failed: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct PersistedVapidKey {
    pkcs8: String,
    public_key: String,
}

pub(crate) struct VapidKeys {
    keypair: EcdsaKeyPair,
    public_key_b64: String,
}

impl VapidKeys {
    fn load_or_generate(home: &Path) -> Result<Self> {
        let path = home.join("vapid.json");
        let rng = SystemRandom::new();
        if let Ok(bytes) = std::fs::read(&path)
            && let Ok(saved) = serde_json::from_slice::<PersistedVapidKey>(&bytes)
            && let Ok(pkcs8) = decode_b64url(&saved.pkcs8)
            && let Ok(keypair) =
                EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &pkcs8, &rng)
        {
            let public_key_b64 = URL_SAFE_NO_PAD.encode(keypair.public_key().as_ref());
            return Ok(Self {
                keypair,
                public_key_b64,
            });
        }

        let pkcs8_doc = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
            .map_err(|_| anyhow!("Failed to generate VAPID P-256 keypair"))?;
        let keypair =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8_doc.as_ref(), &rng)
                .map_err(|_| anyhow!("Failed to load generated VAPID P-256 keypair"))?;
        let public_key_b64 = URL_SAFE_NO_PAD.encode(keypair.public_key().as_ref());
        let persisted = PersistedVapidKey {
            pkcs8: URL_SAFE_NO_PAD.encode(pkcs8_doc.as_ref()),
            public_key: public_key_b64.clone(),
        };
        let encoded = serde_json::to_vec_pretty(&persisted)?;
        canban_updater::atomic(&path, &encoded)?;
        Ok(Self {
            keypair,
            public_key_b64,
        })
    }

    fn public_key_b64(&self) -> &str {
        &self.public_key_b64
    }

    fn authorization_header(&self, endpoint: &str, now_ms: u64) -> Result<String> {
        let parsed = Url::parse(endpoint).context("Invalid push endpoint URL")?;
        let host = parsed.host_str().context("Push endpoint is missing host")?;
        let aud = match parsed.port() {
            Some(port) => format!("{}://{}:{}", parsed.scheme(), host, port),
            None => format!("{}://{}", parsed.scheme(), host),
        };
        let exp = (now_ms / 1000).saturating_add(VAPID_EXP_SECS);
        let header_b64 = URL_SAFE_NO_PAD.encode(r#"{"typ":"JWT","alg":"ES256"}"#);
        let claims_json = serde_json::to_vec(&json!({
            "aud": aud,
            "exp": exp,
            "sub": VAPID_SUBJECT,
        }))?;
        let claims_b64 = URL_SAFE_NO_PAD.encode(&claims_json);
        let signing_input = format!("{header_b64}.{claims_b64}");
        let rng = SystemRandom::new();
        let sig = self
            .keypair
            .sign(&rng, signing_input.as_bytes())
            .map_err(|_| anyhow!("Failed to sign VAPID JWT"))?;
        let sig_b64 = URL_SAFE_NO_PAD.encode(sig.as_ref());
        Ok(format!(
            "vapid t={signing_input}.{sig_b64}, k={}",
            self.public_key_b64
        ))
    }
}

struct HkdfOutputLen(usize);

impl hkdf::KeyType for HkdfOutputLen {
    fn len(&self) -> usize {
        self.0
    }
}

fn decode_b64url(input: &str) -> Result<Vec<u8>> {
    let trimmed = input.trim();
    URL_SAFE_NO_PAD
        .decode(trimmed)
        .or_else(|_| URL_SAFE.decode(trimmed))
        .context("Invalid base64url encoding")
}

fn is_benchmark_fake_ip_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 198 && (o[1] & 0xfe) == 18
}

fn is_trusted_web_push_host(host: &str) -> bool {
    let lower = host.trim().trim_end_matches('.').to_ascii_lowercase();
    lower == "web.push.apple.com"
        || lower.ends_with(".push.apple.com")
        || lower == "fcm.googleapis.com"
        || lower == "android.googleapis.com"
        || lower == "updates.push.services.mozilla.com"
        || lower.ends_with(".push.services.mozilla.com")
        || lower.ends_with(".notify.windows.com")
        || lower.ends_with(".push.samsungosp.com")
}

/// Checks whether a DNS-resolved IP address is permitted for a Web Push delivery target.
/// Rejects all loopback, private, link-local, CGNAT, and reserved addresses, while allowing
/// RFC 2544 `198.18.0.0/15` transparent TUN Fake-IPs strictly for known Web Push service hosts.
pub fn is_resolved_push_ip_permitted(host: Option<&str>, ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            if is_benchmark_fake_ip_v4(v4) && host.is_some_and(is_trusted_web_push_host) {
                return true;
            }
            !is_disallowed_ipv4(v4)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped()
                && is_benchmark_fake_ip_v4(v4)
                && host.is_some_and(is_trusted_web_push_host)
            {
                return true;
            }
            !is_disallowed_ipv6(v6)
        }
    }
}

fn is_disallowed_ipv4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    let is_this_network = o[0] == 0;
    let is_cgnat = o[0] == 100 && (o[1] & 0xc0) == 64;
    let is_benchmark = is_benchmark_fake_ip_v4(ip);
    let is_reserved = o[0] >= 240;
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || is_this_network
        || is_cgnat
        || is_benchmark
        || is_reserved
}

fn is_disallowed_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_disallowed_ipv4(v4);
    }
    let segs = ip.segments();
    if segs[0..6] == [0; 6] {
        let v4 = Ipv4Addr::from((u32::from(segs[6]) << 16) | u32::from(segs[7]));
        return is_disallowed_ipv4(v4);
    }
    let is_unique_local = (segs[0] & 0xfe00) == 0xfc00;
    let is_link_local = (segs[0] & 0xffc0) == 0xfe80;
    let is_nat64 = segs[0] == 0x0064
        && segs[1] == 0xff9b
        && ((segs[2] == 0 && segs[3] == 0 && segs[4] == 0 && segs[5] == 0) || segs[2] == 1);
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || is_unique_local
        || is_link_local
        || is_nat64
}

/// Builds a same-origin relative deep-link URL (`/?k=v&...`) with properly form-urlencoded query parameters.
pub(crate) fn build_deep_link(params: &[(&str, &str)]) -> String {
    if params.is_empty() {
        return "/".to_owned();
    }
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in params {
        ser.append_pair(k, v);
    }
    format!("/?{}", ser.finish())
}

/// Strictly validates a Web Push subscription endpoint to prevent SSRF:
/// requires `https://` on port 443, no userinfo, and a public non-loopback/non-private host.
pub fn validate_push_endpoint(endpoint: &str) -> Result<String> {
    let trimmed = endpoint.trim();
    ensure!(
        !trimmed.is_empty() && trimmed.len() <= MAX_ENDPOINT_CHARS,
        "Invalid push endpoint length"
    );
    let parsed = Url::parse(trimmed).context("Push endpoint must be a valid URL")?;
    ensure!(
        parsed.scheme() == "https",
        "Push endpoint must use https://"
    );
    ensure!(
        parsed.port().is_none_or(|p| p == 443),
        "Push endpoint must use default HTTPS port 443"
    );
    ensure!(
        parsed.username().is_empty() && parsed.password().is_none(),
        "Push endpoint must not include credentials"
    );
    let host = parsed.host().context("Push endpoint must include a host")?;
    match host {
        Host::Domain(domain) => {
            let lower = domain.trim_end_matches('.').to_ascii_lowercase();
            ensure!(!lower.is_empty(), "Push endpoint host is empty");
            ensure!(
                lower != "localhost"
                    && lower != "ip6-localhost"
                    && !lower.ends_with(".localhost")
                    && !lower.ends_with(".local")
                    && !lower.ends_with(".internal")
                    && lower.contains('.'),
                "Push endpoint host is not permitted"
            );
            if let Ok(ip) = lower.parse::<IpAddr>() {
                match ip {
                    IpAddr::V4(v4) => ensure!(
                        !is_disallowed_ipv4(v4),
                        "Push endpoint IP address is not permitted"
                    ),
                    IpAddr::V6(v6) => ensure!(
                        !is_disallowed_ipv6(v6),
                        "Push endpoint IP address is not permitted"
                    ),
                }
            }
        }
        Host::Ipv4(v4) => ensure!(
            !is_disallowed_ipv4(v4),
            "Push endpoint IP address is not permitted"
        ),
        Host::Ipv6(v6) => ensure!(
            !is_disallowed_ipv6(v6),
            "Push endpoint IP address is not permitted"
        ),
    }
    Ok(trimmed.to_owned())
}

fn validate_push_keys(p256dh: &str, auth: &str) -> Result<(Vec<u8>, Vec<u8>)> {
    let ua_pub = decode_b64url(p256dh).context("Invalid p256dh key encoding")?;
    ensure!(
        ua_pub.len() == 65 && ua_pub[0] == 0x04,
        "p256dh must be a 65-byte uncompressed P-256 public key"
    );
    let auth_bytes = decode_b64url(auth).context("Invalid auth secret encoding")?;
    ensure!(auth_bytes.len() == 16, "auth secret must be 16 bytes");
    Ok((ua_pub, auth_bytes))
}

/// Encrypts `plaintext` for a Web Push subscriber using RFC 8291 (`aes128gcm`).
pub fn encrypt_aes128gcm(
    ua_public: &[u8],
    auth_secret: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>> {
    ensure!(
        ua_public.len() == 65 && ua_public[0] == 0x04,
        "Invalid subscriber P-256 public key"
    );
    ensure!(auth_secret.len() == 16, "Invalid subscriber auth secret");

    let rng = SystemRandom::new();
    let mut salt = [0u8; 16];
    rng.fill(&mut salt)
        .map_err(|_| anyhow!("Failed to generate Web Push salt"))?;

    let as_private = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng)
        .map_err(|_| anyhow!("Failed to generate ephemeral P-256 key"))?;
    let as_public = as_private
        .compute_public_key()
        .map_err(|_| anyhow!("Failed to compute ephemeral P-256 public key"))?;
    let as_public_bytes = as_public.as_ref();
    ensure!(
        as_public_bytes.len() == 65,
        "Unexpected P-256 public key length"
    );

    let peer_key = agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, ua_public);
    let ecdh_secret = agreement::agree_ephemeral(as_private, &peer_key, |shared| shared.to_vec())
        .map_err(|_| anyhow!("Web Push ECDH key agreement failed"))?;

    // RFC 8291 §3.3: IKM = HKDF-Expand(HKDF-Extract(auth_secret, ecdh_secret), "WebPush: info\0" || ua_public || as_public, 32)
    let mut key_info = Vec::with_capacity(14 + 65 + 65);
    key_info.extend_from_slice(b"WebPush: info\x00");
    key_info.extend_from_slice(ua_public);
    key_info.extend_from_slice(as_public_bytes);
    let prk_key = hkdf::Salt::new(hkdf::HKDF_SHA256, auth_secret).extract(&ecdh_secret);
    let mut ikm = [0u8; 32];
    prk_key
        .expand(&[&key_info], HkdfOutputLen(32))
        .map_err(|_| anyhow!("HKDF expand IKM failed"))?
        .fill(&mut ikm)
        .map_err(|_| anyhow!("HKDF fill IKM failed"))?;

    // RFC 8188 §2.2 & §2.3: CEK (16 bytes) and Nonce (12 bytes)
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, &salt).extract(&ikm);
    let mut cek = [0u8; 16];
    prk.expand(&[b"Content-Encoding: aes128gcm\x00"], HkdfOutputLen(16))
        .map_err(|_| anyhow!("HKDF expand CEK failed"))?
        .fill(&mut cek)
        .map_err(|_| anyhow!("HKDF fill CEK failed"))?;
    let mut nonce_bytes = [0u8; 12];
    prk.expand(&[b"Content-Encoding: nonce\x00"], HkdfOutputLen(12))
        .map_err(|_| anyhow!("HKDF expand nonce failed"))?
        .fill(&mut nonce_bytes)
        .map_err(|_| anyhow!("HKDF fill nonce failed"))?;

    // Single final record: plaintext || 0x02, encrypted with AES-128-GCM.
    let mut record = Vec::with_capacity(plaintext.len() + 1 + aead::AES_128_GCM.tag_len());
    record.extend_from_slice(plaintext);
    record.push(0x02);

    let unbound = aead::UnboundKey::new(&aead::AES_128_GCM, &cek)
        .map_err(|_| anyhow!("Failed to initialize AES-128-GCM key"))?;
    let sealing_key = aead::LessSafeKey::new(unbound);
    let nonce = aead::Nonce::assume_unique_for_key(nonce_bytes);
    sealing_key
        .seal_in_place_append_tag(nonce, aead::Aad::empty(), &mut record)
        .map_err(|_| anyhow!("AES-128-GCM encryption failed"))?;

    let rs: u32 = ((plaintext.len() + 18) as u32).max(4096);
    let mut out = Vec::with_capacity(16 + 4 + 1 + 65 + record.len());
    out.extend_from_slice(&salt);
    out.extend_from_slice(&rs.to_be_bytes());
    out.push(65u8);
    out.extend_from_slice(as_public_bytes);
    out.extend_from_slice(&record);
    Ok(out)
}

pub(crate) fn build_web_push_request(
    vapid: &VapidKeys,
    sub: &WebPushSubscriptionInfo,
    message: &WebPushMessage,
    now_ms: u64,
) -> Result<WebPushHttpRequest> {
    let endpoint = validate_push_endpoint(&sub.endpoint)?;
    let (ua_pub, auth_secret) = validate_push_keys(&sub.p256dh, &sub.auth)?;
    let payload_bytes = serde_json::to_vec(message)?;
    let encrypted = encrypt_aes128gcm(&ua_pub, &auth_secret, &payload_bytes)?;
    let auth_header = vapid.authorization_header(&endpoint, now_ms)?;
    Ok(WebPushHttpRequest {
        endpoint,
        headers: vec![
            ("Authorization".to_owned(), auth_header),
            ("Content-Encoding".to_owned(), "aes128gcm".to_owned()),
            (
                "Content-Type".to_owned(),
                "application/octet-stream".to_owned(),
            ),
            ("TTL".to_owned(), WEB_PUSH_TTL_SECS.to_string()),
            ("Urgency".to_owned(), "high".to_owned()),
        ],
        body: encrypted,
    })
}

impl AppServer {
    /// Replaces the Web Push HTTP transport (used by DST to inject deterministic fakes).
    pub fn set_web_push_transport(&self, transport: Arc<dyn WebPushTransport>) {
        *self.transport.web_push_transport.lock().unwrap() = transport;
    }

    fn ensure_vapid_keys(&self) -> Result<Arc<VapidKeys>> {
        let mut guard = self.transport.vapid_keys.lock().unwrap();
        if let Some(keys) = guard.as_ref() {
            return Ok(keys.clone());
        }
        let keys = Arc::new(VapidKeys::load_or_generate(&self.home)?);
        *guard = Some(keys.clone());
        Ok(keys)
    }

    pub(super) fn web_push_vapid_public_key_rpc(&self) -> Result<Value> {
        let keys = self.ensure_vapid_keys()?;
        Ok(json!({
            "public_key": keys.public_key_b64(),
        }))
    }

    pub(super) fn web_push_subscribe_rpc(&self, p: Value) -> Result<Value> {
        let endpoint =
            validate_push_endpoint(p["endpoint"].as_str().context("endpoint is required")?)?;
        let p256dh = p["p256dh"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("p256dh is required")?;
        let auth = p["auth"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("auth is required")?;
        validate_push_keys(p256dh, auth)?;

        let session_id = p["session_id"].as_str().map(str::trim).unwrap_or_default();
        if !session_id.is_empty() {
            let active = {
                let store = self.store.lock().unwrap();
                canban_storage::web_sessions::is_active(store.db().conn, session_id)?
            };
            ensure!(active, "Web session is revoked or unknown");
        }
        let user_agent: String = p["user_agent"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .chars()
            .take(MAX_USER_AGENT_CHARS)
            .collect();
        let sub_id = format!("wps_{}", self.platform.id_gen.next_id());
        let now_ms = self.now_ms();
        let incoming = canban_types::WebPushSubscriptionInfo {
            id: sub_id,
            session_id: session_id.to_owned(),
            endpoint,
            p256dh: p256dh.to_owned(),
            auth: auth.to_owned(),
            user_agent,
            created_at: now_ms,
            last_success_at: None,
            failure_count: 0,
        };
        let sub = self
            .store
            .lock()
            .unwrap()
            .write(|db| canban_storage::web_push::upsert(db.conn, &incoming))?;
        Ok(json!({ "subscription": sub }))
    }

    pub(super) fn web_push_unsubscribe_rpc(&self, p: Value) -> Result<Value> {
        let endpoint = p["endpoint"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("endpoint is required")?;
        let session_id = p["session_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let removed = self.store.lock().unwrap().write(|db| {
            canban_storage::web_push::delete_by_endpoint(db.conn, endpoint, session_id)
        })?;
        Ok(json!({ "removed": removed }))
    }

    pub(super) fn web_push_status_rpc(&self, p: Value) -> Result<Value> {
        let session_id = p["session_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let subscriptions = {
            let store = self.store.lock().unwrap();
            canban_storage::web_push::list(store.db().conn, session_id)?
        };
        Ok(json!({
            "subscribed_count": subscriptions.len(),
            "subscriptions": subscriptions,
        }))
    }

    pub(super) fn web_push_test_rpc(&self, p: Value) -> Result<Value> {
        let session_id = p["session_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let msg = WebPushMessage {
            title: "Canban".to_owned(),
            body: "Notifications enabled".to_owned(),
            url: "/".to_owned(),
            tag: Some("canban-test".to_owned()),
        };
        let stats = self.deliver_web_push_sync(&msg, session_id, false);
        Ok(serde_json::to_value(stats)?)
    }

    /// Dispatches a Web Push notification without blocking the caller RPC.
    /// In DST (`inline_workers == true`), runs synchronously for deterministic assertions.
    pub fn dispatch_web_push(&self, message: WebPushMessage) {
        if self.platform.inline_workers {
            let _ = self.deliver_web_push_sync(&message, None, true);
            return;
        }
        let Some(server) = self.self_weak.get().and_then(std::sync::Weak::upgrade) else {
            return;
        };
        let handle = self.workers.runtime_handle.lock().unwrap().clone();
        if let Some(rt) = handle {
            rt.spawn_blocking(move || {
                let _ = server.deliver_web_push_sync(&message, None, true);
            });
        } else {
            let _ = std::thread::Builder::new()
                .name("canban-web-push".to_owned())
                .spawn(move || {
                    let _ = server.deliver_web_push_sync(&message, None, true);
                });
        }
    }

    /// Synchronously delivers a Web Push notification to matching subscriptions.
    /// Applies foreground suppression when `suppress_foreground` is `true`.
    pub(crate) fn deliver_web_push_sync(
        &self,
        message: &WebPushMessage,
        session_filter: Option<&str>,
        suppress_foreground: bool,
    ) -> WebPushDeliveryStats {
        let mut stats = WebPushDeliveryStats::default();
        let subs = {
            let store = self.store.lock().unwrap();
            match canban_storage::web_push::list(store.db().conn, session_filter) {
                Ok(list) => list,
                Err(_) => return stats,
            }
        };
        if subs.is_empty() {
            return stats;
        }
        let Ok(vapid) = self.ensure_vapid_keys() else {
            return stats;
        };
        let transport = self.transport.web_push_transport.lock().unwrap().clone();

        for sub in subs {
            if suppress_foreground
                && !sub.session_id.is_empty()
                && self.has_foreground_web_session_id(&sub.session_id)
            {
                stats.suppressed += 1;
                continue;
            }
            stats.attempted += 1;
            let now_ms = self.now_ms();
            let req = match build_web_push_request(&vapid, &sub, message, now_ms) {
                Ok(req) => req,
                Err(err) => {
                    stats.failed += 1;
                    stats.last_error = Some(err.to_string());
                    eprintln!("Canban web push ({}): build failed: {err}", sub.id);
                    if self
                        .store
                        .lock()
                        .unwrap()
                        .write(|db| {
                            canban_storage::web_push::record_failure_and_prune(
                                db.conn,
                                &sub.id,
                                MAX_CONSECUTIVE_FAILURES,
                            )
                        })
                        .unwrap_or(false)
                    {
                        stats.pruned += 1;
                    }
                    continue;
                }
            };
            match transport.send(req) {
                WebPushSendOutcome::Delivered => {
                    stats.delivered += 1;
                    let delivered_at = self.now_ms();
                    let _ = self.store.lock().unwrap().write(|db| {
                        canban_storage::web_push::mark_success(db.conn, &sub.id, delivered_at)
                    });
                }
                WebPushSendOutcome::Gone => {
                    stats.pruned += 1;
                    let _ = self
                        .store
                        .lock()
                        .unwrap()
                        .write(|db| canban_storage::web_push::delete_by_id(db.conn, &sub.id));
                }
                WebPushSendOutcome::RateLimited { retry_after_ms } => {
                    stats.failed += 1;
                    let msg = match retry_after_ms {
                        Some(ms) => format!("Rate limited (retry in {}s)", ms / 1000),
                        None => "Rate limited by push service".to_owned(),
                    };
                    eprintln!("Canban web push ({}): {msg}", sub.id);
                    stats.last_error = Some(msg);
                }
                WebPushSendOutcome::TransientError(err) => {
                    stats.failed += 1;
                    eprintln!("Canban web push ({}): delivery failed: {err}", sub.id);
                    stats.last_error = Some(err);
                    if self
                        .store
                        .lock()
                        .unwrap()
                        .write(|db| {
                            canban_storage::web_push::record_failure_and_prune(
                                db.conn,
                                &sub.id,
                                MAX_CONSECUTIVE_FAILURES,
                            )
                        })
                        .unwrap_or(false)
                    {
                        stats.pruned += 1;
                    }
                }
            }
        }
        stats
    }
}
