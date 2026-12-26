//! SQLite persistence and aggregation helpers for per-turn [`TokenUsageSample`] records.

use anyhow::Result;
use canban_types::{ContextUsage, SessionTokenUsage, TokenUsage, TokenUsageSample};
use rusqlite::params;
use std::collections::HashMap;

use crate::Db;

/// Aggregated full-lifecycle token usage for a single resolved Card.
#[derive(Clone, Debug, Default)]
pub struct CardTokenEffortRow {
    pub total_tokens: u64,
    pub main_turns: u32,
    pub primary_model: Option<String>,
    pub primary_runtime: Option<String>,
}

/// Aggregated full-lifecycle agent working duration for a single resolved Card.
#[derive(Clone, Debug, Default)]
pub struct CardAgentEffortRow {
    pub agent_ms: u64,
    pub primary_model: Option<String>,
    pub primary_runtime: Option<String>,
}

impl Db<'_> {
    /// Appends a persisted per-turn [`TokenUsageSample`] row and returns its assigned row ID.
    pub fn insert_token_usage(&self, sample: &TokenUsageSample) -> Result<i64> {
        let ctx_used = sample.context.map(|c| c.used_tokens as i64);
        let ctx_window = sample
            .context
            .and_then(|c| c.window_tokens)
            .filter(|&w| w > 0)
            .map(|w| w as i64);
        self.conn.execute(
            "INSERT INTO token_usage(\
                thread_id, session_id, message_id, project_id, card_id, bot_id,\
                runtime, model, turn_index, is_subagent, status,\
                uncached_input_tokens, cached_read_tokens, cached_write_tokens,\
                output_tokens, thought_tokens, context_used_tokens, context_window_tokens,\
                created_at\
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19)",
            params![
                sample.thread_id,
                sample.session_id,
                sample.message_id.as_deref(),
                sample.project_id.as_deref(),
                sample.card_id.as_deref(),
                sample.bot_id.as_deref(),
                sample.runtime,
                sample.model,
                sample.turn_index as i64,
                i64::from(sample.is_subagent),
                sample.status,
                sample.usage.uncached_input_tokens as i64,
                sample.usage.cached_read_tokens as i64,
                sample.usage.cached_write_tokens as i64,
                sample.usage.output_tokens as i64,
                sample.usage.thought_tokens as i64,
                ctx_used,
                ctx_window,
                sample.created_at as i64,
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Aggregates cumulative [`SessionTokenUsage`] for `session_id`, including the most recent
    /// context-window snapshot reported within that session.
    pub fn session_token_usage(&self, session_id: &str) -> Result<SessionTokenUsage> {
        let (uncached, cached_read, cached_write, output, thought, turns): (
            i64,
            i64,
            i64,
            i64,
            i64,
            i64,
        ) = self.conn.query_row(
            "SELECT \
                COALESCE(SUM(uncached_input_tokens), 0),\
                COALESCE(SUM(cached_read_tokens), 0),\
                COALESCE(SUM(cached_write_tokens), 0),\
                COALESCE(SUM(output_tokens), 0),\
                COALESCE(SUM(thought_tokens), 0),\
                COUNT(*) \
             FROM token_usage \
             WHERE session_id = ?1 AND is_subagent = 0",
            params![session_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )?;

        let latest_ctx: Option<(Option<i64>, Option<i64>)> = match self.conn.query_row(
            "SELECT context_used_tokens, context_window_tokens \
             FROM token_usage \
             WHERE session_id = ?1 AND is_subagent = 0 \
               AND (context_used_tokens IS NOT NULL OR context_window_tokens IS NOT NULL) \
             ORDER BY created_at DESC, id DESC \
             LIMIT 1",
            params![session_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ) {
            Ok(row) => Some(row),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(err) => return Err(err.into()),
        };

        let context = latest_ctx.and_then(|(used, win)| {
            let ctx = ContextUsage {
                used_tokens: used.and_then(|v| u64::try_from(v).ok()).unwrap_or(0),
                window_tokens: win.and_then(|v| u64::try_from(v).ok()).filter(|&w| w > 0),
            };
            (!ctx.is_empty()).then_some(ctx)
        });

        Ok(SessionTokenUsage {
            session_id: session_id.to_owned(),
            usage: TokenUsage {
                uncached_input_tokens: u64::try_from(uncached).unwrap_or(0),
                cached_read_tokens: u64::try_from(cached_read).unwrap_or(0),
                cached_write_tokens: u64::try_from(cached_write).unwrap_or(0),
                output_tokens: u64::try_from(output).unwrap_or(0),
                thought_tokens: u64::try_from(thought).unwrap_or(0),
            },
            context,
            turns: u32::try_from(turns).unwrap_or(u32::MAX),
        })
    }

    /// Resolves the [`SessionTokenUsage`] for `thread_id`'s current (most recent non-closed, or
    /// latest) session. Returns `None` if no usage has been recorded for the active session.
    pub fn active_thread_session_token_usage(
        &self,
        thread_id: &str,
        active_session_id: Option<&str>,
    ) -> Result<Option<SessionTokenUsage>> {
        let session_id = if let Some(sid) = active_session_id.filter(|s| !s.trim().is_empty()) {
            sid.to_owned()
        } else {
            let latest: Option<String> = match self.conn.query_row(
                "SELECT session_id FROM token_usage \
                 WHERE thread_id = ?1 AND is_subagent = 0 \
                 ORDER BY created_at DESC, id DESC \
                 LIMIT 1",
                params![thread_id],
                |r| r.get(0),
            ) {
                Ok(s) => Some(s),
                Err(rusqlite::Error::QueryReturnedNoRows) => None,
                Err(err) => return Err(err.into()),
            };
            let Some(sid) = latest else {
                return Ok(None);
            };
            sid
        };
        let summary = self.session_token_usage(&session_id)?;
        Ok((!summary.is_empty() || summary.turns > 0).then_some(summary))
    }

    /// Streams persisted [`TokenUsageSample`] rows within `[from_ms, to_ms)` optionally filtered
    /// by `project_id`, ordered chronologically.
    pub fn for_each_token_usage(
        &self,
        from_ms: u64,
        to_ms: u64,
        project_id: Option<&str>,
        mut f: impl FnMut(TokenUsageSample) -> Result<()>,
    ) -> Result<()> {
        let mut q = self.conn.prepare(
            "SELECT \
                id, thread_id, session_id, message_id, project_id, card_id, bot_id,\
                runtime, model, turn_index, is_subagent, status,\
                uncached_input_tokens, cached_read_tokens, cached_write_tokens,\
                output_tokens, thought_tokens, context_used_tokens, context_window_tokens,\
                created_at \
             FROM token_usage \
             WHERE created_at >= ?1 AND created_at < ?2 \
               AND (?3 IS NULL OR project_id = ?3) \
             ORDER BY created_at ASC, id ASC",
        )?;
        let rows = q.query_map(
            params![from_ms as i64, to_ms as i64, project_id],
            decode_token_usage_row,
        )?;
        for row in rows {
            f(row?)?;
        }
        Ok(())
    }

    /// Returns the earliest persisted `created_at` timestamp (ms) in `token_usage`, optionally
    /// scoped to `project_id`.
    pub fn oldest_token_usage_ms(&self, project_id: Option<&str>) -> Result<Option<u64>> {
        let min_ts: Option<i64> = self.conn.query_row(
            "SELECT MIN(created_at) FROM token_usage WHERE (?1 IS NULL OR project_id = ?1)",
            params![project_id],
            |r| r.get(0),
        )?;
        Ok(min_ts.and_then(|v| u64::try_from(v).ok()))
    }

    /// Prunes `token_usage` rows older than `now_ms - max_age_ms`.
    pub fn prune_token_usage(&self, max_age_ms: u64, now_ms: u64) -> Result<usize> {
        let cutoff = now_ms.saturating_sub(max_age_ms);
        let deleted = self.conn.execute(
            "DELETE FROM token_usage WHERE created_at < ?1",
            params![cutoff as i64],
        )?;
        Ok(deleted)
    }

    /// Aggregates full-lifecycle `token_usage` across the given `card_ids` (bounded by caller).
    pub fn card_token_effort(
        &self,
        card_ids: &[String],
    ) -> Result<HashMap<String, CardTokenEffortRow>> {
        if card_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let ids_json = serde_json::to_string(card_ids)?;
        let mut q = self.conn.prepare(
            "SELECT \
                card_id, is_subagent, runtime, model,\
                COALESCE(SUM(uncached_input_tokens), 0),\
                COALESCE(SUM(cached_read_tokens), 0),\
                COALESCE(SUM(cached_write_tokens), 0),\
                COALESCE(SUM(output_tokens), 0),\
                COUNT(*) \
             FROM token_usage \
             WHERE card_id IN (SELECT value FROM json_each(?1)) \
             GROUP BY card_id, is_subagent, runtime, model",
        )?;
        struct Accum {
            total_tokens: u64,
            main_turns: u32,
            by_mr: HashMap<(String, String), u64>,
        }
        let mut map: HashMap<String, Accum> = HashMap::new();
        let rows = q.query_map(params![ids_json], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)? != 0,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, i64>(7)?,
                r.get::<_, i64>(8)?,
            ))
        })?;
        for row in rows {
            let (cid, is_sub, rt, model, unc, cr, cw, out, turns) = row?;
            let tokens = u64::try_from(unc)
                .unwrap_or(0)
                .saturating_add(u64::try_from(cr).unwrap_or(0))
                .saturating_add(u64::try_from(cw).unwrap_or(0))
                .saturating_add(u64::try_from(out).unwrap_or(0));
            let acc = map.entry(cid).or_insert_with(|| Accum {
                total_tokens: 0,
                main_turns: 0,
                by_mr: HashMap::new(),
            });
            acc.total_tokens = acc.total_tokens.saturating_add(tokens);
            if !is_sub {
                acc.main_turns = acc
                    .main_turns
                    .saturating_add(u32::try_from(turns).unwrap_or(0));
            }
            let rt_key = if rt.trim().is_empty() {
                "unknown".to_owned()
            } else {
                rt.trim().to_owned()
            };
            let model_key = if model.trim().is_empty() {
                rt_key.clone()
            } else {
                model.trim().to_owned()
            };
            *acc.by_mr.entry((model_key, rt_key)).or_default() += tokens;
        }
        let mut out = HashMap::with_capacity(map.len());
        for (cid, acc) in map {
            let primary = acc
                .by_mr
                .into_iter()
                .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
                .map(|(mr, _)| mr);
            out.insert(
                cid,
                CardTokenEffortRow {
                    total_tokens: acc.total_tokens,
                    main_turns: acc.main_turns,
                    primary_model: primary.as_ref().map(|(m, _)| m.clone()),
                    primary_runtime: primary.map(|(_, r)| r),
                },
            );
        }
        Ok(out)
    }

    /// Aggregates full-lifecycle `activity_segments` (`kind = 'agent'`) across `card_ids`.
    pub fn card_agent_effort(
        &self,
        card_ids: &[String],
    ) -> Result<HashMap<String, CardAgentEffortRow>> {
        if card_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let ids_json = serde_json::to_string(card_ids)?;
        let mut q = self.conn.prepare(
            "SELECT card_id, start_ms, end_ms, data \
             FROM activity_segments \
             WHERE kind = 'agent' AND card_id IN (SELECT value FROM json_each(?1))",
        )?;
        struct Accum {
            agent_ms: u64,
            by_mr: HashMap<(String, String), u64>,
        }
        let mut map: HashMap<String, Accum> = HashMap::new();
        let rows = q.query_map(params![ids_json], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?;
        for row in rows {
            let (cid, start_ms, end_ms, raw_data) = row?;
            let dur = u64::try_from(end_ms.saturating_sub(start_ms)).unwrap_or(0);
            if dur == 0 {
                continue;
            }
            let acc = map.entry(cid).or_insert_with(|| Accum {
                agent_ms: 0,
                by_mr: HashMap::new(),
            });
            acc.agent_ms = acc.agent_ms.saturating_add(dur);
            if let Ok(agent) = serde_json::from_str::<canban_types::AgentWorkData>(&raw_data) {
                let rt = if agent.provider.trim().is_empty() {
                    "unknown".to_owned()
                } else {
                    agent.provider.trim().to_owned()
                };
                let m = if agent.model.trim().is_empty() || agent.model == "unknown" {
                    rt.clone()
                } else {
                    agent.model.trim().to_owned()
                };
                *acc.by_mr.entry((m, rt)).or_default() += dur;
            }
        }
        let mut out = HashMap::with_capacity(map.len());
        for (cid, acc) in map {
            let primary = acc
                .by_mr
                .into_iter()
                .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
                .map(|(mr, _)| mr);
            out.insert(
                cid,
                CardAgentEffortRow {
                    agent_ms: acc.agent_ms,
                    primary_model: primary.as_ref().map(|(m, _)| m.clone()),
                    primary_runtime: primary.map(|(_, r)| r),
                },
            );
        }
        Ok(out)
    }
}

fn decode_token_usage_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TokenUsageSample> {
    let ctx_used: Option<i64> = row.get(17)?;
    let ctx_win: Option<i64> = row.get(18)?;
    let context = if ctx_used.is_some() || ctx_win.is_some() {
        let ctx = ContextUsage {
            used_tokens: ctx_used.and_then(|v| u64::try_from(v).ok()).unwrap_or(0),
            window_tokens: ctx_win
                .and_then(|v| u64::try_from(v).ok())
                .filter(|&w| w > 0),
        };
        (!ctx.is_empty()).then_some(ctx)
    } else {
        None
    };

    Ok(TokenUsageSample {
        id: Some(row.get(0)?),
        thread_id: row.get(1)?,
        session_id: row.get(2)?,
        message_id: row.get(3)?,
        project_id: row.get(4)?,
        card_id: row.get(5)?,
        bot_id: row.get(6)?,
        runtime: row.get(7)?,
        model: row.get(8)?,
        turn_index: u32::try_from(row.get::<_, i64>(9)?).unwrap_or(0),
        is_subagent: row.get::<_, i64>(10)? != 0,
        status: row.get(11)?,
        usage: TokenUsage {
            uncached_input_tokens: u64::try_from(row.get::<_, i64>(12)?).unwrap_or(0),
            cached_read_tokens: u64::try_from(row.get::<_, i64>(13)?).unwrap_or(0),
            cached_write_tokens: u64::try_from(row.get::<_, i64>(14)?).unwrap_or(0),
            output_tokens: u64::try_from(row.get::<_, i64>(15)?).unwrap_or(0),
            thought_tokens: u64::try_from(row.get::<_, i64>(16)?).unwrap_or(0),
        },
        context,
        created_at: u64::try_from(row.get::<_, i64>(19)?).unwrap_or(0),
    })
}
