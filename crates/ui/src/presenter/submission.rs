//! Atomic UI snapshot projection & read-your-writes overlay.
//!
//! [`SnapshotProjection`] owns the three coupled projection layers:
//! 1. `base_snapshot`: clean pre-optimistic snapshot retained **iff** `!in_flight.is_empty()`
//!    so failed or cancelled optimistic writes roll back cleanly without waiting for a server
//!    round-trip.
//! 2. [`CommittedWrites`]: server-acknowledged write receipts awaiting reconciliation against
//!    a causally newer authoritative snapshot (failed submissions never enter this layer).
//! 3. [`InFlightMutations`]: t=0ms optimistic mutation overlays pending RPC settlement.
//!
//! Every transition preserves the strict layering order:
//! `authoritative base -> committed writes -> in-flight optimistic overlay`.
use canban_types::{
    AcpSessionState, AutopilotPauseReason, AutopilotStatus, Bot, BotSchedule, Card, CardRead,
    CardResolution, ChannelAccountSummary, ChannelBinding, ChatMessage, ChatThreadSummary,
    ClientSnapshotMeta, ConfigurationSession, EnvEntryMeta, Event, MAIN_BOT_ID, MAIN_THREAD_ID,
    ManagedWorktree, OrchestratorConfig, PairingRequest, PairingStatus, PendingAction,
    PendingActionStatus, Project, ProjectAutopilot, PromptSnippet, PromptSnippetScope,
    QueuedWorkflowTrigger, ResourceRef, ReviewDraft, ScheduleState, Snapshot, TerminalContext,
    TerminalEntry, ThreadOwner, WorkflowRun,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub fn config_only(method: &str) -> bool {
    matches!(
        method,
        "config.agents.save"
            | "agent.setup"
            | "scheduler.configure"
            | "host.env.refresh"
            | "utilities.configure"
            | "utilities.awake"
            | "github.notification.read"
            | "github.notification.done"
            | "terminal.send"
            | "update.check"
            | "update.install"
    )
}

pub fn immediate(method: &str) -> bool {
    matches!(
        method,
        "card.create"
            | "card.update"
            | "card.move"
            | "card.archive"
            | "card.restore"
            | "card.remove"
            | "card.resolve"
            | "card.reopen"
            | "card.hold_auto_merge"
            | "comment.add"
            | "comment.update"
            | "comment.delete"
            | "notifications.read"
            | "notifications.read_all"
            | "schedule.toggle"
            | "schedule.delete"
            | "schedule.run"
            | "workflow.decide"
            | "workflow.deliver"
            | "workflow.trigger"
            | "workflow.queue.cancel"
            | "github.issue.add"
            | "github.item.add"
            | "terminal.create"
            | "terminal.rename"
            | "review.ask"
            | "review.ask.cancel"
            | "review.send_agent"
            | "review.draft.set"
            | "review.draft.clear"
            | "agent.open"
            | "execution.retry"
            | "configuration.open"
            | "worktree.create"
            | "worktree.promote"
            | "env.save"
            | "project.agents"
            | "bot.create"
            | "bot.update"
            | "bot.delete"
            | "bot.memory.update"
            | "bot.schedule.create"
            | "bot.schedule.update"
            | "bot.schedule.delete"
            | "acp.runtimes.set_default"
            | "chat.thread.create"
            | "chat.thread.update"
            | "chat.thread.delete"
            | "chat.send"
            | "chat.steer"
            | "chat.cancel"
            | "chat.mark_read"
            | "action.resolve"
            | "channel.account.create"
            | "channel.account.update"
            | "channel.account.delete"
            | "channel.account.test"
            | "channel.binding.upsert"
            | "channel.binding.delete"
            | "channel.pairing.approve"
            | "channel.pairing.reject"
            | "snippet.create"
            | "snippet.update"
            | "snippet.delete"
            | "autopilot.start"
            | "autopilot.pause"
            | "autopilot.drain"
            | "autopilot.resume"
            | "autopilot.stop"
            | "autopilot.update"
            | "host.set_primary"
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ChatActivityReceipt {
    last_sequence: u64,
    last_message_at: u64,
    last_preview: Option<String>,
    started_turn: bool,
}

fn chat_thread_matches(
    snapshot: &Snapshot,
    thread_id: &str,
    host: &str,
    candidate_id: &str,
) -> bool {
    if candidate_id == thread_id {
        return host.is_empty() || snapshot.host_of(candidate_id) == host;
    }
    !host.is_empty()
        && host != "local"
        && canban_types::split_qualified_host_id(thread_id).is_none()
        && candidate_id == canban_types::qualify_host_id(host, thread_id)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WriteStamp {
    host: String,
    epoch: u64,
    remote_write_gen: Option<u64>,
}

/// Entity-specific identity and version-ordering policy for [`EntityJournal`].
trait JournalEntity: Clone {
    fn journal_id(&self) -> &str;

    /// Whether an incoming receipt should replace an already-recorded pending receipt.
    fn accept_upsert(prev: &Self, incoming: &Self) -> bool;

    /// Whether a pending receipt should overwrite an existing entity in the snapshot.
    fn overlay_replaces(existing: &Self, receipt: &Self) -> bool;

    /// Whether an authoritative snapshot entity causally covers a pending receipt.
    fn snapshot_covers(snap: &Self, receipt: &Self) -> bool;
}

macro_rules! impl_versioned_journal_entity {
    ($ty:ty, $ver:ident) => {
        impl JournalEntity for $ty {
            fn journal_id(&self) -> &str {
                &self.id
            }

            fn accept_upsert(prev: &Self, incoming: &Self) -> bool {
                prev.$ver <= incoming.$ver
            }

            fn overlay_replaces(existing: &Self, receipt: &Self) -> bool {
                existing.$ver <= receipt.$ver
            }

            fn snapshot_covers(snap: &Self, receipt: &Self) -> bool {
                snap.$ver >= receipt.$ver
            }
        }
    };
}

impl_versioned_journal_entity!(Bot, updated_at);
impl_versioned_journal_entity!(BotSchedule, updated_at);
impl_versioned_journal_entity!(PromptSnippet, revision);
impl_versioned_journal_entity!(ChannelAccountSummary, updated_at);
impl_versioned_journal_entity!(ChannelBinding, updated_at);

impl JournalEntity for ManagedWorktree {
    fn journal_id(&self) -> &str {
        &self.id
    }

    fn accept_upsert(_prev: &Self, _incoming: &Self) -> bool {
        true
    }

    fn overlay_replaces(_existing: &Self, _receipt: &Self) -> bool {
        false
    }

    fn snapshot_covers(_snap: &Self, _receipt: &Self) -> bool {
        true
    }
}

impl JournalEntity for QueuedWorkflowTrigger {
    fn journal_id(&self) -> &str {
        &self.thread_id
    }

    fn accept_upsert(_prev: &Self, _incoming: &Self) -> bool {
        true
    }

    fn overlay_replaces(existing: &Self, receipt: &Self) -> bool {
        existing.created_at <= receipt.created_at
    }

    fn snapshot_covers(snap: &Self, receipt: &Self) -> bool {
        snap.request_key == receipt.request_key
    }
}

#[derive(Clone, Debug)]
enum JournalEntry<T> {
    Upsert(T, String),
    Tombstone,
}

/// Atomic upsert + tombstone journal for a single entity collection in [`CommittedWrites`].
///
/// Stores a single `BTreeMap<String, JournalEntry<T>>` so dual upsert/tombstone membership
/// for the same entity ID is unrepresentable by construction, unifying host-provenance
/// recording, overlay, and reconciliation.
#[derive(Clone, Debug)]
struct EntityJournal<T> {
    entries: BTreeMap<String, JournalEntry<T>>,
}

impl<T> Default for EntityJournal<T> {
    fn default() -> Self {
        Self {
            entries: BTreeMap::new(),
        }
    }
}

impl<T: JournalEntity> EntityJournal<T> {
    fn record_upsert(&mut self, entity: T, host: &str) {
        let id = entity.journal_id();
        assert!(
            !id.is_empty(),
            "EntityJournal upsert invariant violated: empty entity id"
        );
        let replace = match self.entries.get(id) {
            None | Some(JournalEntry::Tombstone) => true,
            Some(JournalEntry::Upsert(prev, _)) => T::accept_upsert(prev, &entity),
        };
        if replace {
            self.entries
                .insert(id.to_owned(), JournalEntry::Upsert(entity, host.to_owned()));
        }
    }

    fn record_delete(&mut self, id: &str) {
        assert!(
            !id.is_empty(),
            "EntityJournal delete invariant violated: empty entity id"
        );
        self.entries.insert(id.to_owned(), JournalEntry::Tombstone);
        assert!(
            matches!(self.entries.get(id), Some(JournalEntry::Tombstone)),
            "EntityJournal delete pair invariant violated: id {id} is not tombstoned"
        );
    }

    fn retain_non_tombstoned<U>(&self, items: &mut Vec<U>, key: impl Fn(&U) -> &str) {
        if self
            .entries
            .values()
            .any(|e| matches!(e, JournalEntry::Tombstone))
        {
            items.retain(|item| {
                !matches!(self.entries.get(key(item)), Some(JournalEntry::Tombstone))
            });
        }
    }

    fn overlay(&self, items: &mut Vec<T>, client: &mut ClientSnapshotMeta) {
        self.retain_non_tombstoned(items, T::journal_id);
        for entry in self.entries.values() {
            let JournalEntry::Upsert(entity, host) = entry else {
                continue;
            };
            let id = entity.journal_id();
            if let Some(existing) = items.iter_mut().find(|item| item.journal_id() == id) {
                if T::overlay_replaces(existing, entity) {
                    *existing = entity.clone();
                }
            } else {
                items.push(entity.clone());
            }
            client.record_entity_host(id.to_owned(), host.clone());
        }
    }

    fn reconcile(&mut self, items: &[T]) {
        self.entries.retain(|id, entry| match entry {
            JournalEntry::Upsert(saved, _) => !items
                .iter()
                .any(|item| item.journal_id() == id && T::snapshot_covers(item, saved)),
            JournalEntry::Tombstone => items.iter().any(|item| item.journal_id() == id),
        });
    }

    fn pending_count(&self) -> usize {
        self.entries.len()
    }
}

#[derive(Default, Debug)]
pub struct CommittedWrites {
    write_epoch: u64,
    cards: BTreeMap<String, Card>,
    card_revisions: BTreeMap<String, u64>,
    removed_cards: BTreeSet<String>,
    comments: BTreeMap<String, Event>,
    deleted_comments: BTreeSet<String>,
    card_reads: BTreeMap<String, CardRead>,
    project_autopilots: BTreeMap<String, (canban_types::ProjectAutopilot, String)>,
    schedule_states: BTreeMap<String, ScheduleState>,
    deleted_schedules: BTreeSet<(String, String, String)>,
    terminals: BTreeMap<String, (TerminalEntry, String)>,
    terminal_renames: BTreeMap<String, (Option<String>, WriteStamp)>,
    terminal_hints: BTreeMap<String, TerminalContext>,
    last_terminal_contexts: BTreeMap<String, TerminalContext>,
    review_drafts: BTreeMap<String, (Option<ReviewDraft>, u64)>,
    worktrees: EntityJournal<ManagedWorktree>,
    configuration_sessions: BTreeMap<String, ConfigurationSession>,
    projects: BTreeMap<String, (Project, WriteStamp)>,
    env_updates: BTreeMap<String, (BTreeMap<String, EnvEntryMeta>, WriteStamp)>,
    chat_threads: BTreeMap<String, (ChatThreadSummary, WriteStamp)>,
    deleted_chat_threads: BTreeSet<String>,
    chat_read_cursors: BTreeMap<String, u64>,
    chat_activity: BTreeMap<(String, String), ChatActivityReceipt>,
    chat_cancelled_turns: BTreeSet<(String, String)>,
    bots: EntityJournal<Bot>,
    bot_schedules: EntityJournal<BotSchedule>,
    prompt_snippets: EntityJournal<PromptSnippet>,
    queued_workflows: EntityJournal<QueuedWorkflowTrigger>,
    workflow_runs: BTreeMap<String, (WorkflowRun, String)>,
    pending_actions: BTreeMap<String, PendingAction>,
    channel_accounts: EntityJournal<ChannelAccountSummary>,
    channel_bindings: EntityJournal<ChannelBinding>,
    channel_pairings: BTreeMap<String, PairingRequest>,
    default_acp_agent: Option<(String, WriteStamp)>,
}

fn event_revision(event: &Event) -> u64 {
    event.data["revision"].as_u64().unwrap_or(1)
}

fn terminal_is_newer(receipt: &TerminalEntry, snap: &TerminalEntry) -> bool {
    match (&receipt.agent, &snap.agent) {
        (Some(ra), Some(sa)) => {
            ra.number > sa.number
                || (ra.number == sa.number && ra.pending.is_some() && sa.pending.is_none())
        }
        (Some(_), None) => true,
        (None, Some(_)) => false,
        (None, None) => receipt.created_at > snap.created_at,
    }
}

fn live_terminal_binding(t: &TerminalEntry) -> Option<(&str, &str)> {
    if let Some(a) = &t.agent {
        if a.finished() || a.connection_state == "replaced" {
            return None;
        }
        return Some((a.core_id.as_deref()?, a.terminal.as_deref()?));
    }
    let r = t.runtime.as_ref()?;
    if r.state == "finished" || r.connection == "replaced" {
        return None;
    }
    Some((r.core_id.as_deref()?, r.terminal.as_deref()?))
}

impl CommittedWrites {
    /// Monotonic counter incremented whenever an equality-reconciled receipt is recorded.
    /// Callers starting an authoritative snapshot fetch capture `write_epoch()` beforehand
    /// and pass it into [`Self::reconcile_at`] so receipts causally preceding the fetch
    /// reconcile cleanly even under concurrent multi-client edits or deletions.
    pub fn write_epoch(&self) -> u64 {
        self.write_epoch
    }

    fn alloc_write_stamp(&mut self, host: &str, remote_write_gen: Option<u64>) -> WriteStamp {
        let epoch = self.write_epoch;
        self.write_epoch = self.write_epoch.saturating_add(1);
        assert!(
            self.write_epoch >= epoch,
            "CommittedWrites write_epoch invariant violated: epoch regressed from {epoch} to {}",
            self.write_epoch
        );
        let effective_remote_gen = if host.is_empty() || host == "local" {
            None
        } else {
            remote_write_gen.filter(|&g| g > 0)
        };
        WriteStamp {
            host: host.to_owned(),
            epoch,
            remote_write_gen: effective_remote_gen,
        }
    }

    fn stamp_causally_covered(
        stamp: &WriteStamp,
        snapshot: &Snapshot,
        fetch_started_write_epoch: Option<u64>,
        full_snapshot: bool,
    ) -> bool {
        let effective_host = if stamp.host.is_empty() {
            "local"
        } else {
            stamp.host.as_str()
        };
        if effective_host != "local" {
            // Remote host slices come from `MultiHostClient`'s asynchronous cache.
            // Never drop remote writes during lightweight runtime-only reconciles,
            // and require BOTH a connected remote `HostSummary` AND an exact per-host
            // full-snapshot watermark `covered_write_gen >= stamp.remote_write_gen`
            // (failing closed whenever either is missing or `remote_write_gen` is absent).
            if !full_snapshot {
                return false;
            }
            let Some(write_gen) = stamp.remote_write_gen.filter(|&g| g > 0) else {
                return false;
            };
            let connected_remote = snapshot
                .client
                .summary_for_host(effective_host)
                .is_some_and(|summary| !summary.is_local && summary.connection.is_connected());
            if !connected_remote {
                return false;
            }
            return snapshot
                .client
                .snapshot_watermark(effective_host)
                .is_some_and(|covered_gen| covered_gen >= write_gen);
        }
        let Some(fetch_epoch) = fetch_started_write_epoch else {
            return false;
        };
        if stamp.epoch >= fetch_epoch {
            return false;
        }
        match snapshot.client.summary_for_host("local") {
            Some(summary) => summary.is_local && summary.connection.is_connected(),
            None => snapshot.client.host_summaries.is_empty(),
        }
    }

    pub fn record_terminal_hint(&mut self, hint: TerminalContext) {
        self.terminal_hints.insert(hint.terminal_id.clone(), hint);
    }

    pub fn pending_card_count(&self) -> usize {
        self.cards.len()
    }

    pub fn pending_card_ids(&self) -> Vec<String> {
        self.cards.keys().cloned().collect()
    }

    pub fn pending_card_revisions(&self) -> &BTreeMap<String, u64> {
        &self.card_revisions
    }

    pub fn pending_comment_count(&self) -> usize {
        self.comments.len()
    }

    pub fn pending_comment_card_ids(&self) -> BTreeSet<String> {
        self.comments.values().map(|e| e.card_id.clone()).collect()
    }

    pub fn pending_deleted_comment_count(&self) -> usize {
        self.deleted_comments.len()
    }

    pub fn pending_terminal_count(&self) -> usize {
        self.terminals.len()
    }

    pub fn pending_terminal_rename_count(&self) -> usize {
        self.terminal_renames.len()
    }

    pub fn pending_default_acp_agent(&self) -> Option<&str> {
        self.default_acp_agent.as_ref().map(|(a, _)| a.as_str())
    }

    pub fn pending_terminal_hint_count(&self) -> usize {
        self.terminal_hints.len()
    }

    pub fn pending_card_read_count(&self) -> usize {
        self.card_reads.len()
    }

    pub fn pending_schedule_state_count(&self) -> usize {
        self.schedule_states.len()
    }

    pub fn pending_review_draft_count(&self) -> usize {
        self.review_drafts.len()
    }

    pub fn pending_worktree_count(&self) -> usize {
        self.worktrees.pending_count()
    }

    pub fn pending_configuration_session_count(&self) -> usize {
        self.configuration_sessions.len()
    }

    pub fn pending_project_count(&self) -> usize {
        self.projects.len()
    }

    pub fn pending_env_update_count(&self) -> usize {
        self.env_updates.len()
    }

    pub fn last_terminal_context_count(&self) -> usize {
        self.last_terminal_contexts.len()
    }

    pub fn pending_chat_thread_count(&self) -> usize {
        self.chat_threads.len()
            + self.deleted_chat_threads.len()
            + self.chat_read_cursors.len()
            + self.chat_activity.len()
            + self.chat_cancelled_turns.len()
    }

    pub fn pending_bot_count(&self) -> usize {
        self.bots.pending_count()
    }

    pub fn pending_bot_schedule_count(&self) -> usize {
        self.bot_schedules.pending_count()
    }

    pub fn pending_prompt_snippet_count(&self) -> usize {
        self.prompt_snippets.pending_count()
    }

    pub fn pending_autopilot_count(&self) -> usize {
        self.project_autopilots.len()
    }

    pub fn pending_queued_workflow_count(&self) -> usize {
        self.queued_workflows.pending_count()
    }

    pub fn pending_action_count(&self) -> usize {
        self.pending_actions.len()
    }

    pub fn pending_channel_count(&self) -> usize {
        self.channel_accounts.pending_count()
            + self.channel_bindings.pending_count()
            + self.channel_pairings.len()
    }

    fn record_observed_terminal_contexts(&mut self, snapshot: &Snapshot) {
        for ctx in &snapshot.terminal_contexts {
            if ctx.cwd.is_none() {
                continue;
            }
            if snapshot.terminals.iter().any(|t| {
                t.id == ctx.terminal_id
                    && live_terminal_binding(t)
                        == Some((ctx.core_id.as_str(), ctx.terminal.as_str()))
            }) {
                self.last_terminal_contexts
                    .insert(ctx.terminal_id.clone(), ctx.clone());
            }
        }
        self.last_terminal_contexts.retain(|id, ctx| {
            ctx.project_id
                .as_deref()
                .is_none_or(|pid| snapshot.projects.iter().any(|p| p.id == pid))
                && snapshot.terminals.iter().any(|t| {
                    t.id == *id
                        && live_terminal_binding(t)
                            == Some((ctx.core_id.as_str(), ctx.terminal.as_str()))
                })
        });
    }

    fn apply_last_terminal_contexts(&self, snapshot: &mut Snapshot) {
        for (tid, cached) in &self.last_terminal_contexts {
            let still_live_same_binding = snapshot.terminals.iter().any(|t| {
                t.id == *tid
                    && live_terminal_binding(t)
                        == Some((cached.core_id.as_str(), cached.terminal.as_str()))
            });
            if !still_live_same_binding {
                continue;
            }
            if let Some(existing) = snapshot
                .terminal_contexts
                .iter_mut()
                .find(|c| c.terminal_id == *tid)
            {
                if existing.cwd.is_none() {
                    *existing = cached.clone();
                }
            } else {
                snapshot.terminal_contexts.push(cached.clone());
            }
        }
    }

    pub fn record_card_reads(&mut self, reads: &[CardRead]) {
        for read in reads {
            self.card_reads
                .entry(read.card_id.clone())
                .and_modify(|cur| cur.sequence = cur.sequence.max(read.sequence))
                .or_insert_with(|| read.clone());
        }
    }

    fn record_card(&mut self, card: Card) {
        assert!(
            !card.id.is_empty(),
            "CommittedWrites record_card invariant violated: empty card id"
        );
        let card_id = card.id.clone();
        let incoming_rev = card.revision;
        let is_live = card.removed_at.is_none();
        if is_live {
            self.removed_cards.remove(&card_id);
        }
        self.card_revisions
            .entry(card_id.clone())
            .and_modify(|cur| *cur = (*cur).max(incoming_rev))
            .or_insert(incoming_rev);
        let replace = self
            .cards
            .get(&card_id)
            .is_none_or(|prev| prev.revision <= incoming_rev);
        if replace {
            self.cards.insert(card_id.clone(), card);
        }
        let tracked_rev = self.card_revisions.get(&card_id).copied();
        let stored_rev = self.cards.get(&card_id).map(|c| c.revision);
        assert!(
            tracked_rev.is_some_and(|r| r >= incoming_rev)
                && stored_rev.is_some_and(|r| r >= incoming_rev)
                && (!is_live || !self.removed_cards.contains(&card_id)),
            "CommittedWrites record_card pair invariant violated for card {card_id}: tracked_rev={tracked_rev:?} stored_rev={stored_rev:?} incoming={incoming_rev} is_live={is_live}"
        );
    }

    fn record_chat_thread(
        &mut self,
        thread: ChatThreadSummary,
        host: &str,
        remote_write_gen: Option<u64>,
    ) {
        self.deleted_chat_threads.remove(&thread.id);
        let stamp = self.alloc_write_stamp(host, remote_write_gen);
        self.chat_threads.insert(thread.id.clone(), (thread, stamp));
    }

    fn record_project_autopilot(&mut self, ap: ProjectAutopilot, host: &str) {
        let replace = self
            .project_autopilots
            .get(&ap.project_id)
            .is_none_or(|(prev, _)| prev.revision <= ap.revision);
        if replace {
            self.project_autopilots
                .insert(ap.project_id.clone(), (ap, host.to_owned()));
        }
    }
    fn record_channel_pairing(&mut self, pairing: PairingRequest) {
        let replace = self.channel_pairings.get(&pairing.id).is_none_or(|prev| {
            prev.status == PairingStatus::Pending
                || pairing.resolved_at.unwrap_or(0) >= prev.resolved_at.unwrap_or(0)
        });
        if replace {
            self.channel_pairings.insert(pairing.id.clone(), pairing);
        }
    }

    fn record_terminal(&mut self, terminal: TerminalEntry, host: &str) {
        let replace = self
            .terminals
            .get(&terminal.id)
            .is_none_or(|(prev, _)| terminal_is_newer(&terminal, prev));
        if replace {
            self.terminals
                .insert(terminal.id.clone(), (terminal, host.into()));
        }
    }

    fn record_comment(&mut self, reply: &Value) {
        if let (Some(card_id), Some(rev)) = (
            reply["card_id"].as_str().filter(|s| !s.is_empty()),
            reply["card_revision"].as_u64(),
        ) {
            self.record_card_revision(card_id, rev);
        }
        let mut normalized = reply.clone();
        if let Some(obj) = normalized.as_object_mut()
            && obj.contains_key("message")
            && obj.contains_key("body")
        {
            obj.remove("body");
        }
        if let Ok(event) = serde_json::from_value::<Event>(normalized) {
            self.deleted_comments.remove(&event.id);
            self.comments.insert(event.id.clone(), event);
        }
    }

    pub fn record(&mut self, method: &str, reply: &Value, host: &str) {
        self.record_with_remote_gen(method, reply, host, None);
    }

    /// Records a server-confirmed write receipt along with an optional per-remote-host
    /// monotonic mutation generation from `MultiHostClient::remote_write_gen(host)` so
    /// remote equality-reconciled receipts reconcile cleanly against
    /// `ClientSnapshotMeta::host_snapshot_watermarks` while failing closed when `None`.
    pub fn record_with_remote_gen(
        &mut self,
        method: &str,
        reply: &Value,
        host: &str,
        remote_write_gen: Option<u64>,
    ) {
        if reply.get("offline_queued").and_then(Value::as_bool) == Some(true) {
            return;
        }
        if method == "card.remove" && reply["removed"] == true {
            if let Some(id) = reply["card_id"].as_str() {
                self.cards.remove(id);
                self.card_revisions.remove(id);
                self.comments.retain(|_, event| event.card_id != id);
                self.card_reads.remove(id);
                self.removed_cards.insert(id.to_owned());
                assert!(
                    !self.cards.contains_key(id)
                        && !self.card_revisions.contains_key(id)
                        && self.removed_cards.contains(id),
                    "CommittedWrites card.remove pair invariant violated for card {id}"
                );
            }
            return;
        }
        if !immediate(method) {
            return;
        }
        match method {
            "terminal.create" | "execution.retry" => {
                if let Ok(terminal) = serde_json::from_value::<TerminalEntry>(reply.clone()) {
                    self.record_terminal(terminal, host);
                }
            }
            "terminal.rename" => {
                if let Ok(terminal) = serde_json::from_value::<TerminalEntry>(reply.clone()) {
                    let stamp = self.alloc_write_stamp(host, remote_write_gen);
                    self.terminal_renames
                        .insert(terminal.id, (terminal.name, stamp));
                }
            }
            "agent.open" => {
                if let Ok(terminal) =
                    serde_json::from_value::<TerminalEntry>(reply["terminal"].clone())
                {
                    self.record_terminal(terminal, host);
                }
            }
            "review.ask" | "review.ask.cancel" => {}
            "review.send_agent" => {
                if let Ok(card) = serde_json::from_value::<Card>(reply["card_record"].clone()) {
                    self.record_card(card);
                }
                if !reply["event"].is_null() {
                    self.record_comment(&reply["event"]);
                }
                if let Ok(terminal) =
                    serde_json::from_value::<TerminalEntry>(reply["terminal"].clone())
                {
                    self.record_terminal(terminal, host);
                }
                if let Ok(hint) =
                    serde_json::from_value::<TerminalContext>(reply["terminal_context"].clone())
                {
                    self.record_terminal_hint(hint);
                }
            }
            "review.draft.set" | "review.draft.merge_findings" => {
                if let Ok(draft) = serde_json::from_value::<ReviewDraft>(reply["draft"].clone()) {
                    let ver = draft.revision.max(draft.updated_at);
                    self.review_drafts
                        .insert(draft.card_id.clone(), (Some(draft), ver));
                } else if reply["cleared"] == true
                    && let Some(card_id) = reply["card_id"].as_str()
                {
                    let ver = reply["revision"]
                        .as_u64()
                        .unwrap_or(0)
                        .max(reply["cleared_at"].as_u64().unwrap_or(u64::MAX));
                    self.review_drafts.insert(card_id.to_owned(), (None, ver));
                }
            }
            "review.draft.clear" => {
                if let Ok(draft) = serde_json::from_value::<ReviewDraft>(reply["draft"].clone()) {
                    let ver = draft.revision.max(draft.updated_at);
                    self.review_drafts
                        .insert(draft.card_id.clone(), (Some(draft), ver));
                } else if reply["cleared"] == true
                    && let Some(card_id) = reply["card_id"].as_str()
                {
                    let ver = reply["revision"]
                        .as_u64()
                        .unwrap_or(0)
                        .max(reply["cleared_at"].as_u64().unwrap_or(u64::MAX));
                    self.review_drafts.insert(card_id.to_owned(), (None, ver));
                }
            }
            "configuration.open" => {
                if let Ok(terminal) =
                    serde_json::from_value::<TerminalEntry>(reply["terminal"].clone())
                {
                    self.record_terminal(terminal, host);
                }
                if let Ok(session) =
                    serde_json::from_value::<ConfigurationSession>(reply["session"].clone())
                {
                    let replace = self
                        .configuration_sessions
                        .get(&session.id)
                        .is_none_or(|prev| prev.generation <= session.generation);
                    if replace {
                        self.configuration_sessions
                            .insert(session.id.clone(), session);
                    }
                }
            }
            "worktree.create" => {
                let created_wt =
                    serde_json::from_value::<ManagedWorktree>(reply["worktree"].clone()).ok();
                if let Some(wt) = created_wt.clone() {
                    self.worktrees.record_upsert(wt, host);
                }
                if let Ok(terminal) =
                    serde_json::from_value::<TerminalEntry>(reply["terminal"].clone())
                {
                    if let (Some(wt), Some(runtime)) =
                        (created_wt.as_ref(), terminal.runtime.as_ref())
                        && let (Some(core_id), Some(pty_id)) =
                            (runtime.core_id.as_ref(), runtime.terminal.as_ref())
                    {
                        self.record_terminal_hint(TerminalContext {
                            terminal_id: terminal.id.clone(),
                            core_id: core_id.clone(),
                            terminal: pty_id.clone(),
                            cwd: Some(wt.path.clone()),
                            directory_root: Some(wt.path.clone()),
                            project_id: Some(wt.project_id.clone()),
                            card_id: None,
                            worktree_id: Some(wt.id.clone()),
                            branch: Some(wt.branch.clone()),
                            dirty: false,
                            ..Default::default()
                        });
                    }
                    self.record_terminal(terminal, host);
                }
            }
            "worktree.promote" => {
                if let Ok(card) = serde_json::from_value::<Card>(reply.clone()) {
                    self.record_card(card);
                }
                if let Some(wt_id) = reply["promoted_from_worktree_id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                {
                    self.worktrees.record_delete(wt_id);
                }
            }
            "comment.add" | "comment.update" => {
                self.record_comment(reply);
            }
            "comment.delete" => {
                if reply["deleted"] == true {
                    if let (Some(card_id), Some(rev)) = (
                        reply["card_id"].as_str().filter(|s| !s.is_empty()),
                        reply["revision"].as_u64(),
                    ) {
                        self.record_card_revision(card_id, rev);
                    }
                    if let Some(cid) = reply["comment_id"].as_str() {
                        self.comments.remove(cid);
                        self.deleted_comments.insert(cid.to_owned());
                    }
                }
            }
            "notifications.read" => {
                if let Ok(read) = serde_json::from_value::<CardRead>(reply.clone()) {
                    self.record_card_reads(&[read]);
                }
            }
            "schedule.toggle" => {
                if let Ok(mut state) = serde_json::from_value::<ScheduleState>(reply.clone()) {
                    if state.host_id.is_empty() {
                        state.host_id = host.to_owned();
                    }
                    self.schedule_states.insert(state.id.clone(), state);
                }
            }
            "schedule.delete" => {
                if reply["deleted"] == true
                    && let (Some(project_id), Some(filename), Some(rule_id)) = (
                        reply["project_id"].as_str(),
                        reply["filename"].as_str(),
                        reply["rule_id"].as_str(),
                    )
                {
                    self.schedule_states.retain(|_, st| {
                        !(st.project_id == project_id
                            && st.filename == filename
                            && st.rule_id == rule_id)
                    });
                    self.deleted_schedules.insert((
                        project_id.to_owned(),
                        filename.to_owned(),
                        rule_id.to_owned(),
                    ));
                }
            }
            "chat.thread.create" | "chat.thread.update" => {
                if let Ok(thread) =
                    serde_json::from_value::<ChatThreadSummary>(reply["thread"].clone())
                {
                    self.record_chat_thread(thread, host, remote_write_gen);
                }
            }
            "chat.thread.delete" => {
                if reply["deleted"] == true
                    && let Some(tid) = reply["thread_id"].as_str()
                {
                    self.chat_threads.remove(tid);
                    self.chat_read_cursors.remove(tid);
                    self.deleted_chat_threads.insert(tid.to_owned());
                }
            }
            "chat.mark_read" => {
                if let (Some(tid), Some(seq)) = (
                    reply["read_cursor"]["thread_id"].as_str(),
                    reply["read_cursor"]["last_read_sequence"].as_u64(),
                ) && seq <= i64::MAX as u64
                {
                    self.chat_read_cursors
                        .entry(tid.to_owned())
                        .and_modify(|cur| *cur = (*cur).max(seq))
                        .or_insert(seq);
                }
            }
            "action.resolve" => {
                if let Ok(action) = serde_json::from_value::<PendingAction>(reply["action"].clone())
                {
                    self.pending_actions.insert(action.id.clone(), action);
                }
            }
            "bot.create" => {
                if let Ok(bot) = serde_json::from_value::<Bot>(reply["bot"].clone()) {
                    self.bots.record_upsert(bot, host);
                }
                if let Ok(thread) =
                    serde_json::from_value::<ChatThreadSummary>(reply["thread"].clone())
                {
                    self.record_chat_thread(thread, host, remote_write_gen);
                }
            }
            "bot.update" => {
                if let Ok(bot) = serde_json::from_value::<Bot>(reply["bot"].clone()) {
                    self.bots.record_upsert(bot, host);
                }
            }
            "bot.delete" => {
                if reply["deleted"] == true
                    && let Some(bot_id) = reply["bot_id"].as_str().filter(|s| !s.is_empty())
                {
                    self.bots.record_delete(bot_id);
                }
            }
            "bot.schedule.create" | "bot.schedule.update" => {
                if let Ok(schedule) =
                    serde_json::from_value::<BotSchedule>(reply["schedule"].clone())
                {
                    self.bot_schedules.record_upsert(schedule, host);
                }
            }
            "bot.schedule.delete" => {
                if reply["deleted"] == true
                    && let Some(id) = reply["id"].as_str().filter(|s| !s.is_empty())
                {
                    self.bot_schedules.record_delete(id);
                }
            }
            "snippet.create" | "snippet.update" => {
                if let Ok(snippet) =
                    serde_json::from_value::<PromptSnippet>(reply["snippet"].clone())
                {
                    self.prompt_snippets.record_upsert(snippet, host);
                }
            }
            "snippet.delete" => {
                if reply["deleted"] == true
                    && let Some(id) = reply["id"].as_str().filter(|s| !s.is_empty())
                {
                    self.prompt_snippets.record_delete(id);
                }
            }
            "workflow.trigger" => match reply["status"].as_str() {
                Some("queued") => {
                    if let Ok(qw) =
                        serde_json::from_value::<QueuedWorkflowTrigger>(reply["queued"].clone())
                    {
                        self.queued_workflows.record_upsert(qw, host);
                    }
                }
                Some("started") => {
                    if let Some(tid) = reply["card_thread_id"].as_str().filter(|s| !s.is_empty()) {
                        self.queued_workflows.record_delete(tid);
                    }
                    if let Ok(card) = serde_json::from_value::<Card>(reply["card"].clone()) {
                        self.record_card(card);
                    }
                    if let Ok(run) = serde_json::from_value::<WorkflowRun>(reply["run"].clone()) {
                        self.workflow_runs
                            .insert(run.id.clone(), (run, host.to_owned()));
                    }
                }
                _ => {}
            },
            "workflow.queue.cancel" => {
                if let Some(tid) = reply["thread_id"].as_str().filter(|s| !s.is_empty()) {
                    self.queued_workflows.record_delete(tid);
                }
            }
            "autopilot.start" | "autopilot.pause" | "autopilot.drain" | "autopilot.resume"
            | "autopilot.stop" | "autopilot.update" => {
                if let Ok(ap) =
                    serde_json::from_value::<ProjectAutopilot>(reply["autopilot"].clone())
                {
                    self.record_project_autopilot(ap, host);
                }
            }
            "acp.runtimes.set_default" => {
                if let Some(agent) = reply["default_acp_agent"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let stamp = self.alloc_write_stamp(host, remote_write_gen);
                    self.default_acp_agent = Some((agent.to_owned(), stamp));
                }
            }
            "channel.account.create" | "channel.account.update" | "channel.account.test" => {
                if let Ok(account) =
                    serde_json::from_value::<ChannelAccountSummary>(reply["account"].clone())
                {
                    self.channel_accounts.record_upsert(account, host);
                }
            }
            "channel.account.delete" => {
                if reply["deleted"] == true
                    && let Some(id) = reply["account_id"].as_str().filter(|s| !s.is_empty())
                {
                    self.channel_accounts.record_delete(id);
                }
            }
            "channel.binding.upsert" => {
                if let Ok(binding) =
                    serde_json::from_value::<ChannelBinding>(reply["binding"].clone())
                {
                    self.channel_bindings.record_upsert(binding, host);
                }
            }
            "channel.binding.delete" => {
                if reply["deleted"] == true
                    && let Some(id) = reply["binding_id"].as_str().filter(|s| !s.is_empty())
                {
                    self.channel_bindings.record_delete(id);
                }
            }
            "channel.pairing.approve" | "channel.pairing.reject" => {
                if let Ok(pairing) =
                    serde_json::from_value::<PairingRequest>(reply["pairing"].clone())
                {
                    self.record_channel_pairing(pairing);
                }
                if let Ok(account) =
                    serde_json::from_value::<ChannelAccountSummary>(reply["account"].clone())
                {
                    self.channel_accounts.record_upsert(account, host);
                }
            }
            "chat.send" | "chat.steer" => {
                if reply["offline_queued"] == true {
                    return;
                }
                if let Ok(msg) = serde_json::from_value::<ChatMessage>(reply["message"].clone()) {
                    let started_turn = reply["assistant_message_id"]
                        .as_str()
                        .map(str::trim)
                        .is_some_and(|s| !s.is_empty())
                        || reply["native_steer"].as_bool() == Some(true);
                    let key = (msg.thread_id.clone(), host.to_owned());
                    self.chat_cancelled_turns.remove(&key);
                    let receipt = ChatActivityReceipt {
                        last_sequence: msg.sequence,
                        last_message_at: msg.created_at,
                        last_preview: msg.preview_text(140),
                        started_turn,
                    };
                    let replace = self
                        .chat_activity
                        .get(&key)
                        .is_none_or(|prev| prev.last_sequence <= receipt.last_sequence);
                    if replace {
                        self.chat_activity.insert(key, receipt);
                    }
                }
            }
            "chat.cancel" => {
                if reply["offline_queued"] == true {
                    return;
                }
                if reply["cancelled"] == true
                    && let Some(tid) = reply["thread_id"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                {
                    let key = (tid.to_owned(), host.to_owned());
                    if let Some(act) = self.chat_activity.get_mut(&key) {
                        act.started_turn = false;
                    }
                    self.chat_cancelled_turns.insert(key);
                }
            }
            "bot.memory.update" | "host.set_primary" => {}
            "env.save" => {
                if let Ok(meta) =
                    serde_json::from_value::<BTreeMap<String, EnvEntryMeta>>(reply["env"].clone())
                {
                    let scope = reply["scope"].as_str().unwrap_or("");
                    let target_id = reply["target_id"].as_str().unwrap_or("");
                    let snap_key = reply["snapshot_key"].as_str().unwrap_or("");
                    let host_id = host.trim();
                    let key = if scope == "global" {
                        "global".to_owned()
                    } else if scope == "agent" && !host_id.is_empty() && host_id != "local" {
                        Snapshot::agent_env_key(host_id, target_id)
                    } else {
                        snap_key.to_owned()
                    };
                    if !key.is_empty() {
                        let stamp = self.alloc_write_stamp(host, remote_write_gen);
                        self.env_updates.insert(key, (meta, stamp));
                    }
                }
            }
            "project.agents" => {
                if let Ok(project) = serde_json::from_value::<Project>(reply.clone()) {
                    let stamp = self.alloc_write_stamp(host, remote_write_gen);
                    self.projects.insert(project.id.clone(), (project, stamp));
                }
            }
            "notifications.read_all" => {}
            _ => {
                if let Ok(card) = serde_json::from_value::<Card>(reply.clone()) {
                    self.record_card(card);
                }
            }
        }
    }

    fn record_card_revision(&mut self, card_id: &str, rev: u64) {
        assert!(
            !card_id.is_empty(),
            "CommittedWrites record_card_revision invariant violated: empty card_id"
        );
        self.card_revisions
            .entry(card_id.to_owned())
            .and_modify(|cur| *cur = (*cur).max(rev))
            .or_insert(rev);
        if let Some(saved) = self.cards.get_mut(card_id)
            && saved.revision < rev
        {
            saved.revision = rev;
        }
        assert!(
            self.card_revisions
                .get(card_id)
                .copied()
                .is_some_and(|r| r >= rev)
                && self.cards.get(card_id).is_none_or(|c| c.revision >= rev),
            "CommittedWrites record_card_revision pair invariant violated for card {card_id}: incoming rev={rev}"
        );
    }

    pub fn overlay(&self, snapshot: &mut Snapshot) {
        for (terminal, host) in self.terminals.values() {
            // Never overwrite a newer runtime observation (exit, close or rename).
            if let Some(existing) = snapshot.terminals.iter_mut().find(|t| t.id == terminal.id) {
                if terminal_is_newer(terminal, existing) {
                    *existing = terminal.clone();
                }
            } else {
                snapshot.terminals.push(terminal.clone());
            }
            snapshot
                .client
                .record_entity_host(terminal.id.clone(), host.clone());
        }
        for (tid, (name, _)) in &self.terminal_renames {
            if let Some(existing) = snapshot.terminals.iter_mut().find(|t| &t.id == tid) {
                existing.name = name.clone();
            }
        }
        for hint in self.terminal_hints.values() {
            if !hint_applies(snapshot, hint) {
                continue;
            }
            // An unknown context is not a cwd observation. Keep placement until
            // Core actually observes a directory for this exact runtime binding.
            if let Some(context) = snapshot
                .terminal_contexts
                .iter_mut()
                .find(|c| c.terminal_id == hint.terminal_id)
            {
                if context.cwd.is_none() {
                    *context = hint.clone();
                }
            } else {
                snapshot.terminal_contexts.push(hint.clone());
            }
        }
        for card in self.cards.values() {
            if let Some(saved) = snapshot.cards.iter_mut().find(|c| c.id == card.id) {
                if saved.revision < card.revision {
                    *saved = card.clone();
                }
            } else {
                snapshot.cards.push(card.clone());
            }
            let host = snapshot.project_host(&card.project_id).to_owned();
            snapshot.client.record_entity_host(card.id.clone(), host);
        }
        if !self.removed_cards.is_empty() {
            for card in &mut snapshot.cards {
                if self.removed_cards.contains(&card.id) && card.removed_at.is_none() {
                    card.removed_at = Some(card.created_at.max(1));
                }
            }
        }
        for (card_id, &rev) in &self.card_revisions {
            if let Some(saved) = snapshot.cards.iter_mut().find(|c| &c.id == card_id)
                && saved.revision < rev
            {
                saved.revision = rev;
            }
        }
        for read in self.card_reads.values() {
            if let Some(existing) = snapshot
                .card_reads
                .iter_mut()
                .find(|r| r.card_id == read.card_id)
            {
                existing.sequence = existing.sequence.max(read.sequence);
            } else {
                snapshot.card_reads.push(read.clone());
            }
        }
        for st in self.schedule_states.values() {
            if let Some(existing) = snapshot.schedule_states.iter_mut().find(|s| s.id == st.id) {
                if st.updated_at >= existing.updated_at {
                    *existing = st.clone();
                }
            } else {
                snapshot.schedule_states.push(st.clone());
            }
        }
        for (card_id, (draft_opt, ver)) in &self.review_drafts {
            match draft_opt {
                Some(draft) => {
                    if let Some(existing) = snapshot
                        .review_drafts
                        .iter_mut()
                        .find(|d| d.card_id == draft.card_id)
                    {
                        if existing.revision < draft.revision
                            || (existing.revision == draft.revision
                                && existing.updated_at < draft.updated_at)
                        {
                            *existing = draft.clone();
                        }
                    } else {
                        snapshot.review_drafts.push(draft.clone());
                    }
                }
                None => {
                    snapshot.review_drafts.retain(|d| {
                        !(d.card_id == *card_id && d.revision.max(d.updated_at) <= *ver)
                    });
                }
            }
        }
        self.worktrees
            .overlay(&mut snapshot.worktrees, &mut snapshot.client);
        for session in self.configuration_sessions.values() {
            if let Some(existing) = snapshot
                .configuration_sessions
                .iter_mut()
                .find(|s| s.id == session.id)
            {
                if existing.generation < session.generation {
                    *existing = session.clone();
                }
            } else {
                snapshot.configuration_sessions.push(session.clone());
            }
        }
        for (project, _) in self.projects.values() {
            if let Some(existing) = snapshot.projects.iter_mut().find(|p| p.id == project.id) {
                *existing = project.clone();
            }
        }
        for (ap, host) in self.project_autopilots.values() {
            if let Some(existing) = snapshot
                .project_autopilots
                .iter_mut()
                .find(|a| a.project_id == ap.project_id)
            {
                if existing.revision <= ap.revision {
                    *existing = ap.clone();
                }
            } else {
                snapshot.project_autopilots.push(ap.clone());
            }
            if !host.is_empty() {
                snapshot
                    .client
                    .record_entity_host(ap.thread_id.clone(), host.clone());
            }
        }
        if !self.deleted_schedules.is_empty() {
            snapshot.schedule_states.retain(|s| {
                !self.deleted_schedules.contains(&(
                    s.project_id.clone(),
                    s.filename.clone(),
                    s.rule_id.clone(),
                ))
            });
        }
        for (key, (meta, _)) in &self.env_updates {
            if key == "global" {
                snapshot.global_env = meta.clone();
            } else if meta.is_empty() {
                snapshot.scoped_env.remove(key);
            } else {
                snapshot.scoped_env.insert(key.clone(), meta.clone());
            }
        }
        if !self.deleted_chat_threads.is_empty() {
            snapshot
                .chat_threads
                .retain(|t| !self.deleted_chat_threads.contains(&t.id));
        }
        for (thread, stamp) in self.chat_threads.values() {
            if let Some(existing) = snapshot.chat_threads.iter_mut().find(|t| t.id == thread.id) {
                existing.title = thread.title.clone();
                existing.archived = thread.archived;
                existing.acp_agent = thread.acp_agent.clone();
                existing.acp_model = thread.acp_model.clone();
                existing.reasoning_effort = thread.reasoning_effort.clone();
                existing.orchestrator = thread.orchestrator.clone();
                existing.selected_worktree_path = thread.selected_worktree_path.clone();
                existing.pinned = thread.pinned;
                if thread.last_sequence > existing.last_sequence {
                    existing.last_sequence = thread.last_sequence;
                }
                if thread.last_message_at > existing.last_message_at {
                    existing.last_message_at = thread.last_message_at;
                }
            } else {
                snapshot.chat_threads.push(thread.clone());
            }
            snapshot
                .client
                .record_entity_host(thread.id.clone(), stamp.host.clone());
        }
        for (tid, &seq) in &self.chat_read_cursors {
            if let Some(existing) = snapshot.chat_threads.iter_mut().find(|t| &t.id == tid)
                && existing.last_read_sequence < seq
            {
                existing.last_read_sequence = seq;
                if seq >= existing.last_sequence {
                    existing.unread_count = 0;
                    existing.has_unread_error = false;
                    existing.last_error = None;
                } else {
                    existing.unread_count = existing
                        .unread_count
                        .min(existing.last_sequence.saturating_sub(seq));
                }
            }
        }
        for ((tid, host), receipt) in &self.chat_activity {
            let matched_idx = snapshot
                .chat_threads
                .iter()
                .position(|t| chat_thread_matches(snapshot, tid, host, &t.id));
            if let Some(idx) = matched_idx {
                let existing = &mut snapshot.chat_threads[idx];
                if receipt.last_sequence > existing.last_sequence {
                    existing.last_sequence = receipt.last_sequence;
                    existing.last_message_at =
                        existing.last_message_at.max(receipt.last_message_at);
                    if let Some(ref preview) = receipt.last_preview {
                        existing.last_preview = Some(preview.clone());
                    }
                    if receipt.started_turn
                        && !existing
                            .active_acp_state
                            .is_some_and(AcpSessionState::is_active)
                    {
                        existing.active_acp_state = Some(AcpSessionState::Starting);
                    }
                }
            }
        }
        for (tid, host) in &self.chat_cancelled_turns {
            let matched_ids: Vec<String> = snapshot
                .chat_threads
                .iter()
                .filter(|t| chat_thread_matches(snapshot, tid, host, &t.id))
                .map(|t| t.id.clone())
                .collect();
            for existing in &mut snapshot.chat_threads {
                if matched_ids.contains(&existing.id) {
                    existing.active_acp_state = None;
                }
            }
            for sess in &mut snapshot.acp_sessions {
                if matched_ids.contains(&sess.thread_id) && sess.state.is_active() {
                    sess.state = AcpSessionState::Interrupted;
                }
            }
        }
        self.bots.overlay(&mut snapshot.bots, &mut snapshot.client);
        self.bot_schedules
            .overlay(&mut snapshot.bot_schedules, &mut snapshot.client);
        self.prompt_snippets
            .overlay(&mut snapshot.prompt_snippets, &mut snapshot.client);
        self.queued_workflows
            .overlay(&mut snapshot.queued_workflows, &mut snapshot.client);
        for (run, host) in self.workflow_runs.values() {
            if !snapshot.workflow_runs.iter().any(|r| r.id == run.id) {
                snapshot.workflow_runs.push(run.clone());
            }
            snapshot
                .client
                .record_entity_host(run.id.clone(), host.clone());
        }
        for action in self.pending_actions.values() {
            if let Some(existing) = snapshot
                .pending_actions
                .iter_mut()
                .find(|a| a.id == action.id)
                && (existing.status == PendingActionStatus::Open
                    || action.resolved_at.unwrap_or(0) >= existing.resolved_at.unwrap_or(0))
            {
                *existing = action.clone();
            }
        }
        self.channel_accounts
            .overlay(&mut snapshot.channel_accounts, &mut snapshot.client);
        self.channel_accounts
            .retain_non_tombstoned(&mut snapshot.channel_bindings, |b| &b.account_id);
        self.channel_accounts
            .retain_non_tombstoned(&mut snapshot.channel_pairings, |p| &p.account_id);
        self.channel_bindings
            .overlay(&mut snapshot.channel_bindings, &mut snapshot.client);
        for pairing in self.channel_pairings.values() {
            if let Some(existing) = snapshot
                .channel_pairings
                .iter_mut()
                .find(|p| p.id == pairing.id)
                && (existing.status == PairingStatus::Pending
                    || pairing.resolved_at.unwrap_or(0) >= existing.resolved_at.unwrap_or(0))
            {
                *existing = pairing.clone();
            }
        }
        if let Some((agent, _)) = &self.default_acp_agent {
            snapshot.default_acp_agent = Some(agent.clone());
        }
    }

    /// Reconcile only terminal and terminal-context receipts for a lightweight
    /// `runtime.state` refresh, leaving durable card/draft/project receipts intact.
    pub fn reconcile_runtime(&mut self, snapshot: &mut Snapshot) {
        self.reconcile_runtime_at(snapshot, None);
    }

    /// Causality-aware variant of [`Self::reconcile_runtime`].
    pub fn reconcile_runtime_at(
        &mut self,
        snapshot: &mut Snapshot,
        fetch_started_write_epoch: Option<u64>,
    ) {
        self.record_observed_terminal_contexts(snapshot);
        self.terminal_hints.retain(|id, hint| {
            (hint_applies(snapshot, hint) || self.terminals.contains_key(id))
                && !snapshot
                    .terminal_contexts
                    .iter()
                    .any(|c| c.terminal_id == *id && c.cwd.is_some())
        });
        self.terminals.retain(|id, (terminal, _)| {
            match snapshot.terminals.iter().find(|t| &t.id == id) {
                None => true,
                Some(snap) => terminal_is_newer(terminal, snap),
            }
        });
        self.terminal_renames.retain(|id, (name, stamp)| {
            !Self::stamp_causally_covered(stamp, snapshot, fetch_started_write_epoch, false)
                && snapshot
                    .terminals
                    .iter()
                    .any(|t| &t.id == id && &t.name != name)
        });
        for (terminal, host) in self.terminals.values() {
            if let Some(existing) = snapshot.terminals.iter_mut().find(|t| t.id == terminal.id) {
                if terminal_is_newer(terminal, existing) {
                    *existing = terminal.clone();
                }
            } else {
                snapshot.terminals.push(terminal.clone());
            }
            snapshot
                .client
                .record_entity_host(terminal.id.clone(), host.clone());
        }
        for (tid, (name, _)) in &self.terminal_renames {
            if let Some(existing) = snapshot.terminals.iter_mut().find(|t| &t.id == tid) {
                existing.name = name.clone();
            }
        }
        for hint in self.terminal_hints.values() {
            if !hint_applies(snapshot, hint) {
                continue;
            }
            if let Some(context) = snapshot
                .terminal_contexts
                .iter_mut()
                .find(|c| c.terminal_id == hint.terminal_id)
            {
                if context.cwd.is_none() {
                    *context = hint.clone();
                }
            } else {
                snapshot.terminal_contexts.push(hint.clone());
            }
        }
        self.apply_last_terminal_contexts(snapshot);
    }

    /// Drop a receipt only after the authoritative snapshot includes it. A
    /// newer Card revision or edited/deleted comment must always win.
    pub fn reconcile(&mut self, snapshot: &mut Snapshot) {
        self.reconcile_at(snapshot, None);
    }

    /// Causality-aware reconciliation: when `fetch_started_write_epoch` is `Some(epoch)`
    /// (captured before the authoritative snapshot fetch began), equality-reconciled
    /// receipts with `stamp.epoch < epoch` are causally guaranteed to be included in the
    /// server snapshot and are dropped even if another client concurrently modified or
    /// deleted the entity. Receipts recorded at or after `epoch` are retained to preserve
    /// mid-RTT read-your-writes.
    pub fn reconcile_at(
        &mut self,
        snapshot: &mut Snapshot,
        fetch_started_write_epoch: Option<u64>,
    ) {
        self.record_observed_terminal_contexts(snapshot);
        self.terminal_hints.retain(|id, hint| {
            (hint_applies(snapshot, hint) || self.terminals.contains_key(id))
                && !snapshot
                    .terminal_contexts
                    .iter()
                    .any(|c| c.terminal_id == *id && c.cwd.is_some())
        });
        self.terminals.retain(|id, (terminal, _)| {
            match snapshot.terminals.iter().find(|t| &t.id == id) {
                None => true,
                Some(snap) => terminal_is_newer(terminal, snap),
            }
        });
        self.terminal_renames.retain(|id, (name, stamp)| {
            !Self::stamp_causally_covered(stamp, snapshot, fetch_started_write_epoch, true)
                && snapshot
                    .terminals
                    .iter()
                    .any(|t| &t.id == id && &t.name != name)
        });
        let cards_before = self.cards.len();
        let card_revs_before = self.card_revisions.len();
        let removed_before = self.removed_cards.len();
        self.cards.retain(|id, card| {
            !snapshot
                .cards
                .iter()
                .any(|c| &c.id == id && c.revision >= card.revision)
        });
        self.removed_cards.retain(|id| {
            snapshot
                .cards
                .iter()
                .any(|c| &c.id == id && c.removed_at.is_none())
        });
        self.card_revisions.retain(|id, rev| {
            snapshot
                .cards
                .iter()
                .any(|c| &c.id == id && c.revision < *rev)
                || self.cards.contains_key(id)
        });
        assert!(
            self.cards.len() <= cards_before
                && self.card_revisions.len() <= card_revs_before
                && self.removed_cards.len() <= removed_before
                && self.card_revisions.len() >= self.cards.len(),
            "CommittedWrites reconcile_at card pair invariant violated: cards={} (before={cards_before}), card_revisions={} (before={card_revs_before}), removed_cards={} (before={removed_before})",
            self.cards.len(),
            self.card_revisions.len(),
            self.removed_cards.len()
        );
        self.card_reads.retain(|id, read| {
            !snapshot
                .card_reads
                .iter()
                .any(|r| &r.card_id == id && r.sequence >= read.sequence)
        });
        self.schedule_states.retain(|id, st| {
            !snapshot
                .schedule_states
                .iter()
                .any(|s| &s.id == id && s.updated_at >= st.updated_at)
        });
        self.deleted_schedules.retain(|(pid, fname, rid)| {
            snapshot
                .schedule_states
                .iter()
                .any(|s| s.project_id == *pid && s.filename == *fname && s.rule_id == *rid)
        });
        self.review_drafts
            .retain(|card_id, (draft_opt, ts)| match draft_opt {
                Some(draft) => !snapshot
                    .review_drafts
                    .iter()
                    .any(|d| d.card_id == *card_id && d.updated_at >= draft.updated_at),
                None => snapshot
                    .review_drafts
                    .iter()
                    .any(|d| d.card_id == *card_id && d.updated_at <= *ts),
            });
        self.worktrees.reconcile(&snapshot.worktrees);
        self.configuration_sessions.retain(|id, session| {
            !snapshot
                .configuration_sessions
                .iter()
                .any(|s| &s.id == id && s.generation >= session.generation)
        });
        self.projects.retain(|id, (proj, stamp)| {
            !Self::stamp_causally_covered(stamp, snapshot, fetch_started_write_epoch, true)
                && snapshot.projects.iter().any(|p| &p.id == id && p != proj)
        });
        self.env_updates.retain(|key, (meta, stamp)| {
            if Self::stamp_causally_covered(stamp, snapshot, fetch_started_write_epoch, true) {
                return false;
            }
            if key == "global" {
                snapshot.global_env != *meta
            } else if meta.is_empty() {
                snapshot.scoped_env.get(key).is_some_and(|m| !m.is_empty())
            } else {
                snapshot.scoped_env.get(key) != Some(meta)
            }
        });
        self.chat_threads.retain(|id, (saved, stamp)| {
            !Self::stamp_causally_covered(stamp, snapshot, fetch_started_write_epoch, true)
                && !snapshot.chat_threads.iter().any(|t| {
                    &t.id == id
                        && t.title == saved.title
                        && t.pinned == saved.pinned
                        && t.archived == saved.archived
                        && t.acp_agent == saved.acp_agent
                        && t.acp_model == saved.acp_model
                        && t.reasoning_effort == saved.reasoning_effort
                        && t.orchestrator == saved.orchestrator
                        && t.selected_worktree_path == saved.selected_worktree_path
                })
        });
        self.deleted_chat_threads
            .retain(|id| snapshot.chat_threads.iter().any(|t| &t.id == id));
        self.chat_read_cursors.retain(|id, seq| {
            snapshot
                .chat_threads
                .iter()
                .any(|t| &t.id == id && t.last_read_sequence < *seq)
        });
        self.chat_activity.retain(|(tid, host), receipt| {
            if let Some(snap_thread) = snapshot
                .chat_threads
                .iter()
                .find(|t| chat_thread_matches(snapshot, tid, host, &t.id))
            {
                snap_thread.last_sequence < receipt.last_sequence
            } else {
                self.chat_threads.iter().any(|(cand_id, (saved, stamp))| {
                    let matched = if cand_id == tid {
                        host.is_empty()
                            || stamp.host == *host
                            || (stamp.host.is_empty() && snapshot.host_of(cand_id) == host)
                    } else {
                        !host.is_empty()
                            && host != "local"
                            && canban_types::split_qualified_host_id(tid).is_none()
                            && *cand_id == canban_types::qualify_host_id(host, tid)
                    };
                    matched && saved.last_sequence < receipt.last_sequence
                })
            }
        });
        self.chat_cancelled_turns.retain(|(tid, host)| {
            let matched_ids: Vec<&str> = snapshot
                .chat_threads
                .iter()
                .filter(|t| chat_thread_matches(snapshot, tid, host, &t.id))
                .map(|t| t.id.as_str())
                .collect();
            snapshot.chat_threads.iter().any(|t| {
                matched_ids.contains(&t.id.as_str())
                    && t.active_acp_state.is_some_and(AcpSessionState::is_active)
            }) || snapshot
                .acp_sessions
                .iter()
                .any(|s| matched_ids.contains(&s.thread_id.as_str()) && s.state.is_active())
        });
        self.bots.reconcile(&snapshot.bots);
        self.bot_schedules.reconcile(&snapshot.bot_schedules);
        self.prompt_snippets.reconcile(&snapshot.prompt_snippets);
        self.queued_workflows.reconcile(&snapshot.queued_workflows);
        self.workflow_runs
            .retain(|id, _| !snapshot.workflow_runs.iter().any(|r| &r.id == id));
        self.project_autopilots.retain(|pid, (saved, _)| {
            !snapshot
                .project_autopilots
                .iter()
                .any(|a| &a.project_id == pid && a.revision >= saved.revision)
        });
        self.pending_actions.retain(|id, _| {
            snapshot
                .pending_actions
                .iter()
                .any(|a| &a.id == id && a.status == PendingActionStatus::Open)
        });
        self.channel_accounts.reconcile(&snapshot.channel_accounts);
        self.channel_bindings.reconcile(&snapshot.channel_bindings);
        self.channel_pairings.retain(|id, _| {
            snapshot
                .channel_pairings
                .iter()
                .any(|p| &p.id == id && p.status == PairingStatus::Pending)
        });
        if let Some((agent, stamp)) = &self.default_acp_agent
            && (Self::stamp_causally_covered(stamp, snapshot, fetch_started_write_epoch, true)
                || snapshot.default_acp_agent.as_deref() == Some(agent.as_str()))
        {
            self.default_acp_agent = None;
        }
        self.overlay(snapshot);
        self.apply_last_terminal_contexts(snapshot);
    }

    pub fn overlay_card_events(&self, card_id: &str, events: &mut Vec<Event>) {
        let mut inserted = false;
        for event in self.comments.values().filter(|e| e.card_id == card_id) {
            if let Some(saved) = events.iter_mut().find(|e| e.id == event.id) {
                if saved.kind != "comment.deleted" && event_revision(event) > event_revision(saved)
                {
                    *saved = event.clone();
                }
            } else {
                events.push(event.clone());
                inserted = true;
            }
        }
        if !self.deleted_comments.is_empty() {
            for ev in events.iter_mut() {
                if self.deleted_comments.contains(&ev.id) && ev.kind != "comment.deleted" {
                    ev.kind = "comment.deleted".into();
                    ev.message = "Comment deleted".into();
                    ev.data["comment_id"] = json!(ev.id);
                }
            }
        }
        if inserted {
            events.sort_by_key(|e| e.sequence);
        }
    }

    pub fn reconcile_card_events(&mut self, card_id: &str, authoritative: &[Event]) {
        self.comments.retain(|id, ev| {
            if ev.card_id != card_id {
                return true;
            }
            !authoritative.iter().any(|e| {
                let same_target = e.id == *id || e.data["comment_id"].as_str() == Some(id.as_str());
                same_target
                    && (event_revision(e) >= event_revision(ev) || e.kind == "comment.deleted")
            })
        });
        self.deleted_comments.retain(|id| {
            !authoritative.iter().any(|e| {
                e.kind == "comment.deleted"
                    && (e.id == *id || e.data["comment_id"].as_str() == Some(id.as_str()))
            })
        });
    }
}

fn hint_applies(snapshot: &Snapshot, hint: &TerminalContext) -> bool {
    snapshot.terminals.iter().any(|t| {
        t.id == hint.terminal_id
            && t.runtime.as_ref().is_some_and(|r| {
                r.state != "finished"
                    && r.core_id.as_deref() == Some(hint.core_id.as_str())
                    && r.terminal.as_deref() == Some(hint.terminal.as_str())
            })
    })
}

/// Optimistic in-flight mutation patch applied at t=0ms on top of [`CommittedWrites`]
/// until the corresponding RPC completes (`Ok` -> handoff to `CommittedWrites`,
/// `Err` -> clean rollback to authoritative `Snapshot` + failure notification).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InFlightMutationKind {
    CardUpdate {
        title: String,
        body: String,
    },
    CardArchive {
        archived_at: u64,
    },
    CardRestore,
    CardRemove {
        removed_at: u64,
    },
    CardMove {
        stage: String,
    },
    CardResolve {
        resolved_at: u64,
    },
    CardReopen,
    CardHoldAutoMerge {
        hold: bool,
    },
    ThreadArchive {
        archived: bool,
    },
    ThreadRename {
        title: String,
    },
    ThreadDelete,
    ThreadMarkRead,
    ThreadOrchestrator {
        orchestrator: Option<OrchestratorConfig>,
    },
    ThreadEffort {
        reasoning_effort: Option<String>,
    },
    ThreadWorktree {
        selected_worktree_path: Option<String>,
    },
    ThreadSettingsUpdate {
        title: Option<String>,
        acp_agent: Option<String>,
        acp_model: Option<Option<String>>,
        reasoning_effort: Option<Option<String>>,
        orchestrator: Option<Option<OrchestratorConfig>>,
    },
    ActionResolve,
    BotToggle {
        enabled: bool,
    },
    BotAcpConfig {
        acp_agent: Option<String>,
        model: Option<Option<String>>,
        reasoning_effort: Option<Option<String>>,
        clear_orchestrator: bool,
    },
    BotOrchestrator {
        orchestrator: Option<OrchestratorConfig>,
    },
    BotSettingsUpdate {
        name: String,
        role_instruction: String,
        acp_agent: Option<String>,
        model: Option<Option<String>>,
        reasoning_effort: Option<Option<String>>,
        orchestrator: Option<Option<OrchestratorConfig>>,
    },
    BotDelete,
    BotScheduleToggle {
        enabled: bool,
    },
    BotScheduleDelete,
    SnippetUpdate {
        title: Option<String>,
        body: Option<String>,
        scope: Option<PromptSnippetScope>,
        project_id: Option<Option<String>>,
        pinned: Option<bool>,
    },
    SnippetDelete,
    WorkflowQueueCancel,
    AutopilotTransition {
        project_id: String,
        status: Option<AutopilotStatus>,
        pause_acknowledged: Option<bool>,
    },
    ChannelBindingDelete,
    ChannelAccountDelete,
    PairingResolve {
        approved: bool,
    },
    ScheduleToggle {
        enabled: bool,
    },
    ScheduleDelete,
    TerminalRename {
        name: Option<String>,
    },
    NotificationsRead {
        project_id: String,
        sequence: u64,
    },
    NotificationsReadAll {
        /// `(card_id, project_id, sequence)` tuples for every card marked read.
        reads: Vec<(String, String, u64)>,
    },
}

impl InFlightMutationKind {
    /// Passive read-cursor / notification acknowledgements that should never dim rows,
    /// block navigation, or prevent concurrent user write mutations on the same entity.
    pub fn is_passive_read(&self) -> bool {
        matches!(
            self,
            Self::ThreadMarkRead
                | Self::NotificationsRead { .. }
                | Self::NotificationsReadAll { .. }
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InFlightMutation {
    pub op_id: u64,
    pub entity_id: String,
    pub kind: InFlightMutationKind,
}

#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct InFlightMutations {
    next_op_id: u64,
    entries: Vec<InFlightMutation>,
}

enum SynthesizedThreadSeed<'a> {
    Bot(&'a Bot, String),
    Card(&'a Card),
}

fn push_synthesized_thread_summary<'a>(
    snapshot: &'a mut Snapshot,
    thread_id: &str,
    host_to_record: String,
    seed: SynthesizedThreadSeed<'_>,
) -> Option<&'a mut ChatThreadSummary> {
    let (owner, scope_id, bot_id, title, created_at) = match seed {
        SynthesizedThreadSeed::Bot(bot, title) => (
            ThreadOwner::Bot {
                bot_id: bot.id.clone(),
            },
            None,
            Some(bot.id.clone()),
            title,
            bot.created_at,
        ),
        SynthesizedThreadSeed::Card(card) => (
            ThreadOwner::Resource(ResourceRef::new(
                "card",
                card.id.clone(),
                Some(card.project_id.clone()),
            )),
            Some(card.project_id.clone()),
            None,
            card.title.clone(),
            card.created_at,
        ),
    };
    snapshot.chat_threads.push(ChatThreadSummary {
        id: thread_id.to_owned(),
        owner,
        scope_id,
        bot_id,
        title,
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: false,
        last_message_at: created_at,
        last_sequence: 0,
        last_read_sequence: 0,
        unread_count: 0,
        has_unread_error: false,
        last_error: None,
        last_preview: None,
        archived: false,
        active_acp_state: None,
        active_orchestration: None,
        external_channel: None,
        selected_worktree_path: None,
        created_at,
    });
    snapshot
        .client
        .record_entity_host(thread_id.to_owned(), host_to_record);
    snapshot.chat_threads.last_mut()
}

/// Authoritative thread-summary lookup with lazy optimistic synthesis for Bot primary
/// threads and Task (`thread:card:*`) threads not yet present in `snapshot.chat_threads`.
pub(crate) fn ensure_thread_summary_mut<'a>(
    snapshot: &'a mut Snapshot,
    thread_id: &str,
) -> Option<&'a mut ChatThreadSummary> {
    if let Some(pos) = snapshot.chat_threads.iter().position(|t| t.id == thread_id) {
        return snapshot.chat_threads.get_mut(pos);
    }
    let (host_opt, bare_id) = match canban_types::split_qualified_host_id(thread_id) {
        Some((h, b)) => (Some(h), b),
        None => (None, thread_id),
    };
    let expected_host = host_opt.unwrap_or("local");

    // Match main-thread aliases (`thread:main`, `thread:bot:main`, `thread:bot:chief`) on
    // the same host if already present.
    let is_main_alias = bare_id == MAIN_THREAD_ID
        || bare_id == "thread:main"
        || bare_id == crate::chats::state::LEGACY_CHIEF_THREAD_ID;
    if is_main_alias
        && let Some(pos) = snapshot.chat_threads.iter().position(|t| {
            let t_bare = canban_types::split_qualified_host_id(&t.id)
                .map(|(_, b)| b)
                .unwrap_or(t.id.as_str());
            (t_bare == MAIN_THREAD_ID
                || t_bare == "thread:main"
                || t_bare == crate::chats::state::LEGACY_CHIEF_THREAD_ID)
                && snapshot.host_of(&t.id) == expected_host
        })
    {
        return snapshot.chat_threads.get_mut(pos);
    }

    // Lazily materialize a Bot primary thread summary for optimistic / gallery projection.
    if is_main_alias || bare_id.starts_with("thread:bot:") {
        let wanted_bare_bot = if is_main_alias {
            MAIN_BOT_ID
        } else {
            bare_id.strip_prefix("thread:bot:").unwrap_or("")
        };
        let bot = snapshot
            .bots
            .iter()
            .find(|b| {
                if snapshot.host_of(&b.id) != expected_host {
                    return false;
                }
                let b_bare = canban_types::split_qualified_host_id(&b.id)
                    .map(|(_, bare)| bare)
                    .unwrap_or(b.id.as_str());
                if is_main_alias {
                    b.is_main() || b_bare == MAIN_BOT_ID || b_bare == "chief"
                } else {
                    b_bare == wanted_bare_bot
                }
            })
            .cloned()
            .or_else(|| crate::chats::state::bot_for_thread(snapshot, thread_id));
        if let Some(bot) = bot {
            let title = crate::chats::state::bot_display_name(&bot);
            let host_to_record = snapshot.host_of(&bot.id).to_owned();
            return push_synthesized_thread_summary(
                snapshot,
                thread_id,
                host_to_record,
                SynthesizedThreadSeed::Bot(&bot, title),
            );
        }
    }

    // Lazily materialize a Task (`thread:card:*`) thread summary for optimistic / gallery projection.
    if let Some(bare_card_id) = bare_id.strip_prefix("thread:card:") {
        let card = snapshot
            .cards
            .iter()
            .find(|c| {
                c.removed_at.is_none() && {
                    let c_bare = canban_types::split_qualified_host_id(&c.id)
                        .map(|(_, bare)| bare)
                        .unwrap_or(c.id.as_str());
                    c_bare == bare_card_id && snapshot.card_host(&c.id) == expected_host
                }
            })
            .cloned();
        if let Some(card) = card {
            let host_to_record = snapshot.card_host(&card.id).to_owned();
            return push_synthesized_thread_summary(
                snapshot,
                thread_id,
                host_to_record,
                SynthesizedThreadSeed::Card(&card),
            );
        }
    }

    None
}

impl InFlightMutations {
    pub fn begin(&mut self, entity_id: impl Into<String>, kind: InFlightMutationKind) -> u64 {
        let prev_len = self.entries.len();
        self.next_op_id = self.next_op_id.wrapping_add(1).max(1);
        let op_id = self.next_op_id;
        self.entries.push(InFlightMutation {
            op_id,
            entity_id: entity_id.into(),
            kind,
        });
        assert!(
            op_id >= 1 && self.entries.len() == prev_len + 1,
            "InFlightMutations begin invariant violated: op_id={op_id}, len={} (prev={prev_len})",
            self.entries.len()
        );
        op_id
    }

    pub fn finish(&mut self, op_id: u64) -> Option<InFlightMutation> {
        let pos = self.entries.iter().position(|e| e.op_id == op_id)?;
        let prev_len = self.entries.len();
        let removed = self.entries.remove(pos);
        assert!(
            removed.op_id == op_id && self.entries.len() == prev_len - 1,
            "InFlightMutations finish pair invariant violated for op_id={op_id}: removed={}, len={} (prev={prev_len})",
            removed.op_id,
            self.entries.len()
        );
        Some(removed)
    }

    pub fn is_entity_pending(&self, entity_id: &str) -> bool {
        self.entries.iter().any(|e| e.entity_id == entity_id)
    }

    pub fn is_entity_mutating(&self, entity_id: &str) -> bool {
        self.entries
            .iter()
            .any(|e| e.entity_id == entity_id && !e.kind.is_passive_read())
    }

    pub fn pending_entity_ids(&self) -> BTreeSet<String> {
        self.entries.iter().map(|e| e.entity_id.clone()).collect()
    }

    pub fn mutating_entity_ids(&self) -> BTreeSet<String> {
        self.entries
            .iter()
            .filter(|e| !e.kind.is_passive_read())
            .map(|e| e.entity_id.clone())
            .collect()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn entries(&self) -> &[InFlightMutation] {
        &self.entries
    }

    pub fn overlay(&self, snapshot: &mut Snapshot) {
        for entry in &self.entries {
            match &entry.kind {
                InFlightMutationKind::CardUpdate { title, body } => {
                    if let Some(card) = snapshot.cards.iter_mut().find(|c| c.id == entry.entity_id)
                    {
                        card.title = title.clone();
                        card.body = body.clone();
                    }
                }
                InFlightMutationKind::CardArchive { archived_at } => {
                    if let Some(card) = snapshot.cards.iter_mut().find(|c| c.id == entry.entity_id)
                    {
                        card.archived_at = Some(*archived_at);
                    }
                }
                InFlightMutationKind::CardRestore => {
                    if let Some(card) = snapshot.cards.iter_mut().find(|c| c.id == entry.entity_id)
                    {
                        card.archived_at = None;
                        card.removed_at = None;
                    }
                }
                InFlightMutationKind::CardRemove { removed_at } => {
                    if let Some(card) = snapshot.cards.iter_mut().find(|c| c.id == entry.entity_id)
                    {
                        card.removed_at = Some(*removed_at);
                    }
                }
                InFlightMutationKind::CardMove { stage } => {
                    if let Some(card) = snapshot.cards.iter_mut().find(|c| c.id == entry.entity_id)
                    {
                        card.stage = stage.clone();
                        card.attention = None;
                        card.human_gate = None;
                    }
                }
                InFlightMutationKind::CardResolve { resolved_at } => {
                    if let Some(card) = snapshot.cards.iter_mut().find(|c| c.id == entry.entity_id)
                    {
                        card.resolution = Some(CardResolution {
                            resolved_at: *resolved_at,
                            kind: "manual".into(),
                            reason: None,
                            actor: "user".into(),
                        });
                        card.attention = None;
                        card.human_gate = None;
                    }
                }
                InFlightMutationKind::CardReopen => {
                    if let Some(card) = snapshot.cards.iter_mut().find(|c| c.id == entry.entity_id)
                    {
                        card.resolution = None;
                    }
                }
                InFlightMutationKind::CardHoldAutoMerge { hold } => {
                    if let Some(card) = snapshot.cards.iter_mut().find(|c| c.id == entry.entity_id)
                    {
                        card.hold_auto_merge = *hold;
                    }
                }
                InFlightMutationKind::ThreadArchive { archived } => {
                    if let Some(thread) = snapshot
                        .chat_threads
                        .iter_mut()
                        .find(|t| t.id == entry.entity_id)
                    {
                        thread.archived = *archived;
                    }
                }
                InFlightMutationKind::ThreadRename { title } => {
                    if let Some(thread) = snapshot
                        .chat_threads
                        .iter_mut()
                        .find(|t| t.id == entry.entity_id)
                    {
                        thread.title = title.clone();
                    }
                }
                InFlightMutationKind::ThreadDelete => {
                    snapshot.chat_threads.retain(|t| t.id != entry.entity_id);
                }
                InFlightMutationKind::ThreadMarkRead => {
                    if let Some(thread) = snapshot
                        .chat_threads
                        .iter_mut()
                        .find(|t| t.id == entry.entity_id)
                    {
                        thread.last_read_sequence =
                            thread.last_read_sequence.max(thread.last_sequence);
                        thread.unread_count = 0;
                        thread.has_unread_error = false;
                        thread.last_error = None;
                    }
                }
                InFlightMutationKind::ThreadOrchestrator { orchestrator } => {
                    if let Some(thread) = ensure_thread_summary_mut(snapshot, &entry.entity_id) {
                        thread.orchestrator = orchestrator.clone();
                    }
                }
                InFlightMutationKind::ThreadEffort { reasoning_effort } => {
                    if let Some(thread) = ensure_thread_summary_mut(snapshot, &entry.entity_id) {
                        thread.reasoning_effort = reasoning_effort.clone();
                    }
                }
                InFlightMutationKind::ThreadWorktree {
                    selected_worktree_path,
                } => {
                    if let Some(thread) = ensure_thread_summary_mut(snapshot, &entry.entity_id) {
                        thread.selected_worktree_path = selected_worktree_path.clone();
                    }
                }
                InFlightMutationKind::ThreadSettingsUpdate {
                    title,
                    acp_agent,
                    acp_model,
                    reasoning_effort,
                    orchestrator,
                } => {
                    if let Some(thread) = ensure_thread_summary_mut(snapshot, &entry.entity_id) {
                        if let Some(t) = title {
                            thread.title = t.clone();
                        }
                        if let Some(agent) = acp_agent {
                            thread.acp_agent = Some(agent.clone());
                            if acp_model.is_none() {
                                thread.acp_model = None;
                            }
                        }
                        if let Some(m) = acp_model {
                            thread.acp_model = m.clone();
                        }
                        if let Some(eff) = reasoning_effort {
                            thread.reasoning_effort = eff.clone();
                        }
                        if let Some(orch) = orchestrator {
                            thread.orchestrator = orch.clone();
                        }
                    }
                }
                InFlightMutationKind::ActionResolve => {
                    if let Some(action) = snapshot
                        .pending_actions
                        .iter_mut()
                        .find(|a| a.id == entry.entity_id)
                    {
                        action.status = PendingActionStatus::Resolved;
                    }
                }
                InFlightMutationKind::BotToggle { enabled } => {
                    if let Some(bot) = snapshot.bots.iter_mut().find(|b| b.id == entry.entity_id) {
                        bot.enabled = *enabled;
                    }
                }
                InFlightMutationKind::BotAcpConfig {
                    acp_agent,
                    model,
                    reasoning_effort,
                    clear_orchestrator,
                } => {
                    if let Some(bot) = snapshot.bots.iter_mut().find(|b| b.id == entry.entity_id) {
                        if let Some(agent) = acp_agent {
                            bot.acp_agent = agent.clone();
                            bot.profile_id = agent.clone();
                            if model.is_none() {
                                bot.model = None;
                            }
                        }
                        if let Some(m) = model {
                            bot.model = m.clone();
                        }
                        if let Some(eff) = reasoning_effort {
                            bot.reasoning_effort = eff.clone();
                        }
                        if *clear_orchestrator {
                            bot.orchestrator = None;
                        }
                    }
                }
                InFlightMutationKind::BotOrchestrator { orchestrator } => {
                    if let Some(bot) = snapshot.bots.iter_mut().find(|b| b.id == entry.entity_id) {
                        bot.orchestrator = orchestrator.clone();
                    }
                }
                InFlightMutationKind::BotSettingsUpdate {
                    name,
                    role_instruction,
                    acp_agent,
                    model,
                    reasoning_effort,
                    orchestrator,
                } => {
                    if let Some(bot) = snapshot.bots.iter_mut().find(|b| b.id == entry.entity_id) {
                        bot.name = name.clone();
                        bot.role_instruction = role_instruction.clone();
                        if let Some(agent) = acp_agent {
                            bot.acp_agent = agent.clone();
                            bot.profile_id = agent.clone();
                        }
                        if let Some(m) = model {
                            bot.model = m.clone();
                        }
                        if let Some(eff) = reasoning_effort {
                            bot.reasoning_effort = eff.clone();
                        }
                        if let Some(orch) = orchestrator {
                            bot.orchestrator = orch.clone();
                        }
                    }
                }
                InFlightMutationKind::BotDelete => {
                    snapshot.bots.retain(|b| b.id != entry.entity_id);
                }
                InFlightMutationKind::BotScheduleToggle { enabled } => {
                    if let Some(sched) = snapshot
                        .bot_schedules
                        .iter_mut()
                        .find(|s| s.id == entry.entity_id)
                    {
                        sched.enabled = *enabled;
                    }
                }
                InFlightMutationKind::BotScheduleDelete => {
                    snapshot.bot_schedules.retain(|s| s.id != entry.entity_id);
                }
                InFlightMutationKind::SnippetUpdate {
                    title,
                    body,
                    scope,
                    project_id,
                    pinned,
                } => {
                    if let Some(snippet) = snapshot
                        .prompt_snippets
                        .iter_mut()
                        .find(|s| s.id == entry.entity_id)
                    {
                        if let Some(t) = title {
                            snippet.title = t.clone();
                        }
                        if let Some(b) = body {
                            snippet.body = b.clone();
                        }
                        if let Some(sc) = scope {
                            snippet.scope = *sc;
                        }
                        if let Some(pid) = project_id {
                            snippet.project_id = pid.clone();
                        }
                        if let Some(p) = pinned {
                            snippet.pinned = *p;
                        }
                    }
                }
                InFlightMutationKind::SnippetDelete => {
                    snapshot.prompt_snippets.retain(|s| s.id != entry.entity_id);
                }
                InFlightMutationKind::WorkflowQueueCancel => {
                    snapshot
                        .queued_workflows
                        .retain(|q| q.thread_id != entry.entity_id);
                }
                InFlightMutationKind::AutopilotTransition {
                    project_id,
                    status,
                    pause_acknowledged,
                } => {
                    if let Some(ap) = snapshot
                        .project_autopilots
                        .iter_mut()
                        .find(|a| a.project_id == *project_id)
                    {
                        if let Some(next_status) = status {
                            ap.status = *next_status;
                            match next_status {
                                AutopilotStatus::Paused => {
                                    ap.pause_reason = Some(AutopilotPauseReason::UserPaused);
                                    ap.pause_acknowledged = false;
                                }
                                AutopilotStatus::Running | AutopilotStatus::Off => {
                                    ap.pause_reason = None;
                                    ap.pause_summary = None;
                                    ap.pause_acknowledged = false;
                                }
                                AutopilotStatus::Draining => {}
                            }
                        }
                        if let Some(ack) = pause_acknowledged {
                            ap.pause_acknowledged = *ack;
                        }
                    }
                }
                InFlightMutationKind::ChannelBindingDelete => {
                    snapshot
                        .channel_bindings
                        .retain(|b| b.id != entry.entity_id);
                }
                InFlightMutationKind::ChannelAccountDelete => {
                    snapshot
                        .channel_accounts
                        .retain(|a| a.id != entry.entity_id);
                    snapshot
                        .channel_bindings
                        .retain(|b| b.account_id != entry.entity_id);
                    snapshot
                        .channel_pairings
                        .retain(|p| p.account_id != entry.entity_id);
                }
                InFlightMutationKind::PairingResolve { approved } => {
                    if let Some(pairing) = snapshot
                        .channel_pairings
                        .iter_mut()
                        .find(|p| p.id == entry.entity_id)
                    {
                        pairing.status = if *approved {
                            PairingStatus::Approved
                        } else {
                            PairingStatus::Rejected
                        };
                    }
                }
                InFlightMutationKind::ScheduleToggle { enabled } => {
                    if let Some(sched) = snapshot
                        .schedule_states
                        .iter_mut()
                        .find(|s| s.id == entry.entity_id)
                    {
                        sched.enabled = *enabled;
                    }
                }
                InFlightMutationKind::ScheduleDelete => {
                    snapshot.schedule_states.retain(|s| s.id != entry.entity_id);
                }
                InFlightMutationKind::TerminalRename { name } => {
                    if let Some(term) = snapshot
                        .terminals
                        .iter_mut()
                        .find(|t| t.id == entry.entity_id)
                    {
                        term.name = name.clone();
                    }
                }
                InFlightMutationKind::NotificationsRead {
                    project_id,
                    sequence,
                } => {
                    if let Some(cur) = snapshot
                        .card_reads
                        .iter_mut()
                        .find(|r| r.card_id == entry.entity_id)
                    {
                        cur.sequence = cur.sequence.max(*sequence);
                    } else {
                        snapshot.card_reads.push(CardRead {
                            id: entry.entity_id.clone(),
                            project_id: project_id.clone(),
                            card_id: entry.entity_id.clone(),
                            sequence: *sequence,
                        });
                    }
                }
                InFlightMutationKind::NotificationsReadAll { reads } => {
                    for (card_id, project_id, sequence) in reads {
                        if let Some(cur) = snapshot
                            .card_reads
                            .iter_mut()
                            .find(|r| r.card_id == *card_id)
                        {
                            cur.sequence = cur.sequence.max(*sequence);
                        } else {
                            snapshot.card_reads.push(CardRead {
                                id: card_id.clone(),
                                project_id: project_id.clone(),
                                card_id: card_id.clone(),
                                sequence: *sequence,
                            });
                        }
                    }
                }
            }
        }
    }
}

/// Snapshot of the three UI-visible in-flight indicators derived atomically from
/// [`SnapshotProjection`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InFlightSnapshot {
    pub entities: BTreeSet<String>,
    pub mutating_entities: BTreeSet<String>,
    pub count: usize,
}

/// Output of a [`SnapshotProjection`] transition that adds or settles an in-flight mutation.
pub struct InFlightTransition {
    pub op_id: u64,
    pub signals: InFlightSnapshot,
    pub projected: Option<Snapshot>,
}

/// Output of reconciling an authoritative server snapshot or runtime slice through
/// [`SnapshotProjection`].
///
/// Retains `reconciled_base` only when active in-flight overlays caused `projected` to diverge
/// from the reconciled pre-optimistic base (zero extra clone in the common quiescent case).
pub struct AppliedSnapshot {
    reconciled_base: Option<Snapshot>,
    pub projected: Snapshot,
}

impl AppliedSnapshot {
    /// Clean post-reconcile snapshot prior to any active in-flight optimistic overlays.
    pub fn reconciled_base(&self) -> &Snapshot {
        self.reconciled_base.as_ref().unwrap_or(&self.projected)
    }
}

/// Deep owner of the three coupled UI snapshot projection layers:
/// `base_snapshot`, [`CommittedWrites`], and [`InFlightMutations`].
///
/// Enforced invariants across every transition:
/// 1. **Base residency**: `base_snapshot.is_some() == !in_flight.is_empty()`.
///    `base_snapshot` is captured on the `0 -> 1` in-flight transition, kept updated
///    with committed writes and authoritative server snapshots while in-flight mutations
///    exist, reprojected before clearing on the `1 -> 0` transition, and cleared to `None`
///    once no in-flight mutations remain.
/// 2. **Layering order**: displayed state is always
///    `authoritative base -> committed writes -> in-flight optimistic overlay`.
/// 3. **Signal lockstep**: every mutation to `in_flight` returns a consistent
///    [`InFlightSnapshot`] + optional reprojected [`Snapshot`] so the reactive layer
///    applies them outside the store borrow with zero re-entrancy risk.
#[derive(Default, Debug)]
pub struct SnapshotProjection {
    committed: CommittedWrites,
    in_flight: InFlightMutations,
    base_snapshot: Option<Snapshot>,
}

impl SnapshotProjection {
    pub fn write_epoch(&self) -> u64 {
        self.committed.write_epoch()
    }

    pub fn committed(&self) -> &CommittedWrites {
        &self.committed
    }

    /// Scoped access to `committed` for card-timeline page reconciliation/overlay
    /// (`apply_tail_page`, `apply_incremental_page`, `apply_older_page`, `apply_around_page`),
    /// which only updates per-card comment receipts and never alters `base_snapshot` or
    /// `in_flight`.
    pub(crate) fn reconcile_card_timeline<R>(
        &mut self,
        f: impl FnOnce(&mut CommittedWrites) -> R,
    ) -> R {
        f(&mut self.committed)
    }

    pub fn record_card_reads(&mut self, reads: &[CardRead]) {
        self.committed.record_card_reads(reads);
    }

    pub fn record_terminal_hint(&mut self, hint: TerminalContext) {
        self.committed.record_terminal_hint(hint);
    }

    pub fn record_committed_write(
        &mut self,
        method: &str,
        reply: &Value,
        host: &str,
        remote_write_gen: Option<u64>,
    ) {
        self.committed
            .record_with_remote_gen(method, reply, host, remote_write_gen);
    }

    /// Reconciles an authoritative full server snapshot against `committed`, updates
    /// `base_snapshot` iff in-flight mutations are active, and applies any active
    /// in-flight overlays.
    pub fn apply_server_snapshot(
        &mut self,
        mut snapshot: Snapshot,
        fetch_started_write_epoch: Option<u64>,
    ) -> AppliedSnapshot {
        self.committed
            .reconcile_at(&mut snapshot, fetch_started_write_epoch);
        self.commit_base_and_overlay(snapshot)
    }

    /// Applies a lightweight runtime state slice onto the clean pre-optimistic base
    /// (falling back to `current_displayed` when no in-flight mutations are active),
    /// reconciles `committed`, and preserves active in-flight overlays.
    pub fn apply_runtime_state(
        &mut self,
        current_displayed: &Snapshot,
        apply: impl FnOnce(&Snapshot, &mut CommittedWrites) -> Option<Snapshot>,
    ) -> Option<AppliedSnapshot> {
        let base = self.base_snapshot.as_ref().unwrap_or(current_displayed);
        let next_base = apply(base, &mut self.committed)?;
        Some(self.commit_base_and_overlay(next_base))
    }

    /// Registers a t=0ms optimistic mutation, capturing `current_snapshot` as the rollback
    /// base on the `0 -> 1` transition and returning updated in-flight signals + projected
    /// snapshot.
    pub fn begin_in_flight(
        &mut self,
        current_snapshot: &Snapshot,
        entity_id: impl Into<String>,
        kind: InFlightMutationKind,
    ) -> InFlightTransition {
        if self.in_flight.is_empty() {
            self.base_snapshot = Some(current_snapshot.clone());
        }
        let op_id = self.in_flight.begin(entity_id, kind);
        assert!(
            self.base_snapshot.is_some() && !self.in_flight.is_empty(),
            "SnapshotProjection begin_in_flight pair invariant violated: base_snapshot must be Some while in_flight is non-empty"
        );
        InFlightTransition {
            op_id,
            signals: self.in_flight_snapshot(),
            projected: self.reproject_from_base(),
        }
    }

    /// Settles `op_id`, reprojects from `base_snapshot` (applying any newly committed writes
    /// and remaining in-flight overlays), and clears `base_snapshot` once no in-flight
    /// mutations remain.
    pub fn finish_in_flight(&mut self, op_id: u64) -> InFlightTransition {
        self.in_flight.finish(op_id);
        let projected = self.reproject_from_base();
        if self.in_flight.is_empty() {
            self.base_snapshot = None;
        }
        assert_eq!(
            self.base_snapshot.is_some(),
            !self.in_flight.is_empty(),
            "SnapshotProjection finish_in_flight pair invariant violated: base_snapshot presence diverged from in_flight"
        );
        InFlightTransition {
            op_id,
            signals: self.in_flight_snapshot(),
            projected,
        }
    }

    /// Overlays `committed` writes onto `base_snapshot` (if in-flight mutations are active)
    /// and reprojects with active in-flight overlays, or overlays directly onto a clone of
    /// `current_snapshot` when quiescent.
    pub fn overlay_committed(&mut self, current_snapshot: &Snapshot) -> Snapshot {
        assert_eq!(
            self.base_snapshot.is_some(),
            !self.in_flight.is_empty(),
            "SnapshotProjection overlay_committed pair invariant violated: base_snapshot presence diverged from in_flight"
        );
        if let Some(base) = self.base_snapshot.as_mut() {
            self.committed.overlay(base);
            let mut projected = base.clone();
            self.in_flight.overlay(&mut projected);
            projected
        } else {
            let mut projected = current_snapshot.clone();
            self.committed.overlay(&mut projected);
            projected
        }
    }

    fn commit_base_and_overlay(&mut self, mut snapshot: Snapshot) -> AppliedSnapshot {
        if self.in_flight.is_empty() {
            self.base_snapshot = None;
            assert!(
                self.base_snapshot.is_none(),
                "SnapshotProjection commit_base_and_overlay invariant violated: base_snapshot must be None when quiescent"
            );
            AppliedSnapshot {
                reconciled_base: None,
                projected: snapshot,
            }
        } else {
            let base = snapshot.clone();
            self.base_snapshot = Some(base.clone());
            self.in_flight.overlay(&mut snapshot);
            assert!(
                self.base_snapshot.is_some(),
                "SnapshotProjection commit_base_and_overlay invariant violated: base_snapshot must be Some while in_flight is non-empty"
            );
            AppliedSnapshot {
                reconciled_base: Some(base),
                projected: snapshot,
            }
        }
    }

    fn in_flight_snapshot(&self) -> InFlightSnapshot {
        InFlightSnapshot {
            entities: self.in_flight.pending_entity_ids(),
            mutating_entities: self.in_flight.mutating_entity_ids(),
            count: self.in_flight.len(),
        }
    }

    fn reproject_from_base(&self) -> Option<Snapshot> {
        let mut projected = self.base_snapshot.clone()?;
        self.committed.overlay(&mut projected);
        self.in_flight.overlay(&mut projected);
        Some(projected)
    }
}

/// Classification of every mutating RPC method dispatched by `canban-ui`.
///
/// Interactive mutations MUST be [`MutationPolicy::Optimistic`] (0ms UI update
/// via [`InFlightMutations`] or local optimistic state + rollback on error).
/// Only server-side / side-effecting operations whose authoritative outcome
/// cannot be synthesized locally may be [`MutationPolicy::ExplicitAsync`], with
/// a documented reason and scoped (never global `ui.pending`) progress UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MutationPolicy {
    /// Projects at t=0ms via `InFlightMutations` or local optimistic state and
    /// rolls back cleanly on RPC error.
    Optimistic,
    /// Server-side side effect or creation whose authoritative result cannot be
    /// synthesized locally; uses scoped (never global `ui.pending`) progress UI.
    ExplicitAsync { reason: &'static str },
}

pub const MUTATION_POLICIES: &[(&str, MutationPolicy)] = &[
    // Card mutations
    ("card.update", MutationPolicy::Optimistic),
    ("card.move", MutationPolicy::Optimistic),
    ("card.archive", MutationPolicy::Optimistic),
    ("card.restore", MutationPolicy::Optimistic),
    ("card.remove", MutationPolicy::Optimistic),
    ("card.resolve", MutationPolicy::Optimistic),
    ("card.reopen", MutationPolicy::Optimistic),
    ("card.hold_auto_merge", MutationPolicy::Optimistic),
    (
        "card.create",
        MutationPolicy::ExplicitAsync {
            reason: "Server assigns card ID, sequence number, and optional worktree/branch",
        },
    ),
    (
        "card.continue",
        MutationPolicy::ExplicitAsync {
            reason: "Spawns an agent execution turn on the server",
        },
    ),
    // Comment & notification mutations
    ("comment.add", MutationPolicy::Optimistic),
    ("comment.update", MutationPolicy::Optimistic),
    ("comment.delete", MutationPolicy::Optimistic),
    ("notifications.read", MutationPolicy::Optimistic),
    ("notifications.read_all", MutationPolicy::Optimistic),
    // Chat & thread mutations
    ("chat.thread.update", MutationPolicy::Optimistic),
    ("chat.thread.delete", MutationPolicy::Optimistic),
    ("chat.mark_read", MutationPolicy::Optimistic),
    ("chat.send", MutationPolicy::Optimistic),
    ("chat.steer", MutationPolicy::Optimistic),
    ("chat.cancel", MutationPolicy::Optimistic),
    (
        "chat.thread.create",
        MutationPolicy::ExplicitAsync {
            reason: "Server allocates authoritative thread ID and initial ACP binding",
        },
    ),
    // Pending action & approval mutations
    ("action.resolve", MutationPolicy::Optimistic),
    // Bot & bot schedule mutations
    ("bot.update", MutationPolicy::Optimistic),
    ("bot.delete", MutationPolicy::Optimistic),
    ("bot.schedule.update", MutationPolicy::Optimistic),
    ("bot.schedule.delete", MutationPolicy::Optimistic),
    (
        "bot.create",
        MutationPolicy::ExplicitAsync {
            reason: "Server allocates bot ID, slug, and default conversation thread",
        },
    ),
    (
        "bot.memory.update",
        MutationPolicy::ExplicitAsync {
            reason: "Writes bot memory document to server disk and returns canonical revision",
        },
    ),
    (
        "bot.schedule.create",
        MutationPolicy::ExplicitAsync {
            reason: "Server validates cron expression and allocates schedule ID",
        },
    ),
    // Prompt snippet mutations
    ("snippet.update", MutationPolicy::Optimistic),
    ("snippet.delete", MutationPolicy::Optimistic),
    (
        "snippet.create",
        MutationPolicy::ExplicitAsync {
            reason: "Server validates bounds and allocates authoritative snippet ID",
        },
    ),
    // Queueable manual workflow trigger mutations
    ("workflow.queue.cancel", MutationPolicy::Optimistic),
    (
        "workflow.trigger",
        MutationPolicy::ExplicitAsync {
            reason: "Server atomically checks active turn, promotes Conversation->Card if needed, and starts or queues workflow",
        },
    ),
    // Bot Autopilot control mutations
    (
        "autopilot.start",
        MutationPolicy::ExplicitAsync {
            reason: "Server validates bot, computes effective cap, creates autopilot thread, and arms event cursor",
        },
    ),
    ("autopilot.pause", MutationPolicy::Optimistic),
    ("autopilot.drain", MutationPolicy::Optimistic),
    ("autopilot.resume", MutationPolicy::Optimistic),
    ("autopilot.stop", MutationPolicy::Optimistic),
    ("autopilot.update", MutationPolicy::Optimistic),
    // Channel & pairing mutations
    ("channel.account.delete", MutationPolicy::Optimistic),
    ("channel.binding.delete", MutationPolicy::Optimistic),
    ("channel.pairing.approve", MutationPolicy::Optimistic),
    ("channel.pairing.reject", MutationPolicy::Optimistic),
    (
        "channel.account.create",
        MutationPolicy::ExplicitAsync {
            reason: "Server validates credentials and allocates channel account ID",
        },
    ),
    (
        "channel.account.update",
        MutationPolicy::ExplicitAsync {
            reason: "Server validates updated credentials and restarts channel transport",
        },
    ),
    (
        "channel.account.test",
        MutationPolicy::ExplicitAsync {
            reason: "Performs live remote platform connectivity probe",
        },
    ),
    (
        "channel.account.verify",
        MutationPolicy::ExplicitAsync {
            reason: "Performs live remote platform verification handshake",
        },
    ),
    (
        "channel.binding.upsert",
        MutationPolicy::ExplicitAsync {
            reason: "Server validates channel route uniqueness and allocates binding ID",
        },
    ),
    // Schedule mutations
    ("schedule.toggle", MutationPolicy::Optimistic),
    ("schedule.delete", MutationPolicy::Optimistic),
    (
        "schedule.create",
        MutationPolicy::ExplicitAsync {
            reason: "Server writes workflow schedule YAML file and parses schedule rule",
        },
    ),
    (
        "schedule.run",
        MutationPolicy::ExplicitAsync {
            reason: "Triggers immediate server-side schedule execution run",
        },
    ),
    (
        "schedule.trigger",
        MutationPolicy::ExplicitAsync {
            reason: "Triggers immediate server-side workflow schedule execution",
        },
    ),
    // Terminal & worktree mutations
    ("terminal.rename", MutationPolicy::Optimistic),
    ("terminal.close", MutationPolicy::Optimistic),
    (
        "terminal.create",
        MutationPolicy::ExplicitAsync {
            reason: "Spawns PTY process on host and returns terminal ID",
        },
    ),
    (
        "terminal.interrupt",
        MutationPolicy::ExplicitAsync {
            reason: "Delivers SIGINT/Ctrl-C signal to live host PTY",
        },
    ),
    (
        "terminal.send",
        MutationPolicy::ExplicitAsync {
            reason: "Writes raw input bytes directly to host PTY",
        },
    ),
    (
        "agent.open",
        MutationPolicy::ExplicitAsync {
            reason: "Spawns agent PTY session on host",
        },
    ),
    (
        "agent.interrupt",
        MutationPolicy::ExplicitAsync {
            reason: "Sends interrupt signal to running agent session",
        },
    ),
    (
        "execution.retry",
        MutationPolicy::ExplicitAsync {
            reason: "Spawns a new agent execution attempt on host",
        },
    ),
    (
        "configuration.open",
        MutationPolicy::ExplicitAsync {
            reason: "Starts interactive configuration PTY session on host",
        },
    ),
    (
        "worktree.create",
        MutationPolicy::ExplicitAsync {
            reason: "Runs git worktree add on host filesystem and spawns terminal",
        },
    ),
    (
        "worktree.promote",
        MutationPolicy::ExplicitAsync {
            reason: "Converts managed worktree into a server-assigned Card",
        },
    ),
    (
        "worktree.remove",
        MutationPolicy::ExplicitAsync {
            reason: "Runs git worktree remove and cleans up host filesystem",
        },
    ),
    // Review, Git & Workflow mutations
    (
        "review.draft.set",
        MutationPolicy::ExplicitAsync {
            reason: "Persists structured review draft payload on server",
        },
    ),
    (
        "review.draft.clear",
        MutationPolicy::ExplicitAsync {
            reason: "Clears persisted review draft on server",
        },
    ),
    (
        "review.ask",
        MutationPolicy::ExplicitAsync {
            reason: "Spawns isolated read-only ACP review session on host",
        },
    ),
    (
        "review.ask.cancel",
        MutationPolicy::ExplicitAsync {
            reason: "Cancels in-flight Ask Reviewer session on host",
        },
    ),
    (
        "review.send_agent",
        MutationPolicy::ExplicitAsync {
            reason: "Dispatches review comments to agent session and records event",
        },
    ),
    (
        "review.merge",
        MutationPolicy::ExplicitAsync {
            reason: "Executes git merge and conflict detection on host repo",
        },
    ),
    (
        "git.stage",
        MutationPolicy::ExplicitAsync {
            reason: "Runs git add on host worktree and refreshes diff status",
        },
    ),
    (
        "git.unstage",
        MutationPolicy::ExplicitAsync {
            reason: "Runs git reset on host worktree and refreshes diff status",
        },
    ),
    (
        "git.commit",
        MutationPolicy::ExplicitAsync {
            reason: "Runs git commit on host worktree and produces commit SHA",
        },
    ),
    (
        "git.push",
        MutationPolicy::ExplicitAsync {
            reason: "Pushes git refs to remote origin",
        },
    ),
    (
        "git.discard",
        MutationPolicy::ExplicitAsync {
            reason: "Runs git checkout/clean to discard host worktree changes",
        },
    ),
    (
        "workflow.apply",
        MutationPolicy::ExplicitAsync {
            reason: "Validates and writes workflow YAML to host repository",
        },
    ),
    (
        "workflow.decide",
        MutationPolicy::ExplicitAsync {
            reason: "Advances server workflow state machine and spawns next stage run",
        },
    ),
    (
        "workflow.deliver",
        MutationPolicy::ExplicitAsync {
            reason: "Executes server-side delivery/merge pipeline",
        },
    ),
    (
        "workflow.start",
        MutationPolicy::ExplicitAsync {
            reason: "Starts server-side workflow run",
        },
    ),
    (
        "workflow.stop",
        MutationPolicy::ExplicitAsync {
            reason: "Stops active server-side workflow run",
        },
    ),
    (
        "workflow.default.set",
        MutationPolicy::ExplicitAsync {
            reason: "Persists default workflow selection in project config",
        },
    ),
    (
        "workflow.default.reset",
        MutationPolicy::ExplicitAsync {
            reason: "Resets default workflow selection in project config",
        },
    ),
    // Project, GitHub, Host & Config mutations
    (
        "project.create",
        MutationPolicy::ExplicitAsync {
            reason: "Validates host git repository path and registers project",
        },
    ),
    (
        "project.update",
        MutationPolicy::ExplicitAsync {
            reason: "Persists project settings and refreshes server metadata",
        },
    ),
    (
        "project.archive",
        MutationPolicy::ExplicitAsync {
            reason: "Archives project and tears down active host resources",
        },
    ),
    (
        "project.restore",
        MutationPolicy::ExplicitAsync {
            reason: "Restores archived project and re-indexes host repository",
        },
    ),
    (
        "project.agents",
        MutationPolicy::ExplicitAsync {
            reason: "Persists per-project agent configuration",
        },
    ),
    (
        "project.github",
        MutationPolicy::ExplicitAsync {
            reason: "Links or unlinks GitHub repository integration on server",
        },
    ),
    (
        "env.save",
        MutationPolicy::ExplicitAsync {
            reason: "Encrypts and persists environment secrets on host",
        },
    ),
    (
        "tag.create",
        MutationPolicy::ExplicitAsync {
            reason: "Creates a new project tag record on server",
        },
    ),
    (
        "attachment.add",
        MutationPolicy::ExplicitAsync {
            reason: "Uploads attachment bytes to host storage and returns URI",
        },
    ),
    (
        "acp.runtimes.set_default",
        MutationPolicy::ExplicitAsync {
            reason: "Persists global default ACP runtime selection on server",
        },
    ),
    (
        "host.set_primary",
        MutationPolicy::ExplicitAsync {
            reason: "Transfers primary host role across cluster peers",
        },
    ),
    (
        "config.agents.save",
        MutationPolicy::ExplicitAsync {
            reason: "Validates and writes host agent configuration file",
        },
    ),
    (
        "config.reload",
        MutationPolicy::ExplicitAsync {
            reason: "Reloads host configuration from disk",
        },
    ),
    (
        "agent.setup",
        MutationPolicy::ExplicitAsync {
            reason: "Probes and configures local agent CLI binaries on host",
        },
    ),
    (
        "scheduler.configure",
        MutationPolicy::ExplicitAsync {
            reason: "Updates server scheduler concurrency settings",
        },
    ),
    (
        "host.env.refresh",
        MutationPolicy::ExplicitAsync {
            reason: "Re-probes host shell environment variables",
        },
    ),
    (
        "utilities.configure",
        MutationPolicy::ExplicitAsync {
            reason: "Persists host utility configuration",
        },
    ),
    (
        "utilities.awake",
        MutationPolicy::ExplicitAsync {
            reason: "Toggles host OS sleep-prevention assertion",
        },
    ),
    (
        "update.check",
        MutationPolicy::ExplicitAsync {
            reason: "Queries remote release endpoint for app updates",
        },
    ),
    (
        "update.install",
        MutationPolicy::ExplicitAsync {
            reason: "Downloads and applies application update binary",
        },
    ),
    // GitHub remote mutations
    (
        "github.issue.add",
        MutationPolicy::ExplicitAsync {
            reason: "Imports remote GitHub issue and allocates local Card",
        },
    ),
    (
        "github.item.add",
        MutationPolicy::ExplicitAsync {
            reason: "Imports remote GitHub issue/PR and allocates local Card",
        },
    ),
    (
        "github.pr.merge",
        MutationPolicy::ExplicitAsync {
            reason: "Merges pull request via GitHub API",
        },
    ),
    (
        "github.pr.refresh",
        MutationPolicy::ExplicitAsync {
            reason: "Fetches latest PR status and checks from GitHub API",
        },
    ),
    (
        "github.reference.add",
        MutationPolicy::ExplicitAsync {
            reason: "Links external GitHub reference to Card on server",
        },
    ),
    (
        "github.remote.review",
        MutationPolicy::ExplicitAsync {
            reason: "Submits pull request review via GitHub API",
        },
    ),
    (
        "github.remote.comment.update",
        MutationPolicy::ExplicitAsync {
            reason: "Updates remote GitHub PR comment via GitHub API",
        },
    ),
    (
        "github.remote.comment.delete",
        MutationPolicy::ExplicitAsync {
            reason: "Deletes remote GitHub PR comment via GitHub API",
        },
    ),
    (
        "github.notification.read",
        MutationPolicy::ExplicitAsync {
            reason: "Marks remote GitHub notification read via GitHub API",
        },
    ),
    (
        "github.notification.done",
        MutationPolicy::ExplicitAsync {
            reason: "Marks remote GitHub notification done via GitHub API",
        },
    ),
    (
        "github.auth.begin",
        MutationPolicy::ExplicitAsync {
            reason: "Starts GitHub OAuth device flow",
        },
    ),
    (
        "github.auth.cancel",
        MutationPolicy::ExplicitAsync {
            reason: "Cancels in-progress GitHub OAuth flow",
        },
    ),
    (
        "github.auth.disconnect",
        MutationPolicy::ExplicitAsync {
            reason: "Revokes local GitHub OAuth credentials",
        },
    ),
    (
        "github.cache.clear",
        MutationPolicy::ExplicitAsync {
            reason: "Purges server-side GitHub metadata cache",
        },
    ),
    (
        "github.cli.login",
        MutationPolicy::ExplicitAsync {
            reason: "Authenticates using host gh CLI credentials",
        },
    ),
    (
        "github.source.disconnect",
        MutationPolicy::ExplicitAsync {
            reason: "Disconnects GitHub source integration on server",
        },
    ),
    (
        "github.sync.request",
        MutationPolicy::ExplicitAsync {
            reason: "Triggers background GitHub sync job on server",
        },
    ),
];

pub fn mutation_policy(method: &str) -> Option<MutationPolicy> {
    MUTATION_POLICIES
        .iter()
        .find_map(|(m, policy)| (*m == method).then_some(*policy))
}
