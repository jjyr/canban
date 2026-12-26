//! Bot Settings Drawer algebraic draft state, Bot CRUD, ACP/orchestrator updates, and schedule CRUD.
//!
//! ## Owned Invariants & Boundaries
//! - **Algebraic draft legality**: `BotSettingsDraft` separates create vs. edit identity via
//!   `BotDraftMode`, save progress via `DraftSaveState`, and schedule creation/mutation via
//!   `ScheduleDraftState`, preventing contradictory edit/create or in-flight/error combinations.
//! - **Multi-host entity qualification**: `resolve_created_remote_entity_id` and
//!   `qualify_created_bot_value` match `MultiHostClient` / `Snapshot::merge_remote_snapshot`
//!   qualification rules so optimistically hydrated remote bots never duplicate once synced.
//! - **Host-routed mutations**: Bot settings, ACP config, orchestrator config, and schedule CRUD
//!   all resolve the canonical owning host before dispatching RPCs and roll back optimistic UI
//!   mutations cleanly on RPC failure.
use super::acp_catalog::{
    AcpRuntimesState, acp_runtimes_for_host_untracked, bot_effective_acp_agent,
    collapse_acp_model_options, default_agent_from_runtimes, ensure_acp_runtimes_for_host,
    extract_collapsed_model_effort, is_any_orchestrator_model_id, is_effort_supported,
    normalize_selected_model_id, refresh_acp_runtimes_for_host, supported_efforts_for_acp_model,
};
use super::projection::{
    bot_for_thread, entity_host_with_fallback, fallback_bot_thread_id,
    find_main_thread_id_for_host, is_main_bot, operating_host_id, ordered_target_hosts,
};
use super::state::{DrawerTab, load_thread_messages, offline_remote_host_error, open_main};
use crate::InFlightMutationKind;
use crate::presenter::{Ui, dispatch_complete, dispatch_complete_concurrent};
use canban_types::{Bot, ChatThread, ChatThreadSummary, OrchestratorConfig, Snapshot, ThreadOwner};
use nsh_core::prelude::*;
use serde_json::{Value, json};

/// Reactive state owned by the Bot Settings drawer and creation host memory.
#[derive(Clone, Copy)]
pub(crate) struct BotEditorState {
    pub(crate) draft: Signal<BotSettingsDraft>,
    pub(crate) last_created_host: Signal<Option<String>>,
}

impl BotEditorState {
    pub(crate) fn new() -> Self {
        Self {
            draft: signal(BotSettingsDraft::default()),
            last_created_host: signal(None),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AcpAgentSelection {
    #[default]
    HostDefault,
    Explicit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BotOrigin {
    Custom,
    Builtin,
    Main,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BotActivation {
    #[default]
    Enabled,
    Disabled,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DeleteConfirmation {
    #[default]
    Idle,
    Armed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BotEditIdentity {
    pub bot_id: String,
    pub slug: String,
    pub origin: BotOrigin,
    pub activation: BotActivation,
    pub delete_confirmation: DeleteConfirmation,
}

impl BotEditIdentity {
    pub fn can_delete(&self) -> bool {
        matches!(self.origin, BotOrigin::Custom) && !self.bot_id.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BotDraftMode {
    Create {
        acp_agent_selection: AcpAgentSelection,
    },
    Edit(BotEditIdentity),
}

impl Default for BotDraftMode {
    fn default() -> Self {
        Self::Create {
            acp_agent_selection: AcpAgentSelection::HostDefault,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum DraftSaveState {
    #[default]
    Clean,
    Dirty,
    Saving,
    Error(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewScheduleDraft {
    pub name: String,
    pub cron: String,
    pub prompt: String,
}

impl Default for NewScheduleDraft {
    fn default() -> Self {
        Self {
            name: String::new(),
            cron: "0 9 * * *".to_owned(),
            prompt: String::new(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ScheduleActionState {
    #[default]
    Idle,
    Busy,
    Error(String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ScheduleDraftState {
    #[default]
    Closed,
    Open {
        draft: NewScheduleDraft,
        action: ScheduleActionState,
    },
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct BotSettingsDraft {
    pub mode: BotDraftMode,
    pub target_host_id: String,
    pub name: String,
    pub acp_agent: String,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub orchestrator: Option<OrchestratorConfig>,
    pub role_instruction: String,
    pub permission_tier: super::channel_state::BotPermissionTier,
    pub save_state: DraftSaveState,
    pub schedule: ScheduleDraftState,
}

impl BotSettingsDraft {
    pub fn new_create(target_host_id: String, default_agent: String) -> Self {
        Self {
            mode: BotDraftMode::Create {
                acp_agent_selection: AcpAgentSelection::HostDefault,
            },
            target_host_id,
            name: String::new(),
            acp_agent: default_agent,
            model: None,
            reasoning_effort: None,
            orchestrator: None,
            role_instruction: String::new(),
            permission_tier: super::channel_state::BotPermissionTier::Auto,
            save_state: DraftSaveState::Clean,
            schedule: ScheduleDraftState::Closed,
        }
    }

    pub fn new_edit(
        bot: &Bot,
        target_host_id: String,
        acp_agent: String,
        model: Option<String>,
        reasoning_effort: Option<String>,
        permission_tier: super::channel_state::BotPermissionTier,
    ) -> Self {
        let origin = if is_main_bot(bot) {
            BotOrigin::Main
        } else if bot.builtin {
            BotOrigin::Builtin
        } else {
            BotOrigin::Custom
        };
        let activation = if bot.enabled {
            BotActivation::Enabled
        } else {
            BotActivation::Disabled
        };
        Self {
            mode: BotDraftMode::Edit(BotEditIdentity {
                bot_id: bot.id.clone(),
                slug: bot.slug.clone(),
                origin,
                activation,
                delete_confirmation: DeleteConfirmation::Idle,
            }),
            target_host_id,
            name: bot.name.clone(),
            acp_agent,
            model,
            reasoning_effort,
            orchestrator: bot.orchestrator.clone(),
            role_instruction: bot.role_instruction.clone(),
            permission_tier,
            save_state: DraftSaveState::Clean,
            schedule: ScheduleDraftState::Closed,
        }
    }

    pub fn is_create_mode(&self) -> bool {
        matches!(self.mode, BotDraftMode::Create { .. })
    }

    pub fn is_create_host_default_agent(&self) -> bool {
        matches!(
            self.mode,
            BotDraftMode::Create {
                acp_agent_selection: AcpAgentSelection::HostDefault
            }
        )
    }

    pub fn edit_identity(&self) -> Option<&BotEditIdentity> {
        match &self.mode {
            BotDraftMode::Edit(id) => Some(id),
            BotDraftMode::Create { .. } => None,
        }
    }

    pub fn edit_identity_mut(&mut self) -> Option<&mut BotEditIdentity> {
        match &mut self.mode {
            BotDraftMode::Edit(id) => Some(id),
            BotDraftMode::Create { .. } => None,
        }
    }

    pub fn edit_bot_id(&self) -> Option<&str> {
        self.edit_identity()
            .map(|id| id.bot_id.as_str())
            .filter(|id| !id.is_empty())
    }

    pub fn matches_edit_bot(&self, bot_id: &str) -> bool {
        self.edit_bot_id() == Some(bot_id)
    }

    pub fn can_delete(&self) -> bool {
        self.edit_identity()
            .is_some_and(BotEditIdentity::can_delete)
    }

    pub fn is_delete_armed(&self) -> bool {
        self.edit_identity()
            .is_some_and(|id| id.delete_confirmation == DeleteConfirmation::Armed)
    }

    pub fn arm_delete(&mut self) {
        if let Some(id) = self.edit_identity_mut()
            && id.can_delete()
        {
            id.delete_confirmation = DeleteConfirmation::Armed;
        }
    }

    pub fn disarm_delete(&mut self) {
        if let Some(id) = self.edit_identity_mut() {
            id.delete_confirmation = DeleteConfirmation::Idle;
        }
    }

    pub fn is_saving(&self) -> bool {
        matches!(self.save_state, DraftSaveState::Saving)
    }

    pub fn error_message(&self) -> &str {
        match &self.save_state {
            DraftSaveState::Error(msg) => msg.as_str(),
            _ => "",
        }
    }

    pub fn mark_dirty(&mut self) {
        if !matches!(self.save_state, DraftSaveState::Saving) {
            self.save_state = DraftSaveState::Dirty;
        }
    }

    pub fn clear_error(&mut self) {
        if matches!(self.save_state, DraftSaveState::Error(_)) {
            self.save_state = DraftSaveState::Clean;
        }
    }

    pub fn begin_save(&mut self) {
        self.save_state = DraftSaveState::Saving;
    }

    pub fn finish_save_ok(&mut self) {
        self.save_state = DraftSaveState::Clean;
    }

    pub fn finish_save_err(&mut self, msg: String) {
        self.save_state = DraftSaveState::Error(msg);
    }

    pub fn select_create_acp_agent(&mut self, agent: String, supported_efforts: &[String]) {
        if let BotDraftMode::Create {
            acp_agent_selection,
        } = &mut self.mode
        {
            *acp_agent_selection = AcpAgentSelection::Explicit;
        }
        self.acp_agent = agent;
        self.model = None;
        self.orchestrator = None;
        if !is_effort_supported(supported_efforts, self.reasoning_effort.as_deref()) {
            self.reasoning_effort = None;
        }
        self.mark_dirty();
    }

    pub fn transition_created_to_edit(
        &mut self,
        target_host_id: String,
        bot_id: String,
        slug: String,
    ) {
        self.target_host_id = target_host_id;
        self.mode = BotDraftMode::Edit(BotEditIdentity {
            bot_id,
            slug,
            origin: BotOrigin::Custom,
            activation: BotActivation::Enabled,
            delete_confirmation: DeleteConfirmation::Idle,
        });
        self.save_state = DraftSaveState::Clean;
    }

    pub fn is_schedule_open(&self) -> bool {
        matches!(self.schedule, ScheduleDraftState::Open { .. })
    }

    pub fn is_schedule_busy(&self) -> bool {
        matches!(
            self.schedule,
            ScheduleDraftState::Open {
                action: ScheduleActionState::Busy,
                ..
            }
        )
    }

    pub fn schedule_error(&self) -> &str {
        match &self.schedule {
            ScheduleDraftState::Open {
                action: ScheduleActionState::Error(msg),
                ..
            } => msg.as_str(),
            _ => "",
        }
    }

    pub fn schedule_draft(&self) -> Option<&NewScheduleDraft> {
        match &self.schedule {
            ScheduleDraftState::Open { draft, .. } => Some(draft),
            ScheduleDraftState::Closed => None,
        }
    }

    pub fn toggle_new_schedule(&mut self) {
        self.schedule = match self.schedule {
            ScheduleDraftState::Closed => ScheduleDraftState::Open {
                draft: NewScheduleDraft::default(),
                action: ScheduleActionState::Idle,
            },
            ScheduleDraftState::Open { .. } => ScheduleDraftState::Closed,
        };
    }

    pub fn update_new_schedule(&mut self, f: impl FnOnce(&mut NewScheduleDraft)) {
        if let ScheduleDraftState::Open { draft, action } = &mut self.schedule {
            f(draft);
            if matches!(action, ScheduleActionState::Error(_)) {
                *action = ScheduleActionState::Idle;
            }
        }
    }

    pub fn begin_schedule_create(&mut self) {
        if let ScheduleDraftState::Open { action, .. } = &mut self.schedule {
            *action = ScheduleActionState::Busy;
        }
    }

    pub fn finish_schedule_create_ok(&mut self) {
        self.schedule = ScheduleDraftState::Closed;
    }

    pub fn finish_schedule_create_err(&mut self, msg: String) {
        if let ScheduleDraftState::Open { action, .. } = &mut self.schedule {
            *action = ScheduleActionState::Error(msg);
        }
    }
}

/// Pure reconciler adjusting a `BotSettingsDraft`'s `acp_agent`, `model`, `reasoning_effort`,
/// and `orchestrator` against `rt` when switching target machines (or when a remote host's
/// runtimes finish loading).
pub fn reconcile_bot_settings_for_runtimes(draft: &mut BotSettingsDraft, rt: &AcpRuntimesState) {
    if !rt.loaded {
        return;
    }
    if draft.is_create_host_default_agent() {
        let host_default = default_agent_from_runtimes(rt);
        if !draft.acp_agent.eq_ignore_ascii_case(&host_default) {
            draft.acp_agent = host_default;
            draft.model = None;
            draft.reasoning_effort = None;
            draft.orchestrator = None;
            return;
        }
    }
    let current_agent = draft.acp_agent.trim();
    let agent_ok = !current_agent.is_empty()
        && rt
            .runtime(current_agent)
            .is_some_and(|entry| entry.installed);
    if !agent_ok {
        draft.acp_agent = default_agent_from_runtimes(rt);
        draft.model = None;
        draft.reasoning_effort = None;
        draft.orchestrator = None;
        return;
    }
    let Some(entry) = rt.runtime(current_agent) else {
        return;
    };
    if let Some(ref model_id) = draft.model {
        let trimmed = model_id.trim();
        if trimmed.is_empty() {
            draft.model = None;
        } else if is_any_orchestrator_model_id(trimmed) {
            if !entry.supports_orchestrator {
                draft.model = None;
                draft.orchestrator = None;
            }
        } else if let Some(caps) = entry.capabilities.as_ref()
            && !caps.models.is_empty()
        {
            let collapsed = collapse_acp_model_options(&caps.models);
            let norm = normalize_selected_model_id(trimmed, &collapsed);
            let model_supported = collapsed.iter().any(|m| m.id.eq_ignore_ascii_case(norm))
                || caps
                    .models
                    .iter()
                    .any(|m| m.id.eq_ignore_ascii_case(trimmed));
            if !model_supported {
                draft.model = None;
            }
        }
    }
    if let Some(ref eff) = draft.reasoning_effort {
        let supported = supported_efforts_for_acp_model(entry, draft.model.as_deref());
        if !is_effort_supported(&supported, Some(eff)) {
            draft.reasoning_effort = None;
        }
    }
}

pub fn update_bot_acp_config(
    ui: Ui,
    bot_id: String,
    acp_agent: Option<String>,
    model: Option<Option<String>>,
    reasoning_effort: Option<Option<String>>,
) {
    if bot_id.is_empty() {
        return;
    }
    let (existing_bot, target_host) = ui.snapshot.with_untracked(|s| {
        let bot = s.bots.iter().find(|b| b.id == bot_id).cloned();
        let host = s.host_of(&bot_id).to_owned();
        (bot, host)
    });
    let host_runtimes = acp_runtimes_for_host_untracked(ui, &target_host);
    let next_agent = acp_agent.clone().unwrap_or_else(|| {
        existing_bot
            .as_ref()
            .map(|b| bot_effective_acp_agent(b, &host_runtimes))
            .unwrap_or_else(|| {
                if host_runtimes.default_acp_agent.trim().is_empty() {
                    "agy".to_owned()
                } else {
                    host_runtimes.default_acp_agent.clone()
                }
            })
    });
    let next_model: Option<String> = if let Some(ref m) = model {
        m.as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    } else if acp_agent.is_some() {
        None
    } else {
        existing_bot.as_ref().and_then(|b| b.model.clone())
    };
    let mut effective_effort_update = reasoning_effort.clone();
    if effective_effort_update.is_none() && (acp_agent.is_some() || model.is_some()) {
        let current_eff = existing_bot
            .as_ref()
            .and_then(|b| b.reasoning_effort.as_deref());
        let supported = host_runtimes
            .runtime(&next_agent)
            .map(|r| supported_efforts_for_acp_model(r, next_model.as_deref()))
            .unwrap_or_default();
        if !is_effort_supported(&supported, current_eff) {
            effective_effort_update = Some(None);
        }
    }
    let clear_orchestrator = acp_agent.is_some()
        || (model.is_some()
            && !next_model
                .as_deref()
                .is_some_and(is_any_orchestrator_model_id));

    let mut params = json!({ "bot_id": bot_id });
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }
    if let Some(ref agent) = acp_agent {
        params["acp_agent"] = json!(agent);
        if model.is_none() {
            params["model"] = Value::Null;
        }
    }
    if let Some(ref m) = model {
        params["model"] = match m {
            Some(v) if !v.trim().is_empty() => json!(v.trim()),
            _ => Value::Null,
        };
    }
    if let Some(ref eff) = effective_effort_update {
        params["reasoning_effort"] = match eff {
            Some(v) if !v.trim().is_empty() => json!(v.trim()),
            _ => Value::Null,
        };
    }
    if clear_orchestrator {
        params["orchestrator"] = Value::Null;
    }

    if ui.has_rpc_dispatcher() && ui.is_entity_pending_untracked(&bot_id) {
        return;
    }

    let normalized_model = model.map(|m| {
        m.as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    });
    let normalized_effort = effective_effort_update.map(|eff| {
        eff.as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_owned)
    });

    let apply_bot_settings = |bid: &str,
                              agent: Option<&str>,
                              model_upd: Option<&Option<String>>,
                              eff_upd: Option<&Option<String>>,
                              clear_orch: bool| {
        if let Some(mut s) = ui.chats.bot_editor.draft.try_get()
            && s.matches_edit_bot(bid)
        {
            if let Some(agent) = agent {
                s.acp_agent = agent.to_owned();
                if model_upd.is_none() {
                    s.model = None;
                }
            }
            if let Some(m) = model_upd {
                s.model = m.clone();
            }
            if let Some(eff) = eff_upd {
                s.reasoning_effort = eff.clone();
            }
            if clear_orch {
                s.orchestrator = None;
            }
            let _ = ui.chats.bot_editor.draft.try_set(s);
        }
    };

    if !ui.has_rpc_dispatcher() {
        if let Some(mut snap) = ui.snapshot.try_get() {
            if let Some(b) = snap.bots.iter_mut().find(|b| b.id == bot_id) {
                if let Some(ref agent) = acp_agent {
                    b.acp_agent = agent.clone();
                    b.profile_id = agent.clone();
                    if normalized_model.is_none() {
                        b.model = None;
                    }
                }
                if let Some(ref m) = normalized_model {
                    b.model = m.clone();
                }
                if let Some(ref eff) = normalized_effort {
                    b.reasoning_effort = eff.clone();
                }
                if clear_orchestrator {
                    b.orchestrator = None;
                }
            }
            let _ = ui.snapshot.try_set(snap);
        }
        apply_bot_settings(
            &bot_id,
            acp_agent.as_deref(),
            normalized_model.as_ref(),
            normalized_effort.as_ref(),
            clear_orchestrator,
        );
        ui.notify("Runtime updated");
        return;
    }

    let prev_settings = ui.chats.bot_editor.draft.try_get().and_then(|s| {
        s.matches_edit_bot(&bot_id).then_some((
            s.acp_agent,
            s.model,
            s.reasoning_effort,
            s.orchestrator,
        ))
    });
    apply_bot_settings(
        &bot_id,
        acp_agent.as_deref(),
        normalized_model.as_ref(),
        normalized_effort.as_ref(),
        clear_orchestrator,
    );
    let op_id = ui.begin_in_flight(
        bot_id.clone(),
        InFlightMutationKind::BotAcpConfig {
            acp_agent,
            model: normalized_model,
            reasoning_effort: normalized_effort,
            clear_orchestrator,
        },
    );
    let bid_err = bot_id;
    let host_cb = target_host;
    dispatch_complete_concurrent(ui, "bot.update", params, move |res| match res {
        Ok(_) => {
            ui.finish_in_flight(op_id, true, None);
            ui.notify("Runtime updated");
            refresh_acp_runtimes_for_host(ui, &host_cb);
        }
        Err(err) => {
            if let Some((prev_agent, prev_model, prev_eff, prev_orch)) = prev_settings
                && let Some(mut s) = ui.chats.bot_editor.draft.try_get()
                && s.matches_edit_bot(&bid_err)
            {
                s.acp_agent = prev_agent;
                s.model = prev_model;
                s.reasoning_effort = prev_eff;
                s.orchestrator = prev_orch;
                let _ = ui.chats.bot_editor.draft.try_set(s);
            }
            ui.finish_in_flight(
                op_id,
                false,
                Some(format!("Failed to update runtime: {err}")),
            );
        }
    });
}

pub fn update_bot_orchestrator(ui: Ui, bot_id: String, orchestrator: Option<OrchestratorConfig>) {
    if bot_id.is_empty() {
        return;
    }
    if ui.has_rpc_dispatcher() && ui.is_entity_pending_untracked(&bot_id) {
        return;
    }
    let normalized = orchestrator.and_then(OrchestratorConfig::into_non_empty);
    let target_host = ui
        .snapshot
        .with_untracked(|s| s.host_of(&bot_id).to_owned());
    let mut params = json!({
        "bot_id": bot_id,
        "orchestrator": match normalized.as_ref() {
            Some(cfg) => json!(cfg),
            None => Value::Null,
        },
    });
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }
    if !ui.has_rpc_dispatcher() {
        if let Some(mut snap) = ui.snapshot.try_get() {
            if let Some(b) = snap.bots.iter_mut().find(|b| b.id == bot_id) {
                b.orchestrator = normalized.clone();
            }
            let _ = ui.snapshot.try_set(snap);
        }
        if let Some(mut s) = ui.chats.bot_editor.draft.try_get()
            && s.matches_edit_bot(&bot_id)
        {
            s.orchestrator = normalized;
            let _ = ui.chats.bot_editor.draft.try_set(s);
        }
        ui.notify("Orchestrator updated");
        return;
    }
    let prev_settings_orch = ui
        .chats
        .bot_editor
        .draft
        .try_get()
        .and_then(|s| s.matches_edit_bot(&bot_id).then_some(s.orchestrator));
    if let Some(mut s) = ui.chats.bot_editor.draft.try_get()
        && s.matches_edit_bot(&bot_id)
    {
        s.orchestrator = normalized.clone();
        let _ = ui.chats.bot_editor.draft.try_set(s);
    }
    let op_id = ui.begin_in_flight(
        bot_id.clone(),
        InFlightMutationKind::BotOrchestrator {
            orchestrator: normalized,
        },
    );
    let bid_err = bot_id;
    dispatch_complete_concurrent(ui, "bot.update", params, move |res| match res {
        Ok(_) => {
            ui.finish_in_flight(op_id, true, None);
            ui.notify("Orchestrator updated");
        }
        Err(err) => {
            if let Some(prev_orch) = prev_settings_orch
                && let Some(mut s) = ui.chats.bot_editor.draft.try_get()
                && s.matches_edit_bot(&bid_err)
            {
                s.orchestrator = prev_orch;
                let _ = ui.chats.bot_editor.draft.try_set(s);
            }
            ui.finish_in_flight(
                op_id,
                false,
                Some(format!("Failed to update orchestrator: {err}")),
            );
        }
    });
}

fn default_create_bot_host(ui: Ui, requested: Option<String>) -> String {
    if let Some(explicit) = requested
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return explicit.to_owned();
    }
    let hosts = ui.hosts.get_untracked();
    if let Some(last) = ui
        .chats
        .bot_editor
        .last_created_host
        .get_untracked()
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let still_online = ui.snapshot.with_untracked(|snap| {
            ordered_target_hosts(snap, &hosts)
                .into_iter()
                .any(|h| h.id == last && !h.is_offline())
        });
        if still_online {
            return last.to_owned();
        }
    }
    let op = ui.snapshot.with_untracked(|s| operating_host_id(&hosts, s));
    if op.is_empty() {
        "local".to_owned()
    } else {
        op
    }
}

/// Qualifies a newly created entity ID returned from `bot.create` on `target_host` so it matches
/// `MultiHostClient` / `Snapshot::merge_remote_snapshot` (qualifying only when already qualified
/// in the snapshot or colliding with a different host's entity).
pub(crate) fn resolve_created_remote_entity_id<'a>(
    snap: &Snapshot,
    target_host: &str,
    raw_id: &str,
    existing_ids: impl IntoIterator<Item = &'a str>,
) -> String {
    let trimmed = raw_id.trim();
    if trimmed.is_empty()
        || target_host.is_empty()
        || target_host == "local"
        || canban_types::split_qualified_host_id(trimmed).is_some()
    {
        return trimmed.to_owned();
    }
    let qualified = canban_types::qualify_host_id(target_host, trimmed);
    if snap.entity_hosts.get(&qualified).map(String::as_str) == Some(target_host) {
        return qualified;
    }
    let collides_other_host = snap
        .entity_hosts
        .get(trimmed)
        .is_some_and(|owner| owner != target_host)
        || existing_ids
            .into_iter()
            .any(|existing| existing == trimmed && snap.host_of(existing) != target_host);
    if collides_other_host {
        qualified
    } else {
        trimmed.to_owned()
    }
}

/// Qualifies any colliding `bot`/`thread` IDs in a `bot.create` RPC response against `ui.snapshot`
/// so both `CommittedWrites::record` and optimistic hydration match `MultiHostClient` / `merge_remote_snapshot`.
pub fn qualify_created_bot_value(
    ui: Ui,
    val: &Value,
    target_host: &str,
) -> (Value, String, String) {
    let mut qualified = val.clone();
    let raw_bot_id = val["bot"]["id"].as_str().unwrap_or_default().to_owned();
    let raw_thread_id = val["thread"]["id"].as_str().unwrap_or_default().to_owned();

    let (resolved_bot_id, resolved_thread_id) = ui.snapshot.with_untracked(|snap| {
        let bid = resolve_created_remote_entity_id(
            snap,
            target_host,
            &raw_bot_id,
            snap.bots.iter().map(|b| b.id.as_str()),
        );
        let tid = if !raw_thread_id.is_empty() {
            resolve_created_remote_entity_id(
                snap,
                target_host,
                &raw_thread_id,
                snap.chat_threads.iter().map(|t| t.id.as_str()),
            )
        } else if bid.is_empty() {
            find_main_thread_id_for_host(snap, target_host)
        } else {
            let expected = fallback_bot_thread_id(&bid);
            resolve_created_remote_entity_id(
                snap,
                target_host,
                &expected,
                snap.chat_threads.iter().map(|t| t.id.as_str()),
            )
        };
        (bid, tid)
    });

    if !resolved_bot_id.is_empty()
        && let Some(bot_obj) = qualified.get_mut("bot").and_then(Value::as_object_mut)
    {
        bot_obj.insert("id".to_owned(), json!(&resolved_bot_id));
    }
    if let Some(thread_obj) = qualified.get_mut("thread").and_then(Value::as_object_mut) {
        if !resolved_thread_id.is_empty() {
            thread_obj.insert("id".to_owned(), json!(&resolved_thread_id));
        }
        if !resolved_bot_id.is_empty() {
            thread_obj.insert("bot_id".to_owned(), json!(&resolved_bot_id));
            if let Some(owner_obj) = thread_obj.get_mut("owner").and_then(Value::as_object_mut)
                && owner_obj.contains_key("bot_id")
            {
                owner_obj.insert("bot_id".to_owned(), json!(&resolved_bot_id));
            }
        }
    }

    (qualified, resolved_bot_id, resolved_thread_id)
}

/// Qualifies any colliding IDs in a `bot.create` response, records the qualified payload into
/// `CommittedWrites` (preventing cross-host clobber on overlay), and optimistically hydrates
/// `ui.snapshot`, returning `(resolved_bot_id, resolved_thread_id)`.
pub fn hydrate_and_record_created_bot(ui: Ui, val: &Value, target_host: &str) -> (String, String) {
    let (qualified, resolved_bot_id, resolved_thread_id) =
        qualify_created_bot_value(ui, val, target_host);
    ui.record_committed_write("bot.create", &qualified, target_host);
    hydrate_qualified_bot_response(
        ui,
        &qualified,
        target_host,
        resolved_bot_id,
        resolved_thread_id,
    )
}

fn hydrate_qualified_bot_response(
    ui: Ui,
    qualified: &Value,
    target_host: &str,
    resolved_bot_id: String,
    resolved_thread_id: String,
) -> (String, String) {
    let mut created_bot = serde_json::from_value::<Bot>(qualified["bot"].clone()).ok();
    let mut created_thread = serde_json::from_value::<ChatThread>(qualified["thread"].clone()).ok();

    if let Some(ref mut bot) = created_bot
        && !resolved_bot_id.is_empty()
    {
        bot.id = resolved_bot_id.clone();
    }
    if let Some(ref mut th) = created_thread {
        if !resolved_thread_id.is_empty() {
            th.id = resolved_thread_id.clone();
        }
        if !resolved_bot_id.is_empty() {
            th.bot_id = Some(resolved_bot_id.clone());
            if matches!(th.owner, ThreadOwner::Bot { .. }) {
                th.owner = ThreadOwner::Bot {
                    bot_id: resolved_bot_id.clone(),
                };
            }
        }
    }

    if (created_bot.is_some() || created_thread.is_some())
        && let Some(mut snap) = ui.snapshot.try_get()
    {
        if let Some(bot) = created_bot {
            if !target_host.is_empty() {
                snap.entity_hosts
                    .entry(bot.id.clone())
                    .or_insert_with(|| target_host.to_owned());
            }
            if !snap.bots.iter().any(|b| b.id == bot.id) {
                snap.bots.push(bot);
            }
        }
        if let Some(th) = created_thread {
            if !target_host.is_empty() {
                snap.entity_hosts
                    .entry(th.id.clone())
                    .or_insert_with(|| target_host.to_owned());
            }
            if !snap.chat_threads.iter().any(|t| t.id == th.id) {
                snap.chat_threads.push(ChatThreadSummary {
                    id: th.id,
                    owner: th.owner,
                    scope_id: th.scope_id,
                    bot_id: th.bot_id,
                    title: th.title,
                    pinned: th.pinned,
                    last_message_at: th.last_message_at,
                    last_sequence: th.last_sequence,
                    last_read_sequence: 0,
                    unread_count: 0,
                    has_unread_error: false,
                    last_error: None,
                    last_preview: None,
                    active_acp_state: None,
                    active_orchestration: None,
                    acp_agent: th.acp_agent,
                    acp_model: th.acp_model,
                    reasoning_effort: th.reasoning_effort,
                    orchestrator: th.orchestrator,
                    archived: th.archived,
                    external_channel: th.external_channel,
                    created_at: th.created_at,
                });
            }
        }
        let _ = ui.snapshot.try_set(snap);
    }

    (resolved_bot_id, resolved_thread_id)
}

pub fn open_create_bot_drawer(ui: Ui) {
    open_create_bot_drawer_for_host(ui, None);
}

pub fn open_create_bot_drawer_for_host(ui: Ui, host_id: Option<String>) {
    #[cfg(not(target_arch = "wasm32"))]
    let pane = ui.focused_pane();
    #[cfg(target_arch = "wasm32")]
    let pane = ui;
    let target_host_id = default_create_bot_host(pane, host_id);
    ensure_acp_runtimes_for_host(pane, &target_host_id);
    let host_rt = acp_runtimes_for_host_untracked(pane, &target_host_id);
    let default_agent = default_agent_from_runtimes(&host_rt);
    batch(move || {
        if pane.page.get_untracked() != "chats" {
            pane.navigate("chats");
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            pane.files.sidebar_open.set(false);
            pane.files.sidebar_focused.set(false);
        }
        pane.chats.popovers.acp_picker_open.set(false);
        pane.chats.orchestration.close();
        pane.chats.drawer_tab.set(DrawerTab::General);
        pane.chats.drawer_open.set(true);
        pane.chats
            .channel
            .bind_draft
            .set(super::channel_state::ChannelBindDraft::default());
        pane.chats
            .bot_editor
            .draft
            .set(BotSettingsDraft::new_create(target_host_id, default_agent));
    });
}

/// Switches the target machine for a new Bot in Create mode, triggers per-host ACP runtime loading,
/// and reconciles `acp_agent` / `model` / `reasoning_effort` / `orchestrator` against that host's
/// installed runtimes.
pub fn set_create_bot_host(ui: Ui, host_id: String) {
    let target = host_id.trim().to_owned();
    if target.is_empty() {
        return;
    }
    ensure_acp_runtimes_for_host(ui, &target);
    let host_rt = acp_runtimes_for_host_untracked(ui, &target);
    ui.chats.bot_editor.draft.update(|s| {
        if let BotDraftMode::Create {
            acp_agent_selection,
        } = &mut s.mode
        {
            *acp_agent_selection = AcpAgentSelection::HostDefault;
            s.target_host_id = target;
            s.clear_error();
            reconcile_bot_settings_for_runtimes(s, &host_rt);
        }
    });
}

pub fn open_edit_bot_drawer(ui: Ui, bot_id: String) {
    let bot = ui
        .snapshot
        .with_untracked(|s| s.bots.iter().find(|b| b.id == bot_id).cloned());
    let Some(bot) = bot else {
        return;
    };
    open_drawer_for_bot(ui, bot, DrawerTab::General);
}

pub fn open_drawer(ui: Ui, tab: DrawerTab) {
    let tid = ui.chats.selected_thread.get_untracked();
    let bot = ui.snapshot.with_untracked(|s| bot_for_thread(s, &tid));
    let Some(bot) = bot else {
        return;
    };
    open_drawer_for_bot(ui, bot, tab);
}

fn open_drawer_for_bot(ui: Ui, bot: Bot, tab: DrawerTab) {
    let target_host_id = ui
        .snapshot
        .with_untracked(|s| s.host_of(&bot.id).to_owned());
    ensure_acp_runtimes_for_host(ui, &target_host_id);
    let host_rt = acp_runtimes_for_host_untracked(ui, &target_host_id);
    let (acp_agent, draft_model, draft_effort) = {
        let agent = bot_effective_acp_agent(&bot, &host_rt);
        let raw_models = host_rt
            .runtime(&agent)
            .and_then(|r| r.capabilities.as_ref())
            .map(|c| c.models.as_slice())
            .unwrap_or(&[]);
        let has_effort = bot
            .reasoning_effort
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
        if !has_effort
            && let Some(raw_m) = bot.model.as_deref()
            && let Some((base, eff)) = extract_collapsed_model_effort(raw_m, raw_models)
        {
            (agent, Some(base.to_owned()), Some(eff.to_owned()))
        } else {
            (agent, bot.model.clone(), bot.reasoning_effort.clone())
        }
    };
    let permission_tier =
        super::channel_state::BotPermissionTier::from_policy(&bot.permission_policy);
    batch(move || {
        if ui.page.get_untracked() != "chats" {
            ui.navigate("chats");
        }
        // Mutual exclusion: opening Bot Drawer closes right Workbench.
        #[cfg(not(target_arch = "wasm32"))]
        {
            ui.files.sidebar_open.set(false);
            ui.files.sidebar_focused.set(false);
        }
        ui.chats.popovers.acp_picker_open.set(false);
        ui.chats.orchestration.close();
        ui.chats.drawer_tab.set(tab);
        ui.chats.drawer_open.set(true);
        ui.chats
            .channel
            .bind_draft
            .set(super::channel_state::ChannelBindDraft::default());
        ui.chats.bot_editor.draft.set(BotSettingsDraft::new_edit(
            &bot,
            target_host_id,
            acp_agent,
            draft_model,
            draft_effort,
            permission_tier,
        ));
    });
}

pub fn switch_drawer_tab(ui: Ui, tab: DrawerTab) {
    ui.chats.drawer_tab.set(tab);
}

fn resolve_bot_target_host(ui: Ui, bot_id: &str, draft_target_host: &str) -> String {
    let trimmed_bid = bot_id.trim();
    if !trimmed_bid.is_empty() {
        let from_snap = ui.snapshot.with_untracked(|s| {
            let h = s.host_of(trimmed_bid);
            if h != "local" || s.entity_hosts.contains_key(trimmed_bid) {
                Some(h.to_owned())
            } else {
                None
            }
        });
        if let Some(h) = from_snap {
            return h;
        }
    }
    let from_draft = draft_target_host.trim();
    if !from_draft.is_empty() {
        return from_draft.to_owned();
    }
    if !trimmed_bid.is_empty() {
        let h = ui
            .snapshot
            .with_untracked(|s| s.host_of(trimmed_bid).to_owned());
        if !h.is_empty() {
            return h;
        }
    }
    let hosts = ui.hosts.get_untracked();
    let op = ui.snapshot.with_untracked(|s| operating_host_id(&hosts, s));
    if op.is_empty() {
        "local".to_owned()
    } else {
        op
    }
}

fn resolve_schedule_target_host(ui: Ui, schedule_id: &str) -> String {
    let trimmed = schedule_id.trim();
    if !trimmed.is_empty() {
        let from_snap = ui.snapshot.with_untracked(|s| {
            if let Some(sc) = s.bot_schedules.iter().find(|sc| sc.id == trimmed) {
                return entity_host_with_fallback(s, &sc.id, &[&sc.bot_id]).to_owned();
            }
            s.host_of(trimmed).to_owned()
        });
        if !from_snap.is_empty() && from_snap != "local" {
            return from_snap;
        }
        if ui
            .snapshot
            .with_untracked(|s| s.entity_hosts.contains_key(trimmed))
        {
            return from_snap;
        }
    }
    let draft_host = ui
        .chats
        .bot_editor
        .draft
        .with_untracked(|s| s.target_host_id.trim().to_owned());
    if !draft_host.is_empty() {
        return draft_host;
    }
    let hosts = ui.hosts.get_untracked();
    let op = ui.snapshot.with_untracked(|s| operating_host_id(&hosts, s));
    if op.is_empty() {
        "local".to_owned()
    } else {
        op
    }
}

fn create_bot_from_draft(ui: Ui, draft: BotSettingsDraft) {
    let trimmed_name = draft.name.trim().to_owned();
    if trimmed_name.is_empty() {
        ui.chats.bot_editor.draft.update(|s| {
            s.finish_save_err("Bot name is required".to_owned());
        });
        return;
    }
    let target_host = {
        let explicit = draft.target_host_id.trim();
        if !explicit.is_empty() {
            explicit.to_owned()
        } else {
            default_create_bot_host(ui, None)
        }
    };
    if let Some(offline_err) = offline_remote_host_error(ui, &target_host) {
        ui.chats.bot_editor.draft.update(|s| {
            s.finish_save_err(offline_err.clone());
        });
        ui.notify_error(offline_err);
        return;
    }
    ui.chats
        .bot_editor
        .draft
        .update(BotSettingsDraft::begin_save);
    let policy = draft.permission_tier.to_policy();
    let mut params = json!({
        "name": trimmed_name,
        "scope": "global",
        "acp_agent": draft.acp_agent,
        "role_instruction": draft.role_instruction,
        "permission_policy": policy,
    });
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }
    let clean_model = draft
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(ref m) = clean_model {
        params["model"] = json!(m);
    }
    let is_orch = clean_model
        .as_deref()
        .is_some_and(is_any_orchestrator_model_id);
    if is_orch {
        if let Some(orch) = draft
            .orchestrator
            .and_then(OrchestratorConfig::into_non_empty)
        {
            params["orchestrator"] = json!(orch);
        }
    } else if let Some(e) = draft.reasoning_effort.filter(|s| !s.trim().is_empty()) {
        params["reasoning_effort"] = json!(e);
    }
    ui.spawn(async move {
        let res = ui
            .call_routed_async("bot.create", params, Some(&target_host))
            .await;
        match res {
            Ok(val) => {
                let _ = ui
                    .chats
                    .bot_editor
                    .last_created_host
                    .try_set(Some(target_host.clone()));
                let (bot_id, thread_id) = hydrate_and_record_created_bot(ui, &val, &target_host);
                crate::presenter::refresh(ui);
                if let Some(mut s) = ui.chats.bot_editor.draft.try_get() {
                    let slug = val["bot"]["slug"].as_str().unwrap_or_default().to_owned();
                    s.transition_created_to_edit(target_host.clone(), bot_id.clone(), slug);
                    let _ = ui.chats.bot_editor.draft.try_set(s);
                }
                ui.chats.orchestration.close();
                let _ = ui.chats.drawer_tab.try_set(DrawerTab::Channels);
                let _ = ui.chats.drawer_open.try_set(true);
                if !thread_id.is_empty() {
                    let _ = ui.chats.selected_thread.try_set(thread_id.clone());
                    load_thread_messages(ui, thread_id, false);
                }
                ui.notify("Bot created");
            }
            Err(err) => {
                let msg = format!("{err:#}");
                if let Some(mut s) = ui.chats.bot_editor.draft.try_get() {
                    s.finish_save_err(msg.clone());
                    let _ = ui.chats.bot_editor.draft.try_set(s);
                }
                ui.notify_error(format!("Failed to create Bot: {msg}"));
            }
        }
    });
}

pub fn save_bot_settings(ui: Ui) {
    let draft = ui.chats.bot_editor.draft.get_untracked();
    if draft.is_saving() {
        return;
    }
    if draft.is_create_mode() {
        create_bot_from_draft(ui, draft);
        return;
    }
    let Some(bot_id) = draft.edit_bot_id().map(str::to_owned) else {
        return;
    };
    if ui.is_entity_pending_untracked(&bot_id) {
        return;
    }
    let target_host = resolve_bot_target_host(ui, &bot_id, &draft.target_host_id);
    let is_orch = draft
        .model
        .as_deref()
        .is_some_and(is_any_orchestrator_model_id);
    let effort_opt = if is_orch {
        None
    } else {
        match draft.reasoning_effort.as_deref().map(str::trim) {
            Some(v) if !v.is_empty() => Some(v.to_owned()),
            _ => None,
        }
    };
    let effort_val = match effort_opt.as_deref() {
        Some(v) => json!(v),
        None => Value::Null,
    };
    let orch_opt = if is_orch {
        draft
            .orchestrator
            .and_then(OrchestratorConfig::into_non_empty)
    } else {
        None
    };
    let orchestrator_val = match &orch_opt {
        Some(cfg) => json!(cfg),
        None => Value::Null,
    };
    let trimmed_name = draft.name.trim().to_owned();
    let op_id = ui.begin_in_flight(
        bot_id.clone(),
        InFlightMutationKind::BotSettingsUpdate {
            name: trimmed_name.clone(),
            role_instruction: draft.role_instruction.clone(),
            acp_agent: None,
            model: None,
            reasoning_effort: Some(effort_opt),
            orchestrator: Some(orch_opt),
        },
    );
    ui.chats
        .bot_editor
        .draft
        .update(BotSettingsDraft::finish_save_ok);
    let mut params = json!({
        "bot_id": bot_id,
        "name": trimmed_name,
        "role_instruction": draft.role_instruction,
        "permission_policy": draft.permission_tier.to_policy(),
        "reasoning_effort": effort_val,
        "orchestrator": orchestrator_val,
    });
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }
    dispatch_complete_concurrent(ui, "bot.update", params, move |res| match res {
        Ok(_) => {
            ui.finish_in_flight(op_id, true, None);
            if let Some(mut s) = ui.chats.bot_editor.draft.try_get() {
                s.finish_save_ok();
                let _ = ui.chats.bot_editor.draft.try_set(s);
            }
            ui.notify("Bot settings saved");
        }
        Err(err) => {
            ui.finish_in_flight(
                op_id,
                false,
                Some(format!("Failed to save bot settings: {err}")),
            );
            if let Some(mut s) = ui.chats.bot_editor.draft.try_get() {
                s.finish_save_err(err);
                let _ = ui.chats.bot_editor.draft.try_set(s);
            }
        }
    });
}

pub fn enable_bot(ui: Ui, bot_id: String) {
    if bot_id.is_empty() || ui.is_entity_pending_untracked(&bot_id) {
        return;
    }
    let target_host = resolve_bot_target_host(ui, &bot_id, "");
    let op_id = ui.begin_in_flight(
        bot_id.clone(),
        InFlightMutationKind::BotToggle { enabled: true },
    );
    let bid = bot_id.clone();
    let mut params = json!({ "bot_id": bot_id, "enabled": true });
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }
    dispatch_complete_concurrent(ui, "bot.update", params, move |res| match res {
        Ok(_) => {
            ui.finish_in_flight(op_id, true, None);
            if let Some(mut s) = ui.chats.bot_editor.draft.try_get()
                && let Some(id) = s.edit_identity_mut()
                && id.bot_id == bid
            {
                id.activation = BotActivation::Enabled;
                let _ = ui.chats.bot_editor.draft.try_set(s);
            }
            ui.notify("Bot enabled");
        }
        Err(err) => {
            ui.finish_in_flight(op_id, false, Some(format!("Failed to enable Bot: {err}")));
        }
    });
}

pub fn delete_bot(ui: Ui) {
    let draft = ui.chats.bot_editor.draft.get_untracked();
    if draft.is_saving() || !draft.can_delete() {
        return;
    }
    let Some(bot_id) = draft.edit_bot_id().map(str::to_owned) else {
        return;
    };
    if ui.is_entity_pending_untracked(&bot_id) {
        return;
    }
    let target_host = resolve_bot_target_host(ui, &bot_id, &draft.target_host_id);
    if let Some(offline_err) = offline_remote_host_error(ui, &target_host) {
        ui.chats.bot_editor.draft.update(|s| {
            s.disarm_delete();
            s.finish_save_err(offline_err.clone());
        });
        ui.notify_error(offline_err);
        return;
    }
    let op_id = ui.begin_in_flight(bot_id.clone(), InFlightMutationKind::BotDelete);
    ui.chats
        .bot_editor
        .draft
        .update(BotSettingsDraft::begin_save);
    let _ = ui.chats.drawer_open.try_set(false);
    open_main(ui);
    let mut params = json!({ "bot_id": bot_id });
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }
    dispatch_complete(ui, "bot.delete", params, move |res| match res {
        Ok(_) => {
            ui.finish_in_flight(op_id, true, None);
            if let Some(mut s) = ui.chats.bot_editor.draft.try_get() {
                s.disarm_delete();
                s.finish_save_ok();
                let _ = ui.chats.bot_editor.draft.try_set(s);
            }
            ui.notify("Bot deleted");
        }
        Err(err) => {
            ui.finish_in_flight(op_id, false, Some(format!("Failed to delete Bot: {err}")));
            if let Some(mut s) = ui.chats.bot_editor.draft.try_get() {
                s.disarm_delete();
                s.finish_save_err(err);
                let _ = ui.chats.bot_editor.draft.try_set(s);
            }
        }
    });
}

pub fn create_bot_schedule(ui: Ui) {
    let draft = ui.chats.bot_editor.draft.get_untracked();
    if draft.is_schedule_busy() {
        return;
    }
    let Some(bot_id) = draft.edit_bot_id().map(str::to_owned) else {
        return;
    };
    let Some(sched) = draft.schedule_draft() else {
        return;
    };
    let name = sched.name.trim().to_owned();
    let cron = sched.cron.trim().to_owned();
    let prompt = sched.prompt.trim().to_owned();
    if name.is_empty() || cron.is_empty() || prompt.is_empty() {
        ui.chats.bot_editor.draft.update(|s| {
            s.finish_schedule_create_err("Name, cron, and prompt are required".into());
        });
        return;
    }
    let target_host = resolve_bot_target_host(ui, &bot_id, &draft.target_host_id);
    ui.chats
        .bot_editor
        .draft
        .update(BotSettingsDraft::begin_schedule_create);
    let mut params = json!({
        "bot_id": bot_id,
        "name": name,
        "cron": cron,
        "prompt": prompt,
        "enabled": true,
    });
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }
    dispatch_complete(ui, "bot.schedule.create", params, move |res| match res {
        Ok(_) => {
            if let Some(mut s) = ui.chats.bot_editor.draft.try_get() {
                s.finish_schedule_create_ok();
                let _ = ui.chats.bot_editor.draft.try_set(s);
            }
            ui.notify("Schedule created");
        }
        Err(err) => {
            if let Some(mut s) = ui.chats.bot_editor.draft.try_get() {
                s.finish_schedule_create_err(err);
                let _ = ui.chats.bot_editor.draft.try_set(s);
            }
        }
    });
}

pub fn toggle_bot_schedule(ui: Ui, schedule_id: String, enabled: bool) {
    if schedule_id.is_empty() || ui.is_entity_pending_untracked(&schedule_id) {
        return;
    }
    let target_host = resolve_schedule_target_host(ui, &schedule_id);
    let op_id = ui.begin_in_flight(
        schedule_id.clone(),
        InFlightMutationKind::BotScheduleToggle { enabled },
    );
    let mut params = json!({ "id": schedule_id, "enabled": enabled });
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }
    dispatch_complete(ui, "bot.schedule.update", params, move |res| match res {
        Ok(_) => ui.finish_in_flight(op_id, true, None),
        Err(err) => ui.finish_in_flight(
            op_id,
            false,
            Some(format!("Failed to update schedule: {err}")),
        ),
    });
}

pub fn delete_bot_schedule(ui: Ui, schedule_id: String) {
    if schedule_id.is_empty() || ui.is_entity_pending_untracked(&schedule_id) {
        return;
    }
    let target_host = resolve_schedule_target_host(ui, &schedule_id);
    let op_id = ui.begin_in_flight(schedule_id.clone(), InFlightMutationKind::BotScheduleDelete);
    let mut params = json!({ "id": schedule_id });
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }
    dispatch_complete(ui, "bot.schedule.delete", params, move |res| match res {
        Ok(_) => {
            ui.finish_in_flight(op_id, true, None);
            ui.notify("Schedule deleted");
        }
        Err(err) => ui.finish_in_flight(
            op_id,
            false,
            Some(format!("Failed to delete schedule: {err}")),
        ),
    });
}

pub fn run_bot_schedule(ui: Ui, schedule_id: String) {
    if schedule_id.is_empty() || ui.is_entity_pending_untracked(&schedule_id) {
        return;
    }
    let target_host = resolve_schedule_target_host(ui, &schedule_id);
    let mut params = json!({ "id": schedule_id });
    if !target_host.is_empty() {
        params["host_id"] = json!(&target_host);
    }
    dispatch_complete(ui, "bot.schedule.trigger", params, move |res| match res {
        Ok(_) => ui.notify("Schedule triggered"),
        Err(err) => ui.notify_error(format!("Failed to trigger schedule: {err}")),
    });
}
