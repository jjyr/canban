//! Persistent FIFO mutation outbox per remote host with create+update coalescing.
use anyhow::{Result, ensure};
#[cfg(not(target_arch = "wasm32"))]
use canban_types::FP_OUTBOX_MID_WRITE_TRUNCATE;
use canban_types::Failpoints;
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(not(target_arch = "wasm32"))]
use std::path::{Path, PathBuf};
use std::{collections::BTreeSet, sync::Arc};

pub const MAX_OUTBOX_OPS: usize = 500;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MutationKind {
    CreateCard,
    UpdateCard,
    MoveCard,
    AddComment,
    ResolveCard,
    ArchiveCard,
    RestoreCard,
    ReopenCard,
    NotificationsRead,
    SyncGlobalEnv,
    ChatSend,
    ChatSteer,
    ChatCancel,
    ChatNewContext,
    ChatMarkRead,
    ChatThreadCreate,
    ChatThreadUpdate,
    ChatThreadDelete,
    ActionResolve,
    ReviewDraftSet,
    ReviewDraftClear,
}

impl MutationKind {
    pub fn as_method(self) -> &'static str {
        match self {
            Self::CreateCard => "card.create",
            Self::UpdateCard => "card.update",
            Self::MoveCard => "card.move",
            Self::AddComment => "comment.add",
            Self::ResolveCard => "card.resolve",
            Self::ArchiveCard => "card.archive",
            Self::RestoreCard => "card.restore",
            Self::ReopenCard => "card.reopen",
            Self::NotificationsRead => "notifications.read",
            Self::SyncGlobalEnv => "env.global.sync",
            Self::ChatSend => "chat.send",
            Self::ChatSteer => "chat.steer",
            Self::ChatCancel => "chat.cancel",
            Self::ChatNewContext => "chat.new_context",
            Self::ChatMarkRead => "chat.mark_read",
            Self::ChatThreadCreate => "chat.thread.create",
            Self::ChatThreadUpdate => "chat.thread.update",
            Self::ChatThreadDelete => "chat.thread.delete",
            Self::ActionResolve => "action.resolve",
            Self::ReviewDraftSet => "review.draft.set",
            Self::ReviewDraftClear => "review.draft.clear",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::CreateCard => "Create Card",
            Self::UpdateCard => "Edit Card",
            Self::MoveCard => "Move Card",
            Self::AddComment => "Add Comment",
            Self::ResolveCard => "Resolve Card",
            Self::ArchiveCard => "Archive Card",
            Self::RestoreCard => "Restore Card",
            Self::ReopenCard => "Reopen Card",
            Self::NotificationsRead => "Mark Notifications Read",
            Self::SyncGlobalEnv => "Sync Global Environment",
            Self::ChatSend => "Send Chat Message",
            Self::ChatSteer => "Steer Chat Turn",
            Self::ChatCancel => "Stop Chat Turn",
            Self::ChatNewContext => "Reset Conversation Context",
            Self::ChatMarkRead => "Mark Conversation Read",
            Self::ChatThreadCreate => "Create Conversation",
            Self::ChatThreadUpdate => "Update Conversation",
            Self::ChatThreadDelete => "Delete Conversation",
            Self::ActionResolve => "Resolve Pending Action",
            Self::ReviewDraftSet => "Save Review Draft",
            Self::ReviewDraftClear => "Clear Review Draft",
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateBase {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MutationState {
    Queued,
    InFlight,
    Conflict { fields: Vec<String> },
    Failed { message: String },
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Mutation {
    pub id: String,
    pub host_id: String,
    pub card_id: String,
    pub kind: MutationKind,
    pub params: Value,
    #[serde(default)]
    pub base: UpdateBase,
    #[serde(default)]
    pub sent_params: Value,
    /// True after a transport-level failure on `sent_params`, requiring identical params on retry.
    #[serde(default)]
    pub retry_same_params: bool,
    pub state: MutationState,
    pub created_at: u64,
    #[serde(default)]
    pub attempts: u32,
}

impl Mutation {
    /// Deterministic per-entity FIFO serialization key used during outbox replay.
    ///
    /// Scopes failures/conflicts to the specific card, chat thread, pending action, or global env
    /// channel so an error on one entity never blocks or drops subsequent unrelated mutations.
    pub fn block_key(&self) -> String {
        match self.kind {
            MutationKind::SyncGlobalEnv => "__global_env__".to_owned(),
            MutationKind::ChatSend
            | MutationKind::ChatSteer
            | MutationKind::ChatCancel
            | MutationKind::ChatNewContext
            | MutationKind::ChatMarkRead
            | MutationKind::ChatThreadCreate
            | MutationKind::ChatThreadUpdate
            | MutationKind::ChatThreadDelete => {
                let tid = self
                    .params
                    .get("thread_id")
                    .or_else(|| self.params.get("id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| (!self.card_id.is_empty()).then_some(self.card_id.as_str()))
                    .unwrap_or(self.id.as_str());
                format!("chat_thread:{tid}")
            }
            MutationKind::ActionResolve => {
                let aid = self
                    .params
                    .get("action_id")
                    .or_else(|| self.params.get("id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| (!self.card_id.is_empty()).then_some(self.card_id.as_str()))
                    .unwrap_or(self.id.as_str());
                format!("pending_action:{aid}")
            }
            MutationKind::ReviewDraftSet | MutationKind::ReviewDraftClear => {
                format!("review_draft:{}", self.card_id)
            }
            _ => self.card_id.clone(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct OutboxFile {
    #[serde(default)]
    ops: Vec<Mutation>,
}

/// Returns whether the outbox state machine permits `from -> to`.
///
/// `Conflict`/`Failed` are terminal for the replay engine: only an explicit user action (outside
/// `replay`) may return them to `Queued`, and they can never be sent or re-classified in place.
fn is_legal_transition(from: &MutationState, to: &MutationState) -> bool {
    use MutationState::{Conflict, Failed, InFlight, Queued};
    match (from, to) {
        (Queued | InFlight, _) => true,
        (Conflict { .. } | Failed { .. }, Queued) => true,
        (Conflict { .. } | Failed { .. }, InFlight | Conflict { .. } | Failed { .. }) => false,
    }
}

/// Applies `next` to `op`, enforcing the outbox state transition pair invariant.
pub(crate) fn set_state(op: &mut Mutation, next: MutationState) {
    assert!(
        is_legal_transition(&op.state, &next),
        "outbox state transition invariant violated for mutation {}: {:?} -> {:?}",
        op.id,
        op.state,
        next
    );
    op.state = next;
}

/// A mutation being finished by the replay engine must have been sent (`InFlight`) in this drain.
pub(crate) fn assert_in_flight_at_finish(op: &Mutation) {
    assert!(
        matches!(op.state, MutationState::InFlight),
        "outbox finish invariant violated: mutation {} finished while {:?} (expected InFlight)",
        op.id,
        op.state
    );
}

fn normalize_recovered_ops(ops: &mut [Mutation]) {
    // Recover from a crash mid-attempt: keep `sent_params` intact so retries remain idempotent.
    for op in ops {
        if matches!(op.state, MutationState::InFlight) {
            canban_types::dst_mark!("outbox.crash_recovery_requeues_inflight");
            set_state(op, MutationState::Queued);
            if op.attempts > 0 && !op.sent_params.is_null() {
                op.retry_same_params = true;
            }
            assert!(
                matches!(op.state, MutationState::Queued),
                "outbox recovery invariant violated: mutation {} remained {:?} after normalization",
                op.id,
                op.state
            );
        }
    }
}

#[derive(Debug)]
pub struct Outbox {
    #[cfg(not(target_arch = "wasm32"))]
    path: Option<PathBuf>,
    #[cfg(not(target_arch = "wasm32"))]
    durability: canban_context::FsDurability,
    failpoints: Option<Arc<Failpoints>>,
    pub ops: Vec<Mutation>,
}

impl Outbox {
    /// Creates an empty in-memory outbox whose [`Self::save`] is a clean `Ok(())` no-op.
    pub fn new_in_memory() -> Self {
        Self {
            #[cfg(not(target_arch = "wasm32"))]
            path: None,
            #[cfg(not(target_arch = "wasm32"))]
            durability: canban_context::FsDurability::NoSync,
            failpoints: None,
            ops: Vec::new(),
        }
    }

    /// Parses a persisted `OutboxFile` JSON payload into an in-memory outbox, normalizing any
    /// persisted `InFlight` operations back to `Queued` with `retry_same_params` preserved.
    pub fn from_json_bytes(bytes: &[u8]) -> Result<Self> {
        let mut file: OutboxFile = serde_json::from_slice(bytes)?;
        normalize_recovered_ops(&mut file.ops);
        let mut outbox = Self::new_in_memory();
        outbox.ops = file.ops;
        Ok(outbox)
    }

    /// Serializes the outbox in the portable `OutboxFile` JSON format for external persistence
    /// (such as browser `localStorage`).
    pub fn to_json_bytes(&self) -> Result<Vec<u8>> {
        let file = OutboxFile {
            ops: self.ops.clone(),
        };
        Ok(serde_json::to_vec(&file)?)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn load(path: PathBuf) -> Self {
        Self::load_with_durability(path, canban_context::FsDurability::Full)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn load_with_durability(path: PathBuf, durability: canban_context::FsDurability) -> Self {
        Self::load_with_durability_and_failpoints(path, durability, None)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn load_with_durability_and_failpoints(
        path: PathBuf,
        durability: canban_context::FsDurability,
        failpoints: Option<Arc<Failpoints>>,
    ) -> Self {
        let mut ops = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<OutboxFile>(&bytes) {
                Ok(file) => file.ops,
                Err(_) => {
                    // Quarantine corrupt/truncated outbox JSON so reload recovers cleanly
                    // without losing forensic bytes or blocking subsequent persistence.
                    let quarantine = Self::quarantine_path(&path);
                    let _ = std::fs::rename(&path, quarantine);
                    Vec::new()
                }
            },
            Err(_) => Vec::new(),
        };
        normalize_recovered_ops(&mut ops);
        Self {
            path: Some(path),
            durability,
            failpoints,
            ops,
        }
    }

    /// Attaches an optional per-instance [`Failpoints`] registry (builder style).
    pub fn with_failpoints(mut self, failpoints: Option<Arc<Failpoints>>) -> Self {
        self.failpoints = failpoints;
        self
    }

    /// Replaces the optional per-instance [`Failpoints`] registry on this outbox.
    pub fn set_failpoints(&mut self, failpoints: Option<Arc<Failpoints>>) {
        self.failpoints = failpoints;
    }

    /// Returns the quarantine path used when a corrupt or torn outbox file is detected on load.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn quarantine_path(path: &Path) -> PathBuf {
        let mut raw = path.as_os_str().to_os_string();
        raw.push(".corrupt");
        PathBuf::from(raw)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn path(&self) -> &Path {
        self.path.as_deref().unwrap_or_else(|| Path::new(""))
    }

    pub fn save(&self) -> Result<()> {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = &self.failpoints;
            Ok(())
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let Some(path) = self.path.as_deref() else {
                return Ok(());
            };
            if self.ops.is_empty() {
                if path.exists() {
                    std::fs::remove_file(path)?;
                    if self.durability == canban_context::FsDurability::Full
                        && let Some(parent) = path.parent()
                        && let Ok(dir) = std::fs::File::open(parent)
                    {
                        let _ = dir.sync_all();
                    }
                }
                return Ok(());
            }
            let file = OutboxFile {
                ops: self.ops.clone(),
            };
            let bytes = serde_json::to_vec_pretty(&file)?;
            if let Err(msg) =
                Failpoints::check_opt(self.failpoints.as_ref(), FP_OUTBOX_MID_WRITE_TRUNCATE)
            {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                // Write a strict non-empty truncated prefix directly to the outbox path
                // to simulate a torn partial write on crash, then return an io::Error.
                let prefix_len = (bytes.len() / 2).max(1).min(bytes.len().saturating_sub(1));
                std::fs::write(path, &bytes[..prefix_len])?;
                return Err(std::io::Error::other(format!(
                    "failpoint[{FP_OUTBOX_MID_WRITE_TRUNCATE}]: {msg}"
                ))
                .into());
            }
            canban_context::atomic_with_durability(path, &bytes, self.durability)
        }
    }

    /// Clears all queued operations and persists the empty state.
    pub fn clear(&mut self) -> Result<()> {
        if self.ops.is_empty() {
            return self.save();
        }
        let prev_ops = std::mem::take(&mut self.ops);
        if let Err(err) = self.save() {
            self.ops = prev_ops;
            return Err(err);
        }
        assert!(
            self.ops.is_empty(),
            "outbox clear invariant violated: {} ops remained after clear",
            self.ops.len()
        );
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    pub fn len(&self) -> usize {
        self.ops.len()
    }

    pub fn pending_count(&self) -> usize {
        self.ops.len()
    }

    pub fn conflict_count(&self) -> usize {
        self.ops
            .iter()
            .filter(|m| {
                matches!(
                    m.state,
                    MutationState::Conflict { .. } | MutationState::Failed { .. }
                )
            })
            .count()
    }

    pub fn blocked_cards(&self) -> BTreeSet<String> {
        self.ops
            .iter()
            .filter(|m| {
                matches!(
                    m.state,
                    MutationState::Conflict { .. } | MutationState::Failed { .. }
                )
            })
            .map(Mutation::block_key)
            .collect()
    }

    /// Enqueue `mutation`, coalescing an update into a queued `CreateCard` for the same Card.
    /// Duplicate `mutation.id` returns the existing op without adding a second copy.
    pub fn enqueue(&mut self, mut mutation: Mutation) -> Result<(Mutation, bool)> {
        assert!(
            !mutation.id.is_empty(),
            "outbox enqueue invariant violated: empty mutation id"
        );
        assert!(
            !mutation.host_id.is_empty(),
            "outbox enqueue invariant violated: empty host_id for mutation {}",
            mutation.id
        );
        if let Some(existing) = self.ops.iter().find(|m| m.id == mutation.id) {
            return Ok((existing.clone(), false));
        }
        let prev_ops = self.ops.clone();
        let save_or_rollback = |this: &mut Self| -> Result<()> {
            if let Err(err) = this.save() {
                this.ops = prev_ops;
                return Err(err);
            }
            Ok(())
        };
        if matches!(
            mutation.kind,
            MutationKind::ReviewDraftSet | MutationKind::ReviewDraftClear
        ) && !mutation.card_id.is_empty()
        {
            let block_key = mutation.block_key();
            if let Some(last_pos) = self.ops.iter().rposition(|m| m.block_key() == block_key)
                && matches!(
                    self.ops[last_pos].kind,
                    MutationKind::ReviewDraftSet | MutationKind::ReviewDraftClear
                )
                && matches!(self.ops[last_pos].state, MutationState::Queued)
                && !self.ops[last_pos].retry_same_params
            {
                self.ops[last_pos].kind = mutation.kind;
                self.ops[last_pos].params = mutation.params;
                self.ops[last_pos].created_at = mutation.created_at;
                self.ops[last_pos].attempts = 0;
                let updated = self.ops[last_pos].clone();
                save_or_rollback(self)?;
                return Ok((updated, true));
            }
        }
        if mutation.kind == MutationKind::SyncGlobalEnv {
            // Explicit sync retries clear prior failed/conflict SyncGlobalEnv entries so
            // `"__global_env__"` is unblocked before queuing/coalescing the next attempt.
            self.ops.retain(|m| {
                !(m.kind == MutationKind::SyncGlobalEnv
                    && matches!(
                        m.state,
                        MutationState::Failed { .. } | MutationState::Conflict { .. }
                    ))
            });
            if let Some(existing) = self.ops.iter_mut().find(|m| {
                m.kind == MutationKind::SyncGlobalEnv && matches!(m.state, MutationState::Queued)
            }) {
                existing.params = mutation.params;
                existing.created_at = mutation.created_at;
                existing.retry_same_params = false;
                existing.attempts = 0;
                let updated = existing.clone();
                save_or_rollback(self)?;
                return Ok((updated, true));
            }
        }
        if mutation.kind == MutationKind::ChatMarkRead {
            if mutation
                .params
                .get("sequence")
                .and_then(Value::as_u64)
                .is_some_and(|seq| !crate::is_valid_chat_sequence(seq))
                && let Some(obj) = mutation.params.as_object_mut()
            {
                obj.remove("sequence");
            }
            let block_key = mutation.block_key();
            if let Some(last_pos) = self.ops.iter().rposition(|m| m.block_key() == block_key)
                && self.ops[last_pos].kind == MutationKind::ChatMarkRead
                && matches!(self.ops[last_pos].state, MutationState::Queued)
                && !self.ops[last_pos].retry_same_params
            {
                let old_seq = self.ops[last_pos]
                    .params
                    .get("sequence")
                    .and_then(Value::as_u64)
                    .filter(|&s| crate::is_valid_chat_sequence(s));
                let new_seq = mutation
                    .params
                    .get("sequence")
                    .and_then(Value::as_u64)
                    .filter(|&s| crate::is_valid_chat_sequence(s));
                if let Some(obj) = self.ops[last_pos].params.as_object_mut() {
                    match (old_seq, new_seq) {
                        (Some(a), Some(b)) => {
                            obj.insert("sequence".into(), Value::from(a.max(b)));
                        }
                        _ => {
                            obj.remove("sequence");
                        }
                    }
                }
                self.ops[last_pos].created_at =
                    self.ops[last_pos].created_at.max(mutation.created_at);
                let updated = self.ops[last_pos].clone();
                save_or_rollback(self)?;
                return Ok((updated, true));
            }
        }
        if mutation.kind == MutationKind::NotificationsRead {
            let block_key = mutation.block_key();
            if let Some(last_pos) = self.ops.iter().rposition(|m| m.block_key() == block_key)
                && self.ops[last_pos].kind == MutationKind::NotificationsRead
                && matches!(self.ops[last_pos].state, MutationState::Queued)
                && !self.ops[last_pos].retry_same_params
            {
                let old_seq = self.ops[last_pos]
                    .params
                    .get("sequence")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let new_seq = mutation
                    .params
                    .get("sequence")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if let Some(obj) = self.ops[last_pos].params.as_object_mut() {
                    obj.insert("sequence".into(), Value::from(old_seq.max(new_seq)));
                }
                self.ops[last_pos].created_at =
                    self.ops[last_pos].created_at.max(mutation.created_at);
                let updated = self.ops[last_pos].clone();
                save_or_rollback(self)?;
                return Ok((updated, true));
            }
        }
        if mutation.kind == MutationKind::ChatCancel {
            let block_key = mutation.block_key();
            // If queued `chat.send` / `chat.steer` ops for the same thread are waiting ahead of
            // this cancel, suppress spawning a fresh turn on replay so reconnect does not start
            // and immediately kill a brand-new ACP turn.
            for pending in self.ops.iter_mut() {
                if pending.block_key() == block_key
                    && matches!(
                        pending.kind,
                        MutationKind::ChatSend | MutationKind::ChatSteer
                    )
                    && matches!(pending.state, MutationState::Queued)
                    && !pending.retry_same_params
                    && pending
                        .params
                        .get("trigger_turn")
                        .and_then(Value::as_bool)
                        .unwrap_or(true)
                    && let Some(obj) = pending.params.as_object_mut()
                {
                    obj.insert("trigger_turn".into(), Value::Bool(false));
                }
            }
            if let Some(last_pos) = self.ops.iter().rposition(|m| m.block_key() == block_key)
                && self.ops[last_pos].kind == MutationKind::ChatCancel
                && matches!(self.ops[last_pos].state, MutationState::Queued)
                && !self.ops[last_pos].retry_same_params
            {
                self.ops[last_pos].created_at =
                    self.ops[last_pos].created_at.max(mutation.created_at);
                let updated = self.ops[last_pos].clone();
                save_or_rollback(self)?;
                return Ok((updated, true));
            }
        }
        if mutation.kind == MutationKind::UpdateCard
            && let Some(create) = self.ops.iter_mut().find(|m| {
                m.card_id == mutation.card_id
                    && m.kind == MutationKind::CreateCard
                    && matches!(m.state, MutationState::Queued)
                    && !m.retry_same_params
            })
        {
            canban_types::dst_mark!("outbox.coalesce_update_into_create");
            if let Some(title) = mutation.params.get("title").and_then(Value::as_str) {
                create.params["title"] = Value::String(title.to_owned());
                if !create.sent_params.is_null() {
                    create.sent_params["title"] = Value::String(title.to_owned());
                }
            }
            if let Some(body) = mutation.params.get("body").and_then(Value::as_str) {
                create.params["body"] = Value::String(body.to_owned());
                if !create.sent_params.is_null() {
                    create.sent_params["body"] = Value::String(body.to_owned());
                }
            }
            let updated = create.clone();
            save_or_rollback(self)?;
            return Ok((updated, true));
        }
        if self.ops.len() >= MAX_OUTBOX_OPS {
            canban_types::dst_mark!("outbox.queue_cap_enforced");
            ensure!(self.ops.len() < MAX_OUTBOX_OPS, "Offline queue is full");
        }
        let prev_len = self.ops.len();
        self.ops.push(mutation.clone());
        assert!(
            self.ops.len() == prev_len + 1
                && self.ops.len() <= MAX_OUTBOX_OPS
                && self.ops.last().is_some_and(|m| m.id == mutation.id),
            "outbox enqueue pair invariant violated for {}: len={} (prev={prev_len}, cap={MAX_OUTBOX_OPS})",
            mutation.id,
            self.ops.len()
        );
        crate::dst_assert!(
            self.ops.iter().filter(|m| m.id == mutation.id).count() == 1,
            "outbox invariant violated after enqueue of {}: duplicate id",
            mutation.id
        );
        save_or_rollback(self)?;
        Ok((mutation, false))
    }

    pub fn remove_by_id(&mut self, mutation_id: &str) -> Result<Option<Mutation>> {
        let Some(pos) = self.ops.iter().position(|m| m.id == mutation_id) else {
            return Ok(None);
        };
        let prev_len = self.ops.len();
        let prev_ops = self.ops.clone();
        let removed = self.ops.remove(pos);
        assert!(
            removed.id == mutation_id && self.ops.len() == prev_len - 1,
            "outbox remove_by_id pair invariant violated for {mutation_id}: removed={}, len={} (prev={prev_len})",
            removed.id,
            self.ops.len()
        );
        let was_blocked = matches!(
            removed.state,
            MutationState::Conflict { .. } | MutationState::Failed { .. }
        );
        if let Err(err) = self.save() {
            self.ops = prev_ops;
            return Err(err);
        }
        if was_blocked {
            canban_types::dst_mark!("outbox.discard_unblocks_card_fifo");
        }
        Ok(Some(removed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn mk_op(id: &str, card_id: &str, kind: MutationKind, params: Value) -> Mutation {
        Mutation {
            id: id.into(),
            host_id: "remote-1".into(),
            card_id: card_id.into(),
            kind,
            params: params.clone(),
            base: UpdateBase::default(),
            sent_params: params,
            retry_same_params: false,
            state: MutationState::Queued,
            created_at: 100,
            attempts: 0,
        }
    }

    #[test]
    fn coalesces_update_into_queued_create_and_respects_dedup_and_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.outbox.json");
        let mut outbox = Outbox::load(path);
        let create = mk_op(
            "m-create",
            "c1",
            MutationKind::CreateCard,
            json!({"id": "c1", "project_id": "p1", "title": "Init", "body": "B0", "request_key": "m-create"}),
        );
        outbox.enqueue(create.clone()).unwrap();
        // Duplicate mutation id does not double-enqueue.
        outbox.enqueue(create).unwrap();
        assert_eq!(outbox.len(), 1);

        let update = mk_op(
            "m-upd",
            "c1",
            MutationKind::UpdateCard,
            json!({"card_id": "c1", "title": "Edited", "body": "B1", "request_key": "m-upd"}),
        );
        let (merged, coalesced) = outbox.enqueue(update).unwrap();
        assert!(coalesced);
        assert_eq!(outbox.len(), 1);
        assert_eq!(merged.params["title"], "Edited");
        assert_eq!(merged.params["body"], "B1");
        assert_eq!(outbox.ops[0].sent_params["title"], "Edited");

        for i in 1..MAX_OUTBOX_OPS {
            outbox
                .enqueue(mk_op(
                    &format!("op-{i}"),
                    &format!("card-{i}"),
                    MutationKind::AddComment,
                    json!({"card_id": format!("card-{i}"), "body": "hi"}),
                ))
                .unwrap();
        }
        let err = outbox
            .enqueue(mk_op(
                "op-overflow",
                "card-overflow",
                MutationKind::AddComment,
                json!({"card_id": "card-overflow", "body": "overflow"}),
            ))
            .unwrap_err();
        assert!(err.to_string().contains("Offline queue is full"));

        // Legacy persisted UpdateBase JSON with assignee/has_assignee still deserializes cleanly.
        let legacy_base: UpdateBase = serde_json::from_value(json!({
            "title": "Old",
            "body": "Body",
            "has_assignee": true,
            "assignee": "developer"
        }))
        .unwrap();
        assert_eq!(
            legacy_base,
            UpdateBase {
                title: Some("Old".into()),
                body: Some("Body".into()),
            }
        );
    }
}
