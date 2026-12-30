//! SQLite CRUD, pagination, thread orchestration badges, and crash recovery for
//! `agent_runs`, `agent_run_items`, `swarm_groups`, and `swarm_board_messages`.

use crate::Db;
use anyhow::{Result, bail};
use canban_types::{
    AgentRunItemRecord, AgentRunOrigin, AgentRunRecord, AgentRunStatus, ChatContentPart,
    MAX_AGENT_RUN_DEPTH, MAX_INLINE_SUBAGENT_STEPS, SubagentStep, SubagentVisibilityTier,
    SwarmBoardMessageRecord, SwarmGroupRecord, SwarmPlanStep, SwarmStatus,
    ThreadOrchestrationBadge, truncate_bounded_chars,
};
use rusqlite::{OptionalExtension, Row, params};
use serde_json::Value;

const AGENT_RUN_COLS: &str = "\
    id, thread_id, message_id, acp_session_id, parent_run_id, swarm_id, \
    provider_run_key, provider_session_id, origin, role, roster_name, model, \
    status, task, latest_activity, summary, error, target_thread_id, \
    workspace_path, workspace_mode, \
    depth, generation, provisional, step_count, has_transcript, \
    pending_action_id, visibility_tier, started_at, finished_at, updated_at";

const AGENT_RUN_ITEM_COLS: &str = "\
    run_id, sequence, provider_item_id, kind, role, name, status, text, detail, \
    payload_json, created_at";

const SWARM_GROUP_COLS: &str = "\
    id, thread_id, message_id, provider_swarm_ref, title, status, plan_json, \
    board_head_seq, started_at, finished_at, updated_at";

const SWARM_BOARD_COLS: &str = "\
    swarm_id, seq, sender, kind, mentions_json, text, created_at";

fn agent_run_from_row(row: &Row<'_>) -> rusqlite::Result<AgentRunRecord> {
    let origin_raw: String = row.get(8)?;
    let status_raw: String = row.get(12)?;
    let depth_raw: i64 = row.get(20)?;
    let generation_raw: i64 = row.get(21)?;
    let provisional_raw: i64 = row.get(22)?;
    let step_count_raw: i64 = row.get(23)?;
    let has_transcript_raw: i64 = row.get(24)?;
    let vis_raw: String = row.get(26)?;
    let started_raw: i64 = row.get(27)?;
    let finished_raw: Option<i64> = row.get(28)?;
    let updated_raw: i64 = row.get(29)?;

    Ok(AgentRunRecord {
        id: row.get(0)?,
        thread_id: row.get(1)?,
        message_id: row.get(2)?,
        acp_session_id: row.get(3)?,
        parent_run_id: row.get(4)?,
        swarm_id: row.get(5)?,
        provider_run_key: row.get(6)?,
        provider_session_id: row.get(7)?,
        origin: AgentRunOrigin::from_str_lossy(&origin_raw),
        role: row.get(9)?,
        roster_name: row.get(10)?,
        model: row.get(11)?,
        status: AgentRunStatus::from_str_lossy(&status_raw),
        task: row.get(13)?,
        latest_activity: row.get(14)?,
        summary: row.get(15)?,
        error: row.get(16)?,
        target_thread_id: row.get(17)?,
        workspace_path: row.get(18)?,
        workspace_mode: row.get(19)?,
        depth: depth_raw.clamp(0, u8::MAX as i64) as u8,
        generation: generation_raw.max(1) as u64,
        provisional: provisional_raw != 0,
        step_count: step_count_raw.max(0) as u32,
        has_transcript: has_transcript_raw != 0,
        pending_action_id: row.get(25)?,
        visibility_tier: SubagentVisibilityTier::from_str_lossy(&vis_raw),
        started_at: started_raw.max(0) as u64,
        finished_at: finished_raw.map(|v| v.max(0) as u64),
        updated_at: updated_raw.max(0) as u64,
    })
}

fn agent_run_item_from_row(row: &Row<'_>) -> rusqlite::Result<AgentRunItemRecord> {
    let seq_raw: i64 = row.get(1)?;
    let payload_raw: String = row.get(9)?;
    let created_raw: i64 = row.get(10)?;
    let payload: Value = serde_json::from_str(&payload_raw).unwrap_or(Value::Null);
    Ok(AgentRunItemRecord {
        run_id: row.get(0)?,
        sequence: seq_raw.max(0) as u64,
        provider_item_id: row.get(2)?,
        kind: row.get(3)?,
        role: row.get(4)?,
        name: row.get(5)?,
        status: row.get(6)?,
        text: row.get(7)?,
        detail: row.get(8)?,
        payload,
        created_at: created_raw.max(0) as u64,
    })
}

fn swarm_group_from_row(row: &Row<'_>) -> rusqlite::Result<SwarmGroupRecord> {
    let status_raw: String = row.get(5)?;
    let plan_raw: String = row.get(6)?;
    let board_head_raw: i64 = row.get(7)?;
    let started_raw: i64 = row.get(8)?;
    let finished_raw: Option<i64> = row.get(9)?;
    let updated_raw: i64 = row.get(10)?;
    let plan_steps: Vec<SwarmPlanStep> = serde_json::from_str(&plan_raw).unwrap_or_default();

    Ok(SwarmGroupRecord {
        id: row.get(0)?,
        thread_id: row.get(1)?,
        message_id: row.get(2)?,
        provider_swarm_ref: row.get(3)?,
        title: row.get(4)?,
        status: SwarmStatus::from_str_lossy(&status_raw),
        plan_steps,
        board_head_seq: board_head_raw.max(0) as u64,
        started_at: started_raw.max(0) as u64,
        finished_at: finished_raw.map(|v| v.max(0) as u64),
        updated_at: updated_raw.max(0) as u64,
    })
}

fn swarm_board_message_from_row(row: &Row<'_>) -> rusqlite::Result<SwarmBoardMessageRecord> {
    let seq_raw: i64 = row.get(1)?;
    let mentions_raw: String = row.get(4)?;
    let created_raw: i64 = row.get(6)?;
    let mentions: Vec<String> = serde_json::from_str(&mentions_raw).unwrap_or_default();

    Ok(SwarmBoardMessageRecord {
        swarm_id: row.get(0)?,
        seq: seq_raw.max(0) as u64,
        sender: row.get(2)?,
        kind: row.get(3)?,
        mentions,
        text: row.get(5)?,
        created_at: created_raw.max(0) as u64,
    })
}

impl Db<'_> {
    /// Walks the ancestor chain of `candidate_parent_id` and returns `Some(chain_depth)`
    /// (where root = 1) if attaching `run_id` under `candidate_parent_id` is acyclic and keeps
    /// the child within `MAX_AGENT_RUN_DEPTH`, or `None` if it would introduce a cycle or exceed
    /// `MAX_AGENT_RUN_DEPTH`.
    pub fn validated_parent_chain_depth(
        &self,
        run_id: &str,
        candidate_parent_id: &str,
    ) -> Result<Option<u8>> {
        let mut cursor = Some(candidate_parent_id.to_owned());
        let mut depth: usize = 0;
        while let Some(curr) = cursor {
            if curr == run_id {
                return Ok(None);
            }
            depth += 1;
            if depth >= MAX_AGENT_RUN_DEPTH as usize {
                // Child would be at depth > MAX_AGENT_RUN_DEPTH (or cycle).
                return Ok(None);
            }
            cursor = self
                .conn
                .query_row(
                    "SELECT parent_run_id FROM agent_runs WHERE id = ?1",
                    [&curr],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten();
        }
        Ok(Some(depth as u8))
    }

    /// Upserts an [`AgentRunRecord`], enforcing DAG acyclicity, strict ancestor chain depth
    /// (`<= 8`), terminal status immutability within the same `generation`, and monotonic
    /// lifecycle timestamps (`finished_at >= started_at`).
    pub fn save_agent_run(&self, run: &AgentRunRecord) -> Result<()> {
        let effective_depth = if let Some(parent_id) = run.parent_run_id.as_deref() {
            let Some(parent_chain_depth) = self.validated_parent_chain_depth(&run.id, parent_id)?
            else {
                bail!(
                    "AgentRun '{}' parent '{}' violates DAG acyclicity or MAX_AGENT_RUN_DEPTH ({})",
                    run.id,
                    parent_id,
                    MAX_AGENT_RUN_DEPTH
                );
            };
            parent_chain_depth.saturating_add(1)
        } else {
            run.depth.clamp(1, MAX_AGENT_RUN_DEPTH)
        };

        let generation = run.generation.max(1);
        if let Some((existing_status_raw, existing_gen)) = self
            .conn
            .query_row(
                "SELECT status, generation FROM agent_runs WHERE id = ?1",
                [&run.id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()?
        {
            let existing_status = AgentRunStatus::from_str_lossy(&existing_status_raw);
            let existing_gen = existing_gen.max(1) as u64;
            if existing_status.is_terminal()
                && generation <= existing_gen
                && run.status != existing_status
            {
                bail!(
                    "cannot transition terminal AgentRun '{}' ({}) to '{}' within generation {} (existing {})",
                    run.id,
                    existing_status.as_str(),
                    run.status.as_str(),
                    generation,
                    existing_gen
                );
            }
        }

        let depth = effective_depth.clamp(1, MAX_AGENT_RUN_DEPTH);
        let finished_at = run.finished_at.map(|fin| fin.max(run.started_at));

        self.conn.execute(
            "INSERT INTO agent_runs (
                id, thread_id, message_id, acp_session_id, parent_run_id, swarm_id,
                provider_run_key, provider_session_id, origin, role, roster_name, model,
                status, task, latest_activity, summary, error, target_thread_id,
                workspace_path, workspace_mode,
                depth, generation, provisional, step_count, has_transcript,
                pending_action_id, visibility_tier, started_at, finished_at, updated_at
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6,
                ?7, ?8, ?9, ?10, ?11, ?12,
                ?13, ?14, ?15, ?16, ?17, ?18,
                ?19, ?20,
                ?21, ?22, ?23, ?24, ?25,
                ?26, ?27, ?28, ?29, ?30
             )
             ON CONFLICT(id) DO UPDATE SET
                message_id = excluded.message_id,
                acp_session_id = excluded.acp_session_id,
                parent_run_id = excluded.parent_run_id,
                swarm_id = excluded.swarm_id,
                provider_run_key = excluded.provider_run_key,
                provider_session_id = excluded.provider_session_id,
                origin = excluded.origin,
                role = excluded.role,
                roster_name = excluded.roster_name,
                model = excluded.model,
                status = excluded.status,
                task = excluded.task,
                latest_activity = excluded.latest_activity,
                summary = excluded.summary,
                error = excluded.error,
                target_thread_id = excluded.target_thread_id,
                workspace_path = excluded.workspace_path,
                workspace_mode = excluded.workspace_mode,
                depth = excluded.depth,
                generation = excluded.generation,
                provisional = excluded.provisional,
                step_count = excluded.step_count,
                has_transcript = excluded.has_transcript,
                pending_action_id = excluded.pending_action_id,
                visibility_tier = excluded.visibility_tier,
                started_at = excluded.started_at,
                finished_at = excluded.finished_at,
                updated_at = excluded.updated_at",
            params![
                run.id,
                run.thread_id,
                run.message_id,
                run.acp_session_id,
                run.parent_run_id,
                run.swarm_id,
                run.provider_run_key,
                run.provider_session_id,
                run.origin.as_str(),
                run.role,
                run.roster_name,
                run.model,
                run.status.as_str(),
                run.task,
                run.latest_activity,
                run.summary,
                run.error,
                run.target_thread_id,
                run.workspace_path,
                run.workspace_mode,
                depth as i64,
                generation as i64,
                i64::from(run.provisional),
                run.step_count as i64,
                i64::from(run.has_transcript),
                run.pending_action_id,
                run.visibility_tier.as_str(),
                run.started_at as i64,
                finished_at.map(|v| v as i64),
                run.updated_at as i64,
            ],
        )?;
        Ok(())
    }

    fn query_optional_agent_run(
        &self,
        where_clause: &str,
        params: impl rusqlite::Params,
    ) -> Result<Option<AgentRunRecord>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {AGENT_RUN_COLS} FROM agent_runs WHERE {where_clause}"),
                params,
                agent_run_from_row,
            )
            .optional()?)
    }

    pub fn get_agent_run(&self, id: &str) -> Result<Option<AgentRunRecord>> {
        self.query_optional_agent_run("id = ?1", [id])
    }

    pub fn get_agent_run_by_message_key(
        &self,
        message_id: &str,
        provider_run_key: &str,
    ) -> Result<Option<AgentRunRecord>> {
        self.query_optional_agent_run(
            "message_id = ?1 AND provider_run_key = ?2",
            params![message_id, provider_run_key],
        )
    }

    pub fn find_agent_run_by_correlation(
        &self,
        thread_id: &str,
        message_id: Option<&str>,
        correlation: &str,
    ) -> Result<Option<AgentRunRecord>> {
        if let Some(msg_id) = message_id {
            return self.query_optional_agent_run(
                "thread_id = ?1 AND message_id = ?2 \
                 AND (id = ?3 OR provider_run_key = ?3 OR provider_session_id = ?3) \
                 ORDER BY updated_at DESC, id ASC LIMIT 1",
                params![thread_id, msg_id, correlation],
            );
        }
        self.query_optional_agent_run(
            "thread_id = ?1 \
             AND (id = ?2 OR provider_run_key = ?2 OR provider_session_id = ?2) \
             ORDER BY updated_at DESC, id ASC LIMIT 1",
            params![thread_id, correlation],
        )
    }

    /// Finds the canonical [`AgentRunRecord`] on `thread_id` matching an explicit
    /// `provider_session_id` (e.g. Claude `agent_id` / `resume` or OpenCode `sessionID`).
    pub fn find_agent_run_by_provider_session(
        &self,
        thread_id: &str,
        provider_session_id: &str,
    ) -> Result<Option<AgentRunRecord>> {
        self.query_optional_agent_run(
            "thread_id = ?1 AND provider_session_id = ?2 \
             ORDER BY updated_at DESC, id ASC LIMIT 1",
            params![thread_id, provider_session_id],
        )
    }

    pub fn find_agent_run_by_pending_action(
        &self,
        action_id: &str,
    ) -> Result<Option<AgentRunRecord>> {
        self.query_optional_agent_run(
            "pending_action_id = ?1 \
             ORDER BY updated_at DESC, id ASC LIMIT 1",
            [action_id],
        )
    }

    pub fn list_agent_runs(
        &self,
        thread_id: &str,
        message_id: Option<&str>,
        swarm_id: Option<&str>,
        include_nested: bool,
    ) -> Result<Vec<AgentRunRecord>> {
        let mut sql = format!("SELECT {AGENT_RUN_COLS} FROM agent_runs WHERE thread_id = ?1");
        let mut values: Vec<rusqlite::types::Value> =
            vec![rusqlite::types::Value::Text(thread_id.to_owned())];
        if let Some(msg_id) = message_id {
            values.push(rusqlite::types::Value::Text(msg_id.to_owned()));
            sql.push_str(&format!(" AND message_id = ?{}", values.len()));
        }
        if let Some(sid) = swarm_id {
            values.push(rusqlite::types::Value::Text(sid.to_owned()));
            sql.push_str(&format!(" AND swarm_id = ?{}", values.len()));
        }
        if !include_nested {
            sql.push_str(" AND depth <= 1");
        }
        sql.push_str(" ORDER BY started_at ASC, id ASC LIMIT 500");

        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(values), agent_run_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn count_nested_agent_runs(&self, parent_run_id: &str) -> Result<u16> {
        let count: i64 = self.conn.query_row(
            "WITH RECURSIVE descendants(id, depth) AS (
                SELECT id, 1 FROM agent_runs WHERE parent_run_id = ?1
                UNION ALL
                SELECT a.id, d.depth + 1
                FROM agent_runs a
                JOIN descendants d ON a.parent_run_id = d.id
                WHERE d.depth < 8
             )
             SELECT COUNT(*) FROM descendants",
            [parent_run_id],
            |r| r.get(0),
        )?;
        Ok(count.clamp(0, u16::MAX as i64) as u16)
    }

    /// Returns the `pending_action_id` of any descendant run currently in `waiting_permission`
    /// under `parent_run_id` so flat depth-1 inline cards surface nested child approval waits.
    pub fn find_descendant_pending_permission(
        &self,
        parent_run_id: &str,
    ) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "WITH RECURSIVE descendants(id, depth) AS (
                    SELECT id, 1 FROM agent_runs WHERE parent_run_id = ?1
                    UNION ALL
                    SELECT a.id, d.depth + 1
                    FROM agent_runs a
                    JOIN descendants d ON a.parent_run_id = d.id
                    WHERE d.depth < 8
                 )
                 SELECT a.pending_action_id
                 FROM agent_runs a
                 JOIN descendants d ON a.id = d.id
                 WHERE a.status = 'waiting_permission' AND a.pending_action_id IS NOT NULL
                 ORDER BY a.updated_at DESC, a.id ASC
                 LIMIT 1",
                [parent_run_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?)
    }

    /// Recomputes `depth` for direct and transitive descendants of `root_id`, clamping within
    /// `1..=MAX_AGENT_RUN_DEPTH` and detaching any child that would exceed `MAX_AGENT_RUN_DEPTH`.
    /// Returns the IDs of any descendants detached to `depth = 1` so callers can project them.
    pub fn refresh_descendant_depths(&self, root_id: &str, root_depth: u8) -> Result<Vec<String>> {
        let mut queue: std::collections::VecDeque<(String, u8)> = std::collections::VecDeque::new();
        queue.push_back((root_id.to_owned(), root_depth.clamp(1, MAX_AGENT_RUN_DEPTH)));
        let mut visited: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        visited.insert(root_id.to_owned());
        let mut detached_roots = Vec::new();

        while let Some((pid, pdepth)) = queue.pop_front() {
            let mut stmt = self
                .conn
                .prepare("SELECT id FROM agent_runs WHERE parent_run_id = ?1 ORDER BY id ASC")?;
            let child_ids: Vec<String> = stmt
                .query_map([&pid], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for cid in child_ids {
                if !visited.insert(cid.clone()) {
                    continue;
                }
                if pdepth >= MAX_AGENT_RUN_DEPTH {
                    self.conn.execute(
                        "UPDATE agent_runs SET parent_run_id = NULL, depth = 1 WHERE id = ?1",
                        [&cid],
                    )?;
                    detached_roots.push(cid.clone());
                    queue.push_back((cid, 1));
                } else {
                    let next_depth = pdepth.saturating_add(1);
                    self.conn.execute(
                        "UPDATE agent_runs SET depth = ?2 WHERE id = ?1",
                        params![cid, next_depth as i64],
                    )?;
                    queue.push_back((cid, next_depth));
                }
            }
        }
        Ok(detached_roots)
    }

    /// Merges any early items, pending permission, and child references from a provisional
    /// `AgentRun` into an existing canonical `AgentRun` (e.g. orphan-child-first on a resumed
    /// `agent_id`), validating DAG acyclicity and `MAX_AGENT_RUN_DEPTH = 8` for every reparented
    /// child, refreshing descendant depths, and deleting the provisional row.
    ///
    /// Returns `(preserved_pending_action_id, detached_depth1_child_ids)`.
    pub fn merge_provisional_run_into_canonical(
        &self,
        provisional_id: &str,
        canonical_id: &str,
    ) -> Result<(Option<String>, Vec<String>)> {
        if provisional_id == canonical_id {
            return Ok((None, Vec::new()));
        }
        let prov_pending = self
            .get_agent_run(provisional_id)?
            .and_then(|r| r.pending_action_id);
        let canonical_depth = self
            .get_agent_run(canonical_id)?
            .map(|r| r.depth.clamp(1, MAX_AGENT_RUN_DEPTH))
            .unwrap_or(1);

        let mut stmt = self.conn.prepare(&format!(
            "SELECT {AGENT_RUN_ITEM_COLS} FROM agent_run_items \
             WHERE run_id = ?1 ORDER BY sequence ASC"
        ))?;
        let items: Vec<AgentRunItemRecord> = stmt
            .query_map([provisional_id], agent_run_item_from_row)?
            .collect::<rusqlite::Result<_>>()?;
        drop(stmt);

        for mut item in items {
            item.run_id = canonical_id.to_owned();
            item.sequence = 0;
            let _ = self.upsert_agent_run_item(&item)?;
        }

        // Validate DAG acyclicity & depth bound per child before reparenting.
        let mut child_stmt = self
            .conn
            .prepare("SELECT id FROM agent_runs WHERE parent_run_id = ?1 ORDER BY id ASC")?;
        let child_ids: Vec<String> = child_stmt
            .query_map([provisional_id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        drop(child_stmt);

        let mut detached_roots = Vec::new();
        for cid in child_ids {
            if cid == canonical_id {
                self.conn.execute(
                    "UPDATE agent_runs SET parent_run_id = NULL, depth = 1 WHERE id = ?1",
                    [&cid],
                )?;
                continue;
            }
            if let Some(chain_depth) = self.validated_parent_chain_depth(&cid, canonical_id)? {
                let next_depth = chain_depth.saturating_add(1);
                self.conn.execute(
                    "UPDATE agent_runs SET parent_run_id = ?1, depth = ?2 WHERE id = ?3",
                    params![canonical_id, next_depth as i64, cid],
                )?;
            } else {
                self.conn.execute(
                    "UPDATE agent_runs SET parent_run_id = NULL, depth = 1 WHERE id = ?1",
                    [&cid],
                )?;
                detached_roots.push(cid);
            }
        }

        self.conn
            .execute("DELETE FROM agent_runs WHERE id = ?1", [provisional_id])?;

        detached_roots.extend(self.refresh_descendant_depths(canonical_id, canonical_depth)?);
        Ok((prov_pending, detached_roots))
    }

    // --- AgentRunItems ---

    /// Inserts or updates a step/transcript item for `item.run_id`.
    /// Deduplicates by `(run_id, provider_item_id)` when `provider_item_id` is `Some`,
    /// and never regresses a terminal step status (`completed`/`failed`/`cancelled`) back
    /// to a non-terminal status (`running`/`pending`) on out-of-order replay.
    pub fn upsert_agent_run_item(&self, item: &AgentRunItemRecord) -> Result<AgentRunItemRecord> {
        let payload_json = serde_json::to_string(&item.payload)?;
        if let Some(ref pid) = item.provider_item_id
            && let Some((existing_seq, existing_status)) = self
                .conn
                .query_row(
                    "SELECT sequence, status FROM agent_run_items \
                     WHERE run_id = ?1 AND provider_item_id = ?2",
                    params![item.run_id, pid],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?)),
                )
                .optional()?
        {
            let existing_terminal = existing_status
                .as_deref()
                .is_some_and(|s| AgentRunStatus::from_str_lossy(s).is_terminal());
            let incoming_terminal = item
                .status
                .as_deref()
                .is_some_and(|s| AgentRunStatus::from_str_lossy(s).is_terminal());
            let effective_status = if existing_terminal && !incoming_terminal {
                existing_status.clone()
            } else {
                item.status.clone()
            };
            self.conn.execute(
                "UPDATE agent_run_items SET
                    kind = ?3,
                    role = COALESCE(?4, role),
                    name = COALESCE(?5, name),
                    status = COALESCE(?6, status),
                    text = COALESCE(?7, text),
                    detail = COALESCE(?8, detail),
                    payload_json = ?9
                 WHERE run_id = ?1 AND sequence = ?2",
                params![
                    item.run_id,
                    existing_seq,
                    item.kind,
                    item.role,
                    item.name,
                    effective_status,
                    item.text,
                    item.detail,
                    payload_json,
                ],
            )?;
            return Ok(self.conn.query_row(
                &format!(
                    "SELECT {AGENT_RUN_ITEM_COLS} FROM agent_run_items \
                     WHERE run_id = ?1 AND sequence = ?2"
                ),
                params![item.run_id, existing_seq],
                agent_run_item_from_row,
            )?);
        }

        let next_seq: i64 = if item.sequence > 0 {
            item.sequence as i64
        } else {
            self.conn.query_row(
                "SELECT COALESCE(MAX(sequence), 0) + 1 FROM agent_run_items WHERE run_id = ?1",
                [&item.run_id],
                |r| r.get(0),
            )?
        };

        self.conn.execute(
            "INSERT INTO agent_run_items (
                run_id, sequence, provider_item_id, kind, role, name, status, text, detail,
                payload_json, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(run_id, sequence) DO UPDATE SET
                provider_item_id = COALESCE(excluded.provider_item_id, agent_run_items.provider_item_id),
                kind = excluded.kind,
                role = COALESCE(excluded.role, agent_run_items.role),
                name = COALESCE(excluded.name, agent_run_items.name),
                status = COALESCE(excluded.status, agent_run_items.status),
                text = COALESCE(excluded.text, agent_run_items.text),
                detail = COALESCE(excluded.detail, agent_run_items.detail),
                payload_json = excluded.payload_json",
            params![
                item.run_id,
                next_seq,
                item.provider_item_id,
                item.kind,
                item.role,
                item.name,
                item.status,
                item.text,
                item.detail,
                payload_json,
                item.created_at as i64,
            ],
        )?;

        Ok(self.conn.query_row(
            &format!(
                "SELECT {AGENT_RUN_ITEM_COLS} FROM agent_run_items \
                 WHERE run_id = ?1 AND sequence = ?2"
            ),
            params![item.run_id, next_seq],
            agent_run_item_from_row,
        )?)
    }

    pub fn count_agent_run_items(&self, run_id: &str) -> Result<u32> {
        let c: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM agent_run_items WHERE run_id = ?1",
            [run_id],
            |r| r.get(0),
        )?;
        Ok(c.clamp(0, u32::MAX as i64) as u32)
    }

    pub fn latest_agent_run_steps(
        &self,
        run_id: &str,
        max_inline: usize,
    ) -> Result<Vec<SubagentStep>> {
        let cap = max_inline.clamp(1, MAX_INLINE_SUBAGENT_STEPS) as i64;
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {AGENT_RUN_ITEM_COLS} FROM agent_run_items \
             WHERE run_id = ?1 \
             ORDER BY sequence DESC LIMIT ?2"
        ))?;
        let rows = stmt.query_map(params![run_id, cap], agent_run_item_from_row)?;
        let mut items: Vec<AgentRunItemRecord> = rows.collect::<rusqlite::Result<_>>()?;
        items.reverse();
        Ok(items
            .into_iter()
            .map(|it| SubagentStep {
                id: it
                    .provider_item_id
                    .unwrap_or_else(|| format!("step-{}", it.sequence)),
                name: it.name.unwrap_or(it.kind),
                status: it.status.unwrap_or_else(|| "completed".to_owned()),
                detail: it
                    .detail
                    .or(it.text)
                    .map(|s| truncate_bounded_chars(&s, 256))
                    .filter(|s| !s.is_empty()),
            })
            .collect())
    }

    pub fn list_agent_run_items_page(
        &self,
        run_id: &str,
        before_sequence: Option<u64>,
        after_sequence: Option<u64>,
        limit: usize,
    ) -> Result<(Vec<AgentRunItemRecord>, bool)> {
        let capped = limit.clamp(1, 200);
        let fetch_limit = (capped + 1) as i64;

        if let Some(after) = after_sequence {
            let mut stmt = self.conn.prepare(&format!(
                "SELECT {AGENT_RUN_ITEM_COLS} FROM agent_run_items \
                 WHERE run_id = ?1 AND sequence > ?2 \
                 ORDER BY sequence ASC LIMIT ?3"
            ))?;
            let rows = stmt.query_map(
                params![run_id, after as i64, fetch_limit],
                agent_run_item_from_row,
            )?;
            let mut list: Vec<AgentRunItemRecord> = rows.collect::<rusqlite::Result<_>>()?;
            let has_more = list.len() > capped;
            if has_more {
                list.truncate(capped);
            }
            return Ok((list, has_more));
        }

        if let Some(before) = before_sequence {
            let mut stmt = self.conn.prepare(&format!(
                "SELECT {AGENT_RUN_ITEM_COLS} FROM agent_run_items \
                 WHERE run_id = ?1 AND sequence < ?2 \
                 ORDER BY sequence DESC LIMIT ?3"
            ))?;
            let rows = stmt.query_map(
                params![run_id, before as i64, fetch_limit],
                agent_run_item_from_row,
            )?;
            let mut list: Vec<AgentRunItemRecord> = rows.collect::<rusqlite::Result<_>>()?;
            let has_more = list.len() > capped;
            if has_more {
                list.truncate(capped);
            }
            list.reverse();
            return Ok((list, has_more));
        }

        let mut stmt = self.conn.prepare(&format!(
            "SELECT {AGENT_RUN_ITEM_COLS} FROM agent_run_items \
             WHERE run_id = ?1 \
             ORDER BY sequence DESC LIMIT ?2"
        ))?;
        let rows = stmt.query_map(params![run_id, fetch_limit], agent_run_item_from_row)?;
        let mut list: Vec<AgentRunItemRecord> = rows.collect::<rusqlite::Result<_>>()?;
        let has_more = list.len() > capped;
        if has_more {
            list.truncate(capped);
        }
        list.reverse();
        Ok((list, has_more))
    }

    // --- SwarmGroups ---

    pub fn save_swarm_group(&self, swarm: &SwarmGroupRecord) -> Result<()> {
        let plan_json = serde_json::to_string(&swarm.plan_steps)?;
        let finished_at = swarm.finished_at.map(|fin| fin.max(swarm.started_at));
        self.conn.execute(
            "INSERT INTO swarm_groups (
                id, thread_id, message_id, provider_swarm_ref, title, status, plan_json,
                board_head_seq, started_at, finished_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(id) DO UPDATE SET
                title = excluded.title,
                status = excluded.status,
                plan_json = excluded.plan_json,
                board_head_seq = MAX(swarm_groups.board_head_seq, excluded.board_head_seq),
                started_at = excluded.started_at,
                finished_at = excluded.finished_at,
                updated_at = excluded.updated_at",
            params![
                swarm.id,
                swarm.thread_id,
                swarm.message_id,
                swarm.provider_swarm_ref,
                swarm.title,
                swarm.status.as_str(),
                plan_json,
                swarm.board_head_seq as i64,
                swarm.started_at as i64,
                finished_at.map(|v| v as i64),
                swarm.updated_at as i64,
            ],
        )?;
        Ok(())
    }

    pub fn get_swarm_group(&self, id: &str) -> Result<Option<SwarmGroupRecord>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {SWARM_GROUP_COLS} FROM swarm_groups WHERE id = ?1"),
                [id],
                swarm_group_from_row,
            )
            .optional()?)
    }

    pub fn get_swarm_group_by_ref(
        &self,
        thread_id: &str,
        provider_swarm_ref: &str,
    ) -> Result<Option<SwarmGroupRecord>> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {SWARM_GROUP_COLS} FROM swarm_groups \
                     WHERE thread_id = ?1 AND provider_swarm_ref = ?2"
                ),
                params![thread_id, provider_swarm_ref],
                swarm_group_from_row,
            )
            .optional()?)
    }

    pub fn list_swarm_groups_for_thread(&self, thread_id: &str) -> Result<Vec<SwarmGroupRecord>> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {SWARM_GROUP_COLS} FROM swarm_groups \
             WHERE thread_id = ?1 ORDER BY started_at ASC, id ASC"
        ))?;
        let rows = stmt.query_map([thread_id], swarm_group_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn list_swarm_groups(
        &self,
        include_completed: bool,
        limit: usize,
    ) -> Result<Vec<SwarmGroupRecord>> {
        let capped = limit.clamp(1, 100) as i64;
        let sql = if include_completed {
            format!(
                "SELECT {SWARM_GROUP_COLS} FROM swarm_groups \
                 ORDER BY CASE WHEN status IN ('active', 'waiting') THEN 0 ELSE 1 END ASC, \
                          updated_at DESC, id ASC \
                 LIMIT ?1"
            )
        } else {
            format!(
                "SELECT {SWARM_GROUP_COLS} FROM swarm_groups \
                 WHERE status IN ('active', 'waiting') \
                 ORDER BY updated_at DESC, id ASC \
                 LIMIT ?1"
            )
        };
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([capped], swarm_group_from_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    // --- SwarmBoardMessages ---

    /// Idempotently inserts a board message keyed by `(swarm_id, seq)` and advances
    /// `swarm_groups.board_head_seq`. Returns `true` when a new message row was inserted.
    pub fn upsert_swarm_board_message(&self, msg: &SwarmBoardMessageRecord) -> Result<bool> {
        let mentions_json = serde_json::to_string(&msg.mentions)?;
        let kind = if msg.kind.trim().is_empty() {
            "post"
        } else {
            msg.kind.trim()
        };
        let inserted = self.conn.execute(
            "INSERT OR IGNORE INTO swarm_board_messages (
                swarm_id, seq, sender, kind, mentions_json, text, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                msg.swarm_id,
                msg.seq as i64,
                msg.sender,
                kind,
                mentions_json,
                msg.text,
                msg.created_at as i64,
            ],
        )?;
        self.conn.execute(
            "UPDATE swarm_groups
             SET board_head_seq = MAX(board_head_seq, ?2),
                 updated_at = MAX(updated_at, ?3)
             WHERE id = ?1",
            params![msg.swarm_id, msg.seq as i64, msg.created_at as i64],
        )?;
        Ok(inserted > 0)
    }

    pub fn count_swarm_board_messages(&self, swarm_id: &str) -> Result<u32> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM swarm_board_messages WHERE swarm_id = ?1",
            [swarm_id],
            |r| r.get(0),
        )?;
        Ok(count.clamp(0, u32::MAX as i64) as u32)
    }

    pub fn latest_swarm_board_message(
        &self,
        swarm_id: &str,
    ) -> Result<Option<SwarmBoardMessageRecord>> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {SWARM_BOARD_COLS} FROM swarm_board_messages \
                     WHERE swarm_id = ?1 ORDER BY seq DESC LIMIT 1"
                ),
                [swarm_id],
                swarm_board_message_from_row,
            )
            .optional()?)
    }

    pub fn list_swarm_board_messages_page(
        &self,
        swarm_id: &str,
        before_seq: Option<u64>,
        after_seq: Option<u64>,
        limit: usize,
    ) -> Result<(Vec<SwarmBoardMessageRecord>, u64, bool)> {
        let capped = limit.clamp(1, 200);
        let fetch_limit = (capped + 1) as i64;
        let head_seq: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM swarm_board_messages WHERE swarm_id = ?1",
            [swarm_id],
            |r| r.get(0),
        )?;
        let head_seq = head_seq.max(0) as u64;

        if let Some(after) = after_seq {
            let mut stmt = self.conn.prepare(&format!(
                "SELECT {SWARM_BOARD_COLS} FROM swarm_board_messages \
                 WHERE swarm_id = ?1 AND seq > ?2 \
                 ORDER BY seq ASC LIMIT ?3"
            ))?;
            let rows = stmt.query_map(
                params![swarm_id, after as i64, fetch_limit],
                swarm_board_message_from_row,
            )?;
            let mut list: Vec<SwarmBoardMessageRecord> = rows.collect::<rusqlite::Result<_>>()?;
            let has_more = list.len() > capped;
            if has_more {
                list.truncate(capped);
            }
            return Ok((list, head_seq, has_more));
        }

        if let Some(before) = before_seq {
            let mut stmt = self.conn.prepare(&format!(
                "SELECT {SWARM_BOARD_COLS} FROM swarm_board_messages \
                 WHERE swarm_id = ?1 AND seq < ?2 \
                 ORDER BY seq DESC LIMIT ?3"
            ))?;
            let rows = stmt.query_map(
                params![swarm_id, before as i64, fetch_limit],
                swarm_board_message_from_row,
            )?;
            let mut list: Vec<SwarmBoardMessageRecord> = rows.collect::<rusqlite::Result<_>>()?;
            let has_more = list.len() > capped;
            if has_more {
                list.truncate(capped);
            }
            list.reverse();
            return Ok((list, head_seq, has_more));
        }

        let mut stmt = self.conn.prepare(&format!(
            "SELECT {SWARM_BOARD_COLS} FROM swarm_board_messages \
             WHERE swarm_id = ?1 \
             ORDER BY seq DESC LIMIT ?2"
        ))?;
        let rows = stmt.query_map(params![swarm_id, fetch_limit], swarm_board_message_from_row)?;
        let mut list: Vec<SwarmBoardMessageRecord> = rows.collect::<rusqlite::Result<_>>()?;
        let has_more = list.len() > capped;
        if has_more {
            list.truncate(capped);
        }
        list.reverse();
        Ok((list, head_seq, has_more))
    }

    // --- Thread Orchestration Badge (Bounded Snapshot Summary) ---

    /// Computes the compact (~40B) [`ThreadOrchestrationBadge`] for `thread_id` directly from
    /// `agent_runs` and `swarm_groups`. Returns `None` when no active subagents or swarms exist.
    pub fn thread_orchestration_badge(
        &self,
        thread_id: &str,
    ) -> Result<Option<ThreadOrchestrationBadge>> {
        let active_subagents: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM agent_runs
             WHERE thread_id = ?1
               AND swarm_id IS NULL
               AND status IN ('pending_init', 'running', 'waiting', 'waiting_permission', 'delegated')",
            [thread_id],
            |r| r.get(0),
        )?;
        let waiting_permission_count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM agent_runs
             WHERE thread_id = ?1
               AND status = 'waiting_permission'",
            [thread_id],
            |r| r.get(0),
        )?;
        let active_swarm_id: Option<String> = self
            .conn
            .query_row(
                "SELECT id FROM swarm_groups
                 WHERE thread_id = ?1 AND status IN ('active', 'waiting')
                 ORDER BY updated_at DESC, id ASC LIMIT 1",
                [thread_id],
                |r| r.get(0),
            )
            .optional()?;

        let (swarm_working, swarm_total) = if let Some(ref sid) = active_swarm_id {
            let working: i64 = self.conn.query_row(
                "SELECT COUNT(*) FROM agent_runs
                 WHERE swarm_id = ?1
                   AND LOWER(COALESCE(role, '')) != 'coordinator'
                   AND LOWER(COALESCE(roster_name, '')) != 'coordinator'
                   AND status IN ('pending_init', 'running', 'waiting_permission')",
                [sid],
                |r| r.get(0),
            )?;
            let total: i64 = self.conn.query_row(
                "SELECT COUNT(*) FROM agent_runs
                 WHERE swarm_id = ?1
                   AND LOWER(COALESCE(role, '')) != 'coordinator'
                   AND LOWER(COALESCE(roster_name, '')) != 'coordinator'",
                [sid],
                |r| r.get(0),
            )?;
            (
                working.clamp(0, u16::MAX as i64) as u16,
                total.clamp(0, u16::MAX as i64) as u16,
            )
        } else {
            (0, 0)
        };

        let badge = ThreadOrchestrationBadge {
            active_subagents: active_subagents.clamp(0, u16::MAX as i64) as u16,
            waiting_permission_count: waiting_permission_count.clamp(0, u16::MAX as i64) as u16,
            active_swarm_id,
            swarm_working,
            swarm_total,
        };
        Ok((!badge.is_empty()).then_some(badge))
    }

    // --- Startup Crash Reconciliation ---

    /// Reconciles ALL non-terminal `agent_runs` and active `swarm_groups` on daemon restart,
    /// as well as any inline `ChatContentPart::Subagent` / `ChatContentPart::SwarmAnchor`
    /// left active across a crash.
    pub fn reconcile_inflight_orchestration(&self, now_ms: u64) -> Result<(usize, usize)> {
        let now_i64 = now_ms as i64;
        // 1. Revivable swarm workers become `stopped` (non-active, revivable on generation bump).
        let stopped_workers = self.conn.execute(
            "UPDATE agent_runs
             SET status = 'stopped',
                 pending_action_id = NULL,
                 updated_at = ?1
             WHERE swarm_id IS NOT NULL
               AND status IN ('pending_init', 'running', 'waiting', 'waiting_permission', 'delegated')",
            [now_i64],
        )?;
        // 2. Standalone subagent runs become `cancelled` with monotonic finished_at >= started_at.
        let cancelled_runs = self.conn.execute(
            "UPDATE agent_runs
             SET status = 'cancelled',
                 error = COALESCE(error, 'Interrupted by daemon restart'),
                 pending_action_id = NULL,
                 finished_at = COALESCE(finished_at, MAX(started_at, ?1)),
                 updated_at = ?1
             WHERE swarm_id IS NULL
               AND status IN ('pending_init', 'running', 'waiting', 'waiting_permission', 'delegated')",
            [now_i64],
        )?;
        // 3. Active swarm groups become `cancelled` with monotonic finished_at >= started_at.
        let reconciled_swarms = self.conn.execute(
            "UPDATE swarm_groups
             SET status = 'cancelled',
                 finished_at = COALESCE(finished_at, MAX(started_at, ?1)),
                 updated_at = ?1
             WHERE status IN ('active', 'waiting')",
            [now_i64],
        )?;
        // 3b. Unconditionally clear any remaining stale `pending_action_id` on non-active/terminal
        //     `agent_runs` because all in-memory permission responders are dead after restart.
        let _ = self.conn.execute(
            "UPDATE agent_runs
             SET pending_action_id = NULL,
                 updated_at = ?1
             WHERE pending_action_id IS NOT NULL",
            [now_i64],
        )?;

        // 4. Reconcile inline Subagent & SwarmAnchor parts in persisted chat_messages.
        let mut msg_ids_stmt = self.conn.prepare(
            "SELECT id FROM chat_messages
             WHERE parts_json LIKE '%\"subagent\"%' OR parts_json LIKE '%\"swarm_anchor\"%'",
        )?;
        let msg_ids: Vec<String> = msg_ids_stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for msg_id in msg_ids {
            let Some(mut msg) = self.get_chat_message(&msg_id)? else {
                continue;
            };
            if Self::reconcile_message_inline_orchestration(
                &mut msg,
                now_ms,
                "Interrupted by daemon restart",
                true,
            ) {
                msg.updated_at = now_ms;
                self.update_chat_message(&msg)?;
            }
        }

        Ok((stopped_workers + cancelled_runs, reconciled_swarms))
    }

    /// Reconciles active `agent_runs`, active `swarm_groups`, and inline `Subagent`/`SwarmAnchor`
    /// parts for a specific `thread_id` (optionally scoped to `acp_session_id`) when a turn is
    /// cancelled, interrupted, or fails. Returns `(reconciled_rows, updated_messages)`.
    pub fn reconcile_orchestration_for_thread(
        &self,
        thread_id: &str,
        acp_session_id: Option<&str>,
        now_ms: u64,
        reason: &str,
    ) -> Result<(usize, Vec<canban_types::ChatMessage>)> {
        let now_i64 = now_ms as i64;
        let (stopped_workers, cancelled_runs) = if let Some(sid) = acp_session_id {
            let sw = self.conn.execute(
                "UPDATE agent_runs
                 SET status = 'stopped',
                     pending_action_id = NULL,
                     updated_at = ?1
                 WHERE thread_id = ?2
                   AND (acp_session_id = ?3 OR acp_session_id IS NULL)
                   AND swarm_id IS NOT NULL
                   AND status IN ('pending_init', 'running', 'waiting', 'waiting_permission', 'delegated')",
                params![now_i64, thread_id, sid],
            )?;
            let cr = self.conn.execute(
                "UPDATE agent_runs
                 SET status = 'cancelled',
                     error = COALESCE(error, ?4),
                     pending_action_id = NULL,
                     finished_at = COALESCE(finished_at, MAX(started_at, ?1)),
                     updated_at = ?1
                 WHERE thread_id = ?2
                   AND (acp_session_id = ?3 OR acp_session_id IS NULL)
                   AND swarm_id IS NULL
                   AND status IN ('pending_init', 'running', 'waiting', 'waiting_permission', 'delegated')",
                params![now_i64, thread_id, sid, reason],
            )?;
            let _ = self.conn.execute(
                "UPDATE agent_runs
                 SET pending_action_id = NULL,
                     updated_at = ?1
                 WHERE thread_id = ?2
                   AND (acp_session_id = ?3 OR acp_session_id IS NULL)
                   AND pending_action_id IS NOT NULL",
                params![now_i64, thread_id, sid],
            )?;
            (sw, cr)
        } else {
            let sw = self.conn.execute(
                "UPDATE agent_runs
                 SET status = 'stopped',
                     pending_action_id = NULL,
                     updated_at = ?1
                 WHERE thread_id = ?2
                   AND swarm_id IS NOT NULL
                   AND status IN ('pending_init', 'running', 'waiting', 'waiting_permission', 'delegated')",
                params![now_i64, thread_id],
            )?;
            let cr = self.conn.execute(
                "UPDATE agent_runs
                 SET status = 'cancelled',
                     error = COALESCE(error, ?3),
                     pending_action_id = NULL,
                     finished_at = COALESCE(finished_at, MAX(started_at, ?1)),
                     updated_at = ?1
                 WHERE thread_id = ?2
                   AND swarm_id IS NULL
                   AND status IN ('pending_init', 'running', 'waiting', 'waiting_permission', 'delegated')",
                params![now_i64, thread_id, reason],
            )?;
            let _ = self.conn.execute(
                "UPDATE agent_runs
                 SET pending_action_id = NULL,
                     updated_at = ?1
                 WHERE thread_id = ?2
                   AND pending_action_id IS NOT NULL",
                params![now_i64, thread_id],
            )?;
            (sw, cr)
        };

        let has_other_active_session = if let Some(sid) = acp_session_id {
            self.conn.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM acp_sessions s
                    WHERE s.thread_id = ?1
                      AND s.id != ?2
                      AND (
                          s.state IN ('starting', 'running', 'waiting_permission')
                          OR (
                              s.state = 'idle'
                              AND EXISTS(
                                  SELECT 1 FROM agent_runs r
                                  WHERE r.acp_session_id = s.id
                                    AND r.status IN ('pending_init', 'running', 'waiting', 'waiting_permission', 'delegated')
                              )
                          )
                      )
                )",
                params![thread_id, sid],
                |r| r.get::<_, bool>(0),
            )?
        } else {
            false
        };

        let reconciled_swarms = if has_other_active_session {
            0
        } else {
            self.conn.execute(
                "UPDATE swarm_groups
                 SET status = 'cancelled',
                     finished_at = COALESCE(finished_at, MAX(started_at, ?1)),
                     updated_at = ?1
                 WHERE thread_id = ?2
                   AND status IN ('active', 'waiting')",
                params![now_i64, thread_id],
            )?
        };

        let mut updated_msgs = Vec::new();
        if !has_other_active_session {
            let mut msg_ids_stmt = self.conn.prepare(
                "SELECT id FROM chat_messages
                 WHERE thread_id = ?1
                   AND (parts_json LIKE '%\"subagent\"%' OR parts_json LIKE '%\"swarm_anchor\"%')",
            )?;
            let msg_ids: Vec<String> = msg_ids_stmt
                .query_map([thread_id], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for msg_id in msg_ids {
                let Some(mut msg) = self.get_chat_message(&msg_id)? else {
                    continue;
                };
                if Self::reconcile_message_inline_orchestration(&mut msg, now_ms, reason, true) {
                    msg.updated_at = now_ms;
                    self.update_chat_message(&msg)?;
                    updated_msgs.push(msg);
                }
            }
        }

        Ok((
            stopped_workers + cancelled_runs + reconciled_swarms,
            updated_msgs,
        ))
    }

    /// Settles any unclosed non-delegation, non-swarm `agent_runs` left active when an ACP turn
    /// finishes normally (`AcpSessionState::Idle`), e.g. if a closing `tool_call_update` was
    /// dropped by a transient storage fault or omitted by the provider before `end_turn`.
    ///
    /// Strictly preserves async `origin = 'bot_delegation'` runs (resolved asynchronously by
    /// `apply_delegation_writeback`), async persistent `origin = 'child_session'` runs (e.g.
    /// Codex child threads that remain interactive while the parent is `Idle`), and multi-turn
    /// `swarm_groups` / swarm workers. Only settles synchronous turn-scoped `origin = 'subagent_tool'`
    /// runs and their exact matching inline `Subagent` parts.
    pub fn settle_completed_turn_orchestration(
        &self,
        thread_id: &str,
        msg_id: &str,
        acp_session_id: &str,
        now_ms: u64,
    ) -> Result<(usize, Vec<canban_types::ChatMessage>)> {
        let now_i64 = now_ms as i64;
        let mut stmt = self.conn.prepare(
            "SELECT id, provider_run_key FROM agent_runs
             WHERE thread_id = ?1
               AND (message_id = ?2 OR acp_session_id = ?3)
               AND swarm_id IS NULL
               AND origin = 'subagent_tool'
               AND status IN ('pending_init', 'running', 'waiting', 'waiting_permission')",
        )?;
        let settled_rows: Vec<(String, String)> = stmt
            .query_map(params![thread_id, msg_id, acp_session_id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if settled_rows.is_empty() {
            return Ok((0, Vec::new()));
        }

        let completed_runs = self.conn.execute(
            "UPDATE agent_runs
             SET status = 'completed',
                 pending_action_id = NULL,
                 finished_at = COALESCE(finished_at, MAX(started_at, ?1)),
                 updated_at = ?1
             WHERE thread_id = ?2
               AND (message_id = ?3 OR acp_session_id = ?4)
               AND swarm_id IS NULL
               AND origin = 'subagent_tool'
               AND status IN ('pending_init', 'running', 'waiting', 'waiting_permission')",
            params![now_i64, thread_id, msg_id, acp_session_id],
        )?;
        if completed_runs == 0 {
            return Ok((0, Vec::new()));
        }

        let settled_ids: std::collections::BTreeSet<&str> = settled_rows
            .iter()
            .flat_map(|(id, key)| [id.as_str(), key.as_str()])
            .collect();

        let mut updated_msgs = Vec::new();
        if let Some(mut msg) = self.get_chat_message(msg_id)? {
            let mut touched = false;
            for part in &mut msg.parts {
                if let ChatContentPart::Subagent {
                    id,
                    run_id,
                    status,
                    started_at,
                    finished_at,
                    pending_action_id,
                    swarm_id,
                    target_thread_id,
                    ..
                } = part
                    && swarm_id.is_none()
                    && target_thread_id.is_none()
                    && (settled_ids.contains(id.as_str())
                        || run_id.as_deref().is_some_and(|r| settled_ids.contains(r)))
                {
                    let parsed = AgentRunStatus::from_str_lossy(status);
                    if parsed.is_active() && parsed != AgentRunStatus::Delegated {
                        *status = AgentRunStatus::Completed.as_str().to_owned();
                        let fin = started_at.map_or(now_ms, |s| now_ms.max(s));
                        if finished_at.is_none() {
                            *finished_at = Some(fin);
                        }
                        *pending_action_id = None;
                        touched = true;
                    }
                }
            }
            if touched {
                msg.updated_at = now_ms;
                self.update_chat_message(&msg)?;
                updated_msgs.push(msg);
            }
        }

        Ok((completed_runs, updated_msgs))
    }

    fn reconcile_message_inline_orchestration(
        msg: &mut canban_types::ChatMessage,
        now_ms: u64,
        reason: &str,
        clear_all_pending_actions: bool,
    ) -> bool {
        let mut touched = false;
        for part in &mut msg.parts {
            match part {
                ChatContentPart::Subagent {
                    status,
                    error,
                    started_at,
                    finished_at,
                    pending_action_id,
                    swarm_id,
                    ..
                } => {
                    let parsed = AgentRunStatus::from_str_lossy(status);
                    if parsed.is_active() {
                        if swarm_id.is_some() {
                            *status = AgentRunStatus::Stopped.as_str().to_owned();
                        } else {
                            *status = AgentRunStatus::Cancelled.as_str().to_owned();
                            if error.is_none() {
                                *error = Some(reason.to_owned());
                            }
                            let fin = started_at.map_or(now_ms, |s| now_ms.max(s));
                            if finished_at.is_none() {
                                *finished_at = Some(fin);
                            }
                        }
                        *pending_action_id = None;
                        touched = true;
                    } else if clear_all_pending_actions && pending_action_id.is_some() {
                        *pending_action_id = None;
                        touched = true;
                    }
                }
                ChatContentPart::SwarmAnchor {
                    status,
                    started_at,
                    finished_at,
                    roster,
                    attention_count,
                    ..
                } => {
                    if SwarmStatus::from_str_lossy(status).is_active() {
                        *status = SwarmStatus::Cancelled.as_str().to_owned();
                        let fin = started_at.map_or(now_ms, |s| now_ms.max(s));
                        if finished_at.is_none() {
                            *finished_at = Some(fin);
                        }
                        touched = true;
                    }
                    let mut recomputed_attention: u16 = 0;
                    for worker in roster.iter_mut() {
                        let st = AgentRunStatus::from_str_lossy(&worker.status);
                        if st.is_active() {
                            worker.status = AgentRunStatus::Stopped.as_str().to_owned();
                            if worker.attention_count != 0 {
                                worker.attention_count = 0;
                            }
                            touched = true;
                        } else if clear_all_pending_actions
                            && st != AgentRunStatus::Failed
                            && worker.attention_count != 0
                        {
                            worker.attention_count = 0;
                            touched = true;
                        }
                        recomputed_attention =
                            recomputed_attention.saturating_add(worker.attention_count);
                    }
                    if *attention_count != recomputed_attention {
                        *attention_count = recomputed_attention;
                        touched = true;
                    }
                }
                _ => {}
            }
        }
        touched
    }
}
