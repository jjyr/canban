//! Persisted browser/PWA web session storage (stores only SHA-256 token digests).

use anyhow::Result;
use canban_types::WebSessionInfo;
use rusqlite::{Connection, OptionalExtension, Row, params};

fn map_row(row: &Row<'_>) -> rusqlite::Result<WebSessionInfo> {
    Ok(WebSessionInfo {
        id: row.get(0)?,
        device_label: row.get(1)?,
        created_at: row.get::<_, i64>(2)?.max(0) as u64,
        last_seen_at: row.get::<_, i64>(3)?.max(0) as u64,
        revoked_at: row.get::<_, Option<i64>>(4)?.map(|v| v.max(0) as u64),
    })
}

/// Inserts a newly paired web session row. `token_hash` MUST be a hex SHA-256 digest.
pub fn insert(
    conn: &Connection,
    id: &str,
    token_hash: &str,
    device_label: &str,
    now_ms: u64,
) -> Result<WebSessionInfo> {
    let ts = now_ms as i64;
    conn.execute(
        "INSERT INTO web_sessions(id, token_hash, device_label, created_at, last_seen_at, revoked_at) \
         VALUES(?1, ?2, ?3, ?4, ?5, NULL)",
        params![id, token_hash, device_label, ts, ts],
    )?;
    Ok(WebSessionInfo {
        id: id.to_owned(),
        device_label: device_label.to_owned(),
        created_at: now_ms,
        last_seen_at: now_ms,
        revoked_at: None,
    })
}

/// Finds an active (non-revoked) web session by its hex SHA-256 `token_hash`.
pub fn find_active_by_hash(conn: &Connection, token_hash: &str) -> Result<Option<WebSessionInfo>> {
    let row = conn
        .query_row(
            "SELECT id, device_label, created_at, last_seen_at, revoked_at \
             FROM web_sessions \
             WHERE token_hash = ?1 AND revoked_at IS NULL",
            params![token_hash],
            map_row,
        )
        .optional()?;
    Ok(row)
}

/// Updates `last_seen_at` for an active web session.
pub fn touch(conn: &Connection, id: &str, now_ms: u64) -> Result<()> {
    conn.execute(
        "UPDATE web_sessions SET last_seen_at = ?2 WHERE id = ?1 AND revoked_at IS NULL",
        params![id, now_ms as i64],
    )?;
    Ok(())
}

/// Lists persisted web sessions ordered by most recently seen first.
pub fn list(conn: &Connection, include_revoked: bool) -> Result<Vec<WebSessionInfo>> {
    let sql = if include_revoked {
        "SELECT id, device_label, created_at, last_seen_at, revoked_at \
         FROM web_sessions \
         ORDER BY last_seen_at DESC, created_at DESC, id ASC"
    } else {
        "SELECT id, device_label, created_at, last_seen_at, revoked_at \
         FROM web_sessions \
         WHERE revoked_at IS NULL \
         ORDER BY last_seen_at DESC, created_at DESC, id ASC"
    };
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([], map_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// Revokes an active web session by its session ID. Returns `true` if a row was updated.
pub fn revoke_by_id(conn: &Connection, id: &str, now_ms: u64) -> Result<bool> {
    let changed = conn.execute(
        "UPDATE web_sessions SET revoked_at = ?2 WHERE id = ?1 AND revoked_at IS NULL",
        params![id, now_ms as i64],
    )?;
    Ok(changed > 0)
}

/// Revokes an active web session by its hex SHA-256 `token_hash`. Returns `true` if a row was updated.
pub fn revoke_by_hash(conn: &Connection, token_hash: &str, now_ms: u64) -> Result<bool> {
    let changed = conn.execute(
        "UPDATE web_sessions SET revoked_at = ?2 WHERE token_hash = ?1 AND revoked_at IS NULL",
        params![token_hash, now_ms as i64],
    )?;
    Ok(changed > 0)
}

/// Returns `true` when a web session with `id` exists and has not been revoked.
pub fn is_active(conn: &Connection, id: &str) -> Result<bool> {
    let active: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM web_sessions WHERE id = ?1 AND revoked_at IS NULL)",
        params![id],
        |r| r.get(0),
    )?;
    Ok(active)
}
