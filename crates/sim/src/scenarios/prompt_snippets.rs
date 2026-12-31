//! Named DST scenario: `prompt_snippets`.
//!
//! Exercises Milestone 1 (Prompt Snippets) end-to-end across SQLite migration v40<->v41,
//! AppServer CRUD & validation, `request_key` idempotency, optimistic `expected_revision`
//! conflict rejection, host reboot persistence, `project.delete` cascade cleanup,
//! multi-host routing (`MultiHostClient` / `EntityOwnershipIndex`: global snippets always
//! route to `"local"` even when viewing a remote project; project snippets route to the
//! project host and converge without ID collision), `Snapshot::strip_for_mobile()` retention,
//! and UI projection (`visible_snippets_for_context`, `pinned_chips_for_context`,
//! `snippet_preview`, `SnapshotProjection` optimistic overlay & rollback).

use anyhow::{Context, Result, anyhow, ensure};
use canban_bots::{
    ChatContentPart, ChatMessage, ChatMessageStatus, ChatSenderKind, ChatThread, ThreadOwner,
};
use canban_mcp::{
    JSONRPC_VERSION, JsonRpcId, JsonRpcRequest, JsonRpcResponse, McpActorKind, McpSourceTrust,
    McpTokenClaims,
};
use canban_storage::snippets::{MAX_PROMPT_SNIPPETS_TOTAL_BYTES, prompt_snippet_bytes};
use canban_types::{
    GLOBAL_PROJECT_ID, PromptSnippet, PromptSnippetScope, RecentUserPrompt,
    STARTER_MINE_HISTORY_SNIPPET_ID, STARTER_MINE_HISTORY_SNIPPET_SORT_ORDER,
};
use canban_ui::{
    presenter::submission::{InFlightMutationKind, SnapshotProjection},
    snippets::{
        MAX_PINNED_CHIPS, pinned_chips_for_context, snippet_preview, visible_snippets_for_context,
    },
};
use serde_json::{Value, json};

use crate::{
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    webui_sim::WebUiSimSession,
    world::{SimWorldConfig, run_with_world},
};

pub const PROMPT_SNIPPETS_REQUIRED_COVERAGE: &[&str] = &[
    "prompt_snippets.migration_v41_roundtrip_verified",
    "prompt_snippets.starter_seed_and_dedup_verified",
    "prompt_snippets.crud_and_idempotency_verified",
    "prompt_snippets.revision_conflict_rejected",
    "prompt_snippets.restart_persistence_verified",
    "prompt_snippets.project_delete_cascade_verified",
    "prompt_snippets.multihost_routing_and_convergence_verified",
    "prompt_snippets.ui_projection_and_optimistic_verified",
    "prompt_snippets.frequency_autofill_verified",
    "prompt_snippets.user_prompts_rpc_and_mcp_verified",
    "prompt_snippets.mcp_snippet_tools_verified",
    "prompt_snippets.aggregate_byte_cap_enforced",
    "prompt_snippets.offline_bidirectional_lww_verified",
    "prompt_snippets.tombstone_delete_and_starter_non_resurrection_verified",
    "prompt_snippets.three_host_transitive_sync_verified",
    "prompt_snippets.noop_fingerprint_zero_records_verified",
    "prompt_snippets.webui_remote_edit_live_sync_verified",
];

fn mcp_tool_req(id: i64, name: &str, arguments: Value) -> JsonRpcRequest {
    JsonRpcRequest {
        jsonrpc: JSONRPC_VERSION.to_owned(),
        id: Some(JsonRpcId::Number(id)),
        method: "tools/call".into(),
        params: json!({
            "name": name,
            "arguments": arguments,
        }),
    }
}

fn parse_mcp_json(resp: &JsonRpcResponse) -> Result<Value> {
    if let Some(err) = &resp.error {
        anyhow::bail!("MCP error {}: {}", err.code, err.message);
    }
    let text = resp
        .result
        .as_ref()
        .and_then(|r| r["content"][0]["text"].as_str())
        .context("missing MCP text content")?;
    serde_json::from_str(text).context("parse MCP JSON response")
}

fn verify_sqlite_v41_migration() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let db_path = tmp.path().join("canban.sqlite");

    drop(canban_storage::Store::open(tmp.path())?);
    {
        let mut conn = rusqlite::Connection::open(&db_path)?;
        conn.execute_batch("PRAGMA foreign_keys=ON;")?;
        canban_storage::migrations::apply(&mut conn, 40)?;
        let exists: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='prompt_snippets'",
            [],
            |r| r.get(0),
        )?;
        ensure!(exists == 0, "v40 downgrade must drop prompt_snippets table");
        canban_storage::migrations::apply(&mut conn, 41)?;
        let exists_after: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='prompt_snippets'",
            [],
            |r| r.get(0),
        )?;
        ensure!(
            exists_after == 1,
            "v41 upgrade must recreate prompt_snippets"
        );
        canban_storage::migrations::apply(&mut conn, 44)?;
        let starter_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM prompt_snippets WHERE id = ?1 AND pinned = 0 AND sort_order = ?2",
            rusqlite::params![
                STARTER_MINE_HISTORY_SNIPPET_ID,
                STARTER_MINE_HISTORY_SNIPPET_SORT_ORDER
            ],
            |r| r.get(0),
        )?;
        ensure!(
            starter_count == 1,
            "v44 upgrade must idempotently seed starter snippet"
        );
        canban_storage::migrations::apply(&mut conn, 43)?;
        let starter_after_down: i64 = conn.query_row(
            "SELECT COUNT(*) FROM prompt_snippets WHERE id = ?1",
            [STARTER_MINE_HISTORY_SNIPPET_ID],
            |r| r.get(0),
        )?;
        ensure!(
            starter_after_down == 0,
            "v43 downgrade must remove unmodified starter snippet"
        );
        canban_storage::migrations::apply(&mut conn, 44)?;
        canban_storage::migrations::apply(&mut conn, 45)?;
        conn.execute(
            "INSERT INTO prompt_snippets(\
                id, scope, project_id, title, body, pinned, sort_order, revision, \
                use_count, last_used_at, created_at, updated_at, deleted_at, origin_host_id\
             ) VALUES ('snip-tombstone-mig', 'global', NULL, '', '', 0, 0, 2, 0, 0, 10, 10, 20, 'host-a')",
            [],
        )?;
        canban_storage::migrations::apply(&mut conn, 44)?;
        let tomb_after_down: i64 = conn.query_row(
            "SELECT COUNT(*) FROM prompt_snippets WHERE id = 'snip-tombstone-mig'",
            [],
            |r| r.get(0),
        )?;
        ensure!(
            tomb_after_down == 0,
            "v44 downgrade must clean up tombstone rows before dropping deleted_at"
        );
        canban_storage::migrations::apply(&mut conn, 45)?;
    }
    Ok(())
}

pub fn run(seed: u64) -> Result<u64> {
    verify_sqlite_v41_migration()?;

    let mut cfg = SimWorldConfig::desktop_default(seed, "prompt_snippets");
    cfg.remote_hosts = vec!["remote-a".to_owned(), "remote-b".to_owned()];

    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();
        world.hit("prompt_snippets.migration_v41_roundtrip_verified");

        // 1. Seed a local project and a remote project via real SimClient over framed Turmoil transport.
        let repo_tmp = tempfile::tempdir()?;
        let local_repo_dir = repo_tmp.path().join("local-repo");
        let remote_repo_dir = repo_tmp.path().join("remote-repo");
        std::fs::create_dir_all(&local_repo_dir)?;
        std::fs::create_dir_all(&remote_repo_dir)?;
        let local_proj = world.client_call(
            "project.create",
            json!({
                "host_id": "local",
                "name": "Local Repo",
                "directory": local_repo_dir.display().to_string(),
            }),
            None,
        )?["id"]
            .as_str()
            .context("local project id")?
            .to_owned();
        let _remote_proj = world.client_call(
            "project.create",
            json!({
                "host_id": "remote-a",
                "name": "Remote Repo",
                "directory": remote_repo_dir.display().to_string(),
            }),
            None,
        )?["id"]
            .as_str()
            .context("remote project id")?
            .to_owned();

        // Mount a real WebUI session on local-server under simulated WAN RTT to verify live
        // WebSocket push hydration of `prompt_snippets` and wire deduplication.
        let mut web = WebUiSimSession::new(world, "local-server", seed ^ 0x5119, 150, 150)?;
        web.pump_until(world, 5_000, true, |sess, _| {
            Ok(!sess.has_in_flight_or_pending())
        })?;

        // 2. Create Global + Project snippets on local host via real SimClient with request_key idempotency.
        let g1_req = json!({
            "scope": "global",
            "title": "APOSD Audit",
            "body": "Review diff for shallow wrappers,\nduplicated state, and leaked complexity.",
            "pinned": true,
            "request_key": format!("snip-g1-{seed}"),
        });
        let g1_res = world.client_call("snippet.create", g1_req.clone(), Some(&local_proj))?;
        let g1: PromptSnippet = serde_json::from_value(g1_res["snippet"].clone())?;
        ensure!(g1.scope == PromptSnippetScope::Global);
        ensure!(g1.project_id.is_none());
        ensure!(g1.pinned);
        ensure!(g1.revision == 1);

        // Repeat with identical request_key -> idempotent return of same snippet ID.
        let g1_dup = world.client_call("snippet.create", g1_req, Some(&local_proj))?;
        let g1_dup_snip: PromptSnippet = serde_json::from_value(g1_dup["snippet"].clone())?;
        ensure!(
            g1_dup_snip.id == g1.id,
            "request_key must deduplicate create"
        );

        let p1_res = world.client_call(
            "snippet.create",
            json!({
                "scope": "project",
                "project_id": local_proj,
                "title": "Run DST",
                "body": "Run mise run check && mise run lint && canban-sim corpus",
                "pinned": true,
                "request_key": format!("snip-p1-{seed}"),
            }),
            Some(&local_proj),
        )?;
        let p1: PromptSnippet = serde_json::from_value(p1_res["snippet"].clone())?;
        ensure!(p1.scope == PromptSnippetScope::Project);
        ensure!(p1.project_id.as_deref() == Some(local_proj.as_str()));

        // Validation guards: empty title, missing project_id for project scope, unknown project.
        ensure!(
            world
                .client_call(
                    "snippet.create",
                    json!({"scope": "global", "title": "   ", "body": "ok"}),
                    Some(&local_proj),
                )
                .is_err(),
            "empty title must fail"
        );
        ensure!(
            world
                .client_call(
                    "snippet.create",
                    json!({"scope": "project", "title": "NoProj", "body": "ok"}),
                    Some(&local_proj),
                )
                .is_err(),
            "project snippet without project_id must fail"
        );
        ensure!(
            world
                .client_call(
                    "snippet.create",
                    json!({"scope": "project", "project_id": "proj-missing", "title": "BadProj", "body": "ok"}),
                    Some(&local_proj),
                )
                .is_err(),
            "project snippet for missing project must fail"
        );
        world.hit("prompt_snippets.crud_and_idempotency_verified");

        // 3. Update snippet + verify optimistic expected_revision conflict rejection over SimClient.
        let upd_res = world.client_call(
            "snippet.update",
            json!({
                "id": g1.id,
                "title": "APOSD Audit v2",
                "pinned": false,
                "expected_revision": 1,
            }),
            Some(&local_proj),
        )?;
        let g1_v2: PromptSnippet = serde_json::from_value(upd_res["snippet"].clone())?;
        ensure!(g1_v2.revision == 2 && !g1_v2.pinned && g1_v2.title == "APOSD Audit v2");

        ensure!(
            world
                .client_call(
                    "snippet.update",
                    json!({
                        "id": g1.id,
                        "pinned": true,
                        "expected_revision": 1,
                    }),
                    Some(&local_proj),
                )
                .is_err(),
            "stale expected_revision must be rejected"
        );
        world.hit("prompt_snippets.revision_conflict_rejected");

        // Re-pin g1 to rev 3 for pinned chip tests.
        let repin_res = world.client_call(
            "snippet.update",
            json!({
                "id": g1.id,
                "pinned": true,
                "expected_revision": 2,
            }),
            Some(&local_proj),
        )?;
        let g1_v3: PromptSnippet = serde_json::from_value(repin_res["snippet"].clone())?;
        ensure!(g1_v3.revision == 3 && g1_v3.pinned);

        // Verify mounted WebUI session hydrates both local snippets over WebSocket.
        let g1_id_for_web = g1.id.clone();
        let p1_id_for_web = p1.id.clone();
        web.pump_until(world, 6_000, true, |sess, _| {
            let snap = sess.merged_snapshot();
            Ok(snap
                .prompt_snippets
                .iter()
                .any(|s| s.id == g1_id_for_web && s.revision == 3 && s.pinned)
                && snap.prompt_snippets.iter().any(|s| s.id == p1_id_for_web))
        })?;

        // 4. Verify Snapshot::strip_for_mobile retains prompt_snippets + remote host reboot persistence.
        // [B-ORACLE] Read authoritative local server snapshot for strip_for_mobile check.
        // Fresh v44 DB starts with the seeded starter snippet plus g1 and p1 (total = 3).
        let pre_snap = world.server("local").context("local server")?.snapshot()?;
        ensure!(pre_snap.prompt_snippets.len() == 3);
        ensure!(
            pre_snap
                .prompt_snippets
                .iter()
                .any(|s| s.id == STARTER_MINE_HISTORY_SNIPPET_ID
                    && s.title == canban_types::STARTER_MINE_HISTORY_SNIPPET_TITLE
                    && !s.pinned
                    && s.sort_order == STARTER_MINE_HISTORY_SNIPPET_SORT_ORDER),
            "fresh v44 server must contain seeded starter snippet ('Recommend snippets') with pinned=false and sort_order=1000"
        );
        let mut mobile_snap = pre_snap.clone();
        mobile_snap.strip_for_mobile();
        ensure!(
            mobile_snap.prompt_snippets.len() == 3,
            "strip_for_mobile must preserve prompt_snippets for Mobile WebUI"
        );

        // 5. Multi-host routing & convergence + remote host reboot persistence:
        //    - Global snippet created while viewing remote project MUST route to "local".
        //    - Project snippet created for remote project routes to "remote-a" and survives reboot.
        //    - Multi-host Snapshot merge must deduplicate the seeded starter snippet across hosts.
        world.advance(std::time::Duration::from_millis(800))?;
        let merged_before = world.client_merged_snapshot_exec()?;
        let starter_merged_count = merged_before
            .prompt_snippets
            .iter()
            .filter(|s| s.id.ends_with(STARTER_MINE_HISTORY_SNIPPET_ID))
            .count();
        ensure!(
            starter_merged_count == 1,
            "multi-host merged snapshot must deduplicate starter snippet across hosts (got {starter_merged_count})"
        );
        world.hit("prompt_snippets.starter_seed_and_dedup_verified");
        let remote_proj_in_client = merged_before
            .projects
            .iter()
            .find(|p| p.name == "Remote Repo")
            .context("remote project visible in merged snapshot")?
            .id
            .clone();

        let routed_global = world.client_call(
            "snippet.create",
            json!({
                "scope": "global",
                "title": "Global From Remote View",
                "body": "Always stored locally.",
                "pinned": false,
            }),
            Some(&remote_proj_in_client),
        )?;
        let routed_global_snip: PromptSnippet =
            serde_json::from_value(routed_global["snippet"].clone())?;
        world.advance(std::time::Duration::from_millis(800))?;
        let local_after_global = world.server("local").context("local")?.snapshot()?;
        let remote_after_global = world.server("remote-a").context("remote-a")?.snapshot()?;
        let merged_after_global = world.client_merged_snapshot_exec()?;
        ensure!(
            local_after_global
                .prompt_snippets
                .iter()
                .any(|s| s.id == routed_global_snip.id),
            "global snippet created while viewing remote project must route to local host"
        );
        ensure!(
            remote_after_global
                .prompt_snippets
                .iter()
                .any(|s| s.id == routed_global_snip.id && s.title == "Global From Remote View"),
            "global snippet must replicate bidirectionally to connected remote host"
        );
        let merged_global_count = merged_after_global
            .prompt_snippets
            .iter()
            .filter(|s| s.id == routed_global_snip.id)
            .count();
        ensure!(
            merged_global_count == 1,
            "Desktop merged snapshot must show exactly 1 copy of replicated global snippet (got {merged_global_count})"
        );

        let routed_remote_proj = world.client_call(
            "snippet.create",
            json!({
                "scope": "project",
                "project_id": remote_proj_in_client,
                "title": "Remote Checks",
                "body": "Run remote integration suite.",
                "pinned": true,
            }),
            Some(&remote_proj_in_client),
        )?;
        let remote_snip: PromptSnippet =
            serde_json::from_value(routed_remote_proj["snippet"].clone())?;
        world.advance(std::time::Duration::from_millis(800))?;
        let merged_after = world.client_merged_snapshot_exec()?;
        ensure!(
            merged_after.prompt_snippets.iter().any(|s| {
                s.id == remote_snip.id
                    && s.project_id.as_deref() == Some(remote_proj_in_client.as_str())
            }),
            "remote project snippet must appear in merged snapshot with remapped project_id"
        );

        // Reboot remote-a and confirm its persisted snippet survives verbatim.
        world.reboot_host("remote-a", Default::default())?;
        world.advance(std::time::Duration::from_millis(1200))?;
        let remote_post_reboot = world.server("remote-a").context("remote-a")?.snapshot()?;
        ensure!(
            remote_post_reboot
                .prompt_snippets
                .iter()
                .any(|s| s.title == "Remote Checks" && s.pinned),
            "prompt_snippets must survive host reboot verbatim"
        );
        world.hit("prompt_snippets.restart_persistence_verified");

        // Update and delete the remote snippet via routed client call.
        world.client_call(
            "snippet.update",
            json!({
                "id": remote_snip.id,
                "title": "Remote Checks Updated",
                "pinned": false,
            }),
            Some(&remote_proj_in_client),
        )?;
        world.advance(std::time::Duration::from_millis(800))?;
        let merged_upd = world.client_merged_snapshot_exec()?;
        ensure!(
            merged_upd
                .prompt_snippets
                .iter()
                .any(|s| s.id == remote_snip.id && s.title == "Remote Checks Updated" && !s.pinned),
            "routed update on remote snippet must converge"
        );

        world.client_call(
            "snippet.delete",
            json!({ "id": remote_snip.id }),
            Some(&remote_proj_in_client),
        )?;
        world.advance(std::time::Duration::from_millis(800))?;
        let merged_del = world.client_merged_snapshot_exec()?;
        ensure!(
            !merged_del
                .prompt_snippets
                .iter()
                .any(|s| s.id == remote_snip.id),
            "routed delete on remote snippet must converge"
        );
        world.hit("prompt_snippets.multihost_routing_and_convergence_verified");

        // 6. UI projection & optimistic SnapshotProjection (InFlightMutations overlay + rollback).
        let local_snap = world.server("local").context("local")?.snapshot()?;
        let (proj_list, glob_list) =
            visible_snippets_for_context(&local_snap.prompt_snippets, Some(&local_proj), "");
        ensure!(proj_list.len() == 1 && proj_list[0].id == p1.id);
        ensure!(glob_list.len() == 3);
        ensure!(
            glob_list
                .last()
                .is_some_and(|s| s.id == STARTER_MINE_HISTORY_SNIPPET_ID),
            "starter snippet (sort_order=1000) must sort after user-created snippets (sort_order=0)"
        );

        let chips = pinned_chips_for_context(
            &local_snap.prompt_snippets,
            Some(&local_proj),
            MAX_PINNED_CHIPS,
        );
        ensure!(chips.len() == 2);
        ensure!(
            chips[0].id == p1.id && chips[1].id == g1.id,
            "pinned chips must prioritize Project pinned before Global pinned"
        );
        ensure!(
            snippet_preview("Line 1\n  Line 2\tLine 3", 60) == "Line 1 Line 2 Line 3",
            "snippet_preview must collapse whitespace cleanly"
        );

        let mut proj = SnapshotProjection::default();
        let tr = proj.begin_in_flight(
            &local_snap,
            g1.id.clone(),
            InFlightMutationKind::SnippetUpdate {
                title: None,
                body: None,
                scope: None,
                project_id: None,
                pinned: Some(false),
            },
        );
        ensure!(
            tr.projected
                .as_ref()
                .context("projected snapshot")?
                .prompt_snippets
                .iter()
                .find(|s| s.id == g1.id)
                .is_some_and(|s| !s.pinned),
            "t=0ms optimistic unpin must apply immediately"
        );
        let rolled_back = proj.finish_in_flight(tr.op_id);
        ensure!(
            rolled_back
                .projected
                .as_ref()
                .context("rolled back snapshot")?
                .prompt_snippets
                .iter()
                .find(|s| s.id == g1.id)
                .is_some_and(|s| s.pinned),
            "failed optimistic snippet update must roll back cleanly"
        );
        world.hit("prompt_snippets.ui_projection_and_optimistic_verified");

        // 6b. Verify `snippet.record_use` increments `use_count` without bumping `revision`,
        //     auto-fills empty Composer chip slots once `use_count >= 2`, and excludes the
        //     starter snippet (`Recommend snippets`) from auto-fill even when used repeatedly.
        let use_starter_res = world.client_call(
            "snippet.record_use",
            json!({ "id": STARTER_MINE_HISTORY_SNIPPET_ID }),
            None,
        )?;
        ensure!(use_starter_res["recorded"] == json!(true));
        world.client_call(
            "snippet.record_use",
            json!({ "id": STARTER_MINE_HISTORY_SNIPPET_ID }),
            None,
        )?;
        world.client_call(
            "snippet.record_use",
            json!({ "id": STARTER_MINE_HISTORY_SNIPPET_ID }),
            None,
        )?;
        // First use of `routed_global_snip` (use_count = 1 < 2): must NOT auto-fill yet.
        let use1_res = world.client_call(
            "snippet.record_use",
            json!({ "id": routed_global_snip.id }),
            None,
        )?;
        let use1_snip: PromptSnippet = serde_json::from_value(use1_res["snippet"].clone())?;
        ensure!(
            use1_snip.use_count == 1 && use1_snip.revision == routed_global_snip.revision,
            "snippet.record_use must increment use_count without bumping revision"
        );
        let snap_after_use1 = world.server("local").context("local")?.snapshot()?;
        let chips_after_use1 = pinned_chips_for_context(
            &snap_after_use1.prompt_snippets,
            Some(&local_proj),
            MAX_PINNED_CHIPS,
        );
        ensure!(
            chips_after_use1.len() == 2
                && !chips_after_use1
                    .iter()
                    .any(|s| s.id == STARTER_MINE_HISTORY_SNIPPET_ID),
            "starter snippet and use_count=1 snippet must not auto-fill composer chips"
        );
        // Second use of `routed_global_snip` (use_count = 2 >= AUTO_CHIP_MIN_USE_COUNT):
        // must auto-fill the 3rd slot right behind the 2 pinned chips (p1, g1).
        world.advance(std::time::Duration::from_millis(50))?;
        let use2_res = world.client_call(
            "snippet.record_use",
            json!({ "id": routed_global_snip.id }),
            None,
        )?;
        let use2_snip: PromptSnippet = serde_json::from_value(use2_res["snippet"].clone())?;
        ensure!(
            use2_snip.use_count == 2
                && use2_snip.last_used_at >= use1_snip.last_used_at
                && use2_snip.revision == routed_global_snip.revision,
            "second snippet.record_use must reach use_count=2 without bumping revision"
        );
        let snap_after_use2 = world.server("local").context("local")?.snapshot()?;
        let chips_after_use2 = pinned_chips_for_context(
            &snap_after_use2.prompt_snippets,
            Some(&local_proj),
            MAX_PINNED_CHIPS,
        );
        ensure!(
            chips_after_use2.len() == 3
                && chips_after_use2[0].id == p1.id
                && chips_after_use2[1].id == g1.id
                && chips_after_use2[2].id == routed_global_snip.id
                && !chips_after_use2[2].pinned,
            "frequent unpinned snippet (use_count=2) must auto-fill 3rd composer chip slot behind pinned chips"
        );
        world.hit("prompt_snippets.frequency_autofill_verified");

        // 7a. Verify `chat.user_prompts.list` RPC and MCP tools (`canban_list_user_prompts`,
        //     `canban_list_snippets`, `canban_create_snippet`, `canban_update_snippet`), plus
        //     starter snippet deletion staying deleted across host reboot.
        {
            let srv = world.server("local").context("local")?;
            let now = srv.now_ms();
            let proj_tid = format!("thread:conv:{local_proj}-eval");
            let glob_tid = "thread:conv:global-eval".to_owned();
            {
                let store = canban_storage::Store::open(&world.servers["local-server"].home)?;
                let db = store.db();
                db.save_chat_thread(&ChatThread {
                    id: proj_tid.clone(),
                    owner: ThreadOwner::conversation(
                        format!("conv-{local_proj}-eval"),
                        local_proj.clone(),
                    ),
                    scope_id: Some(local_proj.clone()),
                    bot_id: None,
                    title: "Project Eval Thread".into(),
                    acp_agent: None,
                    acp_model: None,
                    reasoning_effort: None,
                    orchestrator: None,
                    pinned: false,
                    archived: false,
                    created_at: now,
                    last_message_at: now + 50,
                    last_sequence: 4,
                    selected_worktree_path: None,
                    external_channel: None,
                })?;
                db.save_chat_thread(&ChatThread {
                    id: glob_tid.clone(),
                    owner: ThreadOwner::conversation("conv-global-eval", GLOBAL_PROJECT_ID),
                    scope_id: Some(GLOBAL_PROJECT_ID.into()),
                    bot_id: None,
                    title: "Global Eval Thread".into(),
                    acp_agent: None,
                    acp_model: None,
                    reasoning_effort: None,
                    orchestrator: None,
                    pinned: false,
                    archived: false,
                    created_at: now,
                    last_message_at: now + 60,
                    last_sequence: 2,
                    selected_worktree_path: None,
                    external_channel: None,
                })?;
                let mk_msg = |id: &str,
                              tid: &str,
                              seq: u64,
                              kind: ChatSenderKind,
                              parts: Vec<ChatContentPart>,
                              ts: u64| ChatMessage {
                    id: id.into(),
                    thread_id: tid.into(),
                    sequence: seq,
                    sender_kind: kind,
                    sender_id: "u1".into(),
                    profile_id: None,
                    parts,
                    status: ChatMessageStatus::Completed,
                    client_request_key: None,
                    created_at: ts,
                    updated_at: ts,
                    external_sender: None,
                };
                // Human text message (long enough to test max_chars_per_prompt truncation).
                db.append_chat_message(&mk_msg(
                    "umsg-1",
                    &proj_tid,
                    1,
                    ChatSenderKind::User,
                    vec![ChatContentPart::Text {
                        text: "Run full APOSD review and check all edge cases before merging to main branch please".into(),
                    }],
                    now + 10,
                ))?;
                // Bot reply -> MUST be excluded.
                db.append_chat_message(&mk_msg(
                    "umsg-2",
                    &proj_tid,
                    2,
                    ChatSenderKind::Bot,
                    vec![ChatContentPart::Text {
                        text: "Bot reply noise that must never appear in user prompts".into(),
                    }],
                    now + 20,
                ))?;
                // User message with ONLY non-text part -> MUST be excluded.
                db.append_chat_message(&mk_msg(
                    "umsg-3",
                    &proj_tid,
                    3,
                    ChatSenderKind::User,
                    vec![ChatContentPart::Thinking {
                        text: "internal thinking noise".into(),
                    }],
                    now + 30,
                ))?;
                // Second human text message in project thread.
                db.append_chat_message(&mk_msg(
                    "umsg-4",
                    &proj_tid,
                    4,
                    ChatSenderKind::User,
                    vec![ChatContentPart::Text {
                        text: "再跑一轮 DST 验证".into(),
                    }],
                    now + 40,
                ))?;
                // Global human text message.
                db.append_chat_message(&mk_msg(
                    "umsg-5",
                    &glob_tid,
                    1,
                    ChatSenderKind::User,
                    vec![ChatContentPart::Text {
                        text: "先从第一性原理分析方案".into(),
                    }],
                    now + 60,
                ))?;
            }

            // Direct RPC: global scan returns 3 human text prompts ordered newest-first.
            let all_prompts_val = world.client_call(
                "chat.user_prompts.list",
                json!({ "limit": 50, "max_chars_per_prompt": 40 }),
                None,
            )?;
            let all_prompts: Vec<RecentUserPrompt> =
                serde_json::from_value(all_prompts_val["prompts"].clone())?;
            ensure!(
                all_prompts.len() == 3,
                "expected 3 human text prompts, got {}",
                all_prompts.len()
            );
            ensure!(
                all_prompts[0].project_id.is_none()
                    && all_prompts[0].text == "先从第一性原理分析方案",
                "newest prompt must be global user prompt"
            );
            ensure!(
                all_prompts[1].project_id.as_deref() == Some(local_proj.as_str())
                    && all_prompts[1].text == "再跑一轮 DST 验证",
                "second prompt must be latest project user prompt"
            );
            ensure!(
                all_prompts[2].text.ends_with('…') && all_prompts[2].text.chars().count() == 41,
                "long prompt must truncate cleanly to max_chars_per_prompt + ellipsis: {:?}",
                all_prompts[2].text
            );

            // Project-scoped RPC returns only the 2 project prompts.
            let proj_prompts_val = world.client_call(
                "chat.user_prompts.list",
                json!({ "project_id": local_proj, "limit": 50 }),
                Some(&local_proj),
            )?;
            let proj_prompts: Vec<RecentUserPrompt> =
                serde_json::from_value(proj_prompts_val["prompts"].clone())?;
            ensure!(
                proj_prompts.len() == 2
                    && proj_prompts
                        .iter()
                        .all(|p| p.project_id.as_deref() == Some(local_proj.as_str())),
                "project_id filter must return only matching project user prompts"
            );

            // MCP tools end-to-end via in-process MCP executor.
            let mcp_token = srv.mcp_registry().issue_token(
                "sess-snippet-mcp",
                McpTokenClaims {
                    actor_kind: McpActorKind::CardAgent,
                    bot_id: None,
                    scope_id: Some(local_proj.clone()),
                    resource_ref: None,
                    source_trust: McpSourceTrust::TrustedOwner,
                    enabled_toolsets: vec!["core".into()],
                    issued_at: srv.now_ms() as i64,
                    expires_at: None,
                },
            )?;
            let mcp_prompts_resp = srv
                .mcp_call_in_process(
                    &mcp_token,
                    mcp_tool_req(
                        1,
                        "canban_list_user_prompts",
                        json!({ "project_id": local_proj }),
                    ),
                )
                .context("canban_list_user_prompts response")?;
            let mcp_prompts_val = parse_mcp_json(&mcp_prompts_resp)?;
            ensure!(
                mcp_prompts_val["prompts"]
                    .as_array()
                    .is_some_and(|a| a.len() == 2),
                "canban_list_user_prompts must return 2 project prompts"
            );
            world.hit("prompt_snippets.user_prompts_rpc_and_mcp_verified");

            // MCP snippet create (defaults pinned=false, infers project_id from claims when scope=project).
            let mcp_create_resp = srv
                .mcp_call_in_process(
                    &mcp_token,
                    mcp_tool_req(
                        2,
                        "canban_create_snippet",
                        json!({
                            "scope": "project",
                            "title": "MCP Mined Snippet",
                            "body": "Run Canban DST and fix failures.",
                            "request_key": format!("mcp-snip-idemp-{seed}"),
                        }),
                    ),
                )
                .context("canban_create_snippet response")?;
            let mcp_create_val = parse_mcp_json(&mcp_create_resp)?;
            let mcp_snip: PromptSnippet =
                serde_json::from_value(mcp_create_val["snippet"].clone())?;
            ensure!(
                !mcp_snip.pinned
                    && mcp_snip.scope == PromptSnippetScope::Project
                    && mcp_snip.project_id.as_deref() == Some(local_proj.as_str()),
                "canban_create_snippet must default pinned=false and infer project_id from scope_id"
            );

            // MCP list snippets filtered by scope=project.
            let mcp_list_resp = srv
                .mcp_call_in_process(
                    &mcp_token,
                    mcp_tool_req(
                        3,
                        "canban_list_snippets",
                        json!({ "scope": "project", "project_id": local_proj }),
                    ),
                )
                .context("canban_list_snippets response")?;
            let mcp_list_val = parse_mcp_json(&mcp_list_resp)?;
            let listed: Vec<PromptSnippet> =
                serde_json::from_value(mcp_list_val["snippets"].clone())?;
            ensure!(
                listed
                    .iter()
                    .all(|s| s.scope == PromptSnippetScope::Project)
                    && listed.iter().any(|s| s.id == mcp_snip.id),
                "canban_list_snippets scope=project must return project snippets including created one"
            );

            // MCP update snippet with expected_revision (promote project -> global).
            let mcp_upd_resp = srv
                .mcp_call_in_process(
                    &mcp_token,
                    mcp_tool_req(
                        4,
                        "canban_update_snippet",
                        json!({
                            "id": mcp_snip.id,
                            "scope": "global",
                            "title": "MCP Mined Snippet Global",
                            "expected_revision": mcp_snip.revision,
                        }),
                    ),
                )
                .context("canban_update_snippet response")?;
            let mcp_upd_val = parse_mcp_json(&mcp_upd_resp)?;
            let mcp_snip_v2: PromptSnippet =
                serde_json::from_value(mcp_upd_val["snippet"].clone())?;
            ensure!(
                mcp_snip_v2.scope == PromptSnippetScope::Global
                    && mcp_snip_v2.project_id.is_none()
                    && mcp_snip_v2.revision == 2,
                "canban_update_snippet must promote scope to global and increment revision"
            );
            // Clean up MCP-created snippet so downstream byte-cap arithmetic stays deterministic.
            world.client_call("snippet.delete", json!({ "id": mcp_snip.id }), None)?;
            world.hit("prompt_snippets.mcp_snippet_tools_verified");
        }

        // Delete the seeded starter snippet on local and reboot local to confirm it never resurrects.
        world.client_call(
            "snippet.delete",
            json!({ "id": STARTER_MINE_HISTORY_SNIPPET_ID }),
            None,
        )?;
        world.reboot_host("local", Default::default())?;
        world.advance(std::time::Duration::from_millis(800))?;
        let local_after_starter_del = world.server("local").context("local")?.snapshot()?;
        ensure!(
            !local_after_starter_del
                .prompt_snippets
                .iter()
                .any(|s| s.id == STARTER_MINE_HISTORY_SNIPPET_ID),
            "deleted starter snippet must never resurrect across host restart"
        );

        // 7. Project deletion must cascade-clean project snippets while keeping Global snippets.
        world.client_call(
            "project.delete",
            json!({ "project_id": local_proj }),
            Some(&local_proj),
        )?;
        // [B-ORACLE] Confirm authoritative server cascade deletion of project snippets.
        let after_del_proj = world.server("local").context("local")?.snapshot()?;
        ensure!(
            !after_del_proj.prompt_snippets.iter().any(|s| s.id == p1.id),
            "deleting project must cascade-delete its project snippets"
        );
        ensure!(
            after_del_proj.prompt_snippets.iter().any(|s| s.id == g1.id),
            "deleting project must preserve global snippets"
        );
        world.hit("prompt_snippets.project_delete_cascade_verified");

        // Verify mounted WebUI also reflects cascade deletion over WebSocket.
        web.pump_until(world, 6_000, true, |sess, _| {
            let snap = sess.merged_snapshot();
            Ok(!snap.prompt_snippets.iter().any(|s| s.id == p1_id_for_web)
                && snap.prompt_snippets.iter().any(|s| s.id == g1_id_for_web))
        })?;

        // 8. PROD_BUG-3 regression: enforce MAX_PROMPT_SNIPPETS_TOTAL_BYTES aggregate ceiling
        //    across `snippet.create` and `snippet.update` so `Snapshot.prompt_snippets` can never
        //    push `Snapshot` near the 512 KiB ceiling on Desktop or Mobile.
        let bulk_body = "x".repeat(7_900);
        for idx in 0..16 {
            world.client_call(
                "snippet.create",
                json!({
                    "scope": "global",
                    "title": format!("Bulk Cap {idx:02}"),
                    "body": bulk_body,
                    "pinned": false,
                }),
                None,
            )?;
        }
        // [B-ORACLE] Compute exact remaining byte headroom before testing ceiling rejection.
        let snap_near_cap = world.server("local").context("local")?.snapshot()?;
        let used_bytes: usize = snap_near_cap
            .prompt_snippets
            .iter()
            .map(|s| prompt_snippet_bytes(&s.title, &s.body))
            .sum();
        ensure!(
            used_bytes < MAX_PROMPT_SNIPPETS_TOTAL_BYTES,
            "bulk setup should still be under MAX_PROMPT_SNIPPETS_TOTAL_BYTES (used {used_bytes})"
        );
        let filler_title = "Bulk Cap Filler";
        let filler_body_len = MAX_PROMPT_SNIPPETS_TOTAL_BYTES
            .saturating_sub(used_bytes)
            .saturating_sub(filler_title.len())
            .saturating_sub(100);
        let filler_res = world.client_call(
            "snippet.create",
            json!({
                "scope": "global",
                "title": filler_title,
                "body": "y".repeat(filler_body_len),
                "pinned": false,
            }),
            None,
        )?;
        let filler_snip: PromptSnippet = serde_json::from_value(filler_res["snippet"].clone())?;

        // [B-ORACLE] Record authoritative count before overflow attempts.
        let snap_before_overflow = world.server("local").context("local")?.snapshot()?;
        let count_before_overflow = snap_before_overflow.prompt_snippets.len();

        // Overflow via `snippet.create` must fail cleanly without mutating state.
        let create_overflow = world.client_call(
            "snippet.create",
            json!({
                "scope": "global",
                "title": "Overflow Create",
                "body": "z".repeat(256),
                "pinned": false,
            }),
            None,
        );
        ensure!(
            create_overflow.is_err(),
            "snippet.create exceeding MAX_PROMPT_SNIPPETS_TOTAL_BYTES must be rejected"
        );
        let create_err = create_overflow.unwrap_err().to_string();
        ensure!(
            create_err.contains("exceeds limit"),
            "unexpected snippet.create cap error: {create_err}"
        );

        // Overflow via `snippet.update` must also fail cleanly without mutating body or revision.
        let update_overflow = world.client_call(
            "snippet.update",
            json!({
                "id": filler_snip.id,
                "body": "y".repeat(filler_body_len + 256),
                "expected_revision": filler_snip.revision,
            }),
            None,
        );
        ensure!(
            update_overflow.is_err(),
            "snippet.update exceeding MAX_PROMPT_SNIPPETS_TOTAL_BYTES must be rejected"
        );
        let update_err = update_overflow.unwrap_err().to_string();
        ensure!(
            update_err.contains("exceeds limit"),
            "unexpected snippet.update cap error: {update_err}"
        );

        // [B-ORACLE] Confirm zero state mutation and Snapshot stays well under 512 KiB.
        let snap_after_overflow = world.server("local").context("local")?.snapshot()?;
        ensure!(
            snap_after_overflow.prompt_snippets.len() == count_before_overflow,
            "rejected snippet.create must not mutate stored snippet count"
        );
        let filler_after = snap_after_overflow
            .prompt_snippets
            .iter()
            .find(|s| s.id == filler_snip.id)
            .context("filler snippet still present")?;
        ensure!(
            filler_after.revision == filler_snip.revision
                && filler_after.body.len() == filler_body_len,
            "rejected snippet.update must not mutate revision or body"
        );
        let total_stored_bytes: usize = snap_after_overflow
            .prompt_snippets
            .iter()
            .map(|s| prompt_snippet_bytes(&s.title, &s.body))
            .sum();
        ensure!(
            total_stored_bytes <= MAX_PROMPT_SNIPPETS_TOTAL_BYTES,
            "stored prompt snippets bytes ({total_stored_bytes}) exceeded cap ({MAX_PROMPT_SNIPPETS_TOTAL_BYTES})"
        );
        let snap_json_bytes = serde_json::to_vec(&snap_after_overflow)?.len();
        ensure!(
            snap_json_bytes < 512 * 1024,
            "Snapshot JSON size ({snap_json_bytes}B) must remain well under 512 KiB"
        );
        world.hit("prompt_snippets.aggregate_byte_cap_enforced");

        // 10. Clean up filler snippets so subsequent bidirectional sync scenarios operate within
        //     comfortable quota headroom, then verify all Task #228 cross-host sync invariants.
        let local_fillers: Vec<String> = world
            .server("local")
            .context("local")?
            .snapshot()?
            .prompt_snippets
            .into_iter()
            .filter(|s| s.title.starts_with("Bulk Cap ") || s.body.len() >= 1_000)
            .map(|s| s.id)
            .collect();
        for fid in local_fillers {
            world.client_call("snippet.delete", json!({ "id": fid }), None)?;
        }
        world.advance(std::time::Duration::from_millis(1200))?;

        // 10a. Fingerprint match no-op check (0 records transferred when fingerprints match).
        let converged_local = world.server("local").context("local")?.snapshot()?;
        let converged_remote_a = world.server("remote-a").context("remote-a")?.snapshot()?;
        let converged_fp = converged_local
            .global_snippets_fingerprint
            .clone()
            .context("local global_snippets_fingerprint")?;
        ensure!(
            converged_remote_a.global_snippets_fingerprint.as_deref()
                == Some(converged_fp.as_str()),
            "remote-a must match local global_snippets_fingerprint before no-op check"
        );
        let noop_resp = world.server("remote-a").context("remote-a")?.call(
            "snippet.global.sync",
            json!({ "fingerprint": converged_fp }),
        )?;
        ensure!(
            noop_resp["matched"].as_bool() == Some(true) && noop_resp.get("records").is_none(),
            "matching fingerprint must short-circuit with matched=true and 0 records: {noop_resp}"
        );
        world.hit("prompt_snippets.noop_fingerprint_zero_records_verified");

        // 10b. Offline bidirectional LWW + monotone use_count + offline local visibility:
        //      Partition `ui-client` <-> `remote-a`, concurrently create distinct global snippets
        //      and edit the SAME shared global snippet on both hosts, then heal and verify LWW
        //      convergence.
        let shared_snip: PromptSnippet = serde_json::from_value(
            world.client_call(
                "snippet.create",
                json!({
                    "scope": "global",
                    "title": "Shared LWW Base",
                    "body": "Initial shared body.",
                    "pinned": false,
                }),
                None,
            )?["snippet"]
                .clone(),
        )?;
        world.advance(std::time::Duration::from_millis(1000))?;
        ensure!(
            world
                .server("remote-a")
                .context("remote-a")?
                .snapshot()?
                .prompt_snippets
                .iter()
                .any(|s| s.id == shared_snip.id),
            "shared_snip must replicate to remote-a before partition"
        );

        world.partition("ui-client", "remote-a");
        world.advance(std::time::Duration::from_millis(600))?;

        // Local offline writes (earlier timestamp t1).
        let local_offline_only: PromptSnippet = serde_json::from_value(
            world.client_call(
                "snippet.create",
                json!({
                    "scope": "global",
                    "title": "Local Offline Global",
                    "body": "Created on local while remote-a partitioned.",
                    "pinned": false,
                }),
                None,
            )?["snippet"]
                .clone(),
        )?;
        world.client_call(
            "snippet.update",
            json!({
                "id": shared_snip.id,
                "title": "Shared LWW Local Older",
                "body": "Local offline edit (older).",
            }),
            None,
        )?;
        world.client_call("snippet.record_use", json!({ "id": shared_snip.id }), None)?;
        world.client_call("snippet.record_use", json!({ "id": shared_snip.id }), None)?;
        world.client_call("snippet.record_use", json!({ "id": shared_snip.id }), None)?;

        // Offline visibility check: local Global snippets remain 100% visible in Desktop merged
        // snapshot while remote-a is partitioned.
        let offline_merged = world.client_merged_snapshot_exec()?;
        ensure!(
            offline_merged
                .prompt_snippets
                .iter()
                .any(|s| s.id == local_offline_only.id)
                && offline_merged
                    .prompt_snippets
                    .iter()
                    .any(|s| s.id == shared_snip.id),
            "local global snippets must remain visible while remote-a is offline"
        );

        // Advance clock so remote-a's concurrent edit has a strictly newer timestamp t2 > t1.
        world.advance(std::time::Duration::from_millis(2000))?;

        let remote_offline_only: PromptSnippet = serde_json::from_value(
            world.server("remote-a").context("remote-a")?.call(
                "snippet.create",
                json!({
                    "scope": "global",
                    "title": "Remote Offline Global",
                    "body": "Created on remote-a while partitioned.",
                    "pinned": true,
                }),
            )?["snippet"]
                .clone(),
        )?;
        world.server("remote-a").context("remote-a")?.call(
            "snippet.update",
            json!({
                "id": shared_snip.id,
                "title": "Shared LWW Remote Newer",
                "body": "Remote offline edit wins LWW.",
            }),
        )?;
        world
            .server("remote-a")
            .context("remote-a")?
            .call("snippet.record_use", json!({ "id": shared_snip.id }))?;

        // Heal partition and quiesce: both hosts must converge bidirectionally.
        world.repair("ui-client", "remote-a");
        world.heal_and_quiesce(8_000)?;
        world.advance(std::time::Duration::from_millis(1200))?;

        let post_lww_local = world.server("local").context("local")?.snapshot()?;
        let post_lww_remote_a = world.server("remote-a").context("remote-a")?.snapshot()?;
        ensure!(
            post_lww_local.global_snippets_fingerprint
                == post_lww_remote_a.global_snippets_fingerprint,
            "local and remote-a fingerprints must match after offline LWW heal"
        );
        for (label, snap) in [("local", &post_lww_local), ("remote-a", &post_lww_remote_a)] {
            ensure!(
                snap.prompt_snippets
                    .iter()
                    .any(|s| s.id == local_offline_only.id),
                "{label} missing local_offline_only after bidirectional sync"
            );
            ensure!(
                snap.prompt_snippets
                    .iter()
                    .any(|s| s.id == remote_offline_only.id && s.pinned),
                "{label} missing remote_offline_only after bidirectional sync"
            );
            let merged_shared = snap
                .prompt_snippets
                .iter()
                .find(|s| s.id == shared_snip.id)
                .with_context(|| format!("{label} missing shared_snip"))?;
            ensure!(
                merged_shared.title == "Shared LWW Remote Newer"
                    && merged_shared.body == "Remote offline edit wins LWW."
                    && merged_shared.use_count == 3,
                "{label} shared_snip LWW + monotone max(use_count) mismatch: {merged_shared:?}"
            );
        }
        world.hit("prompt_snippets.offline_bidirectional_lww_verified");

        // 10c. 3-host transitive sync (`remote-a <-> local (Hub) <-> remote-b`):
        //      Verify `remote_offline_only` (originated on remote-a) already propagated through
        //      local Hub to remote-b, AND a new global snippet created directly on remote-b
        //      propagates transitively to local and remote-a.
        let remote_b_pre = world.server("remote-b").context("remote-b")?.snapshot()?;
        ensure!(
            remote_b_pre
                .prompt_snippets
                .iter()
                .any(|s| s.id == remote_offline_only.id),
            "remote-a snippet must transitively replicate through local Hub to remote-b"
        );
        let remote_b_origin: PromptSnippet = serde_json::from_value(
            world.server("remote-b").context("remote-b")?.call(
                "snippet.create",
                json!({
                    "scope": "global",
                    "title": "Transitive From Remote B",
                    "body": "Propagates B -> Hub -> A.",
                    "pinned": false,
                }),
            )?["snippet"]
                .clone(),
        )?;
        world.advance(std::time::Duration::from_millis(1600))?;
        for host_label in ["local", "remote-a", "remote-b"] {
            let snap = world.server(host_label).context(host_label)?.snapshot()?;
            ensure!(
                snap.prompt_snippets
                    .iter()
                    .any(|s| s.id == remote_b_origin.id && s.title == "Transitive From Remote B"),
                "{host_label} missing 3-host transitive global snippet"
            );
        }
        let fp_local = world
            .server("local")
            .context("local")?
            .snapshot()?
            .global_snippets_fingerprint;
        let fp_a = world
            .server("remote-a")
            .context("remote-a")?
            .snapshot()?
            .global_snippets_fingerprint;
        let fp_b = world
            .server("remote-b")
            .context("remote-b")?
            .snapshot()?
            .global_snippets_fingerprint;
        ensure!(
            fp_local.is_some() && fp_local == fp_a && fp_a == fp_b,
            "all 3 hosts must converge to identical fingerprint: local={fp_local:?} a={fp_a:?} b={fp_b:?}"
        );
        world.hit("prompt_snippets.three_host_transitive_sync_verified");

        // 10d. Mobile/WebUI direct edit on remote-a -> Desktop detects fingerprint push live.
        let mut remote_webui = WebUiSimSession::new(world, "remote-a", seed ^ 0x5120, 50, 50)?;
        remote_webui.pump_until(world, 5_000, true, |sess, _| {
            Ok(!sess.has_in_flight_or_pending())
        })?;
        let created_slot = std::sync::Arc::new(std::sync::Mutex::new(None::<PromptSnippet>));
        {
            let slot = std::sync::Arc::clone(&created_slot);
            remote_webui.act(move |ui, _| {
                canban_ui::snippets::create_snippet(
                    ui,
                    PromptSnippetScope::Global,
                    None,
                    "Mobile WebUI Global".into(),
                    "Created via Mobile WebUI connected directly to remote-a.".into(),
                    false,
                    move |res| {
                        if let Ok(s) = res {
                            *slot.lock().unwrap() = Some(s);
                        }
                    },
                );
            })?;
        }
        remote_webui.pump_until(world, 5_000, true, |sess, _| {
            Ok(!sess.has_in_flight_or_pending() && created_slot.lock().unwrap().is_some())
        })?;
        let webui_created = created_slot
            .lock()
            .unwrap()
            .clone()
            .context("Mobile WebUI snippet.create on remote-a did not complete")?;
        {
            let upd_id = webui_created.id.clone();
            let upd_rev = webui_created.revision;
            remote_webui.act(move |ui, _| {
                canban_ui::snippets::update_snippet(
                    ui,
                    canban_ui::snippets::SnippetUpdateRequest {
                        id: upd_id,
                        scope: PromptSnippetScope::Global,
                        project_id: None,
                        title: "Mobile WebUI Global Live".into(),
                        body: "Updated via Mobile WebUI connected directly to remote-a.".into(),
                        pinned: false,
                        expected_revision: upd_rev,
                    },
                    |_| {},
                );
            })?;
        }
        remote_webui.pump_until(world, 5_000, true, |sess, _| {
            Ok(!sess.has_in_flight_or_pending())
        })?;
        world.advance(std::time::Duration::from_millis(1600))?;
        let local_after_webui = world.server("local").context("local")?.snapshot()?;
        let remote_b_after_webui = world.server("remote-b").context("remote-b")?.snapshot()?;
        let merged_after_webui = world.client_merged_snapshot_exec()?;
        ensure!(
            local_after_webui
                .prompt_snippets
                .iter()
                .any(|s| s.id == webui_created.id && s.title == "Mobile WebUI Global Live")
                && remote_b_after_webui
                    .prompt_snippets
                    .iter()
                    .any(|s| s.id == webui_created.id && s.title == "Mobile WebUI Global Live")
                && merged_after_webui
                    .prompt_snippets
                    .iter()
                    .filter(|s| s.id == webui_created.id)
                    .count()
                    == 1,
            "Mobile/WebUI direct remote edit must propagate live to Desktop and remote-b with zero duplicates"
        );
        world.hit("prompt_snippets.webui_remote_edit_live_sync_verified");

        // 10e. Cross-host delete + Starter snippet (`Recommend snippets`) tombstone propagation
        //      and non-resurrection across reboots & reconnects.
        world.client_call(
            "snippet.delete",
            json!({ "id": STARTER_MINE_HISTORY_SNIPPET_ID }),
            None,
        )?;
        world
            .server("remote-a")
            .context("remote-a")?
            .call("snippet.delete", json!({ "id": local_offline_only.id }))?;
        world.advance(std::time::Duration::from_millis(1600))?;

        for host_label in ["local", "remote-a", "remote-b"] {
            let snap = world.server(host_label).context(host_label)?.snapshot()?;
            ensure!(
                !snap
                    .prompt_snippets
                    .iter()
                    .any(|s| s.id == STARTER_MINE_HISTORY_SNIPPET_ID
                        || s.id == local_offline_only.id),
                "{host_label} must not show tombstoned starter or deleted global snippet"
            );
            let list_resp = world
                .server(host_label)
                .context(host_label)?
                .call("snippet.list", json!({}))?;
            let list_snips: Vec<PromptSnippet> =
                serde_json::from_value(list_resp["snippets"].clone())?;
            ensure!(
                !list_snips
                    .iter()
                    .any(|s| s.id == STARTER_MINE_HISTORY_SNIPPET_ID
                        || s.id == local_offline_only.id),
                "{host_label} snippet.list must never leak tombstones"
            );
        }

        // Reboot remote-a and remote-b, reconnect, and verify deleted starter & global snippet
        // NEVER resurrect.
        world.reboot_host("remote-a", Default::default())?;
        world.reboot_host("remote-b", Default::default())?;
        world.heal_and_quiesce(8_000)?;
        world.advance(std::time::Duration::from_millis(1200))?;
        for host_label in ["local", "remote-a", "remote-b"] {
            let snap = world.server(host_label).context(host_label)?.snapshot()?;
            ensure!(
                !snap
                    .prompt_snippets
                    .iter()
                    .any(|s| s.id == STARTER_MINE_HISTORY_SNIPPET_ID
                        || s.id == local_offline_only.id),
                "{host_label} resurrected deleted starter/global snippet after reboot + reconnect"
            );
        }
        world.hit("prompt_snippets.tombstone_delete_and_starter_non_resurrection_verified");

        world.advance(std::time::Duration::from_millis(800))?;
        let _ = world.sample_remote_transport_wire_stats();
        let transport_stats = world.wire_transport_totals();
        ensure!(
            transport_stats.total_frames > 0,
            "prompt_snippets must exercise real framed Turmoil wire transport (got 0 frames)"
        );
        world
            .wire_dedup_audit()
            .assert_all_clean()
            .map_err(|msg| anyhow!("prompt_snippets WireDedupAudit violation: {msg}"))?;
        oracle.check_final_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
