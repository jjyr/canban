use super::mobile_ui::Mounted;
use crate::world::SimWorld;
use anyhow::{Context, Result, ensure};
use canban_types::Snapshot;
use canban_ui::{overview, presenter::Ui};
use nsh_core::{
    ApproxTextEngine, Core,
    element::{JsHost, JsIn, JsOwned, JsValue, Local, PropError, Root, TsTypes},
    geometry::size,
    prelude::*,
    time::Clock,
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{Duration, UNIX_EPOCH},
};
use tokio::sync::oneshot;

struct RpcRequest {
    method: &'static str,
    params: Value,
    project: String,
    response: oneshot::Sender<anyhow::Result<Value>>,
}

#[derive(Default)]
struct ProbeState {
    dismissal: Option<bool>,
    requests: VecDeque<RpcRequest>,
}

#[derive(Clone, Default)]
struct ProbeResult(Arc<Mutex<ProbeState>>);

impl PartialEq for ProbeResult {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Local for ProbeResult {}

impl JsValue for ProbeResult {
    fn ts_type(_: &mut TsTypes) -> String {
        "never".into()
    }

    fn from_js(_: JsIn<'_>) -> std::result::Result<Self, PropError> {
        Err(PropError("Rust-only simulation result".into()))
    }

    fn to_js<'a>(&self, _: &'a dyn JsHost) -> std::result::Result<JsOwned<'a>, PropError> {
        Err(PropError("Rust-only simulation result".into()))
    }
}

#[derive(Clone, PartialEq, Props)]
struct LiveActivityProps {
    #[prop(default)]
    snapshot: Prop<Value>,
    #[prop(default)]
    now_ms: Prop<u64>,
    #[prop(default)]
    seed: Prop<u64>,
    #[prop(default)]
    card_key: Prop<String>,
    #[prop(default)]
    result: Prop<ProbeResult>,
}

#[component]
fn LiveActivity(props: LiveActivityProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let ui = Ui::with_clock(move || now_ms);
    ui.utility
        .update(|value| value["preferences"]["inbox_cutoff_minutes"] = json!(360));
    ui.snapshot
        .set(serde_json::from_value(props.snapshot.get_untracked()).expect("simulated snapshot"));
    let key = props.card_key.get_untracked();
    let result = props.result.get_untracked();
    let rpc = result.clone();
    ui.set_rpc_dispatcher(
        canban_types::deterministic_id_gen(props.seed.get_untracked()),
        move |method, params, project| {
            let (response, receive) = oneshot::channel();
            rpc.0.lock().unwrap().requests.push_back(RpcRequest {
                method,
                params,
                project,
                response,
            });
            async move { receive.await? }
        },
    );
    effect(move || {
        let inbox = ui.daily_inbox.get();
        let entry = ui.snapshot.with(|snapshot| {
            snapshot
                .inbox_entries
                .iter()
                .any(|entry| entry.id == key && entry.state == "dismissed")
        });
        let hidden = inbox.done_today_items.iter().any(|item| item.key == key)
            && !inbox.needs_you.iter().any(|item| item.key == key);
        result.0.lock().unwrap().dismissal = entry.then_some(hidden);
    });
    overview::popover(ui)
}

pub(super) fn mark_done(world: &mut SimWorld, snapshot: &Snapshot, card_id: &str) -> Result<Value> {
    let now_ms = world.now_ms();
    let seed = world.trace.seed();
    let sequence = snapshot
        .card_summaries
        .get(card_id)
        .context("Live Activity Card summary missing")?
        .last_event_seq;
    ensure!(
        sequence > 0,
        "Live Activity fixture has no event to mark read"
    );
    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(800.), px(600.)));
    core.set_components(nsh_base::registry());
    let mut snapshot = snapshot.clone();
    snapshot.cards.retain(|card| card.id == card_id);
    snapshot.terminals.retain(|entry| {
        entry
            .agent
            .as_ref()
            .is_some_and(|run| run.card_id == card_id)
    });
    snapshot
        .reminders
        .retain(|reminder| reminder.card_id == card_id);
    let snapshot = json!(snapshot);
    let card_key = format!("card:{card_id}");
    let result = ProbeResult::default();
    let capture = result.clone();
    core.mount_root(&Root::new::<LiveActivity>(move || LiveActivityProps {
        snapshot: snapshot.clone().into(),
        now_ms: now_ms.into(),
        seed: seed.into(),
        card_key: card_key.clone().into(),
        result: capture.clone().into(),
    }));
    let mut mounted = Mounted::default();
    mounted.pump(&mut core, &clock);
    mounted.press(&mut core, &clock, "Mark done")?;
    let mut dismissal_receipt = None;
    let mut read_committed = false;
    loop {
        let request = result.0.lock().unwrap().requests.pop_front();
        let Some(request) = request else {
            break;
        };
        if request.method == "notifications.read" {
            ensure!(
                request.params["card_id"] == card_id && request.params["sequence"] == sequence,
                "Mark done did not acknowledge the displayed Card sequence"
            );
        }
        let response = world.client_call(
            request.method,
            request.params,
            (!request.project.is_empty()).then_some(request.project.as_str()),
        );
        if request.method == "inbox.triage" {
            dismissal_receipt = response.as_ref().ok().cloned();
        }
        if request.method == "notifications.read" {
            read_committed = response.is_ok();
        }
        ensure!(
            request.response.send(response).is_ok(),
            "Live Activity discarded the RPC response"
        );
        mounted.pump(&mut core, &clock);
    }
    let hidden = result
        .0
        .lock()
        .unwrap()
        .dismissal
        .take()
        .context("Mark done did not dismiss the Card")?;
    ensure!(
        hidden && mounted.node("Mark done").is_none(),
        "Mark done did not dismiss the Card from both Inbox and Live Activity"
    );
    ensure!(
        read_committed,
        "Mark done did not commit notifications.read"
    );
    dismissal_receipt.context("Mark done did not commit inbox.triage")
}
