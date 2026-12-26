//! Persisted Web Push subscriptions associated with paired browser/PWA sessions.

use anyhow::Result;
use canban_types::WebPushSubscriptionInfo;
use rusqlite::{Connection, OptionalExtension, Row, params};

fn map_row(row: &Row<'_>) -> rusqlite::Result<WebPushSubscriptionInfo> {
    Ok(WebPushSubscriptionInfo {
        id: row.get(0)?,
        session_id: row.get(1)?,
        endpoint: row.get(2)?,
        p256dh: row.get(3)?,
        auth: row.get(4)?,
        user_agent: row.get(5)?,
        created_at: row.get::<_, i64>(6)?.max(0) as u64,
        last_success_at: row.get::<_, Option<i64>>(7)?.map(|v| v.max(0) as u64),
        failure_count: row.get::<_, i64>(8)?.max(0) as u32,
    })
}

/// Inserts or updates a Web Push subscription keyed by `endpoint`.
pub fn upsert(
    conn: &Connection,
    subscription: &WebPushSubscriptionInfo,
) -> Result<WebPushSubscriptionInfo> {
    let ts = subscription.created_at as i64;
    let existing_owner: Option<String> = conn
        .query_row(
            "SELECT session_id FROM web_push_subscriptions WHERE endpoint = ?1",
            params![subscription.endpoint],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(owner) = existing_owner
        && owner != subscription.session_id
    {
        anyhow::bail!("Push endpoint is already registered to another session");
    }
    conn.execute(
        "INSERT INTO web_push_subscriptions(\
            id, session_id, endpoint, p256dh, auth, user_agent, created_at, last_success_at, failure_count\
         ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, 0) \
         ON CONFLICT(endpoint) DO UPDATE SET \
            p256dh = excluded.p256dh, \
            auth = excluded.auth, \
            user_agent = excluded.user_agent, \
            failure_count = 0",
        params![
            subscription.id,
            subscription.session_id,
            subscription.endpoint,
            subscription.p256dh,
            subscription.auth,
            subscription.user_agent,
            ts
        ],
    )?;
    let row = conn.query_row(
        "SELECT id, session_id, endpoint, p256dh, auth, user_agent, created_at, last_success_at, failure_count \
         FROM web_push_subscriptions WHERE endpoint = ?1",
        params![subscription.endpoint],
        map_row,
    )?;
    Ok(row)
}

/// Lists Web Push subscriptions, optionally filtered to a single `session_id`.
pub fn list(conn: &Connection, session_id: Option<&str>) -> Result<Vec<WebPushSubscriptionInfo>> {
    let mut out = Vec::new();
    if let Some(sid) = session_id {
        let mut stmt = conn.prepare(
            "SELECT id, session_id, endpoint, p256dh, auth, user_agent, created_at, last_success_at, failure_count \
             FROM web_push_subscriptions \
             WHERE session_id = ?1 \
             ORDER BY created_at DESC, id ASC",
        )?;
        let rows = stmt.query_map(params![sid], map_row)?;
        for row in rows {
            out.push(row?);
        }
    } else {
        let mut stmt = conn.prepare(
            "SELECT id, session_id, endpoint, p256dh, auth, user_agent, created_at, last_success_at, failure_count \
             FROM web_push_subscriptions \
             ORDER BY created_at DESC, id ASC",
        )?;
        let rows = stmt.query_map([], map_row)?;
        for row in rows {
            out.push(row?);
        }
    }
    Ok(out)
}

/// Deletes a subscription by `endpoint` (optionally scoped to `session_id`).
pub fn delete_by_endpoint(
    conn: &Connection,
    endpoint: &str,
    session_id: Option<&str>,
) -> Result<bool> {
    let changed = if let Some(sid) = session_id {
        conn.execute(
            "DELETE FROM web_push_subscriptions WHERE endpoint = ?1 AND session_id = ?2",
            params![endpoint, sid],
        )?
    } else {
        conn.execute(
            "DELETE FROM web_push_subscriptions WHERE endpoint = ?1",
            params![endpoint],
        )?
    };
    Ok(changed > 0)
}

/// Deletes a subscription by primary `id`.
pub fn delete_by_id(conn: &Connection, id: &str) -> Result<bool> {
    let changed = conn.execute(
        "DELETE FROM web_push_subscriptions WHERE id = ?1",
        params![id],
    )?;
    Ok(changed > 0)
}

/// Deletes all subscriptions owned by a given `session_id` (e.g. on session revoke).
pub fn delete_by_session(conn: &Connection, session_id: &str) -> Result<usize> {
    let changed = conn.execute(
        "DELETE FROM web_push_subscriptions WHERE session_id = ?1",
        params![session_id],
    )?;
    Ok(changed)
}

/// Records a successful push delivery, resetting `failure_count` to 0.
pub fn mark_success(conn: &Connection, id: &str, now_ms: u64) -> Result<()> {
    conn.execute(
        "UPDATE web_push_subscriptions SET last_success_at = ?2, failure_count = 0 WHERE id = ?1",
        params![id, now_ms as i64],
    )?;
    Ok(())
}

/// Increments `failure_count` for a subscription and prunes it if it reaches `max_failures`.
/// Returns `true` when the subscription was pruned.
pub fn record_failure_and_prune(conn: &Connection, id: &str, max_failures: u32) -> Result<bool> {
    conn.execute(
        "UPDATE web_push_subscriptions SET failure_count = failure_count + 1 WHERE id = ?1",
        params![id],
    )?;
    let count: Option<i64> = conn
        .query_row(
            "SELECT failure_count FROM web_push_subscriptions WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(c) = count
        && c >= i64::from(max_failures.max(1))
    {
        conn.execute(
            "DELETE FROM web_push_subscriptions WHERE id = ?1",
            params![id],
        )?;
        return Ok(true);
    }
    Ok(false)
}
