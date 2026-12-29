pub mod acp_lifecycle_recovery;
pub mod acp_persistent_pump;
pub mod acp_state_machine_and_steer;
pub mod acp_subagent_protocols;
pub mod agy_swarm;
pub mod ask_reviewer;
pub mod bot_autopilot_lifecycle;
pub mod bot_kanban_decoupling;
pub mod bot_redesign_lifecycle;
pub mod card_automation;
pub mod channel_multiplatform_and_acp_mode;
pub mod channel_security_and_formatting;
pub mod channel_telegram_lifecycle;
pub mod chaos;
pub mod chat_long_history;
pub mod chat_to_kanban_delivery;
pub mod chat_worktree_attribution;
pub mod client_pages;
pub mod codex_subagent;
pub mod env_sync;
pub mod exhaustive_fsm;
mod file_editor_ui;
pub mod github_sync;
pub mod herdr_lifecycle;
pub mod mcp_permission_and_security;
pub mod mermaid_render;
mod mobile_ui;
pub mod multi_client_sync;
pub mod multi_host_web_payload;
pub mod multihost_chat_fastpath;
pub mod multihost_chief_aggregation;
pub mod multihost_ui_interaction;
pub mod notifications;
pub mod perf_benchmark;
pub mod project_import_export;
pub mod prompt_snippets;
pub mod reclaim;
pub mod remote_faults;
pub mod remote_host_reboot;
pub mod review_and_events;
pub mod scheduler_cross_contention;
pub mod schedules_and_budget;
pub mod sessions_and_adoption;
mod standalone_git;
pub mod subagent_swarm_ui;
mod terminal_reading;
pub mod token_usage;
pub mod transport_auth;
mod ui_conversation_create_async;
mod ui_desktop_chat_geometry;
mod ui_desktop_chrome_rail;
mod ui_harness;
mod ui_hover_stability;
pub mod ui_perf_async;
mod ui_reconcile_outbox_async;
pub mod ui_stuck_writing_recovery;
mod ui_wan_swarm_chaos;
pub mod ui_wire_to_dom_parity;
pub mod upgrade_migration;
pub mod web_flaky_reconnect_and_stream;
pub mod web_gateway_lifecycle;
pub mod workbench_annotations;
pub mod workflow_bot_acp_execution;
pub mod workflow_faults;
pub mod workflow_guardrails;
pub mod workflow_queue_trigger;
pub mod workspaces_delivery;

pub use mobile_ui::MOBILE_COMPOSER_QUEUE_BAR_COVERAGE;
pub use ui_hover_stability::COMPOSER_QUEUE_BAR_COVERAGE;
pub use ui_hover_stability::COVERAGE as UI_HOVER_STABILITY_COVERAGE;

use crate::world::SimWorld;
use anyhow::{Result, bail};

/// Mix the UUID-independent canonical state digest of `world` into `world.trace`,
/// record a coverage hit, and return the final trace digest.
pub(crate) fn finalize_digest(world: &mut SimWorld) -> u64 {
    let state_digest = crate::oracle::canonical_state_digest(world);
    world.trace.mix_u64(state_digest);
    world.hit("sim.canonical_digest_mixed");
    world.trace.digest()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scenario {
    CardAutomation,
    RemoteFaults,
    RemoteHostReboot,
    GitHubSync,
    ClientPages,
    EnvSync,
    HerdrLifecycle,
    Reclaim,
    Notifications,
    SchedulesAndBudget,
    WorkflowFaults,
    MultiClientSync,
    TransportAuth,
    WorkspacesDelivery,
    ProjectImportExport,
    PromptSnippets,
    WorkflowQueueTrigger,
    SessionsAndAdoption,
    ReviewAndEvents,
    SchedulerCrossContention,
    UiHoverStability,
    UiPerfAsync,
    AcpLifecycleRecovery,
    AcpPersistentPump,
    AcpStateMachineAndSteer,
    AcpSubagentProtocols,
    AgySwarm,
    AskReviewer,
    McpPermissionAndSecurity,
    BotKanbanDecoupling,
    BotRedesignLifecycle,
    ChatLongHistory,
    ChatToKanbanDelivery,
    ChatWorktreeAttribution,
    MultihostChiefAggregation,
    MultihostChatFastpath,
    MultihostUiInteraction,
    UiStuckWritingRecovery,
    UiWireToDomParity,
    MultiHostWebPayload,
    WebFlakyReconnectAndStream,
    WebGatewayLifecycle,
    WorkflowBotAcpExecution,
    ChannelTelegramLifecycle,
    ChannelSecurityAndFormatting,
    ChannelMultiplatformAndAcpMode,
    CodexSubagent,
    SubagentSwarmUi,
    TokenUsage,
    WorkbenchAnnotations,
    WorkflowGuardrails,
    ExhaustiveFsm,
    UpgradeMigration,
    MermaidRender,
    BotAutopilotLifecycle,
    Chaos,
}

impl Scenario {
    pub const ALL_NAMED: &'static [Scenario] = &[
        Scenario::CardAutomation,
        Scenario::RemoteFaults,
        Scenario::RemoteHostReboot,
        Scenario::GitHubSync,
        Scenario::ClientPages,
        Scenario::EnvSync,
        Scenario::HerdrLifecycle,
        Scenario::Reclaim,
        Scenario::Notifications,
        Scenario::SchedulesAndBudget,
        Scenario::WorkflowFaults,
        Scenario::MultiClientSync,
        Scenario::TransportAuth,
        Scenario::WorkspacesDelivery,
        Scenario::ProjectImportExport,
        Scenario::SessionsAndAdoption,
        Scenario::ReviewAndEvents,
        Scenario::SchedulerCrossContention,
        Scenario::UiHoverStability,
        Scenario::UiPerfAsync,
        Scenario::AcpLifecycleRecovery,
        Scenario::AcpPersistentPump,
        Scenario::AcpStateMachineAndSteer,
        Scenario::AcpSubagentProtocols,
        Scenario::AgySwarm,
        Scenario::AskReviewer,
        Scenario::McpPermissionAndSecurity,
        Scenario::BotKanbanDecoupling,
        Scenario::BotRedesignLifecycle,
        Scenario::ChatLongHistory,
        Scenario::ChatToKanbanDelivery,
        Scenario::MultihostChiefAggregation,
        Scenario::MultihostChatFastpath,
        Scenario::MultihostUiInteraction,
        Scenario::UiStuckWritingRecovery,
        Scenario::UiWireToDomParity,
        Scenario::MultiHostWebPayload,
        Scenario::WebFlakyReconnectAndStream,
        Scenario::WebGatewayLifecycle,
        Scenario::WorkflowBotAcpExecution,
        Scenario::ChannelTelegramLifecycle,
        Scenario::ChannelSecurityAndFormatting,
        Scenario::ChannelMultiplatformAndAcpMode,
        Scenario::CodexSubagent,
        Scenario::SubagentSwarmUi,
        Scenario::TokenUsage,
        Scenario::WorkbenchAnnotations,
        Scenario::ChatWorktreeAttribution,
        Scenario::WorkflowGuardrails,
        Scenario::ExhaustiveFsm,
        Scenario::UpgradeMigration,
        Scenario::PromptSnippets,
        Scenario::WorkflowQueueTrigger,
        Scenario::MermaidRender,
        Scenario::BotAutopilotLifecycle,
    ];

    pub fn name(&self) -> &'static str {
        match self {
            Scenario::CardAutomation => "card_automation",
            Scenario::RemoteFaults => "remote_faults",
            Scenario::RemoteHostReboot => "remote_host_reboot",
            Scenario::GitHubSync => "github_sync",
            Scenario::ClientPages => "client_pages",
            Scenario::EnvSync => "env_sync",
            Scenario::HerdrLifecycle => "herdr_lifecycle",
            Scenario::Reclaim => "reclaim",
            Scenario::Notifications => "notifications",
            Scenario::SchedulesAndBudget => "schedules_and_budget",
            Scenario::WorkflowFaults => "workflow_faults",
            Scenario::MultiClientSync => "multi_client_sync",
            Scenario::TransportAuth => "transport_auth",
            Scenario::WorkspacesDelivery => "workspaces_delivery",
            Scenario::ProjectImportExport => "project_import_export",
            Scenario::SessionsAndAdoption => "sessions_and_adoption",
            Scenario::ReviewAndEvents => "review_and_events",
            Scenario::SchedulerCrossContention => "scheduler_cross_contention",
            Scenario::UiHoverStability => "ui_hover_stability",
            Scenario::UiPerfAsync => "ui_perf_async",
            Scenario::AcpLifecycleRecovery => "acp_lifecycle_recovery",
            Scenario::AcpPersistentPump => "acp_persistent_pump",
            Scenario::AcpStateMachineAndSteer => "acp_state_machine_and_steer",
            Scenario::AcpSubagentProtocols => "acp_subagent_protocols",
            Scenario::AgySwarm => "agy_swarm",
            Scenario::AskReviewer => "ask_reviewer",
            Scenario::McpPermissionAndSecurity => "mcp_permission_and_security",
            Scenario::BotKanbanDecoupling => "bot_kanban_decoupling",
            Scenario::BotRedesignLifecycle => "bot_redesign_lifecycle",
            Scenario::ChatLongHistory => "chat_long_history",
            Scenario::ChatToKanbanDelivery => "chat_to_kanban_delivery",
            Scenario::MultihostChiefAggregation => "multihost_chief_aggregation",
            Scenario::MultihostChatFastpath => "multihost_chat_fastpath",
            Scenario::MultihostUiInteraction => "multihost_ui_interaction",
            Scenario::UiStuckWritingRecovery => "ui_stuck_writing_recovery",
            Scenario::UiWireToDomParity => "ui_wire_to_dom_parity",
            Scenario::MultiHostWebPayload => "multi_host_web_payload",
            Scenario::WebFlakyReconnectAndStream => "web_flaky_reconnect_and_stream",
            Scenario::WebGatewayLifecycle => "web_gateway_lifecycle",
            Scenario::WorkflowBotAcpExecution => "workflow_bot_acp_execution",
            Scenario::ChannelTelegramLifecycle => "channel_telegram_lifecycle",
            Scenario::ChannelSecurityAndFormatting => "channel_security_and_formatting",
            Scenario::ChannelMultiplatformAndAcpMode => "channel_multiplatform_and_acp_mode",
            Scenario::CodexSubagent => "codex_subagent",
            Scenario::SubagentSwarmUi => "subagent_swarm_ui",
            Scenario::TokenUsage => "token_usage",
            Scenario::WorkbenchAnnotations => "workbench_annotations",
            Scenario::ChatWorktreeAttribution => "chat_worktree_attribution",
            Scenario::WorkflowGuardrails => "workflow_guardrails",
            Scenario::ExhaustiveFsm => "exhaustive_fsm",
            Scenario::UpgradeMigration => "upgrade_migration",
            Scenario::PromptSnippets => "prompt_snippets",
            Scenario::WorkflowQueueTrigger => "workflow_queue_trigger",
            Scenario::MermaidRender => "mermaid_render",
            Scenario::BotAutopilotLifecycle => "bot_autopilot_lifecycle",
            Scenario::Chaos => "chaos",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s.trim() {
            "card_automation" | "card" | "workflow" => Ok(Scenario::CardAutomation),
            "remote_faults" | "remote" | "faults" => Ok(Scenario::RemoteFaults),
            "remote_host_reboot" | "host_reboot" | "reboot" => Ok(Scenario::RemoteHostReboot),
            "github_sync" | "github" => Ok(Scenario::GitHubSync),
            "client_pages" | "pages" | "client" => Ok(Scenario::ClientPages),
            "env_sync" | "env" => Ok(Scenario::EnvSync),
            "herdr_lifecycle" | "herdr" => Ok(Scenario::HerdrLifecycle),
            "reclaim" | "idle" => Ok(Scenario::Reclaim),
            "notifications" | "notif" => Ok(Scenario::Notifications),
            "schedules_and_budget" | "schedules" | "budget" => Ok(Scenario::SchedulesAndBudget),
            "workflow_faults" | "wf_faults" => Ok(Scenario::WorkflowFaults),
            "multi_client_sync" | "multi_client" => Ok(Scenario::MultiClientSync),
            "transport_auth" | "auth" | "transport" => Ok(Scenario::TransportAuth),
            "workspaces_delivery" | "workspaces" | "delivery" => Ok(Scenario::WorkspacesDelivery),
            "project_import_export" | "bundle" | "import_export" => {
                Ok(Scenario::ProjectImportExport)
            }
            "sessions_and_adoption" | "sessions" | "adoption" => Ok(Scenario::SessionsAndAdoption),
            "review_and_events" | "review" | "events" => Ok(Scenario::ReviewAndEvents),
            "scheduler_cross_contention" | "sched_contention" | "contention" => {
                Ok(Scenario::SchedulerCrossContention)
            }
            "ui_hover_stability" => Ok(Scenario::UiHoverStability),
            "ui_perf_async" | "ui_perf" => Ok(Scenario::UiPerfAsync),
            "acp_lifecycle_recovery" | "acp_lifecycle" | "acp" => {
                Ok(Scenario::AcpLifecycleRecovery)
            }
            "acp_persistent_pump" | "acp_pump" => Ok(Scenario::AcpPersistentPump),
            "acp_state_machine_and_steer" | "acp_state_machine" | "acp_steer" => {
                Ok(Scenario::AcpStateMachineAndSteer)
            }
            "acp_subagent_protocols" | "acp_subagents" | "subagent_protocols" => {
                Ok(Scenario::AcpSubagentProtocols)
            }
            "agy_swarm" | "agy" => Ok(Scenario::AgySwarm),
            "ask_reviewer" => Ok(Scenario::AskReviewer),
            "mcp_permission_and_security" | "mcp_security" | "mcp" => {
                Ok(Scenario::McpPermissionAndSecurity)
            }
            "bot_kanban_decoupling" | "bot_decoupling" => Ok(Scenario::BotKanbanDecoupling),
            "bot_redesign_lifecycle" | "bot_redesign" => Ok(Scenario::BotRedesignLifecycle),
            "chat_long_history" | "long_history" => Ok(Scenario::ChatLongHistory),
            "chat_to_kanban_delivery" | "chat_delivery" => Ok(Scenario::ChatToKanbanDelivery),
            "multihost_chief_aggregation" | "multihost_chief" => {
                Ok(Scenario::MultihostChiefAggregation)
            }
            "multihost_chat_fastpath" | "chat_fastpath" | "fastpath" => {
                Ok(Scenario::MultihostChatFastpath)
            }
            "multihost_ui_interaction" | "multihost_ui" | "ui_interaction" => {
                Ok(Scenario::MultihostUiInteraction)
            }
            "ui_stuck_writing_recovery" | "stuck_writing" => Ok(Scenario::UiStuckWritingRecovery),
            "ui_wire_to_dom_parity" | "wire_to_dom" => Ok(Scenario::UiWireToDomParity),
            "multi_host_web_payload" | "web_payload" | "payload" => {
                Ok(Scenario::MultiHostWebPayload)
            }
            "web_flaky_reconnect_and_stream" | "web_flaky" | "flaky_stream" => {
                Ok(Scenario::WebFlakyReconnectAndStream)
            }
            "web_gateway_lifecycle" | "web_gateway" | "web_push" => {
                Ok(Scenario::WebGatewayLifecycle)
            }
            "workflow_bot_acp_execution" | "workflow_bot_acp" | "bot_acp" => {
                Ok(Scenario::WorkflowBotAcpExecution)
            }
            "channel_telegram_lifecycle" | "channel_lifecycle" => {
                Ok(Scenario::ChannelTelegramLifecycle)
            }
            "channel_security_and_formatting" | "channel_security" => {
                Ok(Scenario::ChannelSecurityAndFormatting)
            }
            "channel_multiplatform_and_acp_mode" | "channel_multiplatform" | "acp_mode" => {
                Ok(Scenario::ChannelMultiplatformAndAcpMode)
            }
            "codex_subagent" | "codex" => Ok(Scenario::CodexSubagent),
            "subagent_swarm_ui" | "orchestration_ui" => Ok(Scenario::SubagentSwarmUi),
            "token_usage" | "tokens" | "cache_usage" => Ok(Scenario::TokenUsage),
            "workbench_annotations" | "annotations" => Ok(Scenario::WorkbenchAnnotations),
            "chat_worktree_attribution" | "worktree_attribution" => {
                Ok(Scenario::ChatWorktreeAttribution)
            }
            "workflow_guardrails" | "guardrails" => Ok(Scenario::WorkflowGuardrails),
            "exhaustive_fsm" | "exhaustive" => Ok(Scenario::ExhaustiveFsm),
            "upgrade_migration" | "upgrade" | "migration" => Ok(Scenario::UpgradeMigration),
            "prompt_snippets" | "snippets" => Ok(Scenario::PromptSnippets),
            "workflow_queue_trigger" | "workflow_queue" => Ok(Scenario::WorkflowQueueTrigger),
            "mermaid_render" | "mermaid" => Ok(Scenario::MermaidRender),
            "bot_autopilot_lifecycle" | "autopilot" => Ok(Scenario::BotAutopilotLifecycle),
            "chaos" | "fuzz" => Ok(Scenario::Chaos),
            other => {
                let mut expected: Vec<&str> = Self::ALL_NAMED.iter().map(Scenario::name).collect();
                expected.push(Scenario::Chaos.name());
                bail!(
                    "Unknown scenario '{other}'. Expected one of: {}",
                    expected.join(", ")
                );
            }
        }
    }
}

pub fn run_scenario(scenario: Scenario, seed: u64, ops: usize) -> Result<u64> {
    match scenario {
        Scenario::CardAutomation => card_automation::run(seed),
        Scenario::RemoteFaults => remote_faults::run(seed),
        Scenario::RemoteHostReboot => remote_host_reboot::run(seed),
        Scenario::GitHubSync => github_sync::run(seed),
        Scenario::ClientPages => client_pages::run(seed),
        Scenario::EnvSync => env_sync::run(seed),
        Scenario::HerdrLifecycle => herdr_lifecycle::run(seed),
        Scenario::Reclaim => reclaim::run(seed),
        Scenario::Notifications => notifications::run(seed),
        Scenario::SchedulesAndBudget => schedules_and_budget::run(seed),
        Scenario::WorkflowFaults => workflow_faults::run(seed),
        Scenario::MultiClientSync => multi_client_sync::run(seed),
        Scenario::TransportAuth => transport_auth::run(seed),
        Scenario::WorkspacesDelivery => workspaces_delivery::run(seed),
        Scenario::ProjectImportExport => project_import_export::run(seed),
        Scenario::SessionsAndAdoption => sessions_and_adoption::run(seed),
        Scenario::ReviewAndEvents => review_and_events::run(seed),
        Scenario::SchedulerCrossContention => scheduler_cross_contention::run(seed),
        Scenario::UiHoverStability => ui_hover_stability::run(seed),
        Scenario::UiPerfAsync => ui_perf_async::run(seed),
        Scenario::AcpLifecycleRecovery => acp_lifecycle_recovery::run(seed),
        Scenario::AcpPersistentPump => acp_persistent_pump::run(seed),
        Scenario::AcpStateMachineAndSteer => acp_state_machine_and_steer::run(seed),
        Scenario::AcpSubagentProtocols => acp_subagent_protocols::run(seed),
        Scenario::AgySwarm => agy_swarm::run(seed),
        Scenario::AskReviewer => ask_reviewer::run(seed),
        Scenario::McpPermissionAndSecurity => mcp_permission_and_security::run(seed),
        Scenario::BotKanbanDecoupling => bot_kanban_decoupling::run(seed),
        Scenario::BotRedesignLifecycle => bot_redesign_lifecycle::run(seed),
        Scenario::ChatLongHistory => chat_long_history::run(seed),
        Scenario::ChatToKanbanDelivery => chat_to_kanban_delivery::run(seed),
        Scenario::MultihostChiefAggregation => multihost_chief_aggregation::run(seed),
        Scenario::MultihostChatFastpath => multihost_chat_fastpath::run(seed),
        Scenario::MultihostUiInteraction => multihost_ui_interaction::run(seed),
        Scenario::UiStuckWritingRecovery => ui_stuck_writing_recovery::run(seed),
        Scenario::UiWireToDomParity => ui_wire_to_dom_parity::run(seed),
        Scenario::MultiHostWebPayload => multi_host_web_payload::run(seed),
        Scenario::WebFlakyReconnectAndStream => web_flaky_reconnect_and_stream::run(seed),
        Scenario::WebGatewayLifecycle => web_gateway_lifecycle::run(seed),
        Scenario::WorkflowBotAcpExecution => workflow_bot_acp_execution::run(seed),
        Scenario::ChannelTelegramLifecycle => channel_telegram_lifecycle::run(seed),
        Scenario::ChannelSecurityAndFormatting => channel_security_and_formatting::run(seed),
        Scenario::ChannelMultiplatformAndAcpMode => channel_multiplatform_and_acp_mode::run(seed),
        Scenario::CodexSubagent => codex_subagent::run(seed),
        Scenario::SubagentSwarmUi => subagent_swarm_ui::run(seed),
        Scenario::TokenUsage => token_usage::run(seed),
        Scenario::WorkbenchAnnotations => workbench_annotations::run(seed),
        Scenario::ChatWorktreeAttribution => chat_worktree_attribution::run(seed),
        Scenario::WorkflowGuardrails => workflow_guardrails::run(seed),
        Scenario::ExhaustiveFsm => exhaustive_fsm::run(seed),
        Scenario::UpgradeMigration => upgrade_migration::run(seed),
        Scenario::PromptSnippets => prompt_snippets::run(seed),
        Scenario::WorkflowQueueTrigger => workflow_queue_trigger::run(seed),
        Scenario::MermaidRender => mermaid_render::run(seed),
        Scenario::BotAutopilotLifecycle => bot_autopilot_lifecycle::run(seed),
        Scenario::Chaos => chaos::run(seed, ops),
    }
}
