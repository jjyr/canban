use super::mobile_ui::Mounted;
use crate::{exec::SimGitRepo, world::SimWorld};
use anyhow::{Context, Result, ensure};
use canban_types::Snapshot;
use canban_ui::{navigation, presenter::Ui, review, terminals};
use canban_ui_kit::{Variant, action};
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

struct Request {
    method: &'static str,
    params: Value,
    project: String,
    response: oneshot::Sender<Result<Value>>,
}

#[derive(Default)]
struct Observation {
    requests: VecDeque<Request>,
    page: String,
    terminal: String,
    repository: Option<review::RepositoryLocation>,
    files: Vec<String>,
}

#[derive(Clone, Default)]
struct Probe(Arc<Mutex<Observation>>);

impl PartialEq for Probe {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Local for Probe {}

impl JsValue for Probe {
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
struct GitWorkspaceProps {
    #[prop(default)]
    before_cd: Prop<Value>,
    #[prop(default)]
    after_cd: Prop<Value>,
    #[prop(default)]
    remote_terminal: Prop<String>,
    #[prop(default)]
    local_terminal: Prop<String>,
    #[prop(default)]
    probe: Prop<Probe>,
    #[prop(default)]
    seed: Prop<u64>,
    #[prop(default)]
    now_ms: Prop<u64>,
}

#[component]
fn GitWorkspace(props: GitWorkspaceProps) -> impl IntoElement {
    canban_ui_kit::tokens::install_theme();
    let now = props.now_ms.get_untracked();
    let ui = Ui::with_clock(move || now);
    let before: Snapshot = serde_json::from_value(props.before_cd.get_untracked()).unwrap();
    let after: Snapshot = serde_json::from_value(props.after_cd.get_untracked()).unwrap();
    let remote_terminal = props.remote_terminal.get_untracked();
    let local_terminal = props.local_terminal.get_untracked();
    ui.snapshot.set(before);
    ui.page.set("chats".into());
    terminals::select_workbench_shell(ui, remote_terminal.clone());
    let probe = props.probe.get_untracked();
    let dispatcher = probe.clone();
    ui.set_rpc_dispatcher(
        canban_types::deterministic_id_gen(props.seed.get_untracked()),
        move |method, params, project| {
            let (response, receive) = oneshot::channel();
            dispatcher.0.lock().unwrap().requests.push_back(Request {
                method,
                params,
                project,
                response,
            });
            async move { receive.await? }
        },
    );
    navigation::watch(ui);
    effect(move || {
        let mut out = probe.0.lock().unwrap();
        out.page = ui.page.get();
        out.terminal = terminals::active_workbench_shell(ui);
        out.repository = ui.review_state.repository.get();
        out.files = ui.review_state.compare_data.with(|compare| {
            compare["files"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|file| file["filename"].as_str().map(str::to_owned))
                .collect()
        });
    });
    let choose_terminal = move |id: &str| {
        terminals::select_workbench_shell(ui, id.to_owned());
    };
    view()
        .flex_1()
        .child(
            view()
                .flex_row()
                .child(
                    action("Observe cd", Variant::Quiet, move |_| {
                        ui.snapshot.set(after.clone())
                    })
                    .accessibility_label("Observe cd"),
                )
                .child(
                    action("Select local", Variant::Quiet, move |_| {
                        choose_terminal(&local_terminal)
                    })
                    .accessibility_label("Select local"),
                )
                .child(
                    action("Select remote", Variant::Quiet, move |_| {
                        choose_terminal(&remote_terminal)
                    })
                    .accessibility_label("Select remote"),
                )
                .child(
                    action("Back from Git", Variant::Quiet, move |_| {
                        navigation::go(ui, false)
                    })
                    .accessibility_label("Back from Git"),
                ),
        )
        .child(when(
            move || ui.page.get() == "chats",
            move || {
                view()
                    .flex_row()
                    .child(
                        action("View terminal changes in Git", Variant::Quiet, move |_| {
                            terminals::worktrees::open_current_diff(ui);
                        })
                        .accessibility_label("View terminal changes in Git"),
                    )
                    .child(
                        action(
                            "Sync Git branch main (pull & push)",
                            Variant::Quiet,
                            move |_| {
                                terminals::worktrees::sync_current_git(ui);
                            },
                        )
                        .accessibility_label("Sync Git branch main (pull & push)"),
                    )
            },
        ))
        .child(when(
            move || ui.page.get() == "review",
            move || review::screen(ui),
        ))
}

fn complete(world: &mut SimWorld, request: Request) -> Result<Value> {
    let response = world.client_call(
        request.method,
        request.params,
        (!request.project.is_empty()).then_some(request.project.as_str()),
    );
    let result = response
        .as_ref()
        .map(Clone::clone)
        .map_err(|e| anyhow::anyhow!("{e:#}"));
    ensure!(
        request.response.send(response).is_ok(),
        "Git RPC receiver was lost"
    );
    result
}

fn drain(
    world: &mut SimWorld,
    core: &mut Core<ApproxTextEngine>,
    mounted: &mut Mounted,
    clock: &Clock,
    probe: &Probe,
    mut hold: impl FnMut(&Request) -> bool,
) -> Result<Vec<Request>> {
    let mut held = Vec::new();
    for _ in 0..32 {
        let request = probe.0.lock().unwrap().requests.pop_front();
        let Some(request) = request else {
            return Ok(held);
        };
        if hold(&request) {
            held.push(request);
        } else {
            complete(world, request)?;
            mounted.pump(core, clock);
        }
    }
    anyhow::bail!("Git workbench issued an unbounded request chain")
}

pub(super) fn verify(world: &mut SimWorld) -> Result<()> {
    let outside = world.project_dir("terminal-outside-git")?;
    let repo = world.project_dir("standalone-git")?;
    let subdir = format!("{repo}/nested");
    std::fs::create_dir(&subdir)?;
    std::fs::create_dir(format!("{repo}/.git"))?;
    for (host, file) in [("local", "local.txt"), ("remote-a", "remote.txt")] {
        let exec = world.exec_runner(host).context("Sim Git host missing")?;
        exec.register_git_repo(&repo, SimGitRepo::default());
        exec.write_worktree_file(&repo, file, "pending change\n")?;
        let opened = world.client_call(
            "git.open",
            json!({"host_id":host,"repository_path":subdir}),
            None,
        )?;
        ensure!(
            opened["cwd"] == repo,
            "Git did not resolve the host-side worktree root"
        );
        world.client_call(
            "git.stage",
            json!({"host_id":host,"repository_path":repo,"paths":[file]}),
            None,
        )?;
    }
    ensure!(
        world
            .client_call(
                "git.open",
                json!({"host_id":"remote-a","repository_path":outside}),
                None
            )
            .is_err()
    );
    let remote = world.client_call(
        "terminal.create",
        json!({"host_id":"remote-a","cwd":outside}),
        None,
    )?;
    let local = world.client_call(
        "terminal.create",
        json!({"host_id":"local","cwd":subdir}),
        None,
    )?;
    let remote_id = remote["id"]
        .as_str()
        .context("Remote Terminal ID missing")?
        .to_owned();
    let local_id = local["id"]
        .as_str()
        .context("Local Terminal ID missing")?
        .to_owned();
    let observed = world.wait_until(10_000, |world| {
        let snap = world.client_merged_snapshot()?;
        Ok(snap.terminal_contexts.iter().any(|ctx| {
            ctx.terminal_id == remote_id
                && ctx.cwd.as_deref() == Some(outside.as_str())
                && ctx.git.is_none()
                && !ctx.terminal.is_empty()
        }) && snap.terminal_contexts.iter().any(|ctx| {
            ctx.terminal_id == local_id && ctx.git.as_ref().is_some_and(|git| git.root == repo)
        }))
    });
    if let Err(error) = observed {
        let snapshot = world.client_merged_snapshot()?;
        let observed = snapshot
            .terminal_contexts
            .iter()
            .filter(|ctx| ctx.terminal_id == local_id || ctx.terminal_id == remote_id)
            .collect::<Vec<_>>();
        let terminals = snapshot
            .terminals
            .iter()
            .filter(|t| t.id == local_id || t.id == remote_id)
            .collect::<Vec<_>>();
        anyhow::bail!(
            "Initial Git Terminal observations missing: {error}; IDs {local_id}, {remote_id}; contexts {observed:?}; runtimes {terminals:?}"
        );
    }
    let before = world.client_merged_snapshot()?;
    let remote_address = before
        .terminal_contexts
        .iter()
        .find(|ctx| ctx.terminal_id == remote_id)
        .context("Remote Terminal observation missing")?
        .terminal
        .clone();
    let herdr = world
        .herdr("remote-a")
        .context("Remote Terminal host missing")?;
    ensure!(
        herdr.terminal_record(&remote_address).is_some(),
        "Remote Herdr record missing for {remote_address}"
    );
    herdr.set_foreground(
        &remote_address,
        Some(json!({
            "pid": 2001, "name": "bash", "argv": ["bash"], "cwd": subdir,
        })),
    );
    let observed = world.wait_until(10_000, |world| {
        Ok(world
            .client_merged_snapshot()?
            .terminal_contexts
            .iter()
            .any(|ctx| {
                ctx.terminal_id == remote_id
                    && ctx.git.as_ref().is_some_and(|git| {
                        git.root == repo && git.sync == canban_types::TerminalGitSync::Ready
                    })
            }))
    });
    let after = world.client_merged_snapshot()?;
    if let Err(error) = observed {
        let remote = world.server("remote-a").unwrap().snapshot()?;
        let raw = canban_types::split_qualified_host_id(&remote_id)
            .map_or(remote_id.as_str(), |(_, id)| id);
        let local = remote
            .terminal_contexts
            .iter()
            .find(|ctx| ctx.terminal_id == raw);
        let merged = after
            .terminal_contexts
            .iter()
            .find(|ctx| ctx.terminal_id == remote_id);
        anyhow::bail!(
            "Remote Terminal did not observe cd to {subdir}: server {local:?}; client {merged:?}; {error}"
        );
    }
    ensure!(
        after
            .terminal_contexts
            .iter()
            .filter(|ctx| ctx.terminal_id == remote_id || ctx.terminal_id == local_id)
            .all(|ctx| ctx.project_id.is_none())
    );
    let now_ms = world.now_ms();
    let seed = world.trace.seed();
    let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
    let _clock = clock.enter();
    let mut core = Core::new(ApproxTextEngine, size(px(1440.), px(900.)));
    core.set_components(nsh_base::registry());
    let probe = Probe::default();
    let capture = probe.clone();
    let before_cd = json!(before);
    let after_cd = json!(after);
    let remote_terminal = remote_id.clone();
    let local_terminal = local_id.clone();
    core.mount_root(&Root::new::<GitWorkspace>(move || GitWorkspaceProps {
        before_cd: before_cd.clone().into(),
        after_cd: after_cd.clone().into(),
        remote_terminal: remote_terminal.clone().into(),
        local_terminal: local_terminal.clone().into(),
        probe: capture.clone().into(),
        seed: seed.into(),
        now_ms: now_ms.into(),
    }));
    let mut mounted = Mounted::default();
    mounted.pump(&mut core, &clock);
    let diff_button = "View terminal changes in Git";
    if mounted.node(diff_button).is_some() {
        let _ = mounted.press(&mut core, &clock, diff_button);
    }
    ensure!(
        probe.0.lock().unwrap().page == "chats",
        "Non-Git directory opened a comparison"
    );
    mounted.press(&mut core, &clock, "Observe cd")?;
    mounted.press(&mut core, &clock, diff_button)?;
    let mut stale = drain(world, &mut core, &mut mounted, &clock, &probe, |request| {
        request.method == "git.compare" && request.params["host_id"] == "remote-a"
    })?;
    ensure!(
        stale.len() == 1 && stale[0].params["repository_path"] == repo,
        "Remote comparison used the wrong context"
    );
    mounted.press(&mut core, &clock, "Back from Git")?;
    ensure!(
        probe.0.lock().unwrap().terminal == remote_id && probe.0.lock().unwrap().page == "chats",
        "Back did not restore the original Terminal"
    );
    mounted.press(&mut core, &clock, "Select local")?;
    mounted.press(&mut core, &clock, diff_button)?;
    drain(world, &mut core, &mut mounted, &clock, &probe, |_| false)?;
    let late = complete(world, stale.remove(0))?;
    ensure!(
        late["files"]
            .as_array()
            .is_some_and(|files| files.iter().any(|file| file["filename"] == "remote.txt"))
    );
    mounted.pump(&mut core, &clock);
    {
        let observed = probe.0.lock().unwrap();
        ensure!(
            observed
                .repository
                .as_ref()
                .is_some_and(|r| r.host_id == "local" && r.root == repo)
                && observed.files.contains(&"local.txt".into())
                && !observed.files.contains(&"remote.txt".into()),
            "A late remote comparison replaced the local checkout"
        );
    }
    mounted.press(&mut core, &clock, "Back from Git")?;
    ensure!(probe.0.lock().unwrap().terminal == local_id);
    mounted.press(&mut core, &clock, "Select remote")?;
    let commit = world.client_call(
        "git.commit",
        json!({"host_id":"remote-a","repository_path":repo,"message":"Standalone checkout change"}),
        None,
    )?;
    let exec = world
        .exec_runner("remote-a")
        .context("Remote Git runner missing")?;
    let remote_before = exec.remote_ref_sha(&repo, "origin", "main");
    let sync_button = "Sync Git branch main (pull & push)";
    mounted.press(&mut core, &clock, sync_button)?;
    let mut pending = drain(world, &mut core, &mut mounted, &clock, &probe, |request| {
        request.method == "git.sync"
    })?;
    ensure!(
        pending.len() == 1 && pending[0].params["terminal_id"] == remote_id,
        "Sync did not target the current Terminal"
    );
    let push = complete(world, pending.remove(0))?;
    ensure!(
        push["pushed"] == true
            && exec.remote_ref_sha(&repo, "origin", "main").as_deref() == commit["sha"].as_str()
    );
    ensure!(
        world
            .exec_runner("local")
            .unwrap()
            .remote_ref_sha(&repo, "origin", "main")
            == remote_before
    );
    mounted.pump(&mut core, &clock);
    let upstream = exec.advance_remote_ref(&repo, "origin", "main")?;
    mounted.press(&mut core, &clock, sync_button)?;
    drain(world, &mut core, &mut mounted, &clock, &probe, |_| false)?;
    ensure!(
        exec.head_sha(&repo).as_deref() == Some(upstream.as_str()),
        "Sync did not fast-forward the standalone checkout"
    );

    herdr.finish_terminal(&remote_address, 0, "done");
    if let Some(ctx) = after
        .terminal_contexts
        .iter()
        .find(|ctx| ctx.terminal_id == local_id)
    {
        world
            .herdr("local")
            .unwrap()
            .finish_terminal(&ctx.terminal, 0, "done");
    }
    world.hit("herdr.standalone_git_workbench");
    Ok(())
}
