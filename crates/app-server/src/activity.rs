//! User dwell recording, Agent working segment flushing, and Insights activity queries.
use super::*;
use std::collections::BTreeMap;

const MAX_RECORD_BATCH: usize = 200;
const MAX_DWELL_DURATION_MS: u64 = 12 * 60 * 60 * 1000;
const FUTURE_SLACK_MS: u64 = 60_000;
const MAX_ACTIVITY_RANGE_MS: u64 = 8 * 24 * 60 * 60 * 1000;
const MAX_ACTIVITY_ROWS: usize = 20_000;
const MAX_BUCKET_BOUNDARIES: usize = 400;

fn opt_id(val: &Value, key: &str) -> Result<Option<String>> {
    match val.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                ensure!(trimmed.len() <= 256, "{key} is too long");
                Ok(Some(trimmed.to_owned()))
            }
        }
        Some(_) => bail!("{key} must be a string"),
    }
}

fn parse_kinds(p: &Value) -> Result<Option<Vec<ActivityKind>>> {
    let Some(raw) = p.get("kinds").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let arr = raw.as_array().context("kinds must be an array")?;
    let mut kinds = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item.as_str().context("kinds entries must be strings")?;
        let kind = match s {
            "dwell" => ActivityKind::Dwell,
            "agent" => ActivityKind::Agent,
            other => bail!("Unknown activity kind '{other}'"),
        };
        if !kinds.contains(&kind) {
            kinds.push(kind);
        }
    }
    Ok(Some(kinds))
}

fn find_terminal<'a>(
    snapshot: &'a Snapshot,
    core_id: &str,
    address: &str,
) -> Option<&'a TerminalEntry> {
    snapshot.terminals.iter().find(|entry| {
        AppServer::terminal_binding(snapshot, entry).is_some_and(|(bound_core, bound_addr)| {
            bound_addr == address && (core_id.is_empty() || bound_core == core_id)
        })
    })
}

fn special_profile_id<'a>(snapshot: &'a Snapshot, entry_id: &str) -> Option<&'a str> {
    if let Some(cfg) = snapshot
        .configuration_sessions
        .iter()
        .find(|c| c.id == entry_id)
    {
        return Some(cfg.profile_id.as_str());
    }
    if let Some(batch) = snapshot.merge_batches.iter().find(|b| b.id == entry_id) {
        return Some(batch.profile_id.as_str());
    }
    if let Some(srun) = snapshot
        .scheduled_runs
        .iter()
        .find(|r| r.terminal_id.as_deref() == Some(entry_id) || r.id == entry_id)
    {
        return srun.profile_id.as_deref();
    }
    None
}

struct AgentWorkSpan<'a> {
    core_id: &'a str,
    address: &'a str,
    start_ms: u64,
    end_ms: u64,
    hint_engine: Option<&'a str>,
    open: bool,
}

fn build_agent_segment(
    snapshot: &Snapshot,
    config: &Config,
    span: AgentWorkSpan<'_>,
) -> Option<ActivitySegment> {
    let AgentWorkSpan {
        core_id,
        address,
        start_ms,
        end_ms,
        hint_engine,
        open,
    } = span;
    if end_ms <= start_ms {
        return None;
    }
    let entry = find_terminal(snapshot, core_id, address)?;
    if let Some(run) = &entry.agent {
        return Some(ActivitySegment {
            id: None,
            kind: ActivityKind::Agent,
            start_ms,
            end_ms,
            project_id: Some(run.project_id.clone()),
            card_id: Some(run.card_id.clone()),
            terminal_id: Some(entry.id.clone()),
            open,
            data: ActivityDetail::Agent(AgentWorkData {
                profile_id: run.profile.id.clone(),
                provider: run.profile.provider_name(),
                model: run.profile.effective_model(),
                engine: hint_engine
                    .map(str::to_owned)
                    .or_else(|| Some(run.profile.command_name())),
                stage: Some(run.stage.clone()),
                run_number: Some(run.number),
                trigger: Some(run.trigger.to_string()),
                manual: false,
            }),
        });
    }
    let runtime = entry.runtime.as_ref()?;
    let project_id = snapshot.terminal_project_id(entry).map(str::to_owned);
    let card_id = snapshot
        .terminal_contexts
        .iter()
        .find(|c| c.terminal_id == entry.id)
        .and_then(|c| c.card_id.clone())
        .or_else(|| entry.origin_card_id.clone());

    if let Some(pid) = special_profile_id(snapshot, &entry.id)
        && let Some(profile) = config.runtimes.iter().find(|p| p.id == pid)
    {
        return Some(ActivitySegment {
            id: None,
            kind: ActivityKind::Agent,
            start_ms,
            end_ms,
            project_id,
            card_id,
            terminal_id: Some(entry.id.clone()),
            open,
            data: ActivityDetail::Agent(AgentWorkData {
                profile_id: profile.id.clone(),
                provider: profile.provider_name(),
                model: profile.effective_model(),
                engine: hint_engine
                    .map(str::to_owned)
                    .or_else(|| Some(profile.command_name())),
                stage: None,
                run_number: None,
                trigger: None,
                manual: false,
            }),
        });
    }

    let raw_engine = entry
        .agent_engine
        .as_deref()
        .or(runtime.observed_agent.as_deref())
        .or(hint_engine)?;
    let normalized = raw_engine.strip_prefix("herdr:").unwrap_or(raw_engine);
    if normalized.is_empty() {
        return None;
    }
    Some(ActivitySegment {
        id: None,
        kind: ActivityKind::Agent,
        start_ms,
        end_ms,
        project_id,
        card_id,
        terminal_id: Some(entry.id.clone()),
        open,
        data: ActivityDetail::Agent(AgentWorkData {
            profile_id: "manual".into(),
            provider: normalized.to_owned(),
            model: "unknown".into(),
            engine: Some(normalized.to_owned()),
            stage: None,
            run_number: None,
            trigger: None,
            manual: true,
        }),
    })
}

fn clip_into_buckets(
    boundaries: &[u64],
    buckets: &mut [ActivityBucket],
    agent_maps: &mut [BTreeMap<(String, String, String), u64>],
    seg: &ActivitySegment,
) {
    if seg.end_ms <= seg.start_ms {
        return;
    }
    let first = boundaries[0];
    let last = *boundaries.last().unwrap();
    if seg.end_ms <= first || seg.start_ms >= last {
        return;
    }
    let start_idx = boundaries
        .partition_point(|&b| b <= seg.start_ms)
        .saturating_sub(1);
    let end_idx = boundaries
        .partition_point(|&b| b < seg.end_ms)
        .min(buckets.len());
    for i in start_idx..end_idx {
        let bucket = &mut buckets[i];
        let overlap = seg
            .end_ms
            .min(bucket.end_ms)
            .saturating_sub(seg.start_ms.max(bucket.start_ms));
        if overlap == 0 {
            continue;
        }
        let pid = seg.project_id.as_deref().filter(|s| !s.is_empty());
        match (&seg.kind, &seg.data) {
            (ActivityKind::Dwell, ActivityDetail::Dwell(dwell)) => {
                match dwell.lane {
                    DwellLane::Card => bucket.dwell.card += overlap,
                    DwellLane::Terminal => bucket.dwell.terminal += overlap,
                    DwellLane::Other => bucket.dwell.other += overlap,
                }
                if let Some(pid) = pid {
                    bucket
                        .by_project
                        .entry(pid.to_owned())
                        .or_default()
                        .dwell_ms += overlap;
                }
            }
            (ActivityKind::Agent, ActivityDetail::Agent(agent)) => {
                bucket.agent_ms += overlap;
                if let Some(pid) = pid {
                    bucket
                        .by_project
                        .entry(pid.to_owned())
                        .or_default()
                        .agent_ms += overlap;
                }
                *agent_maps[i]
                    .entry((
                        agent.profile_id.clone(),
                        agent.provider.clone(),
                        agent.model.clone(),
                    ))
                    .or_default() += overlap;
            }
            _ => {}
        }
    }
}

impl AppServer {
    pub(super) fn flush_agent_work(&self) -> Result<()> {
        let closed = {
            let mut inv = self.inventory.lock().unwrap();
            if inv.closed_work.is_empty() {
                return Ok(());
            }
            std::mem::take(&mut inv.closed_work)
        };
        self.persist_closed_agent_work(&closed)
    }

    pub(super) fn finish_agent_work(&self) -> Result<()> {
        let closed = {
            let mut inv = self.inventory.lock().unwrap();
            inv.close_all_working(self.now_ms());
            if inv.closed_work.is_empty() {
                return Ok(());
            }
            std::mem::take(&mut inv.closed_work)
        };
        self.persist_closed_agent_work(&closed)
    }

    fn persist_closed_agent_work(&self, closed: &[observation::ClosedAgentWork]) -> Result<()> {
        if closed.is_empty() {
            return Ok(());
        }
        let mut snapshot = self.store.lock().unwrap().db().terminal_snapshot()?;
        self.populate_terminal_contexts(&mut snapshot);
        let config = self.config();
        let rows: Vec<ActivitySegment> = closed
            .iter()
            .filter_map(|work| {
                build_agent_segment(
                    &snapshot,
                    &config,
                    AgentWorkSpan {
                        core_id: &work.core,
                        address: &work.address,
                        start_ms: work.start_ms,
                        end_ms: work.end_ms,
                        hint_engine: work.engine.as_deref(),
                        open: false,
                    },
                )
            })
            .collect();
        if rows.is_empty() {
            return Ok(());
        }
        self.store
            .lock()
            .unwrap()
            .write(|db| db.insert_activity_segments(&rows).map(|_| ()))
    }

    fn open_agent_work_segments(
        &self,
        snapshot: &Snapshot,
        config: &Config,
        current_now: u64,
    ) -> Vec<ActivitySegment> {
        let open_items: Vec<(String, observation::OpenAgentWork)> = {
            let inv = self.inventory.lock().unwrap();
            inv.working
                .iter()
                .map(|(addr, w)| (addr.clone(), w.clone()))
                .collect()
        };
        open_items
            .into_iter()
            .filter_map(|(addr, w)| {
                build_agent_segment(
                    snapshot,
                    config,
                    AgentWorkSpan {
                        core_id: &w.core,
                        address: &addr,
                        start_ms: w.since,
                        end_ms: current_now,
                        hint_engine: w.engine.as_deref(),
                        open: true,
                    },
                )
            })
            .collect()
    }

    pub(super) fn activity_record(&self, p: &Value) -> Result<Value> {
        let arr = p
            .get("segments")
            .and_then(Value::as_array)
            .context("segments array is required")?;
        ensure!(
            arr.len() <= MAX_RECORD_BATCH,
            "At most {MAX_RECORD_BATCH} segments may be recorded per call"
        );
        if arr.is_empty() {
            return Ok(json!({"recorded": 0}));
        }
        let current_now = self.now_ms();
        let mut rows = Vec::with_capacity(arr.len());
        for seg in arr {
            ensure!(seg.is_object(), "Each segment must be an object");
            let start_ms = seg
                .get("start_ms")
                .and_then(Value::as_u64)
                .context("start_ms is required")?;
            let end_ms = seg
                .get("end_ms")
                .and_then(Value::as_u64)
                .context("end_ms is required")?;
            ensure!(end_ms > start_ms, "Segment end_ms must exceed start_ms");
            ensure!(
                end_ms - start_ms <= MAX_DWELL_DURATION_MS,
                "Segment duration exceeds 12h maximum"
            );
            ensure!(
                end_ms <= current_now.saturating_add(FUTURE_SLACK_MS),
                "Segment end_ms cannot be in the future"
            );
            let lane_raw = seg
                .get("lane")
                .and_then(Value::as_str)
                .context("lane is required")?;
            let lane = match lane_raw {
                "card" => DwellLane::Card,
                "terminal" => DwellLane::Terminal,
                "other" => DwellLane::Other,
                other => bail!("Invalid dwell lane '{other}'"),
            };
            let page = seg
                .get("page")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .context("page is required")?;
            ensure!(page.len() <= 64, "page name is too long");
            rows.push(ActivitySegment {
                id: None,
                kind: ActivityKind::Dwell,
                start_ms,
                end_ms,
                project_id: opt_id(seg, "project_id")?,
                card_id: opt_id(seg, "card_id")?,
                terminal_id: opt_id(seg, "terminal_id")?,
                open: false,
                data: ActivityDetail::Dwell(DwellData {
                    lane,
                    page: page.to_owned(),
                }),
            });
        }
        let recorded = self
            .store
            .lock()
            .unwrap()
            .write(|db| db.insert_activity_segments(&rows))?;
        Ok(json!({ "recorded": recorded }))
    }

    pub(super) fn insights_activity(&self, p: &Value) -> Result<Value> {
        let from_ms = p
            .get("from_ms")
            .and_then(Value::as_u64)
            .context("from_ms is required")?;
        let to_ms = p
            .get("to_ms")
            .and_then(Value::as_u64)
            .context("to_ms is required")?;
        ensure!(to_ms > from_ms, "to_ms must be greater than from_ms");
        ensure!(
            to_ms - from_ms <= MAX_ACTIVITY_RANGE_MS,
            "insights.activity range cannot exceed 8 days"
        );
        let kinds = parse_kinds(p)?;
        let project_raw = opt_id(p, "project_id")?;

        let (project, mut snapshot, mut segments, mut truncated) = {
            let store = self.store.lock().unwrap();
            let db = store.db();
            let project = project_raw
                .as_deref()
                .map(|pid| super::resolve_project_id(db, pid).unwrap_or_else(|_| pid.to_owned()));
            let (rows, truncated) = db.query_activity_segments(
                from_ms,
                to_ms,
                project.as_deref(),
                kinds.as_deref(),
                MAX_ACTIVITY_ROWS,
            )?;
            let snapshot = db.terminal_snapshot()?;
            (project, snapshot, rows, truncated)
        };
        for seg in &mut segments {
            seg.start_ms = seg.start_ms.max(from_ms);
            seg.end_ms = seg.end_ms.min(to_ms);
        }

        let include_agent = kinds
            .as_ref()
            .is_none_or(|k| k.contains(&ActivityKind::Agent));
        if include_agent {
            self.populate_terminal_contexts(&mut snapshot);
            let config = self.config();
            let current_now = self.now_ms();
            for mut seg in self.open_agent_work_segments(&snapshot, &config, current_now) {
                if let Some(pid) = project.as_deref()
                    && seg.project_id.as_deref() != Some(pid)
                {
                    continue;
                }
                if seg.end_ms <= from_ms || seg.start_ms >= to_ms {
                    continue;
                }
                seg.start_ms = seg.start_ms.max(from_ms);
                seg.end_ms = seg.end_ms.min(to_ms);
                if seg.end_ms <= seg.start_ms {
                    continue;
                }
                if segments.len() >= MAX_ACTIVITY_ROWS {
                    truncated = true;
                    break;
                }
                segments.push(seg);
            }
        }
        segments.sort_by_key(|s| (s.start_ms, s.end_ms, s.id.unwrap_or(i64::MAX)));
        Ok(json!({ "segments": segments, "truncated": truncated }))
    }

    pub(super) fn insights_activity_buckets(&self, p: &Value) -> Result<Value> {
        let raw_bounds = p
            .get("boundaries")
            .and_then(Value::as_array)
            .context("boundaries array is required")?;
        ensure!(
            (2..=MAX_BUCKET_BOUNDARIES).contains(&raw_bounds.len()),
            "boundaries must contain between 2 and {MAX_BUCKET_BOUNDARIES} timestamps"
        );
        let mut boundaries = Vec::with_capacity(raw_bounds.len());
        for b in raw_bounds {
            let ms = b.as_u64().context("boundaries entries must be integers")?;
            if let Some(&prev) = boundaries.last() {
                ensure!(ms > prev, "boundaries must be strictly increasing");
            }
            boundaries.push(ms);
        }
        let kinds = parse_kinds(p)?;
        let project_raw = opt_id(p, "project_id")?;

        let first = boundaries[0];
        let last = *boundaries.last().unwrap();
        let mut buckets: Vec<ActivityBucket> = boundaries
            .windows(2)
            .map(|w| ActivityBucket {
                start_ms: w[0],
                end_ms: w[1],
                ..Default::default()
            })
            .collect();
        let mut agent_maps: Vec<BTreeMap<(String, String, String), u64>> =
            vec![BTreeMap::new(); buckets.len()];

        let (project, mut snapshot) = {
            let store = self.store.lock().unwrap();
            let db = store.db();
            let project = project_raw
                .as_deref()
                .map(|pid| super::resolve_project_id(db, pid).unwrap_or_else(|_| pid.to_owned()));
            db.for_each_activity_segment(
                first,
                last,
                project.as_deref(),
                kinds.as_deref(),
                |seg| {
                    clip_into_buckets(&boundaries, &mut buckets, &mut agent_maps, &seg);
                    Ok(())
                },
            )?;
            let snapshot = db.terminal_snapshot()?;
            (project, snapshot)
        };

        let include_agent = kinds
            .as_ref()
            .is_none_or(|k| k.contains(&ActivityKind::Agent));
        if include_agent {
            self.populate_terminal_contexts(&mut snapshot);
            let config = self.config();
            let current_now = self.now_ms();
            for seg in self.open_agent_work_segments(&snapshot, &config, current_now) {
                if let Some(pid) = project.as_deref()
                    && seg.project_id.as_deref() != Some(pid)
                {
                    continue;
                }
                clip_into_buckets(&boundaries, &mut buckets, &mut agent_maps, &seg);
            }
        }

        for (bucket, map) in buckets.iter_mut().zip(agent_maps) {
            let mut stats: Vec<AgentBucketStat> = map
                .into_iter()
                .map(|((profile_id, provider, model), ms)| AgentBucketStat {
                    profile_id,
                    provider,
                    model,
                    ms,
                })
                .collect();
            stats.sort_by(|a, b| {
                b.ms.cmp(&a.ms)
                    .then_with(|| a.profile_id.cmp(&b.profile_id))
                    .then_with(|| a.provider.cmp(&b.provider))
                    .then_with(|| a.model.cmp(&b.model))
            });
            bucket.by_agent = stats;
        }
        Ok(json!({ "buckets": buckets }))
    }

    pub(super) fn insights_token_usage(&self, p: &Value) -> Result<Value> {
        let raw_bounds = p
            .get("boundaries")
            .and_then(Value::as_array)
            .context("boundaries array is required")?;
        ensure!(
            (2..=MAX_BUCKET_BOUNDARIES).contains(&raw_bounds.len()),
            "boundaries must contain between 2 and {MAX_BUCKET_BOUNDARIES} timestamps"
        );
        let mut boundaries = Vec::with_capacity(raw_bounds.len());
        for b in raw_bounds {
            let ms = b.as_u64().context("boundaries entries must be integers")?;
            if let Some(&prev) = boundaries.last() {
                ensure!(ms > prev, "boundaries must be strictly increasing");
            }
            boundaries.push(ms);
        }
        let project_raw = opt_id(p, "project_id")?;
        let first = boundaries[0];
        let last = *boundaries.last().unwrap();

        #[derive(Clone, Default)]
        struct UsageAccum {
            usage: canban_types::TokenUsage,
            turns: u64,
        }
        impl UsageAccum {
            fn add(&mut self, u: &canban_types::TokenUsage) {
                self.usage.add_assign(u);
                self.turns = self.turns.saturating_add(1);
            }
            fn to_json(&self) -> Value {
                json!({
                    "uncached_input_tokens": self.usage.uncached_input_tokens,
                    "cached_read_tokens": self.usage.cached_read_tokens,
                    "cached_write_tokens": self.usage.cached_write_tokens,
                    "output_tokens": self.usage.output_tokens,
                    "thought_tokens": self.usage.thought_tokens,
                    "turns": self.turns,
                })
            }
        }

        #[derive(Clone, Default)]
        struct GroupUsageAccum {
            total: UsageAccum,
            subagent: UsageAccum,
            context: canban_types::ContextPressureStat,
        }

        #[derive(Clone, Default)]
        struct ThreadCacheAccum {
            card_id: Option<String>,
            project_id: Option<String>,
            warm_turns: u64,
            total_turns: u64,
            warm_uncached_input: u64,
            warm_cached_read: u64,
            sessions: std::collections::BTreeSet<String>,
            peak_context_fill_bps: u32,
            by_mr: BTreeMap<(String, String), u64>,
        }

        const MIN_CACHE_BUST_WARM_TURNS: u64 = 2;
        const MIN_CACHE_BUST_UNCACHED_TOKENS: u64 = 10_000;
        const MAX_CACHE_BUSTERS: usize = 20;

        let mut totals = UsageAccum::default();
        let mut main_totals = UsageAccum::default();
        let mut subagent_totals = UsageAccum::default();
        let mut context_totals = canban_types::ContextPressureStat::default();
        let mut buckets: Vec<UsageAccum> = vec![UsageAccum::default(); boundaries.len() - 1];
        let mut by_model: BTreeMap<(String, String), GroupUsageAccum> = BTreeMap::new();
        let mut by_runtime: BTreeMap<String, GroupUsageAccum> = BTreeMap::new();
        let mut turn_decay: Vec<canban_types::TurnDecayBucket> = (0..5)
            .map(|i| canban_types::TurnDecayBucket {
                bucket_id: i as u8,
                ..Default::default()
            })
            .collect();
        let mut threads: BTreeMap<String, ThreadCacheAccum> = BTreeMap::new();

        let (history_start, top_cache_busters) = {
            let store = self.store.lock().unwrap();
            let db = store.db();
            let project = project_raw
                .as_deref()
                .map(|pid| super::resolve_project_id(db, pid).unwrap_or_else(|_| pid.to_owned()));
            db.for_each_token_usage(first, last, project.as_deref(), |sample| {
                let idx = boundaries.partition_point(|&b| b <= sample.created_at);
                if idx == 0 || idx >= boundaries.len() {
                    return Ok(());
                }
                let bucket_idx = idx - 1;
                totals.add(&sample.usage);
                buckets[bucket_idx].add(&sample.usage);
                if sample.is_subagent {
                    subagent_totals.add(&sample.usage);
                } else {
                    main_totals.add(&sample.usage);
                }
                let runtime_key = if sample.runtime.trim().is_empty() {
                    "unknown".to_owned()
                } else {
                    sample.runtime.trim().to_owned()
                };
                let model_key = if sample.model.trim().is_empty() {
                    runtime_key.clone()
                } else {
                    sample.model.trim().to_owned()
                };
                let m_entry = by_model
                    .entry((model_key.clone(), runtime_key.clone()))
                    .or_default();
                m_entry.total.add(&sample.usage);
                if sample.is_subagent {
                    m_entry.subagent.add(&sample.usage);
                }
                let r_entry = by_runtime.entry(runtime_key.clone()).or_default();
                r_entry.total.add(&sample.usage);
                if sample.is_subagent {
                    r_entry.subagent.add(&sample.usage);
                }

                // Context pressure, turn-index decay, and cache-busting diagnostics strictly
                // track main turns (`is_subagent = 0`) because subagent rows persist
                // `turn_index = 0` and `context = None`.
                if !sample.is_subagent {
                    let mut turn_fill_bps = 0u32;
                    if let Some(ctx) = sample.context
                        && let Some(win) = ctx.window_tokens.filter(|&w| w > 0)
                    {
                        context_totals.record(ctx.used_tokens, win);
                        m_entry.context.record(ctx.used_tokens, win);
                        r_entry.context.record(ctx.used_tokens, win);
                        turn_fill_bps = ((u128::from(ctx.used_tokens) * 10_000
                            + u128::from(win) / 2)
                            / u128::from(win))
                        .min(10_000) as u32;
                    }
                    let decay_idx = canban_types::turn_decay_bucket_index(sample.turn_index);
                    let dbucket = &mut turn_decay[decay_idx];
                    dbucket.uncached_input_tokens = dbucket
                        .uncached_input_tokens
                        .saturating_add(sample.usage.uncached_input_tokens);
                    dbucket.cached_read_tokens = dbucket
                        .cached_read_tokens
                        .saturating_add(sample.usage.cached_read_tokens);
                    dbucket.cached_write_tokens = dbucket
                        .cached_write_tokens
                        .saturating_add(sample.usage.cached_write_tokens);
                    dbucket.output_tokens = dbucket
                        .output_tokens
                        .saturating_add(sample.usage.output_tokens);
                    dbucket.turns = dbucket.turns.saturating_add(1);
                    if let Some(ctx) = sample.context
                        && let Some(win) = ctx.window_tokens.filter(|&w| w > 0)
                    {
                        dbucket.context.record(ctx.used_tokens, win);
                    }

                    let t_entry = threads.entry(sample.thread_id.clone()).or_default();
                    if t_entry.card_id.is_none() {
                        t_entry.card_id = sample.card_id.clone();
                    }
                    if t_entry.project_id.is_none() {
                        t_entry.project_id = sample.project_id.clone();
                    }
                    t_entry.total_turns = t_entry.total_turns.saturating_add(1);
                    t_entry.sessions.insert(sample.session_id.clone());
                    t_entry.peak_context_fill_bps =
                        t_entry.peak_context_fill_bps.max(turn_fill_bps);
                    *t_entry.by_mr.entry((model_key, runtime_key)).or_default() +=
                        sample.usage.total_input_tokens();
                    if sample.turn_index >= 1 {
                        t_entry.warm_turns = t_entry.warm_turns.saturating_add(1);
                        let wasted = sample
                            .usage
                            .uncached_input_tokens
                            .saturating_add(sample.usage.cached_write_tokens);
                        t_entry.warm_uncached_input =
                            t_entry.warm_uncached_input.saturating_add(wasted);
                        t_entry.warm_cached_read = t_entry
                            .warm_cached_read
                            .saturating_add(sample.usage.cached_read_tokens);
                    }
                }
                Ok(())
            })?;

            let mut candidates: Vec<(String, ThreadCacheAccum)> = threads
                .into_iter()
                .filter(|(_, acc)| {
                    acc.warm_turns >= MIN_CACHE_BUST_WARM_TURNS
                        && acc.warm_uncached_input >= MIN_CACHE_BUST_UNCACHED_TOKENS
                })
                .collect();
            candidates.sort_by(|a, b| {
                b.1.warm_uncached_input
                    .cmp(&a.1.warm_uncached_input)
                    .then_with(|| b.1.warm_turns.cmp(&a.1.warm_turns))
                    .then_with(|| a.0.cmp(&b.0))
            });
            candidates.truncate(MAX_CACHE_BUSTERS);

            let mut top_busters = Vec::with_capacity(candidates.len());
            for (tid, acc) in candidates {
                let primary = acc
                    .by_mr
                    .into_iter()
                    .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
                    .map(|(mr, _)| mr)
                    .unwrap_or_else(|| ("unknown".into(), "unknown".into()));
                let (title, navigable, archived) = if let Some(cid) = acc.card_id.as_deref() {
                    match db.get::<Card>(cid) {
                        Ok(card) if card.removed_at.is_none() => (
                            format!("#{} {}", card.number, card.title),
                            true,
                            card.archived_at.is_some(),
                        ),
                        _ => (tid.clone(), false, false),
                    }
                } else {
                    match db.get_chat_thread(&tid) {
                        Ok(Some(thread)) => (
                            if thread.title.trim().is_empty() {
                                tid.clone()
                            } else {
                                thread.title
                            },
                            !thread.archived,
                            thread.archived,
                        ),
                        _ => (tid.clone(), false, false),
                    }
                };
                top_busters.push(canban_types::CacheBustThreadStat {
                    thread_id: tid,
                    card_id: acc.card_id,
                    project_id: acc.project_id,
                    title,
                    primary_model: primary.0,
                    primary_runtime: primary.1,
                    warm_turns: acc.warm_turns,
                    total_turns: acc.total_turns,
                    warm_uncached_input: acc.warm_uncached_input,
                    warm_cached_read: acc.warm_cached_read,
                    session_resets: u32::try_from(acc.sessions.len().saturating_sub(1))
                        .unwrap_or(u32::MAX),
                    peak_context_fill_bps: acc.peak_context_fill_bps,
                    navigable,
                    archived,
                });
            }

            (db.oldest_token_usage_ms(project.as_deref())?, top_busters)
        };

        let mut model_rows: Vec<((String, String), GroupUsageAccum)> =
            by_model.into_iter().collect();
        model_rows.sort_by(|a, b| {
            b.1.total
                .usage
                .total_input_tokens()
                .cmp(&a.1.total.usage.total_input_tokens())
                .then_with(|| {
                    b.1.total
                        .usage
                        .output_tokens
                        .cmp(&a.1.total.usage.output_tokens)
                })
                .then_with(|| a.0.cmp(&b.0))
        });

        let mut runtime_rows: Vec<(String, GroupUsageAccum)> = by_runtime.into_iter().collect();
        runtime_rows.sort_by(|a, b| {
            b.1.total
                .usage
                .total_input_tokens()
                .cmp(&a.1.total.usage.total_input_tokens())
                .then_with(|| {
                    b.1.total
                        .usage
                        .output_tokens
                        .cmp(&a.1.total.usage.output_tokens)
                })
                .then_with(|| a.0.cmp(&b.0))
        });

        let buckets_json: Vec<Value> = boundaries
            .windows(2)
            .zip(buckets)
            .map(|(w, acc)| {
                json!({
                    "start_ms": w[0],
                    "end_ms": w[1],
                    "uncached_input_tokens": acc.usage.uncached_input_tokens,
                    "cached_read_tokens": acc.usage.cached_read_tokens,
                    "cached_write_tokens": acc.usage.cached_write_tokens,
                    "output_tokens": acc.usage.output_tokens,
                    "thought_tokens": acc.usage.thought_tokens,
                    "turns": acc.turns,
                })
            })
            .collect();

        let by_model_json: Vec<Value> = model_rows
            .into_iter()
            .map(|((model, runtime), acc)| {
                json!({
                    "model": model,
                    "runtime": runtime,
                    "uncached_input_tokens": acc.total.usage.uncached_input_tokens,
                    "cached_read_tokens": acc.total.usage.cached_read_tokens,
                    "cached_write_tokens": acc.total.usage.cached_write_tokens,
                    "output_tokens": acc.total.usage.output_tokens,
                    "thought_tokens": acc.total.usage.thought_tokens,
                    "turns": acc.total.turns,
                    "context": acc.context,
                    "subagent": acc.subagent.to_json(),
                })
            })
            .collect();

        let by_runtime_json: Vec<Value> = runtime_rows
            .into_iter()
            .map(|(runtime, acc)| {
                json!({
                    "runtime": runtime,
                    "uncached_input_tokens": acc.total.usage.uncached_input_tokens,
                    "cached_read_tokens": acc.total.usage.cached_read_tokens,
                    "cached_write_tokens": acc.total.usage.cached_write_tokens,
                    "output_tokens": acc.total.usage.output_tokens,
                    "thought_tokens": acc.total.usage.thought_tokens,
                    "turns": acc.total.turns,
                    "context": acc.context,
                    "subagent": acc.subagent.to_json(),
                })
            })
            .collect();

        Ok(json!({
            "totals": totals.to_json(),
            "buckets": buckets_json,
            "by_model": by_model_json,
            "by_runtime": by_runtime_json,
            "history_start": history_start,
            "split": {
                "main": main_totals.to_json(),
                "subagent": subagent_totals.to_json(),
            },
            "context_totals": context_totals,
            "turn_decay": turn_decay,
            "top_cache_busters": top_cache_busters,
        }))
    }

    pub(super) fn insights_task_effort(&self, p: &Value) -> Result<Value> {
        const MAX_TASK_EFFORT_RANGE_MS: u64 = 400 * 24 * 60 * 60 * 1000;
        const MAX_TASK_EFFORT_CARDS: usize = 500;

        let from_ms = p
            .get("from_ms")
            .and_then(Value::as_u64)
            .context("from_ms is required")?;
        let to_ms = p
            .get("to_ms")
            .and_then(Value::as_u64)
            .context("to_ms is required")?;
        ensure!(to_ms > from_ms, "to_ms must be greater than from_ms");
        ensure!(
            to_ms - from_ms <= MAX_TASK_EFFORT_RANGE_MS,
            "insights.task_effort range cannot exceed 400 days"
        );
        let prev_from_ms = p.get("prev_from_ms").and_then(Value::as_u64).unwrap_or(0);
        let prev_to_ms = p.get("prev_to_ms").and_then(Value::as_u64).unwrap_or(0);
        ensure!(
            prev_to_ms >= prev_from_ms,
            "prev_to_ms must be >= prev_from_ms"
        );
        let project_raw = opt_id(p, "project_id")?;
        let now_ms = self.now_ms();

        let store = self.store.lock().unwrap();
        let db = store.db();
        let project_filter = project_raw
            .as_deref()
            .map(|pid| super::resolve_project_id(db, pid).unwrap_or_else(|_| pid.to_owned()));

        let projects: Vec<Project> = db.list()?;
        let project_columns: BTreeMap<String, Vec<String>> = projects
            .into_iter()
            .map(|proj| {
                let cols = proj
                    .workflow
                    .stages
                    .into_iter()
                    .map(|s| s.id)
                    .collect::<Vec<_>>();
                (proj.id, cols)
            })
            .collect();

        let cards: Vec<Card> = db
            .list::<Card>()?
            .into_iter()
            .filter(|c| {
                c.removed_at.is_none()
                    && c.resolved()
                    && project_filter
                        .as_deref()
                        .is_none_or(|pid| c.project_id == pid)
            })
            .collect();

        if cards.is_empty() {
            return Ok(serde_json::to_value(
                canban_types::TaskEffortResponse::default(),
            )?);
        }

        // Load relevant resolution & rework events for candidate cards in one indexed query.
        let mut events_by_card: BTreeMap<String, Vec<Event>> = BTreeMap::new();
        {
            const EFFORT_EVENT_KINDS: &[&str] = &[
                "review.merged",
                "github.pr_merged",
                "github.pr_delivered",
                "github.pr.merged",
                "card.resolved",
                "card.stage_changed",
                "workflow.rework",
            ];
            let kinds_json = serde_json::to_string(EFFORT_EVENT_KINDS)?;
            let mut q = db.conn.prepare(
                "SELECT data FROM events \
                 WHERE card_id IS NOT NULL AND card_id != '' \
                   AND (?1 IS NULL OR project_id = ?1) \
                   AND json_extract(data, '$.kind') IN (SELECT value FROM json_each(?2)) \
                 ORDER BY card_id, number",
            )?;
            let rows = q.query_map(rusqlite::params![project_filter, kinds_json], |r| {
                r.get::<_, String>(0)
            })?;
            for row in rows {
                let ev: Event = serde_json::from_str(&row?)?;
                if ev.created_at <= now_ms {
                    events_by_card
                        .entry(ev.card_id.clone())
                        .or_default()
                        .push(ev);
                }
            }
        }
        for evs in events_by_card.values_mut() {
            evs.sort_by_key(|e| (e.created_at, e.sequence));
        }

        let mut current_cards: Vec<(Card, u64)> = Vec::new();
        let mut prev_cards: Vec<Card> = Vec::new();
        for card in cards {
            let ev_refs: Option<Vec<&Event>> =
                events_by_card.get(&card.id).map(|evs| evs.iter().collect());
            let Some(merged_at) = canban_types::resolve_card_merged_at(&card, ev_refs.as_deref())
                .filter(|&t| t > 0 && t <= now_ms)
            else {
                continue;
            };
            if merged_at >= from_ms && merged_at < to_ms {
                current_cards.push((card, merged_at));
            } else if prev_to_ms > prev_from_ms
                && merged_at >= prev_from_ms
                && merged_at < prev_to_ms
            {
                prev_cards.push(card);
            }
        }

        // Load workflow_runs once for historical `decision == "rework"` fallback.
        let mut runs_by_card: BTreeMap<String, Vec<WorkflowRun>> = BTreeMap::new();
        for run in db.list::<WorkflowRun>()? {
            if let Some(cid) = run.card_id.as_deref().filter(|s| !s.is_empty())
                && project_filter
                    .as_deref()
                    .is_none_or(|pid| run.project_id == pid)
            {
                runs_by_card.entry(cid.to_owned()).or_default().push(run);
            }
        }

        let count_human_rework = |card: &Card| -> u32 {
            let cols = project_columns
                .get(&card.project_id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let mut rework_count = 0u32;
            let mut seen_wf_rework: std::collections::BTreeSet<(String, u64)> =
                std::collections::BTreeSet::new();

            if let Some(evs) = events_by_card.get(&card.id) {
                for ev in evs {
                    if ev.kind == "workflow.rework" {
                        let wf_id = ev.data["workflow_run_id"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned();
                        let visit = ev.data["visit"].as_u64().unwrap_or(0);
                        if seen_wf_rework.insert((wf_id, visit)) {
                            rework_count = rework_count.saturating_add(1);
                        }
                    } else if ev.kind == "card.stage_changed" {
                        let from = ev.data["from"].as_str().unwrap_or_default();
                        let to = ev.data["to"].as_str().unwrap_or_default();
                        let reason = ev.data["reason"].as_str();
                        if canban_types::is_backward_stage_transition(cols, from, to, reason) {
                            rework_count = rework_count.saturating_add(1);
                        }
                    }
                }
            }
            if let Some(runs) = runs_by_card.get(&card.id) {
                for run in runs {
                    for entry in &run.history {
                        if entry["decision"].as_str() == Some("rework") {
                            let visit = entry["visit"].as_u64().unwrap_or(0);
                            if seen_wf_rework.insert((run.id.clone(), visit)) {
                                rework_count = rework_count.saturating_add(1);
                            }
                        }
                    }
                }
            }
            rework_count
        };

        let prev_resolved = u32::try_from(prev_cards.len()).unwrap_or(u32::MAX);
        let prev_first_pass = u32::try_from(
            prev_cards
                .iter()
                .filter(|c| count_human_rework(c) == 0)
                .count(),
        )
        .unwrap_or(u32::MAX);

        current_cards.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.id.cmp(&b.0.id)));
        let truncated = current_cards.len() > MAX_TASK_EFFORT_CARDS;
        current_cards.truncate(MAX_TASK_EFFORT_CARDS);

        let cur_ids: Vec<String> = current_cards.iter().map(|(c, _)| c.id.clone()).collect();
        let token_effort = db.card_token_effort(&cur_ids)?;
        let agent_effort = db.card_agent_effort(&cur_ids)?;

        let samples = current_cards
            .into_iter()
            .map(|(card, resolved_at)| {
                let tok = token_effort.get(&card.id);
                let ag = agent_effort.get(&card.id);
                let primary_model = tok
                    .and_then(|t| t.primary_model.clone())
                    .or_else(|| ag.and_then(|a| a.primary_model.clone()));
                let primary_runtime = tok
                    .and_then(|t| t.primary_runtime.clone())
                    .or_else(|| ag.and_then(|a| a.primary_runtime.clone()));
                let rework_count = count_human_rework(&card);
                canban_types::CardEffortSample {
                    card_id: card.id,
                    project_id: card.project_id,
                    number: card.number,
                    title: card.title,
                    resolved_at,
                    total_tokens: tok.map(|t| t.total_tokens),
                    main_turns: tok.map(|t| t.main_turns),
                    agent_ms: ag.map(|a| a.agent_ms),
                    primary_model,
                    primary_runtime,
                    rework_count,
                }
            })
            .collect();

        Ok(serde_json::to_value(canban_types::TaskEffortResponse {
            samples,
            truncated,
            prev_resolved,
            prev_first_pass,
        })?)
    }
}
