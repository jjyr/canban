//! Scenario #4 — Page data fetching & mutations at the `canban-client` / UI boundary:
//! write receipt hydration, multi-host routing, colliding raw IDs across hosts,
//! `card.list` & `timeline.list` cursor pagination + `cursor_stale` detection,
//! offline read-cache + pending comment merge, Desktop + Mobile topology parity,
//! and real `canban-ui` presenter/projection DST verification (`CommittedWrites`,
//! timeline pagination + synthetic pending events, `apply_runtime_state_to_snapshot`,
//! `apply_host_summaries`, `SnapshotIndex`/`QueueIndex`, `overview`, `quick_merge`,
//! `plan_backend_events` / `is_runtime_only_event_batch`, and draft error watch).
use crate::{
    exec::SimGitRepo,
    github::SimIssue,
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{PRIMARY_CLIENT, SimWorldConfig, run_with_world},
};
use anyhow::{Context, Result, ensure};
use canban_types::{
    ActivityBucket, ActivityDetail, ActivityKind, ActivitySegment, AgentBucketStat, AppEvent,
    Delivery, DeliveryMode, DwellBucketTotals, DwellLane, EnvWriteEntry, Event, EventDelivery,
    HostConnectionState, HumanGate, ProjectActivityTotals, Report, RuntimeState, Snapshot,
    TerminalContext,
};
use canban_ui::{
    BackendRefreshAction,
    backend::BackendEvent,
    card::quick_merge,
    index::{KnownTagsIndex, LinkLookup, SnapshotIndex, build_card_status},
    is_runtime_only_event_batch,
    overview::{
        Icon, Tone, describe_row_at, describe_standalone_terminal, describe_unread_update,
        running_agents_count_from, standalone_terminal_is_running, standalone_terminal_needs_you,
    },
    plan_backend_events,
    presenter::{
        CardTimelineState, CommittedWrites, apply_around_page, apply_host_summaries,
        apply_incremental_page, apply_older_page, apply_runtime_state_to_snapshot_at,
        apply_tail_page, confirmed_max_sequence, parse_timeline_page, submission,
    },
    projects::selection::{PendingRemoteRestore, restore as restore_project_selection},
    utilities::{
        should_apply_usage_push, should_apply_usage_response, should_apply_utilities_push,
    },
    with_ui_projection,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    time::Duration,
};

pub fn run(seed: u64) -> Result<u64> {
    // Phase A: Desktop mode (local + remote-a + remote-b).
    let mut desktop_cfg = SimWorldConfig::desktop_default(seed, "client_pages");
    desktop_cfg.framed_local_transport = true;
    let desktop_digest = run_with_world(desktop_cfg, |world| {
        let mut oracle = InvariantOracle::default();

        let dir_local = world.project_dir("local")?;
        world
            .exec_runner("local-server")
            .unwrap()
            .register_git_repo(&dir_local, SimGitRepo::default());
        let dir_a = world.project_dir("a")?;
        let dir_b = world.project_dir("b")?;
        let p_local = world.client_call(
            "project.create",
            json!({ "host_id": "local", "name": "Local Proj", "directory": dir_local }),
            None,
        )?;
        let p_a = world.client_call(
            "project.create",
            json!({ "host_id": "remote-a", "name": "Remote A Proj", "directory": dir_a }),
            None,
        )?;
        let p_b = world.client_call(
            "project.create",
            json!({ "host_id": "remote-b", "name": "Remote B Proj", "directory": dir_b }),
            None,
        )?;
        let pid_local = p_local["id"].as_str().unwrap().to_owned();
        let pid_a = p_a["id"].as_str().unwrap().to_owned();
        let pid_b = p_b["id"].as_str().unwrap().to_owned();
        let raw_pid_a = canban_types::split_qualified_host_id(&pid_a)
            .map(|(_, r)| r.to_owned())
            .unwrap_or_else(|| pid_a.clone());
        let raw_pid_b = canban_types::split_qualified_host_id(&pid_b)
            .map(|(_, r)| r.to_owned())
            .unwrap_or_else(|| pid_b.clone());
        world.advance(Duration::from_millis(200))?;

        // Track real `apply_host_summaries` (`HostSummary.reconnect_count -> connect_epoch`) across
        // initial connect, steady polling, partition (`Offline`), heal (`Connected`), and single-tick jump.
        let mut ui_host_epochs: BTreeMap<String, u64> = BTreeMap::new();
        let initial_hosts = world.client_host_summaries();
        let initial_bumped = apply_host_summaries(&[], &initial_hosts, &mut ui_host_epochs);
        ensure!(
            initial_bumped.iter().any(|h| h == "remote-a")
                && ui_host_epochs.get("remote-a").copied() == Some(1)
                && ui_host_epochs.get("local").copied().unwrap_or(0) == 0,
            "initial Connected remote-a must bump connect_epoch to 1 and leave local at 0: bumped={initial_bumped:?} epochs={ui_host_epochs:?}"
        );
        // Routine RTT/summary refresh while staying Connected at same reconnect_count must NOT bump.
        let steady_hosts = world.client_host_summaries();
        let steady_bumped =
            apply_host_summaries(&initial_hosts, &steady_hosts, &mut ui_host_epochs);
        ensure!(
            steady_bumped.is_empty() && ui_host_epochs.get("remote-a").copied() == Some(1),
            "routine host summary tick must not bump connect_epoch: bumped={steady_bumped:?} epochs={ui_host_epochs:?}"
        );
        let mut prev_hosts = steady_hosts;

        // 1. Online write receipt hydration: immediate host routing without waiting on resync.
        let c_a = world.client_call(
            "card.create",
            with_ui_projection(
                "card.create",
                json!({ "project_id": pid_a, "title": "Page Card A", "body": "initial" }),
            ),
            Some(&pid_a),
        )?;
        oracle.record_ui_write_receipt(PRIMARY_CLIENT, "card.create", "remote-a", &c_a);
        let cid_a = c_a["id"].as_str().unwrap().to_owned();
        ensure!(c_a["revision"].as_u64().unwrap_or(0) >= 1);
        let routed =
            world
                .client()
                .resolve_target_host("card.update", &json!({ "card_id": cid_a }), None);
        ensure!(routed == "remote-a", "Got routed={routed:?}");

        let c_b = world.client_call(
            "card.create",
            with_ui_projection(
                "card.create",
                json!({ "project_id": pid_b, "title": "Page Card B", "body": "initial" }),
            ),
            Some(&pid_b),
        )?;
        oracle.record_ui_write_receipt(PRIMARY_CLIENT, "card.create", "remote-b", &c_b);
        let cid_b = c_b["id"].as_str().unwrap().to_owned();
        let c_local = world.client_call(
            "card.create",
            with_ui_projection(
                "card.create",
                json!({ "project_id": pid_local, "title": "Page Card Local", "body": "initial" }),
            ),
            Some(&pid_local),
        )?;
        oracle.record_ui_write_receipt(PRIMARY_CLIENT, "card.create", "local", &c_local);
        let cid_local = c_local["id"].as_str().unwrap().to_owned();

        // 2. Colliding raw Card IDs across `remote-a` and `remote-b`:
        //    Both hosts store raw ID `"colliding-raw-card"`; multi-host qualification must keep
        //    them strictly distinct and routable!
        let shared_raw = "colliding-raw-card";
        // [B-SETUP] Seed colliding explicit raw Card ID directly on remote-a and remote-b.
        let _ = world.server_call(
            "remote-a",
            "card.create",
            json!({ "id": shared_raw, "project_id": raw_pid_a, "title": "Collision on A", "body": "host-a" }),
        )?;
        // [B-SETUP] Seed colliding explicit raw Card ID directly on remote-b.
        let _ = world.server_call(
            "remote-b",
            "card.create",
            json!({ "id": shared_raw, "project_id": raw_pid_b, "title": "Collision on B", "body": "host-b" }),
        )?;
        world.wait_until(10_000, |w| {
            let merged = w.client_merged_snapshot()?;
            let has_a = merged.cards.iter().any(|c| c.title == "Collision on A");
            let has_b = merged.cards.iter().any(|c| c.title == "Collision on B");
            Ok(has_a && has_b)
        })?;
        let (id_on_a, id_on_b) = {
            let merged = world.client_merged_snapshot()?;
            let a = merged
                .cards
                .iter()
                .find(|c| c.title == "Collision on A")
                .unwrap()
                .id
                .clone();
            let b = merged
                .cards
                .iter()
                .find(|c| c.title == "Collision on B")
                .unwrap()
                .id
                .clone();
            (a, b)
        };
        ensure!(
            id_on_a != id_on_b && (id_on_a.contains("::") || id_on_b.contains("::")),
            "Colliding raw Card IDs across remote-a and remote-b were not disambiguated: a={id_on_a:?} b={id_on_b:?}"
        );
        // Mutate the remote-a copy via client and confirm remote-b copy is untouched!
        let _ = world.client_call(
            "card.update",
            json!({ "card_id": id_on_a, "revision": 1, "title": "Collision on A (edited)" }),
            Some(&pid_a),
        )?;
        world.advance(Duration::from_millis(150))?;
        let srv_b_col = world
            .server("remote-b")
            .unwrap()
            .snapshot()?
            .cards
            .into_iter()
            .find(|c| c.id == shared_raw)
            .unwrap();
        ensure!(
            srv_b_col.title == "Collision on B",
            "Editing colliding raw ID on remote-a leaked into remote-b!"
        );
        world.hit("client_pages.colliding_raw_ids");

        // 3. `card.list` cursor pagination + `cursor_stale` detection on concurrent mutation.
        for i in 1..=3 {
            let _ = world.client_call(
                "card.create",
                json!({ "project_id": pid_a, "title": format!("Paged Card {i}"), "body": "paged" }),
                Some(&pid_a),
            )?;
        }
        world.advance(Duration::from_millis(150))?;
        let mut p = json!({ "project_id": pid_a, "stage": "backlog", "limit": 2 });
        let first_page = world.client_call("card.list", p.clone(), Some(&pid_a))?;
        ensure!(first_page["items"].as_array().unwrap().len() == 2);
        let saved_cursor = first_page["next_cursor"].clone();
        ensure!(
            !saved_cursor.is_null(),
            "Expected non-null next_cursor on page 1"
        );

        let mut paged_ids = BTreeSet::new();
        let mut cur_page = first_page;
        loop {
            for item in cur_page["items"].as_array().unwrap() {
                let id = item["id"].as_str().unwrap().to_owned();
                ensure!(
                    paged_ids.insert(id),
                    "Duplicate card ID across card.list pages"
                );
            }
            if cur_page["next_cursor"].is_null() {
                break;
            }
            p["cursor"] = cur_page["next_cursor"].clone();
            cur_page = world.client_call("card.list", p.clone(), Some(&pid_a))?;
        }
        ensure!(
            paged_ids.len() == 5,
            "Expected 5 backlog cards on remote-a across pages, got {}",
            paged_ids.len()
        );
        world.hit("client_pages.card_list_pagination");

        // Mutate a card on remote-a and verify reusing old `saved_cursor` detects `cursor_stale`.
        let rev_a_now = world
            .client_merged_snapshot()?
            .cards
            .iter()
            .find(|c| c.id == cid_a)
            .unwrap()
            .revision;
        let _ = world.client_call(
            "card.update",
            json!({ "card_id": cid_a, "revision": rev_a_now, "title": "Page Card A Mutated" }),
            Some(&pid_a),
        )?;
        let stale_err = world.client_call(
            "card.list",
            json!({ "project_id": pid_a, "stage": "backlog", "limit": 2, "cursor": saved_cursor }),
            Some(&pid_a),
        );
        ensure!(
            stale_err
                .as_ref()
                .is_err_and(|e| e.to_string().contains("cursor_stale")),
            "Expected cursor_stale error after mutation, got {stale_err:?}"
        );
        world.hit("client_pages.card_list_cursor_stale");

        // 4. `timeline.list` forward cursor pagination (`after_sequence` + `next_cursor`) +
        //    offline read-cache merged with pending comments!
        for i in 1..=4 {
            let _ = world.client_call(
                "comment.add",
                json!({ "card_id": cid_a, "body": format!("online-comment-{i}") }),
                Some(&pid_a),
            )?;
        }
        world.advance(Duration::from_millis(150))?;

        let mut seen_seq = 0u64;
        let mut collected_comments = Vec::new();
        loop {
            let page = world.client_call(
                "timeline.list",
                json!({
                    "card_id": cid_a,
                    "after_sequence": seen_seq,
                    "limit": 2,
                    "view": "full",
                }),
                Some(&pid_a),
            )?;
            let evs = page["events"].as_array().unwrap();
            for e in evs {
                let seq = e["sequence"].as_u64().unwrap_or(0);
                ensure!(
                    seq > seen_seq,
                    "timeline.list sequence not strictly increasing"
                );
                seen_seq = seq;
                if e["kind"] == "comment.created"
                    && let Some(body) = e["body"]
                        .as_str()
                        .or_else(|| e["summary"].as_str())
                        .or_else(|| e["data"]["body"].as_str())
                {
                    collected_comments.push(body.to_owned());
                }
            }
            if page["next_cursor"].is_null() {
                break;
            }
        }
        ensure!(
            collected_comments
                == vec![
                    "online-comment-1",
                    "online-comment-2",
                    "online-comment-3",
                    "online-comment-4"
                ],
            "timeline.list cursor pagination mismatch: {collected_comments:?}"
        );
        world.hit("client_pages.timeline_pagination");

        // Warm tail cache online before partition.
        let _ = world.client_call(
            "timeline.list",
            json!({ "card_id": cid_a, "tail": true, "limit": 200, "view": "full" }),
            Some(&pid_a),
        )?;

        world.partition("ui-client", "remote-a");
        world.advance(Duration::from_millis(100))?;

        let _ = world.client_call(
            "comment.add",
            json!({ "card_id": cid_a, "body": "offline-pending-comment" }),
            Some(&pid_a),
        )?;
        let tl_offline = world.client_call(
            "timeline.list",
            with_ui_projection(
                "timeline.list",
                json!({ "card_id": cid_a, "tail": true, "limit": 200 }),
            ),
            Some(&pid_a),
        )?;
        let offline_events = tl_offline["events"].as_array().unwrap();
        let mut seen_ids = BTreeSet::new();
        for ev in offline_events {
            let eid = ev["id"].as_str().unwrap_or("");
            ensure!(seen_ids.insert(eid.to_owned()), "Duplicate event ID {eid}");
        }
        ensure!(
            offline_events.iter().any(|e| {
                e["body"] == "online-comment-1" || e["data"]["body"] == "online-comment-1"
            }) && offline_events.iter().any(|e| {
                e["body"] == "offline-pending-comment"
                    || e["data"]["body"] == "offline-pending-comment"
            }),
            "Offline timeline.list must merge cached committed + pending comments"
        );
        world.hit("client_pages.offline_timeline_merge");

        // Real UI presenter check: pending synthetic events (`data.pending == true`,
        // `sequence == u64::MAX`) from offline `timeline.list` MUST NOT advance `highwater`!
        let offline_page = parse_timeline_page(&tl_offline);
        let mut offline_tl_writes = CommittedWrites::default();
        let mut offline_tl_state = CardTimelineState::default();
        let confirmed_before_heal = confirmed_max_sequence(&offline_page.events);
        ensure!(
            confirmed_before_heal > 0 && confirmed_before_heal < u64::MAX,
            "confirmed_max_sequence must ignore pending synthetic u64::MAX events: {confirmed_before_heal}"
        );
        ensure!(
            offline_page
                .events
                .iter()
                .any(|e| e.data["pending"] == true && e.sequence == u64::MAX),
            "expected synthetic pending event with sequence=u64::MAX in real offline timeline.list"
        );
        apply_tail_page(
            &mut offline_tl_state,
            offline_page.events,
            offline_page.highwater,
            offline_page.has_more_before,
            offline_page.oldest_sequence,
            &mut offline_tl_writes,
            &cid_a,
        );
        ensure!(
            offline_tl_state.highwater == confirmed_before_heal
                && offline_tl_state.highwater < u64::MAX,
            "apply_tail_page must not advance highwater to u64::MAX on pending synthetic event: highwater={} confirmed={confirmed_before_heal}",
            offline_tl_state.highwater
        );

        // Wait until client marks `remote-a` Offline, and confirm `apply_host_summaries` does NOT bump epoch.
        let _ = world.wait_until(8_000, |w| {
            Ok(w.client_host_summaries()
                .iter()
                .any(|h| h.id == "remote-a" && !h.connection.is_connected()))
        });
        let offline_hosts = world.client_host_summaries();
        let offline_bumped = apply_host_summaries(&prev_hosts, &offline_hosts, &mut ui_host_epochs);
        ensure!(
            !offline_bumped.iter().any(|h| h == "remote-a")
                && ui_host_epochs.get("remote-a").copied() == Some(1),
            "going Offline must not bump connect_epoch: bumped={offline_bumped:?} epochs={ui_host_epochs:?}"
        );
        prev_hosts = offline_hosts;

        // Local & remote-b remain operational while remote-a is partitioned.
        let local_rev = world
            .client_merged_snapshot()?
            .cards
            .iter()
            .find(|c| c.id == cid_local)
            .unwrap()
            .revision;
        let moved_local = world.client_call(
            "card.move",
            with_ui_projection(
                "card.move",
                json!({ "card_id": cid_local, "revision": local_rev, "stage": "review" }),
            ),
            Some(&pid_local),
        )?;
        oracle.record_ui_write_receipt(PRIMARY_CLIENT, "card.move", "local", &moved_local);
        let b_rev = world
            .client_merged_snapshot()?
            .cards
            .iter()
            .find(|c| c.id == cid_b)
            .unwrap()
            .revision;
        let upd_b = world.client_call(
            "card.update",
            with_ui_projection(
                "card.update",
                json!({ "card_id": cid_b, "revision": b_rev, "title": "Page Card B Updated" }),
            ),
            Some(&pid_b),
        )?;
        oracle.record_ui_write_receipt(PRIMARY_CLIENT, "card.update", "remote-b", &upd_b);

        oracle.check_step_invariants(world)?;
        world.heal_and_quiesce(20_000)?;
        oracle.check_quiescent_invariants(world)?;

        // Reconnect after partition must bump `remote-a` connect_epoch 1 -> 2, and a single-tick
        // `reconnect_count` jump while staying Connected must bump 2 -> 3 (`local` stays 0).
        let reconnected_hosts = world.client_host_summaries();
        let reconn_bumped =
            apply_host_summaries(&prev_hosts, &reconnected_hosts, &mut ui_host_epochs);
        ensure!(
            reconn_bumped.iter().any(|h| h == "remote-a")
                && ui_host_epochs.get("remote-a").copied() == Some(2),
            "reconnecting remote-a must bump connect_epoch 1 -> 2: bumped={reconn_bumped:?} epochs={ui_host_epochs:?}"
        );
        let mut single_tick_hosts = reconnected_hosts.clone();
        if let Some(ra) = single_tick_hosts.iter_mut().find(|h| h.id == "remote-a") {
            ra.reconnect_count = ra.reconnect_count.saturating_add(1);
        }
        let jump_bumped =
            apply_host_summaries(&reconnected_hosts, &single_tick_hosts, &mut ui_host_epochs);
        ensure!(
            jump_bumped == vec!["remote-a".to_owned()]
                && ui_host_epochs.get("remote-a").copied() == Some(3)
                && ui_host_epochs.get("local").copied().unwrap_or(0) == 0,
            "single-tick reconnect_count jump must bump remote-a 2 -> 3 and keep local at 0: bumped={jump_bumped:?} epochs={ui_host_epochs:?}"
        );

        // Incremental refresh after heal advances `offline_tl_state.highwater` and reconciles the
        // offline comment onto its real finite server sequence.
        let tl_inc_after_heal = world.client_call(
            "timeline.list",
            with_ui_projection(
                "timeline.list",
                json!({ "card_id": cid_a, "after_sequence": offline_tl_state.highwater, "limit": 50 }),
            ),
            Some(&pid_a),
        )?;
        let inc_heal_page = parse_timeline_page(&tl_inc_after_heal);
        apply_incremental_page(
            &mut offline_tl_state,
            inc_heal_page.events,
            inc_heal_page.highwater,
            &mut offline_tl_writes,
            &cid_a,
        );
        ensure!(
            offline_tl_state.highwater > confirmed_before_heal
                && offline_tl_state.highwater < u64::MAX,
            "post-heal incremental page must advance highwater finitely: before={confirmed_before_heal} after={}",
            offline_tl_state.highwater
        );
        let settled_offline = offline_tl_state
            .events
            .iter()
            .filter(|e| e.kind == "comment.created" && e.message == "offline-pending-comment")
            .collect::<Vec<_>>();
        ensure!(
            settled_offline.len() == 1 && settled_offline[0].sequence < u64::MAX,
            "reconciled offline comment must appear once with finite sequence: {settled_offline:?}"
        );

        let tl_after = world.client_call(
            "timeline.list",
            json!({ "card_id": cid_a, "tail": true, "limit": 200, "view": "full" }),
            Some(&pid_a),
        )?;
        let comment_msgs: Vec<&str> = tl_after["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "comment.created")
            .filter_map(|e| {
                e["body"]
                    .as_str()
                    .or_else(|| e["summary"].as_str())
                    .or_else(|| e["data"]["body"].as_str())
            })
            .collect();
        ensure!(
            comment_msgs
                == vec![
                    "online-comment-1",
                    "online-comment-2",
                    "online-comment-3",
                    "online-comment-4",
                    "offline-pending-comment"
                ],
            "Post-heal timeline.list comments mismatch: {comment_msgs:?}"
        );

        let merged = world.client_merged_snapshot()?;
        ensure!(merged.projects.len() == 3);
        ensure!(merged.cards.len() == 8);
        let _rt = world.client_merged_runtime()?;

        // =========================================================================
        // 5. Real UI Presenter Timeline Pagination, Optimistic Comment Overlay,
        //    In-Place `comment.updated` / `comment.deleted` Folding, `older` & `around`.
        // =========================================================================
        let tail_raw = world.client_call(
            "timeline.list",
            with_ui_projection(
                "timeline.list",
                json!({ "card_id": cid_a, "tail": true, "limit": 3 }),
            ),
            Some(&pid_a),
        )?;
        let tail_parsed = parse_timeline_page(&tail_raw);
        let mut tl_writes = CommittedWrites::default();
        let mut tl_state = CardTimelineState::default();
        apply_tail_page(
            &mut tl_state,
            tail_parsed.events,
            tail_parsed.highwater,
            tail_parsed.has_more_before,
            tail_parsed.oldest_sequence,
            &mut tl_writes,
            &cid_a,
        );
        ensure!(
            tl_state.initialized
                && tl_state.has_more_before
                && tl_state.oldest_seq.is_some()
                && tl_state.events.len() == 3,
            "tail page state mismatch: init={} has_more={} oldest={:?} len={}",
            tl_state.initialized,
            tl_state.has_more_before,
            tl_state.oldest_seq,
            tl_state.events.len()
        );
        let tail_comment_ids: Vec<String> = tl_state
            .events
            .iter()
            .filter(|e| e.kind == "comment.created")
            .map(|e| e.id.clone())
            .collect();
        ensure!(
            tail_comment_ids.len() >= 2,
            "expected at least 2 comments in 3-item tail page, got {tail_comment_ids:?}"
        );
        let edit_comment_id = tail_comment_ids[0].clone();
        let delete_comment_id = tail_comment_ids[1].clone();

        // Optimistic `comment.add` overlays immediately before incremental refresh arrives.
        let opt_reply = world.client_call(
            "comment.add",
            with_ui_projection(
                "comment.add",
                json!({ "card_id": cid_a, "body": "optimistic-tail-comment", "mentions": [] }),
            ),
            Some(&pid_a),
        )?;
        oracle.record_ui_write_receipt(PRIMARY_CLIENT, "comment.add", "remote-a", &opt_reply);
        let opt_comment_id = opt_reply["id"].as_str().unwrap().to_owned();
        tl_writes.record("comment.add", &opt_reply, "remote-a");
        let stale_rev_before_comment = world
            .client_merged_snapshot()?
            .cards
            .iter()
            .find(|c| c.id == cid_a)
            .unwrap()
            .revision
            .saturating_sub(1);
        let mut stale_comment_snap = world.client_merged_snapshot()?;
        if let Some(c) = stale_comment_snap.cards.iter_mut().find(|c| c.id == cid_a) {
            c.revision = stale_rev_before_comment;
        }
        tl_writes.reconcile(&mut stale_comment_snap);
        if let Some(expected_card_rev) = opt_reply["card_revision"].as_u64() {
            let projected_rev = stale_comment_snap
                .cards
                .iter()
                .find(|c| c.id == cid_a)
                .unwrap()
                .revision;
            ensure!(
                projected_rev >= expected_card_rev,
                "comment.add receipt card_revision={expected_card_rev} failed to advance stale card rev={projected_rev}"
            );
        }
        tl_writes.overlay_card_events(&cid_a, &mut tl_state.events);
        ensure!(
            tl_state
                .events
                .iter()
                .any(|e| e.id == opt_comment_id && e.message == "optimistic-tail-comment"),
            "optimistic comment.add did not overlay onto CardTimelineState"
        );

        // Real `comment.update` & `comment.delete` on earlier tail comments.
        let updated_c = world.client_call(
            "comment.update",
            with_ui_projection(
                "comment.update",
                json!({
                    "card_id": cid_a,
                    "comment_id": edit_comment_id,
                    "body": "Edited tail body",
                    "mentions": [],
                }),
            ),
            Some(&pid_a),
        )?;
        ensure!(updated_c["body"] == json!("Edited tail body"));
        oracle.record_ui_write_receipt(PRIMARY_CLIENT, "comment.update", "remote-a", &updated_c);
        tl_writes.record("comment.update", &updated_c, "remote-a");
        let mut optimistic_events = tl_state.events.clone();
        tl_writes.overlay_card_events(&cid_a, &mut optimistic_events);
        ensure!(
            optimistic_events
                .iter()
                .find(|e| e.id == edit_comment_id)
                .is_some_and(|e| e.message == "Edited tail body" && e.data["revision"] == json!(2)),
            "optimistic comment.update overlay mismatch"
        );

        let deleted_c = world.client_call(
            "comment.delete",
            json!({ "card_id": cid_a, "comment_id": delete_comment_id }),
            Some(&pid_a),
        )?;
        oracle.record_ui_write_receipt(PRIMARY_CLIENT, "comment.delete", "remote-a", &deleted_c);
        tl_writes.record("comment.delete", &deleted_c, "remote-a");
        tl_writes.overlay_card_events(&cid_a, &mut optimistic_events);
        ensure!(
            optimistic_events
                .iter()
                .find(|e| e.id == delete_comment_id)
                .is_some_and(|e| e.kind == "comment.deleted"),
            "optimistic comment.delete tombstone overlay mismatch"
        );

        // Incremental refresh folds `comment.updated` & `comment.deleted` in place and reconciles.
        let inc_raw = world.client_call(
            "timeline.list",
            with_ui_projection(
                "timeline.list",
                json!({ "card_id": cid_a, "after_sequence": tl_state.highwater, "limit": 50 }),
            ),
            Some(&pid_a),
        )?;
        let inc_parsed = parse_timeline_page(&inc_raw);
        let prev_hw = tl_state.highwater;
        apply_incremental_page(
            &mut tl_state,
            inc_parsed.events,
            inc_parsed.highwater,
            &mut tl_writes,
            &cid_a,
        );
        ensure!(
            tl_state.highwater > prev_hw,
            "incremental timeline refresh must advance highwater: prev={prev_hw} now={}",
            tl_state.highwater
        );
        ensure!(
            tl_state
                .events
                .iter()
                .find(|e| e.id == edit_comment_id)
                .is_some_and(|e| e.message == "Edited tail body"),
            "apply_incremental_page failed to fold comment.updated in place"
        );
        ensure!(
            tl_state
                .events
                .iter()
                .find(|e| e.id == delete_comment_id)
                .is_some_and(|e| e.kind == "comment.deleted"),
            "apply_incremental_page failed to fold comment.deleted in place"
        );
        ensure!(
            tl_writes.pending_comment_count() == 0
                && tl_writes.pending_deleted_comment_count() == 0,
            "comment receipts did not drain after authoritative incremental page: comments={} deleted={}",
            tl_writes.pending_comment_count(),
            tl_writes.pending_deleted_comment_count()
        );

        // Load older activity prepends earlier sequences and clears `has_more_before`.
        let oldest_before = tl_state.oldest_seq.unwrap();
        let older_raw = world.client_call(
            "timeline.list",
            with_ui_projection(
                "timeline.list",
                json!({ "card_id": cid_a, "before_sequence": oldest_before, "limit": 50 }),
            ),
            Some(&pid_a),
        )?;
        let older_parsed = parse_timeline_page(&older_raw);
        apply_older_page(
            &mut tl_state,
            older_parsed.events,
            older_parsed.has_more_before,
            older_parsed.oldest_sequence,
            &mut tl_writes,
            &cid_a,
        );
        ensure!(
            !tl_state.has_more_before
                && tl_state.oldest_seq.is_some_and(|s| s < oldest_before)
                && tl_state
                    .events
                    .windows(2)
                    .all(|w| w[0].sequence <= w[1].sequence),
            "apply_older_page mismatch: has_more={} oldest={:?} prev_oldest={oldest_before}",
            tl_state.has_more_before,
            tl_state.oldest_seq
        );
        let mut around_state = CardTimelineState::default();
        let mid_events: Vec<Event> = tl_state.events.iter().take(3).cloned().collect();
        apply_around_page(&mut around_state, mid_events, false, &mut tl_writes, &cid_a);
        ensure!(
            around_state.events.len() == 3
                && around_state.oldest_seq == Some(around_state.events[0].sequence),
            "apply_around_page state mismatch"
        );
        world.hit("client_pages.ui_presenter_pagination_checked");

        // =========================================================================
        // 6. Real `CommittedWrites` + `with_ui_projection` Lifecycle Across Real RPCs
        //    (projection guards, resolve/reopen, hold_auto_merge, reads, review drafts,
        //     managed worktrees, card.remove, env.save scopes, terminals + hints/contexts).
        // =========================================================================
        ensure!(
            with_ui_projection("comment.update", json!({"fields": ["body"], "body": "x"}))
                .get("view")
                .is_none(),
            "explicit `fields` must not collide with injected `view: full`"
        );
        for m in [
            "config.agents.save",
            "utilities.configure",
            "utilities.awake",
            "scheduler.configure",
            "host.env.refresh",
        ] {
            ensure!(submission::config_only(m), "{m} must be config_only");
        }
        for m in [
            "card.move",
            "card.hold_auto_merge",
            "card.resolve",
            "card.reopen",
            "comment.update",
            "comment.delete",
            "notifications.read",
            "schedule.toggle",
            "terminal.create",
            "review.run_agent",
            "review.send_agent",
            "review.draft.set",
            "review.draft.clear",
            "agent.open",
            "execution.retry",
            "configuration.open",
            "worktree.create",
            "worktree.promote",
        ] {
            ensure!(submission::immediate(m), "{m} must be immediate");
        }

        let mut life_writes = CommittedWrites::default();
        let stale_before_life = world.client_merged_snapshot()?;

        // Real `card.hold_auto_merge`, `card.resolve`, `card.reopen`, `notifications.read`.
        let rev_local_now = stale_before_life
            .cards
            .iter()
            .find(|c| c.id == cid_local)
            .unwrap()
            .revision;
        let held_local = world.client_call(
            "card.hold_auto_merge",
            with_ui_projection(
                "card.hold_auto_merge",
                json!({ "card_id": cid_local, "revision": rev_local_now, "hold": true }),
            ),
            Some(&pid_local),
        )?;
        oracle.record_ui_write_receipt(
            PRIMARY_CLIENT,
            "card.hold_auto_merge",
            "local",
            &held_local,
        );
        life_writes.record("card.hold_auto_merge", &held_local, "local");
        let mut stale_held = stale_before_life.clone();
        life_writes.reconcile(&mut stale_held);
        ensure!(
            stale_held
                .cards
                .iter()
                .find(|c| c.id == cid_local)
                .is_some_and(|c| c.hold_auto_merge && c.revision > rev_local_now),
            "card.hold_auto_merge receipt did not overlay immediately on stale snapshot"
        );

        let rev_after_hold = held_local["revision"].as_u64().unwrap();
        let resolved_local = world.client_call(
            "card.resolve",
            with_ui_projection(
                "card.resolve",
                json!({ "card_id": cid_local, "revision": rev_after_hold, "reason": "verified" }),
            ),
            Some(&pid_local),
        )?;
        oracle.record_ui_write_receipt(PRIMARY_CLIENT, "card.resolve", "local", &resolved_local);
        life_writes.record("card.resolve", &resolved_local, "local");
        let mut stale_res = stale_before_life.clone();
        life_writes.overlay(&mut stale_res);
        ensure!(
            stale_res
                .cards
                .iter()
                .find(|c| c.id == cid_local)
                .is_some_and(|c| c.resolved()),
            "card.resolve receipt did not overlay immediately"
        );

        let rev_after_res = resolved_local["revision"].as_u64().unwrap();
        let reopened_local = world.client_call(
            "card.reopen",
            with_ui_projection(
                "card.reopen",
                json!({ "card_id": cid_local, "revision": rev_after_res }),
            ),
            Some(&pid_local),
        )?;
        oracle.record_ui_write_receipt(PRIMARY_CLIENT, "card.reopen", "local", &reopened_local);
        life_writes.record("card.reopen", &reopened_local, "local");
        let mut stale_reopen = stale_res.clone();
        life_writes.overlay(&mut stale_reopen);
        ensure!(
            stale_reopen
                .cards
                .iter()
                .find(|c| c.id == cid_local)
                .is_some_and(|c| !c.resolved() && c.revision > rev_after_res),
            "card.reopen receipt did not overlay immediately"
        );

        // Real `notifications.read` receipt overlay & reconcile.
        let read_rcpt = world.client_call(
            "notifications.read",
            json!({ "card_id": cid_a, "sequence": tl_state.highwater }),
            Some(&pid_a),
        )?;
        oracle.record_ui_write_receipt(
            PRIMARY_CLIENT,
            "notifications.read",
            "remote-a",
            &read_rcpt,
        );
        life_writes.record("notifications.read", &read_rcpt, "remote-a");
        let mut stale_read = stale_before_life.clone();
        life_writes.overlay(&mut stale_read);
        ensure!(
            stale_read
                .card_reads
                .iter()
                .any(|r| r.card_id == cid_a && r.sequence >= tl_state.highwater),
            "notifications.read receipt failed to overlay on stale snapshot"
        );

        // Real `review.draft.set` -> overlay -> `review.draft.clear` -> overlay hides draft.
        let draft_set = world.client_call(
            "review.draft.set",
            json!({
                "card_id": cid_local,
                "summary": "Check lock order",
                "verdict": "comment",
                "comments": [],
            }),
            Some(&pid_local),
        )?;
        oracle.record_ui_write_receipt(PRIMARY_CLIENT, "review.draft.set", "local", &draft_set);
        life_writes.record("review.draft.set", &draft_set, "local");
        let mut stale_draft = stale_before_life.clone();
        life_writes.reconcile(&mut stale_draft);
        ensure!(
            stale_draft
                .review_drafts
                .iter()
                .any(|d| d.card_id == cid_local && d.summary == "Check lock order"),
            "review.draft.set receipt failed to overlay"
        );
        let draft_clear = world.client_call(
            "review.draft.clear",
            json!({ "card_id": cid_local }),
            Some(&pid_local),
        )?;
        oracle.record_ui_write_receipt(PRIMARY_CLIENT, "review.draft.clear", "local", &draft_clear);
        life_writes.record("review.draft.clear", &draft_clear, "local");
        life_writes.overlay(&mut stale_draft);
        ensure!(
            stale_draft
                .review_drafts
                .iter()
                .all(|d| d.card_id != cid_local),
            "review.draft.clear failed to hide overlaid draft"
        );

        // Real `worktree.create` -> overlay -> `worktree.promote` -> removes worktree & adds Card!
        let wt_created = world.client_call(
            "worktree.create",
            json!({
                "project_id": pid_local,
                "branch": "feat/ui-dst-wt",
                "launch": "none",
            }),
            Some(&pid_local),
        )?;
        oracle.record_ui_write_receipt(PRIMARY_CLIENT, "worktree.create", "local", &wt_created);
        let wt_id = wt_created["worktree"]["id"].as_str().unwrap().to_owned();
        life_writes.record("worktree.create", &wt_created, "local");
        let mut stale_wt = stale_before_life.clone();
        life_writes.reconcile(&mut stale_wt);
        ensure!(
            stale_wt.worktrees.iter().any(|w| w.id == wt_id),
            "worktree.create receipt failed to overlay ManagedWorktree"
        );
        let wt_promoted = world.client_call(
            "worktree.promote",
            json!({
                "worktree_id": wt_id,
                "title": "Promoted Worktree Card",
                "body": "Investigate #perf and [#lru-cache](tag:lru-cache) bottlenecks",
            }),
            Some(&pid_local),
        )?;
        oracle.record_ui_write_receipt(PRIMARY_CLIENT, "worktree.promote", "local", &wt_promoted);
        let cid_wt = wt_promoted["id"].as_str().unwrap().to_owned();
        life_writes.record("worktree.promote", &wt_promoted, "local");
        life_writes.overlay(&mut stale_wt);
        ensure!(
            stale_wt.worktrees.iter().all(|w| w.id != wt_id)
                && stale_wt.cards.iter().any(|c| c.id == cid_wt),
            "worktree.promote must replace ManagedWorktree with promoted Card"
        );

        // Real `card.create` + `card.remove` must NOT resurrect removed Card from create receipt!
        let temp_created = world.client_call(
            "card.create",
            with_ui_projection(
                "card.create",
                json!({ "project_id": pid_local, "title": "Ephemeral Card" }),
            ),
            Some(&pid_local),
        )?;
        let temp_cid = temp_created["id"].as_str().unwrap().to_owned();
        let temp_rev = temp_created["revision"].as_u64().unwrap();
        oracle.record_ui_write_receipt(PRIMARY_CLIENT, "card.create", "local", &temp_created);
        life_writes.record("card.create", &temp_created, "local");
        let temp_removed = world.client_call(
            "card.remove",
            json!({ "card_id": temp_cid, "revision": temp_rev }),
            Some(&pid_local),
        )?;
        oracle.record_ui_write_receipt(PRIMARY_CLIENT, "card.remove", "local", &temp_removed);
        life_writes.record("card.remove", &temp_removed, "local");
        let mut stale_removed = Snapshot::default();
        life_writes.reconcile(&mut stale_removed);
        ensure!(
            stale_removed.cards.iter().all(|c| c.id != temp_cid),
            "card.remove must evict create receipt and never resurrect removed Card"
        );

        // Real `env.save` (global + remote agent scope + project scope, then clear remote agent scope).
        let plain_entries = BTreeMap::from([(
            "UI_DST_KEY".to_owned(),
            EnvWriteEntry::Plain { value: "v1".into() },
        )]);
        let env_global = world.client_call(
            "env.save",
            json!({ "scope": "global", "entries": plain_entries }),
            None,
        )?;
        oracle.record_ui_write_receipt(PRIMARY_CLIENT, "env.save", "local", &env_global);
        life_writes.record("env.save", &env_global, "local");
        let env_agent = world.client_call(
            "env.save",
            json!({
                "host_id": "remote-a",
                "scope": "agent",
                "target_id": "codex",
                "entries": plain_entries,
            }),
            None,
        )?;
        oracle.record_ui_write_receipt(PRIMARY_CLIENT, "env.save", "remote-a", &env_agent);
        life_writes.record("env.save", &env_agent, "remote-a");
        let env_proj = world.client_call(
            "env.save",
            json!({
                "scope": "project",
                "target_id": pid_a,
                "entries": plain_entries,
            }),
            Some(&pid_a),
        )?;
        oracle.record_ui_write_receipt(PRIMARY_CLIENT, "env.save", "remote-a", &env_proj);
        life_writes.record("env.save", &env_proj, "remote-a");
        let mut stale_env = Snapshot::default();
        life_writes.overlay(&mut stale_env);
        ensure!(
            stale_env.global_env.contains_key("UI_DST_KEY")
                && stale_env
                    .agent_env("remote-a", "codex")
                    .contains_key("UI_DST_KEY")
                && stale_env.project_env(&pid_a).contains_key("UI_DST_KEY"),
            "env.save receipts did not overlay global/agent/project scopes"
        );
        // Clear remote agent scope with empty map and verify immediate removal + clean reconcile.
        let env_agent_clear = world.client_call(
            "env.save",
            json!({
                "host_id": "remote-a",
                "scope": "agent",
                "target_id": "codex",
                "entries": BTreeMap::<String, EnvWriteEntry>::new(),
            }),
            None,
        )?;
        oracle.record_ui_write_receipt(PRIMARY_CLIENT, "env.save", "remote-a", &env_agent_clear);
        life_writes.record("env.save", &env_agent_clear, "remote-a");
        life_writes.overlay(&mut stale_env);
        ensure!(
            !stale_env.scoped_env.contains_key("agent:remote-a:codex"),
            "clearing empty remote agent env scope must remove key immediately"
        );

        // Real `terminal.create` + `record_terminal_hint` + `reconcile_runtime` + `last_terminal_contexts`
        // + `terminal.end` drain.
        let term_rcpt = world.client_call(
            "terminal.create",
            json!({ "project_id": pid_local, "name": "UI DST Shell", "cwd": dir_local }),
            Some(&pid_local),
        )?;
        oracle.record_ui_write_receipt(PRIMARY_CLIENT, "terminal.create", "local", &term_rcpt);
        let term_id = term_rcpt["id"].as_str().unwrap().to_owned();
        let mut term_writes = CommittedWrites::default();
        // Also seed a durable card receipt so we verify `reconcile_runtime` never evicts it!
        term_writes.record("card.reopen", &reopened_local, "local");
        term_writes.record("terminal.create", &term_rcpt, "local");
        let mut rt_probe = Snapshot::default();
        term_writes.reconcile_runtime(&mut rt_probe);
        ensure!(
            rt_probe.terminals.iter().any(|t| t.id == term_id)
                && term_writes.pending_card_count() == 1,
            "reconcile_runtime must overlay terminal while preserving durable card receipts"
        );
        // Wait until real terminal binds to Herdr and gets observed with real cwd.
        world.wait_until(10_000, |w| {
            let s = w.client_merged_snapshot()?;
            Ok(s.terminals.iter().any(|t| {
                t.id == term_id
                    && t.runtime
                        .as_ref()
                        .is_some_and(|r| r.core_id.is_some() && r.terminal.is_some())
            }) && s
                .terminal_contexts
                .iter()
                .any(|c| c.terminal_id == term_id && c.cwd.is_some()))
        })?;
        let live_term_snap = world.client_merged_snapshot()?;
        let live_term_entry = live_term_snap
            .terminals
            .iter()
            .find(|t| t.id == term_id)
            .unwrap()
            .clone();
        let live_rt = live_term_entry.runtime.as_ref().unwrap();
        let hint = TerminalContext {
            terminal_id: term_id.clone(),
            core_id: live_rt.core_id.clone().unwrap(),
            terminal: live_rt.terminal.clone().unwrap(),
            cwd: Some(dir_local.clone()),
            directory_root: Some(dir_local.clone()),
            project_id: Some(pid_local.clone()),
            ..Default::default()
        };
        let mut hint_writes = CommittedWrites::default();
        hint_writes.record_terminal_hint(hint.clone());
        let mut unknown_cwd_snap = live_term_snap.clone();
        for ctx in &mut unknown_cwd_snap.terminal_contexts {
            if ctx.terminal_id == term_id {
                ctx.cwd = None;
                ctx.directory_root = None;
                ctx.project_id = None;
            }
        }
        hint_writes.reconcile(&mut unknown_cwd_snap);
        ensure!(
            unknown_cwd_snap
                .terminal_contexts
                .iter()
                .any(|c| c.terminal_id == term_id && c.cwd.as_deref() == Some(dir_local.as_str()))
                && hint_writes.pending_terminal_hint_count() == 1,
            "terminal placement hint must survive cwd: None until observed"
        );
        // Real observed snapshot clears the placement hint and populates `last_terminal_contexts`.
        let mut obs_snap = live_term_snap.clone();
        hint_writes.reconcile(&mut obs_snap);
        ensure!(
            hint_writes.pending_terminal_hint_count() == 0
                && hint_writes.last_terminal_context_count() >= 1,
            "observed cwd must clear hint and retain last_terminal_context"
        );
        // Transient drop of cwd/context on a still-running terminal retains last observed context!
        let mut transient_snap = live_term_snap.clone();
        transient_snap
            .terminal_contexts
            .retain(|c| c.terminal_id != term_id);
        hint_writes.reconcile(&mut transient_snap);
        ensure!(
            transient_snap
                .terminal_contexts
                .iter()
                .any(|c| c.terminal_id == term_id && c.cwd.is_some()),
            "live terminal must retain last observed context across transient context omission"
        );
        // Ending the real terminal clears retained context cleanly once finished!
        let _ = world.client_call(
            "terminal.end",
            json!({ "terminal_id": term_id }),
            Some(&pid_local),
        )?;
        world.wait_until(10_000, |w| {
            let s = w.client_merged_snapshot()?;
            Ok(s.terminals.iter().any(|t| {
                t.id == term_id && t.runtime.as_ref().is_some_and(|r| r.state == "finished")
            }))
        })?;
        let mut finished_snap = world.client_merged_snapshot()?;
        finished_snap
            .terminal_contexts
            .retain(|c| c.terminal_id != term_id);
        hint_writes.reconcile(&mut finished_snap);
        ensure!(
            finished_snap
                .terminal_contexts
                .iter()
                .all(|c| c.terminal_id != term_id),
            "finished terminal must clear retained last_terminal_context"
        );

        world.heal_and_quiesce(20_000)?;
        let mut caught_up_life = world.client_merged_snapshot()?;
        life_writes.reconcile(&mut caught_up_life);
        ensure!(
            life_writes.pending_card_count() == 0
                && life_writes.pending_card_read_count() == 0
                && life_writes.pending_review_draft_count() == 0
                && life_writes.pending_worktree_count() == 0
                && life_writes.pending_env_update_count() == 0,
            "CommittedWrites did not drain cleanly at quiescence: cards={} reads={} drafts={} wt={} env={}",
            life_writes.pending_card_count(),
            life_writes.pending_card_read_count(),
            life_writes.pending_review_draft_count(),
            life_writes.pending_worktree_count(),
            life_writes.pending_env_update_count(),
        );

        // =========================================================================
        // 7. Real `quick_merge`, `SnapshotIndex`/`KnownTagsIndex`/`LinkLookup`/
        //    `QueueIndex` (`build_card_status`), & `apply_runtime_state_to_snapshot`.
        // =========================================================================
        let snap_for_idx = world.client_merged_snapshot()?;
        let wt_card = snap_for_idx
            .cards
            .iter()
            .find(|c| c.id == cid_wt)
            .unwrap()
            .clone();
        let local_proj = snap_for_idx
            .projects
            .iter()
            .find(|p| p.id == pid_local)
            .unwrap();
        ensure!(
            quick_merge::eligible(&wt_card, Some(local_proj))
                && quick_merge::message(&wt_card)
                    == format!("Canban #{}: {}", wt_card.number, wt_card.title),
            "promoted worktree card must be quick_merge eligible"
        );
        let no_wt_card = snap_for_idx
            .cards
            .iter()
            .find(|c| c.id == cid_local)
            .unwrap();
        ensure!(!quick_merge::eligible(no_wt_card, Some(local_proj)));
        let mut pr_mode_card = wt_card.clone();
        pr_mode_card.delivery_mode = Some(DeliveryMode::GitHubPr);
        ensure!(!quick_merge::eligible(&pr_mode_card, Some(local_proj)));
        let mut archived_card = wt_card.clone();
        archived_card.archived_at = Some(1);
        ensure!(!quick_merge::eligible(&archived_card, Some(local_proj)));
        let mut delivered_card = wt_card.clone();
        delivered_card.delivery = Some(Delivery {
            target_branch: "main".into(),
            commit: "abc123".into(),
            request_key: "req-1".into(),
            merged_at: 1,
        });
        ensure!(!quick_merge::eligible(&delivered_card, Some(local_proj)));

        // `SnapshotIndex`, `KnownTagsIndex` (`#perf` + `[#lru-cache](tag:lru-cache)`), and
        // `LinkLookup` stability across `card_summaries` update (`comment.add`).
        let idx1 = SnapshotIndex::reuse_or_build(None, &snap_for_idx);
        let known_tags = KnownTagsIndex::build(
            &idx1,
            &BTreeSet::from(["perf".to_owned(), "local-tag".to_owned()]),
        );
        let wt_tags = known_tags.tags_for_card(&cid_wt);
        ensure!(
            wt_tags.contains(&"perf".to_owned()) && wt_tags.contains(&"lru-cache".to_owned()),
            "KnownTagsIndex must extract #perf and explicit tag:lru-cache from real Card body: {wt_tags:?}"
        );
        let lookup1 = LinkLookup::build(&idx1);
        ensure!(
            lookup1.resolve_card_number(&pid_local, wt_card.number) == Some(cid_wt.as_str()),
            "LinkLookup must resolve real Card number to ID"
        );
        let c_sum = world.client_call(
            "comment.add",
            with_ui_projection(
                "comment.add",
                json!({ "card_id": cid_wt, "body": "summary bump", "mentions": [] }),
            ),
            Some(&pid_local),
        )?;
        oracle.record_ui_write_receipt(PRIMARY_CLIENT, "comment.add", "local", &c_sum);
        world.heal_and_quiesce(15_000)?;
        let snap_after_sum = world.client_merged_snapshot()?;
        let idx2 = SnapshotIndex::reuse_or_build(Some(&idx1), &snap_after_sum);
        ensure!(
            !Rc::ptr_eq(&idx1, &idx2) && idx1 != idx2 && idx2.reply_count(&cid_wt) >= 1,
            "comment.add card_summaries bump must rebuild SnapshotIndex and advance reply_count"
        );
        let lookup2 = LinkLookup::build(&idx2);
        ensure!(
            lookup1 == lookup2,
            "LinkLookup must remain equal across card_summaries-only changes"
        );

        // `build_card_status` (`QueueIndex`) FIFO + hold + pause parity across projects.
        let mut q_snap = snap_after_sum.clone();
        for (i, c) in q_snap
            .cards
            .iter_mut()
            .filter(|c| c.active())
            .take(3)
            .enumerate()
        {
            c.stage = "review".into();
            q_snap.workflow_runs.push(
                serde_json::from_value(json!({
                    "id": format!("sim-q-run-{i}"),
                    "project_id": c.project_id,
                    "card_id": c.id,
                    "workflow_id": "delivery",
                    "definition_revision": 1,
                    "definition": {
                        "id": "delivery", "name": "Delivery",
                        "entries": { "review": "deliver" },
                        "steps": {
                            "deliver": { "type": "deliver", "sync_upstream": true, "max_conflict_attempts": 3, "next": "done" },
                            "done": { "type": "complete" }
                        }
                    },
                    "state": "waiting_delivery",
                    "step": "deliver",
                    "visit": 1,
                    "trigger_event_id": null,
                    "input_digest": "d",
                    "inputs": { "queued_at": 10 - i },
                    "outputs": {},
                    "history": [],
                    "error": null,
                    "created_at": 0,
                    "updated_at": 0
                }))
                .unwrap(),
            );
        }
        for paused in [false, true] {
            if let Some(r) = q_snap.workflow_runs.last_mut() {
                r.inputs["queue_pause_reason"] = if paused {
                    json!("Checkout busy")
                } else {
                    Value::Null
                };
            }
            if let Some(c) = q_snap.cards.first_mut() {
                c.hold_auto_merge = paused;
            }
            let status_map = build_card_status(&q_snap);
            for c in q_snap.cards.iter().filter(|c| c.active()) {
                let d = &status_map[&c.id];
                ensure!(
                    d.is_merging == canban_ui::components::activity::is_merging(&q_snap, c)
                        && d.specs_normal
                            == canban_ui::components::activity::card_status_specs(
                                &q_snap, c, false
                            )
                        && d.specs_ui_merging
                            == canban_ui::components::activity::card_status_specs(&q_snap, c, true),
                    "build_card_status parity failed under paused={paused} for Card {}",
                    c.id
                );
            }
        }

        // Real `agent.open` on `cid_wt` routes to Bot (`routed_to_bot == true`), plus real
        // `client_merged_runtime()` -> `apply_runtime_state_to_snapshot_at` + synthetic agent
        // permission-wait projection -> `reminders` / `sound_items_with_reminders` / `describe_row`!
        let base_snap_rt = world.client_merged_snapshot()?;
        let base_idx_rt = SnapshotIndex::reuse_or_build(None, &base_snap_rt);
        let agent_open = world.client_call(
            "agent.open",
            json!({ "card_id": cid_wt, "profile_id": "codex" }),
            Some(&pid_local),
        )?;
        ensure!(
            agent_open["ok"] == true && agent_open["routed_to_bot"] == true,
            "agent.open must route to Bot, got: {agent_open}"
        );
        oracle.record_ui_write_receipt(PRIMARY_CLIENT, "agent.open", "local", &agent_open);
        let mut live_rt_state = world.client_merged_runtime()?;
        let mut synth_agent_term: canban_types::TerminalEntry = serde_json::from_value(json!({
            "id": "sim-ui-proj-agent",
            "number": 1,
            "project_id": pid_local,
            "origin_card_id": cid_wt,
            "created_at": world.now_ms(),
            "agent": {
                "card_id": cid_wt,
                "project_id": pid_local,
                "profile": { "id": "codex", "name": "Codex", "command": "codex" },
                "state": "running",
                "connection_state": "connected",
                "terminal": "sim-herdr-ui-proj",
                "started_at": world.now_ms(),
                "observed": { "state": "running", "status": { "state": "working" } },
                "lifecycle": { "observed_at": world.now_ms() }
            }
        }))?;
        live_rt_state.terminals.push(synth_agent_term.clone());
        live_rt_state.host_active_agents.insert("local".into(), 1);
        let mut rt_writes = CommittedWrites::default();
        let applied_rt = apply_runtime_state_to_snapshot_at(
            &base_snap_rt,
            live_rt_state.clone(),
            &mut rt_writes,
            world.now_ms(),
        )
        .expect("apply_runtime_state_to_snapshot_at must succeed for known cards");
        let idx_after_rt = SnapshotIndex::reuse_or_build(Some(&base_idx_rt), &applied_rt);
        ensure!(
            Rc::ptr_eq(&base_idx_rt, &idx_after_rt)
                && base_idx_rt.generation == idx_after_rt.generation,
            "apply_runtime_state_to_snapshot must keep SnapshotIndex Rc & generation unchanged"
        );
        ensure!(
            applied_rt
                .client
                .host_summaries
                .get("local")
                .is_some_and(|h| h.active_agents >= 1),
            "apply_runtime_state_to_snapshot must reflect local active_agents"
        );
        // `observed_at` + context churn while working keeps `build_card_status` equal.
        let status_working = build_card_status(&applied_rt);
        let mut churn_rt = live_rt_state;
        for t in &mut churn_rt.terminals {
            if let Some(a) = &mut t.agent {
                a.lifecycle.observed_at = a.lifecycle.observed_at.map(|v| v + 1_000);
            }
        }
        for c in &mut churn_rt.terminal_contexts {
            c.additions += 14;
        }
        let applied_churn = apply_runtime_state_to_snapshot_at(
            &applied_rt,
            churn_rt,
            &mut rt_writes,
            world.now_ms(),
        )
        .unwrap();
        ensure!(
            build_card_status(&applied_churn) == status_working,
            "observed_at + additions churn must keep build_card_status equal"
        );

        // Permission block -> `apply_runtime_state_to_snapshot_at` reconciles reminders +
        // `sound_items_with_reminders` + `overview::describe_row_at` -> `Icon::ShieldAlert` / `"Permission required"`.
        let blocked_now = world.now_ms();
        let mut blocked_rt = world.client_merged_runtime()?;
        if let Some(a) = &mut synth_agent_term.agent {
            a.set_observed_status("running", "blocked");
            a.lifecycle.observed_at = Some(blocked_now);
            a.lifecycle.waiting = Some(canban_types::RuntimeWait {
                id: "perm-1".into(),
                kind: "permission".into(),
                title: "Allow command?".into(),
                message: "cargo test --workspace".into(),
                since: blocked_now,
            });
        }
        blocked_rt.terminals.push(synth_agent_term);
        let applied_blocked = apply_runtime_state_to_snapshot_at(
            &applied_churn,
            blocked_rt,
            &mut rt_writes,
            blocked_now,
        )
        .expect("blocked RuntimeState must apply");
        let wait_id = applied_blocked
            .terminals
            .iter()
            .find_map(|t| {
                t.agent
                    .as_ref()
                    .filter(|a| a.card_id == cid_wt)
                    .and_then(|a| a.lifecycle.waiting.as_ref())
                    .map(|w| format!("wait:{}", w.id))
            })
            .expect("expected RuntimeWait id");
        let blocked_rems = canban_notifications::reminders(&applied_blocked);
        let sound_ids =
            canban_notifications::sound_items_with_reminders(&applied_blocked, &blocked_rems);
        ensure!(
            blocked_rems.iter().any(|r| r.id == wait_id)
                && sound_ids.iter().any(|id| id == &wait_id),
            "blocked RuntimeWait must reconcile into reminders & sound_items: wait_id={wait_id}"
        );
        let perm_rows = canban_notifications::overview_at(&applied_blocked, blocked_now);
        let perm_row = perm_rows
            .iter()
            .find(|r| r.card.id == cid_wt)
            .expect("expected overview row for blocked agent card");
        let perm_ev = describe_row_at(&applied_blocked, perm_row, blocked_now);
        ensure!(
            perm_ev.icon == Icon::ShieldAlert
                && perm_ev.tone == Tone::Attention
                && perm_ev.headline == "Permission required"
                && perm_ev.detail.as_deref() == Some("Allow command? · cargo test --workspace"),
            "permission-blocked describe_row mismatch: {perm_ev:?}"
        );

        // Unknown Card reference in `RuntimeState` must return `None` (escalating to full `app.state`).
        let unknown_rt = RuntimeState {
            terminals: vec![
                serde_json::from_value(json!({
                    "id": "unknown-card-term",
                    "number": 99,
                    "origin_card_id": "missing-card-id",
                    "created_at": 1
                }))
                .unwrap(),
            ],
            ..Default::default()
        };
        ensure!(
            apply_runtime_state_to_snapshot_at(
                &applied_blocked,
                unknown_rt,
                &mut rt_writes,
                blocked_now,
            )
            .is_none(),
            "unknown Card in RuntimeState must return None to escalate to full app.state"
        );

        // =========================================================================
        // 8. Real UI `overview` Classification Matrix: Review / Merge Conflict /
        //    Failed Gate / Unread Prefixes / 1h Automatic Unreported Idle / Standalone Shells.
        // =========================================================================
        {
            let mut gate_snap = applied_blocked.clone();
            let wt_tid = gate_snap
                .terminals
                .iter()
                .find(|t| t.agent.as_ref().is_some_and(|a| a.card_id == cid_wt))
                .unwrap()
                .id
                .clone();
            if let Some(t) = gate_snap.terminals.iter_mut().find(|t| t.id == wt_tid)
                && let Some(a) = &mut t.agent
            {
                a.state = "completed".into();
                a.terminal = None;
                a.lifecycle.waiting = None;
            }
            if let Some(c) = gate_snap.cards.iter_mut().find(|c| c.id == cid_wt) {
                c.stage = "review".into();
                c.human_gate = Some(HumanGate {
                    reason: "Agent report ready; human review required".into(),
                    terminal_id: Some(wt_tid.clone()),
                    next_stage: None,
                });
            }
            gate_snap.reports.push(Report {
                id: "sim-rep-1".into(),
                terminal_id: Some(wt_tid.clone()),
                workflow_run_id: None,
                actor: "agent:developer".into(),
                project_id: pid_local.clone(),
                card_id: cid_wt.clone(),
                state: "completed".into(),
                message: "Implemented event-first hierarchy and semantic icons".into(),
                path: None,
                request_key: "sim-rk-1".into(),
                fingerprint: "sim-fp-1".into(),
                created_at: world.now_ms(),
            });
            let r_rows = canban_notifications::overview_at(&gate_snap, world.now_ms());
            let r_row = r_rows.iter().find(|r| r.card.id == cid_wt).unwrap();
            let r_ev = describe_row_at(&gate_snap, r_row, world.now_ms());
            ensure!(
                r_ev.icon == Icon::Eye
                    && r_ev.tone == Tone::Attention
                    && r_ev.headline == "Ready for review"
                    && r_ev.detail.as_deref()
                        == Some("Implemented event-first hierarchy and semantic icons"),
                "review gate describe_row mismatch: {r_ev:?}"
            );

            // Merge conflict gate.
            gate_snap
                .cards
                .iter_mut()
                .find(|c| c.id == cid_wt)
                .unwrap()
                .human_gate
                .as_mut()
                .unwrap()
                .reason = "Merge conflict with main after 2 attempts".into();
            let m_rows = canban_notifications::overview_at(&gate_snap, world.now_ms());
            let m_ev = describe_row_at(
                &gate_snap,
                m_rows.iter().find(|r| r.card.id == cid_wt).unwrap(),
                world.now_ms(),
            );
            ensure!(
                m_ev.icon == Icon::GitMerge
                    && m_ev.headline == "Merge conflict"
                    && m_ev.detail.as_deref() == Some("Merge conflict with main after 2 attempts"),
                "merge conflict describe_row mismatch: {m_ev:?}"
            );

            // Failed agent gate strips `failed: `.
            gate_snap
                .terminals
                .iter_mut()
                .find(|t| t.id == wt_tid)
                .unwrap()
                .agent
                .as_mut()
                .unwrap()
                .state = "failed".into();
            gate_snap
                .cards
                .iter_mut()
                .find(|c| c.id == cid_wt)
                .unwrap()
                .human_gate
                .as_mut()
                .unwrap()
                .reason = "failed: Build failed due to missing symbol".into();
            let f_rows = canban_notifications::overview_at(&gate_snap, world.now_ms());
            let f_ev = describe_row_at(
                &gate_snap,
                f_rows.iter().find(|r| r.card.id == cid_wt).unwrap(),
                world.now_ms(),
            );
            ensure!(
                f_ev.icon == Icon::TriangleAlert
                    && f_ev.tone == Tone::Danger
                    && f_ev.headline == "Agent failed"
                    && f_ev.detail.as_deref() == Some("Build failed due to missing symbol"),
                "failed gate describe_row mismatch: {f_ev:?}"
            );

            // `describe_unread_update` strips machine prefixes & maps semantic icons.
            let mut rem_snap = Snapshot {
                cards: vec![wt_card.clone()],
                ..Default::default()
            };
            let ev_reply = Event {
                id: "sim-u1".into(),
                project_id: pid_local.clone(),
                card_id: cid_wt.clone(),
                sequence: 1,
                kind: "comment.replied".into(),
                actor: "agent:agy".into(),
                message: "Ready for confirmation".into(),
                data: json!({"question_id": "q1"}),
                created_at: 1,
            };
            rem_snap.reminders = canban_notifications::reminders_from_events_at(
                &rem_snap,
                &[ev_reply],
                world.now_ms(),
            );
            let u1 = describe_unread_update(canban_notifications::reminders(&rem_snap).first());
            let expected_reply_headline = format!(
                "{} replied",
                canban_ui::sessions::runtime_display_label("agy")
            );
            ensure!(
                u1.icon == Icon::MessageSquare
                    && u1.tone == Tone::Info
                    && u1.headline == expected_reply_headline
                    && u1.detail.as_deref() == Some("Ready for confirmation"),
                "comment.replied describe_unread_update mismatch: {u1:?} (expected {expected_reply_headline:?})"
            );
            let ev_done = Event {
                id: "sim-u2".into(),
                project_id: pid_local.clone(),
                card_id: cid_wt.clone(),
                sequence: 2,
                kind: "execution.reported".into(),
                actor: "agent:developer".into(),
                message: "completed: All checks passed".into(),
                data: json!({"report_id": "r2", "state": "completed"}),
                created_at: 2,
            };
            rem_snap.reminders = canban_notifications::reminders_from_events_at(
                &rem_snap,
                &[ev_done],
                world.now_ms(),
            );
            let u2 = describe_unread_update(canban_notifications::reminders(&rem_snap).first());
            ensure!(
                u2.icon == Icon::Check
                    && u2.tone == Tone::Success
                    && u2.headline == "Stage completed · Task Agent"
                    && u2.detail.as_deref() == Some("All checks passed"),
                "completed describe_unread_update mismatch: {u2:?}"
            );
            let ev_backlog = Event {
                id: "sim-u3".into(),
                project_id: pid_local.clone(),
                card_id: cid_wt.clone(),
                sequence: 3,
                kind: "execution.reported".into(),
                actor: "agent:developer".into(),
                message: "Returned to Backlog: Already landed".into(),
                data: json!({"report_id": "r3", "state": "backlog"}),
                created_at: 3,
            };
            rem_snap.reminders = canban_notifications::reminders_from_events_at(
                &rem_snap,
                &[ev_backlog],
                world.now_ms(),
            );
            let u3 = describe_unread_update(canban_notifications::reminders(&rem_snap).first());
            ensure!(
                u3.icon == Icon::Undo
                    && u3.tone == Tone::Neutral
                    && u3.headline == "Returned to Backlog"
                    && u3.detail.as_deref() == Some("Already landed"),
                "backlog describe_unread_update mismatch: {u3:?}"
            );

            // Automatic unreported idle suppression until `UNREPORTED_IDLE_ALERT_MS` using deterministic `overview_at`.
            let now_ms = world.now_ms();
            let mut idle_snap = applied_blocked.clone();
            if let Some(t) = idle_snap.terminals.iter_mut().find(|t| t.id == wt_tid)
                && let Some(a) = &mut t.agent
            {
                a.trigger = canban_types::ExecutionTrigger::StageEntry;
                a.state = "running".into();
                a.observed = Some(json!({"state": "live", "turn": 1, "status": {"state": "idle"}}));
                a.lifecycle.waiting = None;
                a.lifecycle.observed_at = Some(now_ms);
                a.lifecycle.idle_since = Some(now_ms.saturating_sub(5 * 60_000));
            }
            let quiet_rows = canban_notifications::overview_at(&idle_snap, now_ms);
            let quiet_row = quiet_rows.iter().find(|r| r.card.id == cid_wt).unwrap();
            let quiet_ev = describe_row_at(&idle_snap, quiet_row, now_ms);
            ensure!(
                quiet_row.group == "Idle"
                    && !quiet_row.actionable()
                    && quiet_ev.tone == Tone::Neutral
                    && quiet_ev.headline == "Idle",
                "automatic unreported idle <1h must stay quiet Idle: row={:?} ev={quiet_ev:?}",
                quiet_row.group
            );
            let later_ms = now_ms + canban_notifications::UNREPORTED_IDLE_ALERT_MS + 1_000;
            if let Some(t) = idle_snap.terminals.iter_mut().find(|t| t.id == wt_tid)
                && let Some(a) = &mut t.agent
            {
                a.lifecycle.observed_at = Some(later_ms);
            }
            let stalled_rows = canban_notifications::overview_at(&idle_snap, later_ms);
            let stalled_row = stalled_rows.iter().find(|r| r.card.id == cid_wt).unwrap();
            let stalled_ev = describe_row_at(&idle_snap, stalled_row, later_ms);
            ensure!(
                stalled_row.group == "Needs attention"
                    && stalled_row.actionable()
                    && stalled_ev.icon == Icon::TriangleAlert
                    && stalled_ev.tone == Tone::Danger
                    && stalled_ev.headline == "Stopped before reporting"
                    && stalled_ev.detail.as_deref() == Some("Inspect terminal"),
                "automatic unreported idle >1h must surface Stopped before reporting: {stalled_ev:?}"
            );
        }

        // Verify 3 real standalone shells: plain shell, working `claude` shell, and permission-blocked `agy` shell!
        world.wait_until(10_000, |w| {
            let srv = w.server("local-server").unwrap();
            Ok(canban_scheduler::active_count_at(&srv.snapshot()?, srv.now_ms()) == 0)
        })?;
        let sh_plain = world.client_call(
            "terminal.create",
            json!({ "project_id": pid_local, "name": "Plain Shell", "cwd": dir_local }),
            Some(&pid_local),
        )?;
        let sh_claude = world.client_call(
            "terminal.create",
            json!({ "project_id": pid_local, "name": "Manual Claude", "cwd": dir_local }),
            Some(&pid_local),
        )?;
        let sh_agy = world.client_call(
            "terminal.create",
            json!({ "project_id": pid_local, "name": "Manual Agy", "cwd": dir_local }),
            Some(&pid_local),
        )?;
        oracle.record_ui_write_receipt(PRIMARY_CLIENT, "terminal.create", "local", &sh_plain);
        oracle.record_ui_write_receipt(PRIMARY_CLIENT, "terminal.create", "local", &sh_claude);
        oracle.record_ui_write_receipt(PRIMARY_CLIENT, "terminal.create", "local", &sh_agy);
        let id_plain = sh_plain["id"].as_str().unwrap().to_owned();
        let id_claude = sh_claude["id"].as_str().unwrap().to_owned();
        let id_agy = sh_agy["id"].as_str().unwrap().to_owned();
        world.wait_until(10_000, |w| {
            let s = w.server("local-server").unwrap().snapshot()?;
            Ok([&id_plain, &id_claude, &id_agy].iter().all(|tid| {
                s.terminals.iter().any(|t| {
                    t.id == **tid
                        && t.runtime
                            .as_ref()
                            .and_then(|r| r.terminal.as_ref())
                            .is_some()
                })
            }))
        })?;
        let srv_terms = world.server("local-server").unwrap().snapshot()?.terminals;
        let addr_of = |tid: &str| -> String {
            srv_terms
                .iter()
                .find(|t| t.id == tid)
                .and_then(|t| t.runtime.as_ref())
                .and_then(|r| r.terminal.clone())
                .unwrap()
        };
        let addr_claude = addr_of(&id_claude);
        let addr_agy = addr_of(&id_agy);
        let local_herdr = world.herdr("local-server").unwrap();
        local_herdr.upsert_terminal(&addr_claude, &dir_local, "working", 1, Some("claude"));
        local_herdr.upsert_terminal(&addr_agy, &dir_local, "blocked", 1, Some("agy"));
        local_herdr.set_status_detailed(
            &addr_agy,
            json!({
                "state": "blocked",
                "app": "agy",
                "kind": "permission",
                "title": "Allow command?",
                "msg": "git status"
            }),
            Some(1),
        );
        world.wait_until(10_000, |w| {
            let s = w.client_merged_snapshot()?;
            let c_ok = s.terminals.iter().any(|t| {
                t.id == id_claude
                    && t.runtime.as_ref().is_some_and(|r| {
                        r.observed_agent.as_deref() == Some("claude")
                            && r.agent_status.as_deref() == Some("working")
                    })
            });
            let a_ok = s.terminals.iter().any(|t| {
                t.id == id_agy
                    && t.runtime.as_ref().is_some_and(|r| {
                        r.observed_agent.as_deref() == Some("agy")
                            && r.agent_status.as_deref() == Some("blocked")
                            && r.waiting.as_ref().is_some_and(|wt| wt.kind == "permission")
                    })
            });
            Ok(c_ok && a_ok)
        })?;
        let sh_snap = world.client_merged_snapshot()?;
        ensure!(
            canban_scheduler::active_count_at(&sh_snap, world.now_ms()) == 0,
            "standalone manual shell agents must consume 0 Scheduler slots"
        );
        let sh_entries = canban_ui::terminals::entries(&sh_snap);
        let e_plain = sh_entries.iter().find(|e| e.saved.id == id_plain).unwrap();
        let e_claude = sh_entries.iter().find(|e| e.saved.id == id_claude).unwrap();
        let e_agy = sh_entries.iter().find(|e| e.saved.id == id_agy).unwrap();
        ensure!(
            !standalone_terminal_needs_you(&sh_snap, e_plain)
                && !standalone_terminal_is_running(&sh_snap, e_plain),
            "plain shell must be neither needs_you nor running"
        );
        ensure!(
            !standalone_terminal_needs_you(&sh_snap, e_claude)
                && standalone_terminal_is_running(&sh_snap, e_claude),
            "working claude shell must be running and not needs_you"
        );
        let claude_ev = describe_standalone_terminal(e_claude, false, None, None);
        ensure!(
            claude_ev.headline == "Working" && claude_ev.live,
            "working claude standalone terminal describe mismatch: {claude_ev:?}"
        );
        ensure!(
            standalone_terminal_needs_you(&sh_snap, e_agy)
                && !standalone_terminal_is_running(&sh_snap, e_agy),
            "permission-blocked agy shell must be needs_you and not running"
        );
        let agy_ev = describe_standalone_terminal(e_agy, false, None, None);
        ensure!(
            agy_ev.icon == Icon::ShieldAlert
                && agy_ev.tone == Tone::Attention
                && agy_ev.headline == "Permission required"
                && agy_ev.detail.as_deref() == Some("Allow command? · git status"),
            "blocked agy standalone terminal describe mismatch: {agy_ev:?}"
        );
        let sh_rows = canban_notifications::overview_at(&sh_snap, world.now_ms());
        ensure!(
            running_agents_count_from(&sh_snap, &sh_rows, &sh_entries, Some(&pid_local)) == 1,
            "expected exactly 1 running standalone agent (claude) in local project"
        );

        // =========================================================================
        // 9. Real UI Event-Batch Classification, Side-Channel Guards & Draft Error Watch.
        // =========================================================================
        let real_backend_events: Vec<BackendEvent> = world
            .drain_client_events()
            .into_iter()
            .map(BackendEvent::from_client_event)
            .collect();
        ensure!(
            !real_backend_events.is_empty(),
            "expected real MultiHostClient ClientEvents during desktop scenario"
        );
        let real_plan = plan_backend_events(real_backend_events, true);
        ensure!(
            real_plan.refresh_action != BackendRefreshAction::None,
            "real mixed ClientEvents must schedule a refresh action: {real_plan:?}"
        );

        let host_ev = |host: &str, topic: &'static str| BackendEvent::Host {
            host_id: host.into(),
            event: AppEvent::Changed {
                topic,
                card_id: None,
            },
        };
        ensure!(!is_runtime_only_event_batch(&[]));
        ensure!(is_runtime_only_event_batch(&[host_ev(
            "local",
            "terminals"
        )]));
        ensure!(is_runtime_only_event_batch(&[host_ev("local", "reclaim")]));
        ensure!(is_runtime_only_event_batch(&[
            host_ev("local", "terminals"),
            host_ev("local", "reclaim"),
        ]));
        for non_rt in [
            vec![
                host_ev("local", "terminals"),
                host_ev("local", "application"),
            ],
            vec![host_ev("local", "application")],
            vec![host_ev("local", "review")],
            vec![host_ev("local", "github")],
            vec![host_ev("local", "resync")],
            vec![host_ev("local", "runtime")],
            vec![BackendEvent::UtilitiesChanged {
                host_id: "local".into(),
                state: json!({}),
            }],
        ] {
            ensure!(
                !is_runtime_only_event_batch(&non_rt),
                "batch must not classify as runtime-only: {non_rt:?}"
            );
        }

        // Side-channel routing & optimistic pending guards (`UpdateChanged`, `UtilitiesChanged`, `UsageChanged`).
        let side_plan = plan_backend_events(
            vec![
                BackendEvent::UpdateChanged {
                    host_id: "remote-a".into(),
                    state: json!({"state": {"phase": "ignored"}}),
                },
                BackendEvent::UpdateChanged {
                    host_id: "local".into(),
                    state: json!({"state": {"phase": "downloading", "progress": 60}}),
                },
                BackendEvent::UtilitiesChanged {
                    host_id: "remote-a".into(),
                    state: json!({"preferences": {"theme": "ignored"}}),
                },
                BackendEvent::UtilitiesChanged {
                    host_id: "local".into(),
                    state: json!({"preferences": {"theme": "nord"}}),
                },
                BackendEvent::UsageChanged {
                    host_id: "other-host".into(),
                    state: json!({"readings": [{"provider": "ignored"}]}),
                },
                BackendEvent::UsageChanged {
                    host_id: "local".into(),
                    state: json!({"readings": [{"provider": "codex", "used": 17}]}),
                },
            ],
            true,
        );
        ensure!(
            side_plan.local_update_pushes.len() == 1
                && side_plan.local_update_pushes[0]["state"]["phase"] == "downloading"
                && side_plan.local_utility_pushes.len() == 1
                && side_plan.local_utility_pushes[0]["preferences"]["theme"] == "nord"
                && side_plan.usage_pushes.len() == 2
                && side_plan.refresh_action == BackendRefreshAction::None,
            "side-channel event plan mismatch: {side_plan:?}"
        );
        ensure!(should_apply_utilities_push(&BTreeSet::new()));
        ensure!(!should_apply_utilities_push(&BTreeSet::from([
            "utilities.configure"
        ])));
        ensure!(should_apply_usage_push("local", "local"));
        ensure!(!should_apply_usage_push("local", "other-host"));
        ensure!(!should_apply_usage_push("", ""));
        ensure!(
            !should_apply_usage_response(
                &json!({"host_id": "remote-a", "readings": [{"provider": "codex"}, {"provider": "agy"}], "updated_at": 2000, "busy": false}),
                &json!({"host_id": "remote-a", "readings": [], "updated_at": null, "busy": true}),
                "remote-a",
                "remote-a",
            ),
            "in-flight busy-empty response must not clobber populated usage readings"
        );
        ensure!(
            should_apply_usage_response(
                &json!({"host_id": "remote-a", "readings": [{"provider": "codex"}], "updated_at": 2000, "busy": false}),
                &json!({"host_id": "remote-a", "readings": [], "updated_at": 2500, "busy": true}),
                "remote-a",
                "remote-a",
            ),
            "newer pruned UsageChanged push (updated_at > cur_ts) must apply even while busy=true"
        );
        ensure!(
            !should_apply_usage_response(
                &json!({"host_id": "remote-a", "readings": [{"provider": "codex"}], "updated_at": 2000, "busy": false}),
                &json!({"host_id": "remote-a", "readings": [], "updated_at": 1500, "busy": false}),
                "remote-a",
                "remote-a",
            ),
            "older updated_at payload must not overwrite newer usage readings"
        );
        ensure!(
            should_apply_usage_response(
                &json!({"host_id": "remote-a", "readings": [{"provider": "codex"}], "updated_at": 2000, "busy": false}),
                &json!({"host_id": "remote-a", "readings": [], "updated_at": 3000, "busy": false}),
                "remote-a",
                "remote-a",
            ),
            "newer completed empty probe (signed out) must clear prior usage readings"
        );
        let resync_plan = plan_backend_events(
            vec![
                BackendEvent::Host {
                    host_id: "local".into(),
                    event: AppEvent::Changed {
                        topic: "resync",
                        card_id: None,
                    },
                },
                BackendEvent::Host {
                    host_id: "remote-a".into(),
                    event: AppEvent::Changed {
                        topic: "resync",
                        card_id: None,
                    },
                },
                BackendEvent::Host {
                    host_id: "remote-a".into(),
                    event: AppEvent::Changed {
                        topic: "resync",
                        card_id: None,
                    },
                },
            ],
            true,
        );
        ensure!(
            resync_plan.usage_resync_hosts == vec!["local".to_owned(), "remote-a".to_owned()],
            "resync events must collect deduplicated usage_resync_hosts for local and remote hosts: {:?}",
            resync_plan.usage_resync_hosts
        );

        // Deterministic end-to-end `usage.refresh` probe via SimExec covering enabled-runtime
        // gating for Codex/Claude/Antigravity, `agy usage --json` (Gemini weekly summary, disabled
        // 3p-5h bucket, stale timeout, logout, and uninstalled skip), immediate pruning on
        // `toggle_agent` (even while role identities like `developer` keep `preset: "codex"`), and
        // skipping all probes when all three providers are disabled.
        let local_exec = world
            .exec_runner("local-server")
            .context("missing local-server SimExec")?;
        local_exec.register_executable("agy", "/sim/bin/agy");
        let agy_usage_ok_stdout = serde_json::to_vec(&json!({
            "status": "SUCCESS",
            "command": {
                "name": "usage",
                "data": {
                    "groups": [
                        {
                            "name": "Gemini Models",
                            "buckets": [
                                {
                                    "id": "gemini-weekly",
                                    "name": "Weekly Limit Remaining",
                                    "window": "weekly",
                                    "remaining_fraction": 0.3142279386520386,
                                    "reset_time": "2026-12-19T22:19:43Z"
                                },
                                {
                                    "id": "gemini-5h",
                                    "name": "Five Hour Limit Remaining",
                                    "window": "5h",
                                    "remaining_fraction": 0.8200648427009583,
                                    "reset_time": "2026-12-17T18:35:15Z"
                                }
                            ]
                        },
                        {
                            "name": "Claude and GPT models",
                            "buckets": [
                                {
                                    "id": "3p-weekly",
                                    "name": "Weekly Limit Remaining",
                                    "window": "weekly",
                                    "remaining_fraction": 0,
                                    "reset_time": "2026-12-19T00:15:42Z"
                                },
                                {
                                    "id": "3p-5h",
                                    "name": "Five Hour Limit Remaining",
                                    "window": "5h",
                                    "disabled": true,
                                    "remaining_fraction": 1
                                }
                            ]
                        }
                    ]
                }
            }
        }))?;
        local_exec.set_usage_python_response(Ok(canban_exec::ExecOutput {
            status_code: 0,
            stdout: serde_json::to_vec(&json!([
                {
                    "provider": "codex",
                    "account": "eng@example.com",
                    "auth": "present",
                    "windows": [
                        {"name": "Weekly", "used": 41.0, "remaining": 59.0, "resets_at": "2026-12-20T00:00:00Z"}
                    ],
                    "error": null
                },
                {
                    "provider": "claude",
                    "account": "eng@example.com",
                    "auth": "present",
                    "windows": [
                        {"name": "Session", "used": 35.0, "remaining": 65.0, "resets_at": "2026-12-18T05:00:00Z"}
                    ],
                    "error": null
                }
            ]))?,
            stderr: Vec::new(),
        }));
        local_exec.set_agy_usage_response(Ok(canban_exec::ExecOutput {
            status_code: 0,
            stdout: agy_usage_ok_stdout.clone(),
            stderr: Vec::new(),
        }));

        // Cold-start `sync_initial_config` check on `remote-a` BEFORE any `usage.status`/`refresh`:
        // toggling `agy` on must immediately detect disabled -> enabled and spawn `agy usage --json`.
        let remote_a_exec = world
            .exec_runner("remote-a")
            .context("missing remote-a SimExec")?;
        remote_a_exec.register_executable("agy", "/sim/bin/agy");
        remote_a_exec.set_usage_python_response(Ok(canban_exec::ExecOutput {
            status_code: 0,
            stdout: b"[]".to_vec(),
            stderr: Vec::new(),
        }));
        remote_a_exec.set_agy_usage_response(Ok(canban_exec::ExecOutput {
            status_code: 0,
            stdout: agy_usage_ok_stdout.clone(),
            stderr: Vec::new(),
        }));
        remote_a_exec.clear_recorded_commands();
        world.client_call(
            "config.agents.save",
            json!({
                "host_id": "remote-a",
                "op": "toggle_agent",
                "id": "agy",
                "enabled": true,
            }),
            None,
        )?;
        let cold_start_cmds = remote_a_exec.recorded_commands();
        ensure!(
            cold_start_cmds
                .iter()
                .any(|c| c.program.ends_with("agy") && c.args == vec!["usage", "--json"]),
            "cold-start toggle_agent(agy=true) before any usage RPC must spawn agy usage --json (sync_initial_config): {cold_start_cmds:?}"
        );
        // Restore remote-a agy to disabled.
        world.client_call(
            "config.agents.save",
            json!({
                "host_id": "remote-a",
                "op": "toggle_agent",
                "id": "agy",
                "enabled": false,
            }),
            None,
        )?;

        // Default config has codex + claude enabled and agy NOT enabled: `usage.refresh` must NOT
        // spawn `agy usage --json` and must NOT return an `agy` reading.
        local_exec.clear_recorded_commands();
        let default_usage_res =
            world.client_call("usage.refresh", json!({ "host_id": "local" }), None)?;
        let default_rows = default_usage_res["readings"]
            .as_array()
            .context("default usage.refresh must return readings array")?;
        ensure!(
            default_rows.iter().any(|r| r["provider"] == "codex")
                && default_rows.iter().any(|r| r["provider"] == "claude")
                && default_rows.iter().all(|r| r["provider"] != "agy"),
            "default config with agy disabled must return codex/claude only: {default_usage_res:?}"
        );
        let default_cmds = local_exec.recorded_commands();
        ensure!(
            default_cmds.iter().all(|c| {
                !c.program.ends_with("agy")
                    && !(c.args.first().map(String::as_str) == Some("usage")
                        && c.args.get(1).map(String::as_str) == Some("--json"))
            }),
            "agy usage --json must not be spawned when agy runtime is disabled: {default_cmds:?}"
        );
        ensure!(
            default_cmds.iter().any(|c| {
                c.program.ends_with("python3")
                    && c.args
                        .iter()
                        .skip(2)
                        .map(String::as_str)
                        .collect::<Vec<_>>()
                        == vec!["codex", "claude"]
            }),
            "python usage probe must request only enabled providers [codex, claude]: {default_cmds:?}"
        );

        // Enabling `agy` via `config.agents.save` must immediately bypass the 10m cooldown and
        // 10s request spacing to probe `agy` and populate its reading.
        local_exec.clear_recorded_commands();
        world.client_call(
            "config.agents.save",
            json!({
                "host_id": "local",
                "op": "toggle_agent",
                "id": "agy",
                "enabled": true,
            }),
            None,
        )?;
        let after_enable_cmds = local_exec.recorded_commands();
        ensure!(
            after_enable_cmds
                .iter()
                .any(|c| c.program.ends_with("agy") && c.args == vec!["usage", "--json"]),
            "enabling agy must trigger an immediate agy usage probe bypassing cooldown/spacing: {after_enable_cmds:?}"
        );

        let usage_res = world.client_call("usage.status", json!({ "host_id": "local" }), None)?;
        let usage_rows = usage_res["readings"]
            .as_array()
            .context("usage.status must return readings array")?;
        let agy_row = usage_rows
            .iter()
            .find(|r| r["provider"] == "agy")
            .context("usage.status missing agy provider reading after enabling agy")?;
        let agy_windows = agy_row["windows"]
            .as_array()
            .context("agy reading missing windows")?;
        ensure!(
            agy_windows.len() == 4
                && agy_windows[0]["id"] == "gemini-weekly"
                && agy_windows[0]["name"] == "Gemini · Weekly"
                && agy_windows[0]["remaining"] == 31.42
                && agy_windows[0]["used"] == 68.58
                && agy_windows[0]["summary"] == true
                && agy_windows[1]["id"] == "gemini-5h"
                && agy_windows[1]["remaining"] == 82.01
                && agy_windows[1].get("summary").is_none()
                && agy_windows[2]["id"] == "3p-weekly"
                && agy_windows[2]["remaining"] == 0.0
                && agy_windows[3]["id"] == "3p-5h"
                && agy_windows[3]["disabled"] == true
                && agy_windows[3].get("remaining").is_none()
                && agy_windows[3].get("used").is_none(),
            "unexpected agy usage windows: {agy_windows:?}"
        );
        // 2026-12-17T16:00:00Z
        let tip_now = 1_797_523_200_u64;
        let agy_tip =
            canban_ui::utilities::usage_tooltip_lines(std::slice::from_ref(agy_row), tip_now);
        ensure!(
            agy_tip
                == vec![
                    "Gemini · Weekly: 31% left · 3d",
                    "Gemini · 5h: 82% left · 3h",
                    "Claude/GPT · Weekly: 0% left · 2d",
                    "Claude/GPT · 5h: Disabled",
                ],
            "unexpected agy hover tooltip lines: {agy_tip:?}"
        );
        let codex_row = usage_rows
            .iter()
            .find(|r| r["provider"] == "codex")
            .context("usage.status missing codex provider reading")?;
        let codex_tip =
            canban_ui::utilities::usage_tooltip_lines(std::slice::from_ref(codex_row), tip_now);
        ensure!(
            codex_tip == vec!["Weekly: 59% left · 3d"],
            "unexpected codex hover tooltip lines: {codex_tip:?}"
        );

        // Transient timeout preserves prior agy reading as stale without dropping codex/claude.
        world.advance(Duration::from_secs(11))?;
        local_exec.set_agy_usage_response(Err("Command timed out after 20s".into()));
        let stale_res = world.client_call("usage.refresh", json!({ "host_id": "local" }), None)?;
        let stale_agy = stale_res["readings"]
            .as_array()
            .and_then(|rows| rows.iter().find(|r| r["provider"] == "agy"))
            .context("timed-out agy probe must preserve previous reading as stale")?;
        ensure!(
            stale_agy["stale"] == true
                && stale_agy["error"] == "Usage request timed out"
                && stale_agy["windows"][0]["remaining"] == 31.42,
            "unexpected stale agy reading: {stale_agy:?}"
        );

        // Signed-out CLI error hides agy cleanly (auth: none).
        world.advance(Duration::from_secs(11))?;
        local_exec.set_agy_usage_response(Ok(canban_exec::ExecOutput {
            status_code: 1,
            stdout: Vec::new(),
            stderr: b"Error: Please sign in to view account usage. Launch the CLI without arguments to sign in.\n".to_vec(),
        }));
        let signed_out_res =
            world.client_call("usage.refresh", json!({ "host_id": "local" }), None)?;
        ensure!(
            signed_out_res["readings"]
                .as_array()
                .is_some_and(|rows| rows.iter().all(|r| r["provider"] != "agy")
                    && rows.iter().any(|r| r["provider"] == "codex")),
            "signed-out agy must be hidden while codex remains: {signed_out_res:?}"
        );

        // Missing agy executable skips CLI invocation cleanly.
        world.advance(Duration::from_secs(11))?;
        local_exec.unregister_executable("agy");
        let uninstalled_res =
            world.client_call("usage.refresh", json!({ "host_id": "local" }), None)?;
        ensure!(
            uninstalled_res["readings"]
                .as_array()
                .is_some_and(|rows| rows.iter().all(|r| r["provider"] != "agy")),
            "uninstalled agy must stay hidden: {uninstalled_res:?}"
        );

        // Disabling `codex` (even while built-in `developer` identity still has `preset: "codex"`)
        // must immediately prune `codex` from `usage.status`, publish `UsageChanged`, and omit
        // `"codex"` from subsequent Python usage probes.
        local_exec.register_executable("agy", "/sim/bin/agy");
        local_exec.set_agy_usage_response(Ok(canban_exec::ExecOutput {
            status_code: 0,
            stdout: agy_usage_ok_stdout,
            stderr: Vec::new(),
        }));
        world.advance(Duration::from_secs(11))?;
        let restored_all =
            world.client_call("usage.refresh", json!({ "host_id": "local" }), None)?;
        ensure!(
            restored_all["readings"].as_array().is_some_and(|rows| rows
                .iter()
                .any(|r| r["provider"] == "codex")
                && rows.iter().any(|r| r["provider"] == "claude")
                && rows.iter().any(|r| r["provider"] == "agy")),
            "expected all three providers before disabling codex: {restored_all:?}"
        );
        let _ = world.drain_client_events();
        let disabled_codex_cfg = world.client_call(
            "config.agents.save",
            json!({
                "host_id": "local",
                "op": "toggle_agent",
                "id": "codex",
                "enabled": false,
            }),
            None,
        )?;
        ensure!(
            disabled_codex_cfg["runtimes"]
                .as_array()
                .is_some_and(|rts| {
                    rts.iter()
                        .all(|r| !canban_types::is_legacy_role_id(r["id"].as_str().unwrap_or("")))
                        && rts
                            .iter()
                            .any(|r| r["id"] == "codex" && r["enabled"] == false)
                })
                && disabled_codex_cfg["default_acp_agent"] != "codex",
            "disabling codex must keep legacy identities absent, mark codex disabled, and shift default_acp_agent away from codex: {disabled_codex_cfg:?}"
        );
        let after_disable_codex =
            world.client_call("usage.status", json!({ "host_id": "local" }), None)?;
        ensure!(
            after_disable_codex["readings"]
                .as_array()
                .is_some_and(|rows| rows.iter().all(|r| r["provider"] != "codex")
                    && rows.iter().any(|r| r["provider"] == "claude")
                    && rows.iter().any(|r| r["provider"] == "agy")),
            "disabling codex must immediately prune codex from usage.status while keeping claude/agy: {after_disable_codex:?}"
        );
        world.advance(Duration::from_millis(100))?;
        let saw_pruned_push = world.drain_client_events().into_iter().any(|ev| {
            matches!(
                ev,
                canban_client::ClientEvent::UsageChanged { host_id, state }
                    if host_id == "local"
                        && state["readings"]
                            .as_array()
                            .is_some_and(|rows| rows.iter().all(|r| r["provider"] != "codex")
                                && rows.iter().any(|r| r["provider"] == "claude"))
            )
        });
        ensure!(
            saw_pruned_push,
            "disabling codex must immediately publish UsageChanged without codex"
        );
        world.advance(Duration::from_secs(11))?;
        local_exec.clear_recorded_commands();
        let claude_agy_only =
            world.client_call("usage.refresh", json!({ "host_id": "local" }), None)?;
        ensure!(
            claude_agy_only["readings"]
                .as_array()
                .is_some_and(|rows| rows.iter().all(|r| r["provider"] != "codex")
                    && rows.iter().any(|r| r["provider"] == "claude")
                    && rows.iter().any(|r| r["provider"] == "agy")),
            "usage.refresh with codex disabled must return claude + agy only: {claude_agy_only:?}"
        );
        let claude_only_cmds = local_exec.recorded_commands();
        ensure!(
            claude_only_cmds.iter().any(|c| {
                c.program.ends_with("python3")
                    && c.args
                        .iter()
                        .skip(2)
                        .map(String::as_str)
                        .collect::<Vec<_>>()
                        == vec!["claude"]
            }),
            "python usage probe must only pass enabled provider [claude] when codex is disabled: {claude_only_cmds:?}"
        );

        // Only-`agy` enabled (`codex=false`, `claude=false`, `agy=true`) must skip `python3`
        // completely while still probing `agy usage --json`.
        world.client_call(
            "config.agents.save",
            json!({
                "host_id": "local",
                "op": "toggle_agent",
                "id": "claude",
                "enabled": false,
            }),
            None,
        )?;
        world.advance(Duration::from_secs(11))?;
        local_exec.clear_recorded_commands();
        let agy_only_refresh =
            world.client_call("usage.refresh", json!({ "host_id": "local" }), None)?;
        let agy_only_cmds = local_exec.recorded_commands();
        ensure!(
            agy_only_refresh["readings"]
                .as_array()
                .is_some_and(|rows| rows.len() == 1 && rows[0]["provider"] == "agy")
                && agy_only_cmds
                    .iter()
                    .any(|c| c.program.ends_with("agy") && c.args == vec!["usage", "--json"])
                && agy_only_cmds
                    .iter()
                    .all(|c| !c.program.ends_with("python3")),
            "only-agy enabled must spawn agy usage --json without spawning python3: res={agy_only_refresh:?} cmds={agy_only_cmds:?}"
        );

        // Disabling the remaining provider (`agy`) must immediately clear cached readings
        // and skip both Python and agy probes completely.
        world.client_call(
            "config.agents.save",
            json!({
                "host_id": "local",
                "op": "toggle_agent",
                "id": "agy",
                "enabled": false,
            }),
            None,
        )?;
        let all_disabled_status =
            world.client_call("usage.status", json!({ "host_id": "local" }), None)?;
        ensure!(
            all_disabled_status["readings"]
                .as_array()
                .is_some_and(|rows| rows.is_empty()),
            "disabling all usage providers must clear cached readings immediately: {all_disabled_status:?}"
        );
        world.advance(Duration::from_secs(11))?;
        local_exec.clear_recorded_commands();
        let all_disabled_refresh =
            world.client_call("usage.refresh", json!({ "host_id": "local" }), None)?;
        ensure!(
            all_disabled_refresh["readings"]
                .as_array()
                .is_some_and(|rows| rows.is_empty()),
            "usage.refresh with all providers disabled must stay empty: {all_disabled_refresh:?}"
        );
        let all_disabled_cmds = local_exec.recorded_commands();
        ensure!(
            all_disabled_cmds.is_empty(),
            "usage.refresh with all providers disabled must not spawn python3 or agy: {all_disabled_cmds:?}"
        );

        // Restore default enabled runtimes (codex + claude enabled, agy disabled) and verify
        // `config.reload` also invokes `on_config_changed` to prune disabled providers.
        world.client_call(
            "config.agents.save",
            json!({
                "host_id": "local",
                "op": "toggle_agent",
                "id": "codex",
                "enabled": true,
            }),
            None,
        )?;
        world.client_call(
            "config.agents.save",
            json!({
                "host_id": "local",
                "op": "toggle_agent",
                "id": "claude",
                "enabled": true,
            }),
            None,
        )?;
        let local_agents_path = world
            .server("local-server")
            .context("missing local-server")?
            .home
            .join("config/agents.json");
        let orig_agents_bytes = std::fs::read(&local_agents_path)?;
        let mut reloaded_cfg: canban_types::Config = serde_json::from_slice(&orig_agents_bytes)?;
        for r in &mut reloaded_cfg.runtimes {
            if !r.is_identity() && r.id == "codex" {
                r.enabled = false;
            }
        }
        std::fs::write(
            &local_agents_path,
            serde_json::to_vec_pretty(&reloaded_cfg)?,
        )?;
        world.client_call("config.reload", json!({ "host_id": "local" }), None)?;
        let after_reload_status =
            world.client_call("usage.status", json!({ "host_id": "local" }), None)?;
        ensure!(
            after_reload_status["readings"]
                .as_array()
                .is_some_and(|rows| rows.iter().all(|r| r["provider"] != "codex")
                    && rows.iter().any(|r| r["provider"] == "claude")),
            "config.reload disabling codex must immediately prune codex from usage.status: {after_reload_status:?}"
        );
        std::fs::write(&local_agents_path, &orig_agents_bytes)?;
        world.client_call("config.reload", json!({ "host_id": "local" }), None)?;

        // `global_env_sync`-only bumps env_sync_epoch without refreshing; `resync` sets all flags;
        // runtime-only escalates to Full when `!snapshot_ready`.
        let env_only_plan = plan_backend_events(vec![host_ev("local", "global_env_sync")], true);
        ensure!(
            env_only_plan.bump_env_sync_epoch
                && env_only_plan.refresh_action == BackendRefreshAction::None
        );
        let rt_ready_plan = plan_backend_events(vec![host_ev("local", "terminals")], true);
        ensure!(rt_ready_plan.refresh_action == BackendRefreshAction::Runtime);
        let rt_unready_plan = plan_backend_events(vec![host_ev("local", "terminals")], false);
        ensure!(rt_unready_plan.refresh_action == BackendRefreshAction::Full);
        let resync_plan = plan_backend_events(vec![host_ev("local", "resync")], true);
        ensure!(
            resync_plan.notification_resync
                && resync_plan.refresh_local_side_channels
                && resync_plan.bump_github_epoch
                && resync_plan.bump_env_sync_epoch
                && resync_plan.refresh_action == BackendRefreshAction::Full
        );

        // Draft persistence error watch wakes subscribers immediately without polling.
        let mut draft_err_rx = canban_ui::drafts::persistence::subscribe_error_epoch();
        let before_err_epoch = *draft_err_rx.borrow();
        canban_ui::drafts::persistence::bump_error_epoch();
        ensure!(
            draft_err_rx.has_changed().unwrap_or(false)
                && *draft_err_rx.borrow_and_update() > before_err_epoch,
            "drafts::persistence error watch must wake consumer immediately on bump"
        );

        // 9. Legacy `assignee` RPC tolerance in Shadow UI `CommittedWrites` + `default_card_terminal` ranking.
        {
            let proj_card = world.client_call(
                "card.create",
                canban_ui::with_ui_projection(
                    "card.create",
                    json!({
                        "project_id": pid_local,
                        "title": "Shadow UI Legacy Assignee Card",
                        "assignee": "developer",
                    }),
                ),
                Some(&pid_local),
            )?;
            ensure!(
                proj_card.get("assignee").is_none(),
                "Legacy assignee must not persist on card.create: {proj_card}"
            );
            let proj_cid = proj_card["id"].as_str().unwrap().to_owned();
            let proj_rev = proj_card["revision"].as_u64().unwrap();
            oracle.record_ui_write_receipt(PRIMARY_CLIENT, "card.create", "local", &proj_card);
            let mut cw = canban_ui::presenter::CommittedWrites::default();
            cw.record("card.create", &proj_card, "local");
            let mut base_snap = world.client_merged_snapshot()?;
            cw.reconcile(&mut base_snap);
            ensure!(
                base_snap
                    .cards
                    .iter()
                    .find(|c| c.id == proj_cid)
                    .is_some_and(|c| c.title == "Shadow UI Legacy Assignee Card"),
                "CommittedWrites card.create projection lost title"
            );

            let updated_card = world.client_call(
                "card.update",
                canban_ui::with_ui_projection(
                    "card.update",
                    json!({
                        "card_id": proj_cid,
                        "revision": proj_rev,
                        "title": "Shadow UI Updated Title",
                        "assignee": "reviewer",
                    }),
                ),
                Some(&pid_local),
            )?;
            ensure!(
                updated_card.get("assignee").is_none(),
                "Legacy assignee must not persist on card.update: {updated_card}"
            );
            oracle.record_ui_write_receipt(PRIMARY_CLIENT, "card.update", "local", &updated_card);
            cw.record("card.update", &updated_card, "local");
            cw.reconcile(&mut base_snap);
            ensure!(
                base_snap
                    .cards
                    .iter()
                    .find(|c| c.id == proj_cid)
                    .is_some_and(|c| c.title == "Shadow UI Updated Title"),
                "CommittedWrites card.update projection lost updated title"
            );

            // `default_card_terminal` prioritizes working/running Agent (`reviewer` fixture) over shell & idle `developer` fixture.
            let mut tab_snap = Snapshot {
                projects: base_snap.projects.clone(),
                cards: vec![serde_json::from_value(json!({
                    "id": "sim-tab-card",
                    "project_id": pid_local,
                    "number": 900,
                    "title": "Tab Ranking Card",
                    "body": "",
                    "stage": "review",
                    "assignee": "developer",
                    "revision": 1,
                    "created_at": 1
                }))?],
                terminals: serde_json::from_value(json!([
                    {
                        "id": "sim-tab-shell",
                        "number": 1,
                        "origin_card_id": "sim-tab-card",
                        "runtime": { "core_id": "core", "state": "running", "connection": "connected", "terminal": "pty-s" },
                        "created_at": 1
                    },
                    {
                        "id": "sim-tab-card:developer",
                        "conversation_id": "sim-tab-card:developer",
                        "number": 2,
                        "origin_card_id": "sim-tab-card",
                        "runtime": { "core_id": "core", "state": "finished", "connection": "disconnected" },
                        "agent": {
                            "id": "sim-tab-card:developer",
                            "card_id": "sim-tab-card",
                            "project_id": pid_local,
                            "number": 2,
                            "profile": { "id": "developer", "name": "Developer", "provider": "codex", "command": ["codex"] },
                            "prompt": "dev",
                            "state": "completed",
                            "core_id": "core",
                            "created_at": 2
                        },
                        "created_at": 2
                    },
                    {
                        "id": "sim-tab-card:reviewer",
                        "conversation_id": "sim-tab-card:reviewer",
                        "number": 3,
                        "origin_card_id": "sim-tab-card",
                        "runtime": { "core_id": "core", "state": "running", "connection": "connected", "terminal": "pty-r", "agent_status": "working" },
                        "agent": {
                            "id": "sim-tab-card:reviewer",
                            "card_id": "sim-tab-card",
                            "project_id": pid_local,
                            "number": 3,
                            "profile": { "id": "reviewer", "name": "Reviewer", "provider": "claude", "command": ["claude"] },
                            "prompt": "review",
                            "state": "running",
                            "connection_state": "connected",
                            "core_id": "core",
                            "terminal": "pty-r",
                            "created_at": 3
                        },
                        "created_at": 3
                    }
                ]))?,
                ..Default::default()
            };
            ensure!(
                canban_ui::terminals::default_card_terminal(&tab_snap, "sim-tab-card", None)
                    .as_deref()
                    == Some("sim-tab-card:reviewer"),
                "Expected default_card_terminal to prefer working reviewer fixture over shell & idle developer fixture"
            );
            ensure!(
                canban_ui::terminals::default_card_terminal(
                    &tab_snap,
                    "sim-tab-card",
                    Some("sim-tab-shell"),
                )
                .as_deref()
                    == Some("sim-tab-shell"),
                "Expected default_card_terminal to honor still-live recent tab override"
            );
            // When the running reviewer fixture finishes, live shell falls ahead of non-live idle history.
            tab_snap.terminals.pop();
            ensure!(
                canban_ui::terminals::default_card_terminal(&tab_snap, "sim-tab-card", None)
                    .as_deref()
                    == Some("sim-tab-shell")
            );
        }
        world.hit("client_pages.ui_event_batch_checked");

        // =========================================================================
        // 10. Comment Views/Projection, `activity.record`, `insights.activity`,
        //     `insights.activity_buckets` Parity & Persistence across Restart,
        //     `insights.events` Filtering, and Cardless Event Pruning.
        // =========================================================================
        {
            // Close prior standalone shells from section 8 so agent-work tracking starts clean.
            for sh_id in [&id_plain, &id_claude, &id_agy] {
                let _ = world.client_call(
                    "terminal.close",
                    json!({ "terminal_id": sh_id }),
                    Some(&pid_local),
                )?;
            }
            world.advance(Duration::from_millis(200))?;

            // 10a. Comment receipt projection vs `view: "full"`, `kinds`/`fields` paging, and
            //      preserving raw stored event fields (`e.message == e.data["body"]`).
            let c_views = world.client_call(
                "card.create",
                json!({
                    "view": "full",
                    "project_id": pid_local,
                    "title": "Comment Views Card",
                    "body": "projection check",
                }),
                Some(&pid_local),
            )?;
            let cid_views = c_views["id"].as_str().unwrap().to_owned();
            let views_card_rev = c_views["revision"].as_u64().unwrap();
            for n in 0..5u64 {
                let p = json!({
                    "card_id": cid_views,
                    "body": format!("unique comment {n}"),
                    "mentions": [],
                    "request_key": format!("views-cmt-{seed}-{n}"),
                });
                let receipt = world.client_call("comment.add", p.clone(), Some(&pid_local))?;
                ensure!(
                    receipt.get("body").is_none()
                        && receipt.get("message").is_none()
                        && receipt["card_revision"] == views_card_rev,
                    "Default comment.add receipt leaked body/message or wrong card_revision: {receipt}"
                );
                let mut full_req = p;
                full_req["view"] = json!("full");
                let full_resp = world.client_call("comment.add", full_req, Some(&pid_local))?;
                let expected_body = format!("unique comment {n}");
                ensure!(
                    full_resp["id"] == receipt["id"]
                        && full_resp["body"] == expected_body
                        && full_resp.get("message").is_none()
                        && full_resp["data"].get("body").is_none(),
                    "Replayed view=full comment.add projection mismatch: {full_resp}"
                );
                ensure!(
                    serde_json::to_string(&full_resp)?
                        .matches(&expected_body)
                        .count()
                        == 1,
                    "view=full comment must not duplicate body text"
                );
                let typed: Event = serde_json::from_value(full_resp)?;
                ensure!(typed.message == expected_body);
            }
            let mut after_seq = 0u64;
            let mut paged_cmts = Vec::new();
            loop {
                let page = world.client_call(
                    "timeline.list",
                    json!({
                        "card_id": cid_views,
                        "kinds": ["comment.created"],
                        "after_sequence": after_seq,
                        "limit": 2,
                    }),
                    Some(&pid_local),
                )?;
                for ev in page["events"].as_array().unwrap() {
                    ensure!(
                        ev["kind"] == "comment.created" && ev.get("message").is_none(),
                        "kinds-filtered timeline event mismatch: {ev}"
                    );
                    paged_cmts.push(ev["id"].clone());
                }
                after_seq = page["last_sequence"].as_u64().unwrap();
                if page["next_cursor"].is_null() {
                    break;
                }
                ensure!(page["next_cursor"] == after_seq);
            }
            ensure!(paged_cmts.len() == 5);
            let empty_kinds = world.client_call(
                "timeline.list",
                json!({ "card_id": cid_views, "kinds": ["never.matches"] }),
                Some(&pid_local),
            )?;
            ensure!(
                empty_kinds["events"] == json!([]) && empty_kinds["last_sequence"] == after_seq
            );
            let selected_fields = world.client_call(
                "timeline.list",
                json!({ "card_id": cid_views, "fields": ["id"], "limit": 1 }),
                Some(&pid_local),
            )?;
            ensure!(
                selected_fields["last_sequence"].as_u64().is_some()
                    && selected_fields["events"][0].as_object().unwrap().len() == 1
            );
            {
                let stored_cmts: Vec<_> = world
                    .server("local-server")
                    .unwrap()
                    .events()?
                    .into_iter()
                    .filter(|e| e.card_id == cid_views && e.kind == "comment.created")
                    .collect();
                ensure!(
                    stored_cmts.len() == 5
                        && stored_cmts
                            .iter()
                            .all(|e| e.message == e.data["body"].as_str().unwrap_or("")),
                    "Stored comment.created events must retain message == data.body"
                );
            }

            // 10b. `activity.record`, real virtual-time open & closed agent work,
            //      `insights.activity`, `insights.activity_buckets` exact parity & restart persistence.
            let dir_local2 = world.project_dir("local-insights-2")?;
            let p_local2 = world.client_call(
                "project.create",
                json!({ "host_id": "local", "name": "Local Insights 2", "directory": dir_local2 }),
                None,
            )?;
            let pid_local2 = p_local2["id"].as_str().unwrap().to_owned();

            // Apply a simple manual agent workflow on `pid_local` to launch a real AgentRun.
            let ins_sources = world.client_call(
                "workflow.sources",
                json!({ "project_id": pid_local }),
                Some(&pid_local),
            )?;
            let ins_wf = r#"schema: 12
id: insights-agent-flow
name: Insights Agent Flow
workspace:
  create_worktree: false
  sync_base: false
on:
  start:
    event: manual
    start_at: work
steps:
  - id: work
    uses: agent
    with:
      profile: developer
      instruction: Work for insights activity verification
    next: done
  - id: done
    uses: complete
"#;
            let _ = world.client_call(
                "workflow.apply",
                json!({
                    "project_id": pid_local,
                    "revision": ins_sources["revision"],
                    "sources": [{ "filename": "insights-agent.yaml", "source": ins_wf }],
                }),
                Some(&pid_local),
            )?;

            // Start a standalone manual `codex` shell on `pid_local2` and record a 10s closed burst.
            let sh_codex = world.client_call(
                "terminal.create",
                json!({ "project_id": pid_local2, "name": "Manual Codex", "cwd": dir_local2 }),
                Some(&pid_local2),
            )?;
            let id_codex = sh_codex["id"].as_str().unwrap().to_owned();
            let addr_codex = sh_codex["runtime"]["terminal"].as_str().unwrap().to_owned();
            let local_herdr = world.herdr("local-server").unwrap();
            local_herdr.set_foreground(
                &addr_codex,
                Some(json!({ "pid": 401, "name": "codex", "argv": ["codex"], "cwd": dir_local2 })),
            );
            local_herdr.set_status_detailed(
                &addr_codex,
                json!({ "state": "working", "app": "codex" }),
                Some(1),
            );
            world.advance(Duration::from_secs(10))?;
            local_herdr.set_status_detailed(
                &addr_codex,
                json!({ "state": "idle", "app": "codex" }),
                Some(1),
            );
            world.advance(Duration::from_millis(500))?;

            // Launch a workflow `developer` agent on `cid_views` (`pid_local`) and keep it OPEN working!
            let _ = world.client_call(
                "workflow.start",
                json!({
                    "workflow_id": "insights-agent-flow",
                    "card_id": cid_views,
                    "entry": "start",
                    "request_key": format!("ins-wf-start-{seed}"),
                }),
                Some(&pid_local),
            )?;
            world.wait_until(10_000, |w| {
                let snap = w.server("local-server").unwrap().snapshot()?;
                Ok(snap.workflow_runs.iter().any(|r| {
                    r.card_id.as_deref() == Some(cid_views.as_str()) && r.state == "completed"
                }))
            })?;
            world.advance(Duration::from_secs(12))?;

            let now_ts = world.server("local-server").unwrap().now_ms();
            let day_end = now_ts - 2_000;
            let day_start = day_end - 8 * 3_600_000;

            // Validation rejections for `activity.record`.
            let too_many: Vec<Value> = (0..201u64)
                .map(|i| {
                    json!({
                        "start_ms": day_start + i,
                        "end_ms": day_start + i + 100,
                        "lane": "other",
                        "page": "board",
                    })
                })
                .collect();
            ensure!(
                world
                    .client_call(
                        "activity.record",
                        json!({ "segments": too_many }),
                        Some(&pid_local)
                    )
                    .is_err()
            );
            ensure!(
                world
                    .client_call(
                        "activity.record",
                        json!({ "segments": [{ "start_ms": day_start + 500, "end_ms": day_start + 500, "lane": "card", "page": "card" }] }),
                        Some(&pid_local),
                    )
                    .is_err()
            );
            ensure!(
                world
                    .client_call(
                        "activity.record",
                        json!({ "segments": [{ "start_ms": day_start, "end_ms": day_start + 12 * 3_600_000 + 1, "lane": "card", "page": "card" }] }),
                        Some(&pid_local),
                    )
                    .is_err()
            );
            ensure!(
                world
                    .client_call(
                        "activity.record",
                        json!({ "segments": [{ "start_ms": now_ts, "end_ms": now_ts + 120_000, "lane": "card", "page": "card" }] }),
                        Some(&pid_local),
                    )
                    .is_err()
            );
            ensure!(
                world
                    .client_call(
                        "activity.record",
                        json!({ "segments": [{ "start_ms": day_start, "end_ms": day_start + 10_000, "lane": "bogus", "page": "card" }] }),
                        Some(&pid_local),
                    )
                    .is_err()
            );

            // Record valid dwell segments: straddling day_start, fully inside pid_local2,
            // straddling day_end, and fully outside after day_end.
            let rec_res = world.client_call(
                "activity.record",
                json!({
                    "segments": [
                        {
                            "start_ms": day_start - 30_000,
                            "end_ms": day_start + 90_000,
                            "lane": "card",
                            "page": "card",
                            "project_id": pid_local,
                            "card_id": cid_local,
                        },
                        {
                            "start_ms": day_start + 300_000,
                            "end_ms": day_start + 480_000,
                            "lane": "terminal",
                            "page": "terminals",
                            "project_id": pid_local2,
                            "terminal_id": id_codex,
                        },
                        {
                            "start_ms": day_end - 45_000,
                            "end_ms": day_end + 30_000,
                            "lane": "other",
                            "page": "board",
                        },
                        {
                            "start_ms": day_end + 10_000,
                            "end_ms": day_end + 40_000,
                            "lane": "card",
                            "page": "card",
                            "project_id": pid_local,
                            "card_id": cid_local,
                        },
                    ]
                }),
                Some(&pid_local),
            )?;
            ensure!(rec_res["recorded"] == 4);

            // Validation rejections for `insights.activity` and `insights.activity_buckets`.
            ensure!(
                world
                    .client_call(
                        "insights.activity",
                        json!({ "from_ms": day_start, "to_ms": day_start + 9 * 24 * 3_600_000 }),
                        Some(&pid_local),
                    )
                    .is_err()
            );
            ensure!(
                world
                    .client_call(
                        "insights.activity_buckets",
                        json!({ "boundaries": [day_start] }),
                        Some(&pid_local),
                    )
                    .is_err()
            );
            ensure!(
                world
                    .client_call(
                        "insights.activity_buckets",
                        json!({ "boundaries": [day_start + 100, day_start + 100] }),
                        Some(&pid_local),
                    )
                    .is_err()
            );

            let aggregate_window = |segments: &[ActivitySegment],
                                    win_from: u64,
                                    win_to: u64|
             -> ActivityBucket {
                let mut dwell = DwellBucketTotals::default();
                let mut agent_ms = 0u64;
                let mut by_project: BTreeMap<String, ProjectActivityTotals> = BTreeMap::new();
                let mut by_agent_map: BTreeMap<(String, String, String), u64> = BTreeMap::new();
                for seg in segments {
                    let dur = seg
                        .end_ms
                        .min(win_to)
                        .saturating_sub(seg.start_ms.max(win_from));
                    if dur == 0 {
                        continue;
                    }
                    let pid_key = seg.project_id.as_deref().filter(|s| !s.is_empty());
                    match (&seg.kind, &seg.data) {
                        (ActivityKind::Dwell, ActivityDetail::Dwell(d)) => {
                            match d.lane {
                                DwellLane::Card => dwell.card += dur,
                                DwellLane::Terminal => dwell.terminal += dur,
                                DwellLane::Other => dwell.other += dur,
                            }
                            if let Some(p) = pid_key {
                                by_project.entry(p.to_owned()).or_default().dwell_ms += dur;
                            }
                        }
                        (ActivityKind::Agent, ActivityDetail::Agent(a)) => {
                            agent_ms += dur;
                            if let Some(p) = pid_key {
                                by_project.entry(p.to_owned()).or_default().agent_ms += dur;
                            }
                            *by_agent_map
                                .entry((a.profile_id.clone(), a.provider.clone(), a.model.clone()))
                                .or_default() += dur;
                        }
                        _ => {}
                    }
                }
                let mut by_agent: Vec<AgentBucketStat> = by_agent_map
                    .into_iter()
                    .map(|((profile_id, provider, model), ms)| AgentBucketStat {
                        profile_id,
                        provider,
                        model,
                        ms,
                    })
                    .collect();
                by_agent.sort_by(|a, b| {
                    b.ms.cmp(&a.ms)
                        .then_with(|| a.profile_id.cmp(&b.profile_id))
                        .then_with(|| a.provider.cmp(&b.provider))
                        .then_with(|| a.model.cmp(&b.model))
                });
                ActivityBucket {
                    start_ms: win_from,
                    end_ms: win_to,
                    dwell,
                    agent_ms,
                    by_project,
                    by_agent,
                }
            };

            // Unscoped parity check: closed manual codex + clipped dwell!
            let act_unscoped = world.client_call(
                "insights.activity",
                json!({ "from_ms": day_start, "to_ms": day_end }),
                Some(&pid_local),
            )?;
            let segs_unscoped: Vec<ActivitySegment> =
                serde_json::from_value(act_unscoped["segments"].clone())?;
            let closed_manual = segs_unscoped
                .iter()
                .find(|s| {
                    s.kind == ActivityKind::Agent
                        && !s.open
                        && s.terminal_id.as_deref() == Some(id_codex.as_str())
                })
                .context("Expected closed manual codex agent segment in insights.activity")?;
            let manual_info = closed_manual.agent_data().unwrap();
            ensure!(
                manual_info.profile_id == "manual"
                    && manual_info.provider == "codex"
                    && manual_info.manual
                    && closed_manual.duration_ms() >= 9_000,
                "Closed manual agent metadata/duration mismatch: {closed_manual:?}"
            );

            let buckets_unscoped_res = world.client_call(
                "insights.activity_buckets",
                json!({ "boundaries": [day_start, day_end] }),
                Some(&pid_local),
            )?;
            let buckets_unscoped: Vec<ActivityBucket> =
                serde_json::from_value(buckets_unscoped_res["buckets"].clone())?;
            ensure!(buckets_unscoped.len() == 1);
            let expected_unscoped = aggregate_window(&segs_unscoped, day_start, day_end);
            ensure!(
                expected_unscoped.dwell == buckets_unscoped[0].dwell
                    && expected_unscoped.agent_ms == buckets_unscoped[0].agent_ms
                    && expected_unscoped.by_project == buckets_unscoped[0].by_project
                    && expected_unscoped.by_agent == buckets_unscoped[0].by_agent,
                "Unscoped insights.activity vs insights.activity_buckets parity mismatch: expected={expected_unscoped:?} actual={:?}",
                buckets_unscoped[0]
            );
            ensure!(
                buckets_unscoped[0].dwell.card == 90_000
                    && buckets_unscoped[0].dwell.terminal == 180_000
                    && buckets_unscoped[0].dwell.other == 45_000
                    && buckets_unscoped[0].agent_ms >= 9_000,
                "Unscoped bucket totals mismatch: {:?}",
                buckets_unscoped[0]
            );

            // Multi-bucket split boundary check across [day_start, day_start + 30_000, day_end].
            let split_res = world.client_call(
                "insights.activity_buckets",
                json!({
                    "boundaries": [day_start, day_start + 30_000, day_end],
                    "project_id": pid_local,
                }),
                Some(&pid_local),
            )?;
            let split_buckets: Vec<ActivityBucket> =
                serde_json::from_value(split_res["buckets"].clone())?;
            ensure!(
                split_buckets.len() == 2
                    && split_buckets[0].dwell.card == 30_000
                    && split_buckets[0].dwell.terminal == 0
                    && split_buckets[1].dwell.card == 60_000,
                "Split bucket math mismatch: {split_buckets:?}"
            );

            // Project-scoped parity check on `pid_local`.
            let act_scoped = world.client_call(
                "insights.activity",
                json!({ "from_ms": day_start, "to_ms": day_end, "project_id": pid_local }),
                Some(&pid_local),
            )?;
            let segs_scoped: Vec<ActivitySegment> =
                serde_json::from_value(act_scoped["segments"].clone())?;
            let buckets_scoped_res = world.client_call(
                "insights.activity_buckets",
                json!({ "boundaries": [day_start, day_end], "project_id": pid_local }),
                Some(&pid_local),
            )?;
            let buckets_scoped: Vec<ActivityBucket> =
                serde_json::from_value(buckets_scoped_res["buckets"].clone())?;
            let expected_scoped = aggregate_window(&segs_scoped, day_start, day_end);
            ensure!(
                expected_scoped.dwell == buckets_scoped[0].dwell
                    && expected_scoped.agent_ms == buckets_scoped[0].agent_ms
                    && expected_scoped.by_project == buckets_scoped[0].by_project
                    && expected_scoped.by_agent == buckets_scoped[0].by_agent
                    && buckets_scoped[0].dwell.card == 90_000
                    && buckets_scoped[0].dwell.terminal == 0,
                "Project-scoped parity mismatch: expected={expected_scoped:?} actual={:?}",
                buckets_scoped[0]
            );

            // Gracefully stop & bounce `local-server` to verify activity persistence!
            // (`cid_views` already emitted `execution.reported` on Bot ACP completion.)
            let expected_persisted_agent_ms = buckets_unscoped[0].agent_ms;
            world.stop_server_graceful("local-server")?;
            world.bounce_server("local-server")?;
            world.heal_and_quiesce(15_000)?;

            // Verify dwell & closed agent segments persisted accurately across server restart!
            let post_bounce_buckets: Vec<ActivityBucket> = serde_json::from_value(
                world.client_call(
                    "insights.activity_buckets",
                    json!({ "boundaries": [day_start, day_end] }),
                    Some(&pid_local),
                )?["buckets"]
                    .clone(),
            )?;
            ensure!(
                post_bounce_buckets[0].dwell == buckets_unscoped[0].dwell
                    && post_bounce_buckets[0].agent_ms == expected_persisted_agent_ms,
                "Activity buckets drifted across graceful restart: before={:?} after={:?}",
                buckets_unscoped[0],
                post_bounce_buckets[0]
            );

            // 10c. `insights.events`: filters kinds, strips `message` and non-whitelisted `data` keys,
            //      and excludes cardless events!
            let views_rev_now = world
                .server("local-server")
                .unwrap()
                .snapshot()?
                .cards
                .iter()
                .find(|c| c.id == cid_views)
                .unwrap()
                .revision;
            let _ = world.client_call(
                "card.update",
                json!({
                    "card_id": cid_views,
                    "revision": views_rev_now,
                    "title": "Comment Views Card (edited)",
                }),
                Some(&pid_local),
            )?;
            // Emit real cardless GitHub events on `pid_local2` for both 10c (`insights.events`) and 10d (pruning).
            let prune_repo = "acme/prune-sim";
            world.github.add_repo(prune_repo, 6006, "main");
            world.github.upsert_issue(
                prune_repo,
                SimIssue {
                    number: 1,
                    title: "Old cardless 1".into(),
                    body: String::new(),
                    state: "open".into(),
                    author: "alice".into(),
                    labels: Vec::new(),
                    updated_at: "2023-01-01T00:00:00Z".into(),
                    is_pr: false,
                    draft: false,
                    merged: false,
                    head_sha: String::new(),
                    head_ref: String::new(),
                    base_ref: String::new(),
                    check_conclusion: None,
                },
            );
            world.github.upsert_issue(
                prune_repo,
                SimIssue {
                    number: 2,
                    title: "Old cardless pending".into(),
                    body: String::new(),
                    state: "open".into(),
                    author: "alice".into(),
                    labels: Vec::new(),
                    updated_at: "2023-01-01T00:01:00Z".into(),
                    is_pr: false,
                    draft: false,
                    merged: false,
                    head_sha: String::new(),
                    head_ref: String::new(),
                    base_ref: String::new(),
                    check_conclusion: None,
                },
            );
            let _ = world.client_call(
                "project.github",
                json!({
                    "project_id": pid_local2,
                    "repository": prune_repo,
                    "intake": "off",
                    "pr_intake": "off",
                }),
                Some(&pid_local2),
            )?;
            // Register a consumer subscription so `github_event_refresh` polls repo issues -> cardless events!
            let _ = world.client_call(
                "subscription.save",
                json!({
                    "subscription_id": "sub-prune-consumer",
                    "revision": 0,
                    "selector": { "types": ["github.issue.discovered"] },
                    "target": { "type": "consumer" },
                    "enabled": true,
                }),
                Some(&pid_local2),
            )?;
            let _ = world.client_call(
                "github.sync",
                json!({ "project_id": pid_local2 }),
                Some(&pid_local2),
            )?;
            world.wait_until(10_000, |w| {
                let evs = w.server("local-server").unwrap().events()?;
                Ok(evs
                    .iter()
                    .filter(|e| {
                        e.card_id.is_empty()
                            && e.kind == "github.issue.discovered"
                            && e.data["repository"] == prune_repo
                    })
                    .count()
                    >= 2)
            })?;

            let ins_ev_res = world.client_call(
                "insights.events",
                json!({ "project_id": pid_local }),
                Some(&pid_local),
            )?;
            let ins_events: Vec<Event> = serde_json::from_value(ins_ev_res["events"].clone())?;
            ensure!(
                ins_events.iter().all(|e| !e.card_id.is_empty())
                    && ins_events.iter().all(|e| e.message.is_empty())
                    && !ins_events.iter().any(|e| e.kind == "card.updated")
                    && !ins_events
                        .iter()
                        .any(|e| e.kind == "github.issue.discovered"),
                "insights.events leaked cardless/prose/non-insights events"
            );
            let rep_ev = ins_events
                .iter()
                .find(|e| e.card_id == cid_views && e.kind == "execution.reported")
                .context("execution.reported missing from insights.events")?;
            ensure!(
                rep_ev.data["state"] == json!("completed") && rep_ev.data.get("path").is_none(),
                "insights.events execution.reported data filtering mismatch: {:?}",
                rep_ev.data
            );

            // 10d. Real virtual-time cardless event pruning (`CARDLESS_RETENTION_MS` = 7 days):
            //      preserves journal `highwater`, events with pending `EventDelivery`, recent
            //      cardless events, and card-bound events while pruning consumed old cardless events!
            let (ev_old_id, ev_pending_id, hw_before) = {
                let srv = world.server("local-server").unwrap();
                let evs = srv.events()?;
                let mut old_cardless: Vec<Event> = evs
                    .into_iter()
                    .filter(|e| {
                        e.card_id.is_empty()
                            && e.kind == "github.issue.discovered"
                            && e.data["repository"] == prune_repo
                    })
                    .collect();
                old_cardless.sort_by_key(|e| e.data["number"].as_u64().unwrap_or(0));
                ensure!(old_cardless.len() == 2);
                let old_id = old_cardless[0].id.clone();
                let pend_id = old_cardless[1].id.clone();
                // Wait until consumer deliveries exist for both, ack ONLY `old_id`, leaving
                // `pend_id`'s consumer delivery `pending`!
                // [B-ORACLE] Read local journal highwater before cardless pruning.
                let ev_list = srv.call("event.list", json!({ "after": 0, "limit": 500 }))?;
                let hw = ev_list["highwater"].as_u64().unwrap();
                (old_id, pend_id, hw)
            };
            // Wait for consumer deliveries to be created, then ack `ev_old_id` so ONLY `ev_pending_id` stays pending.
            world.wait_until(5_000, |w| {
                // [B-ORACLE] Poll local delivery ledger inside immutable wait_until closure.
                let delivs: Vec<EventDelivery> =
                    serde_json::from_value(w.server("local-server").unwrap().call(
                        "subscription.deliveries",
                        json!({ "subscription_id": "sub-prune-consumer" }),
                    )?)?;
                Ok(delivs.iter().any(|d| d.event_id == ev_old_id)
                    && delivs.iter().any(|d| d.event_id == ev_pending_id))
            })?;
            let old_deliv_id = format!("sub-prune-consumer:{ev_old_id}");
            let _ = world.client_call(
                "subscription.ack",
                json!({ "delivery_id": old_deliv_id }),
                Some(&pid_local2),
            )?;

            // Advance `local-server` virtual clock by 8 days (> 7d `CARDLESS_RETENTION_MS`) and emit
            // a Herdr heartbeat + a brand-new recent cardless event #3 so `pump_at_with_prune_state` runs!
            world.servers["local-server"]
                .clock
                .jump_ms(8 * 24 * 60 * 60 * 1_000);
            world.herdr("local-server").unwrap().emit_heartbeat();
            world.github.upsert_issue(
                prune_repo,
                SimIssue {
                    number: 3,
                    title: "Recent cardless 3".into(),
                    body: String::new(),
                    state: "open".into(),
                    author: "alice".into(),
                    labels: Vec::new(),
                    updated_at: "2026-06-01T00:10:00Z".into(),
                    is_pr: false,
                    draft: false,
                    merged: false,
                    head_sha: String::new(),
                    head_ref: String::new(),
                    base_ref: String::new(),
                    check_conclusion: None,
                },
            );
            let _ = world.client_call(
                "github.sync",
                json!({ "project_id": pid_local2 }),
                Some(&pid_local2),
            )?;
            world.wait_until(10_000, |w| {
                let evs = w.server("local-server").unwrap().events()?;
                Ok(!evs.iter().any(|e| e.id == ev_old_id)
                    && evs.iter().any(|e| {
                        e.card_id.is_empty()
                            && e.data["repository"] == prune_repo
                            && e.data["number"] == 3
                    }))
            })?;
            {
                let srv = world.server("local-server").unwrap();
                // [B-ORACLE] Read local journal highwater after cardless pruning.
                let hw_after =
                    srv.call("event.list", json!({ "after": 0, "limit": 1 }))?["highwater"]
                        .as_u64()
                        .unwrap();
                ensure!(
                    hw_after >= hw_before,
                    "Journal highwater decreased after cardless pruning: {hw_after} < {hw_before}"
                );
                let remaining = srv.events()?;
                ensure!(
                    !remaining.iter().any(|e| e.id == ev_old_id),
                    "Consumed old cardless event must be pruned"
                );
                ensure!(
                    remaining.iter().any(|e| e.id == ev_pending_id),
                    "Old cardless event with pending delivery must NOT be pruned"
                );
                ensure!(
                    remaining.iter().any(|e| {
                        e.card_id.is_empty()
                            && e.data["repository"] == prune_repo
                            && e.data["number"] == 3
                    }),
                    "Recent cardless event must NOT be pruned"
                );
                ensure!(
                    remaining.iter().any(|e| e.card_id == cid_views),
                    "Card-bound events must NEVER be pruned by cardless pruning"
                );
            }
            // Ack the remaining pending consumer delivery and close manual shell cleanly.
            let _ = world.client_call(
                "subscription.ack",
                json!({ "delivery_id": format!("sub-prune-consumer:{ev_pending_id}") }),
                Some(&pid_local2),
            )?;
            let _ = world.client_call(
                "terminal.close",
                json!({ "terminal_id": id_codex }),
                Some(&pid_local2),
            )?;
            world.hit("client_pages.insights_and_activity");
        }

        // 13. Remote `last_project` desktop preference persistence & deferred UI restore.
        {
            // Both unqualified remote IDs (non-colliding) and qualified remote IDs (colliding with
            // local) must be accepted by the local AppServer.
            let saved_remote_unqualified = world.client_call(
                "utilities.configure",
                json!({ "host_id": "local", "last_project": pid_a }),
                None,
            )?;
            ensure!(
                saved_remote_unqualified["preferences"]["last_project"].as_str()
                    == Some(pid_a.as_str()),
                "local AppServer must accept non-colliding remote last_project IDs: {saved_remote_unqualified}"
            );
            let qualified_remote_pid = canban_types::qualify_host_id("remote-a", &pid_local);
            let saved_remote_qualified = world.client_call(
                "utilities.configure",
                json!({ "host_id": "local", "last_project": qualified_remote_pid }),
                None,
            )?;
            ensure!(
                saved_remote_qualified["preferences"]["last_project"].as_str()
                    == Some(qualified_remote_pid.as_str()),
                "local AppServer must accept qualified remote last_project IDs: {saved_remote_qualified}"
            );
            let fetched_state =
                world.client_call("utilities.state", json!({ "host_id": "local" }), None)?;
            ensure!(
                fetched_state["preferences"]["last_project"].as_str()
                    == Some(qualified_remote_pid.as_str()),
                "utilities.state must reflect saved remote last_project: {fetched_state}"
            );

            // Reject empty, control-char, oversized, and malformed `host::` IDs.
            let oversized = format!("host::remote-a::{}", "x".repeat(520));
            for invalid in [
                "",
                "bad\nid",
                "host::no-separator",
                "host::local::abc",
                "host::::abc",
                "host::remote-a::",
                "host::remote-a::host::remote-b::abc",
                "host::remote-a::bad\nid",
                oversized.as_str(),
            ] {
                let err = world.client_call(
                    "utilities.configure",
                    json!({ "host_id": "local", "last_project": invalid }),
                    None,
                );
                ensure!(
                    err.is_err(),
                    "utilities.configure must reject invalid last_project {invalid:?}"
                );
            }

            // Local project ID and null clearing remain valid, then restore remote preference.
            let saved_local = world.client_call(
                "utilities.configure",
                json!({ "host_id": "local", "last_project": pid_local }),
                None,
            )?;
            ensure!(
                saved_local["preferences"]["last_project"].as_str() == Some(pid_local.as_str()),
                "local last_project must still save: {saved_local}"
            );
            let cleared = world.client_call(
                "utilities.configure",
                json!({ "host_id": "local", "last_project": Value::Null }),
                None,
            )?;
            ensure!(
                cleared["preferences"]["last_project"].is_null(),
                "null last_project must clear preference: {cleared}"
            );
            let re_saved = world.client_call(
                "utilities.configure",
                json!({ "host_id": "local", "last_project": pid_a }),
                None,
            )?;
            ensure!(
                re_saved["preferences"]["last_project"].as_str() == Some(pid_a.as_str()),
                "re-saving remote last_project must succeed: {re_saved}"
            );

            // Deferred UI restore: startup sees only local projects, waits while remote-a is
            // Connecting, and restores pid_a once remote-a connects with its merged snapshot.
            let merged_snap = world.client_merged_snapshot()?;
            let live_hosts = world.client_host_summaries();
            let local_only_projects: Vec<_> = merged_snap
                .projects
                .iter()
                .filter(|p| merged_snap.project_host(&p.id) == "local")
                .cloned()
                .collect();
            let fallback = restore_project_selection(&local_only_projects, Some(&pid_a))
                .context("local fallback project expected")?;
            ensure!(fallback != pid_a);
            let mut pending = PendingRemoteRestore::from_bootstrap(
                &local_only_projects,
                Some(&pid_a),
                Some(&fallback),
            );
            ensure!(
                pending.is_some(),
                "startup with missing remote saved_project must arm PendingRemoteRestore"
            );

            let connecting_hosts: Vec<_> = live_hosts
                .iter()
                .cloned()
                .map(|mut h| {
                    if h.id == "remote-a" {
                        h.connection = HostConnectionState::Connecting;
                    }
                    h
                })
                .collect();
            ensure!(
                PendingRemoteRestore::resolve(
                    &mut pending,
                    &fallback,
                    &local_only_projects,
                    &connecting_hosts,
                )
                .is_none()
                    && pending.is_some(),
                "PendingRemoteRestore must wait while remote host is still Connecting"
            );

            let restored_remote = PendingRemoteRestore::resolve(
                &mut pending,
                &fallback,
                &merged_snap.projects,
                &live_hosts,
            );
            ensure!(
                restored_remote.as_deref() == Some(pid_a.as_str()) && pending.is_none(),
                "PendingRemoteRestore must restore remote project once merged: {restored_remote:?}"
            );

            // Manual user switch before remote connects cancels deferred restore.
            let mut pending_manual = PendingRemoteRestore::from_bootstrap(
                &local_only_projects,
                Some(&pid_a),
                Some(&fallback),
            );
            ensure!(
                PendingRemoteRestore::resolve(
                    &mut pending_manual,
                    "user-picked-other",
                    &merged_snap.projects,
                    &live_hosts,
                )
                .is_none()
                    && pending_manual.is_none(),
                "manual user selection must cancel PendingRemoteRestore"
            );

            // Connected remote host missing a deleted project clears PendingRemoteRestore cleanly.
            let mut pending_deleted = PendingRemoteRestore::from_bootstrap(
                &local_only_projects,
                Some("host::remote-a::deleted-proj"),
                Some(&fallback),
            );
            ensure!(
                PendingRemoteRestore::resolve(
                    &mut pending_deleted,
                    &fallback,
                    &merged_snap.projects,
                    &live_hosts,
                )
                .is_none()
                    && pending_deleted.is_none(),
                "connected remote host without saved project must clear PendingRemoteRestore"
            );

            // Immediate bootstrap resolution when all hosts (or single local host) are already
            // connected and saved_project was deleted/archived: must NOT arm PendingRemoteRestore
            // so `selection::remember` is never suppressed until a second refresh.
            let single_local_host: Vec<_> =
                live_hosts.iter().filter(|h| h.is_local).cloned().collect();
            ensure!(
                PendingRemoteRestore::from_bootstrap_with_hosts(
                    &merged_snap.projects,
                    Some("deleted-unqualified-proj"),
                    Some(&fallback),
                    &live_hosts,
                )
                .is_none(),
                "all-connected multi-host bootstrap with deleted unqualified saved_project must clear immediately"
            );
            ensure!(
                PendingRemoteRestore::from_bootstrap_with_hosts(
                    &local_only_projects,
                    Some("deleted-single-host-proj"),
                    Some(&fallback),
                    &single_local_host,
                )
                .is_none(),
                "single-host bootstrap with deleted saved_project must clear immediately"
            );
            ensure!(
                PendingRemoteRestore::from_bootstrap_with_hosts(
                    &merged_snap.projects,
                    Some("host::remote-a::deleted-proj"),
                    Some(&fallback),
                    &live_hosts,
                )
                .is_none(),
                "all-connected bootstrap with deleted qualified saved_project must clear immediately"
            );
            ensure!(
                PendingRemoteRestore::from_bootstrap_with_hosts(
                    &local_only_projects,
                    Some(&pid_a),
                    Some(&fallback),
                    &connecting_hosts,
                )
                .is_some(),
                "bootstrap while remote-a is still Connecting must arm PendingRemoteRestore"
            );

            // Headless `selection::remember(ui)` DST verification: `snapshot_ready` +
            // `pending_remote_project` gating, in-flight async write coalescing, transient
            // error suppression + reconnect retry, and permanent error reporting.
            verify_selection_remember_coalescing(world.now_ms(), seed, &merged_snap)?;

            // Headless `utilities::init(ui)` + `handle_backend_events` DST regression:
            // reactive host tracking across project switches & snapshot arrival, cross-host
            // push filtering, push-vs-RPC race immunity, and active-host `resync` recovery.
            verify_usage_lifecycle_ui(world.now_ms(), seed, &merged_snap)?;

            // Cross-host archive blocker scoping: a remote configuration/merge/scheduled terminal
            // sharing the same raw project ID as a local project must ONLY block the remote host's
            // qualified project, never the local project.
            {
                let mut collision_snap = merged_snap.clone();
                let shared_raw_pid = pid_local.clone();
                let remote_shared_pid = canban_types::qualify_host_id("remote-a", &shared_raw_pid);
                if let Some(mut local_proj) = collision_snap
                    .projects
                    .iter()
                    .find(|p| p.id == shared_raw_pid)
                    .cloned()
                {
                    local_proj.id = remote_shared_pid.clone();
                    collision_snap.projects.push(local_proj);
                    collision_snap
                        .client
                        .entity_hosts
                        .insert(remote_shared_pid.clone(), "remote-a".into());
                }
                let remote_cfg_tid = format!("configuration:{shared_raw_pid}:sess-1");
                let remote_term: canban_types::TerminalEntry = serde_json::from_value(json!({
                    "id": remote_cfg_tid,
                    "conversation_id": null,
                    "number": 1,
                    "name": "Remote Config",
                    "runtime": {
                        "state": "running",
                        "connection": "connected",
                        "terminal": "term-remote-cfg"
                    },
                    "created_at": 1
                }))?;
                collision_snap.terminals.push(remote_term);
                collision_snap
                    .client
                    .entity_hosts
                    .insert(remote_cfg_tid, "remote-a".into());
                let baseline_local =
                    canban_ui::projects::active_blockers(&merged_snap, &shared_raw_pid);
                let local_blockers =
                    canban_ui::projects::active_blockers(&collision_snap, &shared_raw_pid);
                let remote_blockers =
                    canban_ui::projects::active_blockers(&collision_snap, &remote_shared_pid);
                ensure!(
                    local_blockers.live_terminals == baseline_local.live_terminals,
                    "remote terminal with colliding raw project ID must not block local archive: before={baseline_local:?} after={local_blockers:?}"
                );
                ensure!(
                    remote_blockers.live_terminals == 1,
                    "remote terminal must block its own remote project archive: {remote_blockers:?}"
                );
            }

            world.hit("client_pages.remote_last_project_preference");
        }

        // 14. Cross-host entity scoping: unified shared-ID remapping across terminals/sessions/
        //     batches/runs, `human_gate.terminal_id` & `event_subscriptions` remapping, qualified
        //     special-session recognition, workflow config lookup, column automation isolation,
        //     and `entries()` worktree host scoping.
        {
            let wf_snap = world.client_merged_snapshot()?;
            let base_proj = wf_snap
                .projects
                .first()
                .context("project expected in merged snapshot")?;
            let base_card = wf_snap
                .cards
                .first()
                .context("card expected in merged snapshot")?;
            let mut local_snap = Snapshot::default();
            let mut local_proj = base_proj.clone();
            local_proj.id = "p-shared".into();
            local_proj.name = "Shared Proj".into();
            local_proj.directory = "/shared/proj".into();
            local_snap.projects.push(local_proj);
            let mut local_card = base_card.clone();
            local_card.id = "c-shared".into();
            local_card.project_id = "p-shared".into();
            local_card.number = 1;
            local_card.title = "Local Shared Card".into();
            local_card.stage = "develop".into();
            local_card.human_gate = None;
            local_snap.cards.push(local_card);
            local_snap.worktrees.push(canban_types::ManagedWorktree {
                id: "wt-local".into(),
                project_id: "p-shared".into(),
                branch: "feat/local".into(),
                base_branch: "main".into(),
                base_commit: None,
                path: "/shared/wt".into(),
                directory: "/shared/proj".into(),
                created_at: 1,
            });
            local_snap.terminals.push(serde_json::from_value(json!({
                "id": "term-shared",
                "conversation_id": null,
                "number": 1,
                "name": "Local Term",
                "runtime": { "state": "running", "connection": "connected", "terminal": "pty-l1" },
                "created_at": 1
            }))?);
            local_snap
                .configuration_sessions
                .push(canban_types::ConfigurationSession {
                    id: "configuration:p-shared:workflows:claude".into(),
                    project_id: "p-shared".into(),
                    profile_id: "claude".into(),
                    provider_session_id: None,
                    generation: 1,
                    state: "finished".into(),
                    prompt: "local".into(),
                    error: None,
                });
            local_snap.merge_batches.push(canban_types::MergeBatch {
                id: "merge-queue:p-shared:b1".into(),
                project_id: "p-shared".into(),
                profile_id: "claude".into(),
                provider_session_id: None,
                thread_id: Some("thread:merge_batch:merge-queue:p-shared:b1".into()),
                target_branch: "main".into(),
                target_head: "abc".into(),
                strategy: Default::default(),
                sync_upstream: false,
                test_command: None,
                worktree: "/shared/wt-merge".into(),
                state: "completed".into(),
                failure_kind: None,
                conflict_card_number: None,
                conflict_files: Vec::new(),
                test_output: None,
                items: Vec::new(),
                prompt: String::new(),
                error: None,
                queued_at: None,
                started_at: None,
                crash_retry_count: 0,
                created_at: 1,
                updated_at: 1,
            });
            local_snap
                .chat_threads
                .push(canban_types::ChatThreadSummary {
                    id: "thread:merge_batch:merge-queue:p-shared:b1".into(),
                    owner: canban_types::ThreadOwner::Resource(canban_types::ResourceRef::new(
                        "merge_batch",
                        "merge-queue:p-shared:b1",
                        Some("p-shared".into()),
                    )),
                    scope_id: Some("p-shared".into()),
                    bot_id: None,
                    title: "Merge batch (#1)".into(),
                    acp_agent: None,
                    acp_model: None,
                    reasoning_effort: None,
                    orchestrator: None,
                    pinned: false,
                    archived: false,
                    last_message_at: 1,
                    last_sequence: 1,
                    last_read_sequence: 1,
                    created_at: 1,
                    last_preview: None,
                    unread_count: 0,
                    has_unread_error: false,
                    last_error: None,
                    active_acp_state: None,
                    active_orchestration: None,
                    external_channel: None,
                });
            let base_src = wf_snap
                .workflow_sources
                .iter()
                .find(|ws| ws.filename == "development.yaml")
                .context("default development.yaml workflow source expected")?;
            let base_rev = wf_snap
                .workflow_revisions
                .iter()
                .find(|wr| wr.id == base_src.revision_id)
                .context("default development.yaml workflow revision expected")?;
            let mut local_src = base_src.clone();
            local_src.host_id = "local".into();
            local_src.id = "ws-shared".into();
            local_src.project_id = "p-shared".into();
            local_src.workflow_id = "development".into();
            local_src.revision = 1;
            local_src.revision_id = "wr-shared".into();
            local_src.enabled = true;
            let mut local_rev = base_rev.clone();
            local_rev.host_id = "local".into();
            local_rev.id = "wr-shared".into();
            local_rev.project_id = "p-shared".into();
            local_rev.workflow_id = "development".into();
            local_rev.revision = 1;
            local_rev.definition.name = "Local Flow".into();
            local_snap.workflow_sources.push(local_src);
            local_snap.workflow_revisions.push(local_rev);
            local_snap
                .event_subscriptions
                .push(serde_json::from_value(json!({
                    "id": "sub-shared",
                    "revision": 1,
                    "selector": { "project_id": "p-shared", "column": "develop", "types": ["card.updated"] },
                    "target": { "type": "workflow", "workflow_id": "development", "entry": "develop", "card_id": "c-shared" },
                    "enabled": true,
                    "cursor": 0,
                    "created_at": 1
                }))?);
            local_snap.register_host_entities("local");

            let mut remote_snap = Snapshot::default();
            let mut remote_proj = base_proj.clone();
            remote_proj.id = "p-shared".into();
            remote_proj.name = "Shared Proj".into();
            remote_proj.directory = "/shared/proj".into();
            remote_snap.projects.push(remote_proj);
            let mut remote_card_src = base_card.clone();
            remote_card_src.id = "c-shared".into();
            remote_card_src.project_id = "p-shared".into();
            remote_card_src.number = 1;
            remote_card_src.title = "Remote Shared Card".into();
            remote_card_src.stage = "develop".into();
            remote_card_src.human_gate = Some(HumanGate {
                reason: "Approve".into(),
                next_stage: Some("review".into()),
                terminal_id: Some("term-shared".into()),
            });
            remote_snap.cards.push(remote_card_src);
            remote_snap.terminals.push(serde_json::from_value(json!({
                "id": "term-shared",
                "conversation_id": null,
                "number": 1,
                "name": "Remote Shared Term",
                "runtime": { "state": "running", "connection": "connected", "terminal": "pty-r1" },
                "created_at": 2
            }))?);
            // Remote special sessions whose IDs collide with local session/batch rows (not terminals)
            // plus a remote __global scheduled run + matching terminal.
            remote_snap
                .configuration_sessions
                .push(canban_types::ConfigurationSession {
                    id: "configuration:p-shared:workflows:claude".into(),
                    project_id: "p-shared".into(),
                    profile_id: "claude".into(),
                    provider_session_id: None,
                    generation: 2,
                    state: "running".into(),
                    prompt: "remote".into(),
                    error: None,
                });
            remote_snap.terminals.push(serde_json::from_value(json!({
                "id": "configuration:p-shared:workflows:claude",
                "conversation_id": null,
                "number": 2,
                "name": "Remote Config",
                "runtime": { "state": "running", "connection": "connected", "terminal": "pty-rcfg" },
                "created_at": 2
            }))?);
            remote_snap.merge_batches.push(canban_types::MergeBatch {
                id: "merge-queue:p-shared:b1".into(),
                project_id: "p-shared".into(),
                profile_id: "claude".into(),
                provider_session_id: None,
                thread_id: Some("thread:merge_batch:merge-queue:p-shared:b1".into()),
                target_branch: "main".into(),
                target_head: "def".into(),
                strategy: Default::default(),
                sync_upstream: false,
                test_command: None,
                worktree: "/shared/wt-merge".into(),
                state: "running".into(),
                failure_kind: None,
                conflict_card_number: None,
                conflict_files: Vec::new(),
                test_output: None,
                items: Vec::new(),
                prompt: String::new(),
                error: None,
                queued_at: None,
                started_at: None,
                crash_retry_count: 0,
                created_at: 2,
                updated_at: 2,
            });
            remote_snap
                .chat_threads
                .push(canban_types::ChatThreadSummary {
                    id: "thread:merge_batch:merge-queue:p-shared:b1".into(),
                    owner: canban_types::ThreadOwner::Resource(canban_types::ResourceRef::new(
                        "merge_batch",
                        "merge-queue:p-shared:b1",
                        Some("p-shared".into()),
                    )),
                    scope_id: Some("p-shared".into()),
                    bot_id: None,
                    title: "Merge batch (#2)".into(),
                    acp_agent: None,
                    acp_model: None,
                    reasoning_effort: None,
                    orchestrator: None,
                    pinned: false,
                    archived: false,
                    last_message_at: 2,
                    last_sequence: 1,
                    last_read_sequence: 1,
                    created_at: 2,
                    last_preview: None,
                    unread_count: 0,
                    has_unread_error: false,
                    last_error: None,
                    active_acp_state: Some(canban_types::AcpSessionState::Running),
                    active_orchestration: None,
                    external_channel: None,
                });
            remote_snap.terminals.push(serde_json::from_value(json!({
                "id": "merge-queue:p-shared:b1",
                "conversation_id": null,
                "number": 3,
                "name": "Remote Merge",
                "runtime": { "state": "running", "connection": "connected", "terminal": "pty-rmb" },
                "created_at": 2
            }))?);
            remote_snap.scheduled_runs.push(canban_types::ScheduledRun {
                host_id: String::new(),
                id: "scheduled:__global:r1".into(),
                schedule_id: "schedule:__global:wf:r1".into(),
                project_id: "__global".into(),
                workflow_id: "global:wf".into(),
                workflow_name: "Remote Global".into(),
                filename: "gc.yaml".into(),
                rule_id: "schedule".into(),
                cron: "0 * * * *".into(),
                number: 1,
                trigger_kind: "cron".into(),
                creates_card: false,
                card_id: None,
                card_number: None,
                workflow_run_id: None,
                start_step: None,
                current_step: None,
                profile_id: None,
                provider_session_id: None,
                terminal_id: Some("scheduled:__global:r1".into()),
                cwd: "/shared/proj".into(),
                state: "running".into(),
                summary: None,
                report_path: None,
                output_path: None,
                error: None,
                steps: Vec::new(),
                scheduled_at: 2,
                started_at: None,
                completed_at: None,
                close_requested_at: None,
                updated_at: 2,
            });
            remote_snap.terminals.push(serde_json::from_value(json!({
                "id": "scheduled:__global:r1",
                "conversation_id": null,
                "number": 4,
                "name": "Remote Global Sched",
                "runtime": { "state": "running", "connection": "connected", "terminal": "pty-rsched" },
                "created_at": 2
            }))?);
            let mut remote_src = base_src.clone();
            remote_src.host_id = "remote-a".into();
            remote_src.id = "ws-shared".into();
            remote_src.project_id = "p-shared".into();
            remote_src.workflow_id = "development".into();
            remote_src.revision = 1;
            remote_src.revision_id = "wr-shared".into();
            remote_src.enabled = true;
            let mut remote_rev = base_rev.clone();
            remote_rev.host_id = "remote-a".into();
            remote_rev.id = "wr-shared".into();
            remote_rev.project_id = "p-shared".into();
            remote_rev.workflow_id = "development".into();
            remote_rev.revision = 1;
            remote_rev.definition.name = "Remote Flow".into();
            remote_snap.workflow_sources.push(remote_src);
            remote_snap.workflow_revisions.push(remote_rev);
            remote_snap
                .event_subscriptions
                .push(serde_json::from_value(json!({
                    "id": "sub-shared",
                    "revision": 1,
                    "selector": { "project_id": "p-shared", "card_id": "c-shared", "column": "develop", "types": ["remote.custom_event"] },
                    "target": { "type": "workflow", "workflow_id": "development", "entry": "develop", "card_id": "c-shared" },
                    "enabled": true,
                    "cursor": 0,
                    "created_at": 2
                }))?);

            let remote_summary = world
                .client_host_summaries()
                .into_iter()
                .find(|h| h.id == "remote-a")
                .context("remote-a host summary expected")?;
            local_snap.merge_remote_snapshot(remote_snap, remote_summary);

            // 14a. Shared-ID alignment across terminals / sessions / merge batches / global runs.
            let q_cfg = "host::remote-a::configuration:p-shared:workflows:claude";
            let q_mb = "host::remote-a::merge-queue:p-shared:b1";
            let q_sched = "host::remote-a::scheduled:__global:r1";
            ensure!(
                local_snap
                    .configuration_sessions
                    .iter()
                    .any(|c| c.id == q_cfg)
                    && local_snap.terminals.iter().any(|t| t.id == q_cfg),
                "remote configuration session and its terminal must stay ID-aligned"
            );
            let q_mb_tid = "host::remote-a::thread:merge_batch:merge-queue:p-shared:b1";
            ensure!(
                local_snap
                    .merge_batches
                    .iter()
                    .any(|b| b.id == q_mb && b.thread_id.as_deref() == Some(q_mb_tid))
                    && local_snap.chat_threads.iter().any(|t| {
                        t.id == q_mb_tid
                            && matches!(
                                &t.owner,
                                canban_types::ThreadOwner::Resource(r)
                                    if r.kind == "merge_batch" && r.id == q_mb
                            )
                    })
                    && local_snap.terminals.iter().any(|t| t.id == q_mb),
                "remote merge batch, its thread_id, and its terminal must stay ID-aligned"
            );
            ensure!(
                local_snap.scheduled_runs.iter().any(|r| r.id == q_sched)
                    && local_snap.terminals.iter().any(|t| t.id == q_sched),
                "remote __global scheduled run and its terminal must stay ID-aligned"
            );

            // 14b. Card human_gate.terminal_id and event_subscriptions remapping.
            let remote_card = local_snap
                .cards
                .iter()
                .find(|c| c.id == "host::remote-a::c-shared")
                .context("qualified remote card expected")?;
            ensure!(
                remote_card
                    .human_gate
                    .as_ref()
                    .and_then(|g| g.terminal_id.as_deref())
                    == Some("host::remote-a::term-shared"),
                "remote card human_gate.terminal_id must be remapped on collision: {:?}",
                remote_card.human_gate
            );
            let remote_sub = local_snap
                .event_subscriptions
                .iter()
                .find(|sub| sub.id == "host::remote-a::sub-shared")
                .context("qualified remote event_subscription expected")?;
            ensure!(
                remote_sub.selector.project_id.as_deref() == Some("host::remote-a::p-shared")
                    && remote_sub.selector.card_id.as_deref() == Some("host::remote-a::c-shared")
                    && local_snap.host_of(&remote_sub.id) == "remote-a",
                "remote event_subscription refs/host must be remapped: {remote_sub:?}"
            );

            // 14c. Qualified special-session & automated-terminal recognition.
            for (tid, expected_kind) in [
                (q_cfg, canban_types::ManagedTerminalKind::Configuration),
                (q_mb, canban_types::ManagedTerminalKind::MergeQueue),
                (q_sched, canban_types::ManagedTerminalKind::Scheduled),
            ] {
                let term = local_snap
                    .terminals
                    .iter()
                    .find(|t| t.id == tid)
                    .context("qualified special terminal expected")?;
                ensure!(
                    term.is_special_session()
                        && term.managed_kind() == Some(expected_kind)
                        && canban_ui::activity::is_automated_terminal(&local_snap, tid),
                    "qualified special terminal {tid} must be recognized as {expected_kind:?}"
                );
            }

            // 14d. Workflow configuration session lookup by host/project.
            let local_cfg = canban_ui::workflows::find_workflow_configuration_session(
                &local_snap,
                "p-shared",
                "claude",
            )
            .context("local workflow config session expected")?;
            let remote_cfg = canban_ui::workflows::find_workflow_configuration_session(
                &local_snap,
                "host::remote-a::p-shared",
                "claude",
            )
            .context("remote workflow config session expected")?;
            ensure!(
                local_cfg.state == "finished" && remote_cfg.state == "running",
                "workflow config session lookup must isolate local vs remote colliding projects"
            );

            // 14e. Column automation isolation across hosts with identical workflow_id/revision.
            let local_auto =
                canban_ui::workflows::project_column_automation(&local_snap, "p-shared", "develop")
                    .context("local develop automation expected")?;
            let remote_auto = canban_ui::workflows::project_column_automation(
                &local_snap,
                "host::remote-a::p-shared",
                "develop",
            )
            .context("remote develop automation expected")?;
            ensure!(
                local_auto.tooltip.contains("Local Flow")
                    && !local_auto.tooltip.contains("Remote Flow")
                    && !local_auto.tooltip.contains("remote.custom_event"),
                "local column automation leaked remote workflow/subscription: {}",
                local_auto.tooltip
            );
            ensure!(
                remote_auto.tooltip.contains("Remote Flow")
                    && !remote_auto.tooltip.contains("Local Flow")
                    && remote_auto.tooltip.contains("remote.custom_event"),
                "remote column automation did not use remote workflow/subscription: {}",
                remote_auto.tooltip
            );

            // 14f. `entries()` must not match a remote terminal's cwd against a local managed worktree
            //      even when the remote terminal ID is not yet in `entity_hosts`.
            let optimistic_remote_tid = "shell-remote-optimistic".to_owned();
            local_snap.terminals.push(serde_json::from_value(json!({
                "id": optimistic_remote_tid,
                "conversation_id": null,
                "number": 99,
                "name": "Remote Optimistic",
                "runtime": { "state": "running", "connection": "connected", "terminal": "pty-opt" },
                "created_at": 3
            }))?);
            local_snap.terminal_contexts.push(TerminalContext {
                terminal_id: optimistic_remote_tid.clone(),
                core_id: "core-remote".into(),
                terminal: "pty-opt".into(),
                cwd: Some("/shared/wt".into()),
                directory_root: Some("/shared/wt".into()),
                project_id: Some("host::remote-a::p-shared".into()),
                card_id: Some("host::remote-a::c-shared".into()),
                ..Default::default()
            });
            let entries_now = canban_ui::terminals::entries(&local_snap);
            let opt_entry = entries_now
                .iter()
                .find(|e| e.saved.id == optimistic_remote_tid)
                .context("optimistic remote terminal entry expected")?;
            ensure!(
                opt_entry.host_id == "remote-a"
                    && opt_entry.card.as_ref().map(|c| c.id.as_str())
                        == Some("host::remote-a::c-shared"),
                "remote terminal cwd matching local worktree path must not drop remote card association: host={} card={:?}",
                opt_entry.host_id,
                opt_entry.card.as_ref().map(|c| &c.id)
            );

            // 14g. Remote Card Agent terminal live-binding routing must use `Entry::host_id`
            //      instead of re-looking up `binding()["id"]` (`"{core_id}:{terminal}"`), which
            //      previously fell back to `"local"` and triggered `Relay error: Original core
            //      identity changed` against the local AppServer.
            let remote_agent_tid = "host::remote-a::c-shared:developer".to_owned();
            local_snap
                .client
                .entity_hosts
                .insert(remote_agent_tid.clone(), "remote-a".into());
            local_snap.conversations.push(serde_json::from_value(json!({
                "id": remote_agent_tid,
                "project_id": "host::remote-a::p-shared",
                "card_id": "host::remote-a::c-shared",
                "profile_id": "developer",
                "provider": "codex",
                "created_at": 4
            }))?);
            local_snap.terminals.push(serde_json::from_value(json!({
                "id": remote_agent_tid,
                "conversation_id": remote_agent_tid,
                "number": 100,
                "name": "Remote Agent",
                "runtime": null,
                "agent": {
                    "project_id": "host::remote-a::p-shared",
                    "card_id": "host::remote-a::c-shared",
                    "card_number": 1,
                    "number": 1,
                    "stage": "develop",
                    "state": "running",
                    "core_id": "core-remote-agent",
                    "terminal": "pty-remote-agent",
                    "connection_state": "connected",
                    "profile": {
                        "id": "developer",
                        "preset": "codex"
                    }
                },
                "created_at": 4
            }))?);
            let entries_with_agent = canban_ui::terminals::entries(&local_snap);
            let remote_agent_entry = entries_with_agent
                .iter()
                .find(|e| e.saved.id == remote_agent_tid)
                .context("remote card agent terminal entry expected")?;
            let raw_binding = remote_agent_entry
                .binding()
                .context("remote card agent binding expected")?;
            let raw_binding_id = raw_binding["id"].as_str().unwrap_or_default();
            ensure!(
                raw_binding_id == "core-remote-agent:pty-remote-agent"
                    && local_snap.terminal_host(raw_binding_id) == "local",
                "regression precondition: agent binding id `{raw_binding_id}` should not resolve via Snapshot::terminal_host"
            );
            let live_target = remote_agent_entry
                .live_binding_target()
                .context("remote card agent live_binding_target expected")?;
            ensure!(
                live_target.host_id == "remote-a"
                    && live_target.core_id == "core-remote-agent"
                    && live_target.terminal == "pty-remote-agent"
                    && !live_target.read_only,
                "remote card agent live_binding_target must route to remote-a: {live_target:?}"
            );
            world.hit("client_pages.remote_agent_terminal_host_routing");

            world.hit("client_pages.cross_host_entity_scoping");
        }

        verify_ui_task_agent_mentions_and_mobile_mine(world)?;

        world.heal_and_quiesce(20_000)?;
        oracle.check_quiescent_invariants(world)?;

        Ok(finalize_digest(world))
    })?;

    // Phase B: Mobile mode (`mobile_default` — remote-a + remote-b only, no local server).
    let mobile_cfg =
        SimWorldConfig::mobile_default(seed.wrapping_add(0x9E37_79B9), "client_pages_mobile");
    let mobile_digest = run_with_world(mobile_cfg, |world| {
        let mut oracle = InvariantOracle::default();

        ensure!(
            world.server("local-server").is_none(),
            "Mobile topology must have no local host"
        );
        let dir_a = world.project_dir("mob-a")?;
        let dir_b = world.project_dir("mob-b")?;
        let pa = world.client_call(
            "project.create",
            json!({ "host_id": "remote-a", "name": "Mobile A", "directory": dir_a }),
            None,
        )?;
        let pb = world.client_call(
            "project.create",
            json!({ "host_id": "remote-b", "name": "Mobile B", "directory": dir_b }),
            None,
        )?;
        let pid_a = pa["id"].as_str().unwrap().to_owned();
        let pid_b = pb["id"].as_str().unwrap().to_owned();

        let mobile_card = world.client_call(
            "card.create",
            json!({ "project_id": pid_a, "title": "Mobile Card A" }),
            Some(&pid_a),
        )?;
        let _ = world.client_call(
            "card.create",
            json!({ "project_id": pid_b, "title": "Mobile Card B" }),
            Some(&pid_b),
        )?;
        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;

        let list_a = world.client_call(
            "card.list",
            json!({ "project_id": pid_a, "limit": 10 }),
            Some(&pid_a),
        )?;
        ensure!(list_a["items"].as_array().unwrap().len() == 1);
        ensure!(world.client_merged_snapshot()?.cards.len() == 2);
        world.hit("client_pages.mobile_mode");

        super::mobile_ui::verify(
            world,
            mobile_card["id"].as_str().context("mobile Card ID")?,
            &pid_a,
        )?;
        Ok(finalize_digest(world))
    })?;

    Ok(desktop_digest ^ mobile_digest.rotate_left(17))
}

fn verify_ui_task_agent_mentions_and_mobile_mine(world: &mut crate::world::SimWorld) -> Result<()> {
    use canban_types::{
        Bot, Card, ChatContentPart, ChatMessage, ChatMessageStatus, ChatSenderKind,
        ChatThreadSummary,
    };
    use nsh_core::{
        ApproxTextEngine, Core, element::Root, geometry::size, prelude::*, time::Clock,
    };
    use std::time::{Duration, UNIX_EPOCH};

    let now_ms = world.now_ms();
    let bot_enabled: Bot = serde_json::from_value(json!({
        "id": "bot-sec",
        "slug": "sec-auditor",
        "name": "Sec Auditor",
        "scope": "specialist",
        "acp_agent": "agy",
        "role_instruction": "Audit security",
        "enabled": true,
        "created_at": now_ms,
        "updated_at": now_ms,
    }))?;
    let mut bot_disabled = bot_enabled.clone();
    bot_disabled.id = "bot-off".into();
    bot_disabled.slug = "disabled-bot".into();
    bot_disabled.name = "Disabled Bot".into();
    bot_disabled.enabled = false;

    let project: canban_types::Project = serde_json::from_value(json!({
        "id": "proj-ui-check",
        "name": "UI Check",
        "directory": "/tmp/ui-check",
        "workflow": canban_types::Workflow::default(),
        "created_at": now_ms,
    }))?;
    let task_thread_id = "thread:card:card-ui-check".to_owned();
    let task_thread: ChatThreadSummary = serde_json::from_value(json!({
        "id": task_thread_id,
        "owner": { "type": "resource", "kind": "card", "id": "card-ui-check", "scope_id": project.id },
        "scope_id": project.id,
        "acp_agent": "codex",
        "title": "UI Attribution Check",
        "last_message_at": now_ms,
        "last_sequence": 2,
        "last_read_sequence": 2,
        "created_at": now_ms,
    }))?;
    let msg_agent = ChatMessage {
        id: "msg-agent-1".into(),
        thread_id: task_thread_id.clone(),
        sequence: 1,
        client_request_key: None,
        sender_kind: ChatSenderKind::Agent,
        sender_id: "task_agent".into(),
        profile_id: Some("codex".into()),
        external_sender: None,
        parts: vec![ChatContentPart::Text {
            text: "Default task reply body".into(),
        }],
        status: ChatMessageStatus::Completed,
        created_at: now_ms - 2_000,
        updated_at: now_ms - 2_000,
    };
    let msg_bot = ChatMessage {
        id: "msg-bot-2".into(),
        thread_id: task_thread_id.clone(),
        sequence: 2,
        client_request_key: None,
        sender_kind: ChatSenderKind::Bot,
        sender_id: bot_enabled.id.clone(),
        profile_id: None,
        external_sender: None,
        parts: vec![ChatContentPart::Text {
            text: "Routed bot reply body".into(),
        }],
        status: ChatMessageStatus::Completed,
        created_at: now_ms - 1_000,
        updated_at: now_ms - 1_000,
    };
    let snap = Snapshot {
        projects: vec![project.clone()],
        bots: vec![bot_enabled.clone(), bot_disabled],
        chat_threads: vec![task_thread],
        default_acp_agent: Some("agy".into()),
        ..Default::default()
    };

    // 1. `@` autocomplete candidates contain enabled Bots only (no runtimes, no disabled Bots, no legacy roles).
    let runtimes = canban_types::Config::default().runtimes;
    let cands = canban_ui::references::local_candidates_with_format(
        &snap,
        &runtimes,
        &BTreeSet::new(),
        &project.id,
        '@',
        "",
        nsh_base::EditorRange::new(
            nsh_base::EditorPosition::new(0, 0),
            nsh_base::EditorPosition::new(0, 0),
        ),
        canban_ui::references::ReferenceFormat::Markdown,
    );
    ensure!(
        cands.len() == 1
            && cands[0].label == "sec-auditor"
            && cands[0].insert_text.as_deref() == Some("@sec-auditor "),
        "@ autocomplete must contain enabled Bots only (no runtimes/disabled/legacy roles), got: {cands:?}"
    );
    for forbidden in [
        "codex",
        "claude",
        "agy",
        "pi",
        "developer",
        "reviewer",
        "planner",
        "merger",
        "disabled-bot",
    ] {
        ensure!(
            !cands
                .iter()
                .any(|c| c.label.trim_start_matches('@') == forbidden),
            "@ autocomplete leaked forbidden candidate '{forbidden}': {cands:?}"
        );
    }

    // 2. Mount real Desktop `chats::screen` and Mobile `mobile::chats::pushed_page` and assert
    //    speaker labels are `"Task Agent"` and `"Sec Auditor"` (no `@` prefix, no `@codex`/`@developer`).
    #[derive(Clone, PartialEq, Props)]
    struct ChatLabelProbeProps {
        #[prop(default)]
        snap: Prop<crate::ui_probe::SimPropHandle<Snapshot>>,
        #[prop(default)]
        msgs: Prop<crate::ui_probe::SimPropHandle<Vec<ChatMessage>>>,
        #[prop(default)]
        tid: Prop<String>,
        #[prop(default)]
        mobile: Prop<bool>,
        #[prop(default)]
        now_ms: Prop<u64>,
    }
    #[component]
    fn ChatLabelProbe(props: ChatLabelProbeProps) -> impl IntoElement {
        canban_ui_kit::tokens::install_theme();
        let now_ms = props.now_ms.get_untracked();
        let ui = canban_ui::presenter::Ui::with_clock(move || now_ms);
        ui.onboarded.set(true);
        ui.snapshot_ready.set(true);
        ui.snapshot.set(props.snap.get_untracked().lock().clone());
        let msgs = props.msgs.get_untracked().lock().clone();
        let tid = props.tid.get_untracked();
        ui.chats.selected_thread.set(tid.clone());
        ui.chats.threads.update(|map| {
            map.insert(
                tid.clone(),
                canban_ui::chats::state::ThreadMessagesState {
                    messages: msgs,
                    loading: false,
                    initialized: true,
                    highwater_sequence: 2,
                    has_more_before: false,
                    loading_older: false,
                    error: String::new(),
                },
            );
        });
        if props.mobile.get_untracked() {
            let st = canban_ui::mobile::MobileState::new();
            let mut rt_state = canban_ui::chats::state::AcpRuntimesState::fallback_preview();
            rt_state.loaded = true;
            ui.chats.acp_runtimes.set(rt_state);
            st.push_chat(tid);
            view()
                .w(px(390.))
                .h(px(844.))
                .child(canban_ui::mobile::screen(ui, st))
                .into_element()
        } else {
            view()
                .w(px(800.))
                .h(px(900.))
                .child(canban_ui::chats::screen(ui))
                .into_element()
        }
    }

    for (surface, mobile, w, h) in [
        ("Desktop", false, 800.0_f32, 900.0_f32),
        ("Mobile", true, 390.0_f32, 844.0_f32),
    ] {
        let clock = Clock::manual(UNIX_EPOCH + Duration::from_millis(now_ms));
        let _clock = clock.enter();
        let mut core = Core::new(ApproxTextEngine, size(px(w), px(h)));
        core.set_components(nsh_base::registry());
        core.set_tree_order_tracking(true);
        let snap_h = crate::ui_probe::SimPropHandle::new(snap.clone());
        let msgs_h = crate::ui_probe::SimPropHandle::new(vec![msg_agent.clone(), msg_bot.clone()]);
        let tid_c = task_thread_id.clone();
        core.mount_root(&Root::new::<ChatLabelProbe>(move || ChatLabelProbeProps {
            snap: snap_h.clone().into(),
            msgs: msgs_h.clone().into(),
            tid: tid_c.clone().into(),
            mobile: mobile.into(),
            now_ms: now_ms.into(),
        }));
        let mut mounted = crate::ui_probe::SimMountedTree::default();
        mounted
            .pump_settled(&mut core, &clock)
            .with_context(|| format!("mount {surface} chat attribution probe"))?;
        let texts: Vec<String> = mounted
            .nodes
            .values()
            .map(|n| n.text.clone())
            .filter(|t| !t.is_empty())
            .collect();
        ensure!(
            texts.iter().any(|t| t == "Task Agent"),
            "{surface} Task Conversation must render 'Task Agent' sender label; texts={texts:?}"
        );
        ensure!(
            texts.iter().any(|t| t == "Sec Auditor"),
            "{surface} Task Conversation must render Bot display name 'Sec Auditor' without '@' prefix; texts={texts:?}"
        );
        for forbidden in [
            "@developer",
            "@reviewer",
            "@planner",
            "@merger",
            "@codex",
            "@agy",
            "@sec-auditor",
        ] {
            ensure!(
                !texts.iter().any(|t| t == forbidden),
                "{surface} Task Conversation leaked forbidden sender label '{forbidden}'; texts={texts:?}"
            );
        }
    }
    world.hit("profile_removal.ui_task_agent_and_bot_only_mentions");

    // 3. Mobile `BoardFilter::Mine` semantics via `canban_types::BoardFilter::matches_card`
    //    (author/creator semantics: `created_by` or GitHub `author_login`, case-insensitive, no `assignee`).
    let mut f_mine = canban_types::BoardFilter::default();
    f_mine.set_author("mine", "");
    let card_created_by_me: Card = serde_json::from_value(json!({
        "id": "c-mine-creator",
        "project_id": project.id,
        "number": 1,
        "title": "Created by Alice",
        "body": "",
        "stage": "backlog",
        "revision": 1,
        "created_at": now_ms,
        "created_by": "Alice",
        "assignee": "bob",
    }))?;
    let card_other_creator: Card = serde_json::from_value(json!({
        "id": "c-mine-other",
        "project_id": project.id,
        "number": 2,
        "title": "Created by Bob (legacy assignee Alice)",
        "body": "",
        "stage": "backlog",
        "revision": 1,
        "created_at": now_ms,
        "created_by": "bob",
        "assignee": "alice",
    }))?;
    let card_gh_mine: Card = serde_json::from_value(json!({
        "id": "c-mine-gh",
        "project_id": project.id,
        "number": 3,
        "title": "GH Issue by alice",
        "body": "",
        "stage": "backlog",
        "revision": 1,
        "created_at": now_ms,
        "content": {
            "kind": "github_issue",
            "source": {
                "repository_id": 100,
                "repository": "acme/repo",
                "issue_id": 300,
                "number": 3,
                "url": "https://github.com/acme/repo/issues/3"
            }
        }
    }))?;
    let gh_cache_alice: canban_types::GitHubIssueSnapshot = serde_json::from_value(json!({
        "id": "gh-issue-300",
        "project_id": project.id,
        "source": {
            "repository_id": 100,
            "repository": "acme/repo",
            "issue_id": 300,
            "number": 3,
            "url": "https://github.com/acme/repo/issues/3"
        },
        "title": "GH Issue by alice",
        "body": "",
        "state": "open",
        "author_id": 1,
        "author_login": "ALICE",
        "assignees": ["bob"],
        "labels": [],
        "updated_at": "2026-12-01T00:00:00Z",
        "synced_at": now_ms
    }))?;
    let gh_cache_bob = canban_types::GitHubIssueSnapshot {
        author_login: "bob".into(),
        assignees: vec!["alice".into()],
        ..gh_cache_alice.clone()
    };
    ensure!(
        f_mine.matches_card(&card_created_by_me, None, Some("alice")),
        "BoardFilter::Mine must match created_by case-insensitively"
    );
    ensure!(
        !f_mine.matches_card(&card_other_creator, None, Some("alice")),
        "BoardFilter::Mine must NOT match legacy assignee when created_by differs"
    );
    ensure!(
        f_mine.matches_card(&card_gh_mine, Some(&gh_cache_alice), Some("alice")),
        "BoardFilter::Mine must match GitHub author_login case-insensitively"
    );
    ensure!(
        !f_mine.matches_card(&card_gh_mine, Some(&gh_cache_bob), Some("alice")),
        "BoardFilter::Mine must NOT match GitHub assignee when author_login differs"
    );
    ensure!(
        !f_mine.matches_card(&card_created_by_me, None, None),
        "BoardFilter::Mine must return false when active login is None"
    );
    world.hit("profile_removal.mobile_board_filter_mine");
    Ok(())
}

fn verify_selection_remember_coalescing(
    now_ms: u64,
    seed: u64,
    base_snapshot: &Snapshot,
) -> Result<()> {
    use crate::ui_probe::{SimMountedTree, SimPropHandle, new_headless_core};
    use nsh_core::{ApproxTextEngine, Core, element::Root, prelude::*};
    use std::{
        collections::VecDeque,
        sync::{Arc, Mutex},
    };
    use tokio::sync::oneshot;

    type RememberReq = (&'static str, Value, oneshot::Sender<Result<Value>>);
    type RememberAction = Box<dyn FnOnce(canban_ui::presenter::Ui) + Send>;

    #[derive(Default)]
    struct RememberDriverState {
        next: Option<RememberAction>,
        requests: VecDeque<RememberReq>,
    }
    type RememberDriver = SimPropHandle<RememberDriverState>;

    #[derive(Clone, PartialEq, Props)]
    struct RememberProbeProps {
        #[prop(default)]
        snapshot: Prop<Value>,
        #[prop(default)]
        now_ms: Prop<u64>,
        #[prop(default)]
        seed: Prop<u64>,
        #[prop(default)]
        driver: Prop<RememberDriver>,
    }

    #[component]
    fn RememberProbe(props: RememberProbeProps) -> impl IntoElement {
        let now_ms = props.now_ms.get_untracked();
        let driver = props.driver.get_untracked();
        let ui = canban_ui::presenter::Ui::with_clock(move || now_ms);
        let req_driver = driver.clone();
        ui.set_rpc_dispatcher(
            canban_types::deterministic_id_gen(props.seed.get_untracked()),
            move |method, params, _project| {
                let (tx, rx) = oneshot::channel();
                req_driver.lock().requests.push_back((method, params, tx));
                async move { rx.await? }
            },
        );
        let snapshot: Snapshot =
            serde_json::from_value(props.snapshot.get_untracked()).expect("remember snapshot");
        let first_id = snapshot
            .projects
            .first()
            .map(|p| p.id.clone())
            .unwrap_or_default();
        batch(move || {
            ui.snapshot.set(snapshot);
            ui.project.set(first_id);
            ui.snapshot_ready.set(false);
        });
        canban_ui::projects::selection::remember(ui);
        view()
            .size_full()
            .child(
                view()
                    .absolute()
                    .label("__remember_act")
                    .on_press(move |_: &()| {
                        let action = driver.lock().next.take().expect("queued remember action");
                        action(ui);
                    }),
            )
    }

    let mut snap = base_snapshot.clone();
    let template = snap
        .projects
        .first()
        .context("base snapshot must contain at least one project")?
        .clone();
    snap.projects.clear();
    for id in ["rem-a", "rem-b", "rem-c", "rem-d"] {
        let mut p = template.clone();
        p.id = id.to_owned();
        p.name = format!("Proj {id}");
        snap.projects.push(p);
    }

    let runtime = tokio::runtime::Builder::new_current_thread().build()?;
    let (mut core, clock) = new_headless_core(400., 300., now_ms);
    let _time = clock.enter();
    let _rt = runtime.enter();
    let driver = RememberDriver::default();
    let cap = driver.clone();
    let snap_val = serde_json::to_value(&snap)?;
    core.mount_root(&Root::new::<RememberProbe>(move || RememberProbeProps {
        snapshot: snap_val.clone().into(),
        now_ms: now_ms.into(),
        seed: seed.into(),
        driver: cap.clone().into(),
    }));

    let mut mounted = SimMountedTree::default();
    mounted.pump(&mut core, &clock);
    let run_act = |core: &mut Core<ApproxTextEngine>,
                   mounted: &mut SimMountedTree,
                   f: RememberAction|
     -> Result<()> {
        driver.lock().next.replace(f);
        mounted.press(core, &clock, "__remember_act")
    };

    // 1. While snapshot_ready == false, switching projects must not dispatch any write.
    run_act(
        &mut core,
        &mut mounted,
        Box::new(|ui| ui.project.set("rem-b".into())),
    )?;
    ensure!(
        driver.lock().requests.is_empty(),
        "selection::remember must wait until snapshot_ready is true"
    );

    // 2. Enabling snapshot_ready triggers saving rem-b, and rapid switches while in-flight
    //    coalesce intermediate rem-c so only the latest rem-d is persisted next.
    run_act(
        &mut core,
        &mut mounted,
        Box::new(|ui| ui.snapshot_ready.set(true)),
    )?;
    let first_req = driver
        .lock()
        .requests
        .pop_front()
        .context("expected utilities.configure for rem-b once snapshot_ready=true")?;
    ensure!(
        first_req.0 == "utilities.configure" && first_req.1["last_project"] == "rem-b",
        "unexpected first remember RPC: {} {}",
        first_req.0,
        first_req.1
    );
    run_act(
        &mut core,
        &mut mounted,
        Box::new(|ui| ui.project.set("rem-c".into())),
    )?;
    run_act(
        &mut core,
        &mut mounted,
        Box::new(|ui| ui.project.set("rem-d".into())),
    )?;
    ensure!(
        driver.lock().requests.is_empty(),
        "selection::remember must keep at most one utilities.configure write in flight"
    );
    let _ = first_req.2.send(Ok(json!({})));
    mounted.pump(&mut core, &clock);

    let coalesced_req = driver
        .lock()
        .requests
        .pop_front()
        .context("expected coalesced utilities.configure for rem-d")?;
    ensure!(
        coalesced_req.0 == "utilities.configure" && coalesced_req.1["last_project"] == "rem-d",
        "selection::remember must coalesce rem-c and save final rem-d, got {} {}",
        coalesced_req.0,
        coalesced_req.1
    );

    // 3. Transient connectivity failure must stay quiet and retry on reconnect_epoch bump.
    let _ = coalesced_req
        .2
        .send(Err(anyhow::anyhow!("Network request failed: timeout")));
    mounted.pump(&mut core, &clock);
    let err_after_transient = Arc::new(Mutex::new(String::new()));
    let err_slot = err_after_transient.clone();
    run_act(
        &mut core,
        &mut mounted,
        Box::new(move |ui| {
            *err_slot.lock().unwrap() = ui.operation_error.get_untracked();
        }),
    )?;
    ensure!(
        err_after_transient.lock().unwrap().is_empty(),
        "transient utilities.configure failure must not pop operation_error"
    );
    run_act(
        &mut core,
        &mut mounted,
        Box::new(|ui| ui.bump_reconnect_epoch()),
    )?;
    let retried_req = driver
        .lock()
        .requests
        .pop_front()
        .context("expected selection::remember retry after reconnect_epoch bump")?;
    ensure!(
        retried_req.0 == "utilities.configure" && retried_req.1["last_project"] == "rem-d",
        "unexpected retried remember RPC: {} {}",
        retried_req.0,
        retried_req.1
    );
    let _ = retried_req.2.send(Ok(json!({})));
    mounted.pump(&mut core, &clock);
    ensure!(
        driver.lock().requests.is_empty(),
        "expected remember queue idle after successful retry"
    );

    // 4. Permanent error surfaces operation_error with operation_error_transient == false.
    run_act(
        &mut core,
        &mut mounted,
        Box::new(|ui| ui.project.set("rem-a".into())),
    )?;
    let perm_req = driver
        .lock()
        .requests
        .pop_front()
        .context("expected utilities.configure for rem-a")?;
    let _ = perm_req.2.send(Err(anyhow::anyhow!("HTTP 403 Forbidden")));
    mounted.pump(&mut core, &clock);
    let perm_state = Arc::new(Mutex::new((String::new(), true)));
    let perm_slot = perm_state.clone();
    run_act(
        &mut core,
        &mut mounted,
        Box::new(move |ui| {
            *perm_slot.lock().unwrap() = (
                ui.operation_error.get_untracked(),
                ui.operation_error_transient.get_untracked(),
            );
        }),
    )?;
    let (err_msg, is_transient) = perm_state.lock().unwrap().clone();
    ensure!(
        err_msg.contains("403") && !is_transient,
        "permanent utilities.configure failure must populate operation_error with transient=false, got err={err_msg:?} transient={is_transient}"
    );
    Ok(())
}

fn verify_usage_lifecycle_ui(now_ms: u64, seed: u64, base_snapshot: &Snapshot) -> Result<()> {
    use crate::ui_probe::{SimMountedTree, SimPropHandle, new_headless_core, sim_host_summary};
    use nsh_core::{ApproxTextEngine, Core, element::Root, prelude::*};
    use std::{
        collections::VecDeque,
        sync::{Arc, Mutex},
    };
    use tokio::sync::oneshot;

    type UsageReq = (&'static str, Value, oneshot::Sender<Result<Value>>);
    type UsageAction = Box<dyn FnOnce(canban_ui::presenter::Ui) + Send>;

    #[derive(Default)]
    struct UsageDriverState {
        next: Option<UsageAction>,
        requests: VecDeque<UsageReq>,
    }
    type UsageDriver = SimPropHandle<UsageDriverState>;

    #[derive(Clone, PartialEq, Props)]
    struct UsageProbeProps {
        #[prop(default)]
        snapshot: Prop<Value>,
        #[prop(default)]
        now_ms: Prop<u64>,
        #[prop(default)]
        seed: Prop<u64>,
        #[prop(default)]
        driver: Prop<UsageDriver>,
    }

    #[component]
    fn UsageProbe(props: UsageProbeProps) -> impl IntoElement {
        canban_ui_kit::tokens::install_theme();
        let now_ms = props.now_ms.get_untracked();
        let driver = props.driver.get_untracked();
        let ui = canban_ui::presenter::Ui::with_clock(move || now_ms);
        let req_driver = driver.clone();
        ui.set_rpc_dispatcher(
            canban_types::deterministic_id_gen(props.seed.get_untracked()),
            move |method, params, _project| {
                let (tx, rx) = oneshot::channel();
                req_driver.lock().requests.push_back((method, params, tx));
                async move { rx.await? }
            },
        );
        let snapshot: Snapshot =
            serde_json::from_value(props.snapshot.get_untracked()).expect("usage snapshot");
        batch(move || {
            ui.all_runtimes.update(|runtimes| {
                if !runtimes.iter().any(|r| !r.is_identity() && r.id == "agy") {
                    runtimes.push(canban_types::RuntimeConfig {
                        id: "agy".into(),
                        name: Some("Antigravity".into()),
                        enabled: true,
                        identity: false,
                        preset: Some("agy".into()),
                        ..Default::default()
                    });
                }
            });
            ui.snapshot.set(snapshot);
            ui.snapshot_ready.set(true);
        });
        canban_ui::utilities::init(ui);
        view()
            .size_full()
            .child(canban_ui::utilities::bar(ui))
            .child(canban_ui::mobile::settings::usage_quota_section(ui))
            .child(
                view()
                    .absolute()
                    .label("__usage_act")
                    .on_press(move |_: &()| {
                        let action = driver.lock().next.take().expect("queued usage action");
                        action(ui);
                    }),
            )
    }

    let mut snap = base_snapshot.clone();
    let template = snap
        .projects
        .first()
        .context("base snapshot must contain at least one project")?
        .clone();
    snap.projects.clear();
    snap.client.entity_hosts.clear();
    snap.client.host_summaries.retain(|k, _| k == "local");

    let mut local_proj = template.clone();
    local_proj.id = "local-proj".into();
    local_proj.name = "Local Proj".into();
    snap.projects.push(local_proj);
    snap.client
        .entity_hosts
        .insert("local-proj".into(), "local".into());

    let remote_a_id = canban_types::qualify_host_id("remote-a", "proj-a");
    let mut remote_a_proj = template.clone();
    remote_a_proj.id = remote_a_id.clone();
    remote_a_proj.name = "Remote A Proj".into();
    snap.projects.push(remote_a_proj);
    snap.client
        .entity_hosts
        .insert(remote_a_id.clone(), "remote-a".into());
    snap.client.host_summaries.insert(
        "remote-a".into(),
        canban_types::HostSummary {
            transport_label: "tcp".into(),
            endpoint_label: "remote-a".into(),
            ..sim_host_summary(
                "remote-a",
                "Remote A",
                false,
                HostConnectionState::Connected {
                    rtt_ms: 12,
                    api_version: 1,
                    version: "0.1.0".into(),
                    platform: "linux".into(),
                },
                now_ms,
            )
        },
    );

    let runtime = tokio::runtime::Builder::new_current_thread().build()?;
    let (mut core, clock) = new_headless_core(400., 300., now_ms);
    let _time = clock.enter();
    let _rt = runtime.enter();
    let driver = UsageDriver::default();
    let cap = driver.clone();
    let snap_val = serde_json::to_value(&snap)?;
    core.mount_root(&Root::new::<UsageProbe>(move || UsageProbeProps {
        snapshot: snap_val.clone().into(),
        now_ms: now_ms.into(),
        seed: seed.into(),
        driver: cap.clone().into(),
    }));

    let mut mounted = SimMountedTree::default();
    let mut seen_labels: BTreeSet<String> = BTreeSet::new();
    let record_labels = |mounted: &SimMountedTree, seen: &mut BTreeSet<String>| {
        for n in mounted.nodes.values() {
            if let Some(lbl) = n.label.as_deref() {
                seen.insert(lbl.to_owned());
            }
        }
    };
    mounted.pump(&mut core, &clock);
    record_labels(&mounted, &mut seen_labels);
    let run_act = |core: &mut Core<ApproxTextEngine>,
                   mounted: &mut SimMountedTree,
                   seen: &mut BTreeSet<String>,
                   action: UsageAction|
     -> Result<()> {
        driver.lock().next.replace(action);
        mounted.press(core, &clock, "__usage_act")?;
        record_labels(mounted, seen);
        Ok(())
    };
    let read_usage = |core: &mut Core<ApproxTextEngine>,
                      mounted: &mut SimMountedTree,
                      seen: &mut BTreeSet<String>|
     -> Result<Value> {
        let out = Arc::new(Mutex::new(Value::Null));
        let slot = out.clone();
        run_act(
            core,
            mounted,
            seen,
            Box::new(move |ui| {
                *slot.lock().unwrap() = ui.usage.get_untracked();
            }),
        )?;
        let val = out.lock().unwrap().clone();
        Ok(val)
    };

    // 1. Cold boot with empty project must request `usage.status` for "local".
    let local_req = driver
        .lock()
        .requests
        .pop_front()
        .context("expected initial usage.status for local on mount")?;
    ensure!(
        local_req.0 == "usage.status" && local_req.1["host_id"] == "local",
        "unexpected initial usage RPC: {} {}",
        local_req.0,
        local_req.1
    );

    // 2. Switching active project to a remote host must reactively trigger `usage.status` for that host.
    let remote_a_for_switch = remote_a_id.clone();
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(move |ui| {
            ui.project.set(remote_a_for_switch);
        }),
    )?;
    let remote_a_req = driver.lock().requests.pop_front().context(
        "switching to remote-a project must reactively request usage.status for remote-a",
    )?;
    ensure!(
        remote_a_req.0 == "usage.status" && remote_a_req.1["host_id"] == "remote-a",
        "unexpected remote-a usage RPC: {} {}",
        remote_a_req.0,
        remote_a_req.1
    );

    // 3. Cross-host push isolation + push-arrives-before-RPC race:
    //    - A late push from "local" must be dropped while active host is "remote-a".
    //    - A push from "remote-a" populates codex + agy readings.
    //    - Resolving the in-flight RPCs with `{busy: true, readings: []}` must NOT overwrite them.
    let populated_readings = json!([
        {
            "provider": "codex",
            "account": "eng@example.com",
            "auth": "present",
            "windows": [{"name": "Session", "used": 0.0, "remaining": 100.0, "resets_at": null}],
            "error": null
        },
        {
            "provider": "agy",
            "account": "Current account",
            "auth": "present",
            "windows": [{"id": "gemini-weekly", "name": "Gemini · Weekly", "used": 92.0, "remaining": 8.0, "summary": true, "resets_at": null}],
            "error": null
        }
    ]);
    let pushed_state = json!({
        "readings": populated_readings,
        "busy": false,
        "updated_at": 2000,
        "error": null
    });
    let pushed_for_remote = pushed_state.clone();
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(move |ui| {
            canban_ui::handle_backend_events(
                ui,
                vec![
                    BackendEvent::UsageChanged {
                        host_id: "local".into(),
                        state: json!({
                            "readings": [{"provider": "claude", "auth": "present", "windows": []}],
                            "busy": false,
                            "updated_at": 2100,
                            "error": null
                        }),
                    },
                    BackendEvent::UsageChanged {
                        host_id: "remote-a".into(),
                        state: pushed_for_remote,
                    },
                ],
            );
        }),
    )?;
    let _ = local_req.2.send(Ok(json!({
        "readings": [{"provider": "claude", "auth": "present", "windows": []}],
        "busy": false,
        "updated_at": 2200,
        "error": null
    })));
    let _ = remote_a_req.2.send(Ok(json!({
        "readings": [],
        "busy": true,
        "updated_at": null,
        "error": null
    })));
    mounted.pump(&mut core, &clock);
    record_labels(&mounted, &mut seen_labels);
    let after_race = read_usage(&mut core, &mut mounted, &mut seen_labels)?;
    let providers: Vec<&str> = after_race["readings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r["provider"].as_str())
        .collect();
    ensure!(
        after_race["host_id"] == "remote-a" && providers == vec!["codex", "agy"],
        "push-vs-RPC race or cross-host push corrupted usage readings: {after_race:?}"
    );

    // 4. Stale older push is rejected; newer signed-out empty push clears readings.
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(|ui| {
            canban_ui::handle_backend_events(
                ui,
                vec![BackendEvent::UsageChanged {
                    host_id: "remote-a".into(),
                    state: json!({
                        "readings": [],
                        "busy": false,
                        "updated_at": 1500,
                        "error": null
                    }),
                }],
            );
        }),
    )?;
    let after_stale = read_usage(&mut core, &mut mounted, &mut seen_labels)?;
    ensure!(
        after_stale["readings"]
            .as_array()
            .is_some_and(|rows| rows.len() == 2),
        "older usage push must not overwrite newer readings: {after_stale:?}"
    );
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(|ui| {
            canban_ui::handle_backend_events(
                ui,
                vec![BackendEvent::UsageChanged {
                    host_id: "remote-a".into(),
                    state: json!({
                        "readings": [],
                        "busy": false,
                        "updated_at": 3000,
                        "error": null
                    }),
                }],
            );
        }),
    )?;
    let after_logout = read_usage(&mut core, &mut mounted, &mut seen_labels)?;
    ensure!(
        after_logout["readings"]
            .as_array()
            .is_some_and(|rows| rows.is_empty()),
        "newer empty usage push must clear signed-out readings: {after_logout:?}"
    );

    // 5. `resync` event refreshes usage ONLY when it matches the active usage host.
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(|ui| {
            canban_ui::handle_backend_events(
                ui,
                vec![BackendEvent::Host {
                    host_id: "remote-b".into(),
                    event: AppEvent::Changed {
                        topic: "resync",
                        card_id: None,
                    },
                }],
            );
        }),
    )?;
    ensure!(
        driver.lock().requests.is_empty(),
        "resync for inactive host remote-b must not trigger usage.status"
    );
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(|ui| {
            canban_ui::handle_backend_events(
                ui,
                vec![BackendEvent::Host {
                    host_id: "remote-a".into(),
                    event: AppEvent::Changed {
                        topic: "resync",
                        card_id: None,
                    },
                }],
            );
        }),
    )?;
    let resync_req = driver
        .lock()
        .requests
        .pop_front()
        .context("resync for active host remote-a must trigger usage.status")?;
    ensure!(
        resync_req.0 == "usage.status" && resync_req.1["host_id"] == "remote-a",
        "unexpected resync usage RPC: {} {}",
        resync_req.0,
        resync_req.1
    );
    let _ = resync_req.2.send(Ok(json!({
        "readings": populated_readings,
        "busy": false,
        "updated_at": 4000,
        "error": null
    })));
    mounted.pump(&mut core, &clock);
    record_labels(&mounted, &mut seen_labels);
    let after_resync = read_usage(&mut core, &mut mounted, &mut seen_labels)?;
    let resync_providers: Vec<&str> = after_resync["readings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r["provider"].as_str())
        .collect();
    ensure!(
        resync_providers == vec!["codex", "agy"],
        "resync recovery must restore codex and agy readings: {after_resync:?}"
    );
    ensure!(
        seen_labels.contains("Refresh Codex subscription usage")
            && seen_labels.contains("Refresh Antigravity subscription usage"),
        "utilities::bar must render both Codex and Antigravity usage chips once populated; seen={seen_labels:?}"
    );
    let current_labels = |mounted: &SimMountedTree| -> BTreeSet<String> {
        mounted
            .nodes
            .values()
            .filter_map(|n| n.label.clone())
            .collect()
    };
    let both_visible = current_labels(&mounted);
    ensure!(
        both_visible.contains("Refresh Codex subscription usage")
            && both_visible.contains("Refresh Antigravity subscription usage"),
        "expected both Codex and Antigravity chips currently mounted; got={both_visible:?}"
    );

    // 5a. Disabling a direct runtime (`codex` or `agy`) via `ui.apply_config` must immediately
    //     hide BOTH the desktop `utilities::bar` chip AND the mobile `usage_quota_section` row
    //     even when readings remain present and role identities (`developer`) keep `preset: "codex"`.
    let current_texts = |mounted: &SimMountedTree| -> BTreeSet<String> {
        mounted
            .nodes
            .values()
            .filter(|n| !n.text.is_empty())
            .map(|n| n.text.clone())
            .collect()
    };
    let both_mobile_texts = current_texts(&mounted);
    ensure!(
        both_mobile_texts.iter().any(|t| t.starts_with("Codex"))
            && both_mobile_texts
                .iter()
                .any(|t| t.starts_with("Antigravity")),
        "mobile usage_quota_section must render both Codex and Antigravity rows when enabled; got={both_mobile_texts:?}"
    );
    let make_cfg = |codex_enabled: bool, agy_enabled: bool| -> canban_types::Config {
        let mut cfg = canban_types::Config::default();
        for r in &mut cfg.runtimes {
            if !r.is_identity() && r.id == "codex" {
                r.enabled = codex_enabled;
            }
        }
        cfg.runtimes.push(canban_types::RuntimeConfig {
            id: "agy".into(),
            name: Some("Antigravity".into()),
            enabled: agy_enabled,
            identity: false,
            preset: Some("agy".into()),
            ..Default::default()
        });
        cfg
    };
    let cfg_codex_off = make_cfg(false, true);
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(move |ui| {
            ui.apply_config(&cfg_codex_off);
        }),
    )?;
    let after_codex_disabled = current_labels(&mounted);
    let after_codex_mobile = current_texts(&mounted);
    ensure!(
        !after_codex_disabled.contains("Refresh Codex subscription usage")
            && after_codex_disabled.contains("Refresh Antigravity subscription usage")
            && !after_codex_mobile.iter().any(|t| t.starts_with("Codex"))
            && after_codex_mobile
                .iter()
                .any(|t| t.starts_with("Antigravity")),
        "apply_config disabling direct codex runtime must immediately hide Codex in both desktop & mobile while keeping Antigravity; desktop={after_codex_disabled:?} mobile={after_codex_mobile:?}"
    );
    // Cross-host Settings branch (`usage_host != effective_config_host`): while active project is
    // on `remote-a`, opening Settings scoped to `local` (where `codex=false, agy=true`) must read
    // `remote-a`'s host config (`Config::default()`: `codex=true, agy=false`) rather than `local`'s
    // `ui.all_runtimes`.
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(|ui| {
            batch(move || {
                ui.settings_host.set("local".into());
                ui.page.set("settings".into());
            });
        }),
    )?;
    let cross_host_labels = current_labels(&mounted);
    ensure!(
        cross_host_labels.contains("Refresh Codex subscription usage")
            && !cross_host_labels.contains("Refresh Antigravity subscription usage"),
        "cross-host Settings (`settings_host=local` while usage host is `remote-a`) must filter by remote-a config; got={cross_host_labels:?}"
    );
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(|ui| {
            ui.page.set("board".into());
        }),
    )?;
    let cfg_both_off = make_cfg(false, false);
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(move |ui| {
            ui.apply_config(&cfg_both_off);
        }),
    )?;
    let after_agy_disabled = current_labels(&mounted);
    let after_agy_mobile = current_texts(&mounted);
    ensure!(
        !after_agy_disabled.contains("Refresh Codex subscription usage")
            && !after_agy_disabled.contains("Refresh Antigravity subscription usage")
            && !after_agy_mobile.iter().any(|t| t.starts_with("Codex"))
            && !after_agy_mobile
                .iter()
                .any(|t| t.starts_with("Antigravity")),
        "apply_config disabling both codex and agy must hide both in desktop & mobile; desktop={after_agy_disabled:?} mobile={after_agy_mobile:?}"
    );
    let cfg_both_on = make_cfg(true, true);
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(move |ui| {
            ui.apply_config(&cfg_both_on);
        }),
    )?;
    let restored_chips = current_labels(&mounted);
    let restored_mobile = current_texts(&mounted);
    ensure!(
        restored_chips.contains("Refresh Codex subscription usage")
            && restored_chips.contains("Refresh Antigravity subscription usage")
            && restored_mobile.iter().any(|t| t.starts_with("Codex"))
            && restored_mobile.iter().any(|t| t.starts_with("Antigravity")),
        "re-enabling codex and agy via apply_config must immediately restore both desktop & mobile usage; desktop={restored_chips:?} mobile={restored_mobile:?}"
    );

    // 5b. Unrelated snapshot update on the same host must NOT over-invalidate `target` or emit new RPCs.
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(|ui| {
            ui.snapshot.update(|s| {
                if let Some(proj) = s.projects.first_mut() {
                    proj.name.push_str(" (updated)");
                }
            });
        }),
    )?;
    ensure!(
        driver.lock().requests.is_empty(),
        "unrelated snapshot mutation on the same host must not trigger redundant usage.status RPC"
    );

    // 5c. Direct RPC-response `should_apply_usage_response` guard + `usage_resync` superseding an
    //     in-flight hung poll (`usage_loading == true`):
    //     - Start a hung poll (usage_loading becomes true).
    //     - Deliver `resync` for active host remote-a -> MUST bypass `usage_loading` and dispatch a fresh RPC.
    //     - Resolve the fresh RPC with `{busy: true, readings: []}` (no preceding push!) -> MUST NOT
    //       clobber existing codex + agy readings, and `usage_loading` must clear back to false.
    //     - Resolving the earlier hung poll afterwards with empty readings is ignored via epoch.
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(|ui| {
            canban_ui::utilities::usage(ui, "remote-a".into(), false);
        }),
    )?;
    let hung_poll = driver
        .lock()
        .requests
        .pop_front()
        .context("expected in-flight poll usage.status for remote-a")?;
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(|ui| {
            canban_ui::handle_backend_events(
                ui,
                vec![BackendEvent::Host {
                    host_id: "remote-a".into(),
                    event: AppEvent::Changed {
                        topic: "resync",
                        card_id: None,
                    },
                }],
            );
        }),
    )?;
    let superseding_resync = driver.lock().requests.pop_front().context(
        "resync must supersede an in-flight hung usage_loading poll for the active host",
    )?;
    ensure!(
        superseding_resync.0 == "usage.status" && superseding_resync.1["host_id"] == "remote-a",
        "unexpected superseding resync RPC: {} {}",
        superseding_resync.0,
        superseding_resync.1
    );
    let _ = superseding_resync.2.send(Ok(json!({
        "readings": [],
        "busy": true,
        "updated_at": null,
        "error": null
    })));
    let _ = hung_poll.2.send(Ok(json!({
        "readings": [],
        "busy": false,
        "updated_at": 9999,
        "error": null
    })));
    mounted.pump(&mut core, &clock);
    record_labels(&mounted, &mut seen_labels);
    let (after_busy_rpc, loading_after_busy_rpc) = {
        let out = Arc::new(Mutex::new((Value::Null, true)));
        let slot = out.clone();
        run_act(
            &mut core,
            &mut mounted,
            &mut seen_labels,
            Box::new(move |ui| {
                *slot.lock().unwrap() =
                    (ui.usage.get_untracked(), ui.usage_loading.get_untracked());
            }),
        )?;
        out.lock().unwrap().clone()
    };
    let busy_rpc_providers: Vec<&str> = after_busy_rpc["readings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r["provider"].as_str())
        .collect();
    ensure!(
        !loading_after_busy_rpc && busy_rpc_providers == vec!["codex", "agy"],
        "busy-empty RPC response must preserve existing readings and clear usage_loading: loading={loading_after_busy_rpc} state={after_busy_rpc:?}"
    );

    // 5d. Manual `force = true` refresh resets `updated_at` baseline so a backwards host clock step
    //     is accepted instead of pinning stale readings forever.
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(|ui| {
            canban_ui::utilities::usage(ui, "remote-a".into(), true);
        }),
    )?;
    let manual_req = driver
        .lock()
        .requests
        .pop_front()
        .context("expected manual usage.refresh for remote-a")?;
    ensure!(
        manual_req.0 == "usage.refresh" && manual_req.1["host_id"] == "remote-a",
        "unexpected manual usage RPC: {} {}",
        manual_req.0,
        manual_req.1
    );
    let _ = manual_req.2.send(Ok(json!({
        "readings": [
            {
                "provider": "codex",
                "account": "eng@example.com",
                "auth": "present",
                "windows": [{"name": "Session", "used": 10.0, "remaining": 90.0, "resets_at": null}],
                "error": null
            }
        ],
        "busy": false,
        "updated_at": 3500,
        "error": null
    })));
    mounted.pump(&mut core, &clock);
    record_labels(&mounted, &mut seen_labels);
    let after_clock_step = read_usage(&mut core, &mut mounted, &mut seen_labels)?;
    ensure!(
        after_clock_step["updated_at"] == 3500
            && after_clock_step["readings"][0]["windows"][0]["remaining"] == 90.0,
        "manual refresh must accept backwards clock step updated_at=3500: {after_clock_step:?}"
    );

    // 5e. Empty `host_id` (e.g. unpairing last remote host on pure-remote mobile) must clear stale
    //     readings, reset `usage_loading`, and bump `usage_epoch`.
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(|ui| {
            canban_ui::utilities::usage(ui, String::new(), false);
        }),
    )?;
    let after_empty_host = read_usage(&mut core, &mut mounted, &mut seen_labels)?;
    ensure!(
        after_empty_host["readings"]
            .as_array()
            .is_some_and(|rows| rows.is_empty())
            && after_empty_host.get("host_id").is_none(),
        "empty host_id must clear stale usage state: {after_empty_host:?}"
    );

    // 6. Snapshot arrival populating a previously unknown remote host triggers reactive usage fetch.
    let remote_b_id = canban_types::qualify_host_id("remote-b", "proj-b");
    let remote_b_for_switch = remote_b_id.clone();
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(move |ui| {
            ui.project.set(remote_b_for_switch);
        }),
    )?;
    // Before snapshot knows about `remote-b`, `project_host` falls back to `"local"`.
    let fallback_req = driver
        .lock()
        .requests
        .pop_front()
        .context("expected fallback local usage.status before remote-b snapshot arrives")?;
    ensure!(
        fallback_req.0 == "usage.status" && fallback_req.1["host_id"] == "local",
        "unexpected pre-snapshot fallback usage RPC: {} {}",
        fallback_req.0,
        fallback_req.1
    );
    let _ = fallback_req.2.send(Ok(json!({
        "readings": [],
        "busy": false,
        "updated_at": 4100,
        "error": null
    })));
    let remote_b_for_snap = remote_b_id.clone();
    let template_for_b = template.clone();
    run_act(
        &mut core,
        &mut mounted,
        &mut seen_labels,
        Box::new(move |ui| {
            ui.snapshot.update(|s| {
                let mut proj = template_for_b;
                proj.id = remote_b_for_snap.clone();
                proj.name = "Remote B Proj".into();
                s.projects.push(proj);
                s.client
                    .entity_hosts
                    .insert(remote_b_for_snap, "remote-b".into());
                s.client.host_summaries.insert(
                    "remote-b".into(),
                    canban_types::HostSummary {
                        transport_label: "tcp".into(),
                        endpoint_label: "remote-b".into(),
                        ..sim_host_summary(
                            "remote-b",
                            "Remote B",
                            false,
                            HostConnectionState::Connected {
                                rtt_ms: 15,
                                api_version: 1,
                                version: "0.1.0".into(),
                                platform: "linux".into(),
                            },
                            now_ms,
                        )
                    },
                );
            });
        }),
    )?;
    let remote_b_req = driver.lock().requests.pop_front().context(
        "snapshot arrival for remote-b must reactively trigger usage.status for remote-b",
    )?;
    ensure!(
        remote_b_req.0 == "usage.status" && remote_b_req.1["host_id"] == "remote-b",
        "unexpected post-snapshot remote-b usage RPC: {} {}",
        remote_b_req.0,
        remote_b_req.1
    );
    let _ = remote_b_req.2.send(Ok(json!({
        "readings": [],
        "busy": false,
        "updated_at": 4200,
        "error": null
    })));
    mounted.pump(&mut core, &clock);
    Ok(())
}
