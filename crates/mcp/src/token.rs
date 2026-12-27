use std::collections::BTreeMap;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};

use crate::policy::{McpResourceRef, McpSourceTrust};

/// Kind of actor authenticated by an MCP session token.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum McpActorKind {
    #[default]
    Bot,
    WorkflowAgent,
    CardAgent,
    ReviewRunner,
    System,
}

/// Scoped authorization claims bound to a process-scoped MCP session token.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpTokenClaims {
    pub actor_kind: McpActorKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_ref: Option<McpResourceRef>,
    #[serde(default)]
    pub source_trust: McpSourceTrust,
    #[serde(default)]
    pub enabled_toolsets: Vec<String>,
    pub issued_at: i64,
    /// Optional hard expiration timestamp (ms since epoch). `None` means the token is bound
    /// strictly to its owning process/session lifecycle and revoked explicitly on exit/eviction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
}

impl McpTokenClaims {
    /// Returns `true` when the token carries an explicit expiration timestamp that has passed at
    /// `now_ms`. Tokens with `expires_at: None` never expire by wall/sim clock and are revoked
    /// explicitly when their owning session terminates.
    pub fn is_expired(&self, now_ms: i64) -> bool {
        self.expires_at.is_some_and(|exp| now_ms >= exp)
    }

    /// Returns `true` if `toolset` is explicitly allowed by these claims.
    pub fn allows_toolset(&self, toolset: &str) -> bool {
        self.enabled_toolsets
            .iter()
            .any(|allowed| allowed == toolset)
    }
}

/// Errors produced when verifying a raw bearer token against [`McpTokenStore`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenVerifyError {
    MissingOrEmpty,
    Unknown,
    Expired,
}

impl std::fmt::Display for TokenVerifyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingOrEmpty => write!(f, "MCP token is missing or empty"),
            Self::Unknown => write!(f, "MCP token is invalid or revoked"),
            Self::Expired => write!(f, "MCP token has expired"),
        }
    }
}

impl std::error::Error for TokenVerifyError {}

#[derive(Clone, Debug)]
struct StoredTokenEntry {
    session_id: String,
    claims: McpTokenClaims,
}

/// Instance-scoped in-memory registry mapping SHA-256 token digests to [`McpTokenClaims`].
///
/// Raw tokens are never stored in memory or logged. Revoking a session removes all tokens
/// associated with that session immediately.
#[derive(Clone, Debug, Default)]
pub struct McpTokenStore {
    entries: BTreeMap<String, StoredTokenEntry>,
}

impl McpTokenStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a raw token by storing only its SHA-256 hex digest.
    /// Returns the stored hex digest.
    pub fn register_token(
        &mut self,
        raw_token: &str,
        session_id: impl Into<String>,
        claims: McpTokenClaims,
    ) -> Result<String> {
        let trimmed = raw_token.trim();
        if trimmed.is_empty() {
            bail!("cannot register an empty MCP token");
        }
        let session_id = session_id.into();
        if session_id.trim().is_empty() {
            bail!("cannot register an MCP token with an empty session_id");
        }
        let digest = hash_token(trimmed);
        self.entries
            .insert(digest.clone(), StoredTokenEntry { session_id, claims });
        Ok(digest)
    }

    /// Verifies `raw_token` at `now_ms`, returning its claims if valid and unexpired.
    pub fn verify(
        &self,
        raw_token: &str,
        now_ms: i64,
    ) -> std::result::Result<&McpTokenClaims, TokenVerifyError> {
        let trimmed = raw_token.trim();
        if trimmed.is_empty() {
            return Err(TokenVerifyError::MissingOrEmpty);
        }
        let digest = hash_token(trimmed);
        let Some((stored_digest, entry)) = self.entries.get_key_value(&digest) else {
            return Err(TokenVerifyError::Unknown);
        };
        if !constant_time_eq(stored_digest.as_bytes(), digest.as_bytes()) {
            return Err(TokenVerifyError::Unknown);
        }
        if entry.claims.is_expired(now_ms) {
            return Err(TokenVerifyError::Expired);
        }
        Ok(&entry.claims)
    }

    /// Revokes all tokens bound to `session_id` and returns the number removed.
    pub fn revoke_by_session(&mut self, session_id: &str) -> usize {
        let before = self.entries.len();
        self.entries
            .retain(|_, entry| entry.session_id != session_id);
        before - self.entries.len()
    }

    /// Revokes a single token by its raw value.
    pub fn revoke_by_token(&mut self, raw_token: &str) -> bool {
        let trimmed = raw_token.trim();
        if trimmed.is_empty() {
            return false;
        }
        let digest = hash_token(trimmed);
        self.entries.remove(&digest).is_some()
    }

    /// Removes all tokens expired at `now_ms` and returns the number removed.
    pub fn prune_expired(&mut self, now_ms: i64) -> usize {
        let before = self.entries.len();
        self.entries
            .retain(|_, entry| !entry.claims.is_expired(now_ms));
        before - self.entries.len()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Computes the lowercase hex-encoded SHA-256 digest of `raw_token`.
pub fn hash_token(raw_token: &str) -> String {
    let digest = sha256(raw_token.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Constant-time comparison of `raw_token`'s SHA-256 digest against `expected_hex_hash`.
pub fn verify_token_hash(raw_token: &str, expected_hex_hash: &str) -> bool {
    if raw_token.is_empty() || expected_hex_hash.len() != 64 {
        return false;
    }
    let actual = hash_token(raw_token);
    constant_time_eq(actual.as_bytes(), expected_hex_hash.as_bytes())
}

/// Constant-time byte-slice equality comparison.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// Pure-Rust FIPS 180-4 SHA-256 implementation so `canban-mcp` remains a zero-extra-dep leaf crate.
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (slot, word_bytes) in w.iter_mut().take(16).zip(chunk.as_chunks::<4>().0) {
            *slot = u32::from_be_bytes(*word_bytes);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}
