use super::*;
use canban_kanban::github::delivery as policy;
impl AppServer {
    fn snapshot_card_for_delivery(&self, db: Db<'_>, id: &str) -> Result<Card> {
        let c: Card = db.get(id)?;
        let mut snapshot = Snapshot {
            cards: vec![c],
            ..Default::default()
        };
        self.project_github(&mut snapshot);
        Ok(snapshot.cards.remove(0))
    }

    pub(super) fn github_publish(&self, p: Value) -> Result<Value> {
        let card_id = strp(&p, "card_id")?.to_owned();
        let _guard = self.try_lock_card_delivery(&card_id, "GitHub PR publish")?;
        let key = strp(&p, "request_key")?.to_owned();
        if let Some(receipt) = self.github_receipt("github.pr.publish", &p)? {
            return Ok(receipt);
        }
        let (card, project) = {
            let store = self.store.lock().unwrap();
            let db = store.db();
            let c = self.snapshot_card_for_delivery(db, strp(&p, "card_id")?)?;
            let project: Project = db.get(&c.project_id)?;
            (c.clone(), self.bound_project(&project, &c))
        };
        revise(&card, &p)?;
        ensure!(card.active(), "Restore the Card before delivery");
        ensure!(
            card.pull_request
                .as_ref()
                .is_none_or(|pr| pr.state == "not_published"
                    || (pr.number > 0
                        && (pr.state == "open" || pr.state == "closed" || pr.merged))),
            "Reconcile the uncertain PR publication before publishing again"
        );
        let client = self.github_client()?.refreshing();
        let (repository, repository_id) =
            if let Some(pr) = card.pull_request.as_ref().filter(|p| !p.merged) {
                (pr.repository.clone(), pr.repository_id)
            } else {
                let source = project
                    .github
                    .as_ref()
                    .context("Connect this Project to GitHub first")?;
                (source.repository.clone(), source.repository_id)
            };
        ensure!(
            client.repo(&repository)?.id == repository_id,
            "Delivery repository identity changed"
        );
        let ops = self.ops();
        let push_repo = canban_github::remote_repository(&ops.push_remote(&project, &card)?)?;
        let push_info: Value = client.get(&format!("/repos/{push_repo}"))?;
        ensure!(
            push_info["id"].as_u64() == Some(repository_id)
                || push_info["parent"]["id"].as_u64() == Some(repository_id),
            "Push remote is not the target repository or its fork"
        );
        let plan = ops.review_preview(&project, &card, p["target_branch"].as_str())?;
        ensure!(
            plan.token == strp(&p, "token")?,
            "Review is stale; refresh before publishing"
        );
        ensure!(
            plan.merge_allowed,
            "{}",
            plan.reason.as_deref().unwrap_or("Delivery unavailable")
        );
        if let Some(pr) = card
            .pull_request
            .as_ref()
            .filter(|pr| pr.number > 0 && pr.state == "open")
        {
            ensure!(
                plan.target_branch == pr.base_branch,
                "Existing PR target is pinned; resolve it before changing delivery targets"
            );
        }
        let branch = card.branch.as_deref().context("Card has no branch")?;
        let head_branch = format!("{}:{branch}", push_repo.split('/').next().unwrap());
        let workspace = card
            .workspace
            .clone()
            .context("Card has no saved workspace")?;
        let pending = GitHubPr {
            review_summary: String::new(),
            repository: repository.clone(),
            repository_id,
            number: card
                .pull_request
                .as_ref()
                .filter(|pr| pr.state == "open")
                .map(|pr| pr.number)
                .unwrap_or(0),
            url: card
                .pull_request
                .as_ref()
                .filter(|pr| pr.state == "open")
                .map(|pr| pr.url.clone())
                .unwrap_or_default(),
            state: "publishing".into(),
            head: plan.card_head.clone(),
            head_branch: head_branch.clone(),
            base_branch: plan.target_branch.clone(),
            merged: false,
            checks: "unknown".into(),
            checks_summary: None,
            workspace,
        };
        let mut execute = false;
        let receipt=self.mutate("github.pr.publish",&p,|db|{
            let mut c:Card=db.get(&card.id)?;revise(&c,&p)?;
            if let Some(previous)=c.pull_request.take() && card.pull_request.as_ref().is_some_and(|p|p.merged||p.state=="closed") {c.pull_request_history.push(previous);}
            c.delivery_mode=Some(DeliveryMode::GitHubPr);c.pull_request=Some(pending.clone());c.revision+=1;db.save(&c)?;
            log(db, &c, crate::CardEvent { kind: "github.pr_publish_started", actor: "user", message: "Accepted reviewed changes for PR publication", terminal_id: None, data: json!({"request_key":key,"head":plan.card_head,"target":plan.target_branch}) }, self.now_ms())?;
            execute=true;Ok(json!({"state":"unknown","message":"Publication intent saved; refresh PR state before retrying","request_key":key}))
        })?;
        if !execute {
            return Ok(receipt);
        }
        let result = (|| -> Result<GitHubPr> {
            let message = p["message"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("Canban #{}: {}", card.number, card.title));
            let head = ops.publish(&project, &card, &plan.target_branch, &plan.token, &message)?;
            self.store.lock().unwrap().write(|db| {
                let mut c: Card = db.get(&card.id)?;
                if let Some(pr) = &mut c.pull_request {
                    pr.head = head.clone();
                }
                db.save(&c)
            })?;
            let found: Vec<Value> = client.get(&format!(
                "/repos/{repository}/pulls?state=open&head={}&base={}",
                canban_github::segment(&head_branch),
                canban_github::segment(&plan.target_branch)
            ))?;
            ensure!(found.len() <= 1, "Multiple matching PRs; inspect delivery");
            let remote = if let Some(pr) = found.first() {
                pr.clone()
            } else {
                let created = client.create_pr(
                    &repository,
                    &head_branch,
                    &plan.target_branch,
                    &card.title,
                    &format!("Canban Card #{}\n\n{}", card.number, card.body),
                )?;
                self.check_failpoint(canban_types::FP_GITHUB_AFTER_PR_WRITE_BEFORE_DB)?;
                created
            };
            let pr = policy::project(&remote, &pending)?;
            client.seed(&format!("/repos/{repository}/pulls/{}", pr.number), remote);
            ensure!(
                pr.head == head,
                "Published PR head changed; refresh and review"
            );
            Ok(pr)
        })();
        let value = self.store.lock().unwrap().write(|db| {
            let mut c: Card = db.get(&card.id)?;
            let now_ms = self.now_ms();
            let value = match result {
                Ok(pr) => {
                    let result =
                        json!({"state":"published","url":pr.url,"number":pr.number,"head":pr.head});
                    c.pull_request = Some(pr);
                    c.attention = None;
                    log(
                        db,
                        &c,
                        crate::CardEvent {
                            kind: "github.pr_published",
                            actor: "user",
                            message: "Delivery PR published",
                            terminal_id: None,
                            data: result.clone(),
                        },
                        now_ms,
                    )?;
                    result
                }
                Err(e) => {
                    let message = format!("{e:#}");
                    if let Some(pr) = &mut c.pull_request {
                        pr.state = "unknown".into();
                    }
                    attention(db, &mut c, &message, now_ms)?;
                    log(
                        db,
                        &c,
                        crate::CardEvent {
                            kind: "github.pr_publish_unknown",
                            actor: "system",
                            message: &message,
                            terminal_id: None,
                            data: json!({"request_key":key}),
                        },
                        now_ms,
                    )?;
                    json!({"state":"unknown","message":message,"request_key":key})
                }
            };
            c.revision += 1;
            db.save(&c)?;
            db.conn.execute(
                "UPDATE operations SET result=?2 WHERE id=?1",
                params![key, serde_json::to_string(&value)?],
            )?;
            Ok(value)
        })?;
        self.trigger_github_sync();
        self.emit("github", Some(card.id));
        Ok(value)
    }
    pub(crate) fn github_pr_refresh(&self, p: Value) -> Result<Value> {
        let manual = !p["_background"].as_bool().unwrap_or(false);
        let mut card: Card = self.store.lock().unwrap().db().get(strp(&p, "card_id")?)?;
        if card.pull_request.is_none() && card.is_github_pr() {
            return self.refresh_external_pr_checks_with_mode(&card, false, manual);
        }
        if card.pull_request.is_none()
            && card.branch.as_deref().is_some_and(|b| !b.trim().is_empty())
            && self.discover_branch_pr_for_card(&card)?
        {
            card = self.store.lock().unwrap().db().get(&card.id)?;
        }
        let old = card
            .pull_request
            .as_ref()
            .context("Card has no delivery PR")?;
        let account_generation = self.github_state.auth.generation();
        let client = self.github_client()?.refreshing();
        verify_repo_id(
            &client,
            &old.repository,
            old.repository_id,
            "Delivery repository identity changed",
        )?;
        let number = if old.number > 0 {
            old.number
        } else {
            let values: Vec<Value> = client.pages(&format!(
                "/repos/{}/pulls?state=all&head={}&base={}",
                old.repository,
                canban_github::segment(&old.head_branch),
                canban_github::segment(&old.base_branch)
            ))?;
            let values: Vec<_> = values
                .into_iter()
                .filter(|v| {
                    !card
                        .pull_request_history
                        .iter()
                        .any(|p| Some(p.number) == v["number"].as_u64())
                })
                .filter(|v| v["state"] == "open" || v["head"]["sha"] == old.head)
                .collect();
            if values.is_empty() {
                let mut pending = old.clone();
                pending.state = "not_published".into();
                self.store.lock().unwrap().write(|db| {
                    ensure!(
                        self.github_state.auth.generation() == account_generation,
                        "GitHub account changed; refresh again"
                    );
                    let mut c: Card = db.get(&card.id)?;
                    ensure!(
                        c.pull_request.as_ref() == Some(old),
                        "PR changed; refresh again"
                    );
                    if c.pull_request.as_ref() != Some(&pending) {
                        c.pull_request = Some(pending.clone());
                        c.attention = Some(
                            "No delivery PR found. Refresh the diff and explicitly publish again."
                                .into(),
                        );
                        c.revision += 1;
                        db.save(&c)?;
                        log(db, &c, crate::CardEvent { kind: "github.pr_not_found", actor: "github", message: "No matching delivery PR; explicit publication is available", terminal_id: None, data: json!({}) }, self.now_ms())?;
                    }
                    Ok(())
                })?;
                self.emit("github", Some(card.id));
                return Ok(serde_json::to_value(pending)?);
            }
            ensure!(
                values.len() == 1,
                "Publication is uncertain: multiple matching PRs. Inspect delivery before retrying"
            );
            values[0]["number"].as_u64().context("Invalid PR")?
        };
        let pr_response = client.response(&format!("/repos/{}/pulls/{number}", old.repository))?;
        let pr_not_modified = pr_response.not_modified;
        let remote = pr_response.data;
        let mut next = policy::project(&remote, old)?;
        let pr_open = next.state == "open";
        if next.merged || !pr_open {
            let mut newly_merged = false;
            self.store.lock().unwrap().write(|db| {
                ensure!(
                    self.github_state.auth.generation() == account_generation,
                    "GitHub account changed; discarded stale PR refresh"
                );
                let mut current: Card = db.get(&card.id)?;
                ensure!(
                    current.pull_request.as_ref() == Some(old),
                    "PR binding changed during refresh; refresh again"
                );
                let before = current.clone();
                if old.number == 0 {
                    let mut binding = old.clone();
                    binding.number = next.number;
                    binding.url = next.url.clone();
                    binding.state = "closed".into();
                    current.pull_request = Some(binding);
                    if matches!(old.state.as_str(), "unknown" | "publishing") {
                        current.attention = None;
                        if current
                            .human_gate
                            .as_ref()
                            .is_some_and(|g| g.terminal_id.is_none() && g.next_stage.is_none())
                        {
                            current.human_gate = None;
                        }
                    }
                }
                if let Some(pr) = &mut current.pull_request {
                    pr.state = "closed".into();
                    if next.merged {
                        pr.merged = true;
                    }
                }
                let now_ms = self.now_ms();
                if next.merged
                    && current.delivery.as_ref().is_none_or(|d| {
                        d.request_key != format!("github:{}:{}", next.repository_id, next.number)
                    })
                {
                    newly_merged = true;
                    let resolved_at =
                        parse_github_timestamp_ms(remote["merged_at"].as_str()).unwrap_or(now_ms);
                    current.delivery = Some(Delivery {
                        target_branch: next.base_branch.clone(),
                        commit: remote["merge_commit_sha"]
                            .as_str()
                            .unwrap_or(&next.head)
                            .into(),
                        base_commit: None,
                        strategy: None,
                        batch_id: None,
                        request_key: format!("github:{}:{}", next.repository_id, next.number),
                        merged_at: resolved_at,
                    });
                    if current.resolution.is_none() {
                        current.resolution = Some(CardResolution {
                            resolved_at,
                            kind: "merged".into(),
                            reason: None,
                            actor: "github".into(),
                        });
                    }
                    current.attention = None;
                    if let Some(gate) = current.human_gate.clone() {
                        if let Some(id) = gate.terminal_id {
                            let att: TerminalEntry = db.get(&id)?;
                            if att.agent.as_ref().is_some_and(|a| a.state == "completed") {
                                current.human_gate = None;
                                crate::workflow::advance(
                                    db,
                                    &self.config(),
                                    &mut current,
                                    Some(&att),
                                    resolved_at,
                                )?;
                            }
                        } else if gate.next_stage.is_none() {
                            current.human_gate = None;
                        }
                    }
                    log(db, &current, crate::CardEvent { kind: "github.pr_delivered", actor: "github", message: "Delivery PR merged", terminal_id: None, data: json!({"number": next.number, "commit": current.delivery.as_ref().map(|d| &d.commit)}) }, resolved_at)?;
                } else if !next.merged && next.state == "closed" {
                    current.attention = Some("Delivery PR was closed without merging".into());
                }
                if current != before {
                    current.revision += 1;
                    db.save(&current)?;
                }
                Ok(())
            })?;
            if newly_merged {
                self.sync_merged_target(&card, Some(&next.base_branch));
            }
            if next.merged {
                let _ = self.try_auto_archive_resolved(&card.id);
            }
            self.emit("github", Some(card.id));
            return Ok(serde_json::to_value(next)?);
        }

        let summary_path = format!(
            "/repos/{}/pulls/{}/canban-summary",
            next.repository, next.number
        );
        let cached_summary = client.cached::<Value>(&summary_path);
        let has_activity_obs = self.has_pr_activity_observation(next.repository_id, next.number);
        let skip_activity =
            !manual && pr_not_modified && cached_summary.is_some() && has_activity_obs;
        let skip_checks = skip_activity
            && cached_summary
                .as_ref()
                .is_some_and(|s| checks_already_settled(s, &next.head));

        let checks_summary = if skip_checks {
            if let Some(summary) = cached_summary.as_ref() {
                next.checks = summary["checks"].as_str().unwrap_or("").into();
                next.checks_summary =
                    serde_json::from_value(summary["checks_summary"].clone()).ok();
            }
            None
        } else {
            let summary = fetch_pr_checks_summary(&client, &old.repository, &next.url, &next.head)?;
            next.checks = summary.state.clone();
            next.checks_summary = Some(summary.clone());
            Some(summary)
        };

        let activity_payload = if skip_activity {
            if let Some(summary) = cached_summary.as_ref() {
                next.review_summary = summary["reviews"].as_str().unwrap_or("").into();
            }
            if let Some(checks) = checks_summary.as_ref() {
                client.seed(
                    &summary_path,
                    json!({
                        "checks": next.checks,
                        "checks_summary": checks,
                        "reviews": next.review_summary
                    }),
                );
            }
            None
        } else {
            let reviews: Vec<Value> =
                client.pages(&format!("/repos/{}/pulls/{number}/reviews", old.repository))?;
            let mut latest = std::collections::BTreeMap::new();
            for r in &reviews {
                if matches!(
                    r["state"].as_str(),
                    Some("APPROVED" | "CHANGES_REQUESTED" | "DISMISSED")
                ) {
                    latest.insert(
                        r["user"]["id"].to_string(),
                        r["state"].as_str().unwrap_or(""),
                    );
                }
            }
            next.review_summary = format!(
                "{} approvals · {} changes requested",
                latest.values().filter(|s| **s == "APPROVED").count(),
                latest
                    .values()
                    .filter(|s| **s == "CHANGES_REQUESTED")
                    .count()
            );
            if let Some(checks) = checks_summary.as_ref() {
                client.seed(
                    &summary_path,
                    json!({
                        "checks": next.checks,
                        "checks_summary": checks,
                        "reviews": next.review_summary
                    }),
                );
            }
            let prev_activity_sha = self.previous_pr_activity_sha(next.repository_id, next.number);
            let payload = fetch_pr_activity(
                &client,
                &next.repository,
                next.number,
                &next.head,
                prev_activity_sha.as_deref(),
                Some(&reviews),
            );
            seed_pr_activity_cache(&client, &next.repository, next.number, &payload);
            Some(payload)
        };
        let current_login = self.active_github_login();
        let pr_draft = remote["draft"].as_bool().unwrap_or(false);
        let mut ci_event_emitted = false;
        let mut activity_emitted = false;
        self.store.lock().unwrap().write(|db| {
            ensure!(
                self.github_state.auth.generation() == account_generation,
                "GitHub account changed; discarded stale PR refresh"
            );
            let mut current: Card = db.get(&card.id)?;
            ensure!(
                current.pull_request.as_ref() == Some(old),
                "PR binding changed during refresh; refresh again"
            );
            let before = current.clone();
            if old.number == 0 {
                let mut binding = old.clone();
                binding.number = next.number;
                binding.url = next.url.clone();
                binding.state = "open".into();
                current.pull_request = Some(binding);
                if matches!(old.state.as_str(), "unknown" | "publishing") {
                    current.attention = None;
                    if current
                        .human_gate
                        .as_ref()
                        .is_some_and(|g| g.terminal_id.is_none() && g.next_stage.is_none())
                    {
                        current.human_gate = None;
                    }
                }
            }
            if let Some(pr) = &mut current.pull_request
                && matches!(pr.state.as_str(), "merge_unknown" | "published" | "closed")
            {
                pr.state = next.state.clone();
            }
            if current.delivery_mode.is_none()
                && let Some(pr) = &mut current.pull_request
            {
                pr.head = next.head.clone();
                pr.base_branch = next.base_branch.clone();
            }
            let pr_target = PrObservationTarget {
                repository: &next.repository,
                repository_id: next.repository_id,
                number: next.number,
                url: &next.url,
                state: &next.state,
                draft: pr_draft,
                merged: next.merged,
            };
            let now_ms = self.now_ms();
            if let Some(checks) = checks_summary.as_ref() {
                ci_event_emitted =
                    record_pr_ci_observation(db, &mut current, &pr_target, checks, false, now_ms)?;
            }
            if let Some(payload) = activity_payload.as_ref() {
                activity_emitted = record_pr_activity_updates(
                    db,
                    &mut current,
                    &pr_target,
                    &next.head,
                    payload,
                    current_login.as_deref(),
                    now_ms,
                )?;
            }
            if current.delivery_mode == Some(DeliveryMode::GitHubPr)
                && next.head != old.head
                && old.number > 0
                && next.checks != "failure"
                && !current
                    .attention
                    .as_deref()
                    .is_some_and(is_review_attention_message)
            {
                current.attention =
                    Some("GitHub PR head changed; review the latest commits".into());
            }
            if current != before {
                current.revision += 1;
                db.save(&current)?;
            }
            if ci_event_emitted || activity_emitted {
                crate::events::pump_at_with_prune_state(
                    db,
                    &self.config(),
                    self.now_ms(),
                    Some(&self.last_cardless_prune_at),
                )?;
            }
            Ok(())
        })?;
        if ci_event_emitted || activity_emitted {
            self.wake_runtime();
            self.request_scripts();
            self.emit("application", Some(card.id.clone()));
        }
        self.emit("github", Some(card.id));
        Ok(serde_json::to_value(next)?)
    }

    pub(crate) fn github_pr_checks_fast_refresh(&self, card_id: &str) -> Result<()> {
        let card: Card = self.store.lock().unwrap().db().get(card_id)?;
        if !card.active() || card.resolved() {
            return Ok(());
        }
        let account_generation = self.github_state.auth.generation();
        let client = self.github_client()?.refreshing();
        let (repository, repository_id, pr_number, pr_url, head_sha) =
            if let Some(pr) = &card.pull_request {
                if pr.state != "open" || pr.merged || pr.number == 0 {
                    return Ok(());
                }
                let cached_pr = client
                    .cached::<Value>(&format!("/repos/{}/pulls/{}", pr.repository, pr.number));
                if cached_pr
                    .as_ref()
                    .is_some_and(|p| p["merged"] == true || p["state"].as_str() != Some("open"))
                {
                    return Ok(());
                }
                let head_sha = cached_pr
                    .as_ref()
                    .and_then(|p| p["head"]["sha"].as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| pr.head.clone());
                if head_sha.is_empty() {
                    return Ok(());
                }
                (
                    pr.repository.clone(),
                    pr.repository_id,
                    pr.number,
                    pr.url.clone(),
                    head_sha,
                )
            } else if card.is_github_pr()
                && let Some(source) = card.github_issue()
            {
                let Some(cached_pr) = client.cached::<Value>(&format!(
                    "/repos/{}/pulls/{}",
                    source.repository, source.number
                )) else {
                    return Ok(());
                };
                if cached_pr["merged"] == true || cached_pr["state"].as_str() != Some("open") {
                    return Ok(());
                }
                let Some(head_sha) = cached_pr["head"]["sha"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                else {
                    return Ok(());
                };
                let pr_url = cached_pr["html_url"]
                    .as_str()
                    .unwrap_or(&source.url)
                    .to_owned();
                (
                    source.repository.clone(),
                    source.repository_id,
                    source.number,
                    pr_url,
                    head_sha,
                )
            } else {
                return Ok(());
            };
        let checks_summary = fetch_pr_checks_summary(&client, &repository, &pr_url, &head_sha)?;
        let summary_path = format!("/repos/{repository}/pulls/{pr_number}/canban-summary");
        let existing_reviews = client
            .cached::<Value>(&summary_path)
            .and_then(|v| v["reviews"].as_str().map(str::to_owned))
            .unwrap_or_default();
        client.seed(
            &summary_path,
            json!({
                "checks": checks_summary.state,
                "checks_summary": checks_summary,
                "reviews": existing_reviews,
            }),
        );
        let mut ci_event_emitted = false;
        self.store.lock().unwrap().write(|db| {
            ensure!(
                self.github_state.auth.generation() == account_generation,
                "GitHub account changed; discarded stale PR check refresh"
            );
            let mut current: Card = db.get(&card.id)?;
            let before = current.clone();
            let pr_target = PrObservationTarget {
                repository: &repository,
                repository_id,
                number: pr_number,
                url: &pr_url,
                state: "open",
                draft: false,
                merged: false,
            };
            let now_ms = self.now_ms();
            ci_event_emitted = record_pr_ci_observation(
                db,
                &mut current,
                &pr_target,
                &checks_summary,
                false,
                now_ms,
            )?;
            if current != before {
                current.revision += 1;
                db.save(&current)?;
            }
            if ci_event_emitted {
                crate::events::pump_at_with_prune_state(
                    db,
                    &self.config(),
                    self.now_ms(),
                    Some(&self.last_cardless_prune_at),
                )?;
            }
            Ok(())
        })?;
        if ci_event_emitted {
            self.wake_runtime();
            self.request_scripts();
            self.emit("application", Some(card.id.clone()));
        }
        self.emit("github", Some(card.id));
        Ok(())
    }

    pub(crate) fn refresh_external_pr_checks(
        &self,
        card: &Card,
        baseline_if_unseen: bool,
    ) -> Result<Value> {
        self.refresh_external_pr_checks_with_mode(card, baseline_if_unseen, false)
    }

    fn refresh_external_pr_checks_with_mode(
        &self,
        card: &Card,
        baseline_if_unseen: bool,
        manual: bool,
    ) -> Result<Value> {
        let source = card
            .github_issue()
            .filter(|_| card.is_github_pr())
            .context("Card is not an external GitHub PR")?;
        let account_generation = self.github_state.auth.generation();
        let client = self.github_client()?.refreshing();
        verify_repo_id(
            &client,
            &source.repository,
            source.repository_id,
            "GitHub repository identity changed",
        )?;
        let pr_response = client.response(&format!(
            "/repos/{}/pulls/{}",
            source.repository, source.number
        ))?;
        let pr_not_modified = pr_response.not_modified;
        let remote = pr_response.data;
        let head_sha = remote["head"]["sha"]
            .as_str()
            .context("Invalid PR head")?
            .to_owned();
        let pr_url = remote["html_url"]
            .as_str()
            .unwrap_or(&source.url)
            .to_owned();
        let pr_state = remote["state"].as_str().unwrap_or("open").to_owned();
        let pr_draft = remote["draft"].as_bool().unwrap_or(false);
        let pr_open = pr_state == "open";
        let pr_merged =
            remote["merged"].as_bool().unwrap_or(false) || remote["merged_at"].is_string();
        if pr_merged || !pr_open {
            if pr_merged {
                let _ = self.reconcile_remote_pr_merge(&source.repository, source.number, &remote);
            }
            self.emit("github", Some(card.id.clone()));
            return Ok(json!({
                "state": if pr_merged { "merged" } else { "closed" },
                "head_sha": head_sha,
            }));
        }
        let summary_path = format!(
            "/repos/{}/pulls/{}/canban-summary",
            source.repository, source.number
        );
        let cached_summary = client.cached::<Value>(&summary_path);
        let has_activity_obs =
            self.has_pr_activity_observation(source.repository_id, source.number);
        let skip_activity =
            !manual && pr_not_modified && cached_summary.is_some() && has_activity_obs;
        let skip_checks = skip_activity
            && cached_summary
                .as_ref()
                .is_some_and(|s| checks_already_settled(s, &head_sha));

        let checks_summary = if skip_checks {
            cached_summary.as_ref().and_then(|s| {
                serde_json::from_value::<GitHubPrChecks>(s["checks_summary"].clone()).ok()
            })
        } else {
            let summary = fetch_pr_checks_summary(&client, &source.repository, &pr_url, &head_sha)?;
            client.seed(
                &summary_path,
                json!({
                    "checks": summary.state,
                    "checks_summary": summary,
                    "reviews": "",
                }),
            );
            Some(summary)
        };
        let activity_payload = if skip_activity {
            None
        } else {
            let prev_activity_sha =
                self.previous_pr_activity_sha(source.repository_id, source.number);
            let payload = fetch_pr_activity(
                &client,
                &source.repository,
                source.number,
                &head_sha,
                prev_activity_sha.as_deref(),
                None,
            );
            seed_pr_activity_cache(&client, &source.repository, source.number, &payload);
            Some(payload)
        };
        let current_login = self.active_github_login();
        let mut ci_event_emitted = false;
        let mut activity_emitted = false;
        if !skip_checks || !skip_activity {
            self.store.lock().unwrap().write(|db| {
                ensure!(
                    self.github_state.auth.generation() == account_generation,
                    "GitHub account changed; discarded stale PR refresh"
                );
                let mut current: Card = db.get(&card.id)?;
                let before = current.clone();
                let pr_target = PrObservationTarget {
                    repository: &source.repository,
                    repository_id: source.repository_id,
                    number: source.number,
                    url: &pr_url,
                    state: &pr_state,
                    draft: pr_draft,
                    merged: pr_merged,
                };
                let now_ms = self.now_ms();
                if !skip_checks && let Some(summary) = checks_summary.as_ref() {
                    ci_event_emitted = record_pr_ci_observation(
                        db,
                        &mut current,
                        &pr_target,
                        summary,
                        baseline_if_unseen,
                        now_ms,
                    )?;
                }
                if let Some(payload) = activity_payload.as_ref() {
                    activity_emitted = record_pr_activity_updates(
                        db,
                        &mut current,
                        &pr_target,
                        &head_sha,
                        payload,
                        current_login.as_deref(),
                        now_ms,
                    )?;
                }
                if current != before {
                    current.revision += 1;
                    db.save(&current)?;
                }
                if ci_event_emitted || activity_emitted {
                    crate::events::pump_at_with_prune_state(
                        db,
                        &self.config(),
                        self.now_ms(),
                        Some(&self.last_cardless_prune_at),
                    )?;
                }
                Ok(())
            })?;
        }
        if ci_event_emitted || activity_emitted {
            self.wake_runtime();
            self.request_scripts();
            self.emit("application", Some(card.id.clone()));
        }
        self.emit("github", Some(card.id.clone()));
        Ok(match checks_summary {
            Some(summary) => serde_json::to_value(summary)?,
            None => json!({"state": "unchanged", "head_sha": head_sha}),
        })
    }

    fn has_pr_activity_observation(&self, repository_id: u64, pr_number: u64) -> bool {
        let obs_id = format!("pr-activity:{repository_id}:{pr_number}");
        self.store
            .lock()
            .unwrap()
            .db()
            .conn
            .query_row(
                "SELECT 1 FROM source_observations WHERE id=?1",
                [&obs_id],
                |r| r.get::<_, i64>(0),
            )
            .optional()
            .ok()
            .flatten()
            .is_some()
    }

    fn previous_pr_activity_sha(&self, repository_id: u64, pr_number: u64) -> Option<String> {
        let obs_id = format!("pr-activity:{repository_id}:{pr_number}");
        let raw: Option<String> = self
            .store
            .lock()
            .unwrap()
            .db()
            .conn
            .query_row(
                "SELECT data FROM source_observations WHERE id=?1",
                [&obs_id],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten();
        raw.and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v["head_sha"].as_str().map(str::to_owned))
            .filter(|s| !s.is_empty())
    }

    pub(crate) fn github_discover_branch_prs(&self, project: &Project) -> Result<()> {
        let Some(source) = &project.github else {
            return Ok(());
        };
        if source.paused {
            return Ok(());
        }
        let candidates: Vec<Card> = self
            .store
            .lock()
            .unwrap()
            .db()
            .list::<Card>()?
            .into_iter()
            .filter(|c| {
                c.project_id == project.id
                    && c.active()
                    && !c.resolved()
                    && !c.is_github_pr()
                    && c.pull_request.is_none()
                    && c.branch.as_deref().is_some_and(|b| !b.trim().is_empty())
            })
            .collect();
        if candidates.is_empty() {
            return Ok(());
        }
        let account_generation = self.github_state.auth.generation();
        let client = self.github_client()?.refreshing();
        ensure!(
            client.repo(&source.repository)?.id == source.repository_id,
            "GitHub repository identity changed"
        );
        let open_prs: Vec<Value> = client.get(&format!(
            "/repos/{}/pulls?state=open&sort=updated&direction=desc&per_page=100",
            source.repository
        ))?;
        let push_owner = self.project_push_owner(project, &source.repository);
        for card in candidates {
            if self.stopped() {
                break;
            }
            let branch = card.branch.as_deref().unwrap_or("");
            let excluded: Vec<u64> = card.pull_request_history.iter().map(|p| p.number).collect();
            let matched = integration::pull_requests::match_branch_pr(
                &open_prs,
                source.repository_id,
                branch,
                &excluded,
                push_owner.as_deref(),
                None,
            )
            .cloned()
            .or_else(|| {
                if card.worktree.is_none() || !self.should_probe_branch_history(&card.id, branch) {
                    return None;
                }
                let local_head_sha = self.ops().card_head_sha(project, &card)?;
                let head_owner = push_owner
                    .as_deref()
                    .or_else(|| source.repository.split('/').next())?;
                let all_prs: Vec<Value> = client
                    .get(&format!(
                        "/repos/{}/pulls?state=all&head={}&per_page=10",
                        source.repository,
                        canban_github::segment(&format!("{head_owner}:{branch}"))
                    ))
                    .ok()?;
                integration::pull_requests::match_branch_pr(
                    &all_prs,
                    source.repository_id,
                    branch,
                    &excluded,
                    push_owner.as_deref(),
                    Some(&local_head_sha),
                )
                .cloned()
            });
            let Some(pr_item) = matched else {
                continue;
            };
            let Some(number) = pr_item["number"].as_u64() else {
                continue;
            };
            let full_pr: Value =
                client.get(&format!("/repos/{}/pulls/{number}", source.repository))?;
            let Some(linked) = integration::pull_requests::build_linked_pr(
                project,
                &card,
                source.repository_id,
                &source.repository,
                &full_pr,
            ) else {
                continue;
            };
            let saved = self.store.lock().unwrap().write(|db| {
                ensure!(
                    self.github_state.auth.generation() == account_generation,
                    "GitHub account changed; discarded stale branch PR discovery"
                );
                let mut current: Card = db.get(&card.id)?;
                if !current.active()
                    || current.pull_request.is_some()
                    || current.branch.as_deref() != Some(branch)
                    || current
                        .pull_request_history
                        .iter()
                        .any(|p| p.number == linked.number)
                {
                    return Ok(false);
                }
                current.pull_request = Some(linked.clone());
                current.revision += 1;
                db.save(&current)?;
                log(
                    db,
                    &current,
                    crate::CardEvent {
                        kind: "github.pr_linked",
                        actor: "github",
                        message: &format!("Linked PR #{} from branch {branch}", linked.number),
                        terminal_id: None,
                        data: json!({
                            "origin": "github",
                            "repository": linked.repository,
                            "repository_id": linked.repository_id,
                            "number": linked.number,
                            "url": linked.url,
                            "branch": branch,
                            "head": linked.head,
                        }),
                    },
                    self.now_ms(),
                )?;
                Ok(true)
            })?;
            if saved {
                self.emit("github", Some(card.id.clone()));
                let _ = self.github_pr_refresh(json!({"card_id": card.id}));
            }
        }
        Ok(())
    }

    fn discover_branch_pr_for_card(&self, card: &Card) -> Result<bool> {
        let Some(branch) = card.branch.as_deref().filter(|b| !b.trim().is_empty()) else {
            return Ok(false);
        };
        if !card.active() || card.is_github_pr() || card.pull_request.is_some() {
            return Ok(false);
        }
        let project: Project = self.store.lock().unwrap().db().get(&card.project_id)?;
        let Some(source) = &project.github else {
            return Ok(false);
        };
        let account_generation = self.github_state.auth.generation();
        let client = self.github_client()?.refreshing();
        ensure!(
            client.repo(&source.repository)?.id == source.repository_id,
            "GitHub repository identity changed"
        );
        let push_owner = self.project_push_owner(&project, &source.repository);
        let head_owner = push_owner
            .as_deref()
            .or_else(|| source.repository.split('/').next())
            .unwrap_or("");
        let excluded: Vec<u64> = card.pull_request_history.iter().map(|p| p.number).collect();
        let open_prs: Vec<Value> = client.get(&format!(
            "/repos/{}/pulls?state=open&head={}&per_page=10",
            source.repository,
            canban_github::segment(&format!("{head_owner}:{branch}"))
        ))?;
        let mut matched = integration::pull_requests::match_branch_pr(
            &open_prs,
            source.repository_id,
            branch,
            &excluded,
            push_owner.as_deref(),
            None,
        )
        .cloned();
        if matched.is_none() {
            let local_head_sha = self.ops().card_head_sha(&project, card);
            if let Some(sha) = local_head_sha {
                let all_prs: Vec<Value> = client.get(&format!(
                    "/repos/{}/pulls?state=all&head={}&per_page=10",
                    source.repository,
                    canban_github::segment(&format!("{head_owner}:{branch}"))
                ))?;
                matched = integration::pull_requests::match_branch_pr(
                    &all_prs,
                    source.repository_id,
                    branch,
                    &excluded,
                    push_owner.as_deref(),
                    Some(&sha),
                )
                .cloned();
            }
        }
        let Some(pr_item) = matched else {
            return Ok(false);
        };
        let Some(number) = pr_item["number"].as_u64() else {
            return Ok(false);
        };
        let full_pr: Value = client.get(&format!("/repos/{}/pulls/{number}", source.repository))?;
        let Some(linked) = integration::pull_requests::build_linked_pr(
            &project,
            card,
            source.repository_id,
            &source.repository,
            &full_pr,
        ) else {
            return Ok(false);
        };
        let saved = self.store.lock().unwrap().write(|db| {
            ensure!(
                self.github_state.auth.generation() == account_generation,
                "GitHub account changed; discarded stale branch PR discovery"
            );
            let mut current: Card = db.get(&card.id)?;
            if !current.active()
                || current.pull_request.is_some()
                || current.branch.as_deref() != Some(branch)
                || current
                    .pull_request_history
                    .iter()
                    .any(|p| p.number == linked.number)
            {
                return Ok(false);
            }
            current.pull_request = Some(linked.clone());
            current.revision += 1;
            db.save(&current)?;
            log(
                db,
                &current,
                crate::CardEvent {
                    kind: "github.pr_linked",
                    actor: "github",
                    message: &format!("Linked PR #{} from branch {branch}", linked.number),
                    terminal_id: None,
                    data: json!({
                        "origin": "github",
                        "repository": linked.repository,
                        "repository_id": linked.repository_id,
                        "number": linked.number,
                        "url": linked.url,
                        "branch": branch,
                        "head": linked.head,
                    }),
                },
                self.now_ms(),
            )?;
            Ok(true)
        })?;
        Ok(saved)
    }

    fn project_push_owner(&self, project: &Project, default_repo: &str) -> Option<String> {
        let remote_name = if project.workflow.workspace.remote.trim().is_empty() {
            "origin"
        } else {
            project.workflow.workspace.remote.trim()
        };
        let urls = self.ops().remote_urls(&project.directory, remote_name);
        urls.into_iter()
            .find(|(name, _)| name == remote_name)
            .and_then(|(_, url)| canban_github::remote_repository(&url).ok())
            .and_then(|repo| repo.split('/').next().map(str::to_owned))
            .or_else(|| default_repo.split('/').next().map(str::to_owned))
    }

    fn should_probe_branch_history(&self, card_id: &str, branch: &str) -> bool {
        let mut cache = self.github_state.branch_pr_probes.lock().unwrap();
        let now_ms = self.now_ms();
        let key = (card_id.to_owned(), branch.to_owned());
        if let Some(last_ms) = cache.get(&key)
            && now_ms.saturating_sub(*last_ms) < 300_000
        {
            return false;
        }
        cache.insert(key, now_ms);
        true
    }
    pub(crate) fn sync_merged_target(&self, card: &Card, target_branch: Option<&str>) {
        let project = {
            let store = self.store.lock().unwrap();
            store.db().get::<Project>(&card.project_id).ok()
        };
        if let Some(project) = project {
            let project = self.bound_project(&project, card);
            let holder =
                self.checkout_holder_label("GitHub PR target sync", &project, target_branch);
            let Ok(_gate) = self.try_lock_checkout(&project, holder) else {
                return;
            };
            let _ = self.ops().sync_target(&project, target_branch);
            self.git_changed();
        }
    }
    pub(crate) fn reconcile_remote_pr_merge(
        &self,
        repository: &str,
        number: u64,
        pr_data: &Value,
    ) -> Result<()> {
        if pr_data["merged"] != true {
            return Ok(());
        }
        let mut merged_cards = Vec::new();
        self.store.lock().unwrap().write(|db| {
            let repo_id_fallback = pr_data["base"]["repo"]["id"].as_u64().unwrap_or(0);
            for mut current in db.list::<Card>()? {
                if !current.active() {
                    continue;
                }
                let matches_delivery = current.pull_request.as_ref().is_some_and(|p| {
                    p.repository.eq_ignore_ascii_case(repository) && p.number == number
                });
                let matches_source = current.is_github_pr()
                    && current.github_issue().is_some_and(|s| {
                        s.repository.eq_ignore_ascii_case(repository) && s.number == number
                    });
                if !matches_delivery && !matches_source {
                    continue;
                }
                let before = current.clone();
                let repo_id = current
                    .pull_request
                    .as_ref()
                    .map(|p| p.repository_id)
                    .or_else(|| current.github_issue().map(|s| s.repository_id))
                    .unwrap_or(repo_id_fallback);
                let request_key = format!("github:{repo_id}:{number}");
                let base_branch = pr_data["base"]["ref"]
                    .as_str()
                    .or_else(|| {
                        current
                            .pull_request
                            .as_ref()
                            .map(|p| p.base_branch.as_str())
                    })
                    .unwrap_or("main")
                    .to_owned();
                let commit = pr_data["merge_commit_sha"]
                    .as_str()
                    .or_else(|| pr_data["head"]["sha"].as_str())
                    .or_else(|| current.pull_request.as_ref().map(|p| p.head.as_str()))
                    .unwrap_or("merged")
                    .to_owned();
                if let Some(pr) = &mut current.pull_request {
                    pr.merged = true;
                    pr.state = "closed".into();
                }
                let newly_merged = current
                    .delivery
                    .as_ref()
                    .is_none_or(|d| d.request_key != request_key);
                if newly_merged {
                    let resolved_at = parse_github_timestamp_ms(pr_data["merged_at"].as_str())
                        .unwrap_or_else(|| self.now_ms());
                    current.delivery = Some(Delivery {
                        target_branch: base_branch.clone(),
                        commit: commit.clone(),
                        base_commit: None,
                        strategy: None,
                        batch_id: None,
                        request_key,
                        merged_at: resolved_at,
                    });
                    if current.resolution.is_none() {
                        current.resolution = Some(CardResolution {
                            resolved_at,
                            kind: "merged".into(),
                            reason: None,
                            actor: "github".into(),
                        });
                    }
                    current.attention = None;
                    if let Some(gate) = current.human_gate.clone()
                        && let Some(id) = gate.terminal_id
                    {
                        let att: TerminalEntry = db.get(&id)?;
                        if att.agent.as_ref().is_some_and(|a| a.state == "completed") {
                            current.human_gate = None;
                            crate::workflow::advance(
                                db,
                                &self.config(),
                                &mut current,
                                Some(&att),
                                resolved_at,
                            )?;
                        }
                    }
                    log(
                        db,
                        &current,
                        crate::CardEvent {
                            kind: "github.pr_delivered",
                            actor: "github",
                            message: "Delivery PR merged",
                            terminal_id: None,
                            data: json!({"number":number,"commit":commit}),
                        },
                        resolved_at,
                    )?;
                }
                if current != before {
                    current.revision += 1;
                    db.save(&current)?;
                }
                merged_cards.push((current, base_branch, newly_merged));
            }
            Ok(())
        })?;
        for (card, base_branch, newly_merged) in merged_cards {
            if newly_merged {
                self.sync_merged_target(&card, Some(&base_branch));
            }
            let _ = self.try_auto_archive_resolved(&card.id);
        }
        Ok(())
    }
    pub(super) fn github_pr_merge(&self, p: Value) -> Result<Value> {
        let card_id = strp(&p, "card_id")?.to_owned();
        let _guard = self.try_lock_card_delivery(&card_id, "GitHub PR merge")?;
        let key = strp(&p, "request_key")?.to_owned();
        if let Some(receipt) = self.github_receipt("github.pr.merge", &p)? {
            return Ok(receipt);
        }
        let card = self
            .snapshot()?
            .cards
            .into_iter()
            .find(|c| Some(c.id.as_str()) == p["card_id"].as_str())
            .context("Card not found")?;
        let pr = policy::validate_merge(&card, strp(&p, "head")?)?;
        self.ops().verify_clean_head(&pr.workspace.path, &pr.head)?;
        let mut execute = false;
        let mut saved_pr = None;
        let receipt=self.mutate("github.pr.merge",&p,|db|{
            let c:Card=db.get(strp(&p,"card_id")?)?;revise(&c,&p)?;
            ensure!(c.pull_request.as_ref().is_some_and(|binding|binding.repository_id==pr.repository_id && binding.number==pr.number),"PR binding changed; refresh before merging");saved_pr=Some(pr.clone());execute=true;
            log(db, &c, crate::CardEvent { kind: "github.pr_merge_started", actor: "user", message: "Accepted delivery PR for GitHub merge", terminal_id: None, data: json!({"head":pr.head,"request_key":key}) }, self.now_ms())?;
            Ok(json!({"state":"unknown","message":"Merge intent saved; refresh remote PR before retrying","request_key":key}))
        })?;
        if !execute {
            return Ok(receipt);
        }
        let _merging = self.track_merging(&card.id);
        let pr = saved_pr.unwrap();
        let result = (|| -> Result<Value> {
            let client = self.github_client()?.refreshing();
            ensure!(
                client.repo(&pr.repository)?.id == pr.repository_id,
                "Delivery repository identity changed"
            );
            let live: Value =
                client.get(&format!("/repos/{}/pulls/{}", pr.repository, pr.number))?;
            let live = policy::project(&live, &pr)?;
            ensure!(
                live.head == pr.head && live.state == "open" && !live.merged,
                "PR changed; refresh and review before merging"
            );
            let merged = client.merge_pr(&pr.repository, pr.number, &pr.head)?;
            if merged["merged"] == true {
                self.check_failpoint(canban_types::FP_GITHUB_AFTER_PR_WRITE_BEFORE_DB)?;
            }
            Ok(merged)
        })();
        let value = match result {
            Ok(v) if v["merged"] == true => json!({"state":"merged","commit":v["sha"]}),
            Ok(_) => {
                json!({"state":"failed","message":"GitHub did not merge this PR. Check branch protections and required reviews."})
            }
            Err(e) => {
                json!({"state":"unknown","message":format!("{e:#}; refresh PR state before retrying")})
            }
        };
        self.store.lock().unwrap().write(|db| {
            let mut current: Card = db.get(strp(&p, "card_id")?)?;
            let now_ms = self.now_ms();
            if value["state"] == "merged" {
                let commit = value["commit"]
                    .as_str()
                    .context("GitHub returned no merge commit")?;
                let resolved_at = now_ms;
                current.delivery = Some(Delivery {
                    target_branch: pr.base_branch.clone(),
                    commit: commit.into(),
                    base_commit: None,
                    strategy: None,
                    batch_id: None,
                    request_key: format!("github:{}:{}", pr.repository_id, pr.number),
                    merged_at: resolved_at,
                });
                current.resolution = Some(CardResolution {
                    resolved_at,
                    kind: "merged".into(),
                    reason: None,
                    actor: "user".into(),
                });
                if let Some(pr) = &mut current.pull_request {
                    pr.merged = true;
                    pr.state = "closed".into();
                }
                current.attention = None;
                if let Some(gate) = current.human_gate.clone()
                    && let Some(id) = gate.terminal_id
                {
                    let att: TerminalEntry = db.get(&id)?;
                    if att.agent.as_ref().is_some_and(|a| a.state == "completed") {
                        current.human_gate = None;
                        crate::workflow::advance(
                            db,
                            &self.config(),
                            &mut current,
                            Some(&att),
                            resolved_at,
                        )?;
                    }
                }
                log(
                    db,
                    &current,
                    crate::CardEvent {
                        kind: "github.pr_merged",
                        actor: "user",
                        message: "Delivery PR merged on GitHub",
                        terminal_id: None,
                        data: json!({"commit":commit,"request_key":key,"number":pr.number}),
                    },
                    resolved_at,
                )?;
            } else {
                let message = value["message"]
                    .as_str()
                    .unwrap_or("Inspect GitHub delivery before retrying");
                if value["state"] == "unknown"
                    && let Some(pr) = &mut current.pull_request
                {
                    pr.state = "merge_unknown".into();
                }
                attention(db, &mut current, message, now_ms)?;
                log(
                    db,
                    &current,
                    crate::CardEvent {
                        kind: "github.pr_merge_attention",
                        actor: "system",
                        message,
                        terminal_id: None,
                        data: json!({"request_key":key,"number":pr.number}),
                    },
                    now_ms,
                )?;
            }
            current.revision += 1;
            db.save(&current)?;
            db.conn.execute(
                "UPDATE operations SET result=?2 WHERE id=?1",
                params![key, serde_json::to_string(&value)?],
            )?;
            Ok(())
        })?;
        drop(_merging);
        drop(_guard);
        if value["state"] == "merged" {
            self.sync_merged_target(&card, Some(&pr.base_branch));
            let _ = self.try_auto_archive_resolved(&card.id);
        }
        self.trigger_github_sync();
        self.emit("github", Some(strp(&p, "card_id")?.into()));
        Ok(value)
    }
}

fn verify_repo_id(
    client: &canban_github::Client,
    repository: &str,
    expected_id: u64,
    err_msg: &str,
) -> Result<()> {
    let repo_info: canban_github::models::Repository =
        match client.cached(&format!("/repos/{repository}")) {
            Some(info) => info,
            None => client.repo(repository)?,
        };
    ensure!(repo_info.id == expected_id, "{err_msg}");
    Ok(())
}

fn checks_already_settled(summary: &Value, expected_head: &str) -> bool {
    let head_matches = summary["checks_summary"]["head_sha"].as_str() == Some(expected_head);
    let settled = matches!(summary["checks"].as_str(), Some("success" | "failure"));
    head_matches && settled
}

pub(crate) fn is_ci_attention_message(msg: &str) -> bool {
    msg.starts_with("CI failed") || msg.starts_with("GitHub checks failed")
}

fn ci_failure_attention_message(pr_number: u64, summary: &GitHubPrChecks) -> String {
    let names: Vec<&str> = summary
        .failed_checks
        .iter()
        .take(3)
        .map(|c| c.name.as_str())
        .collect();
    if names.is_empty() {
        format!(
            "CI failed on PR #{pr_number} ({}/{} failed)",
            summary.failed, summary.total
        )
    } else {
        format!(
            "CI failed on PR #{pr_number}: {} ({}/{} failed)",
            names.join(", "),
            summary.failed,
            summary.total
        )
    }
}

fn fetch_pr_checks_summary(
    client: &canban_github::Client,
    repository: &str,
    pr_url: &str,
    head_sha: &str,
) -> Result<GitHubPrChecks> {
    let mut runs = Vec::new();
    for page in 1..=100 {
        let response: Value = client.get(&format!(
            "/repos/{repository}/commits/{}/check-runs?per_page=100&page={page}",
            canban_github::segment(head_sha)
        ))?;
        let page_runs = response["check_runs"]
            .as_array()
            .context("Invalid GitHub checks response")?;
        runs.extend(page_runs.iter().cloned());
        if page_runs.len() < 100 {
            break;
        }
        ensure!(
            page < 100,
            "Check listing incomplete; refresh was not committed"
        );
    }
    let statuses: Value = client.get(&format!(
        "/repos/{repository}/commits/{}/status",
        canban_github::segment(head_sha)
    ))?;
    Ok(policy::summarize_checks(pr_url, head_sha, &runs, &statuses))
}

/// Identity and lifecycle snapshot of a GitHub PR being observed for CI or activity updates.
struct PrObservationTarget<'a> {
    repository: &'a str,
    repository_id: u64,
    number: u64,
    url: &'a str,
    state: &'a str,
    draft: bool,
    merged: bool,
}

impl PrObservationTarget<'_> {
    fn is_open(&self) -> bool {
        self.state.eq_ignore_ascii_case("open")
    }

    fn observation_key(&self, prefix: &str) -> String {
        format!("{prefix}:{}:{}", self.repository_id, self.number)
    }
}

fn record_pr_ci_observation(
    db: Db<'_>,
    card: &mut Card,
    pr: &PrObservationTarget<'_>,
    summary: &GitHubPrChecks,
    baseline_if_unseen: bool,
    now_ms: u64,
) -> Result<bool> {
    let (repository, repository_id, pr_number, pr_url, pr_open, pr_merged) = (
        pr.repository,
        pr.repository_id,
        pr.number,
        pr.url,
        pr.is_open(),
        pr.merged,
    );
    if !pr_open || pr_merged || summary.head_sha.is_empty() {
        return Ok(false);
    }
    let obs_id = pr.observation_key("pr-ci");
    let prev: Option<String> = db
        .conn
        .query_row(
            "SELECT data FROM source_observations WHERE id=?1",
            [&obs_id],
            |r| r.get(0),
        )
        .optional()?;
    let prev_json: Value = prev
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or(Value::Null);
    let prev_sha = prev_json["head_sha"].as_str().unwrap_or("");
    let prev_outcome = prev_json["outcome"].as_str().unwrap_or("");

    let save_obs = |outcome: &str| -> Result<()> {
        let data = json!({
            "head_sha": summary.head_sha,
            "outcome": outcome,
            "total": summary.total,
            "failed": summary.failed,
        });
        db.conn.execute(
            "INSERT INTO source_observations(id,data) VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET data=excluded.data",
            params![obs_id, serde_json::to_string(&data)?],
        )?;
        Ok(())
    };

    if summary.state == "running" {
        if prev_sha != summary.head_sha || prev_outcome != "running" {
            save_obs("running")?;
        }
        return Ok(false);
    }

    if !matches!(summary.state.as_str(), "success" | "failure") {
        return Ok(false);
    }

    if prev_sha == summary.head_sha && prev_outcome == summary.state {
        return Ok(false);
    }

    if prev_sha.is_empty() && baseline_if_unseen {
        save_obs(&summary.state)?;
        return Ok(false);
    }

    save_obs(&summary.state)?;

    if card.pull_request.is_some() {
        if summary.state == "failure" {
            card.attention = Some(ci_failure_attention_message(pr_number, summary));
        } else if card
            .attention
            .as_deref()
            .is_some_and(is_ci_attention_message)
        {
            card.attention = None;
        }
    }

    let (kind, message, summary_text) = if summary.state == "failure" {
        let names: Vec<&str> = summary
            .failed_checks
            .iter()
            .take(3)
            .map(|c| c.name.as_str())
            .collect();
        let detail = if names.is_empty() {
            format!("{}/{} failed", summary.failed, summary.total)
        } else {
            format!(
                "{}/{} failed ({})",
                summary.failed,
                summary.total,
                names.join(", ")
            )
        };
        let msg = format!("CI failed on PR #{pr_number} · {detail}");
        ("github.pr.ci_failed", msg, detail)
    } else {
        let detail = format!("{}/{} checks passed", summary.passed, summary.total);
        let msg = format!("CI passed on PR #{pr_number} ({detail})");
        ("github.pr.ci_succeeded", msg, detail)
    };

    log(
        db,
        card,
        crate::CardEvent {
            kind,
            actor: "github",
            message: &message,
            terminal_id: None,
            data: json!({
                "origin": "github",
                "repository": repository,
                "repository_id": repository_id,
                "number": pr_number,
                "url": pr_url,
                "checks_url": summary.url,
                "head_sha": summary.head_sha,
                "branch": card.branch,
                "stage": card.stage,
                "state": summary.state,
                "total": summary.total,
                "passed": summary.passed,
                "failed": summary.failed,
                "running": summary.running,
                "summary": summary_text,
                "failed_checks": summary.failed_checks,
            }),
        },
        now_ms,
    )?;
    Ok(true)
}

fn is_review_attention_message(msg: &str) -> bool {
    msg.starts_with("Changes requested on PR")
}

struct PrActivityPayload {
    issue_comments: Vec<Value>,
    review_comments: Vec<Value>,
    reviews: Vec<Value>,
    commits: Vec<String>,
    commit_authors: Vec<String>,
    compare_url: Option<String>,
}

fn fetch_pr_activity(
    client: &canban_github::Client,
    repository: &str,
    pr_number: u64,
    head_sha: &str,
    prev_sha: Option<&str>,
    preloaded_reviews: Option<&[Value]>,
) -> PrActivityPayload {
    let issue_comments = client
        .pages::<Value>(&format!("/repos/{repository}/issues/{pr_number}/comments"))
        .unwrap_or_default();
    let review_comments = client
        .pages::<Value>(&format!("/repos/{repository}/pulls/{pr_number}/comments"))
        .unwrap_or_default();
    let reviews = match preloaded_reviews {
        Some(existing) => existing.to_vec(),
        None => client
            .pages::<Value>(&format!("/repos/{repository}/pulls/{pr_number}/reviews"))
            .unwrap_or_default(),
    };
    let mut commits = Vec::new();
    let mut commit_authors = Vec::new();
    let mut compare_url = None;
    if let Some(prev) = prev_sha.filter(|s| !s.is_empty() && *s != head_sha)
        && let Ok(cmp) = client.get::<Value>(&format!(
            "/repos/{repository}/compare/{}...{}",
            canban_github::segment(prev),
            canban_github::segment(head_sha)
        ))
    {
        compare_url = cmp["html_url"].as_str().map(str::to_owned);
        if let Some(list) = cmp["commits"].as_array() {
            for c in list.iter().take(5) {
                let sha_short: String = c["sha"].as_str().unwrap_or("").chars().take(7).collect();
                let msg = c["commit"]["message"]
                    .as_str()
                    .and_then(|m| m.lines().next())
                    .unwrap_or("")
                    .trim();
                if !msg.is_empty() {
                    commits.push(format!("{sha_short} · {msg}"));
                }
                if let Some(login) = c["author"]["login"]
                    .as_str()
                    .or_else(|| c["committer"]["login"].as_str())
                    .filter(|s| !s.is_empty())
                {
                    commit_authors.push(login.to_owned());
                }
            }
        }
    }
    PrActivityPayload {
        issue_comments,
        review_comments,
        reviews,
        commits,
        commit_authors,
        compare_url,
    }
}

fn seed_pr_activity_cache(
    client: &canban_github::Client,
    repository: &str,
    pr_number: u64,
    payload: &PrActivityPayload,
) {
    let mut issue_map = serde_json::Map::new();
    for c in &payload.issue_comments {
        if let Some(id) = c["id"].as_u64() {
            issue_map.insert(
                id.to_string(),
                json!({
                    "body": c["body"].as_str().unwrap_or(""),
                    "url": c["html_url"].as_str().unwrap_or(""),
                    "created_at": c["created_at"].as_str().unwrap_or(""),
                }),
            );
        }
    }
    let mut review_comment_map = serde_json::Map::new();
    for c in &payload.review_comments {
        if let Some(id) = c["id"].as_u64() {
            review_comment_map.insert(
                id.to_string(),
                json!({
                    "body": c["body"].as_str().unwrap_or(""),
                    "url": c["html_url"].as_str().unwrap_or(""),
                    "path": c["path"].as_str().unwrap_or(""),
                    "line": c["line"].as_u64().or_else(|| c["original_line"].as_u64()),
                    "created_at": c["created_at"].as_str().unwrap_or(""),
                }),
            );
        }
    }
    let mut review_map = serde_json::Map::new();
    for r in &payload.reviews {
        if let Some(id) = r["id"].as_u64() {
            review_map.insert(
                id.to_string(),
                json!({
                    "body": r["body"].as_str().unwrap_or(""),
                    "url": r["html_url"].as_str().unwrap_or(""),
                    "state": r["state"].as_str().unwrap_or(""),
                    "submitted_at": r["submitted_at"].as_str().unwrap_or(""),
                    "created_at": r["created_at"].as_str().unwrap_or(""),
                }),
            );
        }
    }
    client.seed(
        &format!("/repos/{repository}/pulls/{pr_number}/canban-activity"),
        json!({
            "issue_comments": issue_map,
            "review_comments": review_comment_map,
            "reviews": review_map,
        }),
    );
}

fn record_pr_activity_updates(
    db: Db<'_>,
    card: &mut Card,
    pr: &PrObservationTarget<'_>,
    head_sha: &str,
    payload: &PrActivityPayload,
    current_login: Option<&str>,
    now_ms: u64,
) -> Result<bool> {
    let (repository, repository_id, pr_number, pr_url, pr_state, pr_draft, pr_merged) = (
        pr.repository,
        pr.repository_id,
        pr.number,
        pr.url,
        pr.state,
        pr.draft,
        pr.merged,
    );
    let obs_id = pr.observation_key("pr-activity");
    let prev: Option<String> = db
        .conn
        .query_row(
            "SELECT data FROM source_observations WHERE id=?1",
            [&obs_id],
            |r| r.get(0),
        )
        .optional()?;

    let issue_ids: Vec<u64> = payload
        .issue_comments
        .iter()
        .filter_map(|c| c["id"].as_u64())
        .collect();
    let review_comment_ids: Vec<u64> = payload
        .review_comments
        .iter()
        .filter_map(|c| c["id"].as_u64())
        .collect();
    let review_ids: Vec<u64> = payload
        .reviews
        .iter()
        .filter(|r| r["state"].as_str() != Some("PENDING"))
        .filter_map(|r| r["id"].as_u64())
        .collect();

    let next_obs = json!({
        "head_sha": head_sha,
        "state": pr_state,
        "draft": pr_draft,
        "issue_comment_ids": issue_ids,
        "review_comment_ids": review_comment_ids,
        "review_ids": review_ids,
    });
    let save_obs = || -> Result<()> {
        db.conn.execute(
            "INSERT INTO source_observations(id,data) VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET data=excluded.data",
            params![obs_id, serde_json::to_string(&next_obs)?],
        )?;
        Ok(())
    };

    let Some(prev_raw) = prev else {
        save_obs()?;
        return Ok(false);
    };
    let prev_json: Value = serde_json::from_str(&prev_raw).unwrap_or(Value::Null);
    let prev_sha = prev_json["head_sha"].as_str().unwrap_or("");
    let prev_state = prev_json["state"].as_str().unwrap_or("");
    let prev_draft = prev_json["draft"].as_bool().unwrap_or(false);
    let prev_issue_ids: Vec<u64> = prev_json["issue_comment_ids"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_u64())
        .collect();
    let prev_rc_ids: Vec<u64> = prev_json["review_comment_ids"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_u64())
        .collect();
    let prev_review_ids: Vec<u64> = prev_json["review_ids"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_u64())
        .collect();

    let pr_open = pr_state == "open";
    let mut emitted = false;
    let is_self = |author: &str| current_login.is_some_and(|l| l.eq_ignore_ascii_case(author));

    if pr_open && !pr_merged && !prev_sha.is_empty() && !head_sha.is_empty() && prev_sha != head_sha
    {
        let short_sha: String = head_sha.chars().take(7).collect();
        let diff_url = payload
            .compare_url
            .clone()
            .unwrap_or_else(|| format!("{}/commits/{head_sha}", pr_url.trim_end_matches('/')));
        let self_action =
            !payload.commit_authors.is_empty() && payload.commit_authors.iter().all(|a| is_self(a));
        let msg = if payload.commits.is_empty() {
            format!("PR #{pr_number} updated · new commits ({short_sha})")
        } else {
            format!(
                "PR #{pr_number} updated · {} new commit{} ({short_sha})",
                payload.commits.len(),
                if payload.commits.len() == 1 { "" } else { "s" }
            )
        };
        log(
            db,
            card,
            crate::CardEvent {
                kind: "github.pr.updated",
                actor: "github",
                message: &msg,
                terminal_id: None,
                data: json!({
                    "origin": "github",
                    "repository": repository,
                    "repository_id": repository_id,
                    "number": pr_number,
                    "url": pr_url,
                    "diff_url": diff_url,
                    "head_sha": head_sha,
                    "prev_sha": prev_sha,
                    "commits": payload.commits,
                    "stage": card.stage,
                    "self_action": self_action,
                }),
            },
            now_ms,
        )?;
        emitted = true;
    }

    if !pr_merged && !prev_state.is_empty() && prev_state != pr_state {
        let (state_key, msg) = if pr_state == "open" {
            ("reopened", format!("PR #{pr_number} reopened"))
        } else {
            ("closed", format!("PR #{pr_number} closed without merging"))
        };
        log(
            db,
            card,
            crate::CardEvent {
                kind: "github.pr.state_changed",
                actor: "github",
                message: &msg,
                terminal_id: None,
                data: json!({
                    "origin": "github",
                    "repository": repository,
                    "repository_id": repository_id,
                    "number": pr_number,
                    "url": pr_url,
                    "state": state_key,
                    "stage": card.stage,
                    "self_action": false,
                }),
            },
            now_ms,
        )?;
        emitted = true;
    } else if pr_open && !pr_merged && prev_draft != pr_draft {
        let (state_key, msg) = if pr_draft {
            ("draft", format!("PR #{pr_number} converted to draft"))
        } else {
            (
                "ready_for_review",
                format!("PR #{pr_number} marked ready for review"),
            )
        };
        log(
            db,
            card,
            crate::CardEvent {
                kind: "github.pr.state_changed",
                actor: "github",
                message: &msg,
                terminal_id: None,
                data: json!({
                    "origin": "github",
                    "repository": repository,
                    "repository_id": repository_id,
                    "number": pr_number,
                    "url": pr_url,
                    "state": state_key,
                    "stage": card.stage,
                    "self_action": false,
                }),
            },
            now_ms,
        )?;
        emitted = true;
    }

    for c in &payload.issue_comments {
        let Some(cid) = c["id"].as_u64() else {
            continue;
        };
        if prev_issue_ids.contains(&cid) {
            continue;
        }
        let author = c["user"]["login"].as_str().unwrap_or("github");
        let self_action = is_self(author)
            || crate::events::github::has_written_receipt(db, repository, "comment", cid);
        let url = c["html_url"].as_str().unwrap_or(pr_url);
        let occurred_at = parse_github_timestamp_ms(c["created_at"].as_str()).unwrap_or(now_ms);
        log(
            db,
            card,
            crate::CardEvent {
                kind: "github.pr.commented",
                actor: &format!("github:{author}"),
                message: &format!("{author} commented on PR #{pr_number}"),
                terminal_id: None,
                data: json!({
                    "origin": "github",
                    "repository": repository,
                    "repository_id": repository_id,
                    "number": pr_number,
                    "comment_id": cid,
                    "kind": "issue_comment",
                    "url": url,
                    "pr_url": pr_url,
                    "stage": card.stage,
                    "self_action": self_action,
                    "occurred_at": occurred_at,
                }),
            },
            occurred_at,
        )?;
        emitted = true;
    }

    for c in &payload.review_comments {
        let Some(cid) = c["id"].as_u64() else {
            continue;
        };
        if prev_rc_ids.contains(&cid) {
            continue;
        }
        let author = c["user"]["login"].as_str().unwrap_or("github");
        let self_action = is_self(author)
            || crate::events::github::has_written_receipt(db, repository, "comment", cid);
        let url = c["html_url"].as_str().unwrap_or(pr_url);
        let path = c["path"].as_str().unwrap_or("");
        let line = c["line"].as_u64().or_else(|| c["original_line"].as_u64());
        let occurred_at = parse_github_timestamp_ms(c["created_at"].as_str()).unwrap_or(now_ms);
        log(
            db,
            card,
            crate::CardEvent {
                kind: "github.pr.commented",
                actor: &format!("github:{author}"),
                message: &format!("{author} commented on {path} in PR #{pr_number}"),
                terminal_id: None,
                data: json!({
                    "origin": "github",
                    "repository": repository,
                    "repository_id": repository_id,
                    "number": pr_number,
                    "comment_id": cid,
                    "kind": "review_comment",
                    "path": path,
                    "line": line,
                    "url": url,
                    "pr_url": pr_url,
                    "stage": card.stage,
                    "self_action": self_action,
                    "occurred_at": occurred_at,
                }),
            },
            occurred_at,
        )?;
        emitted = true;
    }

    for r in &payload.reviews {
        let Some(rid) = r["id"].as_u64() else {
            continue;
        };
        let state = r["state"].as_str().unwrap_or("");
        if state == "PENDING" || prev_review_ids.contains(&rid) {
            continue;
        }
        let has_body = !r["body"].as_str().unwrap_or("").trim().is_empty();
        if state == "COMMENTED" && !has_body {
            continue;
        }
        let author = r["user"]["login"].as_str().unwrap_or("github");
        let self_action = is_self(author)
            || crate::events::github::has_written_receipt(db, repository, "review", rid);
        let url = r["html_url"].as_str().unwrap_or(pr_url);
        let occurred_at = parse_github_timestamp_ms(r["submitted_at"].as_str())
            .or_else(|| parse_github_timestamp_ms(r["created_at"].as_str()))
            .unwrap_or(now_ms);
        let msg = match state {
            "APPROVED" => format!("{author} approved PR #{pr_number}"),
            "CHANGES_REQUESTED" => format!("{author} requested changes on PR #{pr_number}"),
            "DISMISSED" => format!("{author} dismissed review on PR #{pr_number}"),
            _ => format!("{author} reviewed PR #{pr_number}"),
        };
        if card.pull_request.is_some() && pr_open && !pr_merged {
            if state == "CHANGES_REQUESTED" && !self_action {
                card.attention = Some(format!("Changes requested on PR #{pr_number} by @{author}"));
            } else if state == "APPROVED"
                && card
                    .attention
                    .as_deref()
                    .is_some_and(is_review_attention_message)
            {
                card.attention = None;
            }
        }
        log(
            db,
            card,
            crate::CardEvent {
                kind: "github.pr.reviewed",
                actor: &format!("github:{author}"),
                message: &msg,
                terminal_id: None,
                data: json!({
                    "origin": "github",
                    "repository": repository,
                    "repository_id": repository_id,
                    "number": pr_number,
                    "review_id": rid,
                    "state": state,
                    "has_body": has_body,
                    "url": url,
                    "pr_url": pr_url,
                    "stage": card.stage,
                    "self_action": self_action,
                    "occurred_at": occurred_at,
                }),
            },
            occurred_at,
        )?;
        emitted = true;
    }

    if next_obs != prev_json {
        save_obs()?;
    }
    Ok(emitted)
}

fn parse_github_timestamp_ms(raw: Option<&str>) -> Option<u64> {
    canban_notifications::parse_rfc3339_ms(raw?)
}
