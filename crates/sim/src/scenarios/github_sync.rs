//! Scenario #3 — GitHub synchronization:
//! no duplicate syncs/cards, ETag 304 reuse, zero card-revision churn on idle syncs,
//! coalesced rapid sync requests, multi-page pagination (`Link: rel="next"`),
//! stale response recovery (`inject_stale_response_once`), primary (403) & secondary (429)
//! rate limits, collaborator vs `external_pr` trust gating, `github.browse`/`github.detail`
//! fail-closed transport + restart cache persistence, `github.reference.*`,
//! `review.github_pr_file` contents & blob fallback, branch PR discovery + fast-fail CI +
//! PR activity hydration, cardless GitHub issue events + self-action receipt dedup,
//! `github.review.publish` authorization, and Kanban intake suppression / remote-closure edges.
use crate::{
    exec::{SimGitRepo, SimShellOutcome},
    github::{GitHubFault, SimCheckRun, SimComment, SimGitHub, SimIssue, SimReview},
    oracle::InvariantOracle,
    scenarios::finalize_digest,
    world::{SimWorldConfig, run_with_world},
};
use anyhow::{Context, Result, ensure};
use canban_types::{Card, CardContent, Clock, Event, EventSubscription};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

const CI_WATCHER_YAML: &str = r#"schema: 12
id: ci-watcher
name: CI Watcher
columns:
  - id: backlog
    name: Backlog
  - id: develop
    name: Develop
  - id: review
    name: Review
on:
  ci_fix:
    event: github.pr.ci_failed
    start_at: notify_ci_fail
steps:
  - id: notify_ci_fail
    uses: notify
    with:
      message: "CI failure noticed"
    next: done
  - id: done
    uses: complete
"#;

const CARDLESS_ISSUE_TRIAGE_YAML: &str = r#"schema: 12
id: issue-auto-triage
name: Issue Auto Triage
enabled: true
on:
  on_issue_opened:
    event: github.issue.opened
    cardless: true
    match:
      exclude_self: true
    start_at: filter
steps:
  - id: filter
    uses: script
    with:
      run: echo triage-issue
    next: check
  - id: check
    uses: condition
    with:
      pointer: /outputs/filter/matched
      equals: "true"
      then: alert
      otherwise: done
  - id: alert
    uses: notify
    with:
      message: "Matched new issue"
    next: done
  - id: done
    uses: complete
"#;

fn make_issue(number: u64, title: &str, author: &str, is_pr: bool) -> SimIssue {
    SimIssue {
        number,
        title: title.into(),
        body: format!("Body for #{number}"),
        state: "open".into(),
        author: author.into(),
        labels: vec![if is_pr { "pr" } else { "bug" }.into()],
        updated_at: "2026-06-01T00:00:00Z".into(),
        is_pr,
        draft: false,
        merged: false,
        head_sha: if is_pr {
            format!("sha-pr-{number}-v1")
        } else {
            String::new()
        },
        head_ref: if is_pr {
            format!("feat/pr-{number}")
        } else {
            String::new()
        },
        base_ref: if is_pr { "main".into() } else { String::new() },
        check_conclusion: is_pr.then(|| "success".into()),
    }
}

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "github_sync");
    cfg.remote_hosts = vec!["remote-a".into()];

    let main_digest = run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();

        let repo = "acme/canban-sim";
        world.github.add_repo(repo, 1001, "main");
        world.github.set_collaborators(repo, vec!["alice".into()]);
        world
            .github
            .upsert_issue(repo, make_issue(1, "Fix sync dedup", "alice", false));
        world
            .github
            .upsert_issue(repo, make_issue(2, "Add DST coverage", "alice", false));
        world
            .github
            .upsert_issue(repo, make_issue(3, "PR: Unified client", "alice", true));

        let dir = world.project_dir("gh-sync")?;
        let proj = world.client_call(
            "project.create",
            json!({ "host_id": "remote-a", "name": "GitHub Repo", "directory": dir }),
            None,
        )?;
        let pid = proj["id"].as_str().unwrap().to_owned();
        let raw_pid = canban_types::split_qualified_host_id(&pid)
            .map(|(_, r)| r.to_owned())
            .unwrap_or_else(|| pid.clone());

        let _ = world.client_call(
            "project.github",
            json!({
                "project_id": pid,
                "repository": repo,
                "intake": "all",
                "pr_intake": "all",
                "include_drafts": true,
            }),
            Some(&pid),
        )?;

        world.wait_until(15_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            let synced = snap
                .projects
                .iter()
                .find(|p| p.id == raw_pid)
                .and_then(|p| p.github.as_ref())
                .and_then(|g| g.synced_at)
                .is_some();
            Ok(synced && snap.cards.len() == 3)
        })?;
        oracle.check_step_invariants(world)?;

        // 1. Idle syncs reuse ETag 304 with zero card-revision churn and zero duplicate events.
        let snap_after_initial = world.server("remote-a").unwrap().snapshot()?;
        let rev_map_before: BTreeMap<String, u64> = snap_after_initial
            .cards
            .iter()
            .map(|c| (c.id.clone(), c.revision))
            .collect();
        let events_before = world.server("remote-a").unwrap().events()?.len();

        world.github.reset_stats();
        for _ in 0..3 {
            let _ = world.client_call("github.sync", json!({ "project_id": pid }), Some(&pid))?;
            world.advance(Duration::from_millis(200))?;
        }
        let idle_stats = world.github.stats();
        let snap_after_idle = world.server("remote-a").unwrap().snapshot()?;
        let events_after_idle = world.server("remote-a").unwrap().events()?.len();
        let rev_map_after: BTreeMap<String, u64> = snap_after_idle
            .cards
            .iter()
            .map(|c| (c.id.clone(), c.revision))
            .collect();
        ensure!(
            rev_map_after == rev_map_before,
            "Idle syncs mutated revisions!"
        );
        ensure!(
            events_after_idle == events_before,
            "Idle syncs emitted duplicate events!"
        );
        ensure!(idle_stats.responses_304 > 0, "Expected ETag 304 responses!");
        ensure!(idle_stats.total_requests <= 45);
        world.hit("github.idle_304_quiet");

        // 2. Rapid `github.sync.request` burst coalescing.
        world.github.reset_stats();
        for _ in 0..5 {
            let _ = world.client_call(
                "github.sync.request",
                json!({ "project_id": pid }),
                Some(&pid),
            )?;
        }
        world.advance(Duration::from_secs(2))?;
        ensure!(world.github.stats().total_requests <= 20);

        // 3. Primary rate limit (HTTP 403 + reset epoch) AND Secondary rate limit (HTTP 429 + Retry-After).
        let reset_epoch = (world.now_ms() / 1000) + 60;
        world.github.inject_primary_rate_limit(reset_epoch);
        let err_403 = world.client_call("github.sync", json!({ "project_id": pid }), Some(&pid));
        ensure!(err_403.is_err(), "Expected error on primary 403 rate limit");
        {
            let snap = world.server("remote-a").unwrap().snapshot()?;
            ensure!(snap.cards.len() == 3);
            let proj_gh = snap
                .projects
                .iter()
                .find(|p| p.id == raw_pid)
                .unwrap()
                .github
                .as_ref()
                .unwrap();
            ensure!(proj_gh.error.is_some());
        }
        world.hit("github.rate_limit_primary");
        // Advance past the 60s primary rate-limit reset window before testing secondary 429.
        world.advance(Duration::from_secs(61))?;

        world.github.inject_secondary_rate_limit(429, 30);
        let err_429 = world.client_call("github.sync", json!({ "project_id": pid }), Some(&pid));
        ensure!(
            err_429.is_err(),
            "Expected error on secondary 429 rate limit"
        );
        ensure!(world.server("remote-a").unwrap().snapshot()?.cards.len() == 3);
        world.hit("github.rate_limit_secondary");
        // Advance past the 30s secondary rate-limit Retry-After window before Phase 4.
        world.advance(Duration::from_secs(31))?;

        // 4. Stale response injection (`inject_stale_response_once`):
        //    Add issue #40 on GitHub, inject a stale empty issues response once, sync ->
        //    existing 3 cards must NEVER be dropped, then next sync imports #40 cleanly!
        world
            .github
            .upsert_issue(repo, make_issue(40, "After stale read", "alice", false));
        world
            .github
            .inject_stale_response_once("/issues", json!([]));
        let _ = world.client_call("github.sync", json!({ "project_id": pid }), Some(&pid))?;
        ensure!(
            world.server("remote-a").unwrap().snapshot()?.cards.len() >= 3,
            "Stale empty GitHub response must not delete imported cards"
        );
        // Real sync imports #40 and clears any prior error.
        let _ = world.client_call("github.sync", json!({ "project_id": pid }), Some(&pid))?;
        ensure!(
            world.server("remote-a").unwrap().snapshot()?.cards.len() == 4,
            "Expected issue #40 imported after stale response cleared"
        );
        world.hit("github.stale_response_recovery");

        // 5. Multi-page pagination (`Link: rel="next"`): add 33 more open issues (total 37 > 30 per_page)
        //    and verify all pages are imported cleanly without duplicates!
        for num in 100..133 {
            world.github.upsert_issue(
                repo,
                make_issue(num, &format!("Paged issue #{num}"), "alice", false),
            );
        }
        let _ = world.client_call("github.sync", json!({ "project_id": pid }), Some(&pid))?;
        let paged_count = world
            .server("remote-a")
            .unwrap()
            .snapshot()?
            .cards
            .iter()
            .filter(|c| c.project_id == raw_pid)
            .count();
        ensure!(
            paged_count == 37,
            "Multi-page GitHub pagination expected 37 cards on repo, got {paged_count}"
        );
        world.hit("github.pagination_multi_page");

        // Mutate PR #3 in-place and confirm zero duplicates.
        let mut pr3_upd = make_issue(3, "PR: Unified client (updated)", "alice", true);
        pr3_upd.updated_at = "2026-06-01T01:00:00Z".into();
        pr3_upd.head_sha = "sha-pr-3-v2".into();
        pr3_upd.check_conclusion = Some("failure".into());
        world.github.upsert_issue(repo, pr3_upd);
        let _ = world.client_call("github.sync", json!({ "project_id": pid }), Some(&pid))?;
        ensure!(
            world
                .server("remote-a")
                .unwrap()
                .snapshot()?
                .cards
                .iter()
                .filter(|c| c.project_id == raw_pid)
                .count()
                == 37
        );

        // 6. Collaborator trust gating & `external_pr` classification:
        //    Bind a second project with `intake: "collaborators"` & `pr_intake: "collaborators"`.
        //    Trusted collaborator `alice` passes; untrusted `mallory` MUST NOT pass!
        let trust_repo = "acme/trusted-only";
        world.github.add_repo(trust_repo, 2002, "main");
        world
            .github
            .set_collaborators(trust_repo, vec!["alice".into()]);
        world.github.upsert_issue(
            trust_repo,
            make_issue(1, "Trusted Collaborator Issue", "alice", false),
        );
        world.github.upsert_issue(
            trust_repo,
            make_issue(2, "Trusted Collaborator PR", "alice", true),
        );
        world.github.upsert_issue(
            trust_repo,
            make_issue(3, "Untrusted External Issue", "mallory", false),
        );
        world.github.upsert_issue(
            trust_repo,
            make_issue(4, "Untrusted External PR", "mallory", true),
        );

        let dir_trust = world.project_dir("gh-trust")?;
        let p_trust = world.client_call(
            "project.create",
            json!({ "host_id": "remote-a", "name": "Trust Gated Repo", "directory": dir_trust }),
            None,
        )?;
        let pid_trust = p_trust["id"].as_str().unwrap().to_owned();
        let raw_pid_trust = canban_types::split_qualified_host_id(&pid_trust)
            .map(|(_, r)| r.to_owned())
            .unwrap_or_else(|| pid_trust.clone());

        let _ = world.client_call(
            "project.github",
            json!({
                "project_id": pid_trust,
                "repository": trust_repo,
                "intake": "collaborators",
                "pr_intake": "collaborators",
                "include_drafts": true,
            }),
            Some(&pid_trust),
        )?;
        let _ = world.client_call(
            "github.sync",
            json!({ "project_id": pid_trust }),
            Some(&pid_trust),
        )?;
        world.advance(Duration::from_millis(200))?;

        let trust_cards: Vec<_> = world
            .server("remote-a")
            .unwrap()
            .snapshot()?
            .cards
            .into_iter()
            .filter(|c| c.project_id == raw_pid_trust)
            .collect();
        ensure!(
            trust_cards.len() == 2,
            "Collaborators intake must admit ONLY alice's 2 items (rejecting mallory), got {:?}",
            trust_cards.iter().map(|c| &c.title).collect::<Vec<_>>()
        );
        ensure!(
            !trust_cards.iter().any(|c| c.title.contains("Untrusted")),
            "Untrusted author mallory bypassed Collaborators intake!"
        );
        let alice_pr = trust_cards
            .iter()
            .find(|c| c.title == "Trusted Collaborator PR")
            .unwrap();
        ensure!(
            alice_pr.source_trust.as_deref() == Some("collaborator"),
            "Collaborator PR must have source_trust == collaborator, got {:?}",
            alice_pr.source_trust
        );
        world.hit("github.collaborator_trust_gating");

        // Opening `pr_intake: "all"` admits mallory's PR #4, tagged strictly as `external_pr`!
        let _ = world.client_call(
            "project.github",
            json!({
                "project_id": pid_trust,
                "repository": trust_repo,
                "intake": "collaborators",
                "pr_intake": "all",
                "include_drafts": true,
            }),
            Some(&pid_trust),
        )?;
        let _ = world.client_call(
            "github.sync",
            json!({ "project_id": pid_trust }),
            Some(&pid_trust),
        )?;
        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;

        let final_snap = world.server("remote-a").unwrap().snapshot()?;
        let mallory_pr = final_snap
            .cards
            .iter()
            .find(|c| c.project_id == raw_pid_trust && c.title == "Untrusted External PR")
            .expect("Expected mallory's PR imported after switching pr_intake=all");
        ensure!(
            mallory_pr.source_trust.as_deref() == Some("external_pr"),
            "External PR must carry source_trust == external_pr, got {:?}",
            mallory_pr.source_trust
        );
        ensure!(
            !final_snap
                .cards
                .iter()
                .any(|c| c.project_id == raw_pid_trust && c.title == "Untrusted External Issue"),
            "Untrusted issue must stay excluded while issue intake == collaborators"
        );
        world.hit("github.external_pr_trust");

        let proj_gh = final_snap
            .projects
            .iter()
            .find(|p| p.id == raw_pid)
            .unwrap()
            .github
            .as_ref()
            .unwrap();
        ensure!(
            proj_gh.error.is_none(),
            "Expected GitHub error cleared after recovery sync, got {:?}",
            proj_gh.error
        );

        // =========================================================================
        // 7. Fail-closed `github_transport` (`github.cli.status`, `card.create` author),
        //    `github.browse` pagination & restart cache persistence without mirroring bodies,
        //    `github.detail` (`overview`/`files`/`checks`/404), `github.reference.{add,remove}`,
        //    and `review.github_pr_file` (contents base64 + git blob fallback).
        // =========================================================================
        {
            // 7a. Fail-closed CLI status & `card.create` author without spawning `gh`.
            let cli_status = world.client_call("github.cli.status", json!({}), Some(&pid))?;
            ensure!(
                cli_status["installed"] == false && cli_status["state"] == "missing",
                "github.cli.status must report disabled/missing under injected transport: {cli_status}"
            );
            let local_ref_card = world.client_call(
                "card.create",
                json!({
                    "view": "full",
                    "project_id": pid,
                    "title": "Local Ref Card",
                    "body": "Local context",
                }),
                Some(&pid),
            )?;
            let ref_cid = local_ref_card["id"].as_str().unwrap().to_owned();
            let raw_ref_cid = canban_types::split_qualified_host_id(&ref_cid)
                .map(|(_, r)| r.to_owned())
                .unwrap_or_else(|| ref_cid.clone());
            ensure!(
                local_ref_card["created_by"] == "Local",
                "card.create without GitHub credentials must default created_by to Local without spawning gh: {local_ref_card}"
            );

            // 7b. `github.browse` notifications + multi-page issues without creating cards or mirroring bodies.
            world.github.set_notifications(vec![json!({
                "id": "n1",
                "unread": true,
                "repository": { "full_name": "acme/browse-only" },
                "subject": {
                    "type": "Issue",
                    "title": "Browse notification",
                    "url": "https://api.github.com/repos/acme/browse-only/issues/1"
                }
            })]);
            let notif_page = world.client_call(
                "github.browse",
                json!({ "kind": "notifications", "state": "inbox", "relation": "all", "page": 1 }),
                Some(&pid),
            )?;
            ensure!(
                notif_page["items"]
                    .as_array()
                    .is_some_and(|a| a.len() == 1 && a[0]["item"]["id"] == "n1"),
                "github.browse(notifications) must route through SimGitHub: {notif_page}"
            );

            let browse_repo = "acme/browse-only";
            world.github.add_repo(browse_repo, 3003, "main");
            for num in 1..=31u64 {
                let mut issue = make_issue(num, "REMOTE_BODY_SENTINEL", "alice", false);
                issue.body = "REMOTE_BODY_SENTINEL body prose".into();
                issue.updated_at = format!("2026-06-01T00:{:02}:00Z", num);
                world.github.upsert_issue(browse_repo, issue);
            }
            let browse_q = |page: u64| {
                json!({
                    "kind": "issues",
                    "repository": browse_repo,
                    "relation": "all",
                    "state": "open",
                    "query": "",
                    "page": page,
                })
            };
            let first_browse = world.client_call("github.browse", browse_q(1), Some(&pid))?;
            ensure!(
                first_browse["items"]
                    .as_array()
                    .is_some_and(|a| a.len() == 30)
                    && first_browse["has_next"] == true,
                "github.browse page 1 expected 30 items + has_next=true: {first_browse}"
            );
            let second_browse = world.client_call("github.browse", browse_q(2), Some(&pid))?;
            ensure!(
                second_browse["items"]
                    .as_array()
                    .is_some_and(|a| a.len() == 1)
                    && second_browse["has_next"] == false,
                "github.browse page 2 expected 1 item + has_next=false: {second_browse}"
            );
            // Zero cards created for browse-only repo and zero remote sentinel bodies mirrored in SQLite.
            {
                let srv_a = world.server("remote-a").unwrap();
                ensure!(
                    !srv_a.snapshot()?.cards.iter().any(|c| {
                        c.github_issue()
                            .is_some_and(|s| s.repository == browse_repo)
                    }),
                    "github.browse must never create cards"
                );
                let conn = rusqlite::Connection::open(srv_a.home.join("canban.sqlite"))?;
                let mut stmt = conn.prepare(
                    "SELECT data FROM projects UNION ALL SELECT data FROM cards UNION ALL SELECT data FROM events",
                )?;
                let all_rows: Vec<String> = stmt
                    .query_map([], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                ensure!(
                    !all_rows.iter().any(|t| t.contains("REMOTE_BODY_SENTINEL")),
                    "github.browse must never mirror remote issue bodies into SQLite"
                );
            }
            // Restart server and verify cached browse page survives even with host GitHub offline!
            world.bounce_server("remote-a")?;
            world.heal_and_quiesce(15_000)?;
            world.github.set_host_offline("remote-a", true);
            let cached_after_bounce =
                world.client_call("github.browse", browse_q(1), Some(&pid))?;
            world.github.set_host_offline("remote-a", false);
            ensure!(
                cached_after_bounce["items"] == first_browse["items"]
                    && cached_after_bounce["cached"] == true,
                "github.browse cache must survive AppServer restart without hitting GitHub"
            );

            // 7c. `github.detail` routes through SimGitHub and fails closed on 404.
            let detail_ok = world.client_call(
                "github.detail",
                json!({
                    "reference": {
                        "repository": browse_repo,
                        "kind": "issue",
                        "number": 1,
                        "url": format!("https://github.com/{browse_repo}/issues/1"),
                    },
                    "section": "overview",
                    "refresh": true,
                }),
                Some(&pid),
            )?;
            ensure!(
                detail_ok["data"]["number"] == 1,
                "github.detail overview mismatch: {detail_ok}"
            );
            let detail_404 = world.client_call(
                "github.detail",
                json!({
                    "reference": {
                        "repository": browse_repo,
                        "kind": "issue",
                        "number": 9999,
                        "url": format!("https://github.com/{browse_repo}/issues/9999"),
                    },
                    "section": "overview",
                    "refresh": true,
                }),
                Some(&pid),
            );
            ensure!(
                detail_404.is_err(),
                "github.detail on missing issue must fail closed without falling back to gh"
            );

            // 7d. `github.reference.add` & `github.reference.remove`: normalization, local identity,
            //     optimistic revision check, and zero agent spawns.
            let ref_rev = local_ref_card["revision"].as_u64().unwrap();
            let added_ref = world.client_call(
                "github.reference.add",
                json!({
                    "view": "full",
                    "card_id": ref_cid,
                    "revision": ref_rev,
                    "url": "https://github.com/acme/canban-sim/pull/3/files",
                }),
                Some(&pid),
            )?;
            let saved_ref_card: Card = serde_json::from_value(added_ref)?;
            ensure!(
                saved_ref_card.content == CardContent::Local
                    && saved_ref_card.github_links.len() == 1
                    && saved_ref_card.github_links[0].url
                        == "https://github.com/acme/canban-sim/pull/3",
                "github.reference.add failed normalization or altered local identity: {saved_ref_card:?}"
            );
            // Stale revision must be rejected.
            let stale_ref = world.client_call(
                "github.reference.add",
                json!({
                    "card_id": ref_cid,
                    "revision": ref_rev,
                    "url": "https://github.com/acme/canban-sim/issues/2",
                }),
                Some(&pid),
            );
            ensure!(
                stale_ref.is_err(),
                "github.reference.add must reject stale revision"
            );
            ensure!(
                world
                    .server("remote-a")
                    .unwrap()
                    .snapshot()?
                    .terminals
                    .iter()
                    .all(|t| t.agent.is_none()),
                "Adding GitHub reference must never spawn an Agent"
            );
            let removed_ref = world.client_call(
                "github.reference.remove",
                json!({
                    "view": "full",
                    "card_id": ref_cid,
                    "revision": saved_ref_card.revision,
                    "reference": saved_ref_card.github_links[0],
                }),
                Some(&pid),
            )?;
            let removed_card: Card = serde_json::from_value(removed_ref)?;
            ensure!(
                removed_card.github_links.is_empty(),
                "github.reference.remove did not clear reference: {removed_card:?}"
            );
            let _ = world.client_call(
                "card.remove",
                json!({ "card_id": ref_cid, "revision": removed_card.revision }),
                Some(&pid),
            )?;
            let _ = raw_ref_cid;

            // 7e. `review.github_pr_file`: decodes `/contents` base64 AND falls back to `/git/blobs/<sha>`.
            let file_sha = "1234567890abcdef1234567890abcdef12345678";
            let blob_sha = "abcdef1234567890abcdef1234567890abcdef12";
            // "alpha\nbeta\ngamma\n" in base64 with trailing newline
            world.github.set_file_contents(
                browse_repo,
                file_sha,
                "src/main.rs",
                json!({
                    "encoding": "base64",
                    "content": "YWxwaGEKYmV0YQpnYW1tYQo=\n",
                }),
            );
            let small_file = world.client_call(
                "review.github_pr_file",
                json!({
                    "repository": browse_repo,
                    "sha": file_sha,
                    "path": "src/main.rs",
                }),
                Some(&pid),
            )?;
            ensure!(
                small_file["total_lines"] == 3
                    && small_file["lines"] == json!(["alpha", "beta", "gamma"]),
                "review.github_pr_file /contents decode mismatch: {small_file}"
            );
            // Large file: /contents omits base64 (`encoding: "none"`) -> falls back to /git/blobs/<blob_sha>.
            world.github.set_file_contents(
                browse_repo,
                file_sha,
                "src/big.rs",
                json!({
                    "encoding": "none",
                    "sha": blob_sha,
                }),
            );
            // "row1\nrow2\n" in base64
            world.github.set_git_blob(
                browse_repo,
                blob_sha,
                json!({
                    "encoding": "base64",
                    "content": "cm93MQpyb3cyCg==",
                }),
            );
            let big_file = world.client_call(
                "review.github_pr_file",
                json!({
                    "repository": browse_repo,
                    "sha": file_sha,
                    "path": "src/big.rs",
                }),
                Some(&pid),
            )?;
            ensure!(
                big_file["total_lines"] == 2 && big_file["lines"] == json!(["row1", "row2"]),
                "review.github_pr_file /git/blobs fallback mismatch: {big_file}"
            );

            // Also exercise `github.detail` `files` and `checks` sections on a PR.
            let mut files_pr = make_issue(50, "PR with files", "alice", true);
            files_pr.head_sha = file_sha.into();
            world.github.upsert_issue(browse_repo, files_pr);
            world.github.set_pr_files(
                browse_repo,
                50,
                vec![json!({
                    "filename": "src/main.rs",
                    "status": "modified",
                    "additions": 3,
                    "deletions": 1,
                    "patch": "@@ -1 +1,3 @@\n+alpha\n+beta\n+gamma",
                })],
            );
            let pr_files_detail = world.client_call(
                "github.detail",
                json!({
                    "reference": {
                        "repository": browse_repo,
                        "kind": "pr",
                        "number": 50,
                        "url": format!("https://github.com/{browse_repo}/pull/50"),
                    },
                    "section": "files",
                    "head": file_sha,
                }),
                Some(&pid),
            )?;
            ensure!(
                pr_files_detail["data"]
                    .as_array()
                    .is_some_and(|a| a.len() == 1 && a[0]["filename"] == "src/main.rs"),
                "github.detail(files) mismatch: {pr_files_detail}"
            );
            let pr_checks_detail = world.client_call(
                "github.detail",
                json!({
                    "reference": {
                        "repository": browse_repo,
                        "kind": "pr",
                        "number": 50,
                        "url": format!("https://github.com/{browse_repo}/pull/50"),
                    },
                    "section": "checks",
                    "head": file_sha,
                }),
                Some(&pid),
            )?;
            ensure!(
                pr_checks_detail["data"]["check_runs"].is_array(),
                "github.detail(checks) mismatch: {pr_checks_detail}"
            );

            world.hit("github.browse_and_references");
        }

        // =========================================================================
        // 8. Branch PR discovery + Option B fast-fail CI + workflow trigger + dedup + rerun,
        //    PR activity updates + ephemeral `projected_body` hydration,
        //    cardless GitHub issue events (`opened` vs `discovered`, `exclude_self`, script env isolation),
        //    self-action receipt dedup & linked-PR double-fire avoidance,
        //    and `github.review.publish` step authorization & empty-draft skip.
        // =========================================================================
        {
            // Configure GitHub credential login `"bot-owner"` on `remote-a` so `self_action` /
            // `exclude_self` run against a real authenticated identity while HTTP stays 100% on `SimGitHub`.
            {
                let srv_home = world.server("remote-a").unwrap().home.clone();
                let cred_dir = srv_home.join("credentials");
                std::fs::create_dir_all(&cred_dir)?;
                let cred_path = cred_dir.join("github.json");
                let cred_bytes = serde_json::to_vec(&json!({
                    "client_id": canban_github::auth::CLIENT_ID,
                    "login": "bot-owner",
                    "access_token": "sim-fixture-token",
                    "refresh_token": null,
                    "expires_at": null,
                }))?;
                std::fs::write(&cred_path, &cred_bytes)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&cred_dir, std::fs::Permissions::from_mode(0o700))?;
                    std::fs::set_permissions(&cred_path, std::fs::Permissions::from_mode(0o600))?;
                }
            }
            world.bounce_server("remote-a")?;
            world.heal_and_quiesce(15_000)?;

            let exec = world
                .exec_runner("remote-a")
                .context("remote-a SimExec unavailable")?;

            // 8a. Branch PR discovery, fast-fail CI, dedup, rerun, workflow trigger, & ephemeral checks_summary.
            let ci_repo = "acme/ci-flow";
            world.github.add_repo(ci_repo, 4004, "main");
            let ci_dir = world.project_dir("gh-ci-flow")?;
            let mut ci_git = SimGitRepo::default();
            ci_git
                .remotes
                .insert("origin".into(), format!("https://github.com/{ci_repo}.git"));
            exec.register_git_repo(&ci_dir, ci_git);

            let ci_proj = world.client_call(
                "project.create",
                json!({ "host_id": "remote-a", "name": "CI Flow", "directory": ci_dir }),
                None,
            )?;
            let pid_ci = ci_proj["id"].as_str().unwrap().to_owned();
            let _ = world.client_call(
                "project.github",
                json!({
                    "project_id": pid_ci,
                    "repository": ci_repo,
                    "intake": "off",
                    "pr_intake": "off",
                }),
                Some(&pid_ci),
            )?;
            let ci_sources = world.client_call(
                "workflow.sources",
                json!({ "project_id": pid_ci }),
                Some(&pid_ci),
            )?;
            let _ = world.client_call(
                "workflow.apply",
                json!({
                    "project_id": pid_ci,
                    "revision": ci_sources["revision"],
                    "sources": [{ "filename": "development.yaml", "source": CI_WATCHER_YAML }],
                }),
                Some(&pid_ci),
            )?;

            let wt_ci = world.client_call(
                "worktree.create",
                json!({
                    "project_id": pid_ci,
                    "branch": "feat/track-pr-ci",
                    "launch": "none",
                }),
                Some(&pid_ci),
            )?;
            let wt_ci_id = wt_ci["worktree"]["id"].as_str().unwrap().to_owned();
            let ci_card = world.client_call(
                "worktree.promote",
                json!({
                    "worktree_id": wt_ci_id,
                    "title": "Track PR CI",
                    "body": "Verify PR CI tracking",
                }),
                Some(&pid_ci),
            )?;
            let cid_ci = ci_card["id"].as_str().unwrap().to_owned();
            let raw_cid_ci = canban_types::split_qualified_host_id(&cid_ci)
                .map(|(_, r)| r.to_owned())
                .unwrap_or_else(|| cid_ci.clone());
            let ci_branch = world
                .server("remote-a")
                .unwrap()
                .snapshot()?
                .cards
                .into_iter()
                .find(|c| c.id == raw_cid_ci)
                .and_then(|c| c.branch)
                .context("worktree.promote did not assign card branch")?;

            let sha1 = "1111111111111111111111111111111111111111";
            let sha2 = "2222222222222222222222222222222222222222";
            let mut pr148 = make_issue(148, "PR: Track CI", "bot-owner", true);
            pr148.head_ref = ci_branch.clone();
            pr148.head_sha = sha1.into();
            world.github.upsert_issue(ci_repo, pr148.clone());
            // Option B fast-fail: clippy failed while test is still in_progress.
            world.github.set_check_runs(
                ci_repo,
                sha1,
                vec![
                    SimCheckRun {
                        id: 901,
                        name: "clippy".into(),
                        status: "completed".into(),
                        conclusion: Some("failure".into()),
                    },
                    SimCheckRun {
                        id: 902,
                        name: "test".into(),
                        status: "in_progress".into(),
                        conclusion: None,
                    },
                ],
            );

            let _ = world.client_call(
                "github.sync",
                json!({ "project_id": pid_ci }),
                Some(&pid_ci),
            )?;
            world.wait_until(10_000, |w| {
                let snap = w.server("remote-a").unwrap().snapshot()?;
                Ok(snap.workflow_runs.iter().any(|r| {
                    r.card_id.as_deref() == Some(raw_cid_ci.as_str())
                        && r.workflow_id == "ci-watcher"
                }))
            })?;

            {
                let srv = world.server("remote-a").unwrap();
                let snap = srv.snapshot()?;
                let c1 = snap.cards.iter().find(|c| c.id == raw_cid_ci).unwrap();
                let pr = c1.pull_request.as_ref().context("PR #148 not linked")?;
                ensure!(pr.number == 148 && pr.checks == "failure");
                let summary = pr
                    .checks_summary
                    .as_ref()
                    .context("missing checks_summary")?;
                ensure!(
                    summary.failed == 1
                        && summary.running == 1
                        && summary.failed_checks.len() == 1
                        && summary.failed_checks[0].name == "clippy",
                    "fast-fail checks_summary mismatch: {summary:?}"
                );
                ensure!(
                    c1.attention.is_none(),
                    "Automated CI workflow must clear passive CI attention banner, got {:?}",
                    c1.attention
                );
                let wf_run = snap
                    .workflow_runs
                    .iter()
                    .find(|r| {
                        r.card_id.as_deref() == Some(raw_cid_ci.as_str())
                            && r.workflow_id == "ci-watcher"
                    })
                    .unwrap();
                ensure!(
                    wf_run.inputs["trigger_event"]["kind"] == "github.pr.ci_failed"
                        && wf_run.inputs["trigger_event"]["data"]["number"] == 148,
                    "ci-watcher trigger payload mismatch: {:?}",
                    wf_run.inputs
                );
                let evs = srv.events()?;
                ensure!(
                    evs.iter()
                        .filter(|e| e.card_id == raw_cid_ci && e.kind == "github.pr.ci_failed")
                        .count()
                        == 1
                        && evs
                            .iter()
                            .any(|e| e.card_id == raw_cid_ci && e.kind == "github.pr_linked"),
                    "Expected exactly 1 github.pr.ci_failed and github.pr_linked"
                );
            }

            // Repeated refresh on same SHA & outcome must NOT emit duplicate ci_failed.
            let _ = world.client_call(
                "github.pr.refresh",
                json!({ "card_id": cid_ci }),
                Some(&pid_ci),
            )?;
            ensure!(
                world
                    .server("remote-a")
                    .unwrap()
                    .events()?
                    .iter()
                    .filter(|e| e.card_id == raw_cid_ci && e.kind == "github.pr.ci_failed")
                    .count()
                    == 1,
                "Repeated github.pr.refresh emitted duplicate github.pr.ci_failed"
            );

            // Re-run transitions to `running`, then `success` -> emits `github.pr.ci_succeeded`.
            world.github.set_check_runs(
                ci_repo,
                sha1,
                vec![
                    SimCheckRun {
                        id: 901,
                        name: "clippy".into(),
                        status: "in_progress".into(),
                        conclusion: None,
                    },
                    SimCheckRun {
                        id: 902,
                        name: "test".into(),
                        status: "in_progress".into(),
                        conclusion: None,
                    },
                ],
            );
            let _ = world.client_call(
                "github.pr.refresh",
                json!({ "card_id": cid_ci }),
                Some(&pid_ci),
            )?;
            ensure!(
                world
                    .server("remote-a")
                    .unwrap()
                    .snapshot()?
                    .cards
                    .iter()
                    .find(|c| c.id == raw_cid_ci)
                    .unwrap()
                    .pull_request
                    .as_ref()
                    .unwrap()
                    .checks
                    == "running"
            );

            world.github.set_check_runs(
                ci_repo,
                sha1,
                vec![
                    SimCheckRun {
                        id: 901,
                        name: "clippy".into(),
                        status: "completed".into(),
                        conclusion: Some("success".into()),
                    },
                    SimCheckRun {
                        id: 902,
                        name: "test".into(),
                        status: "completed".into(),
                        conclusion: Some("success".into()),
                    },
                ],
            );
            let _ = world.client_call(
                "github.pr.refresh",
                json!({ "card_id": cid_ci }),
                Some(&pid_ci),
            )?;
            {
                let srv = world.server("remote-a").unwrap();
                let snap = srv.snapshot()?;
                let pr_ok = snap
                    .cards
                    .iter()
                    .find(|c| c.id == raw_cid_ci)
                    .unwrap()
                    .pull_request
                    .as_ref()
                    .unwrap();
                ensure!(pr_ok.checks == "success");
                ensure!(
                    srv.events()?
                        .iter()
                        .filter(|e| e.card_id == raw_cid_ci && e.kind == "github.pr.ci_succeeded")
                        .count()
                        == 1
                );
                // Durable SQLite `cards` JSON must NOT store ephemeral `checks_summary`.
                let conn = rusqlite::Connection::open(srv.home.join("canban.sqlite"))?;
                let raw_card: String =
                    conn.query_row("SELECT data FROM cards WHERE id=?1", [&raw_cid_ci], |r| {
                        r.get(0)
                    })?;
                ensure!(
                    !raw_card.contains("checks_summary"),
                    "Durable SQLite cards JSON must not persist checks_summary"
                );
            }

            // 8b. PR activity updates: new head SHA + `/compare` commits + issue comment +
            //     inline review comment + CHANGES_REQUESTED review + ephemeral `projected_body` hydration.
            let mut pr148_v2 = pr148;
            pr148_v2.head_sha = sha2.into();
            pr148_v2.updated_at = "2026-06-01T02:00:00Z".into();
            world.github.upsert_issue(ci_repo, pr148_v2);
            world.github.set_check_runs(
                ci_repo,
                sha2,
                vec![SimCheckRun {
                    id: 903,
                    name: "test".into(),
                    status: "completed".into(),
                    conclusion: Some("success".into()),
                }],
            );
            world.github.set_compare(
                ci_repo,
                sha1,
                sha2,
                json!([
                    {"sha": sha2, "commit": {"message": "Fix edge case"}, "author": {"login": "alice"}}
                ]),
            );
            let _ = world.github.add_issue_comment(
                ci_repo,
                148,
                "alice",
                "Remote PR discussion body should stay ephemeral",
                "2026-06-01T02:01:00Z",
            );
            let _ = world.github.add_pr_review_comment(
                ci_repo,
                148,
                SimComment {
                    id: 9002,
                    issue_number: 148,
                    author: "bob".into(),
                    body: "Inline review comment body".into(),
                    updated_at: "2026-06-01T02:02:00Z".into(),
                    path: Some("crates/ui/src/overview.rs".into()),
                    line: Some(42),
                    side: Some("RIGHT".into()),
                    in_reply_to_id: None,
                },
            );
            let _ = world.github.add_pr_review(
                ci_repo,
                148,
                SimReview {
                    id: 9003,
                    author: "bob".into(),
                    state: "CHANGES_REQUESTED".into(),
                    body: "Please address inline note".into(),
                    commit_id: sha2.into(),
                    submitted_at: "2026-06-01T02:03:00Z".into(),
                },
            );

            let _ = world.client_call(
                "github.pr.refresh",
                json!({ "card_id": cid_ci }),
                Some(&pid_ci),
            )?;
            {
                let srv = world.server("remote-a").unwrap();
                let updated_card = srv
                    .snapshot()?
                    .cards
                    .into_iter()
                    .find(|c| c.id == raw_cid_ci)
                    .unwrap();
                ensure!(
                    updated_card
                        .attention
                        .as_deref()
                        .is_some_and(|a| a.starts_with("Changes requested on PR #148")),
                    "Expected Changes requested attention banner, got {:?}",
                    updated_card.attention
                );
            }
            let tl_page = world.client_call(
                "timeline.list",
                json!({ "card_id": cid_ci, "view": "full", "tail": true, "limit": 100 }),
                Some(&pid_ci),
            )?;
            let tl_events: Vec<Event> = serde_json::from_value(tl_page["events"].clone())?;
            let upd_ev = tl_events
                .iter()
                .find(|e| e.kind == "github.pr.updated")
                .context("missing github.pr.updated")?;
            ensure!(
                upd_ev.data["commits"][0].as_str() == Some("2222222 · Fix edge case"),
                "github.pr.updated compare commit mismatch: {:?}",
                upd_ev.data
            );
            let issue_cmt = tl_events
                .iter()
                .find(|e| e.kind == "github.pr.commented" && e.data["kind"] == "issue_comment")
                .context("missing issue_comment github.pr.commented")?;
            ensure!(
                issue_cmt.data["projected_body"].as_str()
                    == Some("Remote PR discussion body should stay ephemeral"),
                "issue_comment projected_body mismatch: {:?}",
                issue_cmt.data
            );
            let inline_cmt = tl_events
                .iter()
                .find(|e| e.kind == "github.pr.commented" && e.data["kind"] == "review_comment")
                .context("missing review_comment github.pr.commented")?;
            ensure!(
                inline_cmt.data["projected_body"].as_str() == Some("Inline review comment body")
                    && inline_cmt.data["line"].as_u64() == Some(42),
                "review_comment projected_body/line mismatch: {:?}",
                inline_cmt.data
            );
            let rev_ev = tl_events
                .iter()
                .find(|e| e.kind == "github.pr.reviewed")
                .context("missing github.pr.reviewed")?;
            ensure!(
                rev_ev.data["state"].as_str() == Some("CHANGES_REQUESTED")
                    && rev_ev.data["projected_body"].as_str() == Some("Please address inline note"),
                "github.pr.reviewed mismatch: {:?}",
                rev_ev.data
            );
            // Durable SQLite `events` JSON must NEVER mirror remote prose bodies or `projected_body`.
            {
                let srv = world.server("remote-a").unwrap();
                let conn = rusqlite::Connection::open(srv.home.join("canban.sqlite"))?;
                let mut stmt = conn.prepare("SELECT data FROM events WHERE card_id=?1")?;
                let raw_evs: Vec<String> = stmt
                    .query_map([&raw_cid_ci], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                for raw in raw_evs {
                    ensure!(
                        !raw.contains("Remote PR discussion body should stay ephemeral")
                            && !raw.contains("Inline review comment body")
                            && !raw.contains("Please address inline note")
                            && !raw.contains("projected_body"),
                        "Durable SQLite event mirrored remote PR prose: {raw}"
                    );
                }
            }

            // 8c. Cardless GitHub issue events (`opened` vs `discovered`, `exclude_self`,
            //     `script -> condition -> notify -> complete`, env isolation) +
            //     self-action receipt dedup & linked-PR double-fire avoidance.
            let widgets_repo = "acme/widgets";
            world.github.add_repo(widgets_repo, 9001, "main");
            let widgets_dir = world.project_dir("gh-widgets")?;
            let mut widgets_git = SimGitRepo::default();
            widgets_git.remotes.insert(
                "origin".into(),
                format!("https://github.com/{widgets_repo}.git"),
            );
            exec.register_git_repo(&widgets_dir, widgets_git);

            let widgets_proj = world.client_call(
                "project.create",
                json!({ "host_id": "remote-a", "name": "Cardless Repo", "directory": widgets_dir }),
                None,
            )?;
            let pid_w = widgets_proj["id"].as_str().unwrap().to_owned();
            let raw_pid_w = canban_types::split_qualified_host_id(&pid_w)
                .map(|(_, r)| r.to_owned())
                .unwrap_or_else(|| pid_w.clone());
            let _ = world.client_call(
                "project.github",
                json!({
                    "project_id": pid_w,
                    "repository": widgets_repo,
                    "intake": "off",
                    "pr_intake": "off",
                }),
                Some(&pid_w),
            )?;

            // Seed pre-baseline issues #10 and #50 (older than SIM_EPOCH_BASE_MS `2023-11-14`)
            // and PR #77 linked to a Card on `acme/widgets`.
            let mut old_issue_10 = make_issue(10, "Old issue", "alice", false);
            old_issue_10.updated_at = "2023-01-01T00:00:00Z".into();
            world.github.upsert_issue(widgets_repo, old_issue_10);
            world
                .github
                .set_issue_created_at(widgets_repo, 10, "2023-01-01T00:00:00Z");

            let mut issue_50 = make_issue(50, "Receipt target issue", "alice", false);
            issue_50.updated_at = "2023-01-01T00:00:00Z".into();
            world.github.upsert_issue(widgets_repo, issue_50);
            world
                .github
                .set_issue_created_at(widgets_repo, 50, "2023-01-01T00:00:00Z");

            let wt_pr77 = world.client_call(
                "worktree.create",
                json!({
                    "project_id": pid_w,
                    "branch": "feat/pr-77",
                    "launch": "none",
                }),
                Some(&pid_w),
            )?;
            let wt_pr77_id = wt_pr77["worktree"]["id"].as_str().unwrap().to_owned();
            let pr77_card = world.client_call(
                "worktree.promote",
                json!({
                    "worktree_id": wt_pr77_id,
                    "title": "PR #77",
                    "body": "Linked PR dedup check",
                }),
                Some(&pid_w),
            )?;
            let cid_pr77 = pr77_card["id"].as_str().unwrap().to_owned();
            let raw_cid_pr77 = canban_types::split_qualified_host_id(&cid_pr77)
                .map(|(_, r)| r.to_owned())
                .unwrap_or_else(|| cid_pr77.clone());
            let pr77_branch = world
                .server("remote-a")
                .unwrap()
                .snapshot()?
                .cards
                .into_iter()
                .find(|c| c.id == raw_cid_pr77)
                .and_then(|c| c.branch)
                .context("PR #77 card missing branch")?;
            let mut pr77 = make_issue(77, "Linked PR #77", "alice", true);
            pr77.head_ref = pr77_branch;
            pr77.head_sha = "7777777777777777777777777777777777777777".into();
            pr77.updated_at = "2023-01-01T00:00:00Z".into();
            world.github.upsert_issue(widgets_repo, pr77);
            world
                .github
                .set_issue_created_at(widgets_repo, 77, "2023-01-01T00:00:00Z");

            // Apply cardless issue workflow and scripted `filter` output.
            exec.set_script_default(
                "filter",
                SimShellOutcome::ok("filtered issue\n").with_output("matched", "true"),
            );
            let w_sources = world.client_call(
                "workflow.sources",
                json!({ "project_id": pid_w }),
                Some(&pid_w),
            )?;
            let _ = world.client_call(
                "workflow.apply",
                json!({
                    "project_id": pid_w,
                    "revision": w_sources["revision"],
                    "sources": [{ "filename": "issue-triage.yaml", "source": CARDLESS_ISSUE_TRIAGE_YAML }],
                }),
                Some(&pid_w),
            )?;

            // Verify authoring bound `selector.repository` and `exclude_self: true`.
            let subs: Vec<EventSubscription> = serde_json::from_value(world.client_call(
                "subscription.list",
                json!({}),
                Some(&pid_w),
            )?)?;
            let sub = subs
                .iter()
                .find(|s| s.id.contains("issue-auto-triage"))
                .context("missing compiled issue-auto-triage subscription")?;
            ensure!(
                sub.selector.repository.as_deref() == Some(widgets_repo)
                    && sub.selector.exclude_self,
                "cardless subscription selector mismatch: {:?}",
                sub.selector
            );

            // 1st sync: establishes repo watermark (`baseline_at`) + emits `discovered` for #10 + links PR #77.
            let _ =
                world.client_call("github.sync", json!({ "project_id": pid_w }), Some(&pid_w))?;
            world.advance(Duration::from_millis(200))?;

            // Establish discussion baseline on issue #50 before writing a comment via Canban.
            let _ = world.client_call(
                "github.detail",
                json!({
                    "reference": {
                        "repository": widgets_repo,
                        "kind": "issue",
                        "number": 50,
                        "url": format!("https://github.com/{widgets_repo}/issues/50"),
                    },
                    "section": "discussion",
                    "refresh": true,
                }),
                Some(&pid_w),
            )?;

            exec.clear_recorded_commands();

            // Now create post-baseline issues #11 (`alice`) and #12 (`bot-owner` -> self_action),
            // post a Canban-written comment on #50 under a DIFFERENT GitHub login (`secondary-pat-bot`),
            // and add an external comment on linked PR #77!
            let mut issue_11 = make_issue(11, "Brand new issue", "alice", false);
            issue_11.updated_at = "2026-06-01T00:05:00Z".into();
            world.github.upsert_issue(widgets_repo, issue_11);
            world
                .github
                .set_issue_created_at(widgets_repo, 11, "2026-06-01T00:05:00Z");

            let mut issue_12 = make_issue(12, "Self-created issue", "bot-owner", false);
            issue_12.updated_at = "2026-06-01T00:06:00Z".into();
            world.github.upsert_issue(widgets_repo, issue_12);
            world
                .github
                .set_issue_created_at(widgets_repo, 12, "2026-06-01T00:06:00Z");

            world.github.set_login("secondary-pat-bot");
            let remote_cmt = world.client_call(
                "github.remote.comment",
                json!({
                    "reference": {
                        "repository": widgets_repo,
                        "kind": "issue",
                        "number": 50,
                        "url": format!("https://github.com/{widgets_repo}/issues/50"),
                    },
                    "body": "Automated reply",
                    "request_key": format!("rcpt-cmt-{seed}"),
                }),
                Some(&pid_w),
            )?;
            world.github.set_login("bot");
            ensure!(
                remote_cmt["state"] == "published",
                "github.remote.comment expected published: {remote_cmt}"
            );
            let receipt_comment_id = remote_cmt["id"]
                .as_u64()
                .context("github.remote.comment missing published id")?;

            let _ = world.github.add_issue_comment(
                widgets_repo,
                77,
                "reviewer",
                "External PR #77 comment",
                "2026-06-01T01:05:00Z",
            );

            // 2nd sync: polls post-baseline issues & repo comments and fires cardless workflow!
            let _ =
                world.client_call("github.sync", json!({ "project_id": pid_w }), Some(&pid_w))?;
            world.wait_until(10_000, |w| {
                let snap = w.server("remote-a").unwrap().snapshot()?;
                Ok(snap.workflow_runs.iter().any(|r| {
                    r.is_cardless()
                        && r.workflow_id == "issue-auto-triage"
                        && r.state == "completed"
                }))
            })?;

            {
                let srv = world.server("remote-a").unwrap();
                let snap = srv.snapshot()?;
                let evs = srv.events()?;
                ensure!(
                    evs.iter().any(|e| {
                        e.kind == "github.issue.discovered"
                            && e.data["repository"] == widgets_repo
                            && e.data["number"] == 10
                    }) && !evs.iter().any(|e| {
                        e.kind == "github.issue.opened"
                            && e.data["repository"] == widgets_repo
                            && e.data["number"] == 10
                    }),
                    "Pre-baseline issue #10 must emit discovered, not opened"
                );
                let opened_11 = evs
                    .iter()
                    .find(|e| {
                        e.kind == "github.issue.opened"
                            && e.data["repository"] == widgets_repo
                            && e.data["number"] == 11
                    })
                    .context("post-baseline issue #11 must emit github.issue.opened")?;
                ensure!(
                    opened_11.actor == "github:alice" && opened_11.data["self_action"] == false,
                    "issue #11 opened actor/self_action mismatch: {opened_11:?}"
                );
                let opened_12 = evs
                    .iter()
                    .find(|e| {
                        e.kind == "github.issue.opened"
                            && e.data["repository"] == widgets_repo
                            && e.data["number"] == 12
                    })
                    .context(
                        "self issue #12 must emit github.issue.opened with self_action=true",
                    )?;
                ensure!(
                    opened_12.actor == "github:bot-owner" && opened_12.data["self_action"] == true,
                    "issue #12 opened actor/self_action mismatch: {opened_12:?}"
                );

                // Exactly ONE cardless WorkflowRun (for #11; #10 discovered, #12 suppressed by exclude_self).
                let cardless_runs: Vec<_> = snap
                    .workflow_runs
                    .iter()
                    .filter(|r| r.is_cardless() && r.workflow_id == "issue-auto-triage")
                    .collect();
                ensure!(
                    cardless_runs.len() == 1 && cardless_runs[0].state == "completed",
                    "Expected exactly 1 completed cardless WorkflowRun, got {cardless_runs:?}"
                );
                ensure!(
                    cardless_runs[0]
                        .outputs
                        .get("filter")
                        .and_then(|m| m.get("matched"))
                        .and_then(serde_json::Value::as_str)
                        == Some("true"),
                    "cardless script output missing matched=true"
                );
                ensure!(
                    snap.notices
                        .iter()
                        .any(|n| n.project_id == raw_pid_w && n.message == "Matched new issue"),
                    "Condition step must branch to alert Notify step"
                );

                // Verify script env isolation via recorded SimExec CommandSpec!
                let script_cmd = exec
                    .recorded_commands()
                    .into_iter()
                    .find(|c| {
                        c.env_set.get("CANBAN_STEP_ID").map(String::as_str) == Some("filter")
                            && c.env_set.get("CANBAN_WORKFLOW").map(String::as_str)
                                == Some("issue-auto-triage")
                    })
                    .context("missing recorded CommandSpec for cardless filter script")?;
                ensure!(
                    script_cmd
                        .env_set
                        .get("CANBAN_ISSUE_NUMBER")
                        .map(String::as_str)
                        == Some("11")
                        && !script_cmd.env_set.contains_key("CANBAN_PR_NUMBER")
                        && script_cmd
                            .env_set
                            .get("CANBAN_GITHUB_REPO")
                            .map(String::as_str)
                            == Some(widgets_repo)
                        && script_cmd
                            .env_set
                            .get("CANBAN_SOURCE_TRUST")
                            .map(String::as_str)
                            == Some("external"),
                    "Cardless github.issue.* script env isolation mismatch: {:?}",
                    script_cmd.env_set
                );

                // Self-action receipt dedup: comment posted under `secondary-pat-bot` is marked `self_action: true`!
                let rcpt_ev = evs
                    .iter()
                    .find(|e| {
                        e.kind == "github.issue.comment_created"
                            && e.data["repository"] == widgets_repo
                            && e.data["item_id"] == receipt_comment_id
                    })
                    .context("missing github.issue.comment_created for receipt-tracked comment")?;
                ensure!(
                    rcpt_ev.actor == "github:secondary-pat-bot"
                        && rcpt_ev.data["self_action"] == true,
                    "Receipt-tracked comment must mark self_action=true across logins: {rcpt_ev:?}"
                );
                // PR #77 with linked PR Card must NOT emit duplicate `github.pr.comment_created`.
                ensure!(
                    !evs.iter().any(|e| {
                        e.kind == "github.pr.comment_created"
                            && e.data["repository"] == widgets_repo
                            && e.data["number"] == 77
                    }),
                    "Linked PR Card #77 must not double-fire github.pr.comment_created"
                );
            }

            // 8d. `github.review.publish` step authorization & empty-draft skip.
            let agent_pub_err = world.client_call(
                "github.review.publish",
                json!({
                    "card_id": cid_ci,
                    "execution": { "agent": true, "profile_id": "reviewer" },
                }),
                Some(&pid_ci),
            );
            ensure!(
                agent_pub_err.as_ref().is_err_and(|e| e
                    .to_string()
                    .contains("Review publishing is only permitted")),
                "Untrusted agent execution must be rejected by github.review.publish: {agent_pub_err:?}"
            );
            let bad_run_err = world.client_call(
                "github.review.publish",
                json!({
                    "card_id": cid_ci,
                    "workflow_run_id": "nonexistent-run",
                }),
                Some(&pid_ci),
            );
            ensure!(
                bad_run_err
                    .as_ref()
                    .is_err_and(|e| e.to_string().contains("Workflow run not found")),
                "Bogus workflow_run_id must be rejected by github.review.publish: {bad_run_err:?}"
            );
            let skipped_no_draft = world.client_call(
                "github.review.publish",
                json!({ "card_id": cid_ci }),
                Some(&pid_ci),
            )?;
            ensure!(
                skipped_no_draft["state"] == "skipped",
                "github.review.publish with no draft must skip cleanly: {skipped_no_draft}"
            );

            world.hit("github.ci_fast_fail_and_cardless_issue");
        }

        // =========================================================================
        // 9. Kanban GitHub intake edge cases:
        //    - PR-as-source without copying remote prose into durable SQLite `cards`/`github_issues`
        //    - Local removal suppresses auto-sync re-import; explicit `github.item.add` restores
        //      same Card ID, number, local instructions, and `card.removed` history
        //    - Remote issue closure preserves local stage, local instructions, non-archived status,
        //      and canonical SQLite title (`repo#number`)
        //    - `@codex` inside remote comments NEVER spawns an Agent
        // =========================================================================
        {
            let intake_repo = "acme/intake-edge";
            world.github.add_repo(intake_repo, 5005, "main");
            world
                .github
                .set_collaborators(intake_repo, vec!["alice".into(), "bot-owner".into()]);
            world
                .github
                .upsert_issue(intake_repo, make_issue(1, "Remote Issue 1", "alice", false));
            let _ = world.github.add_issue_comment(
                intake_repo,
                1,
                "alice",
                "@codex remote text must never run an Agent",
                "2026-06-01T00:01:00Z",
            );
            world
                .github
                .upsert_issue(intake_repo, make_issue(2, "Remote Issue 2", "alice", false));
            world
                .github
                .upsert_issue(intake_repo, make_issue(3, "Remote PR 3", "alice", true));

            let intake_dir = world.project_dir("gh-intake-edge")?;
            let p_intake = world.client_call(
                "project.create",
                json!({ "host_id": "remote-a", "name": "Intake Edge", "directory": intake_dir }),
                None,
            )?;
            let pid_intake = p_intake["id"].as_str().unwrap().to_owned();
            let raw_pid_intake = canban_types::split_qualified_host_id(&pid_intake)
                .map(|(_, r)| r.to_owned())
                .unwrap_or_else(|| pid_intake.clone());
            let _ = world.client_call(
                "project.github",
                json!({
                    "project_id": pid_intake,
                    "repository": intake_repo,
                    "intake": "all",
                    "pr_intake": "all",
                    "include_drafts": true,
                }),
                Some(&pid_intake),
            )?;
            let _ = world.client_call(
                "github.sync",
                json!({ "project_id": pid_intake }),
                Some(&pid_intake),
            )?;
            world.advance(Duration::from_millis(200))?;

            let intake_cards: Vec<Card> = world
                .server("remote-a")
                .unwrap()
                .snapshot()?
                .cards
                .into_iter()
                .filter(|c| c.project_id == raw_pid_intake)
                .collect();
            ensure!(
                intake_cards.len() == 3,
                "Expected 3 intake-edge cards, got {}",
                intake_cards.len()
            );
            let c1 = intake_cards
                .iter()
                .find(|c| c.github_issue().is_some_and(|s| s.number == 1))
                .unwrap()
                .clone();
            let c2 = intake_cards
                .iter()
                .find(|c| c.github_issue().is_some_and(|s| s.number == 2))
                .unwrap()
                .clone();
            let c3 = intake_cards
                .iter()
                .find(|c| c.github_issue().is_some_and(|s| s.number == 3))
                .unwrap()
                .clone();
            ensure!(c3.is_github_pr(), "PR #3 must be classified as github_pr");
            // Check raw SQLite row for PR #3 keeps canonical `repo#3` title and zero durable `github_issues` rows.
            {
                let srv = world.server("remote-a").unwrap();
                let conn = rusqlite::Connection::open(srv.home.join("canban.sqlite"))?;
                let raw_c3: String =
                    conn.query_row("SELECT data FROM cards WHERE id=?1", [&c3.id], |r| r.get(0))?;
                let persisted_c3: Card = serde_json::from_str(&raw_c3)?;
                ensure!(
                    persisted_c3.title == "acme/intake-edge#3",
                    "Persisted PR source card title must stay canonical repo#number, got {:?}",
                    persisted_c3.title
                );
                let gh_issue_rows: u64 = conn.query_row(
                    "SELECT count(*) FROM github_issues WHERE project_id=?1",
                    [&raw_pid_intake],
                    |r| r.get(0),
                )?;
                ensure!(
                    gh_issue_rows == 0,
                    "Durable SQLite github_issues must stay empty, got {gh_issue_rows}"
                );
                ensure!(
                    srv.snapshot()?.terminals.iter().all(|t| t.agent.is_none()),
                    "@codex in remote GitHub comment must never spawn an Agent"
                );
            }

            // 9a. Local removal suppresses auto-sync; explicit `github.item.add` restores ID, number,
            //     local instructions ("Keep context"), and `card.removed` history.
            let q_c1 = canban_types::qualify_host_id("remote-a", &c1.id);
            let c1_upd = world.client_call(
                "card.update",
                json!({
                    "view": "full",
                    "card_id": q_c1,
                    "revision": c1.revision,
                    "body": "Keep context",
                }),
                Some(&pid_intake),
            )?;
            let c1_rev = c1_upd["revision"].as_u64().unwrap();
            let _ = world.client_call(
                "card.remove",
                json!({ "card_id": q_c1, "revision": c1_rev }),
                Some(&pid_intake),
            )?;
            let _ = world.client_call(
                "github.sync",
                json!({ "project_id": pid_intake }),
                Some(&pid_intake),
            )?;
            ensure!(
                !world
                    .server("remote-a")
                    .unwrap()
                    .snapshot()?
                    .cards
                    .iter()
                    .any(|c| c.id == c1.id && c.active()),
                "Local removal must suppress automatic GitHub sync re-import of issue #1"
            );
            let restored_val = world.client_call(
                "github.item.add",
                json!({
                    "view": "full",
                    "project_id": pid_intake,
                    "reference": {
                        "repository": intake_repo,
                        "kind": "issue",
                        "number": 1,
                        "url": format!("https://github.com/{intake_repo}/issues/1"),
                    },
                    "instructions": "",
                }),
                Some(&pid_intake),
            )?;
            let restored_c1: Card = serde_json::from_value(restored_val)?;
            let raw_restored_id = canban_types::split_qualified_host_id(&restored_c1.id)
                .map(|(_, r)| r.to_owned())
                .unwrap_or_else(|| restored_c1.id.clone());
            ensure!(
                raw_restored_id == c1.id
                    && restored_c1.number == c1.number
                    && restored_c1.body == "Keep context"
                    && restored_c1.active(),
                "Explicit re-add did not restore exact card identity & local context: {restored_c1:?}"
            );
            ensure!(
                world
                    .server("remote-a")
                    .unwrap()
                    .events()?
                    .iter()
                    .any(|e| e.card_id == c1.id && e.kind == "card.removed"),
                "card.removed event history must survive explicit re-add"
            );

            // 9b. Remote closure keeps local stage (`review`), local instructions (`Local requirements`),
            //     canonical SQLite title (`acme/intake-edge#2`), and `archived_at == None`.
            let q_c2 = canban_types::qualify_host_id("remote-a", &c2.id);
            let c2_body = world.client_call(
                "card.update",
                json!({
                    "view": "full",
                    "card_id": q_c2,
                    "revision": c2.revision,
                    "body": "Local requirements",
                }),
                Some(&pid_intake),
            )?;
            let c2_rev = c2_body["revision"].as_u64().unwrap();
            let _ = world.client_call(
                "card.move",
                json!({
                    "view": "full",
                    "card_id": q_c2,
                    "revision": c2_rev,
                    "stage": "review",
                }),
                Some(&pid_intake),
            )?;
            let mut closed_2 = make_issue(2, "Updated remotely", "alice", false);
            closed_2.state = "closed".into();
            closed_2.updated_at = "2026-06-01T03:00:00Z".into();
            world.github.upsert_issue(intake_repo, closed_2);
            let _ = world.client_call(
                "github.sync",
                json!({ "project_id": pid_intake }),
                Some(&pid_intake),
            )?;
            {
                let srv = world.server("remote-a").unwrap();
                let conn = rusqlite::Connection::open(srv.home.join("canban.sqlite"))?;
                let raw_c2: String =
                    conn.query_row("SELECT data FROM cards WHERE id=?1", [&c2.id], |r| r.get(0))?;
                let persisted_c2: Card = serde_json::from_str(&raw_c2)?;
                ensure!(
                    persisted_c2.stage == "review"
                        && persisted_c2.body == "Local requirements"
                        && persisted_c2.title == "acme/intake-edge#2"
                        && persisted_c2.archived_at.is_none(),
                    "Remote issue closure mutated local stage/instructions/archive state: {persisted_c2:?}"
                );
            }

            world.hit("github.intake_suppression_and_closure");
        }

        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;

        Ok(finalize_digest(world))
    })?;

    let polling_digest = run_issue3_polling_efficiency(seed)?;
    Ok(main_digest ^ polling_digest.rotate_left(17))
}

/// Phase 10 (Issue #3 regression suite):
/// Isolated verification of `cli::Service` `/user` identity caching, closed unmerged PR skip,
/// ETag 304 sub-resource skip + notification-driven targeted refresh, tiered focus/idle budgets,
/// Primary 403 / Secondary 429 rate-limit backoff, and post-tick deadline overrun protection.
fn run_issue3_polling_efficiency(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::mobile_default(seed ^ 0x1553_0003, "github_sync_issue3");
    cfg.remote_hosts = vec!["remote-a".into()];
    cfg.tick_ms = 100;

    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();

        // -------------------------------------------------------------------------
        // Assertion 1: `cli::Service` `/user` identity caching + HTTP 401 re-identify
        // -------------------------------------------------------------------------
        {
            let cli_dir = tempfile::tempdir()?;
            let cli_clock = Arc::clone(&world.servers["remote-a"].clock);
            let cli_gh = SimGitHub::with_clock(cli_clock.clone());
            cli_gh.set_login("alice");
            cli_gh.add_repo("acme/cli-cache", 9001, "main");
            cli_gh.upsert_issue(
                "acme/cli-cache",
                make_issue(1, "CLI cached PR", "alice", true),
            );
            cli_gh.push_pr_notification(
                "cli-n1",
                "acme/cli-cache",
                1,
                "CLI cached PR",
                "2026-06-01T01:00:00Z",
            );

            let svc = Arc::new(
                canban_github::cli::Service::new_with_clock(
                    cli_dir.path().to_path_buf(),
                    cli_clock.clone(),
                )
                .with_transport(cli_gh.clone())
                .with_rate_limit(canban_github::RateLimitState::new()),
            );

            for _ in 0..6 {
                let pr_resp = svc.response("/repos/acme/cli-cache/pulls/1", true)?;
                ensure!(pr_resp.data["number"] == 1);
                let notif_resp =
                    svc.response("/notifications?all=false&per_page=30&page=1", true)?;
                ensure!(notif_resp.data.is_array());
            }
            let stats = cli_gh.stats();
            ensure!(
                stats.requests_for_path("/user") == 1,
                "cli::Service must cache /user identity across response() refreshes, got {} /user calls",
                stats.requests_for_path("/user")
            );
            ensure!(
                stats.responses_304 >= 10,
                "Expected ETag 304 reuse across repeated cli::Service refreshes, got {}",
                stats.responses_304
            );

            // HTTP 401 must trigger re-identify exactly once and retry cleanly.
            cli_gh.inject_fault_on(
                "GET",
                "/pulls/1",
                GitHubFault::Http {
                    status: 401,
                    headers: vec![],
                    body: None,
                },
            );
            let retry_resp = svc.response("/repos/acme/cli-cache/pulls/1", true)?;
            ensure!(retry_resp.data["number"] == 1);
            let after_401 = cli_gh.stats();
            ensure!(
                after_401.requests_for_path("/user") == 2,
                "Expected HTTP 401 to re-identify /user exactly once (total 2), got {}",
                after_401.requests_for_path("/user")
            );

            // Explicit `Client::seed()` ETag preservation test on BOTH `Client::from_cli`
            // and normal `Client`: seeding an HTTP-fetched path must preserve `etag` so the next
            // `refreshing().response(...)` sends `If-None-Match` and receives HTTP 304!
            {
                let cli_client = canban_github::Client::from_cli(svc.clone(), false)?;
                let seed_data = cli_client
                    .cached::<serde_json::Value>("/repos/acme/cli-cache/pulls/1")
                    .context("expected cached PR #1 in cli_client")?;
                cli_client.seed("/repos/acme/cli-cache/pulls/1", seed_data);
                let before_304 = cli_gh.stats().responses_304;
                let refreshed = cli_client
                    .refreshing()
                    .response("/repos/acme/cli-cache/pulls/1")?;
                ensure!(
                    refreshed.not_modified && cli_gh.stats().responses_304 == before_304 + 1,
                    "Client::from_cli::seed() must preserve ETag and receive 304 on next refresh"
                );

                let norm_dir = tempfile::tempdir()?;
                let norm_cache = canban_github::cache::Cache::new_with_clock(
                    norm_dir.path().to_path_buf(),
                    cli_clock.clone(),
                );
                let norm_rl = canban_github::RateLimitState::new();
                let norm_client = canban_github::Client::new("sim-token-seed".into())
                    .with_clock(cli_clock.clone())
                    .with_transport(cli_gh.clone())
                    .with_cache(norm_cache, "norm-seed".into())
                    .with_rate_limit(norm_rl);
                let first = norm_client
                    .clone()
                    .refreshing()
                    .response("/repos/acme/cli-cache/pulls/1")?;
                ensure!(!first.not_modified && first.etag.is_some());
                norm_client.seed("/repos/acme/cli-cache/pulls/1", first.data.clone());
                let before_norm_304 = cli_gh.stats().responses_304;
                let second = norm_client
                    .clone()
                    .refreshing()
                    .response("/repos/acme/cli-cache/pulls/1")?;
                ensure!(
                    second.not_modified && cli_gh.stats().responses_304 == before_norm_304 + 1,
                    "Client::seed() must preserve ETag and receive 304 on next refresh"
                );

                // Secondary 403 + Retry-After must NOT wipe the ETag cache on `Client`!
                cli_gh.inject_secondary_rate_limit(403, 60);
                let err_403_ra = norm_client
                    .clone()
                    .refreshing()
                    .response("/repos/acme/cli-cache/pulls/1");
                ensure!(err_403_ra.is_err(), "Expected error on 403 + Retry-After");
                cli_clock.jump_ms(61_000);
                let before_post_403_304 = cli_gh.stats().responses_304;
                let after_403_ra = norm_client
                    .refreshing()
                    .response("/repos/acme/cli-cache/pulls/1")?;
                ensure!(
                    after_403_ra.not_modified
                        && cli_gh.stats().responses_304 == before_post_403_304 + 1,
                    "403 + Retry-After secondary rate limit must NOT wipe ETag cache"
                );
            }

            // `cli::Service` `RateLimitState` backoff: Primary 403 and Secondary 429 must block
            // subsequent `svc.response(...)` calls with `RateLimitError` and 0 transport requests,
            // then recover cleanly once `cli_clock` advances past reset.
            {
                let reset_secs = (cli_clock.now_ms() / 1000) + 120;
                cli_gh.inject_primary_rate_limit(reset_secs);
                let first_err = svc.response("/repos/acme/cli-cache/pulls/1", true);
                ensure!(
                    first_err.is_err(),
                    "Expected Primary 403 error on cli::Service"
                );
                let reqs_after_403 = cli_gh.stats().total_requests;
                let blocked_err = svc
                    .response("/repos/acme/cli-cache/pulls/1", true)
                    .expect_err("Expected RateLimitError while Primary 403 backoff active");
                ensure!(
                    blocked_err
                        .downcast_ref::<canban_github::RateLimitError>()
                        .is_some(),
                    "Expected RateLimitError from cli::Service, got: {blocked_err:#}"
                );
                ensure!(
                    cli_gh.stats().total_requests == reqs_after_403,
                    "cli::Service must send 0 requests to transport while Primary 403 blocked"
                );
                cli_clock.jump_ms(121_000);
                let recovered = svc.response("/repos/acme/cli-cache/pulls/1", true)?;
                ensure!(recovered.data["number"] == 1);

                cli_gh.inject_secondary_rate_limit(429, 90);
                let first_429 = svc.response("/repos/acme/cli-cache/pulls/1", true);
                ensure!(
                    first_429.is_err(),
                    "Expected Secondary 429 error on cli::Service"
                );
                let reqs_after_429 = cli_gh.stats().total_requests;
                let blocked_429 = svc
                    .response("/repos/acme/cli-cache/pulls/1", true)
                    .expect_err("Expected RateLimitError while Secondary 429 backoff active");
                ensure!(
                    blocked_429
                        .downcast_ref::<canban_github::RateLimitError>()
                        .is_some(),
                    "Expected RateLimitError from cli::Service on 429, got: {blocked_429:#}"
                );
                ensure!(
                    cli_gh.stats().total_requests == reqs_after_429,
                    "cli::Service must send 0 requests to transport while Secondary 429 blocked"
                );
                cli_clock.jump_ms(91_000);
                let recovered_429 = svc.response("/repos/acme/cli-cache/pulls/1", true)?;
                ensure!(recovered_429.data["number"] == 1);
                cli_clock.reset_adjustments();
            }
            world.hit("github.cli.cached_identity");
        }

        // Configure authenticated login on `remote-a` so `AppServer::github_client` works.
        {
            let srv_home = world.server("remote-a").unwrap().home.clone();
            let cred_dir = srv_home.join("credentials");
            std::fs::create_dir_all(&cred_dir)?;
            let cred_bytes = serde_json::to_vec(&json!({
                "client_id": canban_github::auth::CLIENT_ID,
                "token": "sim-token-issue3",
                "user": { "id": crate::github::user_id_for_login("alice"), "login": "alice" },
                "generation": 1
            }))?;
            std::fs::write(cred_dir.join("github.json"), cred_bytes)?;
            world.bounce_server("remote-a")?;
            world.heal_and_quiesce(15_000)?;
        }

        let repo_a = "acme/poll-a";
        world.github.add_repo(repo_a, 7001, "main");
        world.github.set_collaborators(repo_a, vec!["alice".into()]);
        let mut open_pr1 = make_issue(1, "Open PR #1", "alice", true);
        open_pr1.head_sha = "sha-a-open-1".into();
        open_pr1.check_conclusion = Some("success".into());
        world.github.upsert_issue(repo_a, open_pr1);

        let mut closed_pr2 = make_issue(2, "Closed Unmerged PR #2", "alice", true);
        closed_pr2.head_sha = "sha-a-closed-2".into();
        closed_pr2.check_conclusion = Some("success".into());
        world.github.upsert_issue(repo_a, closed_pr2);

        let dir_a = world.project_dir("poll-a")?;
        if let Some(exec) = world.exec_runner("remote-a") {
            let mut repo_git = SimGitRepo::default();
            repo_git
                .remotes
                .insert("origin".into(), format!("https://github.com/{repo_a}.git"));
            exec.register_git_repo(&dir_a, repo_git);
        }
        let proj_a = world.client_call(
            "project.create",
            json!({ "host_id": "remote-a", "name": "Poll A", "directory": dir_a }),
            None,
        )?;
        let pid_a = proj_a["id"].as_str().unwrap().to_owned();
        let raw_pid_a = canban_types::split_qualified_host_id(&pid_a)
            .map(|(_, r)| r.to_owned())
            .unwrap_or_else(|| pid_a.clone());

        let _ = world.client_call(
            "project.github",
            json!({
                "project_id": pid_a,
                "repository": repo_a,
                "intake": "all",
                "pr_intake": "all",
                "include_drafts": true,
            }),
            Some(&pid_a),
        )?;
        world.wait_until(15_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            let count = snap
                .cards
                .iter()
                .filter(|c| c.project_id == raw_pid_a)
                .count();
            Ok(count == 2)
        })?;

        let snap_a = world.server("remote-a").unwrap().snapshot()?;
        let card_pr1 = snap_a
            .cards
            .iter()
            .find(|c| c.project_id == raw_pid_a && c.github_issue().is_some_and(|s| s.number == 1))
            .unwrap()
            .id
            .clone();
        let card_pr2 = snap_a
            .cards
            .iter()
            .find(|c| c.project_id == raw_pid_a && c.github_issue().is_some_and(|s| s.number == 2))
            .unwrap()
            .id
            .clone();
        let q_card_pr1 = canban_types::qualify_host_id("remote-a", &card_pr1);
        let q_card_pr2 = canban_types::qualify_host_id("remote-a", &card_pr2);

        // Also create a **delivery PR** Card (`card.pull_request.is_some()`) linked to PR #3,
        // then close PR #3 WITHOUT merging so both external-PR and delivery-PR closed paths are verified!
        let wt_deliv = world.client_call(
            "worktree.create",
            json!({
                "project_id": pid_a,
                "branch": "feat/delivery-closed-3",
                "launch": "none",
            }),
            Some(&pid_a),
        )?;
        let wt_deliv_id = wt_deliv["worktree"]["id"].as_str().unwrap().to_owned();
        let deliv_card_val = world.client_call(
            "worktree.promote",
            json!({
                "worktree_id": wt_deliv_id,
                "title": "Delivery PR #3 Card",
                "body": "Verify closed unmerged delivery PR stops polling",
            }),
            Some(&pid_a),
        )?;
        let q_card_pr3 = deliv_card_val["id"].as_str().unwrap().to_owned();
        let card_pr3 = canban_types::split_qualified_host_id(&q_card_pr3)
            .map(|(_, r)| r.to_owned())
            .unwrap_or_else(|| q_card_pr3.clone());
        let deliv_branch = world
            .server("remote-a")
            .unwrap()
            .snapshot()?
            .cards
            .into_iter()
            .find(|c| c.id == card_pr3)
            .and_then(|c| c.branch)
            .context("worktree.promote did not assign branch for delivery PR #3")?;
        let mut deliv_pr3 = make_issue(3, "Closed Unmerged Delivery PR #3", "alice", true);
        deliv_pr3.head_ref = deliv_branch;
        deliv_pr3.head_sha = "sha-a-delivery-3".into();
        deliv_pr3.check_conclusion = Some("success".into());
        world.github.upsert_issue(repo_a, deliv_pr3);
        let _ = world.client_call(
            "github.pr.refresh",
            json!({ "card_id": q_card_pr3 }),
            Some(&pid_a),
        )?;
        ensure!(world.github.close_pr_unmerged(repo_a, 3));
        let _ = world.client_call(
            "github.pr.refresh",
            json!({ "card_id": q_card_pr3 }),
            Some(&pid_a),
        )?;
        {
            let snap = world.server("remote-a").unwrap().snapshot()?;
            let c3 = snap.cards.iter().find(|c| c.id == card_pr3).unwrap();
            let pr3 = c3
                .pull_request
                .as_ref()
                .context("Delivery PR #3 card must have card.pull_request bound")?;
            ensure!(
                c3.active() && !c3.resolved() && pr3.state == "closed" && !pr3.merged,
                "Delivery PR #3 must be active, unresolved, closed, and unmerged: {pr3:?}"
            );
        }

        // Baseline refresh for open PR #1 (populates `canban-summary` + `pr-activity`).
        let _ = world.client_call(
            "github.pr.refresh",
            json!({ "card_id": q_card_pr1 }),
            Some(&pid_a),
        )?;

        // Close external PR #2 WITHOUT merging and observe closure once.
        ensure!(world.github.close_pr_unmerged(repo_a, 2));
        let _ = world.client_call(
            "github.pr.refresh",
            json!({ "card_id": q_card_pr2 }),
            Some(&pid_a),
        )?;
        // Confirm Card #2 is still active and unresolved.
        {
            let snap = world.server("remote-a").unwrap().snapshot()?;
            let c2 = snap.cards.iter().find(|c| c.id == card_pr2).unwrap();
            ensure!(
                c2.active() && !c2.resolved(),
                "Closed PR card must remain active and unresolved for this regression check"
            );
        }

        // Seed an initial pre-existing PR #1 notification BEFORE the first background poll
        // to verify first-boot `/notifications` baseline does NOT trigger a startup PR refresh storm.
        world.github.push_pr_notification(
            "notif-pr-1-baseline",
            repo_a,
            1,
            "Open PR #1",
            "2026-06-01T01:00:00Z",
        );

        // Register notifications query so `github_refresh_queries` watches `/notifications`.
        let _ = world.client_call(
            "github.browse",
            json!({ "kind": "notifications", "state": "inbox", "relation": "all", "page": 1 }),
            Some(&pid_a),
        )?;

        // Focus Project A and align all background deadlines cleanly.
        let _ = world.client_call(
            "app.focus",
            json!({ "project_id": pid_a, "focused": true }),
            Some(&pid_a),
        )?;
        world.server("remote-a").unwrap().trigger_github_sync();
        world.advance(Duration::from_secs(2))?;

        // -------------------------------------------------------------------------
        // Assertion 2 (Closed unmerged external + delivery PR zero continuous polling)
        // & Assertion 3a (ETag 304 hit, sub-resource skip, and first-boot notification baseline)
        // -------------------------------------------------------------------------
        world.github.reset_stats();
        oracle.record_closed_pr(world, repo_a, 2);
        oracle.record_closed_pr(world, repo_a, 3);
        for step in 0..22 {
            world.advance(Duration::from_secs(30))?;
            if step % 10 == 9 {
                oracle.check_step_invariants(world)?;
            }
        }
        let steady_stats = world.github.stats();
        ensure!(
            steady_stats.total_requests <= 20 && steady_stats.non_304_requests() == 0,
            "Steady-state 11m focused foreground budget (0 non-304) exceeded: total={}, non_304={}, {:?}",
            steady_stats.total_requests,
            steady_stats.non_304_requests(),
            steady_stats.requests_by_prefix
        );
        ensure!(
            steady_stats.requests_for_path("/repos/acme/poll-a/pulls/2") == 0
                && steady_stats.requests_for_path("/repos/acme/poll-a/pulls/2/reviews") == 0
                && steady_stats.requests_for_path("/repos/acme/poll-a/issues/2/comments") == 0
                && steady_stats.requests_for_path("/repos/acme/poll-a/pulls/2/comments") == 0
                && steady_stats
                    .requests_for_path("/repos/acme/poll-a/commits/sha-a-closed-2/check-runs")
                    == 0
                && steady_stats
                    .requests_for_path("/repos/acme/poll-a/commits/sha-a-closed-2/status")
                    == 0,
            "Closed unmerged external PR #2 must receive ZERO polling after closure: {:?}",
            steady_stats.requests_by_prefix
        );
        ensure!(
            steady_stats.requests_for_path("/repos/acme/poll-a/pulls/3") == 0
                && steady_stats.requests_for_path("/repos/acme/poll-a/pulls/3/reviews") == 0
                && steady_stats.requests_for_path("/repos/acme/poll-a/issues/3/comments") == 0
                && steady_stats.requests_for_path("/repos/acme/poll-a/pulls/3/comments") == 0
                && steady_stats
                    .requests_for_path("/repos/acme/poll-a/commits/sha-a-delivery-3/check-runs")
                    == 0
                && steady_stats
                    .requests_for_path("/repos/acme/poll-a/commits/sha-a-delivery-3/status")
                    == 0,
            "Closed unmerged delivery PR #3 must receive ZERO polling after closure: {:?}",
            steady_stats.requests_by_prefix
        );
        world.hit("github.pr.closed_skip");

        ensure!(
            steady_stats.requests_for_path("/repos/acme/poll-a/pulls/1") >= 2,
            "Expected open PR #1 to be conditionally polled across 10m window: {:?}",
            steady_stats.requests_by_prefix
        );
        ensure!(
            steady_stats.responses_304 > 0,
            "Expected ETag 304 responses for unchanged open PR #1"
        );
        ensure!(
            steady_stats.requests_for_path("/repos/acme/poll-a/pulls/1/reviews") == 0
                && steady_stats.requests_for_path("/repos/acme/poll-a/issues/1/comments") == 0
                && steady_stats.requests_for_path("/repos/acme/poll-a/pulls/1/comments") == 0,
            "Unchanged open PR #1 (with baseline notification only) must NOT re-fetch reviews/comments: {:?}",
            steady_stats.requests_by_prefix
        );
        world.hit("github.pr.304_skip_subresources");

        // -------------------------------------------------------------------------
        // Assertion 3b (Notification-driven targeted PR refresh)
        // -------------------------------------------------------------------------
        let _ = world.github.add_pr_review(
            repo_a,
            1,
            SimReview {
                id: 0,
                author: "alice".into(),
                state: "COMMENTED".into(),
                body: "Looks good after notification".into(),
                commit_id: "sha-a-open-1".into(),
                submitted_at: "2026-06-01T05:00:00Z".into(),
            },
        );
        world.github.push_pr_notification(
            "notif-pr-1-new",
            repo_a,
            1,
            "Open PR #1",
            "2026-06-01T05:00:00Z",
        );
        world.github.reset_stats();
        for _ in 0..13 {
            world.advance(Duration::from_secs(15))?;
        }
        let notif_stats = world.github.stats();
        ensure!(
            notif_stats.requests_for_path("/notifications") >= 1,
            "Expected background /notifications poll: {:?}",
            notif_stats.requests_by_prefix
        );
        ensure!(
            notif_stats.requests_for_path("/repos/acme/poll-a/pulls/1/reviews") >= 1,
            "Expected PR notification with newer updated_at to trigger targeted PR review refresh: {:?}",
            notif_stats.requests_by_prefix
        );
        world.hit("github.notification.targeted_pr_refresh");

        // -------------------------------------------------------------------------
        // Assertion 4 (Tiered foreground / general / background / idle budgets)
        // -------------------------------------------------------------------------
        // Set PR #1 on Project A to pending checks so fast 30s CI polling activates.
        world.github.set_check_runs(
            repo_a,
            "sha-a-open-1",
            vec![SimCheckRun {
                id: 101,
                name: "ci-a".into(),
                status: "in_progress".into(),
                conclusion: None,
            }],
        );
        let _ = world.client_call(
            "github.pr.refresh",
            json!({ "card_id": q_card_pr1 }),
            Some(&pid_a),
        )?;

        // Create Project B with open PR #10 (also pending checks).
        let repo_b = "acme/poll-b";
        world.github.add_repo(repo_b, 7002, "main");
        world.github.set_collaborators(repo_b, vec!["alice".into()]);
        let mut open_pr10 = make_issue(10, "Open PR #10", "alice", true);
        open_pr10.head_sha = "sha-b-open-10".into();
        open_pr10.check_conclusion = Some("pending".into());
        world.github.upsert_issue(repo_b, open_pr10);
        world.github.set_check_runs(
            repo_b,
            "sha-b-open-10",
            vec![SimCheckRun {
                id: 201,
                name: "ci-b".into(),
                status: "in_progress".into(),
                conclusion: None,
            }],
        );
        let dir_b = world.project_dir("poll-b")?;
        let proj_b = world.client_call(
            "project.create",
            json!({ "host_id": "remote-a", "name": "Poll B", "directory": dir_b }),
            None,
        )?;
        let pid_b = proj_b["id"].as_str().unwrap().to_owned();
        let raw_pid_b = canban_types::split_qualified_host_id(&pid_b)
            .map(|(_, r)| r.to_owned())
            .unwrap_or_else(|| pid_b.clone());
        let _ = world.client_call(
            "project.github",
            json!({
                "project_id": pid_b,
                "repository": repo_b,
                "intake": "all",
                "pr_intake": "all",
                "include_drafts": true,
            }),
            Some(&pid_b),
        )?;
        world.wait_until(15_000, |w| {
            let snap = w.server("remote-a").unwrap().snapshot()?;
            Ok(snap.cards.iter().any(|c| c.project_id == raw_pid_b))
        })?;
        let card_pr10 = world
            .server("remote-a")
            .unwrap()
            .snapshot()?
            .cards
            .into_iter()
            .find(|c| c.project_id == raw_pid_b)
            .unwrap()
            .id;
        let q_card_pr10 = canban_types::qualify_host_id("remote-a", &card_pr10);
        let _ = world.client_call(
            "github.pr.refresh",
            json!({ "card_id": q_card_pr10 }),
            Some(&pid_b),
        )?;

        // 4a. Focus Project A and align all loop timers (fg/bg/notif/fast_ci) cleanly.
        let _ = world.client_call(
            "app.focus",
            json!({ "project_id": pid_a, "focused": true }),
            Some(&pid_a),
        )?;
        world.server("remote-a").unwrap().trigger_github_sync();
        world.advance(Duration::from_secs(2))?;

        // Advance 250s (< 5m fast CI window, < 10m fg sync): Project A gets 60s checks-only fast polls,
        // ZERO reviews/comments, and Project B gets ZERO requests.
        world.github.reset_stats();
        for _ in 0..10 {
            world.advance(Duration::from_secs(25))?;
        }
        let fast_stats = world.github.stats();
        ensure!(
            fast_stats.requests_for_path("/repos/acme/poll-a/commits/sha-a-open-1/check-runs") >= 3
                && fast_stats.requests_for_path("/repos/acme/poll-a/commits/sha-a-open-1/status")
                    >= 3,
            "Focused Project A must run 60s fast CI checks-only polls: {:?}",
            fast_stats.requests_by_prefix
        );
        ensure!(
            fast_stats.requests_for_path("/repos/acme/poll-a/pulls/1/reviews") == 0
                && fast_stats.requests_for_path("/repos/acme/poll-a/issues/1/comments") == 0
                && fast_stats.requests_for_path("/repos/acme/poll-a/pulls/1/comments") == 0,
            "Fast CI ticks must NOT fetch reviews or comments: {:?}",
            fast_stats.requests_by_prefix
        );
        ensure!(
            fast_stats.requests_matching("acme/poll-b") == 0,
            "Unfocused background Project B must get 0 fast polls: {:?}",
            fast_stats.requests_by_prefix
        );
        world.hit("github.pr.fast_ci_only");

        // Advance another 300s (total ~9m < 30m bg cadence): Project A strictly > Project B (0).
        for _ in 0..10 {
            world.advance(Duration::from_secs(30))?;
        }
        let nine_min_stats = world.github.stats();
        let proj_a_reqs = nine_min_stats.requests_matching("acme/poll-a");
        let proj_b_reqs = nine_min_stats.requests_matching("acme/poll-b");
        ensure!(
            proj_b_reqs == 0 && proj_a_reqs > proj_b_reqs,
            "Expected Project A ({proj_a_reqs}) > Project B ({proj_b_reqs} == 0) over 9m focused window"
        );

        // Progressive CI backoff: after 15m on the same pending SHA, fast CI polling stops.
        // We are at ~9m; advance 7m to ~16m (past 15m backoff & 15m fg/bg sync), then observe 3m
        // strictly between 15m and 20m fg syncs -> ZERO check-runs/status fast polls!
        for _ in 0..14 {
            world.advance(Duration::from_secs(30))?;
        }
        world.github.reset_stats();
        for _ in 0..6 {
            world.advance(Duration::from_secs(30))?;
        }
        let post_backoff_stats = world.github.stats();
        ensure!(
            post_backoff_stats.requests_matching("check-runs") == 0
                && post_backoff_stats.requests_matching("/status") == 0,
            "After >15m on same pending SHA, progressive backoff must stop fast CI polling: {:?}",
            post_backoff_stats.requests_by_prefix
        );

        // 4b. Unfocused (`focused: false`, e.g. Inbox view): 0 fast CI polls and 0 5m fg syncs over 6m!
        let _ = world.client_call(
            "app.focus",
            json!({ "project_id": pid_a, "focused": false }),
            Some(&pid_a),
        )?;
        world.server("remote-a").unwrap().trigger_github_sync();
        world.advance(Duration::from_secs(2))?;
        world.github.reset_stats();
        for _ in 0..12 {
            world.advance(Duration::from_secs(30))?;
        }
        let unfocused_stats = world.github.stats();
        ensure!(
            unfocused_stats.requests_matching("check-runs") == 0
                && unfocused_stats.requests_matching("/status") == 0
                && unfocused_stats.requests_matching("acme/poll-a") == 0,
            "Unfocused view (focused=false) must emit 0 fast CI polls and 0 5m project syncs over 6m: {:?}",
            unfocused_stats.requests_by_prefix
        );

        // 4c. Idle (`receiver_count == 0`, all clients disconnected): 0 fast CI & 0 project syncs over 12m,
        //     and /notifications still polls on 10m idle cadence.
        world.crash_client()?;
        world.wait_until(15_000, |w| {
            Ok(!w.server("remote-a").unwrap().has_active_clients())
        })?;
        // Let any pre-disconnect background deadline (<= 30m) settle so the loop enters
        // steady-state Tier 4 idle (60m project sync / 10m notifications-only).
        for _ in 0..31 {
            world.advance(Duration::from_secs(60))?;
        }
        world.github.reset_stats();
        for _ in 0..12 {
            world.advance(Duration::from_secs(60))?;
        }
        let idle_stats = world.github.stats();
        ensure!(
            idle_stats.requests_matching("check-runs") == 0
                && idle_stats.requests_matching("/status") == 0
                && idle_stats.requests_matching("acme/poll-a") == 0
                && idle_stats.requests_matching("acme/poll-b") == 0,
            "Idle server (no clients) must emit 0 fast CI polls and 0 project syncs over 12m: {:?}",
            idle_stats.requests_by_prefix
        );
        ensure!(
            idle_stats.requests_for_path("/notifications") >= 1,
            "Idle server must still poll /notifications on 10m cadence: {:?}",
            idle_stats.requests_by_prefix
        );
        world.bounce_client()?;
        world.heal_and_quiesce(15_000)?;
        world.hit("github.focus.tiered");

        // -------------------------------------------------------------------------
        // Assertion 5 (Primary 403 & Secondary 429 rate-limit backoff)
        // -------------------------------------------------------------------------
        let _ = world.client_call(
            "app.focus",
            json!({ "project_id": pid_a, "focused": true }),
            Some(&pid_a),
        )?;
        world.server("remote-a").unwrap().trigger_github_sync();
        world.advance(Duration::from_secs(2))?;

        // 5a. Primary 403 with x-ratelimit-remaining: 0 and x-ratelimit-reset: now + 300s.
        let reset_secs = (world.server("remote-a").unwrap().now_ms() / 1000) + 300;
        world.github.inject_primary_rate_limit(reset_secs);
        // Wait until the next 60s fast CI tick hits the 403 and arms `RateLimitState`.
        world.wait_until(70_000, |w| {
            let srv = w.server("remote-a").unwrap();
            Ok(srv.github_rate_limit_blocked_until(srv.now_ms()).is_some())
        })?;
        world.github.reset_stats();
        oracle.check_step_invariants(world)?;
        for step in 0..20 {
            world.advance(Duration::from_secs(10))?;
            if step % 5 == 4 {
                oracle.check_step_invariants(world)?;
            }
        }
        ensure!(
            world.github.stats().total_requests == 0,
            "Expected ZERO background GitHub requests during Primary 403 backoff window, got {:?}",
            world.github.stats()
        );
        // Advance past reset (+180s) -> polling must resume cleanly.
        for _ in 0..12 {
            world.advance(Duration::from_secs(15))?;
        }
        ensure!(
            world.github.stats().total_requests > 0,
            "Expected background GitHub polling to resume after Primary 403 reset"
        );

        // 5b. Secondary 429 with retry-after: 120s.
        world.github.inject_secondary_rate_limit(429, 120);
        world.wait_until(70_000, |w| {
            let srv = w.server("remote-a").unwrap();
            Ok(srv.github_rate_limit_blocked_until(srv.now_ms()).is_some())
        })?;
        world.github.reset_stats();
        oracle.check_step_invariants(world)?;
        for step in 0..10 {
            world.advance(Duration::from_secs(10))?;
            if step % 5 == 4 {
                oracle.check_step_invariants(world)?;
            }
        }
        ensure!(
            world.github.stats().total_requests == 0,
            "Expected ZERO background GitHub requests during Secondary 429 backoff window, got {:?}",
            world.github.stats()
        );
        for _ in 0..8 {
            world.advance(Duration::from_secs(15))?;
        }
        ensure!(
            world.github.stats().total_requests > 0,
            "Expected background GitHub polling to resume after Secondary 429 Retry-After"
        );

        // 5c. Low-budget (`x-ratelimit-remaining < 500`): suppresses fast 30s CI polls
        //     and doubles background sync intervals (3m -> 6m).
        {
            let low_reset_secs = (world.server("remote-a").unwrap().now_ms() / 1000) + 600;
            world
                .github
                .set_rate_limit_budget(Some(100), low_reset_secs);
            let _ = world.client_call(
                "github.sync.request",
                json!({ "project_id": pid_a }),
                Some(&pid_a),
            )?;
            world.advance(Duration::from_secs(2))?;
            {
                let srv = world.server("remote-a").unwrap();
                ensure!(
                    srv.github_rate_limit_low_budget(srv.now_ms()),
                    "Expected remaining=100 (<500) to activate low_budget mode"
                );
            }
            world.github.reset_stats();
            // Advance 90s: fast 30s CI polls MUST be suppressed while low_budget is active.
            for _ in 0..6 {
                world.advance(Duration::from_secs(15))?;
            }
            ensure!(
                world.github.stats().requests_matching("check-runs") == 0
                    && world.github.stats().requests_matching("/status") == 0,
                "Low-budget mode (<500 remaining) must suppress 30s fast CI polls: {:?}",
                world.github.stats().requests_by_prefix
            );
            // Restore normal budget cleanly.
            world.github.set_rate_limit_budget(None, 0);
            let srv_now = world.server("remote-a").unwrap().now_ms();
            world
                .server("remote-a")
                .unwrap()
                .github_rate_limit()
                .record_response(
                    200,
                    Some(4900),
                    Some((srv_now / 1000) + 3600),
                    None,
                    srv_now,
                );
        }
        world.hit("github.ratelimit.backoff");

        // -------------------------------------------------------------------------
        // Assertion 6 (No 1ms tight-loop overrun when work duration exceeds 60s)
        // -------------------------------------------------------------------------
        world.server("remote-a").unwrap().trigger_github_sync();
        world.advance(Duration::from_secs(2))?;
        let host_clock = Arc::clone(&world.servers["remote-a"].clock);
        let jump_clock = Arc::clone(&host_clock);
        world.github.set_on_request_once(
            "check-runs",
            Arc::new(move || {
                jump_clock.jump_ms(75_000);
            }),
        );
        world.github.reset_stats();
        // Wait right until the 60s fast CI tick fires and jumps the host clock by +75s mid-tick.
        world.wait_until(70_000, |w| {
            Ok(w.github.stats().requests_matching("check-runs") >= 1)
        })?;
        world.github.reset_stats();
        // Advance 35s (< 60s post-completion fast-CI sleep and < 180s notif deadline):
        // must have 0 requests (no 1ms tight loop!).
        for _ in 0..7 {
            world.advance(Duration::from_secs(5))?;
        }
        ensure!(
            world.github.stats().total_requests == 0,
            "Expected 0 requests for 35s after >60s tick overrun (no 1ms tight loop), got {:?}",
            world.github.stats()
        );
        host_clock.reset_adjustments();

        world.heal_and_quiesce(15_000)?;
        oracle.check_quiescent_invariants(world)?;
        Ok(finalize_digest(world))
    })
}
