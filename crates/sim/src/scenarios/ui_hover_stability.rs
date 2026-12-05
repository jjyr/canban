//! Mount desktop views and preserve their interaction identity during background updates.
use crate::trace::{EventTrace, record_coverage_hit};
use anyhow::{Context, Result, ensure};
use canban_notifications::GitHubInboxNotification;
use canban_types::{Card, HostConnectionState, HostSummary, Project, ReviewPreview, Snapshot};
use canban_ui::{
    board, card, hosts, inbox, overview, presenter::Ui, review, schedules, utilities, workflows,
};
use nsh_core::{
    ApproxTextEngine, Core, EventKind, EventMask, EventPayload, MountItem, NodeId, element::Root,
    geometry::size, prelude::*, tailwind::state, time::Clock,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, UNIX_EPOCH},
};

pub const COVERAGE: &str = "ui_hover_stability.desktop_background_updates";
const APPLY: &str = "Apply simulated background update";
const PROJECT: &str = "desktop";
const CARD: &str = "review-card";
const ACTIVE_CARD: &str = "active";
const UPDATED_ACTIVE_CARD_TITLE: &str = "Implement worker readiness";
const HEARTBEAT_TERMINAL: &str = "background-terminal";
const WORKFLOW: &str = "nightly.yaml";

macro_rules! fixture {
    ($($tokens:tt)*) => {
        serde_json::from_value(json!($($tokens)*)).expect("desktop fixture")
    };
}

#[derive(Clone, Copy)]
enum Surface {
    Inbox,
    UtilityBar,
    Overview,
    LiveActivity,
    Board,
    Card,
    Schedules,
    Workflows,
    Review,
    Rail,
    Chrome,
}

impl Surface {
    const ALL: [Self; 11] = [
        Self::Inbox,
        Self::UtilityBar,
        Self::Overview,
        Self::LiveActivity,
        Self::Board,
        Self::Card,
        Self::Schedules,
        Self::Workflows,
        Self::Review,
        Self::Rail,
        Self::Chrome,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::Inbox => "Inbox",
            Self::UtilityBar => "Utility Bar",
            Self::Overview => "Overview",
            Self::LiveActivity => "Live Activity",
            Self::Board => "Board",
            Self::Card => "Card",
            Self::Schedules => "Schedules",
            Self::Workflows => "Workflows",
            Self::Review => "Review",
            Self::Rail => "Rail",
            Self::Chrome => "Chrome",
        }
    }

    fn page(self) -> &'static str {
        match self {
            Self::Inbox | Self::Rail | Self::UtilityBar | Self::LiveActivity => "inbox",
            Self::Chrome | Self::Board => "board",
            Self::Overview => "overview",
            Self::Card => "card",
            Self::Schedules => "schedules",
            Self::Workflows => "workflows",
            Self::Review => "review",
        }
    }

    fn mount(self, ui: Ui) -> AnyElement {
        match self {
            Self::Inbox => inbox::screen(ui).into_element(),
            Self::UtilityBar => utilities::bar(ui).into_element(),
            Self::Overview => overview::screen(ui).into_element(),
            Self::LiveActivity => overview::popover(ui).into_element(),
            Self::Board => board::screen(ui).into_element(),
            Self::Card => card::at(ui, CARD.into()).into_element(),
            Self::Schedules => view()
                .flex_1()
                .min_h(px(0.))
                .child(schedules::chrome_bar(ui))
                .child(schedules::screen(ui))
                .into_element(),
            Self::Workflows => view()
                .flex_1()
                .min_h(px(0.))
                .child(workflows::chrome_bar(ui))
                .child(workflows::screen(ui))
                .into_element(),
            Self::Review => review::screen(ui).into_element(),
            Self::Rail => canban_ui::sidebar(ui).into_element(),
            Self::Chrome => view()
                .h(px(42.))
                .flex_row()
                .child(board::chrome_bar(ui))
                .child(hosts::trigger_pill(ui))
                .child(overview::trigger_pill(ui))
                .into_element(),
        }
    }
}

#[derive(Clone, Copy)]
enum Perturbation {
    RuntimeClock,
    UtilityClock,
    Usage,
    Hosts,
    GitHubDetails,
    SnapshotHeartbeat,
    ActiveCardTitle,
}

impl Perturbation {
    const BACKGROUND_UPDATES: [Self; 6] = [
        Self::RuntimeClock,
        Self::UtilityClock,
        Self::Usage,
        Self::Hosts,
        Self::GitHubDetails,
        Self::SnapshotHeartbeat,
    ];

    fn for_surface(surface: Surface) -> impl Iterator<Item = Self> {
        Self::BACKGROUND_UPDATES
            .into_iter()
            .chain(matches!(surface, Surface::Inbox).then_some(Self::ActiveCardTitle))
    }

    fn name(self) -> &'static str {
        match self {
            Self::RuntimeClock => "runtime_clock +5000 ms",
            Self::UtilityClock => "utility_clock +60 s",
            Self::Usage => "usage update",
            Self::Hosts => "hosts heartbeat and RTT",
            Self::GitHubDetails => "unrelated GitHub PR detail",
            Self::SnapshotHeartbeat => "unrelated terminal observed_at",
            Self::ActiveCardTitle => "active Card title",
        }
    }

    fn apply(self, ui: Ui) {
        match self {
            Self::RuntimeClock => ui.runtime_clock.update(|ms| *ms += 5_000),
            Self::UtilityClock => ui.utility_clock.update(|secs| *secs += 60),
            Self::Usage => ui.usage.update(|usage| {
                usage["readings"][0]["windows"][0]["used"] = json!(42);
                usage["readings"][1]["windows"][0]["used"] = json!(36);
            }),
            Self::Hosts => ui.hosts.update(|hosts| {
                hosts[1].last_synced_at = hosts[1].last_synced_at.map(|ms| ms + 5_000);
                if let HostConnectionState::Connected { rtt_ms, .. } = &mut hosts[1].connection {
                    *rtt_ms += 9;
                }
            }),
            Self::GitHubDetails => ui.inbox.github_item_details.update(|details| {
                details.insert(
                    "github:thread:unrelated-pr-404".into(),
                    inbox::GitHubItemDetail {
                        state: "open".into(),
                        body: "A pull request from another repository.".into(),
                        ..Default::default()
                    },
                );
            }),
            Self::SnapshotHeartbeat => ui.snapshot.update(|snapshot| {
                let terminal = snapshot
                    .terminals
                    .iter_mut()
                    .find(|terminal| terminal.id == HEARTBEAT_TERMINAL)
                    .expect("heartbeat terminal");
                let lifecycle = &mut terminal.agent.as_mut().expect("heartbeat agent").lifecycle;
                lifecycle.observed_at = lifecycle.observed_at.map(|ms| ms + 5_000);
            }),
            Self::ActiveCardTitle => ui.snapshot.update(|snapshot| {
                let card = snapshot
                    .cards
                    .iter_mut()
                    .find(|card| card.id == ACTIVE_CARD)
                    .expect("active Card");
                card.title = UPDATED_ACTIVE_CARD_TITLE.into();
            }),
        }
    }
}

#[derive(Clone, PartialEq, Props)]
struct ProbeProps {
    #[prop(default)]
    surface: Prop<u32>,
    #[prop(default)]
    now_ms: Prop<u64>,
}

#[component]
fn HoverProbe(props: ProbeProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let surface = Surface::ALL[props.surface.get_untracked() as usize];
    let now_ms = props.now_ms.get_untracked();
    let ui = Ui::with_clock(move || now_ms);
    ui.page.set(surface.page().into());
    ui.project.set(PROJECT.into());
    if matches!(surface, Surface::Card | Surface::Review) {
        ui.card.set(CARD.into());
    }
    ui.onboarded.set(true);
    ui.snapshot_ready.set(true);
    ui.snapshot.set(snapshot(now_ms));
    // Start just before the minute timer fires so its tick does not expire
    // otherwise unchanged Agent observations in the Inbox projection.
    ui.utility_clock.set(now_ms / 1_000 - 55);
    ui.hosts.set(vec![
        host("local", "Desktop", now_ms),
        host("remote", "Build host", now_ms),
    ]);
    ui.usage.set(json!({"readings": [
        {"provider": "codex", "account": "engineering", "windows": [
            {"name": "Weekly", "used": 41, "resets_at": "2026-07-27T12:02:00Z"}
        ]},
        {"provider": "claude", "account": "engineering", "windows": [
            {"name": "Session", "used": 35, "resets_at": "2026-07-27T12:45:00Z"}
        ]}
    ]}));
    ui.utility
        .update(|utility| utility["preferences"]["inbox_cutoff_minutes"] = json!(360));
    ui.github.gh_status.set(json!({"state": "connected"}));
    ui.inbox
        .github_notifications
        .set(github_notifications(now_ms));
    ui.inbox.expanded_stacks.update(|stacks| {
        stacks.insert("earlier-carryover-stack".into());
    });
    ui.inbox.expanded_github_items.update(|items| {
        items.insert("github:thread:today".into());
    });
    ui.inbox.github_item_details.update(|details| {
        details.insert(
            "github:thread:today".into(),
            inbox::GitHubItemDetail {
                state: "open".into(),
                body: "Adds a health indicator for the worker.".into(),
                ..Default::default()
            },
        );
    });
    if matches!(surface, Surface::Workflows) {
        ui.workflows.drafts.update(|drafts| {
            drafts.insert(
                PROJECT.into(),
                workflows::Draft {
                    base: json!({"sources": [{"filename": WORKFLOW, "source": WORKFLOW_YAML}]}),
                    sources: BTreeMap::from([(WORKFLOW.into(), WORKFLOW_YAML.into())]),
                    selected: WORKFLOW.into(),
                },
            );
        });
    }
    if matches!(surface, Surface::Review) {
        ui.review.set(Some(review_preview()));
    }

    let step = stored(0_usize);
    view()
        .size_full()
        .child(view().absolute().label(APPLY).on_press(move |_: &()| {
            let i = step.get();
            Perturbation::for_surface(surface)
                .nth(i)
                .expect("fixture perturbation")
                .apply(ui);
            step.replace(i + 1);
        }))
        .child(surface.mount(ui))
}

const WORKFLOW_YAML: &str = r#"
schema: 13
id: nightly
name: Nightly checks
on:
  nightly:
    event: schedule
    cron: "0 13 * * *"
    timezone: UTC
    start_at: checks
steps:
  - id: checks
    name: Check worker
    run: cargo check
"#;

fn snapshot(now_ms: u64) -> Snapshot {
    let mut review_card = fixture_card(
        CARD,
        PROJECT,
        17,
        "Review worker changes",
        "review",
        now_ms - 9_000,
    );
    review_card.worktree = Some("/sim/desktop-review".into());
    review_card.branch = Some("worker-changes".into());
    review_card.human_gate = Some(fixture!({"reason": "Review required"}));
    let mut shipped = fixture_card(
        "shipped",
        PROJECT,
        16,
        "Ship health telemetry",
        "review",
        now_ms - 60_000,
    );
    shipped.resolution = Some(fixture!({
        "resolved_at": now_ms - 10_000, "kind": "merged", "actor": "Maintainer"
    }));
    Snapshot {
        projects: vec![
            project(PROJECT, "Desktop"),
            project("background", "Background"),
        ],
        cards: vec![
            review_card,
            fixture_card(
                ACTIVE_CARD,
                PROJECT,
                18,
                "Implement worker health",
                "develop",
                now_ms - 600_000,
            ),
            fixture_card(
                "earlier",
                PROJECT,
                15,
                "Investigate worker retries",
                "backlog",
                now_ms - 86_400_000,
            ),
            shipped,
            fixture_card(
                "background-card",
                "background",
                1,
                "Maintain build host",
                "develop",
                now_ms - 300_000,
            ),
        ],
        card_summaries: BTreeMap::from([(
            CARD.into(),
            fixture!({
                "last_event_seq": 3, "reply_count": 1, "last_activity_at": now_ms - 8_000,
            }),
        )]),
        reminders: vec![fixture!({
            "id": "review-required", "project_id": PROJECT, "card_id": CARD,
            "message": "Ready for human review", "unread": true, "pending": true,
            "sequence": 3, "created_at": now_ms - 8_000,
        })],
        terminals: vec![
            agent_terminal("active-terminal", PROJECT, ACTIVE_CARD, "codex", now_ms),
            agent_terminal(
                HEARTBEAT_TERMINAL,
                "background",
                "background-card",
                "claude",
                now_ms,
            ),
        ],
        workflow_sources: vec![fixture!({
            "id": "workflow-source", "project_id": PROJECT, "filename": WORKFLOW,
            "workflow_id": "nightly", "revision": 1, "hash": "nightly-v1",
            "revision_id": "nightly-v1", "enabled": true,
            "rules": {"nightly": {"event":"schedule", "cron":"0 13 * * *",
                                  "timezone":"UTC", "start_at":"checks"}},
        })],
        schedule_states: vec![fixture!({
            "id": "nightly-schedule", "project_id": PROJECT, "workflow_id": "nightly",
            "workflow_name": "Nightly checks", "filename": WORKFLOW, "rule_id": "nightly",
            "cron": "0 13 * * *", "timezone": "UTC", "creates_card": false, "enabled": true,
            "last_scheduled_at": now_ms - 3_600_000, "next_run_at": now_ms + 3_600_000,
            "last_run_id": "nightly-run", "run_count": 1, "updated_at": now_ms - 3_600_000,
        })],
        scheduled_runs: vec![fixture!({
            "id": "nightly-run", "schedule_id": "nightly-schedule", "project_id": PROJECT,
            "workflow_id": "nightly", "workflow_name": "Nightly checks", "filename": WORKFLOW,
            "rule_id": "nightly", "cron": "0 13 * * *", "number": 1,
            "trigger_kind": "cron", "creates_card": false, "state": "completed",
            "summary": "Worker checks passed", "scheduled_at": now_ms - 3_600_000,
            "started_at": now_ms - 3_600_000, "completed_at": now_ms - 3_590_000,
            "updated_at": now_ms - 3_590_000,
        })],
        ..Snapshot::default()
    }
}

fn project(id: &str, name: &str) -> Project {
    Project {
        id: id.into(),
        name: name.into(),
        directory: format!("/sim/{id}"),
        target_branch: Some("main".into()),
        workflow: Default::default(),
        created_at: 1,
        github: None,
        detected_github: None,
        github_disconnected: false,
        delivery_mode: Default::default(),
        agent_overrides: BTreeMap::new(),
        tags: Vec::new(),
    }
}

fn fixture_card(
    id: &str,
    project: &str,
    number: u64,
    title: &str,
    stage: &str,
    created_at: u64,
) -> Card {
    fixture!({
        "id": id, "project_id": project, "number": number, "title": title,
        "body": "Check the worker behavior and verify the change before delivery.",
        "stage": stage, "revision": 2, "created_at": created_at,
    })
}

fn agent_terminal(
    id: &str,
    project: &str,
    card_id: &str,
    engine: &str,
    now_ms: u64,
) -> canban_types::TerminalEntry {
    fixture!({
        "id": id, "number": 1, "conversation_id": id, "created_at": now_ms - 120_000,
        "name": canban_types::friendly_agent_engine(engine),
        "agent_engine": engine,
        "agent": {
            "id": id, "project_id": project, "card_id": card_id,
            "state": "running", "stage": "develop", "terminal": id, "core_id": "sim-core",
            "connection_state": "connected", "cwd": format!("/sim/{project}"),
            "profile": {"id": "developer"},
            "started_at": now_ms - 120_000, "lifecycle": {"observed_at": now_ms - 20_000},
            "observed": {"state": "running", "status": {"state": "working"}},
        },
    })
}

fn host(id: &str, name: &str, now_ms: u64) -> HostSummary {
    fixture!({
        "id": id, "name": name, "is_local": id == "local",
        "transport_label": if id == "local" {"Local"} else {"SSH"},
        "endpoint_label": name, "active_agents": 1, "max_agents": 3, "project_count": 1,
        "connection": {"state":"connected", "rtt_ms":12}, "last_synced_at": now_ms - 5000,
    })
}

fn github_notifications(now_ms: u64) -> Vec<GitHubInboxNotification> {
    [
        (
            "today",
            21,
            "Expose worker health",
            "comment",
            now_ms - 60_000,
        ),
        (
            "older",
            19,
            "Tune worker retries",
            "comment",
            now_ms - 86_400_000,
        ),
    ]
    .into_iter()
    .map(
        |(id, number, title, reason, updated_at_ms)| GitHubInboxNotification {
            thread_id: id.into(),
            repository: "fixtures/desktop".into(),
            kind: "pr".into(),
            number: Some(number),
            title: title.into(),
            reason: reason.into(),
            unread: true,
            updated_at_ms,
            url: format!("https://github.com/fixtures/desktop/pull/{number}"),
            ..Default::default()
        },
    )
    .collect()
}

fn review_preview() -> ReviewPreview {
    fixture!({
        "card_id": CARD, "revision": 2, "target_branch": "main", "target_head": "base",
        "card_head": "head", "source_branch": "worker-changes", "worktree": "/sim/desktop-review",
        "files": ["src/worker.rs"],
        "patch": "diff --git a/src/worker.rs b/src/worker.rs\n--- a/src/worker.rs\n+++ b/src/worker.rs\n@@ -1 +1 @@\n-fn health() -> bool { false }\n+fn health() -> bool { true }\n",
        "truncated": false, "dirty": false, "conflicts": [], "token": "review-token", "merge_allowed": true,
    })
}

#[derive(Default)]
struct Node {
    label: Option<String>,
    text: String,
    events: EventMask,
    states: u16,
    parent: Option<NodeId>,
}

impl Node {
    fn hoverable(&self) -> bool {
        self.states & state::HOVERED != 0
    }

    fn interactive(&self) -> bool {
        self.label.as_deref() != Some(APPLY)
            && (self.hoverable() || self.events.contains(EventKind::Press))
    }
}

#[derive(Default)]
struct Mounted {
    nodes: BTreeMap<NodeId, Node>,
    order: Vec<NodeId>,
}

#[derive(Default)]
struct Changes {
    created: Vec<NodeId>,
    detached: Vec<NodeId>,
    deleted: Vec<NodeId>,
    hover_tracking_lost: BTreeSet<NodeId>,
}

impl Mounted {
    fn pump(&mut self, core: &mut Core<ApproxTextEngine>, clock: &Clock) -> Result<Changes> {
        let mut changes = Changes::default();
        for _ in 0..32 {
            clock.advance_to(clock.now() + Duration::from_millis(16));
            core.run_frame(clock.now());
            core.run_component_tasks();
            let Some(batch) = core.commit() else {
                if !core.wants_frame() {
                    return Ok(changes);
                }
                continue;
            };
            for item in batch.items {
                match item {
                    MountItem::TreeOrder(order) => self.order = order,
                    MountItem::Create { id, .. } => {
                        changes.created.push(id);
                        self.nodes.insert(id, Node::default());
                    }
                    MountItem::Remove { id } => {
                        changes.detached.push(id);
                        self.nodes.entry(id).or_default().parent = None;
                    }
                    MountItem::Delete { id } => {
                        changes.deleted.push(id);
                        self.nodes.remove(&id);
                    }
                    MountItem::Insert { child, parent, .. } => {
                        self.nodes.entry(child).or_default().parent = Some(parent);
                    }
                    MountItem::TrackStates { id, states } => {
                        let node = self.nodes.entry(id).or_default();
                        // NSH forgets reported state bits as soon as they stop being tracked.
                        if node.hoverable() && states & state::HOVERED == 0 {
                            changes.hover_tracking_lost.insert(id);
                        }
                        node.states = states;
                    }
                    MountItem::Events { id, events } => {
                        self.nodes.entry(id).or_default().events = events;
                    }
                    MountItem::ViewProps { id, props } => {
                        self.nodes.entry(id).or_default().label =
                            props.accessibility.label.as_ref().map(ToString::to_string);
                    }
                    MountItem::AccessibilityLabel { id, label } => {
                        self.nodes.entry(id).or_default().label =
                            label.as_ref().map(ToString::to_string);
                    }
                    MountItem::Text { id, text, .. } => {
                        self.nodes
                            .entry(id)
                            .or_default()
                            .text
                            .clone_from(&text.text);
                    }
                    _ => {}
                }
            }
        }
        anyhow::bail!("headless mount did not settle within 32 manual frames")
    }

    fn has_text(&self, expected: &str) -> bool {
        self.nodes.values().any(|node| node.text == expected)
    }

    fn controls(&self) -> BTreeMap<NodeId, String> {
        let mut names = BTreeMap::new();
        for &id in &self.order {
            if let Some(node) = self.nodes.get(&id)
                && node.interactive()
                && let Some(label) = &node.label
            {
                names.insert(id, label.clone());
            }
        }
        // Text buttons can expose their name as a child text node instead of a label.
        // Walk the native tree in order and use the first readable text owned by each control.
        for id in &self.order {
            let Some(node) = self.nodes.get(id) else {
                continue;
            };
            let text = node.text.trim();
            if !text.chars().any(char::is_alphabetic) {
                continue;
            }
            let mut ancestor = Some(*id);
            while let Some(id) = ancestor {
                let Some(node) = self.nodes.get(&id) else {
                    break;
                };
                if node.interactive() {
                    names.entry(id).or_insert_with(|| text.to_owned());
                    break;
                }
                ancestor = node.parent;
            }
        }
        for &id in &self.order {
            if self.nodes.get(&id).is_some_and(Node::interactive) {
                names
                    .entry(id)
                    .or_insert_with(|| "Unlabelled control".into());
            }
        }
        names
    }
}

pub(super) fn run(seed: u64) -> Result<u64> {
    // Noon UTC, away from the 06:00 Inbox cutoff.
    let now_ms = 1_785_153_600_000 + seed % 1_000;
    let mut trace = EventTrace::new(seed, "ui_hover_stability");
    let mut steps = Vec::new();
    let mut violations = Vec::new();
    let mut setup_errors = Vec::new();
    for (index, surface) in Surface::ALL.into_iter().enumerate() {
        if let Err(error) = inspect_surface(
            index,
            surface,
            now_ms,
            &mut trace,
            &mut steps,
            &mut violations,
        ) {
            setup_errors.push(format!("{}: {error:#}", surface.name()));
        }
    }
    ensure!(
        violations.is_empty() && setup_errors.is_empty(),
        "UI hover stability: {} violations, {} setup errors\n{}",
        violations.len(),
        setup_errors.len(),
        serde_json::to_string_pretty(&json!({
            "seed": seed, "steps": steps, "violations": violations, "setup_errors": setup_errors,
        }))?
    );
    record_coverage_hit(COVERAGE);
    Ok(trace.digest())
}

fn inspect_surface(
    index: usize,
    surface: Surface,
    now_ms: u64,
    trace: &mut EventTrace,
    steps: &mut Vec<Value>,
    violations: &mut Vec<Value>,
) -> Result<()> {
    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(1440.), px(1800.)));
    core.set_components(nsh_base::registry());
    core.set_tree_order_tracking(true);
    core.mount_root(&Root::new::<HoverProbe>(move || ProbeProps {
        surface: (index as u32).into(),
        now_ms: now_ms.into(),
    }));
    let mut mounted = Mounted::default();
    mounted.pump(&mut core, &clock).context("initial mount")?;
    let driver = mounted
        .nodes
        .iter()
        .find_map(|(&id, node)| (node.label.as_deref() == Some(APPLY)).then_some(id))
        .context("missing background update driver")?;
    validate_fixture(surface, &mounted)?;

    for (step, perturbation) in Perturbation::for_surface(surface).enumerate() {
        let mut before = mounted.controls();
        if matches!(perturbation, Perturbation::ActiveCardTitle) {
            // Active Work can rebuild for a change to its own content.
            before.retain(|_, label| label == "Earlier" || label == "Mark read");
            ensure!(
                before.values().any(|label| label == "Earlier"),
                "missing Earlier control"
            );
        }
        let mut hovered = BTreeSet::new();
        for &id in before.keys() {
            if mounted.nodes[&id].hoverable() {
                core.set_states(id, state::HOVERED);
                hovered.insert(id);
            }
        }
        ensure!(
            !hovered.is_empty(),
            "no hoverable controls before {}",
            perturbation.name()
        );
        let arming = mounted
            .pump(&mut core, &clock)
            .context("set hover states")?;
        ensure!(
            hovered.iter().all(|id| !arming.deleted.contains(id)
                && !arming.detached.contains(id)
                && !arming.hover_tracking_lost.contains(id)),
            "setting hover invalidated a target before {}",
            perturbation.name(),
        );
        ensure!(
            core.component_event(driver, EventKind::Press, &EventPayload::None),
            "background update driver did not receive {}",
            perturbation.name(),
        );
        let changes = mounted
            .pump(&mut core, &clock)
            .with_context(|| perturbation.name())?;
        let expected_text: &[&str] = match (surface, perturbation) {
            (Surface::Inbox, Perturbation::ActiveCardTitle) => &[UPDATED_ACTIVE_CARD_TITLE],
            (Surface::Inbox, Perturbation::Usage) => &["Claude 36% · Codex 42%"],
            (Surface::UtilityBar, Perturbation::UtilityClock) => &["41% · 2m", "35% · 45m"],
            (Surface::UtilityBar, Perturbation::Usage) => &["42% · 2m", "36% · 45m"],
            _ => &[],
        };
        for label in expected_text {
            ensure!(
                mounted.has_text(label),
                "{} did not render {label:?} after {}",
                surface.name(),
                perturbation.name(),
            );
        }
        let after = mounted.controls();
        let start = violations.len();
        for (&id, label) in &before {
            let deleted = changes.deleted.contains(&id);
            let detached = changes.detached.contains(&id);
            let recreated = changes.created.contains(&id);
            let missing = !after.contains_key(&id);
            let hover_lost = hovered.contains(&id) && changes.hover_tracking_lost.contains(&id);
            if deleted || detached || recreated || missing || hover_lost {
                let replacements = after
                    .iter()
                    .filter_map(|(&new_id, new_label)| {
                        (new_id != id && label == new_label && changes.created.contains(&new_id))
                            .then_some(new_id)
                    })
                    .collect::<Vec<_>>();
                violations.push(json!({
                    "surface": surface.name(), "perturbation": perturbation.name(),
                    "label": label, "node_id": id, "deleted": deleted, "detached": detached,
                    "recreated_with_same_id": recreated, "control_missing": missing,
                    "was_hovered": hovered.contains(&id), "hover_tracking_lost": hover_lost,
                    "replacement_candidates": replacements,
                }));
            }
        }
        let stats = json!({
            "surface": surface.name(), "perturbation": perturbation.name(),
            "controls": before.len(), "hovered": hovered.len(),
            "create": changes.created.len(), "remove": changes.detached.len(),
            "delete": changes.deleted.len(), "violations": violations.len() - start,
        });
        trace.record_actor(
            step as u64,
            now_ms,
            surface.name(),
            "background update",
            stats.to_string(),
        );
        steps.push(stats);
    }
    Ok(())
}

fn validate_fixture(surface: Surface, mounted: &Mounted) -> Result<()> {
    let text: &[&str] = match surface {
        Surface::Inbox => &[
            "Earlier",
            "Needs Action",
            "Active Work",
            "GitHub & PRs",
            "Scheduled Runs",
            "Shipped Today",
        ],
        Surface::Board => &["Implement worker health"],
        Surface::Card => &["Review worker changes"],
        Surface::Schedules => &["Nightly checks / nightly"],
        Surface::Workflows => &[WORKFLOW],
        Surface::Review => &["worker.rs"],
        Surface::Overview => &["Overview"],
        _ => &[],
    };
    for label in text {
        ensure!(
            mounted.has_text(label),
            "fixture did not render text {label:?}",
        );
    }
    let expected: &[&str] = match surface {
        Surface::Inbox => &["Earlier", "Mark read"],
        Surface::UtilityBar => &[
            "Refresh Codex subscription usage",
            "Refresh Claude subscription usage",
        ],
        Surface::LiveActivity => &["Close Live Activity", "Mark done"],
        Surface::Rail => &["Inbox · Today", "Board", "Schedules"],
        Surface::Schedules => &["Run now"],
        _ => &[],
    };
    let controls = mounted.controls();
    for label in expected {
        ensure!(
            controls.iter().any(|(id, name)| (name == label
                || name
                    .strip_prefix(label)
                    .is_some_and(|suffix| suffix.starts_with(" · ")))
                && mounted.nodes[id].hoverable()),
            "fixture did not render hoverable {label:?}; found {controls:?}",
        );
    }
    Ok(())
}
