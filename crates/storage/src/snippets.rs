use crate::Db;
use anyhow::{Context, Result, ensure};
use canban_types::{
    MAX_PROMPT_SNIPPET_BODY_CHARS, MAX_PROMPT_SNIPPET_TITLE_CHARS, MAX_PROMPT_SNIPPETS,
    PromptSnippet, PromptSnippetScope, STARTER_MINE_HISTORY_SNIPPET_ID,
};
use rusqlite::{OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

/// Aggregate UTF-8 byte ceiling across all stored prompt snippets (`title.len() + body.len()`),
/// keeping `Snapshot.prompt_snippets` well below the 512 KiB `Snapshot` ceiling on both
/// Desktop and Mobile.
pub const MAX_PROMPT_SNIPPETS_TOTAL_BYTES: usize = 128 * 1024;

/// Maximum retained global snippet tombstones per host so deleted global snippets (including the
/// built-in starter snippet) propagate reliably without unbounded table growth.
pub const MAX_GLOBAL_SNIPPET_TOMBSTONES: usize = 500;

/// Hard upper bound on records accepted in a single `snippet.global.sync` request.
pub const MAX_GLOBAL_SNIPPET_SYNC_RECORDS: usize =
    MAX_PROMPT_SNIPPETS + MAX_GLOBAL_SNIPPET_TOMBSTONES;

pub fn prompt_snippet_bytes(title: &str, body: &str) -> usize {
    title.len().saturating_add(body.len())
}

fn default_sync_revision() -> u64 {
    1
}

/// Wire & CRDT record representing a single `scope = 'global'` prompt snippet (live or tombstone)
/// exchanged over `snippet.global.sync`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct GlobalSnippetSyncRecord {
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub body: String,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub sort_order: i64,
    #[serde(default = "default_sync_revision")]
    pub revision: u64,
    #[serde(default)]
    pub use_count: u64,
    #[serde(default)]
    pub last_used_at: u64,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub updated_at: u64,
    #[serde(default)]
    pub deleted_at: u64,
    #[serde(default)]
    pub origin_host_id: String,
}

impl GlobalSnippetSyncRecord {
    /// Validates and canonicalizes an incoming sync record before CRDT merging.
    pub fn validate_and_normalize(mut self) -> Result<Self> {
        self.id = self.id.trim().to_owned();
        ensure!(!self.id.is_empty(), "synced snippet id must not be empty");
        let max_i64 = i64::MAX as u64;
        self.revision = self.revision.clamp(1, max_i64);
        self.use_count = self.use_count.min(max_i64);
        self.last_used_at = self.last_used_at.min(max_i64);
        self.created_at = self.created_at.min(max_i64);
        self.updated_at = self.updated_at.min(max_i64);
        self.deleted_at = self.deleted_at.min(max_i64);
        self.origin_host_id = self.origin_host_id.trim().to_owned();
        if self.deleted_at > 0 {
            self.canonicalize_tombstone();
        } else {
            let trimmed_title = self.title.trim();
            ensure!(
                !trimmed_title.is_empty(),
                "synced snippet '{}' title must not be empty",
                self.id
            );
            ensure!(
                trimmed_title.chars().count() <= MAX_PROMPT_SNIPPET_TITLE_CHARS,
                "synced snippet '{}' title exceeds {MAX_PROMPT_SNIPPET_TITLE_CHARS} characters",
                self.id
            );
            let trimmed_body = self.body.trim();
            ensure!(
                !trimmed_body.is_empty(),
                "synced snippet '{}' body must not be empty",
                self.id
            );
            ensure!(
                trimmed_body.chars().count() <= MAX_PROMPT_SNIPPET_BODY_CHARS,
                "synced snippet '{}' body exceeds {MAX_PROMPT_SNIPPET_BODY_CHARS} characters",
                self.id
            );
            self.title = trimmed_title.to_owned();
            self.body = trimmed_body.to_owned();
        }
        Ok(self)
    }

    fn canonicalize_tombstone(&mut self) {
        if self.deleted_at > 0 {
            self.title.clear();
            self.body.clear();
            self.pinned = false;
            self.sort_order = 0;
        }
    }

    pub fn is_tombstone(&self) -> bool {
        self.deleted_at > 0
    }
}

/// Result of applying a bidirectional CRDT merge of global prompt snippets into SQLite.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GlobalSnippetMergeOutcome {
    pub applied: usize,
    pub fingerprint: String,
    pub records: Vec<GlobalSnippetSyncRecord>,
}

/// Strict total order on the LWW state fields (excluding monotone usage counters `use_count` /
/// `last_used_at`), guaranteeing commutativity, associativity, and idempotency:
/// 1. Higher `max(updated_at, deleted_at)` wins.
/// 2. On timestamp tie, tombstone (`deleted_at > 0`) wins over live.
/// 3. Deterministic tie-breaker on `origin_host_id`, `revision`, and remaining state fields.
fn lww_order(
    r: &GlobalSnippetSyncRecord,
) -> (u64, bool, u64, u64, &str, u64, &str, &str, bool, i64, u64) {
    (
        r.updated_at.max(r.deleted_at),
        r.deleted_at > 0,
        r.deleted_at,
        r.updated_at,
        r.origin_host_id.as_str(),
        r.revision,
        r.title.as_str(),
        r.body.as_str(),
        r.pinned,
        r.sort_order,
        r.created_at,
    )
}

fn merge_single_global_snippet(
    a: &GlobalSnippetSyncRecord,
    b: &GlobalSnippetSyncRecord,
) -> GlobalSnippetSyncRecord {
    let mut winner = if lww_order(a) >= lww_order(b) {
        a.clone()
    } else {
        b.clone()
    };
    winner.use_count = a.use_count.max(b.use_count);
    winner.last_used_at = a.last_used_at.max(b.last_used_at);
    winner.canonicalize_tombstone();
    winner
}

/// Pure, deterministic CRDT merge of two global prompt snippet record sets.
///
/// Within the global count/byte ceilings, this merge satisfies strict commutativity,
/// associativity, and idempotency. Enforces `MAX_PROMPT_SNIPPETS` and
/// `MAX_PROMPT_SNIPPETS_TOTAL_BYTES` purely over the merged global set (independent of
/// host-local project snippets) so every pair of syncing hosts computes the exact same
/// post-quota global set and fingerprint.
pub fn merge_global_prompt_snippets_pure(
    local: &[GlobalSnippetSyncRecord],
    remote: &[GlobalSnippetSyncRecord],
) -> Vec<GlobalSnippetSyncRecord> {
    let mut by_id: BTreeMap<String, GlobalSnippetSyncRecord> = BTreeMap::new();
    for raw in local.iter().chain(remote.iter()) {
        let mut rec = raw.clone();
        rec.canonicalize_tombstone();
        by_id
            .entry(rec.id.clone())
            .and_modify(|cur| *cur = merge_single_global_snippet(cur, &rec))
            .or_insert(rec);
    }

    let mut live = Vec::new();
    let mut tombstones = Vec::new();
    for rec in by_id.into_values() {
        if rec.is_tombstone() {
            tombstones.push(rec);
        } else {
            live.push(rec);
        }
    }

    // Deterministic priority order matching `list_prompt_snippets`:
    // pinned DESC, sort_order ASC, updated_at DESC, id ASC.
    live.sort_by(|a, b| {
        b.pinned
            .cmp(&a.pinned)
            .then_with(|| a.sort_order.cmp(&b.sort_order))
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| a.id.cmp(&b.id))
    });

    let mut kept = Vec::with_capacity(live.len().min(MAX_PROMPT_SNIPPETS) + tombstones.len());
    let mut kept_live_count = 0usize;
    let mut kept_live_bytes = 0usize;
    for rec in live {
        if kept_live_count >= MAX_PROMPT_SNIPPETS {
            break;
        }
        let sz = prompt_snippet_bytes(&rec.title, &rec.body);
        if kept_live_bytes.saturating_add(sz) > MAX_PROMPT_SNIPPETS_TOTAL_BYTES {
            continue;
        }
        kept_live_count += 1;
        kept_live_bytes = kept_live_bytes.saturating_add(sz);
        kept.push(rec);
    }

    // Retain most recent tombstones up to `MAX_GLOBAL_SNIPPET_TOMBSTONES`, always preserving the
    // starter snippet tombstone so it can never resurrect after deletion.
    tombstones.sort_by(|a, b| {
        (a.id != STARTER_MINE_HISTORY_SNIPPET_ID)
            .cmp(&(b.id != STARTER_MINE_HISTORY_SNIPPET_ID))
            .then_with(|| Reverse(a.deleted_at).cmp(&Reverse(b.deleted_at)))
            .then_with(|| a.id.cmp(&b.id))
    });
    tombstones.truncate(MAX_GLOBAL_SNIPPET_TOMBSTONES);
    kept.extend(tombstones);

    kept.sort_by(|a, b| a.id.cmp(&b.id));
    kept
}

/// Deterministic SHA-256 hex digest over sorted global snippet records (live + tombstones),
/// covering `(id, updated_at, deleted_at, use_count)` and all tie-breaking/content fields so two
/// hosts produce the same fingerprint if and only if their global snippet state is identical.
pub fn global_snippets_fingerprint_from_records(records: &[GlobalSnippetSyncRecord]) -> String {
    let mut sorted: Vec<&GlobalSnippetSyncRecord> = records.iter().collect();
    sorted.sort_by(|a, b| a.id.cmp(&b.id));

    let mut hasher = Sha256::new();
    hasher.update(b"global-snippets-v1\0");
    for rec in sorted {
        hasher.update(rec.id.as_bytes());
        hasher.update(b"\0");
        hasher.update(rec.updated_at.to_be_bytes());
        hasher.update(rec.deleted_at.to_be_bytes());
        hasher.update(rec.use_count.to_be_bytes());
        hasher.update(rec.last_used_at.to_be_bytes());
        hasher.update(rec.revision.to_be_bytes());
        hasher.update(rec.origin_host_id.as_bytes());
        hasher.update(b"\0");
        hasher.update([u8::from(rec.pinned)]);
        hasher.update(rec.sort_order.to_be_bytes());
        hasher.update(rec.created_at.to_be_bytes());
        hasher.update(rec.title.as_bytes());
        hasher.update(b"\0");
        hasher.update(rec.body.as_bytes());
        hasher.update(b"\0");
    }
    format!("{:x}", hasher.finalize())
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

fn global_sync_record_from_row(row: &Row<'_>) -> rusqlite::Result<GlobalSnippetSyncRecord> {
    let pinned_i: i64 = row.get(3)?;
    let sort_order: i64 = row.get(4)?;
    let revision: i64 = row.get(5)?;
    let use_count: i64 = row.get(6)?;
    let last_used_at: i64 = row.get(7)?;
    let created_at: i64 = row.get(8)?;
    let updated_at: i64 = row.get(9)?;
    let deleted_at: i64 = row.get(10)?;
    Ok(GlobalSnippetSyncRecord {
        id: row.get(0)?,
        title: row.get(1)?,
        body: row.get(2)?,
        pinned: pinned_i != 0,
        sort_order,
        revision: revision.max(1) as u64,
        use_count: use_count.max(0) as u64,
        last_used_at: last_used_at.max(0) as u64,
        created_at: created_at.max(0) as u64,
        updated_at: updated_at.max(0) as u64,
        deleted_at: deleted_at.max(0) as u64,
        origin_host_id: row.get(11)?,
    })
}

impl Db<'_> {
    pub fn list_prompt_snippets(&self, limit: usize) -> Result<Vec<PromptSnippet>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, scope, project_id, title, body, pinned, sort_order, revision, use_count, last_used_at, created_at, updated_at \
             FROM prompt_snippets \
             WHERE deleted_at = 0 \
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
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM prompt_snippets WHERE deleted_at = 0",
            [],
            |r| r.get(0),
        )?;
        Ok(count.max(0) as usize)
    }

    /// Total UTF-8 byte size (`title.len() + body.len()`) across all live prompt snippets,
    /// optionally excluding one snippet ID (used when validating `snippet.update`).
    pub fn total_prompt_snippets_bytes(&self, exclude_id: Option<&str>) -> Result<usize> {
        let total: i64 = match exclude_id {
            Some(id) => self.conn.query_row(
                "SELECT COALESCE(SUM(LENGTH(CAST(title AS BLOB)) + LENGTH(CAST(body AS BLOB))), 0) \
                 FROM prompt_snippets WHERE deleted_at = 0 AND id != ?1",
                [id],
                |r| r.get(0),
            )?,
            None => self.conn.query_row(
                "SELECT COALESCE(SUM(LENGTH(CAST(title AS BLOB)) + LENGTH(CAST(body AS BLOB))), 0) \
                 FROM prompt_snippets WHERE deleted_at = 0",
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
                 FROM prompt_snippets WHERE id = ?1 AND deleted_at = 0",
                [id],
                prompt_snippet_from_row,
            )
            .optional()
            .context("query prompt_snippet")
    }

    pub fn insert_prompt_snippet(
        &self,
        snippet: &PromptSnippet,
        origin_host_id: &str,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO prompt_snippets(id, scope, project_id, title, body, pinned, sort_order, revision, use_count, last_used_at, created_at, updated_at, deleted_at, origin_host_id) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 0, ?13)",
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
                origin_host_id,
            ],
        )?;
        Ok(())
    }

    pub fn update_prompt_snippet(
        &self,
        snippet: &PromptSnippet,
        origin_host_id: &str,
    ) -> Result<bool> {
        let changed = self.conn.execute(
            "UPDATE prompt_snippets \
             SET scope = ?2, project_id = ?3, title = ?4, body = ?5, pinned = ?6, \
                 sort_order = ?7, revision = ?8, updated_at = ?9, origin_host_id = ?10 \
             WHERE id = ?1 AND deleted_at = 0",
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
                origin_host_id,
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
             WHERE id = ?1 AND deleted_at = 0",
            params![id, now_ms as i64],
        )?;
        Ok(changed > 0)
    }

    /// Deletes a live prompt snippet:
    /// - `global` snippets write a tombstone (`deleted_at = max(now_ms, updated_at, 1)`) and clear
    ///   title/body so tombstones propagate across hosts without consuming byte quota.
    /// - `project` snippets are hard-deleted immediately.
    pub fn delete_prompt_snippet(
        &self,
        id: &str,
        now_ms: u64,
        origin_host_id: &str,
    ) -> Result<bool> {
        let Some(existing) = self.get_prompt_snippet(id)? else {
            return Ok(false);
        };
        match existing.scope {
            PromptSnippetScope::Global => {
                let delete_ts = now_ms.max(existing.updated_at).max(1);
                let next_rev = existing.revision.saturating_add(1);
                let changed = self.conn.execute(
                    "UPDATE prompt_snippets \
                     SET title = '', body = '', pinned = 0, sort_order = 0, \
                         revision = ?2, deleted_at = ?3, origin_host_id = ?4 \
                     WHERE id = ?1 AND scope = 'global' AND deleted_at = 0",
                    params![id, next_rev as i64, delete_ts as i64, origin_host_id],
                )?;
                if changed > 0 {
                    // Keep standalone tombstone growth bounded below `MAX_GLOBAL_SNIPPET_TOMBSTONES`,
                    // always retaining the built-in starter snippet tombstone.
                    self.conn.execute(
                        "DELETE FROM prompt_snippets \
                         WHERE scope = 'global' AND deleted_at > 0 AND id != ?1 \
                           AND id NOT IN ( \
                               SELECT id FROM prompt_snippets \
                               WHERE scope = 'global' AND deleted_at > 0 \
                               ORDER BY (id = ?1) DESC, deleted_at DESC, id ASC \
                               LIMIT ?2 \
                           )",
                        params![
                            STARTER_MINE_HISTORY_SNIPPET_ID,
                            MAX_GLOBAL_SNIPPET_TOMBSTONES as i64,
                        ],
                    )?;
                }
                Ok(changed > 0)
            }
            PromptSnippetScope::Project => {
                let changed = self
                    .conn
                    .execute("DELETE FROM prompt_snippets WHERE id = ?1", [id])?;
                Ok(changed > 0)
            }
        }
    }

    /// Lists all `scope = 'global'` snippet records (both live and tombstones) in deterministic
    /// `id ASC` order for `snippet.global.sync` and fingerprint computation.
    pub fn list_global_snippet_sync_records(&self) -> Result<Vec<GlobalSnippetSyncRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, title, body, pinned, sort_order, revision, use_count, last_used_at, \
                    created_at, updated_at, deleted_at, origin_host_id \
             FROM prompt_snippets \
             WHERE scope = 'global' \
             ORDER BY id ASC",
        )?;
        let rows = stmt.query_map([], global_sync_record_from_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn global_snippets_fingerprint(&self) -> Result<String> {
        let records = self.list_global_snippet_sync_records()?;
        Ok(global_snippets_fingerprint_from_records(&records))
    }

    /// Merges remote `scope = 'global'` records into local SQLite using deterministic CRDT
    /// (LWW + tombstone + monotone usage counters) while enforcing global count/byte ceilings.
    pub fn merge_global_prompt_snippets(
        &self,
        remote: &[GlobalSnippetSyncRecord],
    ) -> Result<GlobalSnippetMergeOutcome> {
        let local = self.list_global_snippet_sync_records()?;
        let local_by_id: BTreeMap<&str, &GlobalSnippetSyncRecord> =
            local.iter().map(|r| (r.id.as_str(), r)).collect();

        // Guard against any hypothetical ID collision with a local project-scoped snippet.
        let mut project_ids = BTreeSet::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT id FROM prompt_snippets WHERE scope = 'project'")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for row in rows {
                project_ids.insert(row?);
            }
        }
        let filtered_remote: Vec<GlobalSnippetSyncRecord> = remote
            .iter()
            .filter(|r| !project_ids.contains(&r.id))
            .cloned()
            .collect();

        let merged = merge_global_prompt_snippets_pure(&local, &filtered_remote);
        let merged_ids: BTreeSet<&str> = merged.iter().map(|r| r.id.as_str()).collect();

        let mut applied = 0usize;
        for old in &local {
            if !merged_ids.contains(old.id.as_str()) {
                let deleted = self.conn.execute(
                    "DELETE FROM prompt_snippets WHERE id = ?1 AND scope = 'global'",
                    [&old.id],
                )?;
                applied += deleted;
            }
        }

        for rec in &merged {
            if local_by_id.get(rec.id.as_str()).copied() == Some(rec) {
                continue;
            }
            let changed = self.conn.execute(
                "INSERT INTO prompt_snippets(\
                    id, scope, project_id, title, body, pinned, sort_order, revision, \
                    use_count, last_used_at, created_at, updated_at, deleted_at, origin_host_id\
                 ) VALUES (?1, 'global', NULL, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12) \
                 ON CONFLICT(id) DO UPDATE SET \
                    title = excluded.title, \
                    body = excluded.body, \
                    pinned = excluded.pinned, \
                    sort_order = excluded.sort_order, \
                    revision = excluded.revision, \
                    use_count = excluded.use_count, \
                    last_used_at = excluded.last_used_at, \
                    created_at = excluded.created_at, \
                    updated_at = excluded.updated_at, \
                    deleted_at = excluded.deleted_at, \
                    origin_host_id = excluded.origin_host_id \
                 WHERE prompt_snippets.scope = 'global'",
                params![
                    rec.id,
                    rec.title,
                    rec.body,
                    if rec.pinned { 1_i64 } else { 0_i64 },
                    rec.sort_order,
                    rec.revision.max(1) as i64,
                    rec.use_count as i64,
                    rec.last_used_at as i64,
                    rec.created_at as i64,
                    rec.updated_at as i64,
                    rec.deleted_at as i64,
                    rec.origin_host_id,
                ],
            )?;
            applied += changed;
        }

        let fingerprint = global_snippets_fingerprint_from_records(&merged);
        Ok(GlobalSnippetMergeOutcome {
            applied,
            fingerprint,
            records: merged,
        })
    }
}
