//! SQLite CRUD for external channel accounts, bindings, offsets, pairings, and ambient message buffers.

use crate::Db;
use anyhow::Result;
use canban_bots::{
    ChannelAccountStatus, ChannelAccountSummary, ChannelBinding, ChannelBindingKind,
    ChannelPlatform, ChannelPolicyConfig, PairingRequest, PairingStatus,
};
use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

/// Persisted ambient group message waiting to be drained into the next triggered Bot turn.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChannelAmbientMessage {
    pub id: i64,
    pub account_id: String,
    pub chat_id: String,
    pub topic_id: Option<String>,
    pub update_id: i64,
    pub sender_label: String,
    pub text: String,
    pub received_at: u64,
}

const CHANNEL_ACCOUNT_COLS: &str = "id, platform, name, bot_username, bot_user_id, token_hint, \
    app_id, app_token_hint, app_secret_hint, \
    default_bot_id, policy_json, status, last_error, enabled, created_at, updated_at";

const CHANNEL_BINDING_COLS: &str = "id, account_id, bot_id, kind, chat_id, topic_id, chat_title, \
    policy_override_json, enabled, created_at, updated_at";

const CHANNEL_PAIRING_COLS: &str = "id, account_id, platform, peer_user_id, peer_chat_id, \
    peer_username, peer_display_name, code, status, expires_at, created_at, resolved_at";

fn channel_account_from_row(row: &Row<'_>) -> rusqlite::Result<ChannelAccountSummary> {
    let platform_raw: String = row.get(1)?;
    let policy_raw: String = row.get(10)?;
    let status_raw: String = row.get(11)?;
    let enabled_i: i64 = row.get(13)?;
    let created_at: i64 = row.get(14)?;
    let updated_at: i64 = row.get(15)?;
    let policy: ChannelPolicyConfig = serde_json::from_str(&policy_raw).unwrap_or_default();
    Ok(ChannelAccountSummary {
        id: row.get(0)?,
        platform: ChannelPlatform::from_str_lossy(&platform_raw),
        name: row.get(2)?,
        bot_username: row.get(3)?,
        bot_user_id: row.get(4)?,
        token_hint: row.get(5)?,
        app_id: row.get(6)?,
        app_token_hint: row.get(7)?,
        app_secret_hint: row.get(8)?,
        default_bot_id: row.get(9)?,
        policy,
        status: ChannelAccountStatus::from_str_lossy(&status_raw),
        last_error: row.get(12)?,
        enabled: enabled_i != 0,
        created_at: created_at.max(0) as u64,
        updated_at: updated_at.max(0) as u64,
    })
}

fn channel_binding_from_row(row: &Row<'_>) -> rusqlite::Result<ChannelBinding> {
    let kind_raw: String = row.get(3)?;
    let policy_override_raw: Option<String> = row.get(7)?;
    let enabled_i: i64 = row.get(8)?;
    let created_at: i64 = row.get(9)?;
    let updated_at: i64 = row.get(10)?;
    let policy_override: Option<ChannelPolicyConfig> = policy_override_raw
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok());
    Ok(ChannelBinding {
        id: row.get(0)?,
        account_id: row.get(1)?,
        bot_id: row.get(2)?,
        kind: ChannelBindingKind::from_str_lossy(&kind_raw),
        chat_id: row.get(4)?,
        topic_id: row.get(5)?,
        chat_title: row.get(6)?,
        policy_override,
        enabled: enabled_i != 0,
        created_at: created_at.max(0) as u64,
        updated_at: updated_at.max(0) as u64,
    })
}

fn channel_pairing_from_row(row: &Row<'_>) -> rusqlite::Result<PairingRequest> {
    let platform_raw: String = row.get(2)?;
    let status_raw: String = row.get(8)?;
    let expires_at: i64 = row.get(9)?;
    let created_at: i64 = row.get(10)?;
    let resolved_at: Option<i64> = row.get(11)?;
    Ok(PairingRequest {
        id: row.get(0)?,
        account_id: row.get(1)?,
        platform: ChannelPlatform::from_str_lossy(&platform_raw),
        peer_user_id: row.get(3)?,
        peer_chat_id: row.get(4)?,
        peer_username: row.get(5)?,
        peer_display_name: row.get(6)?,
        code: row.get(7)?,
        status: PairingStatus::from_str_lossy(&status_raw),
        expires_at: expires_at.max(0) as u64,
        created_at: created_at.max(0) as u64,
        resolved_at: resolved_at.map(|v| v.max(0) as u64),
    })
}

fn ambient_message_from_row(row: &Row<'_>) -> rusqlite::Result<ChannelAmbientMessage> {
    let received_at: i64 = row.get(7)?;
    Ok(ChannelAmbientMessage {
        id: row.get(0)?,
        account_id: row.get(1)?,
        chat_id: row.get(2)?,
        topic_id: row.get(3)?,
        update_id: row.get(4)?,
        sender_label: row.get(5)?,
        text: row.get(6)?,
        received_at: received_at.max(0) as u64,
    })
}

impl Db<'_> {
    // --- Channel Accounts ---

    pub fn list_channel_accounts(&self) -> Result<Vec<ChannelAccountSummary>> {
        let mut q = self.conn.prepare(&format!(
            "SELECT {CHANNEL_ACCOUNT_COLS} FROM channel_accounts \
             ORDER BY created_at ASC, id ASC"
        ))?;
        let rows = q.query_map([], channel_account_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn get_channel_account(&self, id: &str) -> Result<Option<ChannelAccountSummary>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {CHANNEL_ACCOUNT_COLS} FROM channel_accounts WHERE id = ?1"),
                [id],
                channel_account_from_row,
            )
            .optional()?)
    }

    pub fn save_channel_account(&self, account: &ChannelAccountSummary) -> Result<()> {
        let policy_json = serde_json::to_string(&account.policy)?;
        self.conn.execute(
            "INSERT INTO channel_accounts(\
                id, platform, name, bot_username, bot_user_id, token_hint, \
                app_id, app_token_hint, app_secret_hint, default_bot_id,\
                policy_json, status, last_error, enabled, created_at, updated_at\
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16) \
             ON CONFLICT(id) DO UPDATE SET \
                platform=excluded.platform,\
                name=excluded.name,\
                bot_username=excluded.bot_username,\
                bot_user_id=excluded.bot_user_id,\
                token_hint=excluded.token_hint,\
                app_id=excluded.app_id,\
                app_token_hint=excluded.app_token_hint,\
                app_secret_hint=excluded.app_secret_hint,\
                default_bot_id=excluded.default_bot_id,\
                policy_json=excluded.policy_json,\
                status=excluded.status,\
                last_error=excluded.last_error,\
                enabled=excluded.enabled,\
                updated_at=excluded.updated_at",
            params![
                account.id,
                account.platform.as_str(),
                account.name,
                account.bot_username,
                account.bot_user_id,
                account.token_hint,
                account.app_id,
                account.app_token_hint,
                account.app_secret_hint,
                account.default_bot_id,
                policy_json,
                account.status.as_str(),
                account.last_error,
                i64::from(account.enabled),
                account.created_at as i64,
                account.updated_at as i64,
            ],
        )?;
        Ok(())
    }

    pub fn delete_channel_account(&self, id: &str) -> Result<bool> {
        let changed = self
            .conn
            .execute("DELETE FROM channel_accounts WHERE id = ?1", [id])?;
        Ok(changed > 0)
    }

    // --- Channel Bindings ---

    pub fn list_channel_bindings(
        &self,
        account_id: Option<&str>,
        bot_id: Option<&str>,
    ) -> Result<Vec<ChannelBinding>> {
        match (account_id, bot_id) {
            (Some(aid), Some(bid)) => {
                let mut q = self.conn.prepare(&format!(
                    "SELECT {CHANNEL_BINDING_COLS} FROM channel_bindings \
                     WHERE account_id = ?1 AND bot_id = ?2 \
                     ORDER BY created_at ASC, id ASC"
                ))?;
                let rows = q.query_map(params![aid, bid], channel_binding_from_row)?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            }
            (Some(aid), None) => {
                let mut q = self.conn.prepare(&format!(
                    "SELECT {CHANNEL_BINDING_COLS} FROM channel_bindings \
                     WHERE account_id = ?1 \
                     ORDER BY created_at ASC, id ASC"
                ))?;
                let rows = q.query_map([aid], channel_binding_from_row)?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            }
            (None, Some(bid)) => {
                let mut q = self.conn.prepare(&format!(
                    "SELECT {CHANNEL_BINDING_COLS} FROM channel_bindings \
                     WHERE bot_id = ?1 \
                     ORDER BY created_at ASC, id ASC"
                ))?;
                let rows = q.query_map([bid], channel_binding_from_row)?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            }
            (None, None) => {
                let mut q = self.conn.prepare(&format!(
                    "SELECT {CHANNEL_BINDING_COLS} FROM channel_bindings \
                     ORDER BY created_at ASC, id ASC"
                ))?;
                let rows = q.query_map([], channel_binding_from_row)?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            }
        }
    }

    pub fn get_channel_binding(&self, id: &str) -> Result<Option<ChannelBinding>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {CHANNEL_BINDING_COLS} FROM channel_bindings WHERE id = ?1"),
                [id],
                channel_binding_from_row,
            )
            .optional()?)
    }

    pub fn upsert_channel_binding(&self, binding: &ChannelBinding) -> Result<ChannelBinding> {
        let policy_override_json = binding
            .policy_override
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;

        // Check if an existing binding occupies the same unique target tuple under a different ID.
        let existing_target_id: Option<String> = self
            .conn
            .query_row(
                "SELECT id FROM channel_bindings \
                 WHERE account_id = ?1 AND kind = ?2 \
                   AND COALESCE(chat_id, '') = COALESCE(?3, '') \
                   AND COALESCE(topic_id, '') = COALESCE(?4, '')",
                params![
                    binding.account_id,
                    binding.kind.as_str(),
                    binding.chat_id,
                    binding.topic_id
                ],
                |r| r.get(0),
            )
            .optional()?;

        let mut effective = binding.clone();
        if let Some(existing_id) = existing_target_id
            && existing_id != effective.id
        {
            effective.id = existing_id;
        }

        self.conn.execute(
            "INSERT INTO channel_bindings(\
                id, account_id, bot_id, kind, chat_id, topic_id, chat_title,\
                policy_override_json, enabled, created_at, updated_at\
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11) \
             ON CONFLICT(id) DO UPDATE SET \
                account_id=excluded.account_id,\
                bot_id=excluded.bot_id,\
                kind=excluded.kind,\
                chat_id=excluded.chat_id,\
                topic_id=excluded.topic_id,\
                chat_title=excluded.chat_title,\
                policy_override_json=excluded.policy_override_json,\
                enabled=excluded.enabled,\
                updated_at=excluded.updated_at",
            params![
                effective.id,
                effective.account_id,
                effective.bot_id,
                effective.kind.as_str(),
                effective.chat_id,
                effective.topic_id,
                effective.chat_title,
                policy_override_json,
                i64::from(effective.enabled),
                effective.created_at as i64,
                effective.updated_at as i64,
            ],
        )?;
        Ok(effective)
    }

    pub fn delete_channel_binding(&self, id: &str) -> Result<bool> {
        let changed = self
            .conn
            .execute("DELETE FROM channel_bindings WHERE id = ?1", [id])?;
        Ok(changed > 0)
    }

    // --- Channel Offsets ---

    pub fn get_channel_offset(&self, account_id: &str) -> Result<Option<i64>> {
        Ok(self
            .conn
            .query_row(
                "SELECT last_update_id FROM channel_offsets WHERE account_id = ?1",
                [account_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn set_channel_offset(
        &self,
        account_id: &str,
        last_update_id: i64,
        updated_at: u64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO channel_offsets(account_id, last_update_id, updated_at) \
             VALUES(?1, ?2, ?3) \
             ON CONFLICT(account_id) DO UPDATE SET \
                last_update_id = MAX(channel_offsets.last_update_id, excluded.last_update_id), \
                updated_at = excluded.updated_at",
            params![account_id, last_update_id, updated_at as i64],
        )?;
        Ok(())
    }

    // --- Channel Pairings ---

    pub fn list_channel_pairings(
        &self,
        account_id: Option<&str>,
        status: Option<PairingStatus>,
        limit: usize,
    ) -> Result<Vec<PairingRequest>> {
        let capped = limit.clamp(1, 500) as i64;
        match (account_id, status) {
            (Some(aid), Some(st)) => {
                let mut q = self.conn.prepare(&format!(
                    "SELECT {CHANNEL_PAIRING_COLS} FROM channel_pairings \
                     WHERE account_id = ?1 AND status = ?2 \
                     ORDER BY created_at DESC, id ASC LIMIT ?3"
                ))?;
                let rows =
                    q.query_map(params![aid, st.as_str(), capped], channel_pairing_from_row)?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            }
            (Some(aid), None) => {
                let mut q = self.conn.prepare(&format!(
                    "SELECT {CHANNEL_PAIRING_COLS} FROM channel_pairings \
                     WHERE account_id = ?1 \
                     ORDER BY CASE WHEN status = 'pending' THEN 0 ELSE 1 END, created_at DESC, id ASC \
                     LIMIT ?2"
                ))?;
                let rows = q.query_map(params![aid, capped], channel_pairing_from_row)?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            }
            (None, Some(st)) => {
                let mut q = self.conn.prepare(&format!(
                    "SELECT {CHANNEL_PAIRING_COLS} FROM channel_pairings \
                     WHERE status = ?1 \
                     ORDER BY created_at DESC, id ASC LIMIT ?2"
                ))?;
                let rows = q.query_map(params![st.as_str(), capped], channel_pairing_from_row)?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            }
            (None, None) => {
                let mut q = self.conn.prepare(&format!(
                    "SELECT {CHANNEL_PAIRING_COLS} FROM channel_pairings \
                     ORDER BY CASE WHEN status = 'pending' THEN 0 ELSE 1 END, created_at DESC, id ASC \
                     LIMIT ?1"
                ))?;
                let rows = q.query_map([capped], channel_pairing_from_row)?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            }
        }
    }

    /// Bounded projection for `Snapshot.channel_pairings`: all pending pairings plus at most
    /// `recent_limit` recently resolved/expired pairings.
    pub fn list_snapshot_channel_pairings(
        &self,
        recent_limit: usize,
    ) -> Result<Vec<PairingRequest>> {
        let mut out = self.list_channel_pairings(None, Some(PairingStatus::Pending), 200)?;
        let capped_recent = recent_limit.min(200) as i64;
        if capped_recent > 0 {
            let mut q = self.conn.prepare(&format!(
                "SELECT {CHANNEL_PAIRING_COLS} FROM channel_pairings \
                 WHERE status != 'pending' \
                 ORDER BY COALESCE(resolved_at, created_at) DESC, id ASC LIMIT ?1"
            ))?;
            let rows = q.query_map([capped_recent], channel_pairing_from_row)?;
            for row in rows {
                out.push(row?);
            }
        }
        Ok(out)
    }

    pub fn get_channel_pairing(&self, id: &str) -> Result<Option<PairingRequest>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {CHANNEL_PAIRING_COLS} FROM channel_pairings WHERE id = ?1"),
                [id],
                channel_pairing_from_row,
            )
            .optional()?)
    }

    pub fn find_pending_pairing_by_code(
        &self,
        account_id: Option<&str>,
        code: &str,
    ) -> Result<Option<PairingRequest>> {
        let normalized = code.trim().replace('-', "").to_ascii_uppercase();
        if let Some(aid) = account_id {
            Ok(self
                .conn
                .query_row(
                    &format!(
                        "SELECT {CHANNEL_PAIRING_COLS} FROM channel_pairings \
                         WHERE account_id = ?1 AND UPPER(REPLACE(code, '-', '')) = ?2 AND status = 'pending' \
                         ORDER BY created_at DESC LIMIT 1"
                    ),
                    params![aid, normalized],
                    channel_pairing_from_row,
                )
                .optional()?)
        } else {
            Ok(self
                .conn
                .query_row(
                    &format!(
                        "SELECT {CHANNEL_PAIRING_COLS} FROM channel_pairings \
                         WHERE UPPER(REPLACE(code, '-', '')) = ?1 AND status = 'pending' \
                         ORDER BY created_at DESC LIMIT 1"
                    ),
                    [normalized],
                    channel_pairing_from_row,
                )
                .optional()?)
        }
    }

    pub fn find_pending_pairing_by_peer(
        &self,
        account_id: &str,
        peer_user_id: &str,
    ) -> Result<Option<PairingRequest>> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {CHANNEL_PAIRING_COLS} FROM channel_pairings \
                     WHERE account_id = ?1 AND peer_user_id = ?2 AND status = 'pending' \
                     ORDER BY created_at DESC LIMIT 1"
                ),
                params![account_id, peer_user_id],
                channel_pairing_from_row,
            )
            .optional()?)
    }

    pub fn save_channel_pairing(&self, pairing: &PairingRequest) -> Result<()> {
        self.conn.execute(
            "INSERT INTO channel_pairings(\
                id, account_id, platform, peer_user_id, peer_chat_id, peer_username,\
                peer_display_name, code, status, expires_at, created_at, resolved_at\
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12) \
             ON CONFLICT(id) DO UPDATE SET \
                peer_username=excluded.peer_username,\
                peer_display_name=excluded.peer_display_name,\
                code=excluded.code,\
                status=excluded.status,\
                expires_at=excluded.expires_at,\
                resolved_at=excluded.resolved_at",
            params![
                pairing.id,
                pairing.account_id,
                pairing.platform.as_str(),
                pairing.peer_user_id,
                pairing.peer_chat_id,
                pairing.peer_username,
                pairing.peer_display_name,
                pairing.code,
                pairing.status.as_str(),
                pairing.expires_at as i64,
                pairing.created_at as i64,
                pairing.resolved_at.map(|v| v as i64),
            ],
        )?;
        Ok(())
    }

    pub fn expire_stale_pairings(&self, now_ms: u64) -> Result<usize> {
        let changed = self.conn.execute(
            "UPDATE channel_pairings \
             SET status = 'expired', resolved_at = ?1 \
             WHERE status = 'pending' AND expires_at <= ?1",
            [now_ms as i64],
        )?;
        Ok(changed)
    }

    // --- Channel Ambient Messages ---

    #[allow(clippy::too_many_arguments)]
    pub fn append_channel_ambient_message(
        &self,
        account_id: &str,
        chat_id: &str,
        topic_id: Option<&str>,
        update_id: i64,
        sender_label: &str,
        text: &str,
        received_at: u64,
        max_rows: usize,
    ) -> Result<()> {
        if max_rows == 0 {
            return Ok(());
        }
        let norm_topic = topic_id.map(str::trim).filter(|s| !s.is_empty());
        self.conn.execute(
            "INSERT INTO channel_ambient_messages(\
                account_id, chat_id, topic_id, update_id, sender_label, text, received_at\
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                account_id,
                chat_id,
                norm_topic,
                update_id,
                sender_label,
                text,
                received_at as i64,
            ],
        )?;
        let keep = max_rows as i64;
        self.conn.execute(
            "DELETE FROM channel_ambient_messages \
             WHERE account_id = ?1 AND chat_id = ?2 AND COALESCE(topic_id, '') = COALESCE(?3, '') \
               AND id NOT IN ( \
                   SELECT id FROM channel_ambient_messages \
                   WHERE account_id = ?1 AND chat_id = ?2 AND COALESCE(topic_id, '') = COALESCE(?3, '') \
                   ORDER BY id DESC LIMIT ?4 \
               )",
            params![account_id, chat_id, norm_topic, keep],
        )?;
        Ok(())
    }

    pub fn drain_channel_ambient_messages(
        &self,
        account_id: &str,
        chat_id: &str,
        topic_id: Option<&str>,
    ) -> Result<Vec<ChannelAmbientMessage>> {
        let norm_topic = topic_id.map(str::trim).filter(|s| !s.is_empty());
        let rows = {
            let mut q = self.conn.prepare(
                "SELECT id, account_id, chat_id, topic_id, update_id, sender_label, text, received_at \
                 FROM channel_ambient_messages \
                 WHERE account_id = ?1 AND chat_id = ?2 AND COALESCE(topic_id, '') = COALESCE(?3, '') \
                 ORDER BY id ASC",
            )?;
            let mapped = q.query_map(
                params![account_id, chat_id, norm_topic],
                ambient_message_from_row,
            )?;
            mapped.collect::<rusqlite::Result<Vec<_>>>()?
        };
        if !rows.is_empty() {
            self.conn.execute(
                "DELETE FROM channel_ambient_messages \
                 WHERE account_id = ?1 AND chat_id = ?2 AND COALESCE(topic_id, '') = COALESCE(?3, '')",
                params![account_id, chat_id, norm_topic],
            )?;
        }
        Ok(rows)
    }
}
