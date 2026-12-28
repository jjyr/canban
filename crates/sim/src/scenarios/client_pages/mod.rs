//! Scenario #4 — Page data fetching & mutations at the `canban-client` / UI boundary:
//! write receipt hydration, multi-host routing, colliding raw IDs across hosts,
//! `card.list` & `timeline.list` cursor pagination + `cursor_stale` detection,
//! offline read-cache + pending comment merge, Desktop + Mobile topology parity,
//! and real `canban-ui` presenter/projection DST verification across domain submodules:
//! - [`timeline_and_projection`]: presenter timeline pagination, `CommittedWrites` lifecycle,
//!   `quick_merge`, `SnapshotIndex`/`QueueIndex`, and `apply_runtime_state_to_snapshot`.
//! - [`overview_and_events`]: `overview` classification matrix, standalone shells,
//!   `plan_backend_events`, draft error watch, legacy assignee tolerance, and terminal ranking.
//! - [`insights_and_activity`]: comment views/projection, `activity.record`,
//!   `insights.activity`/`activity_buckets`/`events`, and cardless event pruning.
//! - [`multihost_and_preferences`]: remote `last_project` preference restore and cross-host
//!   entity scoping / shared-ID remapping.
//! - [`ui_probes`]: headless `nsh_core` mounted UI probes (`@` bot-only mentions, chat labels,
//!   `BoardFilter::Mine`, selection-remember coalescing, and usage lifecycle).

mod insights_and_activity;
mod multihost_and_preferences;
mod overview_and_events;
mod timeline_and_projection;
mod ui_probes;

use crate::{
    exec::SimGitRepo,
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{PRIMARY_CLIENT, SimWorldConfig, run_with_world},
};
use anyhow::{Context, Result, ensure};
use canban_types::{Card, Snapshot};
use canban_ui::{
    presenter::{
        CardTimelineState, CommittedWrites, apply_host_summaries, apply_incremental_page,
        apply_tail_page, confirmed_max_sequence, parse_timeline_page,
    },
    with_ui_projection,
};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

/// Shared fixture identifiers created during Desktop Phase A setup and passed cleanly across
/// sequential page-domain verifiers.
pub(super) struct DesktopFixtures {
    pub(super) seed: u64,
    pub(super) dir_local: String,
    pub(super) pid_local: String,
    pub(super) pid_a: String,
    pub(super) cid_a: String,
    pub(super) cid_local: String,
}

/// Artifacts produced by [`timeline_and_projection::verify`] and consumed by
/// [`overview_and_events::verify`].
pub(super) struct ProjectionArtifacts {
    pub(super) cid_wt: String,
    pub(super) wt_card: Card,
    pub(super) applied_blocked: Snapshot,
}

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

        let fx = DesktopFixtures {
            seed,
            dir_local,
            pid_local,
            pid_a,
            cid_a,
            cid_local,
        };
        let proj = timeline_and_projection::verify(world, &mut oracle, &fx)?;
        let standalone_shells = overview_and_events::verify(world, &mut oracle, &fx, proj)?;
        insights_and_activity::verify(world, &fx, standalone_shells)?;
        multihost_and_preferences::verify(world, &fx)?;
        ui_probes::verify_ui_task_agent_mentions_and_mobile_mine(world)?;
        ui_probes::verify_desktop_missed_delta_catchup_during_pending_turn(world)?;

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
