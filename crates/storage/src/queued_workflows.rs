use crate::Db;
use anyhow::{Context, Result};
use canban_types::{ManualWorkflowOption, QueuedWorkflowTrigger, WorkflowRevision, WorkflowSource};
use rusqlite::{OptionalExtension, Row, params};
use std::collections::{BTreeMap, HashSet};

fn queued_workflow_from_row(row: &Row<'_>) -> rusqlite::Result<QueuedWorkflowTrigger> {
    let created_at: i64 = row.get(8)?;
    Ok(QueuedWorkflowTrigger {
        thread_id: row.get(0)?,
        project_id: row.get(1)?,
        card_id: row.get(2)?,
        workflow_id: row.get(3)?,
        workflow_name: row.get(4)?,
        entry: row.get(5)?,
        request_key: row.get(6)?,
        after_message_id: row.get(7)?,
        created_at: created_at.max(0) as u64,
    })
}

/// Builds a compact, deterministic summary of all enabled `event == "manual"` workflow entries
/// from active `WorkflowSource` and `WorkflowRevision` rows.
pub fn compute_manual_workflow_options(
    sources: &[WorkflowSource],
    revisions: &[WorkflowRevision],
) -> Vec<ManualWorkflowOption> {
    let rev_by_id: BTreeMap<&str, &WorkflowRevision> =
        revisions.iter().map(|r| (r.id.as_str(), r)).collect();
    let mut out = Vec::new();
    for source in sources {
        if !source.enabled {
            continue;
        }
        let rev = rev_by_id
            .get(source.revision_id.as_str())
            .copied()
            .or_else(|| {
                revisions
                    .iter()
                    .filter(|r| r.workflow_id == source.workflow_id)
                    .max_by_key(|r| r.revision)
            });
        let Some(rev) = rev else {
            continue;
        };
        let workflow_name = if rev.definition.name.trim().is_empty() {
            source.workflow_id.clone()
        } else {
            rev.definition.name.clone()
        };
        for (entry_id, rule) in &source.rules {
            if !rule.enabled || rule.event != "manual" || rule.cardless {
                continue;
            }
            let step_summary = summarize_workflow_steps(&rev.definition, &rule.start_at, 6);
            out.push(ManualWorkflowOption {
                project_id: source.project_id.clone(),
                workflow_id: source.workflow_id.clone(),
                workflow_name: workflow_name.clone(),
                entry: entry_id.clone(),
                step_summary,
            });
        }
    }
    out.sort_by(|a, b| {
        a.project_id
            .cmp(&b.project_id)
            .then_with(|| a.workflow_id.cmp(&b.workflow_id))
            .then_with(|| a.entry.cmp(&b.entry))
    });
    out
}

fn summarize_workflow_steps(
    def: &canban_types::WorkflowDefinition,
    start_at: &str,
    max_steps: usize,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut visited = HashSet::new();
    let mut cur = Some(start_at.to_owned());
    while let Some(step_id) = cur {
        if out.len() >= max_steps || !visited.insert(step_id.clone()) {
            break;
        }
        if step_id == "__end" {
            break;
        }
        let Some(step) = def.steps.get(&step_id) else {
            break;
        };
        let label = step_id
            .split_once(':')
            .map(|(_, rest)| rest)
            .unwrap_or(step_id.as_str())
            .replace(['_', '-'], " ");
        if !label.trim().is_empty() {
            out.push(label);
        }
        cur = step.next().map(str::to_owned);
    }
    out
}

impl Db<'_> {
    pub fn list_queued_workflows(&self, limit: usize) -> Result<Vec<QueuedWorkflowTrigger>> {
        let mut stmt = self.conn.prepare(
            "SELECT thread_id, project_id, card_id, workflow_id, workflow_name, entry, \
                    request_key, after_message_id, created_at \
             FROM queued_workflows \
             ORDER BY created_at ASC, thread_id ASC \
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], queued_workflow_from_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn get_queued_workflow(&self, thread_id: &str) -> Result<Option<QueuedWorkflowTrigger>> {
        self.conn
            .query_row(
                "SELECT thread_id, project_id, card_id, workflow_id, workflow_name, entry, \
                        request_key, after_message_id, created_at \
                 FROM queued_workflows WHERE thread_id = ?1",
                [thread_id],
                queued_workflow_from_row,
            )
            .optional()
            .context("query queued_workflow")
    }

    pub fn upsert_queued_workflow(&self, trigger: &QueuedWorkflowTrigger) -> Result<()> {
        self.conn.execute(
            "INSERT INTO queued_workflows(\
                thread_id, project_id, card_id, workflow_id, workflow_name, entry, \
                request_key, after_message_id, created_at\
             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) \
             ON CONFLICT(thread_id) DO UPDATE SET \
                project_id = excluded.project_id, \
                card_id = excluded.card_id, \
                workflow_id = excluded.workflow_id, \
                workflow_name = excluded.workflow_name, \
                entry = excluded.entry, \
                request_key = excluded.request_key, \
                after_message_id = excluded.after_message_id, \
                created_at = excluded.created_at",
            params![
                trigger.thread_id,
                trigger.project_id,
                trigger.card_id,
                trigger.workflow_id,
                trigger.workflow_name,
                trigger.entry,
                trigger.request_key,
                trigger.after_message_id,
                trigger.created_at as i64,
            ],
        )?;
        Ok(())
    }

    pub fn delete_queued_workflow(&self, thread_id: &str) -> Result<bool> {
        let changed = self.conn.execute(
            "DELETE FROM queued_workflows WHERE thread_id = ?1",
            [thread_id],
        )?;
        Ok(changed > 0)
    }

    pub fn delete_queued_workflows_for_card(&self, card_id: &str) -> Result<usize> {
        let card_tid = format!("thread:card:{card_id}");
        let changed = self.conn.execute(
            "DELETE FROM queued_workflows WHERE card_id = ?1 OR thread_id = ?2",
            params![card_id, card_tid],
        )?;
        Ok(changed)
    }
}
