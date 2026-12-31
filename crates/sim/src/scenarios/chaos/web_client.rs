//! Full-stack `WebClientEngine` participant under randomized Chaos DST.
//!
//! Owns simulated browser storage, WebSocket flaps, quota recovery, session revocation/re-pairing,
//! and strict quiescent convergence checks against `AppServer` SQLite.

use super::{WEB_CHAOS_THEMES, WebChaosOp, check_expected_chaos_err, host_is_connected};
use crate::{
    scenarios::ui_harness::MountedProbeSession,
    ui_probe::SimPropHandle,
    web_sim::{SimHttpFault, SimWebEngineHandle, SimWebHost, SimWebStorage},
    world::{PRIMARY_CLIENT, SimWorld},
};
use anyhow::{Context, Result, ensure};
use canban_types::{
    ChatContentPart, ChatMessage, ChatMessageStatus, ChatSenderKind, GLOBAL_PROJECT_ID,
    MAIN_THREAD_ID, MAX_MESSAGES_PER_THREAD, Snapshot,
};
use canban_ui::{
    chats::state::{AcpRuntimesState, ThreadMessagesState},
    mobile::{self, MobileState},
    presenter::Ui,
    web_engine::{
        WEB_CHAT_CACHE_STORAGE_KEY, WEB_CHAT_OUTBOX_STORAGE_KEY, WEB_DEVICE_PREFS_STORAGE_KEY,
        WEB_SESSION_PREFS_STORAGE_KEY, WS_CLOSE_SESSION_REVOKED, WS_PING_PROBE_TIMEOUT_MS,
        WebHost as _, WsAction, restore_project_from_prefs,
    },
};
use nsh_core::{element::Root, prelude::*};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};
use tokio::sync::oneshot;

type MobileReopenRpcReq = (&'static str, Value, oneshot::Sender<Result<Value>>);
type MobileReopenAct = Box<dyn FnOnce(Ui, MobileState) + Send>;

#[derive(Default)]
struct MobileReopenDriverState {
    next: Option<MobileReopenAct>,
    requests: VecDeque<MobileReopenRpcReq>,
}
type MobileReopenDriver = SimPropHandle<MobileReopenDriverState>;

#[derive(Clone, PartialEq, Props)]
struct MobileReopenProbeProps {
    #[prop(default)]
    snapshot: Prop<Value>,
    #[prop(default)]
    cached_messages: Prop<Value>,
    #[prop(default)]
    cached_highwater: Prop<u64>,
    #[prop(default)]
    now_ms: Prop<u64>,
    #[prop(default)]
    driver: Prop<MobileReopenDriver>,
}

#[component]
fn MobileReopenProbe(props: MobileReopenProbeProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now_ms = props.now_ms.get_untracked();
    let driver = props.driver.get_untracked();
    let ui = Ui::with_clock(move || now_ms);
    let state = MobileState::new();
    let req_driver = driver.clone();
    ui.set_rpc_dispatcher(
        canban_types::deterministic_id_gen(2026),
        move |method, params, _project| {
            let (tx, rx) = oneshot::channel();
            req_driver.lock().requests.push_back((method, params, tx));
            async move { rx.await? }
        },
    );
    let snapshot: Snapshot =
        serde_json::from_value(props.snapshot.get_untracked()).expect("mobile reopen snapshot");
    let cached_msgs: Vec<ChatMessage> =
        serde_json::from_value(props.cached_messages.get_untracked())
            .expect("mobile reopen cached messages");
    let cached_hw = props.cached_highwater.get_untracked();
    let hosts = snapshot.client.host_summaries.values().cloned().collect();
    batch(move || {
        ui.narrow.set(true);
        ui.runtime_clock.set(now_ms);
        ui.apply_hosts(hosts);
        ui.snapshot.set(snapshot);
        ui.snapshot_ready.set(true);
        let mut runtimes = AcpRuntimesState::fallback_preview();
        runtimes.loaded = true;
        ui.chats.acp_runtimes.set(runtimes);
        ui.chats.threads.update(|map| {
            map.insert(
                MAIN_THREAD_ID.to_owned(),
                ThreadMessagesState {
                    messages: cached_msgs,
                    loading: false,
                    initialized: true,
                    highwater_sequence: cached_hw,
                    has_more_before: false,
                    loading_older: false,
                    history_expanded: false,
                    error: String::new(),
                },
            );
        });
    });

    view()
        .size_full()
        .child(
            view()
                .absolute()
                .label("__mob_reopen_act")
                .on_press(move |_: &()| {
                    let action = driver
                        .lock()
                        .next
                        .take()
                        .expect("queued mobile reopen action");
                    action(ui, state);
                }),
        )
        .child(mobile::screen(ui, state))
}

pub(super) struct ChaosWebClient {
    server_key: &'static str,
    seed: u64,
    storage: SimWebStorage,
    host: SimWebHost,
    actor: SimWebEngineHandle,
    expected_theme: String,
    expected_last_project: Option<String>,
    committed_client_keys: BTreeSet<String>,
    quota_tested: bool,
    session_isolation_tested: bool,
}

impl ChaosWebClient {
    pub(super) fn new(world: &mut SimWorld, server_key: &'static str, seed: u64) -> Result<Self> {
        ensure!(
            world.server(server_key).is_some(),
            "missing web chaos server {server_key}"
        );
        let storage = SimWebStorage::new();
        let host = SimWebHost::for_turmoil(world, server_key, storage.clone(), world.now_ms());
        let actor = SimWebEngineHandle::spawn(world, host.clone())?;
        actor.run(world, 15_000, |engine| async move {
            engine.set_chat_send_trigger_turn(Some(false));
            Ok(())
        })?;

        let mut client = Self {
            server_key,
            seed,
            storage,
            host,
            actor,
            expected_theme: WEB_CHAOS_THEMES[0].to_owned(),
            expected_last_project: None,
            committed_client_keys: BTreeSet::new(),
            quota_tested: false,
            session_isolation_tested: false,
        };
        let paired = client.pair_fresh_session(world, "Sim Chaos Mobile Web")?;
        ensure!(
            paired.is_some(),
            "initial chaos web pairing failed for {server_key}"
        );
        Ok(client)
    }

    fn desktop_can_reach(&self, world: &SimWorld) -> bool {
        if world.client_named(PRIMARY_CLIENT).is_none() {
            return false;
        }
        let client_hid = world.client_host_id_for_server(self.server_key);
        client_hid == "local" || host_is_connected(world, PRIMARY_CLIENT, client_hid)
    }

    fn sync_clock_and_server(&mut self, world: &SimWorld) -> Result<bool> {
        if world.server(self.server_key).is_none() {
            return Ok(false);
        }
        let next_now = self.host.now_ms().max(world.now_ms());
        self.host.set_now_ms(next_now);
        Ok(true)
    }

    fn pair_fresh_session(&mut self, world: &mut SimWorld, label: &str) -> Result<Option<String>> {
        if !self.desktop_can_reach(world) {
            return Ok(None);
        }
        let client_host_id = world.client_host_id_for_server(self.server_key).to_owned();
        let Some(created) = check_expected_chaos_err(
            "web.pair.create",
            world.client_call(
                "web.pair.create",
                json!({
                    "host_id": client_host_id,
                    "ttl_secs": 3600,
                }),
                None,
            ),
        )?
        else {
            return Ok(None);
        };
        let pair_code = created["code"]
            .as_str()
            .context("web.pair.create missing code")?
            .to_owned();
        self.host.set_online(true);
        let label = label.to_owned();
        let status = self.actor.run(world, 20_000, move |engine| async move {
            engine
                .auth_pair(&pair_code, &label)
                .await
                .map_err(|e| anyhow::anyhow!("chaos web auth_pair failed: {e}"))
        })?;
        ensure!(
            status.authenticated && status.session_id.is_some(),
            "chaos web auth_pair returned unauthenticated status: {status:?}"
        );
        Ok(status.session_id)
    }

    fn ensure_authenticated(&mut self, world: &mut SimWorld) -> Result<bool> {
        let authed = self.actor.run(world, 15_000, |engine| async move {
            Ok(engine.is_authenticated())
        })?;
        if !authed {
            if self
                .pair_fresh_session(world, "Sim Chaos Re-pair")?
                .is_none()
            {
                return Ok(false);
            }
            self.expected_last_project = None;
        }
        Ok(true)
    }

    fn reload_client(&mut self, world: &mut SimWorld) -> Result<()> {
        let next_host = self.host.spawn_tab();
        let next_actor = SimWebEngineHandle::spawn(world, next_host.clone())?;
        next_actor.run(world, 15_000, |engine| async move {
            engine.set_chat_send_trigger_turn(Some(false));
            Ok(())
        })?;
        self.host = next_host;
        self.actor = next_actor;
        Ok(())
    }

    fn advance_host_to_wakeup(&self, world: &mut SimWorld) -> Result<()> {
        if let Some(wakeup) = self.actor.run(world, 15_000, |engine| async move {
            Ok(engine.next_outbox_wakeup_ms())
        })? {
            let target = wakeup.max(self.host.now_ms()).saturating_add(1);
            self.host.set_now_ms(target);
        }
        Ok(())
    }

    pub(super) fn execute_op(&mut self, world: &mut SimWorld, op: &WebChaosOp) -> Result<()> {
        if !self.sync_clock_and_server(world)? {
            return Ok(());
        }
        self.storage.set_byte_quota(None);
        self.host.set_online(true);
        if !self.ensure_authenticated(world)? {
            return Ok(());
        }

        match op {
            WebChaosOp::SwitchProject { project_pick } => {
                // [B-ORACLE] Read server project list to pick a valid target project ID.
                let Some(srv) = world.server(self.server_key) else {
                    return Ok(());
                };
                let snap = srv.snapshot()?;
                let mut candidates: Vec<String> =
                    snap.projects.iter().map(|p| p.id.clone()).collect();
                candidates.push(GLOBAL_PROJECT_ID.to_owned());
                candidates.sort();
                candidates.dedup();
                let target_pid = candidates[*project_pick % candidates.len()].clone();

                let rpc_before = self.host.rpc_call_count("utilities.configure");
                let pid_req = target_pid.clone();
                let configured = self.actor.run(world, 15_000, move |engine| async move {
                    engine
                        .call_routed("utilities.configure", json!({ "last_project": pid_req }))
                        .await
                        .map_err(|e| anyhow::anyhow!("chaos web switch project failed: {e}"))
                })?;
                ensure!(
                    configured["preferences"]["last_project"].as_str() == Some(target_pid.as_str()),
                    "chaos web utilities.configure did not persist last_project={target_pid}: {configured}"
                );
                ensure!(
                    self.host.rpc_call_count("utilities.configure") == rpc_before,
                    "chaos web utilities.configure must remain device/session local and never hit /api/rpc"
                );
                ensure!(
                    self.storage
                        .get_raw(WEB_SESSION_PREFS_STORAGE_KEY)
                        .is_some_and(|raw| raw.contains(&target_pid)),
                    "chaos web SimWebStorage missing persisted last_project={target_pid}"
                );
                self.expected_last_project = Some(target_pid.clone());

                // Reload client on `"web-client"` LocalSet and verify `last_project` + `theme`
                // restore cleanly over real cross-host `turmoil` TCP + SimWebStorage.
                self.reload_client(world)?;
                let projects_for_restore = snap.projects.clone();
                let (auth_status, state_val) =
                    self.actor.run(world, 20_000, |reloaded| async move {
                        let s = reloaded
                            .auth_session()
                            .await
                            .map_err(|e| anyhow::anyhow!("chaos web reload auth_session: {e}"))?;
                        let v = reloaded
                            .call_routed("utilities.state", json!({}))
                            .await
                            .map_err(|e| {
                                anyhow::anyhow!("chaos web reload utilities.state: {e}")
                            })?;
                        Ok((s, v))
                    })?;
                ensure!(
                    auth_status.authenticated,
                    "reloaded chaos web client lost session after project switch"
                );
                ensure!(
                    state_val["preferences"]["last_project"].as_str() == Some(target_pid.as_str())
                        && state_val["preferences"]["theme"].as_str()
                            == Some(self.expected_theme.as_str()),
                    "reloaded chaos web prefs mismatch (expected project={target_pid}, theme={}): {state_val}",
                    self.expected_theme
                );
                if target_pid != GLOBAL_PROJECT_ID {
                    let restored = restore_project_from_prefs(&projects_for_restore, &state_val);
                    ensure!(
                        restored.as_deref() == Some(target_pid.as_str()),
                        "restore_project_from_prefs returned {restored:?}, expected {target_pid}"
                    );
                }
                world.hit("chaos.web.switch_project_reload");
            }
            WebChaosOp::ThemeConfigure { theme_idx } => {
                let mut idx = *theme_idx % WEB_CHAOS_THEMES.len();
                if WEB_CHAOS_THEMES[idx] == self.expected_theme {
                    idx = (idx + 1) % WEB_CHAOS_THEMES.len();
                }
                let theme = WEB_CHAOS_THEMES[idx];
                let Some(cookie) = self.host.cookie_token() else {
                    return Ok(());
                };
                // Fetch server-side desktop.json preferences over real cross-host `turmoil` TCP HTTP.
                let host_state_before =
                    world.web_rpc(self.server_key, &cookie, "utilities.state", json!({}))?;
                let rpc_before = self.host.rpc_call_count("utilities.configure");
                let configured = self.actor.run(world, 15_000, move |engine| async move {
                    engine
                        .call_routed("utilities.configure", json!({ "theme": theme }))
                        .await
                        .map_err(|e| anyhow::anyhow!("chaos web theme configure failed: {e}"))
                })?;
                ensure!(
                    configured["preferences"]["theme"].as_str() == Some(theme),
                    "chaos web theme configure mismatch: {configured}"
                );
                ensure!(
                    self.host.rpc_call_count("utilities.configure") == rpc_before,
                    "chaos web theme configure hit /api/rpc"
                );
                let host_state_after =
                    world.web_rpc(self.server_key, &cookie, "utilities.state", json!({}))?;
                ensure!(
                    host_state_before["preferences"] == host_state_after["preferences"],
                    "chaos web utilities.configure mutated host desktop.json! before={host_state_before} after={host_state_after}"
                );
                ensure!(
                    self.storage
                        .get_raw(WEB_DEVICE_PREFS_STORAGE_KEY)
                        .is_some_and(|raw| raw.contains(theme)),
                    "chaos web device theme missing from SimWebStorage"
                );
                self.expected_theme = theme.to_owned();
                world.hit("chaos.web.theme_device_local");
            }
            WebChaosOp::SendChat { fault_kind, tag } => {
                let content = format!("Chaos web chat seed={} tag={tag}", self.seed);
                let host = self.host.clone();
                let storage = self.storage.clone();
                let key = match fault_kind % 4 {
                    0 => self.actor.run(world, 20_000, move |engine| async move {
                        let k = engine
                            .enqueue_chat_send(MAIN_THREAD_ID.to_owned(), content, false)
                            .await;
                        let (acked, _, _) = engine.flush_outbox_once().await;
                        ensure!(
                            acked >= 1 && engine.outbox_len() == 0,
                            "clean online WebSendChat failed to flush (acked={acked}, rem={})",
                            engine.outbox_len()
                        );
                        Ok(k)
                    })?,
                    1 => self.actor.run(world, 20_000, move |engine| async move {
                        host.set_online(false);
                        let k = engine
                            .enqueue_chat_send(MAIN_THREAD_ID.to_owned(), content, false)
                            .await;
                        ensure!(
                            storage.get_raw(WEB_CHAT_OUTBOX_STORAGE_KEY).is_some()
                                && engine.outbox_len() >= 1,
                            "offline WebSendChat did not persist outbox item"
                        );
                        host.set_online(true);
                        let (acked, _, _) = engine.flush_outbox_once().await;
                        ensure!(
                            acked >= 1 && engine.outbox_len() == 0,
                            "offline->online WebSendChat failed to drain (acked={acked}, rem={})",
                            engine.outbox_len()
                        );
                        Ok(k)
                    })?,
                    2 => {
                        let k = self.actor.run(world, 20_000, move |engine| async move {
                            host.queue_fault(
                                "chat.send",
                                SimHttpFault::SyntheticStatus(503, "simulated 503".into()),
                            );
                            let k = engine
                                .enqueue_chat_send(MAIN_THREAD_ID.to_owned(), content, false)
                                .await;
                            let (acked1, _, _) = engine.flush_outbox_once().await;
                            ensure!(
                                acked1 == 0 && engine.outbox_len() >= 1,
                                "503 WebSendChat must stay queued in outbox"
                            );
                            Ok(k)
                        })?;
                        self.advance_host_to_wakeup(world)?;
                        self.actor.run(world, 20_000, |engine_retry| async move {
                            let (acked2, _, _) = engine_retry.flush_outbox_once().await;
                            ensure!(
                                acked2 >= 1 && engine_retry.outbox_len() == 0,
                                "503 retry WebSendChat failed to drain (acked={acked2}, rem={})",
                                engine_retry.outbox_len()
                            );
                            Ok(())
                        })?;
                        k
                    }
                    _ => {
                        let k = self.actor.run(world, 20_000, move |engine| async move {
                            host.queue_fault("chat.send", SimHttpFault::DropAckAfterServerCommit);
                            let k = engine
                                .enqueue_chat_send(MAIN_THREAD_ID.to_owned(), content, false)
                                .await;
                            let (acked1, _, _) = engine.flush_outbox_once().await;
                            ensure!(
                                acked1 == 0 && engine.outbox_len() >= 1,
                                "DropAckAfterServerCommit must leave outbox item queued for idempotent retry"
                            );
                            Ok(k)
                        })?;
                        self.advance_host_to_wakeup(world)?;
                        self.actor.run(world, 20_000, |engine_retry| async move {
                            let (acked2, _, _) = engine_retry.flush_outbox_once().await;
                            ensure!(
                                acked2 >= 1 && engine_retry.outbox_len() == 0,
                                "DropAckAfterServerCommit idempotent retry failed to converge (acked={acked2}, rem={})",
                                engine_retry.outbox_len()
                            );
                            Ok(())
                        })?;
                        k
                    }
                };
                self.committed_client_keys.insert(key);
                world.hit("chaos.web.send_chat_outbox");
            }
            WebChaosOp::WsFlapAndStaleClose { zombie_ping } => {
                let host = self.host.clone();
                let do_zombie_ping = *zombie_ping;
                self.actor.run(world, 15_000, move |engine| async move {
                    let _ = engine.disconnect_ws();
                    let _ = engine.connect_ws();
                    let gen1 = engine.active_socket_gen();
                    let _ = engine.on_ws_open(gen1);
                    ensure!(
                        engine.ws_is_connected(),
                        "expected WS connected after open(gen1)"
                    );
                    ensure!(
                        !engine.is_duplicate_chat_delta_seq(42)
                            && engine.is_duplicate_chat_delta_seq(42)
                            && engine.is_duplicate_chat_delta_seq(1),
                        "same-connection chat delta dedup failed on gen1"
                    );

                    // Transient error on `gen1` + duplicate same-gen `closed` MUST dedup,
                    // then reconnect advances socket generation to `gen2`,
                    // and late stale `onclose(gen1, 1006)` / `onclose(gen1, 4401)` MUST be ignored!
                    let _ = engine.on_ws_error(gen1);
                    let dup_close = engine.on_ws_closed_sync(gen1, Some(1006));
                    ensure!(
                        dup_close.is_empty() && engine.ws_attempt_failed(),
                        "duplicate same-gen on_ws_closed_sync after on_ws_error must dedup: {dup_close:?}"
                    );
                    host.advance_ms(600);
                    let _ = engine.reconnect_now();
                    let gen2 = engine.active_socket_gen();
                    ensure!(gen2 > gen1, "reconnect_now must advance socket gen");
                    let _ = engine.on_ws_open(gen2);
                    ensure!(
                        !engine.is_duplicate_chat_delta_seq(1)
                            && engine.is_duplicate_chat_delta_seq(1),
                        "WS reconnect on_ws_open(gen2) must clear last_delta_seq so server-restart seq=1 is accepted"
                    );
                    let stale_close = engine.on_ws_closed(gen1, Some(1006)).await;
                    let stale_4401 = engine
                        .on_ws_closed(gen1, Some(WS_CLOSE_SESSION_REVOKED))
                        .await;
                    ensure!(
                        stale_close.is_empty()
                            && stale_4401.is_empty()
                            && engine.active_socket_gen() == gen2
                            && engine.ws_is_connected()
                            && engine.is_authenticated(),
                        "stale WS close(gen={gen1}) corrupted active WS gen={gen2}"
                    );

                    if do_zombie_ping {
                        // Adaptive ping probe (used by production WASM silence/slow-RPC watchdog):
                        // any valid WS frame cancels the pending probe without tearing down the socket.
                        let adaptive_acts = engine.start_ping_probe_with_timeout(4_000, false);
                        ensure!(
                            adaptive_acts.iter().any(|a| matches!(
                                a,
                                WsAction::SchedulePingTimeout { delay_ms: 4_000, .. }
                            )) && engine.ws_ping_probe_pending(),
                            "adaptive ping probe must arm pending probe with 4000ms timeout: {adaptive_acts:?}"
                        );
                        let frame_acts = engine.on_ws_frame_activity(gen2);
                        ensure!(
                            frame_acts.contains(&WsAction::FlushOutbox)
                                && !engine.ws_ping_probe_pending()
                                && engine.ws_is_connected(),
                            "WS frame activity must cancel adaptive ping probe cleanly: {frame_acts:?}"
                        );

                        // Foreground resume sends ping probe; silence past `WS_PING_PROBE_TIMEOUT_MS`
                        // must tear down zombie socket and schedule reconnect.
                        let _ = engine.on_foreground();
                        let probe_gen = engine
                            .pending_ping_probe_gen()
                            .context("on_foreground must arm a ping probe when WS is connected")?;
                        host.advance_ms(WS_PING_PROBE_TIMEOUT_MS + 50);
                        let _ = engine.on_ws_ping_timeout(probe_gen);
                        ensure!(
                            !engine.ws_is_connected(),
                            "zombie ping timeout must close stale WS connection"
                        );
                        let _ = engine.reconnect_now();
                        let gen3 = engine.active_socket_gen();
                        let _ = engine.on_ws_open(gen3);
                        ensure!(
                            engine.ws_is_connected() && gen3 > gen2,
                            "WS failed to recover after zombie ping timeout"
                        );
                    }

                    // Exercise `proxy_auth_required` halt and recovery via real `WebClientEngine`
                    // methods (`mark_proxy_auth_required` -> `TriggerProxyReauth` ->
                    // `clear_proxy_auth_required` -> `reconnect_now` -> `on_ws_open`).
                    let cur_gen = engine.active_socket_gen();
                    let proxy_acts = engine.mark_proxy_auth_required();
                    ensure!(
                        proxy_acts == vec![WsAction::CloseSocket { socket_gen: cur_gen }]
                            && engine.proxy_auth_required()
                            && !engine.ws_is_connected()
                            && engine.ws_banner_visible()
                            && engine.is_authenticated(),
                        "mark_proxy_auth_required must close active socket, halt retries, and preserve auth: {proxy_acts:?}"
                    );
                    let halted_rec = engine.reconnect_now();
                    ensure!(
                        halted_rec == vec![WsAction::TriggerProxyReauth]
                            && !engine.ws_is_connected(),
                        "reconnect_now while proxy_auth_required must emit TriggerProxyReauth: {halted_rec:?}"
                    );
                    engine.clear_proxy_auth_required();
                    ensure!(
                        !engine.proxy_auth_required(),
                        "clear_proxy_auth_required must clear proxy_auth_required gate"
                    );
                    let rec_after_proxy = engine.reconnect_now();
                    let gen_rec = engine.active_socket_gen();
                    ensure!(
                        gen_rec > cur_gen
                            && rec_after_proxy.iter().any(|a| matches!(
                                a,
                                WsAction::Connect { socket_gen, .. } if *socket_gen == gen_rec
                            )),
                        "reconnect_now after clear_proxy_auth_required must open fresh socket: {rec_after_proxy:?}"
                    );
                    let _ = engine.on_ws_open(gen_rec);
                    ensure!(
                        engine.ws_is_connected()
                            && !engine.ws_banner_visible()
                            && !engine.proxy_auth_required(),
                        "WS failed to recover after clearing proxy_auth_required"
                    );
                    Ok(())
                })?;
                world.hit("chaos.web.ws_flap_and_stale_close");
                world.hit("chaos.web.proxy_auth_halt_and_recover");
            }
            WebChaosOp::StorageQuotaAndReload { tag } => {
                // Ensure both device (`theme`) and session (`last_project`) prefs exist in storage
                // so we prove both survive `QuotaExceededError` eviction of `chat_cache`!
                let target_proj = self
                    .expected_last_project
                    .clone()
                    .unwrap_or_else(|| GLOBAL_PROJECT_ID.to_owned());
                let cur_theme = if self.storage.get_raw(WEB_DEVICE_PREFS_STORAGE_KEY).is_none()
                    && self.expected_theme == WEB_CHAOS_THEMES[0]
                {
                    WEB_CHAOS_THEMES[1].to_owned()
                } else {
                    self.expected_theme.clone()
                };
                if self.expected_last_project.is_none()
                    || self.storage.get_raw(WEB_DEVICE_PREFS_STORAGE_KEY).is_none()
                    || self
                        .storage
                        .get_raw(WEB_SESSION_PREFS_STORAGE_KEY)
                        .is_none()
                {
                    let proj_req = target_proj.clone();
                    let theme_req = cur_theme.clone();
                    self.actor.run(world, 15_000, move |engine| async move {
                        let _ = engine
                            .call_routed(
                                "utilities.configure",
                                json!({ "theme": theme_req, "last_project": proj_req }),
                            )
                            .await
                            .map_err(|e| anyhow::anyhow!("seed prefs for quota op: {e}"))?;
                        Ok(())
                    })?;
                    self.expected_theme = cur_theme;
                    self.expected_last_project = Some(target_proj);
                }

                // Populate a large (>20KB) `chat_cache` entry so a tight byte quota forces priority
                // eviction of `chat_cache` while keeping `outbox` and `prefs` intact!
                let now_ms = self.host.now_ms();
                let bloated_msg = ChatMessage {
                    id: format!("sim-quota-pad-{}-{tag}", self.seed),
                    thread_id: MAIN_THREAD_ID.to_owned(),
                    sequence: 1,
                    client_request_key: None,
                    sender_kind: ChatSenderKind::User,
                    sender_id: "user".to_owned(),
                    profile_id: None,
                    external_sender: None,
                    parts: vec![ChatContentPart::Text {
                        text: "Q".repeat(24_000),
                    }],
                    status: ChatMessageStatus::Completed,
                    created_at: now_ms,
                    updated_at: now_ms,
                };
                self.actor.run(world, 15_000, move |engine| async move {
                    engine
                        .store_chat_full_page(MAIN_THREAD_ID, vec![bloated_msg])
                        .await;
                    Ok(())
                })?;
                let cache_bytes = self
                    .storage
                    .get_raw(WEB_CHAT_CACHE_STORAGE_KEY)
                    .map(|s| s.len())
                    .unwrap_or(0);
                ensure!(
                    cache_bytes > 20_000,
                    "expected >20KB chat_cache before QuotaExceeded op, got {cache_bytes}B"
                );

                let quota_before = self.storage.quota_exceeded_count();
                self.storage.set_byte_quota(Some(cache_bytes));
                self.host.set_online(false);
                let seed = self.seed;
                let tag_val = *tag;
                let q_key = self.actor.run(world, 15_000, move |engine_q| async move {
                    Ok(engine_q
                        .enqueue_chat_send(
                            MAIN_THREAD_ID.to_owned(),
                            format!("Chaos quota survivor seed={seed} tag={tag_val}"),
                            false,
                        )
                        .await)
                })?;
                ensure!(
                    self.storage.quota_exceeded_count() > quota_before,
                    "QuotaExceededError did not fire during chaos WebStorageQuotaAndReload"
                );
                ensure!(
                    self.storage.get_raw(WEB_CHAT_CACHE_STORAGE_KEY).is_none(),
                    "QuotaExceededError must evict chat_cache first"
                );
                ensure!(
                    self.storage.get_raw(WEB_CHAT_OUTBOX_STORAGE_KEY).is_some()
                        && self.storage.get_raw(WEB_DEVICE_PREFS_STORAGE_KEY).is_some()
                        && self
                            .storage
                            .get_raw(WEB_SESSION_PREFS_STORAGE_KEY)
                            .is_some(),
                    "outbox and prefs MUST survive QuotaExceeded eviction"
                );

                // Release quota, bring network back online, reload browser client, flush outbox
                // over real cross-host `turmoil` TCP, and verify SQLite convergence!
                self.storage.set_byte_quota(None);
                self.host.set_online(true);
                self.reload_client(world)?;
                let exp_theme = self.expected_theme.clone();
                let exp_proj = self.expected_last_project.clone();
                let q_key_check = q_key.clone();
                self.actor.run(world, 30_000, move |after| async move {
                    let _ = after.on_network_change(true);
                    let s = after
                        .auth_session()
                        .await
                        .map_err(|e| anyhow::anyhow!("post-quota auth_session: {e}"))?;
                    ensure!(s.authenticated, "session lost after quota + reload");
                    let prefs = after
                        .call_routed("utilities.state", json!({}))
                        .await
                        .map_err(|e| anyhow::anyhow!("post-quota utilities.state: {e}"))?;
                    ensure!(
                        prefs["preferences"]["theme"].as_str() == Some(exp_theme.as_str())
                            && prefs["preferences"]["last_project"].as_str() == exp_proj.as_deref(),
                        "prefs did not survive QuotaExceeded + reload: {prefs}"
                    );
                    ensure!(
                        after.outbox_len() >= 1,
                        "outbox message vanished after QuotaExceeded + reload"
                    );
                    let (acked, _, _) = after.flush_outbox_once().await;
                    ensure!(
                        acked >= 1 && after.outbox_len() == 0,
                        "post-quota outbox failed to flush (acked={acked}, rem={})",
                        after.outbox_len()
                    );
                    after.clear_snapshot_hash();
                    let snap = after
                        .merged_snapshot_if_changed()
                        .await
                        .map_err(|e| anyhow::anyhow!("post-quota app.state: {e}"))?
                        .context("post-quota snapshot")?;
                    let main_seq = snap
                        .chat_threads
                        .iter()
                        .find(|t| t.id == MAIN_THREAD_ID)
                        .map(|t| t.last_sequence)
                        .unwrap_or(0);
                    let synced = after
                        .sync_chat_thread(MAIN_THREAD_ID, main_seq, false, false)
                        .await
                        .map_err(|e| anyhow::anyhow!("post-quota sync_chat_thread: {e}"))?;
                    ensure!(
                        synced
                            .iter()
                            .any(|m| m.client_request_key.as_deref() == Some(q_key_check.as_str())),
                        "quota-surviving message missing after reload sync"
                    );
                    Ok(())
                })?;
                self.committed_client_keys.insert(q_key);
                self.quota_tested = true;
                world.hit("chaos.web.storage_quota_and_reload");
            }
            WebChaosOp::SessionRevokeAndRepair { use_ws_4401, tag } => {
                // Populate device `theme` + session `last_project` + offline outbox + chat_cache before revoking.
                let host = self.host.clone();
                let seed = self.seed;
                let tag_val = *tag;
                let cur_theme = if self.storage.get_raw(WEB_DEVICE_PREFS_STORAGE_KEY).is_none()
                    && self.expected_theme == WEB_CHAOS_THEMES[0]
                {
                    WEB_CHAOS_THEMES[1].to_owned()
                } else {
                    self.expected_theme.clone()
                };
                let theme_req = cur_theme.clone();
                let cur_sid = self.actor.run(world, 20_000, move |engine| async move {
                    let cur_sid = engine.session_id();
                    let _ = engine
                        .call_routed(
                            "utilities.configure",
                            json!({ "theme": theme_req, "last_project": GLOBAL_PROJECT_ID }),
                        )
                        .await
                        .map_err(|e| anyhow::anyhow!("seed prefs pre-revoke: {e}"))?;
                    let _ = engine
                        .sync_chat_thread(MAIN_THREAD_ID, 0, true, false)
                        .await;
                    host.set_online(false);
                    let _ = engine
                        .enqueue_chat_send(
                            MAIN_THREAD_ID.to_owned(),
                            format!("Pre-revoke unsent msg seed={seed} tag={tag_val}"),
                            false,
                        )
                        .await;
                    Ok(cur_sid)
                })?;
                self.expected_theme = cur_theme;

                let mut revoked_via_http = false;
                if !*use_ws_4401
                    && let Some(sid) = cur_sid
                    && self.desktop_can_reach(world)
                {
                    let client_host_id =
                        world.client_host_id_for_server(self.server_key).to_owned();
                    let rev = check_expected_chaos_err(
                        "web.session.revoke",
                        world.client_call(
                            "web.session.revoke",
                            json!({ "host_id": client_host_id, "id": sid }),
                            None,
                        ),
                    )?;
                    if rev.is_some() {
                        self.host.set_online(true);
                        self.actor.run(world, 20_000, |engine_http| async move {
                            let res = engine_http.call_routed("app.state", json!({})).await;
                            ensure!(
                                res.is_err(),
                                "revoked web session must fail HTTP RPC with 401"
                            );
                            Ok(())
                        })?;
                        revoked_via_http = true;
                    }
                }
                if !revoked_via_http {
                    self.actor.run(world, 15_000, |engine_ws| async move {
                        let _ = engine_ws.connect_ws();
                        let g = engine_ws.active_socket_gen();
                        let _ = engine_ws.on_ws_open(g);
                        let _ = engine_ws
                            .on_ws_closed(g, Some(WS_CLOSE_SESSION_REVOKED))
                            .await;
                        Ok(())
                    })?;
                }

                let (authed_after, outbox_after, state_after) =
                    self.actor.run(world, 15_000, |engine_check| async move {
                        let authed = engine_check.is_authenticated();
                        let olen = engine_check.outbox_len();
                        let state = engine_check
                            .call_routed("utilities.state", json!({}))
                            .await
                            .map_err(|e| anyhow::anyhow!("utilities.state after revoke: {e}"))?;
                        Ok((authed, olen, state))
                    })?;
                ensure!(
                    !authed_after
                        && outbox_after == 0
                        && self.storage.get_raw(WEB_CHAT_OUTBOX_STORAGE_KEY).is_none()
                        && self.storage.get_raw(WEB_CHAT_CACHE_STORAGE_KEY).is_none()
                        && self
                            .storage
                            .get_raw(WEB_SESSION_PREFS_STORAGE_KEY)
                            .is_none()
                        && self.storage.get_raw(WEB_DEVICE_PREFS_STORAGE_KEY).is_some(),
                    "session revoke (401/4401) must clear chat_cache/outbox/last_project while keeping device theme!"
                );
                ensure!(
                    state_after["preferences"]["theme"].as_str()
                        == Some(self.expected_theme.as_str())
                        && state_after["preferences"]["last_project"].is_null(),
                    "post-revoke utilities.state mismatch (expected theme={}, last_project=null): {state_after}",
                    self.expected_theme
                );
                self.expected_last_project = None;

                // Re-pair cleanly via Desktop `MultiHostClient` + `turmoil` TCP HTTP if reachable.
                let _ = self.pair_fresh_session(world, "Sim Chaos Post-Revoke")?;
                self.session_isolation_tested = true;
                world.hit("chaos.web.session_revoke_and_repair");
            }
            WebChaosOp::SessionSwitchPair { tag } => {
                if !self.desktop_can_reach(world) {
                    return Ok(());
                }
                let client_host_id = world.client_host_id_for_server(self.server_key).to_owned();
                let Some(created) = check_expected_chaos_err(
                    "web.pair.create",
                    world.client_call(
                        "web.pair.create",
                        json!({
                            "host_id": client_host_id,
                            "ttl_secs": 3600,
                        }),
                        None,
                    ),
                )?
                else {
                    return Ok(());
                };
                let pair_code = created["code"]
                    .as_str()
                    .context("web.pair.create missing code")?
                    .to_owned();
                let cur_theme = if self.storage.get_raw(WEB_DEVICE_PREFS_STORAGE_KEY).is_none()
                    && self.expected_theme == WEB_CHAOS_THEMES[0]
                {
                    WEB_CHAOS_THEMES[1].to_owned()
                } else {
                    self.expected_theme.clone()
                };
                let theme_req = cur_theme.clone();
                let label = format!("Sim Chaos Switch {tag}");
                self.host.set_online(true);
                self.actor.run(world, 20_000, move |engine| async move {
                    let old_sid = engine.session_id();
                    ensure!(old_sid.is_some(), "expected active session before switch");
                    let _ = engine
                        .call_routed(
                            "utilities.configure",
                            json!({ "theme": theme_req, "last_project": GLOBAL_PROJECT_ID }),
                        )
                        .await
                        .map_err(|e| anyhow::anyhow!("seed prefs before session switch: {e}"))?;
                    ensure!(
                        !engine.is_duplicate_chat_delta_seq(77)
                            && engine.is_duplicate_chat_delta_seq(77),
                        "expected last_delta_seq recorded before session switch"
                    );
                    let switched = engine
                        .request_auth_pair(&pair_code, &label)
                        .await
                        .map_err(|e| anyhow::anyhow!("chaos web request_auth_pair failed: {e}"))?;
                    ensure!(
                        switched.authenticated
                            && switched.session_id.is_some()
                            && switched.session_id != old_sid
                            && engine.session_id() == old_sid
                            && engine.preferences().session.last_project.as_deref()
                                == Some(GLOBAL_PROJECT_ID),
                        "request_auth_pair must not prematurely mutate local session/prefs: switched={switched:?} cur={:?}",
                        engine.session_id()
                    );
                    engine.set_authenticated(&switched).await;
                    ensure!(
                        engine.session_id() == switched.session_id
                            && engine.preferences().session.session_id == switched.session_id
                            && engine.preferences().session.last_project.is_none()
                            && engine.preferences().device.theme == theme_req
                            && !engine.is_duplicate_chat_delta_seq(1),
                        "session switch via set_authenticated must clear stale session prefs/delta seq and preserve device theme: {:?}",
                        engine.preferences()
                    );
                    Ok(())
                })?;
                self.expected_theme = cur_theme;
                self.expected_last_project = None;
                self.session_isolation_tested = true;
                world.hit("chaos.web.session_switch_request_auth_pair");
            }
            WebChaosOp::MobileBackgroundAndReopenThread {
                large_prev_turn,
                wake_transport_fault,
                foreground_in_cooldown,
                tag,
            } => {
                let Some(cookie) = self.host.cookie_token() else {
                    return Ok(());
                };
                // 1. Ensure WS is connected and seed Turn 1 on the server (`MAIN_THREAD_ID`).
                //    When `large_prev_turn == true`, Turn 1's terminal message is > 200 KiB so
                //    re-fetching `after_sequence = highwater - 1` under the 256 KiB byte budget
                //    triggers `truncated_by_bytes: true` on real AppServer SQLite!
                let prev_text = if *large_prev_turn {
                    format!(
                        "{} prev-turn seed={} tag={tag}",
                        "P".repeat(220_000),
                        self.seed
                    )
                } else {
                    format!("Mobile prev-turn seed={} tag={tag}", self.seed)
                };
                let t1_res = world.web_rpc(
                    self.server_key,
                    &cookie,
                    "chat.send",
                    json!({
                        "thread_id": MAIN_THREAD_ID,
                        "text": prev_text,
                        "trigger_turn": false,
                    }),
                )?;
                let seq_t1 = t1_res["message"]["sequence"]
                    .as_u64()
                    .context("MobileBackgroundAndReopenThread Turn 1 missing sequence")?;

                // Hydrate the mobile client's Turn 1 snapshot + cached messages via real
                // `WebClientEngine` RPCs (NO `clear_snapshot_hash()` shortcut!).
                let (snap_t1, cached_t1_msgs, active_gen) =
                    self.actor.run(world, 20_000, |engine| async move {
                        let _ = engine.disconnect_ws();
                        let _ = engine.connect_ws();
                        let sock_gen = engine.active_socket_gen();
                        let _ = engine.on_ws_open(sock_gen);
                        let snap = match engine
                            .merged_snapshot_if_changed()
                            .await
                            .map_err(|e| anyhow::anyhow!("mobile reopen t1 app.state: {e}"))?
                        {
                            Some(s) => s,
                            None => engine
                                .cached_snapshot()
                                .context("mobile reopen t1 cached_snapshot missing")?,
                        };
                        let raw = engine
                            .call_routed(
                                "chat.messages.list",
                                json!({
                                    "thread_id": MAIN_THREAD_ID,
                                    "limit": canban_ui::web_sync::WEB_CHAT_INITIAL_PAGE_LIMIT,
                                    "max_bytes": canban_ui::web_sync::WEB_CHAT_INITIAL_MAX_BYTES,
                                }),
                            )
                            .await
                            .map_err(|e| {
                                anyhow::anyhow!("mobile reopen t1 chat.messages.list: {e}")
                            })?;
                        let msgs: Vec<ChatMessage> =
                            serde_json::from_value(raw["messages"].clone())
                                .context("deserialize mobile reopen t1 messages")?;
                        Ok((snap, msgs, sock_gen))
                    })?;
                let cached_hw = cached_t1_msgs
                    .iter()
                    .map(|m| m.sequence)
                    .max()
                    .unwrap_or(seq_t1);

                // 2. Phone goes to background (ZERO WS frames delivered to mobile).
                //    Server advances Turn 2 (`seq_t2_a`, `seq_t2_b`) directly.
                let t2_a_text = if *large_prev_turn {
                    format!(
                        "{} post-bg-a seed={} tag={tag}",
                        "Q".repeat(50_000),
                        self.seed
                    )
                } else {
                    format!("Mobile post-bg turn2a seed={} tag={tag}", self.seed)
                };
                let _ = world.web_rpc(
                    self.server_key,
                    &cookie,
                    "chat.send",
                    json!({
                        "thread_id": MAIN_THREAD_ID,
                        "text": t2_a_text,
                        "trigger_turn": false,
                    }),
                )?;
                let turn2_marker = format!("Mobile post-bg turn2b seed={} tag={tag}", self.seed);
                let t2_b_res = world.web_rpc(
                    self.server_key,
                    &cookie,
                    "chat.send",
                    json!({
                        "thread_id": MAIN_THREAD_ID,
                        "text": turn2_marker,
                        "trigger_turn": false,
                    }),
                )?;
                let seq_t2_b = t2_b_res["message"]["sequence"]
                    .as_u64()
                    .context("MobileBackgroundAndReopenThread Turn 2b missing sequence")?;
                ensure!(
                    seq_t2_b > seq_t1,
                    "Turn 2b sequence ({seq_t2_b}) must exceed Turn 1 ({seq_t1})"
                );

                // 3. Phone resumes foreground (`on_foreground` + `on_ws_frame_activity`).
                //    When `foreground_in_cooldown == true`, advance only 500ms (< 2000ms cooldown).
                //    Only resync `app.state` if `on_ws_frame_activity` genuinely emits `WsAction::Resync`!
                let fg_advance_ms = if *foreground_in_cooldown { 500 } else { 2_500 };
                self.host.advance_ms(fg_advance_ms);
                let host_fg = self.host.clone();
                let snap_after_fg = self.actor.run(world, 20_000, move |engine| async move {
                    let fg_acts = engine.on_foreground();
                    ensure!(
                        fg_acts
                            .iter()
                            .any(|a| matches!(a, WsAction::SendPing { .. })),
                        "on_foreground while connected must send ping probe: {fg_acts:?}"
                    );
                    host_fg.advance_ms(50);
                    let pong_acts = engine.on_ws_frame_activity(active_gen);
                    if pong_acts.contains(&WsAction::Resync) {
                        let refreshed = engine
                            .merged_snapshot_if_changed()
                            .await
                            .map_err(|e| anyhow::anyhow!("mobile reopen fg resync: {e}"))?;
                        Ok(refreshed.unwrap_or(snap_t1))
                    } else {
                        // Cooldown suppressed `WsAction::Resync` -> UI keeps stale `snap_t1`!
                        Ok(snap_t1)
                    }
                })?;

                // 4. Open Mobile conversation WITHOUT calling `chat.send`, driving the real
                //    `mobile::screen` -> `mobile::chats::thread_view_inner` (`evaluate_thread_fetch_skip`,
                //    `compute_incremental_after_seq`, `chat.messages.list` with `max_bytes = 256 KiB`,
                //    `reconcile_fetched_messages`) backed by real `AppServer` SQLite over `turmoil` TCP.
                let now_ms = self.host.now_ms();
                let driver = MobileReopenDriver::default();
                let snap_val = serde_json::to_value(&snap_after_fg)?;
                let cached_val = serde_json::to_value(&cached_t1_msgs)?;
                let driver_prop = driver.clone();
                let (mut core, mut mounted, clock) = MountedProbeSession::mount_standard(
                    390.,
                    844.,
                    now_ms,
                    &Root::new::<MobileReopenProbe>(move || MobileReopenProbeProps {
                        snapshot: snap_val.clone().into(),
                        cached_messages: cached_val.clone().into(),
                        cached_highwater: cached_hw.into(),
                        now_ms: now_ms.into(),
                        driver: driver_prop.clone().into(),
                    }),
                )
                .into_parts();
                let _clock = clock.enter();

                driver.lock().next.replace(Box::new(|_, st| {
                    st.push_chat(MAIN_THREAD_ID.to_owned());
                }));
                mounted.press(&mut core, &clock, "__mob_reopen_act")?;

                let mut inject_wake_fault = *wake_transport_fault;
                let mut wake_fault_injected = false;
                for _ in 0..8 {
                    let mut progressed = false;
                    loop {
                        let req = driver.lock().requests.pop_front();
                        let Some((method, params, tx)) = req else {
                            break;
                        };
                        progressed = true;
                        ensure!(
                            method != "chat.send",
                            "MobileBackgroundAndReopenThread must converge WITHOUT calling chat.send"
                        );
                        let resp = match method {
                            "chat.messages.list" => {
                                if inject_wake_fault {
                                    inject_wake_fault = false;
                                    wake_fault_injected = true;
                                    Err(anyhow::anyhow!(
                                        "TypeError: Load failed (simulated mobile wake transport fault)"
                                    ))
                                } else {
                                    self.actor.run(world, 20_000, move |engine| async move {
                                        engine
                                            .call_routed("chat.messages.list", params)
                                            .await
                                            .map_err(|e| anyhow::anyhow!("{e}"))
                                    })
                                }
                            }
                            "acp.runtimes.list" => Ok(json!({
                                "default_acp_agent": "codex",
                                "runtimes": []
                            })),
                            _ => Ok(json!({ "ok": true })),
                        };
                        let _ = tx.send(resp);
                    }
                    mounted.pump(&mut core, &clock);
                    if wake_fault_injected {
                        wake_fault_injected = false;
                        // Simulate network wake recovery (`reconnect_epoch` bump) WITHOUT `chat.send`.
                        driver.lock().next.replace(Box::new(|ui, _| {
                            ui.reconnect_epoch.update(|e| *e = e.wrapping_add(1));
                        }));
                        mounted.press(&mut core, &clock, "__mob_reopen_act")?;
                        progressed = true;
                    }
                    if !progressed {
                        break;
                    }
                }

                // 5. Strict convergence check against authoritative AppServer SQLite tail.
                let view_state = Arc::new(Mutex::new((0u64, Vec::<ChatMessage>::new())));
                let view_state_cb = Arc::clone(&view_state);
                driver.lock().next.replace(Box::new(move |ui, _| {
                    ui.chats.threads.with_untracked(|map| {
                        if let Some(st) = map.get(MAIN_THREAD_ID) {
                            *view_state_cb.lock().unwrap() =
                                (st.highwater_sequence, st.messages.clone());
                        }
                    });
                }));
                mounted.press(&mut core, &clock, "__mob_reopen_act")?;
                let (view_hw, view_msgs) = view_state.lock().unwrap().clone();

                let db_raw = self.actor.run(world, 20_000, |engine| async move {
                    engine
                        .call_routed(
                            "chat.messages.list",
                            json!({
                                "thread_id": MAIN_THREAD_ID,
                                "limit": canban_ui::web_sync::WEB_CHAT_INITIAL_PAGE_LIMIT,
                            }),
                        )
                        .await
                        .map_err(|e| anyhow::anyhow!("mobile reopen db tail: {e}"))
                })?;
                let db_tail: Vec<ChatMessage> = serde_json::from_value(db_raw["messages"].clone())
                    .context("deserialize mobile reopen db tail")?;
                let db_tail_seq = db_tail.iter().map(|m| m.sequence).max().unwrap_or(0);
                ensure!(
                    view_hw >= seq_t2_b && view_hw == db_tail_seq,
                    "MobileBackgroundAndReopenThread stale view! highwater={view_hw}, expected={db_tail_seq} (turn2b={seq_t2_b}, large_prev_turn={large_prev_turn}, wake_transport_fault={wake_transport_fault}, foreground_in_cooldown={foreground_in_cooldown})"
                );
                ensure!(
                    view_msgs.iter().any(|m| m.sequence == seq_t2_b)
                        && mounted.contains_text(&turn2_marker),
                    "MobileBackgroundAndReopenThread failed to render Turn 2b (seq={seq_t2_b}) without chat.send (large_prev_turn={large_prev_turn}, wake_transport_fault={wake_transport_fault}, foreground_in_cooldown={foreground_in_cooldown})"
                );
                world.hit("chaos.web.mobile_background_reopen_converged");
            }
        }
        Ok(())
    }

    pub(super) fn verify_quiescence(&mut self, world: &mut SimWorld) -> Result<()> {
        ensure!(
            self.sync_clock_and_server(world)?,
            "web chaos server `{}` unavailable at quiescence",
            self.server_key
        );
        self.storage.set_byte_quota(None);
        self.host.set_online(true);
        ensure!(
            self.ensure_authenticated(world)?,
            "web chaos client failed to authenticate at quiescence on `{}`",
            self.server_key
        );

        // Drain any remaining outbox items cleanly over real cross-host `turmoil` TCP.
        self.advance_host_to_wakeup(world)?;
        let (web_snap, cached_msgs, db_msgs, prefs_state) =
            self.actor.run(world, 30_000, |engine| async move {
                let _ = engine.flush_outbox_once().await;
                ensure!(
                    engine.outbox_len() == 0,
                    "chaos web outbox non-empty at quiescence: {}",
                    engine.outbox_len()
                );
                engine.clear_snapshot_hash();
                let web_snap = engine
                    .merged_snapshot_if_changed()
                    .await
                    .map_err(|e| anyhow::anyhow!("quiescence web app.state: {e}"))?
                    .context("quiescence web snapshot missing")?;
                let main_seq = web_snap
                    .chat_threads
                    .iter()
                    .find(|t| t.id == MAIN_THREAD_ID)
                    .map(|t| t.last_sequence)
                    .unwrap_or(0);
                let cached_msgs = engine
                    .sync_chat_thread(MAIN_THREAD_ID, main_seq, false, false)
                    .await
                    .map_err(|e| anyhow::anyhow!("quiescence sync_chat_thread: {e}"))?;
                let db_raw = engine
                    .call_routed(
                        "chat.messages.list",
                        json!({ "thread_id": MAIN_THREAD_ID, "limit": MAX_MESSAGES_PER_THREAD }),
                    )
                    .await
                    .map_err(|e| anyhow::anyhow!("quiescence chat.messages.list: {e}"))?;
                let db_msgs: Vec<ChatMessage> = serde_json::from_value(db_raw["messages"].clone())
                    .context("deserialize quiescence db chat messages")?;
                let prefs_state = engine
                    .call_routed("utilities.state", json!({}))
                    .await
                    .map_err(|e| anyhow::anyhow!("quiescence utilities.state: {e}"))?;
                Ok((web_snap, cached_msgs, db_msgs, prefs_state))
            })?;

        // 1. Strict snapshot convergence between `WebClientEngine` and `AppServer` SQLite.
        // [B-ORACLE] Read authoritative server snapshot directly for convergence verification.
        let srv_snap = world
            .server(self.server_key)
            .with_context(|| {
                format!(
                    "missing web chaos server `{}` at quiescence",
                    self.server_key
                )
            })?
            .snapshot()?;
        let srv_projects: BTreeSet<&str> =
            srv_snap.projects.iter().map(|p| p.id.as_str()).collect();
        let web_projects: BTreeSet<&str> =
            web_snap.projects.iter().map(|p| p.id.as_str()).collect();
        ensure!(
            srv_projects == web_projects,
            "chaos web active projects diverged from AppServer SQLite (srv={srv_projects:?}, web={web_projects:?})"
        );
        let srv_cards: BTreeMap<&str, u64> = srv_snap
            .cards
            .iter()
            .filter(|c| c.active())
            .map(|c| (c.id.as_str(), c.revision))
            .collect();
        let web_cards: BTreeMap<&str, u64> = web_snap
            .cards
            .iter()
            .filter(|c| c.active())
            .map(|c| (c.id.as_str(), c.revision))
            .collect();
        ensure!(
            srv_cards == web_cards,
            "chaos web active cards/revisions diverged from AppServer SQLite (srv_len={}, web_len={})",
            srv_cards.len(),
            web_cards.len()
        );

        // 2. Strict chat cache <-> SQLite convergence + zero duplicate client_request_keys.
        let cached_ids: Vec<(String, u64)> = cached_msgs
            .iter()
            .map(|m| (m.id.clone(), m.sequence))
            .collect();
        let db_ids: Vec<(String, u64)> =
            db_msgs.iter().map(|m| (m.id.clone(), m.sequence)).collect();
        ensure!(
            cached_ids == db_ids,
            "chaos WebClientEngine chat cache diverged from AppServer SQLite (cached={}, db={})",
            cached_ids.len(),
            db_ids.len()
        );
        let mut seen_keys = BTreeSet::new();
        for msg in &db_msgs {
            if let Some(ref k) = msg.client_request_key {
                ensure!(
                    seen_keys.insert(k.clone()),
                    "duplicate client_request_key `{k}` found in AppServer SQLite!"
                );
            }
        }
        // Check all committed keys within the retained tail window are present in SQLite.
        if db_msgs.len() < MAX_MESSAGES_PER_THREAD {
            for k in &self.committed_client_keys {
                ensure!(
                    seen_keys.contains(k),
                    "committed chaos web chat message key `{k}` missing from AppServer SQLite!"
                );
            }
        }

        // 3. Strict device/session preference consistency.
        ensure!(
            prefs_state["preferences"]["theme"].as_str() == Some(self.expected_theme.as_str())
                && prefs_state["preferences"]["last_project"].as_str()
                    == self.expected_last_project.as_deref(),
            "quiescence web preferences diverged (expected theme={}, last_project={:?}): {prefs_state}",
            self.expected_theme,
            self.expected_last_project
        );

        world.hit("chaos.web.engine_full_stack_sync_converged");
        if self.quota_tested && self.session_isolation_tested {
            world.hit("chaos.web.storage_quota_and_session_isolation");
        }
        Ok(())
    }
}
