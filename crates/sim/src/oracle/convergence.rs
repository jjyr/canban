//! Multi-host, client, and WebUI snapshot convergence assertions plus deterministic
//! canonical state digesting.

use anyhow::{Context, Result, bail, ensure};
use canban_types::{
    Card, EnvEntryMeta, HostConnectionState, HumanGate, Snapshot, SyncItemState, WorkflowRun,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use super::{
    StepSnapshotCache, entity_belongs_to_host, normalize_client_host_id, strip_host_prefix,
};
use crate::world::SimWorld;

pub(super) fn check_client_server_convergence_cached(
    world: &SimWorld,
    cache: &StepSnapshotCache,
    allow_failed_ids: &BTreeSet<String>,
    allow_failed: impl Fn(&canban_types::SyncItemView) -> bool,
) -> Result<()> {
    let local_global_env = cache.server("local-server").map(|s| &s.global_env);

    for client_name in world.client_names() {
        let has_local = world
            .client_named(&client_name)
            .is_some_and(|c| c.capabilities().local_host);
        let merged = cache
            .client(&client_name)
            .with_context(|| format!("missing cached snapshot for client '{client_name}'"))?;
        let summaries = world.client_host_summaries_on(&client_name);
        let sync_items = world.client_sync_items_on(&client_name);

        let mut conflict_cards: BTreeSet<(String, String)> = BTreeSet::new();
        for item in &sync_items {
            match item.state {
                SyncItemState::Conflict => {
                    let raw_cid = strip_host_prefix(&item.card_id);
                    conflict_cards.insert((item.host_id.clone(), raw_cid));
                }
                SyncItemState::Failed => {
                    if !allow_failed_ids.contains(&item.mutation_id) && !allow_failed(item) {
                        bail!(
                            "[{client_name}] Unexpected Failed sync item {} on host {} during convergence check: {:?}",
                            item.mutation_id,
                            item.host_id,
                            item.message
                        );
                    }
                    let raw_cid = strip_host_prefix(&item.card_id);
                    conflict_cards.insert((item.host_id.clone(), raw_cid));
                }
                SyncItemState::Queued | SyncItemState::InFlight => {}
            }
        }

        let env_status = world.client_global_env_status_on(&client_name);

        for (host_name, handle) in &world.servers {
            if handle.server().is_none() {
                continue;
            }
            let client_host_id = if host_name == "local-server" {
                "local"
            } else {
                host_name.as_str()
            };
            if client_host_id == "local" && !has_local {
                continue;
            }
            if let Some(summary) = summaries.iter().find(|s| s.id == client_host_id) {
                let is_disabled = matches!(
                    &summary.connection,
                    HostConnectionState::Offline { error, .. }
                        if error.eq_ignore_ascii_case("disabled")
                );
                if is_disabled {
                    continue;
                }
                ensure!(
                    matches!(summary.connection, HostConnectionState::Connected { .. }),
                    "[{client_name}][{client_host_id}] enabled server is NOT Connected at quiescence (state={:?})",
                    summary.connection
                );
            } else if client_host_id != "local" {
                bail!(
                    "[{client_name}][{client_host_id}] live remote host missing from client host_summaries at quiescence"
                );
            }

            let Some(srv_snap) = cache.server(host_name) else {
                continue;
            };
            assert_host_converged(client_host_id, srv_snap, merged, &conflict_cards)
                .with_context(|| format!("client '{client_name}' convergence check failed"))?;

            if has_local
                && client_host_id != "local"
                && env_status.synced_hosts.iter().any(|h| h == client_host_id)
                && let Some(local_env) = local_global_env
            {
                ensure!(
                    &srv_snap.global_env == local_env,
                    "[{client_name}][{client_host_id}] global_env diverged from local-server despite synced_hosts membership: server={:?} local={:?}",
                    srv_snap.global_env,
                    local_env
                );
            }

            if has_local
                && client_host_id != "local"
                && let Some(local_snap) = cache.server("local-server")
            {
                assert_cross_host_global_snippets_converged(
                    &client_name,
                    client_host_id,
                    local_snap,
                    srv_snap,
                )?;
            }
        }
    }
    Ok(())
}

fn assert_cross_host_global_snippets_converged(
    client_name: &str,
    remote_host_id: &str,
    local_snap: &Snapshot,
    remote_snap: &Snapshot,
) -> Result<()> {
    ensure!(
        local_snap.global_snippets_fingerprint.is_some()
            && local_snap.global_snippets_fingerprint == remote_snap.global_snippets_fingerprint,
        "[{client_name}][{remote_host_id}] global_snippets_fingerprint diverged at quiescence: local={:?} remote={:?}",
        local_snap.global_snippets_fingerprint,
        remote_snap.global_snippets_fingerprint,
    );
    let local_globals: BTreeMap<&str, &canban_types::PromptSnippet> = local_snap
        .prompt_snippets
        .iter()
        .filter(|s| s.scope == canban_types::PromptSnippetScope::Global)
        .map(|s| (s.id.as_str(), s))
        .collect();
    let remote_globals: BTreeMap<&str, &canban_types::PromptSnippet> = remote_snap
        .prompt_snippets
        .iter()
        .filter(|s| s.scope == canban_types::PromptSnippetScope::Global)
        .map(|s| (s.id.as_str(), s))
        .collect();
    let local_ids: BTreeSet<&str> = local_globals.keys().copied().collect();
    let remote_ids: BTreeSet<&str> = remote_globals.keys().copied().collect();
    ensure!(
        local_ids == remote_ids,
        "[{client_name}][{remote_host_id}] live Global prompt_snippets set diverged at quiescence (missing_on_remote={:?}, extra_on_remote={:?})",
        local_ids.difference(&remote_ids).collect::<Vec<_>>(),
        remote_ids.difference(&local_ids).collect::<Vec<_>>(),
    );
    for (id, ls) in &local_globals {
        let rs = remote_globals[id];
        ensure!(
            ls.title == rs.title
                && ls.body == rs.body
                && ls.pinned == rs.pinned
                && ls.sort_order == rs.sort_order
                && ls.revision == rs.revision
                && ls.use_count == rs.use_count
                && ls.last_used_at == rs.last_used_at,
            "[{client_name}][{remote_host_id}] Global prompt_snippet '{id}' diverged at quiescence: local={ls:?} remote={rs:?}"
        );
    }
    Ok(())
}

fn normalize_human_gate(
    gate: &Option<HumanGate>,
) -> Option<(String, Option<String>, Option<String>)> {
    gate.as_ref().map(|g| {
        (
            g.reason.clone(),
            g.terminal_id.as_deref().map(strip_host_prefix),
            g.next_stage.clone(),
        )
    })
}

fn normalize_workflow_history_entry(val: &serde_json::Value) -> serde_json::Value {
    match val {
        serde_json::Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for key in [
                "step", "visit", "event", "decision", "outcome", "status", "error", "feedback",
                "outputs",
            ] {
                if let Some(v) = map.get(key) {
                    out.insert(key.to_owned(), v.clone());
                }
            }
            serde_json::Value::Object(out)
        }
        other => other.clone(),
    }
}

fn assert_card_substantive_parity(ctx: &str, raw_id: &str, sc: &Card, mc: &Card) -> Result<()> {
    let sc_proj = strip_host_prefix(&sc.project_id);
    let mc_proj = strip_host_prefix(&mc.project_id);
    ensure!(
        mc_proj == sc_proj
            && mc.title == sc.title
            && mc.body == sc.body
            && mc.stage == sc.stage
            && mc.revision == sc.revision
            && mc.archived_at == sc.archived_at
            && mc.removed_at == sc.removed_at
            && mc.resolution == sc.resolution
            && mc.attention == sc.attention
            && normalize_human_gate(&mc.human_gate) == normalize_human_gate(&sc.human_gate)
            && mc.delivery == sc.delivery
            && mc.pull_request == sc.pull_request
            && mc.board_order == sc.board_order
            && mc.hold_auto_merge == sc.hold_auto_merge
            && mc.content == sc.content
            && mc.workspace == sc.workspace
            && mc.worktree == sc.worktree
            && mc.branch == sc.branch
            && mc.base_commit == sc.base_commit
            && mc.delivery_mode == sc.delivery_mode
            && mc.pull_request_history == sc.pull_request_history
            && mc.github_links == sc.github_links
            && mc.context_notes == sc.context_notes
            && mc.archive_error == sc.archive_error,
        "[{ctx}] Card {raw_id} diverged at quiescence:\n  server: proj={:?} title={:?} body_len={} stage={:?} rev={} archived={:?} removed={:?} res={:?} attn={:?} gate={:?} delivery={:?} mode={:?} pr={:?} pr_hist={} gh_links={} notes={:?} content={:?} ws={:?} wt={:?} branch={:?} base={:?} archive_err={:?} order={:?} hold={}\n  client: proj={:?} title={:?} body_len={} stage={:?} rev={} archived={:?} removed={:?} res={:?} attn={:?} gate={:?} delivery={:?} mode={:?} pr={:?} pr_hist={} gh_links={} notes={:?} content={:?} ws={:?} wt={:?} branch={:?} base={:?} archive_err={:?} order={:?} hold={}",
        sc_proj,
        sc.title,
        sc.body.len(),
        sc.stage,
        sc.revision,
        sc.archived_at,
        sc.removed_at,
        sc.resolution,
        sc.attention,
        sc.human_gate,
        sc.delivery,
        sc.delivery_mode,
        sc.pull_request,
        sc.pull_request_history.len(),
        sc.github_links.len(),
        sc.context_notes,
        sc.content,
        sc.workspace,
        sc.worktree,
        sc.branch,
        sc.base_commit,
        sc.archive_error,
        sc.board_order,
        sc.hold_auto_merge,
        mc_proj,
        mc.title,
        mc.body.len(),
        mc.stage,
        mc.revision,
        mc.archived_at,
        mc.removed_at,
        mc.resolution,
        mc.attention,
        mc.human_gate,
        mc.delivery,
        mc.delivery_mode,
        mc.pull_request,
        mc.pull_request_history.len(),
        mc.github_links.len(),
        mc.context_notes,
        mc.content,
        mc.workspace,
        mc.worktree,
        mc.branch,
        mc.base_commit,
        mc.archive_error,
        mc.board_order,
        mc.hold_auto_merge,
    );
    Ok(())
}

fn assert_workflow_run_substantive_parity(
    ctx: &str,
    raw_id: &str,
    sr: &WorkflowRun,
    mr: &WorkflowRun,
) -> Result<()> {
    let srv_card = sr.card_id.as_deref().map(strip_host_prefix);
    let cli_card = mr.card_id.as_deref().map(strip_host_prefix);
    ensure!(
        mr.state == sr.state
            && mr.step == sr.step
            && mr.visit == sr.visit
            && cli_card == srv_card
            && mr.outputs == sr.outputs
            && mr.error == sr.error
            && mr.history.len() == sr.history.len(),
        "[{ctx}] WorkflowRun {raw_id} diverged:\n  server=(state={}, step={:?}, visit={}, card={:?}, error={:?}, outputs={:?}, history_len={})\n  client=(state={}, step={:?}, visit={}, card={:?}, error={:?}, outputs={:?}, history_len={})",
        sr.state,
        sr.step,
        sr.visit,
        srv_card,
        sr.error,
        sr.outputs,
        sr.history.len(),
        mr.state,
        mr.step,
        mr.visit,
        cli_card,
        mr.error,
        mr.outputs,
        mr.history.len(),
    );
    for (idx, (sh, mh)) in sr.history.iter().zip(mr.history.iter()).enumerate() {
        let norm_s = normalize_workflow_history_entry(sh);
        let norm_m = normalize_workflow_history_entry(mh);
        ensure!(
            norm_s == norm_m,
            "[{ctx}] WorkflowRun {raw_id} history[{idx}] step outcome diverged:\n  server={norm_s}\n  client={norm_m}",
        );
    }
    Ok(())
}

fn normalize_thread_id(id: &str) -> String {
    let unqualified = strip_host_prefix(id);
    if let Some(rest) = unqualified.strip_prefix("thread:card:") {
        format!("thread:card:{}", strip_host_prefix(rest))
    } else if let Some(rest) = unqualified.strip_prefix("thread:autopilot:") {
        format!("thread:autopilot:{}", strip_host_prefix(rest))
    } else {
        unqualified
    }
}

fn assert_prompt_snippets_parity(
    ctx: &str,
    host_id: &str,
    server_snap: &Snapshot,
    client_snap: &Snapshot,
    is_multihost_merged: bool,
) -> Result<()> {
    let has_local_merged =
        is_multihost_merged && client_snap.client.host_summaries.contains_key("local");
    let merged_global_ids_on_other_hosts: BTreeSet<String> =
        if is_multihost_merged && !has_local_merged {
            client_snap
                .prompt_snippets
                .iter()
                .filter(|s| {
                    s.scope == canban_types::PromptSnippetScope::Global
                        && !entity_belongs_to_host(client_snap, &s.id, host_id)
                })
                .map(|s| strip_host_prefix(&s.id))
                .collect()
        } else {
            BTreeSet::new()
        };
    let srv_snippets: BTreeMap<String, &canban_types::PromptSnippet> = server_snap
        .prompt_snippets
        .iter()
        .filter(|s| {
            // Desktop merged snapshots own all Global snippets under `"local"` (replicated
            // bidirectionally via `GlobalSnippetReplicator`); remote hosts contribute only
            // Project-scoped snippets to the merged view.
            if has_local_merged
                && host_id != "local"
                && s.scope == canban_types::PromptSnippetScope::Global
            {
                return false;
            }
            // Pure-remote multi-host merged snapshots deduplicate Global snippets across remote
            // hosts (first host wins); skip here only when another remote host already owns that
            // Global snippet ID in `client_snap`.
            if is_multihost_merged
                && !has_local_merged
                && s.scope == canban_types::PromptSnippetScope::Global
                && merged_global_ids_on_other_hosts.contains(&strip_host_prefix(&s.id))
            {
                return false;
            }
            true
        })
        .map(|s| (strip_host_prefix(&s.id), s))
        .collect();
    let mut cli_snippets: BTreeMap<String, &canban_types::PromptSnippet> = BTreeMap::new();
    for s in &client_snap.prompt_snippets {
        if !entity_belongs_to_host(client_snap, &s.id, host_id) {
            continue;
        }
        if has_local_merged && host_id != "local" {
            ensure!(
                s.scope == canban_types::PromptSnippetScope::Project,
                "[{ctx}] REMOTE HOST '{host_id}' MUST NOT CONTRIBUTE GLOBAL SNIPPET '{}' TO DESKTOP MERGED SNAPSHOT",
                s.id
            );
        }
        let raw_id = strip_host_prefix(&s.id);
        ensure!(
            cli_snippets.insert(raw_id.clone(), s).is_none(),
            "[{ctx}] DUPLICATE PROMPT_SNIPPET ID: '{raw_id}'"
        );
    }
    if has_local_merged && host_id == "local" {
        let mut seen_globals = BTreeSet::new();
        for s in &client_snap.prompt_snippets {
            if s.scope == canban_types::PromptSnippetScope::Global {
                let raw_id = strip_host_prefix(&s.id);
                ensure!(
                    seen_globals.insert(raw_id.clone()),
                    "[{ctx}] DUPLICATE GLOBAL PROMPT_SNIPPET '{raw_id}' IN DESKTOP MERGED SNAPSHOT"
                );
            }
        }
    }
    let srv_ids: BTreeSet<&str> = srv_snippets.keys().map(String::as_str).collect();
    let cli_ids: BTreeSet<&str> = cli_snippets.keys().map(String::as_str).collect();
    ensure!(
        srv_ids == cli_ids,
        "[{ctx}] PROMPT_SNIPPETS SET MISMATCH (missing={:?}, ghost={:?})",
        srv_ids.difference(&cli_ids).collect::<Vec<_>>(),
        cli_ids.difference(&srv_ids).collect::<Vec<_>>(),
    );
    for (raw_id, ss) in &srv_snippets {
        let cs = cli_snippets[raw_id];
        let s_pid = ss.project_id.as_deref().map(strip_host_prefix);
        let c_pid = cs.project_id.as_deref().map(strip_host_prefix);
        ensure!(
            cs.scope == ss.scope
                && c_pid == s_pid
                && cs.title == ss.title
                && cs.body == ss.body
                && cs.pinned == ss.pinned
                && cs.sort_order == ss.sort_order
                && cs.revision == ss.revision
                && cs.use_count == ss.use_count
                && cs.last_used_at == ss.last_used_at,
            "[{ctx}] PROMPT_SNIPPET '{raw_id}' DIVERGED: server={ss:?} client={cs:?}"
        );
    }
    Ok(())
}

fn assert_queued_workflows_parity(
    ctx: &str,
    host_id: &str,
    server_snap: &Snapshot,
    client_snap: &Snapshot,
) -> Result<()> {
    let srv_queued: BTreeMap<String, &canban_types::QueuedWorkflowTrigger> = server_snap
        .queued_workflows
        .iter()
        .map(|q| (normalize_thread_id(&q.thread_id), q))
        .collect();
    let mut cli_queued: BTreeMap<String, &canban_types::QueuedWorkflowTrigger> = BTreeMap::new();
    for q in &client_snap.queued_workflows {
        if !entity_belongs_to_host(client_snap, &q.thread_id, host_id) {
            continue;
        }
        let raw_tid = normalize_thread_id(&q.thread_id);
        ensure!(
            cli_queued.insert(raw_tid.clone(), q).is_none(),
            "[{ctx}] DUPLICATE QUEUED_WORKFLOW THREAD_ID: '{raw_tid}'"
        );
    }
    let srv_tids: BTreeSet<&str> = srv_queued.keys().map(String::as_str).collect();
    let cli_tids: BTreeSet<&str> = cli_queued.keys().map(String::as_str).collect();
    ensure!(
        srv_tids == cli_tids,
        "[{ctx}] QUEUED_WORKFLOWS SET MISMATCH (missing={:?}, ghost={:?})",
        srv_tids.difference(&cli_tids).collect::<Vec<_>>(),
        cli_tids.difference(&srv_tids).collect::<Vec<_>>(),
    );
    for (raw_tid, sq) in &srv_queued {
        let cq = cli_queued[raw_tid];
        let s_pid = strip_host_prefix(&sq.project_id);
        let c_pid = strip_host_prefix(&cq.project_id);
        let s_cid = sq.card_id.as_deref().map(strip_host_prefix);
        let c_cid = cq.card_id.as_deref().map(strip_host_prefix);
        let s_after = sq.after_message_id.as_deref().map(strip_host_prefix);
        let c_after = cq.after_message_id.as_deref().map(strip_host_prefix);
        ensure!(
            c_pid == s_pid
                && c_cid == s_cid
                && cq.workflow_id == sq.workflow_id
                && cq.workflow_name == sq.workflow_name
                && cq.entry == sq.entry
                && cq.request_key == sq.request_key
                && c_after == s_after,
            "[{ctx}] QUEUED_WORKFLOW '{raw_tid}' DIVERGED: server={sq:?} client={cq:?}"
        );
    }
    Ok(())
}

fn assert_manual_workflows_parity(
    ctx: &str,
    host_id: &str,
    server_snap: &Snapshot,
    client_snap: &Snapshot,
) -> Result<()> {
    type ManualKey = (String, String, String);

    let mut srv_proj: BTreeMap<ManualKey, &canban_types::ManualWorkflowOption> = BTreeMap::new();
    let mut srv_global: BTreeMap<ManualKey, &canban_types::ManualWorkflowOption> = BTreeMap::new();
    for mw in &server_snap.manual_workflows {
        let key = (
            strip_host_prefix(&mw.project_id),
            mw.workflow_id.clone(),
            mw.entry.clone(),
        );
        if canban_types::is_global_project_id(&mw.project_id) {
            srv_global.insert(key, mw);
        } else {
            srv_proj.insert(key, mw);
        }
    }

    let mut cli_proj: BTreeMap<ManualKey, &canban_types::ManualWorkflowOption> = BTreeMap::new();
    let mut cli_global: BTreeMap<ManualKey, &canban_types::ManualWorkflowOption> = BTreeMap::new();
    for mw in &client_snap.manual_workflows {
        if canban_types::is_global_project_id(&mw.project_id) {
            let key = (
                strip_host_prefix(&mw.project_id),
                mw.workflow_id.clone(),
                mw.entry.clone(),
            );
            ensure!(
                cli_global.insert(key.clone(), mw).is_none(),
                "[{ctx}] DUPLICATE GLOBAL MANUAL_WORKFLOW: {key:?}"
            );
        } else {
            if !entity_belongs_to_host(client_snap, &mw.project_id, host_id) {
                continue;
            }
            let key = (
                strip_host_prefix(&mw.project_id),
                mw.workflow_id.clone(),
                mw.entry.clone(),
            );
            ensure!(
                cli_proj.insert(key.clone(), mw).is_none(),
                "[{ctx}] DUPLICATE PROJECT MANUAL_WORKFLOW: {key:?}"
            );
        }
    }

    let srv_proj_keys: BTreeSet<&ManualKey> = srv_proj.keys().collect();
    let cli_proj_keys: BTreeSet<&ManualKey> = cli_proj.keys().collect();
    ensure!(
        srv_proj_keys == cli_proj_keys,
        "[{ctx}] MANUAL_WORKFLOWS (PROJECT) SET MISMATCH (missing={:?}, ghost={:?})",
        srv_proj_keys.difference(&cli_proj_keys).collect::<Vec<_>>(),
        cli_proj_keys.difference(&srv_proj_keys).collect::<Vec<_>>(),
    );
    for (key, sm) in &srv_proj {
        let cm = cli_proj[key];
        ensure!(
            cm.workflow_name == sm.workflow_name && cm.step_summary == sm.step_summary,
            "[{ctx}] MANUAL_WORKFLOW {key:?} DIVERGED: server={sm:?} client={cm:?}"
        );
    }

    let single_host_snapshot = client_snap.client.host_summaries.len() <= 1;
    if single_host_snapshot {
        let srv_global_keys: BTreeSet<&ManualKey> = srv_global.keys().collect();
        let cli_global_keys: BTreeSet<&ManualKey> = cli_global.keys().collect();
        ensure!(
            srv_global_keys == cli_global_keys,
            "[{ctx}] MANUAL_WORKFLOWS (GLOBAL) SET MISMATCH (missing={:?}, ghost={:?})",
            srv_global_keys
                .difference(&cli_global_keys)
                .collect::<Vec<_>>(),
            cli_global_keys
                .difference(&srv_global_keys)
                .collect::<Vec<_>>(),
        );
    }
    for (key, sm) in &srv_global {
        let Some(cm) = cli_global.get(key) else {
            bail!("[{ctx}] GLOBAL MANUAL_WORKFLOW {key:?} missing from client snapshot");
        };
        ensure!(
            cm.workflow_name == sm.workflow_name && cm.step_summary == sm.step_summary,
            "[{ctx}] GLOBAL MANUAL_WORKFLOW {key:?} DIVERGED: server={sm:?} client={cm:?}"
        );
    }

    Ok(())
}

/// Reusable quiescent Server <-> WebUI (`WebUiSimSession` / `WebSyncEngine`) convergence oracle.
///
/// Compares substantive Tasks (`projects`, `cards`, `workflow_runs`), Conversations & Bots
/// (`chat_threads`, `bots`, `bot_schedules`, `pending_actions`, `acp_sessions`,
/// `channel_accounts`, `channel_bindings`, `channel_pairings`, `project_autopilots`), and
/// newly shipped collections preserved by `strip_for_mobile()` (`prompt_snippets`,
/// `queued_workflows`, `manual_workflows`) with bidirectional set equality —
/// catching BOTH missing items AND ghost deleted items AND duplicate rows on WebUI!
pub fn assert_webui_snapshot_converged(
    server_snap: &Snapshot,
    webui_snap: &Snapshot,
    host_id: &str,
) -> Result<()> {
    let ctx = format!("webui][{host_id}");

    // 1. Projects bidirectional parity.
    let srv_projects: BTreeMap<String, &canban_types::Project> = server_snap
        .projects
        .iter()
        .map(|p| (strip_host_prefix(&p.id), p))
        .collect();
    let mut web_projects: BTreeMap<String, &canban_types::Project> = BTreeMap::new();
    for p in &webui_snap.projects {
        if !entity_belongs_to_host(webui_snap, &p.id, host_id) {
            continue;
        }
        let raw_id = strip_host_prefix(&p.id);
        ensure!(
            web_projects.insert(raw_id.clone(), p).is_none(),
            "[{ctx}] WEBUI DUPLICATE PROJECT ID: '{raw_id}'"
        );
    }
    let srv_proj_ids: BTreeSet<&str> = srv_projects.keys().map(String::as_str).collect();
    let web_proj_ids: BTreeSet<&str> = web_projects.keys().map(String::as_str).collect();
    ensure!(
        srv_proj_ids == web_proj_ids,
        "[{ctx}] WEBUI PROJECT SET MISMATCH (missing={:?}, ghost={:?})",
        srv_proj_ids.difference(&web_proj_ids).collect::<Vec<_>>(),
        web_proj_ids.difference(&srv_proj_ids).collect::<Vec<_>>(),
    );
    for (raw_id, sp) in &srv_projects {
        let wp = web_projects[raw_id];
        ensure!(
            wp.name == sp.name && wp.directory == sp.directory,
            "[{ctx}] WEBUI PROJECT '{raw_id}' DIVERGED: server=({:?},{:?}) webui=({:?},{:?})",
            sp.name,
            sp.directory,
            wp.name,
            wp.directory
        );
    }

    // 2. Cards bidirectional set equality + full substantive content parity.
    let srv_cards: BTreeMap<String, &Card> = server_snap
        .cards
        .iter()
        .map(|c| (strip_host_prefix(&c.id), c))
        .collect();
    let mut web_cards: BTreeMap<String, &Card> = BTreeMap::new();
    for c in &webui_snap.cards {
        if !entity_belongs_to_host(webui_snap, &c.id, host_id) {
            continue;
        }
        let raw_id = strip_host_prefix(&c.id);
        ensure!(
            web_cards.insert(raw_id.clone(), c).is_none(),
            "[{ctx}] WEBUI DUPLICATE CARD ID: '{raw_id}'"
        );
    }
    let srv_card_ids: BTreeSet<&str> = srv_cards.keys().map(String::as_str).collect();
    let web_card_ids: BTreeSet<&str> = web_cards.keys().map(String::as_str).collect();
    ensure!(
        srv_card_ids == web_card_ids,
        "[{ctx}] WEBUI CARD SET MISMATCH (missing={:?}, ghost={:?})",
        srv_card_ids.difference(&web_card_ids).collect::<Vec<_>>(),
        web_card_ids.difference(&srv_card_ids).collect::<Vec<_>>(),
    );
    for (raw_id, sc) in &srv_cards {
        let wc = web_cards[raw_id];
        assert_card_substantive_parity(&ctx, raw_id, sc, wc)?;
    }

    // 3. WorkflowRuns bidirectional set equality + substantive content parity.
    let srv_runs: BTreeMap<String, &WorkflowRun> = server_snap
        .workflow_runs
        .iter()
        .map(|r| (strip_host_prefix(&r.id), r))
        .collect();
    let mut web_runs: BTreeMap<String, &WorkflowRun> = BTreeMap::new();
    for r in &webui_snap.workflow_runs {
        if !entity_belongs_to_host(webui_snap, &r.id, host_id) {
            continue;
        }
        let raw_id = strip_host_prefix(&r.id);
        ensure!(
            web_runs.insert(raw_id.clone(), r).is_none(),
            "[{ctx}] WEBUI DUPLICATE WORKFLOW_RUN ID: '{raw_id}'"
        );
    }
    let srv_run_ids: BTreeSet<&str> = srv_runs.keys().map(String::as_str).collect();
    let web_run_ids: BTreeSet<&str> = web_runs.keys().map(String::as_str).collect();
    ensure!(
        srv_run_ids == web_run_ids,
        "[{ctx}] WEBUI WORKFLOW_RUN SET MISMATCH (missing={:?}, ghost={:?})",
        srv_run_ids.difference(&web_run_ids).collect::<Vec<_>>(),
        web_run_ids.difference(&srv_run_ids).collect::<Vec<_>>(),
    );
    for (raw_id, sr) in &srv_runs {
        let wr = web_runs[raw_id];
        assert_workflow_run_substantive_parity(&ctx, raw_id, sr, wr)?;
    }

    // 4. Conversations, Bots & ProjectAutopilots bidirectional set equality + substantive parity.
    crate::oracle_bots::assert_bots_snapshot_parity(server_snap, webui_snap, host_id, "webui")?;

    // 5. PromptSnippets, QueuedWorkflows & ManualWorkflows (all preserved by `strip_for_mobile()`).
    assert_prompt_snippets_parity(&ctx, host_id, server_snap, webui_snap, false)?;
    assert_queued_workflows_parity(&ctx, host_id, server_snap, webui_snap)?;
    assert_manual_workflows_parity(&ctx, host_id, server_snap, webui_snap)?;

    Ok(())
}

pub fn assert_host_converged(
    host_id: &str,
    server_snap: &Snapshot,
    merged: &Snapshot,
    conflict_cards: &BTreeSet<(String, String)>,
) -> Result<()> {
    ensure!(
        server_snap.client.is_empty(),
        "[{host_id}] server-emitted Snapshot leaked non-empty client metadata: {:?}",
        server_snap.client
    );
    let owner_of =
        |entity_id: &str| -> &str { merged.client.host_for(entity_id).unwrap_or("local") };

    // 1. Projects convergence.
    let srv_projects: BTreeMap<&str, &canban_types::Project> = server_snap
        .projects
        .iter()
        .map(|p| (p.id.as_str(), p))
        .collect();
    let mut merged_projects: BTreeMap<String, &canban_types::Project> = BTreeMap::new();
    for p in &merged.projects {
        if owner_of(&p.id) == host_id {
            merged_projects.insert(strip_host_prefix(&p.id), p);
        }
    }
    ensure!(
        srv_projects.len() == merged_projects.len(),
        "[{host_id}] project count mismatch at quiescence: server={} client_merged={}",
        srv_projects.len(),
        merged_projects.len()
    );
    for (raw_id, sp) in &srv_projects {
        let Some(mp) = merged_projects.get(*raw_id) else {
            bail!("[{host_id}] Project {raw_id} missing from client merged_snapshot at quiescence");
        };
        ensure!(
            mp.name == sp.name && mp.directory == sp.directory,
            "[{host_id}] Project {raw_id} diverged: server=({:?},{:?}) client=({:?},{:?})",
            sp.name,
            sp.directory,
            mp.name,
            mp.directory
        );
    }

    // 2. Full normalized Card fields convergence (exempting only specific conflict cards).
    let srv_cards: BTreeMap<&str, &Card> = server_snap
        .cards
        .iter()
        .map(|c| (c.id.as_str(), c))
        .collect();
    let mut merged_cards: BTreeMap<String, &Card> = BTreeMap::new();
    for c in &merged.cards {
        if owner_of(&c.id) == host_id {
            let raw_id = strip_host_prefix(&c.id);
            ensure!(
                merged_cards.insert(raw_id.clone(), c).is_none(),
                "[{host_id}] duplicate Card ID '{raw_id}' in client merged_snapshot at quiescence"
            );
        }
    }
    let non_conflict_srv: BTreeSet<&str> = srv_cards
        .keys()
        .copied()
        .filter(|cid| !conflict_cards.contains(&(host_id.to_owned(), (*cid).to_owned())))
        .collect();
    let non_conflict_merged: BTreeSet<&str> = merged_cards
        .keys()
        .map(String::as_str)
        .filter(|cid| !conflict_cards.contains(&(host_id.to_owned(), (*cid).to_owned())))
        .collect();
    ensure!(
        non_conflict_srv == non_conflict_merged,
        "[{host_id}] non-conflict card ID set mismatch at quiescence: server={non_conflict_srv:?} client_merged={non_conflict_merged:?}"
    );
    for raw_id in non_conflict_srv {
        let sc = srv_cards[raw_id];
        let mc = merged_cards[raw_id];
        assert_card_substantive_parity(host_id, raw_id, sc, mc)?;
    }

    // Per-column board_cmp ordering convergence for non-conflict cards.
    let mut srv_cols: BTreeMap<(&str, &str), Vec<&Card>> = BTreeMap::new();
    for c in &server_snap.cards {
        if c.active() && !conflict_cards.contains(&(host_id.to_owned(), c.id.clone())) {
            srv_cols
                .entry((c.project_id.as_str(), c.stage.as_str()))
                .or_default()
                .push(c);
        }
    }
    let mut cli_cols: BTreeMap<(String, String), Vec<(String, &Card)>> = BTreeMap::new();
    for c in &merged.cards {
        if owner_of(&c.id) != host_id || !c.active() {
            continue;
        }
        let raw_cid = strip_host_prefix(&c.id);
        if conflict_cards.contains(&(host_id.to_owned(), raw_cid.clone())) {
            continue;
        }
        cli_cols
            .entry((strip_host_prefix(&c.project_id), c.stage.clone()))
            .or_default()
            .push((raw_cid, c));
    }
    for ((pid, stage), mut scards) in srv_cols {
        scards.sort_by(|a, b| a.board_cmp(b));
        let srv_order: Vec<&str> = scards.iter().map(|c| c.id.as_str()).collect();
        let mut ccards = cli_cols
            .remove(&(pid.to_owned(), stage.to_owned()))
            .unwrap_or_default();
        ccards.sort_by(|a, b| a.1.board_cmp(b.1));
        let cli_order: Vec<&str> = ccards.iter().map(|(raw, _)| raw.as_str()).collect();
        ensure!(
            srv_order == cli_order,
            "[{host_id}] column ({pid}, {stage}) board_cmp order diverged at quiescence: server={srv_order:?} client={cli_order:?}"
        );
    }

    // 3. WorkflowRuns convergence.
    let srv_runs: BTreeMap<&str, &WorkflowRun> = server_snap
        .workflow_runs
        .iter()
        .map(|r| (r.id.as_str(), r))
        .collect();
    let mut merged_runs: BTreeMap<String, &WorkflowRun> = BTreeMap::new();
    for r in &merged.workflow_runs {
        if owner_of(&r.id) == host_id {
            let raw_id = strip_host_prefix(&r.id);
            ensure!(
                merged_runs.insert(raw_id, r).is_none(),
                "[{host_id}] duplicate WorkflowRun ID {} in client merged_snapshot",
                r.id
            );
        }
    }
    ensure!(
        srv_runs.len() == merged_runs.len(),
        "[{host_id}] workflow_runs count mismatch: server={} client={}",
        srv_runs.len(),
        merged_runs.len()
    );
    for (raw_id, sr) in &srv_runs {
        let Some(mr) = merged_runs.get(*raw_id) else {
            bail!("[{host_id}] WorkflowRun {raw_id} missing from client merged_snapshot");
        };
        assert_workflow_run_substantive_parity(host_id, raw_id, sr, mr)?;
    }

    // 4. Terminals convergence.
    let srv_terms: BTreeMap<&str, &canban_types::TerminalEntry> = server_snap
        .terminals
        .iter()
        .map(|t| (t.id.as_str(), t))
        .collect();
    let mut merged_terms: BTreeMap<String, &canban_types::TerminalEntry> = BTreeMap::new();
    for t in &merged.terminals {
        if owner_of(&t.id) == host_id {
            let raw_id = strip_host_prefix(&t.id);
            ensure!(
                merged_terms.insert(raw_id, t).is_none(),
                "[{host_id}] duplicate Terminal ID {} in client merged_snapshot",
                t.id
            );
        }
    }
    ensure!(
        srv_terms.len() == merged_terms.len(),
        "[{host_id}] terminals count mismatch: server={} client={}",
        srv_terms.len(),
        merged_terms.len()
    );
    for (raw_id, st) in &srv_terms {
        let Some(mt) = merged_terms.get(*raw_id) else {
            bail!("[{host_id}] Terminal {raw_id} missing from client merged_snapshot");
        };
        let srv_agent = st
            .agent
            .as_ref()
            .map(|a| (&a.state, &a.connection_state, &a.terminal));
        let cli_agent = mt
            .agent
            .as_ref()
            .map(|a| (&a.state, &a.connection_state, &a.terminal));
        ensure!(
            srv_agent == cli_agent,
            "[{host_id}] Terminal {raw_id} agent diverged: server={srv_agent:?} client={cli_agent:?}"
        );
    }

    // 5. CardReads convergence (for non-conflict cards).
    let mut merged_reads: BTreeMap<String, u64> = BTreeMap::new();
    for cr in &merged.card_reads {
        if owner_of(&cr.card_id) == host_id {
            merged_reads.insert(strip_host_prefix(&cr.card_id), cr.sequence);
        }
    }
    for sr in &server_snap.card_reads {
        if conflict_cards.contains(&(host_id.to_owned(), sr.card_id.clone())) {
            continue;
        }
        let cli_seq = merged_reads.get(&sr.card_id).copied().unwrap_or(0);
        ensure!(
            cli_seq == sr.sequence,
            "[{host_id}] CardRead for {} diverged: server={} client={}",
            sr.card_id,
            sr.sequence,
            cli_seq
        );
    }

    // 6. Reminders convergence (excluding conflict cards).
    let srv_rems: BTreeSet<(String, String, bool, bool)> =
        canban_notifications::reminders(server_snap)
            .into_iter()
            .filter(|r| !conflict_cards.contains(&(host_id.to_owned(), r.card_id.clone())))
            .map(|r| (r.id, r.card_id, r.unread, r.pending))
            .collect();
    let merged_rems: BTreeSet<(String, String, bool, bool)> =
        canban_notifications::reminders(merged)
            .into_iter()
            .filter(|r| owner_of(&r.card_id) == host_id)
            .map(|r| {
                (
                    strip_host_prefix(&r.id),
                    strip_host_prefix(&r.card_id),
                    r.unread,
                    r.pending,
                )
            })
            .filter(|(_, raw_cid, _, _)| {
                !conflict_cards.contains(&(host_id.to_owned(), raw_cid.clone()))
            })
            .collect();
    ensure!(
        srv_rems == merged_rems,
        "[{host_id}] reminders diverged at quiescence:\n  server={srv_rems:?}\n  client={merged_rems:?}"
    );

    // 7. Empty `pending_sync` for all non-conflict cards owned by `host_id`.
    for (cid, mark) in &merged.client.pending_sync {
        if owner_of(cid) != host_id {
            continue;
        }
        let raw_cid = strip_host_prefix(cid);
        if !conflict_cards.contains(&(host_id.to_owned(), raw_cid.clone())) {
            bail!(
                "[{host_id}] non-conflict Card {raw_cid} still has pending_sync={mark:?} at quiescence"
            );
        }
    }

    // 8. MergeBatches convergence.
    let srv_batches: BTreeMap<&str, &canban_types::MergeBatch> = server_snap
        .merge_batches
        .iter()
        .map(|b| (b.id.as_str(), b))
        .collect();
    let mut merged_batches: BTreeMap<String, &canban_types::MergeBatch> = BTreeMap::new();
    for b in &merged.merge_batches {
        if owner_of(&b.id) == host_id {
            merged_batches.insert(strip_host_prefix(&b.id), b);
        }
    }
    ensure!(
        srv_batches.len() == merged_batches.len(),
        "[{host_id}] merge_batches count mismatch: server={} client={}",
        srv_batches.len(),
        merged_batches.len()
    );
    for (raw_id, sb) in &srv_batches {
        let Some(mb) = merged_batches.get(*raw_id) else {
            bail!("[{host_id}] MergeBatch {raw_id} missing from client merged_snapshot");
        };
        ensure!(
            mb.state == sb.state
                && mb.failure_kind == sb.failure_kind
                && mb.items.len() == sb.items.len()
                && mb.thread_id.as_deref().map(strip_host_prefix)
                    == sb.thread_id.as_deref().map(str::to_owned),
            "[{host_id}] MergeBatch {raw_id} diverged: server=({},{:?},{},{:?}) client=({},{:?},{},{:?})",
            sb.state,
            sb.failure_kind,
            sb.items.len(),
            sb.thread_id,
            mb.state,
            mb.failure_kind,
            mb.items.len(),
            mb.thread_id
        );
    }

    // 9. ScheduledRuns convergence.
    let srv_scheds: BTreeMap<&str, &canban_types::ScheduledRun> = server_snap
        .scheduled_runs
        .iter()
        .map(|r| (r.id.as_str(), r))
        .collect();
    let mut merged_scheds: BTreeMap<String, &canban_types::ScheduledRun> = BTreeMap::new();
    for r in &merged.scheduled_runs {
        let owner = if !r.host_id.is_empty() {
            r.host_id.as_str()
        } else {
            owner_of(&r.id)
        };
        if owner == host_id {
            merged_scheds.insert(strip_host_prefix(&r.id), r);
        }
    }
    ensure!(
        srv_scheds.len() == merged_scheds.len(),
        "[{host_id}] scheduled_runs count mismatch: server={} client={}",
        srv_scheds.len(),
        merged_scheds.len()
    );
    for (raw_id, sr) in &srv_scheds {
        let Some(mr) = merged_scheds.get(*raw_id) else {
            bail!("[{host_id}] ScheduledRun {raw_id} missing from client merged_snapshot");
        };
        ensure!(
            mr.state == sr.state && mr.rule_id == sr.rule_id,
            "[{host_id}] ScheduledRun {raw_id} diverged: server=({},{}) client=({},{})",
            sr.state,
            sr.rule_id,
            mr.state,
            mr.rule_id
        );
    }

    // 10. Project Notes convergence.
    let srv_notes: BTreeMap<&str, &canban_types::Note> = server_snap
        .notes
        .iter()
        .map(|n| (n.id.as_str(), n))
        .collect();
    let mut merged_notes: BTreeMap<String, &canban_types::Note> = BTreeMap::new();
    for n in &merged.notes {
        if owner_of(&n.id) == host_id {
            merged_notes.insert(strip_host_prefix(&n.id), n);
        }
    }
    ensure!(
        srv_notes.len() == merged_notes.len(),
        "[{host_id}] notes count mismatch: server={} client={}",
        srv_notes.len(),
        merged_notes.len()
    );
    for (raw_id, sn) in &srv_notes {
        let Some(mn) = merged_notes.get(*raw_id) else {
            bail!("[{host_id}] Note {raw_id} missing from client merged_snapshot");
        };
        ensure!(
            mn.title == sn.title && mn.body == sn.body && mn.revision == sn.revision,
            "[{host_id}] Note {raw_id} diverged: server=({:?},rev={}) client=({:?},rev={})",
            sn.title,
            sn.revision,
            mn.title,
            mn.revision
        );
    }

    // 11. ProjectAutopilots, PromptSnippets, QueuedWorkflows & ManualWorkflows bidirectional parity.
    crate::oracle_bots::assert_project_autopilots_parity(server_snap, merged, host_id, host_id)?;
    assert_prompt_snippets_parity(host_id, host_id, server_snap, merged, true)?;
    assert_queued_workflows_parity(host_id, host_id, server_snap, merged)?;
    assert_manual_workflows_parity(host_id, host_id, server_snap, merged)?;

    Ok(())
}

/// Computes a UUID-normalized deterministic canonical state fingerprint across all live servers
/// in `world` (projects, cards, stages, revisions, workflows, terminals, reminders, `global_env`).
///
/// Strips random entity UUIDs and temporary directory prefixes so two deterministic runs with the
/// same seed produce the exact same 64-bit digest.
pub fn canonical_state_digest(world: &SimWorld) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mix_u64 = |state: &mut u64, v: u64| {
        for b in v.to_le_bytes() {
            *state ^= u64::from(b);
            *state = state.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    let mix_str = |state: &mut u64, s: &str| {
        mix_u64(state, s.len() as u64);
        for b in s.as_bytes() {
            *state ^= u64::from(*b);
            *state = state.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };

    for (host_name, handle) in &world.servers {
        mix_str(&mut h, host_name);
        let Some(server) = handle.server() else {
            mix_u64(&mut h, 0);
            continue;
        };
        mix_u64(&mut h, 1);
        let Ok(snap) = server.snapshot() else {
            continue;
        };

        let mut proj_list: Vec<(&str, &str, &str)> = snap
            .projects
            .iter()
            .map(|p| {
                let base = Path::new(&p.directory)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("");
                (p.name.as_str(), base, p.id.as_str())
            })
            .collect();
        proj_list.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
        let mut proj_idx_map: BTreeMap<&str, usize> = BTreeMap::new();
        mix_u64(&mut h, proj_list.len() as u64);
        for (idx, (name, base, pid)) in proj_list.iter().enumerate() {
            proj_idx_map.insert(*pid, idx);
            mix_str(&mut h, name);
            mix_str(&mut h, base);
        }

        let mut cards_sorted: Vec<(usize, u64, &Card)> = snap
            .cards
            .iter()
            .map(|c| {
                let pidx = proj_idx_map
                    .get(c.project_id.as_str())
                    .copied()
                    .unwrap_or(usize::MAX);
                (pidx, c.number, c)
            })
            .collect();
        cards_sorted.sort_by_key(|a| (a.0, a.1));
        let mut card_key_map: BTreeMap<&str, (usize, u64)> = BTreeMap::new();
        mix_u64(&mut h, cards_sorted.len() as u64);
        for (pidx, num, c) in &cards_sorted {
            card_key_map.insert(c.id.as_str(), (*pidx, *num));
            mix_u64(&mut h, *pidx as u64);
            mix_u64(&mut h, *num);
            mix_str(&mut h, &c.title);
            mix_str(&mut h, &c.body);
            mix_str(&mut h, &c.stage);
            mix_u64(&mut h, c.revision);
            mix_u64(&mut h, u64::from(c.archived_at.is_some()));
            mix_u64(&mut h, u64::from(c.removed_at.is_some()));
            mix_str(&mut h, c.attention.as_deref().unwrap_or(""));
            mix_str(
                &mut h,
                c.human_gate
                    .as_ref()
                    .map(|g| g.reason.as_str())
                    .unwrap_or(""),
            );
            mix_str(
                &mut h,
                c.resolution.as_ref().map(|r| r.kind.as_str()).unwrap_or(""),
            );
            if let Some(pr) = &c.pull_request {
                mix_u64(&mut h, pr.number);
                mix_str(&mut h, &pr.state);
                mix_u64(&mut h, u64::from(pr.merged));
            }
        }

        type CardKey = (usize, u64);
        type WfDigestRow<'a> = (CardKey, &'a str, u64, u32, &'a str, &'a str);
        let mut wf_rows: Vec<WfDigestRow<'_>> = snap
            .workflow_runs
            .iter()
            .map(|r| {
                let ckey = r
                    .card_id
                    .as_deref()
                    .and_then(|cid| card_key_map.get(cid).copied())
                    .unwrap_or((usize::MAX, 0));
                (
                    ckey,
                    r.workflow_id.as_str(),
                    r.definition_revision,
                    r.visit,
                    r.state.as_str(),
                    r.step.as_deref().unwrap_or(""),
                )
            })
            .collect();
        wf_rows.sort();
        mix_u64(&mut h, wf_rows.len() as u64);
        for ((pidx, num), wfid, drev, visit, state, step) in wf_rows {
            mix_u64(&mut h, pidx as u64);
            mix_u64(&mut h, num);
            mix_str(&mut h, wfid);
            mix_u64(&mut h, drev);
            mix_u64(&mut h, u64::from(visit));
            mix_str(&mut h, state);
            mix_str(&mut h, step);
        }

        let mut term_rows: Vec<(CardKey, &str, &str, &str)> = snap
            .terminals
            .iter()
            .map(|t| {
                if let Some(a) = &t.agent {
                    let ckey = card_key_map
                        .get(a.card_id.as_str())
                        .copied()
                        .unwrap_or((usize::MAX, 0));
                    (
                        ckey,
                        a.profile.id.as_str(),
                        a.state.as_str(),
                        a.connection_state.as_str(),
                    )
                } else {
                    let pidx = snap
                        .terminal_project_id(t)
                        .and_then(|p| proj_idx_map.get(p).copied())
                        .unwrap_or(usize::MAX);
                    ((pidx, 0), "shell", "shell", "")
                }
            })
            .collect();
        term_rows.sort();
        mix_u64(&mut h, term_rows.len() as u64);
        for ((pidx, num), prof, state, conn) in term_rows {
            mix_u64(&mut h, pidx as u64);
            mix_u64(&mut h, num);
            mix_str(&mut h, prof);
            mix_str(&mut h, state);
            mix_str(&mut h, conn);
        }

        type ReminderDigestRow = (CardKey, String, bool, bool, String);
        let mut events = server.events().unwrap_or_default();
        events.retain(|e| card_key_map.contains_key(e.card_id.as_str()));
        let mut rem_rows: Vec<ReminderDigestRow> =
            canban_notifications::reminders_from_events_at(&snap, &events, server.now_ms())
                .into_iter()
                .map(|r| {
                    let ckey = card_key_map
                        .get(r.card_id.as_str())
                        .copied()
                        .unwrap_or((usize::MAX, 0));
                    let prefix = r.id.split(':').next().unwrap_or("other").to_owned();
                    (ckey, prefix, r.unread, r.pending, r.message)
                })
                .collect();
        rem_rows.sort();
        mix_u64(&mut h, rem_rows.len() as u64);
        for ((pidx, num), prefix, unread, pending, msg) in rem_rows {
            mix_u64(&mut h, pidx as u64);
            mix_u64(&mut h, num);
            mix_str(&mut h, &prefix);
            mix_u64(&mut h, u64::from(unread));
            mix_u64(&mut h, u64::from(pending));
            mix_str(&mut h, &msg);
        }

        mix_u64(&mut h, snap.global_env.len() as u64);
        for (k, meta) in &snap.global_env {
            mix_str(&mut h, k);
            match meta {
                EnvEntryMeta::Plain { value } => {
                    mix_u64(&mut h, 1);
                    mix_str(&mut h, value);
                }
                EnvEntryMeta::Secret { configured, .. } => {
                    mix_u64(&mut h, 2);
                    mix_u64(&mut h, u64::from(*configured));
                }
                EnvEntryMeta::Unset => {
                    mix_u64(&mut h, 3);
                }
            }
        }

        let mut batch_rows: Vec<(usize, &str, &str, usize)> = snap
            .merge_batches
            .iter()
            .map(|b| {
                let pidx = proj_idx_map
                    .get(b.project_id.as_str())
                    .copied()
                    .unwrap_or(usize::MAX);
                (
                    pidx,
                    b.state.as_str(),
                    b.failure_kind.as_deref().unwrap_or(""),
                    b.items.len(),
                )
            })
            .collect();
        batch_rows.sort();
        mix_u64(&mut h, batch_rows.len() as u64);
        for (pidx, state, fail_kind, items_len) in batch_rows {
            mix_u64(&mut h, pidx as u64);
            mix_str(&mut h, state);
            mix_str(&mut h, fail_kind);
            mix_u64(&mut h, items_len as u64);
        }

        let mut sched_rows: Vec<(usize, &str, u64, &str)> = snap
            .scheduled_runs
            .iter()
            .map(|r| {
                let pidx = proj_idx_map
                    .get(r.project_id.as_str())
                    .copied()
                    .unwrap_or(usize::MAX);
                (pidx, r.rule_id.as_str(), r.number, r.state.as_str())
            })
            .collect();
        sched_rows.sort();
        mix_u64(&mut h, sched_rows.len() as u64);
        for (pidx, rule_id, num, state) in sched_rows {
            mix_u64(&mut h, pidx as u64);
            mix_str(&mut h, rule_id);
            mix_u64(&mut h, num);
            mix_str(&mut h, state);
        }

        let mut note_rows: Vec<(usize, &str, u64, &str)> = snap
            .notes
            .iter()
            .map(|n| {
                let pidx = proj_idx_map
                    .get(n.project_id.as_str())
                    .copied()
                    .unwrap_or(usize::MAX);
                (pidx, n.title.as_str(), n.revision, n.body.as_str())
            })
            .collect();
        note_rows.sort();
        mix_u64(&mut h, note_rows.len() as u64);
        for (pidx, title, rev, body) in note_rows {
            mix_u64(&mut h, pidx as u64);
            mix_str(&mut h, title);
            mix_u64(&mut h, rev);
            mix_str(&mut h, body);
        }
    }
    h
}

/// Fast per-step online checker for server-side card monotonicity/presence and client-to-server
/// committed-write monotonicity across all live servers and connected/live clients.
#[derive(Default)]
pub struct OnlineClientRywTracker {
    /// `(host_name, raw_card_id) -> (project_id, max_observed_server_revision)`
    server_acked_cards: BTreeMap<(String, String), (String, u64)>,
    /// `(client_name, norm_host, raw_card_id) -> max_observed_client_revision`
    client_observed_cards: BTreeMap<(String, String, String), u64>,
}

impl OnlineClientRywTracker {
    /// Verifies on every live server and live client:
    /// 1. Server-side monotonic `Card.revision` and non-regression of card presence in live projects.
    /// 2. Client-side observed/cached `Card.revision` never regresses below previously observed
    ///    server-committed revisions for non-conflicted cards.
    /// 3. Authoritative live server `Card.revision` never falls below any revision previously
    ///    observed by a live client.
    ///
    /// Returns `Ok(true)` if at least one live client card revision was verified.
    pub(crate) fn check_step(
        &mut self,
        world: &SimWorld,
        cache: &StepSnapshotCache,
        step_label: &str,
    ) -> Result<bool> {
        let mut live_server_cards: BTreeMap<String, (String, BTreeMap<String, u64>)> =
            BTreeMap::new();
        let mut live_server_projects: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

        for (host_name, handle) in &world.servers {
            if handle.server().is_none() {
                continue;
            }
            let Some(snap) = cache.server(host_name) else {
                continue;
            };
            let live_projects: BTreeSet<&str> =
                snap.projects.iter().map(|p| p.id.as_str()).collect();
            let cards_by_id: BTreeMap<&str, &Card> =
                snap.cards.iter().map(|c| (c.id.as_str(), c)).collect();

            for ((h, cid), (pid, prev_rev)) in &mut self.server_acked_cards {
                if h != host_name || !live_projects.contains(pid.as_str()) {
                    continue;
                }
                let Some(card) = cards_by_id.get(cid.as_str()) else {
                    bail!(
                        "[{host_name}] ONLINE CHECKER PRESENCE VIOLATION at {step_label}: ACKed card {cid} vanished from live project {pid}"
                    );
                };
                ensure!(
                    card.revision >= *prev_rev,
                    "[{host_name}] ONLINE CHECKER MONOTONICITY VIOLATION at {step_label}: card {cid} revision regressed from {prev_rev} to {}",
                    card.revision
                );
                *prev_rev = card.revision;
            }

            let mut srv_card_revs = BTreeMap::new();
            for card in &snap.cards {
                srv_card_revs.insert(card.id.clone(), card.revision);
                self.server_acked_cards
                    .entry((host_name.clone(), card.id.clone()))
                    .and_modify(|(pid, rev)| {
                        *pid = card.project_id.clone();
                        if card.revision > *rev {
                            *rev = card.revision;
                        }
                    })
                    .or_insert_with(|| (card.project_id.clone(), card.revision));
            }
            let norm_host = normalize_client_host_id(host_name);
            live_server_cards.insert(norm_host.clone(), (host_name.clone(), srv_card_revs));
            live_server_projects.insert(
                norm_host,
                snap.projects.iter().map(|p| p.id.clone()).collect(),
            );
        }

        let mut checked_client_ryw = false;
        for client_name in world.client_names() {
            let Some(merged) = cache.client(&client_name) else {
                continue;
            };
            let summaries = world.client_host_summaries_on(&client_name);
            let sync_items = world.client_sync_items_on(&client_name);
            let conflict_cards: BTreeSet<(String, String)> = sync_items
                .iter()
                .filter(|it| matches!(it.state, SyncItemState::Conflict | SyncItemState::Failed))
                .map(|it| {
                    (
                        normalize_client_host_id(&it.host_id),
                        strip_host_prefix(&it.card_id),
                    )
                })
                .collect();

            for card in &merged.cards {
                let host_id = merged
                    .client
                    .host_for(&card.id)
                    .or_else(|| canban_types::split_qualified_host_id(&card.id).map(|(h, _)| h))
                    .unwrap_or("local");
                let norm_host = normalize_client_host_id(host_id);
                let raw_cid = strip_host_prefix(&card.id);
                let raw_pid = strip_host_prefix(&card.project_id);
                if conflict_cards.contains(&(norm_host.clone(), raw_cid.clone())) {
                    continue;
                }

                let host_connected = if norm_host == "local" {
                    world.server("local-server").is_some()
                } else {
                    summaries
                        .iter()
                        .find(|s| s.id == norm_host)
                        .is_some_and(|s| {
                            matches!(s.connection, HostConnectionState::Connected { .. })
                        })
                };

                let key = (client_name.clone(), norm_host.clone(), raw_cid.clone());
                if let Some(&prev_rev) = self.client_observed_cards.get(&key) {
                    ensure!(
                        card.revision >= prev_rev,
                        "[{client_name}][{norm_host}] ONLINE CLIENT RYW VIOLATION at {step_label}: Card {raw_cid} observed revision regressed from {prev_rev} to {}",
                        card.revision
                    );
                }

                // Cross-check against live server committed revision.
                if let Some((srv_host, srv_revs)) = live_server_cards.get(&norm_host)
                    && let Some(&srv_rev) = srv_revs.get(&raw_cid)
                {
                    ensure!(
                        srv_rev >= card.revision,
                        "[{client_name}][{srv_host}] ONLINE CLIENT-SERVER RYW VIOLATION at {step_label}: Card {raw_cid} live server revision ({srv_rev}) regressed below client-observed revision ({})",
                        card.revision
                    );
                }

                // Only record/advance baseline for cards belonging to live (non-archived) projects
                // or when the authoritative server is offline.
                let project_is_live = live_server_projects
                    .get(&norm_host)
                    .is_none_or(|projs| raw_pid.is_empty() || projs.contains(&raw_pid));
                if project_is_live {
                    self.client_observed_cards
                        .entry(key)
                        .and_modify(|prev| *prev = (*prev).max(card.revision))
                        .or_insert(card.revision);
                }
                if host_connected {
                    checked_client_ryw = true;
                }
            }
        }

        // Also ensure no live server ever regresses below any previously recorded client floor.
        for ((client_name, norm_host, raw_cid), &min_rev) in &self.client_observed_cards {
            if let Some((srv_host, srv_revs)) = live_server_cards.get(norm_host)
                && let Some(&srv_rev) = srv_revs.get(raw_cid)
            {
                ensure!(
                    srv_rev >= min_rev,
                    "[{srv_host}] ONLINE SERVER RYW VIOLATION at {step_label}: Card {raw_cid} server revision ({srv_rev}) fell below client '{client_name}' committed floor ({min_rev})"
                );
            }
        }

        Ok(checked_client_ryw)
    }
}
