//! Scenario #11 — Multi-client concurrent sync & recovery:
//! 2 independent clients (`ui-client` + `ui-client-2` via `SimWorldConfig.extra_clients`)
//! racing concurrently via `client_spawn_on`, 2-client 3-way disjoint-field auto-merge,
//! same-field conflict resolution, client crash/restart with dirty `.outbox.json`, and
//! `quiesce_natural` unassisted reconnect + outbox drain recovery!
use crate::{
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{SimWorldConfig, run_with_world},
};
use anyhow::{Result, ensure};
use canban_types::{HostConnectionState, SyncAction, SyncItemState};
use canban_ui::projects::selection::{PendingRemoteRestore, restore as restore_project_selection};
use serde_json::json;
use std::time::Duration;

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::mobile_default(seed, "multi_client_sync");
    cfg.remote_hosts = vec!["remote-a".into()];
    cfg.extra_clients = vec!["ui-client-2".into()];
    cfg.min_latency_ms = 5;
    cfg.max_latency_ms = 35;

    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();

        // 1. Client 1 creates a project and 3 shared cards; wait until BOTH clients observe them.
        let dir = world.project_dir("multi-client")?;
        let proj = world.client_call_on(
            "ui-client",
            "project.create",
            json!({ "host_id": "remote-a", "name": "Shared Project", "directory": dir }),
            None,
        )?;
        let pid = proj["id"].as_str().unwrap().to_owned();

        let c1 = world.client_call_on(
            "ui-client",
            "card.create",
            json!({ "project_id": pid, "title": "Race Card 1", "body": "base-1" }),
            Some(&pid),
        )?;
        let c2 = world.client_call_on(
            "ui-client",
            "card.create",
            json!({ "project_id": pid, "title": "AutoMerge Card 2", "body": "base-2" }),
            Some(&pid),
        )?;
        let c3 = world.client_call_on(
            "ui-client",
            "card.create",
            json!({ "project_id": pid, "title": "Conflict Card 3", "body": "base-3" }),
            Some(&pid),
        )?;
        let cid1 = c1["id"].as_str().unwrap().to_owned();
        let cid2 = c2["id"].as_str().unwrap().to_owned();
        let cid3 = c3["id"].as_str().unwrap().to_owned();

        world.wait_until(15_000, |w| {
            let s1 = w.client_merged_snapshot_on("ui-client")?;
            let s2 = w.client_merged_snapshot_on("ui-client-2")?;
            Ok(s1.cards.len() == 3 && s2.cards.len() == 3)
        })?;
        oracle.check_step_invariants(world)?;

        // 2. Concurrent online race: BOTH clients spawn `comment.add` on `c1` and `card.create`
        //    simultaneously via `client_spawn_on`!
        let h1_comment = world.client_spawn_on(
            "ui-client",
            "comment.add",
            json!({ "card_id": cid1, "body": "concurrent-from-client-1" }),
            Some(&pid),
        )?;
        let h2_comment = world.client_spawn_on(
            "ui-client-2",
            "comment.add",
            json!({ "card_id": cid1, "body": "concurrent-from-client-2" }),
            Some(&pid),
        )?;
        let h1_create = world.client_spawn_on(
            "ui-client",
            "card.create",
            json!({ "project_id": pid, "title": "Created by Client 1" }),
            Some(&pid),
        )?;
        let h2_create = world.client_spawn_on(
            "ui-client-2",
            "card.create",
            json!({ "project_id": pid, "title": "Created by Client 2" }),
            Some(&pid),
        )?;

        let _ = world.await_call(h1_comment, 10_000)?;
        let _ = world.await_call(h2_comment, 10_000)?;
        let _ = world.await_call(h1_create, 10_000)?;
        let _ = world.await_call(h2_create, 10_000)?;

        world.wait_until(15_000, |w| {
            let s1 = w.client_merged_snapshot_on("ui-client")?;
            let s2 = w.client_merged_snapshot_on("ui-client-2")?;
            Ok(s1.cards.len() == 5 && s2.cards.len() == 5)
        })?;
        let tl_c1 = world.client_call_on(
            "ui-client",
            "timeline.list",
            json!({ "card_id": cid1, "tail": true, "limit": 50, "view": "full" }),
            Some(&pid),
        )?;
        let tl_text = tl_c1.to_string();
        ensure!(
            tl_text.contains("concurrent-from-client-1")
                && tl_text.contains("concurrent-from-client-2"),
            "Concurrent client comments were lost: {tl_text}"
        );
        world.hit("multi_client.concurrent_online_race");

        // 3. 2-Client 3-way disjoint-field auto-merge + `quiesce_natural` unassisted recovery!
        //    Partition `ui-client-2` <-> `remote-a`.
        //    - `ui-client-2` edits ONLY `body` on `c2` offline.
        //    - `ui-client` (online!) edits ONLY `title` on `c2`.
        //    Repair link and call `quiesce_natural` (no manual reconnect nudge!):
        //    BOTH edits must merge automatically with ZERO conflicts!
        world.partition("ui-client-2", "remote-a");
        world.advance(Duration::from_millis(120))?;

        let c2_rev_c2 = world
            .client_merged_snapshot_on("ui-client-2")?
            .cards
            .iter()
            .find(|c| c.id == cid2)
            .unwrap()
            .revision;
        let _ = world.client_call_on(
            "ui-client-2",
            "card.update",
            json!({
                "card_id": cid2,
                "revision": c2_rev_c2,
                "body": "client-2-disjoint-body",
            }),
            Some(&pid),
        )?;
        let c2_rev_c1 = world
            .client_merged_snapshot_on("ui-client")?
            .cards
            .iter()
            .find(|c| c.id == cid2)
            .unwrap()
            .revision;
        let _ = world.client_call_on(
            "ui-client",
            "card.update",
            json!({
                "card_id": cid2,
                "revision": c2_rev_c1,
                "title": "Client 1 Disjoint Title",
            }),
            Some(&pid),
        )?;

        // Repair link ONLY — let `quiesce_natural` verify unassisted reconnect + outbox drain!
        world.repair("ui-client-2", "remote-a");
        world.quiesce_natural(25_000)?;
        oracle.check_step_invariants(world)?;

        ensure!(
            world.client_sync_items_on("ui-client-2").is_empty(),
            "Expected disjoint 2-client edit to auto-merge with zero conflicts; items={:?}",
            world.client_sync_items_on("ui-client-2")
        );
        for client_name in ["ui-client", "ui-client-2"] {
            let snap = world.client_merged_snapshot_on(client_name)?;
            let card = snap.cards.iter().find(|c| c.id == cid2).unwrap();
            ensure!(
                card.title == "Client 1 Disjoint Title" && card.body == "client-2-disjoint-body",
                "Client {client_name} did not converge on 3-way auto-merge: title={:?} body={:?}",
                card.title,
                card.body
            );
        }
        world.hit("multi_client.two_client_three_way_auto_merge");
        world.hit("multi_client.quiesce_natural_recovery");

        // 4. 2-Client same-field conflict -> `SyncAction::UseMine` -> both clients converge!
        world.partition("ui-client-2", "remote-a");
        world.advance(Duration::from_millis(120))?;

        let c3_rev = world
            .client_merged_snapshot_on("ui-client-2")?
            .cards
            .iter()
            .find(|c| c.id == cid3)
            .unwrap()
            .revision;
        let _ = world.client_call_on(
            "ui-client-2",
            "card.update",
            json!({
                "card_id": cid3,
                "revision": c3_rev,
                "title": "Client 2 Winning Title",
            }),
            Some(&pid),
        )?;
        let _ = world.client_call_on(
            "ui-client",
            "card.update",
            json!({
                "card_id": cid3,
                "revision": c3_rev,
                "title": "Client 1 Competing Title",
            }),
            Some(&pid),
        )?;

        world.repair("ui-client-2", "remote-a");
        world.wait_until(20_000, |w| {
            Ok(w.client_sync_items_on("ui-client-2")
                .iter()
                .any(|i| matches!(i.state, SyncItemState::Conflict)))
        })?;
        let conflict = world
            .client_sync_items_on("ui-client-2")
            .into_iter()
            .find(|i| matches!(i.state, SyncItemState::Conflict))
            .unwrap();
        world.client_sync_action_on(
            "ui-client-2",
            &conflict.host_id,
            &conflict.mutation_id,
            SyncAction::UseMine,
        )?;
        world.quiesce_natural(25_000)?;
        for client_name in ["ui-client", "ui-client-2"] {
            let snap = world.client_merged_snapshot_on(client_name)?;
            let card = snap.cards.iter().find(|c| c.id == cid3).unwrap();
            ensure!(
                card.title == "Client 2 Winning Title",
                "Client {client_name} did not converge after UseMine: {:?}",
                card.title
            );
        }
        world.hit("multi_client.two_client_conflict_resolution");

        // 5. Client 2 crash & restart with dirty `.outbox.json` + natural unassisted drain!
        world.partition("ui-client-2", "remote-a");
        world.advance(Duration::from_millis(120))?;
        let dirty_c = world.client_call_on(
            "ui-client-2",
            "card.create",
            json!({
                "project_id": pid,
                "title": "Client 2 Crash-Resilient Card",
                "body": "saved-to-outbox-json",
            }),
            Some(&pid),
        )?;
        let dirty_cid = dirty_c["id"].as_str().unwrap().to_owned();
        let _ = world.client_call_on(
            "ui-client-2",
            "comment.add",
            json!({
                "card_id": dirty_cid,
                "body": "comment-surviving-client2-crash",
            }),
            Some(&pid),
        )?;

        world.crash_client_named("ui-client-2")?;
        world.advance(Duration::from_millis(250))?;
        world.bounce_client_named("ui-client-2")?;
        world.repair("ui-client-2", "remote-a");
        world.quiesce_natural(25_000)?;

        // Verify Client 1 sees Client 2's crash-recovered card and comment!
        world.wait_until(15_000, |w| {
            let s1 = w.client_merged_snapshot_on("ui-client")?;
            Ok(s1
                .cards
                .iter()
                .any(|c| c.title == "Client 2 Crash-Resilient Card"))
        })?;
        world.hit("multi_client.client_bounce_dirty_outbox");

        // 6. Offline `body` / `title` 3-way disjoint merge (`title` on Client 2 + `body` on Client 1)
        //    and concurrent `body` conflict + `UseMine` resolution!
        //    Also send legacy `"assignee"` in `card.create` / `card.update` to prove it is ignored cleanly.
        let assign_c = world.client_call_on(
            "ui-client",
            "card.create",
            json!({
                "project_id": pid,
                "title": "Body Title Merge Base",
                "body": "Initial body",
                "assignee": "developer",
            }),
            Some(&pid),
        )?;
        ensure!(
            assign_c.get("assignee").is_none(),
            "legacy assignee must not persist on card.create: {assign_c}"
        );
        let assign_cid = assign_c["id"].as_str().unwrap().to_owned();
        let assign_base_rev = assign_c["revision"].as_u64().unwrap();
        world.wait_until(15_000, |w| {
            let s2 = w.client_merged_snapshot_on("ui-client-2")?;
            Ok(s2
                .cards
                .iter()
                .any(|c| c.id == assign_cid && c.revision == assign_base_rev))
        })?;

        world.partition("ui-client-2", "remote-a");
        world.advance(Duration::from_millis(120))?;
        let upd_res = world.client_call_on(
            "ui-client",
            "card.update",
            json!({
                "card_id": assign_cid,
                "revision": assign_base_rev,
                "body": "Merged offline body",
                "assignee": "reviewer",
            }),
            Some(&pid),
        )?;
        ensure!(
            upd_res.get("assignee").is_none(),
            "legacy assignee must not persist on card.update receipt: {upd_res}"
        );
        let _ = world.client_call_on(
            "ui-client-2",
            "card.update",
            json!({
                "card_id": assign_cid,
                "revision": assign_base_rev,
                "title": "Disjoint Merge Title",
            }),
            Some(&pid),
        )?;
        world.repair("ui-client-2", "remote-a");
        world.quiesce_natural(25_000)?;
        for client_name in ["ui-client", "ui-client-2"] {
            let snap = world.client_merged_snapshot_on(client_name)?;
            let c = snap.cards.iter().find(|c| c.id == assign_cid).unwrap();
            ensure!(
                c.title == "Disjoint Merge Title" && c.body == "Merged offline body",
                "Client {client_name} disjoint title+body auto-merge failed: {c:?}"
            );
        }

        // Now force competing offline `body` edits at the same base revision and resolve via UseMine.
        let assign_rev2 = world
            .client_merged_snapshot_on("ui-client")?
            .cards
            .into_iter()
            .find(|c| c.id == assign_cid)
            .unwrap()
            .revision;
        world.partition("ui-client-2", "remote-a");
        world.advance(Duration::from_millis(120))?;
        let _ = world.client_call_on(
            "ui-client-2",
            "card.update",
            json!({
                "card_id": assign_cid,
                "revision": assign_rev2,
                "body": "Client 2 competing body",
            }),
            Some(&pid),
        )?;
        let _ = world.client_call_on(
            "ui-client",
            "card.update",
            json!({
                "card_id": assign_cid,
                "revision": assign_rev2,
                "body": "Client 1 competing body",
            }),
            Some(&pid),
        )?;
        world.repair("ui-client-2", "remote-a");
        world.wait_until(20_000, |w| {
            Ok(w.client_sync_items_on("ui-client-2")
                .iter()
                .any(|i| matches!(i.state, SyncItemState::Conflict)))
        })?;
        let assign_conflict = world
            .client_sync_items_on("ui-client-2")
            .into_iter()
            .find(|i| matches!(i.state, SyncItemState::Conflict))
            .unwrap();
        world.client_sync_action_on(
            "ui-client-2",
            &assign_conflict.host_id,
            &assign_conflict.mutation_id,
            SyncAction::UseMine,
        )?;
        world.quiesce_natural(25_000)?;
        for client_name in ["ui-client", "ui-client-2"] {
            let snap = world.client_merged_snapshot_on(client_name)?;
            let c = snap.cards.iter().find(|c| c.id == assign_cid).unwrap();
            ensure!(
                c.body == "Client 2 competing body",
                "Client {client_name} did not converge on UseMine body: {:?}",
                c.body
            );
        }
        world.hit("sync.body_title_offline_sync_converged");

        // 7. Device-local pure-remote preferences isolation (theme & daily cutoff):
        //    Changing theme or daily cutoff on a pure-remote (mobile) client must persist locally
        //    on that client (even offline and across client restarts) and NEVER mutate the
        //    connected remote host or other clients.
        let _ = world.client_call_on(
            "ui-client",
            "utilities.configure",
            json!({ "host_id": "remote-a", "theme": "nord" }),
            None,
        )?;
        let c1_handle = world.client_named("ui-client").unwrap();
        ensure!(
            c1_handle.resolve_target_host(
                "utilities.configure",
                &json!({ "theme": "dracula" }),
                None
            ) == "local"
                && c1_handle.resolve_target_host("utilities.state", &json!({}), None) == "local",
            "Pure-remote client must route utilities.state/configure locally"
        );
        let c1_cfg = world.client_call_on(
            "ui-client",
            "utilities.configure",
            json!({ "theme": "dracula" }),
            Some(&pid),
        )?;
        ensure!(
            c1_cfg["preferences"]["theme"].as_str() == Some("dracula"),
            "ui-client local utilities.configure mismatch: {c1_cfg}"
        );
        ensure!(
            world
                .client_call_on(
                    "ui-client",
                    "utilities.configure",
                    json!({ "theme": "not-a-real-theme" }),
                    Some(&pid),
                )
                .is_err(),
            "Pure-remote utilities.configure must reject unknown theme"
        );

        // Partition `ui-client-2` from `remote-a`: device-local theme change must still succeed offline.
        world.partition("ui-client-2", "remote-a");
        world.advance(Duration::from_millis(120))?;
        let c2_cfg = world.client_call_on(
            "ui-client-2",
            "utilities.configure",
            json!({ "theme": "tokyo-night" }),
            Some(&pid),
        )?;
        ensure!(
            c2_cfg["preferences"]["theme"].as_str() == Some("tokyo-night"),
            "Offline pure-remote client theme change failed: {c2_cfg}"
        );
        world.repair("ui-client-2", "remote-a");
        world.quiesce_natural(20_000)?;

        // Connected host must remain untouched ("nord").
        let remote_prefs_after_mobile = world.client_call_on(
            "ui-client",
            "utilities.state",
            json!({ "host_id": "remote-a" }),
            None,
        )?;
        ensure!(
            remote_prefs_after_mobile["preferences"]["theme"].as_str() == Some("nord"),
            "Mobile utilities.configure leaked onto remote-a: {remote_prefs_after_mobile}"
        );

        // Remote host theme change must NOT overwrite either mobile client's theme.
        let _ = world.client_call_on(
            "ui-client",
            "utilities.configure",
            json!({ "host_id": "remote-a", "theme": "gruvbox" }),
            None,
        )?;
        world.advance(Duration::from_millis(250))?;
        let c1_local_state = world
            .client_named("ui-client")
            .unwrap()
            .call_local("utilities.state", json!({}))?;
        let c2_local_state = world
            .client_named("ui-client-2")
            .unwrap()
            .call_local("utilities.state", json!({}))?;
        ensure!(
            c1_local_state["preferences"]["theme"].as_str() == Some("dracula"),
            "remote-a theme change overwrote ui-client preferences: {c1_local_state}"
        );
        ensure!(
            c2_local_state["preferences"]["theme"].as_str() == Some("tokyo-night"),
            "remote-a or ui-client overwrote ui-client-2 preferences: {c2_local_state}"
        );

        // Restart `ui-client` and confirm device-local preferences survive restart from `preferences.json`.
        world.crash_client_named("ui-client")?;
        world.advance(Duration::from_millis(120))?;
        world.bounce_client_named("ui-client")?;
        world.quiesce_natural(20_000)?;
        let c1_after_restart = world
            .client_named("ui-client")
            .unwrap()
            .call_local("utilities.state", json!({}))?;
        ensure!(
            c1_after_restart["preferences"]["theme"].as_str() == Some("dracula"),
            "ui-client device-local preferences lost across restart: {c1_after_restart}"
        );
        let remote_prefs_final = world.client_call_on(
            "ui-client",
            "utilities.state",
            json!({ "host_id": "remote-a" }),
            None,
        )?;
        ensure!(
            remote_prefs_final["preferences"]["theme"].as_str() == Some("gruvbox"),
            "remote-a theme unexpectedly changed after ui-client restart: {remote_prefs_final}"
        );
        world.hit("multi_client.device_local_preferences_isolated");

        // 7b. Mobile pure-remote `last_project` persistence (unqualified + qualified),
        //     host & peer isolation, crash/restart durability, and selection/PendingRemoteRestore.
        let dir2 = world.project_dir("multi-client-second")?;
        let proj2 = world.client_call_on(
            "ui-client",
            "project.create",
            json!({ "host_id": "remote-a", "name": "Second Shared Project", "directory": dir2 }),
            None,
        )?;
        let pid2 = proj2["id"].as_str().unwrap().to_owned();
        world.wait_until(15_000, |w| {
            let s1 = w.client_merged_snapshot_on("ui-client")?;
            Ok(s1.projects.iter().any(|p| p.id == pid2))
        })?;

        let remote_last_before = world.client_call_on(
            "ui-client",
            "utilities.state",
            json!({ "host_id": "remote-a" }),
            None,
        )?;
        let c1_saved_unqual = world.client_call_on(
            "ui-client",
            "utilities.configure",
            json!({ "last_project": pid2 }),
            Some(&pid2),
        )?;
        ensure!(
            c1_saved_unqual["preferences"]["last_project"].as_str() == Some(pid2.as_str()),
            "ui-client failed to persist unqualified last_project: {c1_saved_unqual}"
        );
        let qualified_pid = canban_types::qualify_host_id("remote-a", &pid);
        let c2_saved_qual = world.client_call_on(
            "ui-client-2",
            "utilities.configure",
            json!({ "last_project": qualified_pid }),
            Some(&pid),
        )?;
        ensure!(
            c2_saved_qual["preferences"]["last_project"].as_str() == Some(qualified_pid.as_str()),
            "ui-client-2 failed to persist qualified last_project: {c2_saved_qual}"
        );

        // Verify host and peer isolation.
        let remote_last_after = world.client_call_on(
            "ui-client",
            "utilities.state",
            json!({ "host_id": "remote-a" }),
            None,
        )?;
        ensure!(
            remote_last_after["preferences"]["last_project"]
                == remote_last_before["preferences"]["last_project"],
            "mobile last_project leaked onto remote-a: before={remote_last_before} after={remote_last_after}"
        );
        let c1_state_check = world
            .client_named("ui-client")
            .unwrap()
            .call_local("utilities.state", json!({}))?;
        let c2_state_check = world
            .client_named("ui-client-2")
            .unwrap()
            .call_local("utilities.state", json!({}))?;
        ensure!(
            c1_state_check["preferences"]["last_project"].as_str() == Some(pid2.as_str())
                && c2_state_check["preferences"]["last_project"].as_str()
                    == Some(qualified_pid.as_str()),
            "peer last_project isolation violated: c1={c1_state_check} c2={c2_state_check}"
        );

        // Crash + bounce both pure-remote clients and verify last_project survives restart.
        world.crash_client_named("ui-client")?;
        world.crash_client_named("ui-client-2")?;
        world.advance(Duration::from_millis(120))?;
        world.bounce_client_named("ui-client")?;
        world.bounce_client_named("ui-client-2")?;
        world.quiesce_natural(20_000)?;

        let c1_restarted = world
            .client_named("ui-client")
            .unwrap()
            .call_local("utilities.state", json!({}))?;
        let c2_restarted = world
            .client_named("ui-client-2")
            .unwrap()
            .call_local("utilities.state", json!({}))?;
        let restored_saved_c1 = c1_restarted["preferences"]["last_project"]
            .as_str()
            .map(str::to_owned);
        let restored_saved_c2 = c2_restarted["preferences"]["last_project"]
            .as_str()
            .map(str::to_owned);
        ensure!(
            restored_saved_c1.as_deref() == Some(pid2.as_str()),
            "ui-client unqualified last_project lost across restart: {c1_restarted}"
        );
        ensure!(
            restored_saved_c2.as_deref() == Some(qualified_pid.as_str()),
            "ui-client-2 qualified last_project lost across restart: {c2_restarted}"
        );

        // Verify startup restore & PendingRemoteRestore against live pure-remote snapshot.
        let s1_restarted = world.client_merged_snapshot_on("ui-client")?;
        let live_hosts: Vec<_> = s1_restarted
            .client
            .host_summaries
            .values()
            .cloned()
            .collect();
        let connecting_hosts: Vec<_> = live_hosts
            .iter()
            .cloned()
            .map(|mut h| {
                h.connection = HostConnectionState::Connecting;
                h
            })
            .collect();
        let mut pending = PendingRemoteRestore::from_bootstrap_with_hosts(
            &[],
            restored_saved_c1.as_deref(),
            None,
            &connecting_hosts,
        );
        ensure!(
            pending.is_some(),
            "PendingRemoteRestore must stay armed while remote-a is Connecting"
        );
        let resolved_pid =
            PendingRemoteRestore::resolve(&mut pending, "", &s1_restarted.projects, &live_hosts);
        ensure!(
            resolved_pid.as_deref() == Some(pid2.as_str()) && pending.is_none(),
            "PendingRemoteRestore must restore saved project once remote-a connects: {resolved_pid:?}"
        );
        ensure!(
            s1_restarted.projects.first().map(|p| p.id.as_str()) != Some(pid2.as_str()),
            "expected second project {pid2} not to be projects.first() so restore is non-trivial"
        );
        ensure!(
            restore_project_selection(&s1_restarted.projects, restored_saved_c1.as_deref())
                .as_deref()
                == Some(pid2.as_str()),
            "selection::restore must select persisted second project rather than projects.first()"
        );
        let deleted_pending = PendingRemoteRestore::from_bootstrap_with_hosts(
            &s1_restarted.projects,
            Some("deleted-mobile-proj"),
            Some(&pid),
            &live_hosts,
        );
        ensure!(
            deleted_pending.is_none(),
            "connected pure-remote host missing a deleted last_project must clear PendingRemoteRestore immediately"
        );
        world.hit("multi_client.mobile_last_project_persisted_and_isolated");

        world.heal_and_quiesce(20_000)?;
        oracle.check_quiescent_invariants(world)?;

        let s1 = world.client_merged_snapshot_on("ui-client")?;
        let s2 = world.client_merged_snapshot_on("ui-client-2")?;
        ensure!(
            s1.cards.len() == 7 && s2.cards.len() == 7,
            "Expected 7 cards across both clients, got c1={} c2={}",
            s1.cards.len(),
            s2.cards.len()
        );

        Ok(finalize_digest(world))
    })
}
