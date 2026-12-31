use crate::Db;
use anyhow::{Context, Result};
use canban_types::{PromptSnippet, PromptSnippetScope};
use rusqlite::{OptionalExtension, Row, params};

/// Aggregate UTF-8 byte ceiling across all stored prompt snippets (`title.len() + body.len()`),
/// keeping `Snapshot.prompt_snippets` well below the 512 KiB `Snapshot` ceiling on both
/// Desktop and Mobile.
pub const MAX_PROMPT_SNIPPETS_TOTAL_BYTES: usize = 128 * 1024;

pub fn prompt_snippet_bytes(title: &str, body: &str) -> usize {
    title.len().saturating_add(body.len())
}

fn prompt_snippet_from_row(row: &Row<'_>) -> rusqlite::Result<PromptSnippet> {
    let scope_raw: String = row.get(1)?;
    let pinned_i: i64 = row.get(5)?;
    let sort_order: i64 = row.get(6)?;
    let revision: i64 = row.get(7)?;
    let use_count: i64 = row.get(8)?;
    let last_used_at: i64 = row.get(9)?;
    let created_at: i64 = row.get(10)?;
    let updated_at: i64 = row.get(11)?;
    Ok(PromptSnippet {
        id: row.get(0)?,
        scope: PromptSnippetScope::parse(&scope_raw).unwrap_or(PromptSnippetScope::Global),
        project_id: row.get(2)?,
        title: row.get(3)?,
        body: row.get(4)?,
        pinned: pinned_i != 0,
        sort_order,
        revision: revision.max(1) as u64,
        use_count: use_count.max(0) as u64,
        last_used_at: last_used_at.max(0) as u64,
        created_at: created_at.max(0) as u64,
        updated_at: updated_at.max(0) as u64,
    })
}

impl Db<'_> {
    pub fn list_prompt_snippets(&self, limit: usize) -> Result<Vec<PromptSnippet>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, scope, project_id, title, body, pinned, sort_order, revision, use_count, last_used_at, created_at, updated_at \
             FROM prompt_snippets \
             ORDER BY pinned DESC, sort_order ASC, updated_at DESC, id ASC \
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], prompt_snippet_from_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn list_prompt_snippets_bounded(
        &self,
        limit: usize,
        max_total_bytes: usize,
    ) -> Result<Vec<PromptSnippet>> {
        let all = self.list_prompt_snippets(limit)?;
        let mut out = Vec::with_capacity(all.len());
        let mut total_bytes = 0usize;
        for snippet in all {
            let sz = prompt_snippet_bytes(&snippet.title, &snippet.body);
            if total_bytes.saturating_add(sz) > max_total_bytes {
                continue;
            }
            total_bytes = total_bytes.saturating_add(sz);
            out.push(snippet);
        }
        Ok(out)
    }

    pub fn count_prompt_snippets(&self) -> Result<usize> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM prompt_snippets", [], |r| r.get(0))?;
        Ok(count.max(0) as usize)
    }

    /// Total UTF-8 byte size (`title.len() + body.len()`) across all stored prompt snippets,
    /// optionally excluding one snippet ID (used when validating `snippet.update`).
    pub fn total_prompt_snippets_bytes(&self, exclude_id: Option<&str>) -> Result<usize> {
        let total: i64 = match exclude_id {
            Some(id) => self.conn.query_row(
                "SELECT COALESCE(SUM(LENGTH(CAST(title AS BLOB)) + LENGTH(CAST(body AS BLOB))), 0) \
                 FROM prompt_snippets WHERE id != ?1",
                [id],
                |r| r.get(0),
            )?,
            None => self.conn.query_row(
                "SELECT COALESCE(SUM(LENGTH(CAST(title AS BLOB)) + LENGTH(CAST(body AS BLOB))), 0) \
                 FROM prompt_snippets",
                [],
                |r| r.get(0),
            )?,
        };
        Ok(total.max(0) as usize)
    }

    pub fn get_prompt_snippet(&self, id: &str) -> Result<Option<PromptSnippet>> {
        self.conn
            .query_row(
                "SELECT id, scope, project_id, title, body, pinned, sort_order, revision, use_count, last_used_at, created_at, updated_at \
                 FROM prompt_snippets WHERE id = ?1",
                [id],
                prompt_snippet_from_row,
            )
            .optional()
            .context("query prompt_snippet")
    }

    pub fn insert_prompt_snippet(&self, snippet: &PromptSnippet) -> Result<()> {
        self.conn.execute(
            "INSERT INTO prompt_snippets(id, scope, project_id, title, body, pinned, sort_order, revision, use_count, last_used_at, created_at, updated_at) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                snippet.id,
                snippet.scope.as_str(),
                snippet.project_id,
                snippet.title,
                snippet.body,
                if snippet.pinned { 1_i64 } else { 0_i64 },
                snippet.sort_order,
                snippet.revision.max(1) as i64,
                snippet.use_count as i64,
                snippet.last_used_at as i64,
                snippet.created_at as i64,
                snippet.updated_at as i64,
            ],
        )?;
        Ok(())
    }

    pub fn update_prompt_snippet(&self, snippet: &PromptSnippet) -> Result<bool> {
        let changed = self.conn.execute(
            "UPDATE prompt_snippets \
             SET scope = ?2, project_id = ?3, title = ?4, body = ?5, pinned = ?6, \
                 sort_order = ?7, revision = ?8, updated_at = ?9 \
             WHERE id = ?1",
            params![
                snippet.id,
                snippet.scope.as_str(),
                snippet.project_id,
                snippet.title,
                snippet.body,
                if snippet.pinned { 1_i64 } else { 0_i64 },
                snippet.sort_order,
                snippet.revision.max(1) as i64,
                snippet.updated_at as i64,
            ],
        )?;
        Ok(changed > 0)
    }

    /// Increments `use_count` and advances `last_used_at` without bumping `revision` or `updated_at`
    /// so usage telemetry never triggers optimistic-concurrency conflicts with concurrent edits.
    pub fn record_prompt_snippet_use(&self, id: &str, now_ms: u64) -> Result<bool> {
        let changed = self.conn.execute(
            "UPDATE prompt_snippets \
             SET use_count = use_count + 1, last_used_at = MAX(last_used_at, ?2) \
             WHERE id = ?1",
            params![id, now_ms as i64],
        )?;
        Ok(changed > 0)
    }

    pub fn delete_prompt_snippet(&self, id: &str) -> Result<bool> {
        let changed = self
            .conn
            .execute("DELETE FROM prompt_snippets WHERE id = ?1", [id])?;
        Ok(changed > 0)
    }
}
