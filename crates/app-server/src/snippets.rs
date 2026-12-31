use crate::AppServer;
use anyhow::{Context, Result, bail, ensure};
use canban_storage::snippets::{
    GlobalSnippetSyncRecord, MAX_GLOBAL_SNIPPET_SYNC_RECORDS, MAX_PROMPT_SNIPPETS_TOTAL_BYTES,
    prompt_snippet_bytes,
};
use canban_types::{
    MAX_PROMPT_SNIPPET_BODY_CHARS, MAX_PROMPT_SNIPPET_TITLE_CHARS, MAX_PROMPT_SNIPPETS, Project,
    PromptSnippet, PromptSnippetScope,
};
use serde_json::{Value, json};

fn validate_title(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "snippet title must not be empty");
    ensure!(
        trimmed.chars().count() <= MAX_PROMPT_SNIPPET_TITLE_CHARS,
        "snippet title exceeds {MAX_PROMPT_SNIPPET_TITLE_CHARS} characters"
    );
    Ok(trimmed.to_owned())
}

fn validate_body(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "snippet body must not be empty");
    ensure!(
        trimmed.chars().count() <= MAX_PROMPT_SNIPPET_BODY_CHARS,
        "snippet body exceeds {MAX_PROMPT_SNIPPET_BODY_CHARS} characters"
    );
    Ok(trimmed.to_owned())
}

impl AppServer {
    pub(crate) fn snippet_call(&self, method: &str, p: Value) -> Result<Value> {
        match method {
            "snippet.list" => self.snippet_list_rpc(p),
            "snippet.create" => self.snippet_create_rpc(p),
            "snippet.update" => self.snippet_update_rpc(p),
            "snippet.record_use" => self.snippet_record_use_rpc(p),
            "snippet.delete" => self.snippet_delete_rpc(p),
            "snippet.global.sync" => self.snippet_global_sync_rpc(p),
            other => bail!("unknown snippet method '{other}'"),
        }
    }

    fn snippet_list_rpc(&self, p: Value) -> Result<Value> {
        let project_filter = p["project_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let scope_filter = match p["scope"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => Some(
                PromptSnippetScope::parse(raw)
                    .ok_or_else(|| anyhow::anyhow!("invalid snippet scope '{raw}'"))?,
            ),
            None => None,
        };
        let snippets = {
            let store = self.store.lock().unwrap();
            let all = store.db().list_prompt_snippets(MAX_PROMPT_SNIPPETS)?;
            all.into_iter()
                .filter(|s| {
                    let scope_ok = scope_filter.is_none_or(|sf| s.scope == sf);
                    let project_ok = match project_filter.as_deref() {
                        Some(pid) => {
                            s.scope == PromptSnippetScope::Global
                                || s.project_id.as_deref() == Some(pid)
                        }
                        None => true,
                    };
                    scope_ok && project_ok
                })
                .collect::<Vec<_>>()
        };
        Ok(json!({ "snippets": snippets }))
    }

    fn snippet_create_rpc(&self, p: Value) -> Result<Value> {
        let scope_raw = p["scope"].as_str().unwrap_or("global");
        let scope = PromptSnippetScope::parse(scope_raw)
            .ok_or_else(|| anyhow::anyhow!("invalid snippet scope '{scope_raw}'"))?;
        let project_id = p["project_id"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let project_id = match scope {
            PromptSnippetScope::Global => None,
            PromptSnippetScope::Project => {
                let pid = project_id.ok_or_else(|| {
                    anyhow::anyhow!("project_id is required for project-scoped snippets")
                })?;
                Some(pid)
            }
        };
        let title = validate_title(p["title"].as_str().unwrap_or(""))?;
        let body = validate_body(p["body"].as_str().unwrap_or(""))?;
        let pinned = p["pinned"].as_bool().unwrap_or(false);
        let sort_order = p["sort_order"].as_i64().unwrap_or(0);
        let now = self.now_ms();
        let id = format!("snip-{}", self.next_id());

        self.mutate("snippet.create", &p, |db| {
            let count = db.count_prompt_snippets()?;
            ensure!(
                count < MAX_PROMPT_SNIPPETS,
                "prompt snippet limit ({MAX_PROMPT_SNIPPETS}) reached"
            );
            let current_bytes = db.total_prompt_snippets_bytes(None)?;
            let next_bytes = current_bytes.saturating_add(prompt_snippet_bytes(&title, &body));
            ensure!(
                next_bytes <= MAX_PROMPT_SNIPPETS_TOTAL_BYTES,
                "prompt snippets total size ({next_bytes} bytes) exceeds limit ({MAX_PROMPT_SNIPPETS_TOTAL_BYTES} bytes)"
            );
            if let Some(pid) = project_id.as_deref() {
                db.get::<Project>(pid)
                    .map_err(|_| anyhow::anyhow!("project '{pid}' not found"))?;
            }
            let snippet = PromptSnippet {
                id: id.clone(),
                scope,
                project_id: project_id.clone(),
                title: title.clone(),
                body: body.clone(),
                pinned,
                sort_order,
                revision: 1,
                use_count: 0,
                last_used_at: 0,
                created_at: now,
                updated_at: now,
            };
            db.insert_prompt_snippet(&snippet, self.server_id())?;
            Ok(json!({
                "snippet": snippet,
                "revision": snippet.revision,
            }))
        })
    }

    fn snippet_update_rpc(&self, p: Value) -> Result<Value> {
        let id = p["id"]
            .as_str()
            .or_else(|| p["snippet_id"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("snippet id is required"))?
            .to_owned();
        let expected_revision = p["expected_revision"].as_u64();
        let now = self.now_ms();

        self.mutate("snippet.update", &p, |db| {
            let mut snippet = db
                .get_prompt_snippet(&id)?
                .ok_or_else(|| anyhow::anyhow!("snippet '{id}' not found"))?;
            if let Some(exp) = expected_revision {
                ensure!(
                    snippet.revision == exp,
                    "snippet '{id}' revision conflict: expected {exp}, actual {}",
                    snippet.revision
                );
            }
            if let Some(title_raw) = p["title"].as_str() {
                snippet.title = validate_title(title_raw)?;
            }
            if let Some(body_raw) = p["body"].as_str() {
                snippet.body = validate_body(body_raw)?;
            }
            if let Some(pinned) = p["pinned"].as_bool() {
                snippet.pinned = pinned;
            }
            if let Some(sort_order) = p["sort_order"].as_i64() {
                snippet.sort_order = sort_order;
            }
            if let Some(scope_raw) = p["scope"].as_str() {
                let new_scope = PromptSnippetScope::parse(scope_raw)
                    .ok_or_else(|| anyhow::anyhow!("invalid snippet scope '{scope_raw}'"))?;
                ensure!(
                    !(snippet.scope == PromptSnippetScope::Global
                        && new_scope == PromptSnippetScope::Project),
                    "cannot demote a synced global snippet to project scope in place; delete and recreate as project-scoped"
                );
                snippet.scope = new_scope;
            }
            if p.get("project_id").is_some() {
                snippet.project_id = p["project_id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
            }
            match snippet.scope {
                PromptSnippetScope::Global => {
                    snippet.project_id = None;
                }
                PromptSnippetScope::Project => {
                    let pid = snippet.project_id.as_deref().ok_or_else(|| {
                        anyhow::anyhow!("project_id is required for project-scoped snippets")
                    })?;
                    db.get::<Project>(pid)
                        .map_err(|_| anyhow::anyhow!("project '{pid}' not found"))?;
                }
            }
            let other_bytes = db.total_prompt_snippets_bytes(Some(&id))?;
            let next_bytes =
                other_bytes.saturating_add(prompt_snippet_bytes(&snippet.title, &snippet.body));
            ensure!(
                next_bytes <= MAX_PROMPT_SNIPPETS_TOTAL_BYTES,
                "prompt snippets total size ({next_bytes} bytes) exceeds limit ({MAX_PROMPT_SNIPPETS_TOTAL_BYTES} bytes)"
            );
            snippet.revision = snippet.revision.saturating_add(1);
            snippet.updated_at = now.max(snippet.updated_at.saturating_add(1));
            db.update_prompt_snippet(&snippet, self.server_id())?;
            Ok(json!({
                "snippet": snippet,
                "revision": snippet.revision,
            }))
        })
    }

    fn snippet_record_use_rpc(&self, p: Value) -> Result<Value> {
        let id = p["id"]
            .as_str()
            .or_else(|| p["snippet_id"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("snippet id is required"))?
            .to_owned();
        let now = self.now_ms();

        self.mutate("snippet.record_use", &p, |db| {
            let recorded = db.record_prompt_snippet_use(&id, now)?;
            let snippet = db.get_prompt_snippet(&id)?;
            Ok(json!({
                "id": id,
                "recorded": recorded,
                "snippet": snippet,
            }))
        })
    }

    fn snippet_delete_rpc(&self, p: Value) -> Result<Value> {
        let id = p["id"]
            .as_str()
            .or_else(|| p["snippet_id"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("snippet id is required"))?
            .to_owned();

        let now = self.now_ms();
        let origin_host_id = self.server_id().to_owned();

        self.mutate("snippet.delete", &p, |db| {
            let existing = db.get_prompt_snippet(&id)?;
            let next_rev = existing
                .as_ref()
                .map(|s| s.revision.saturating_add(1))
                .unwrap_or(1);
            let deleted = db.delete_prompt_snippet(&id, now, &origin_host_id)?;
            Ok(json!({
                "id": id,
                "deleted": deleted,
                "revision": next_rev,
            }))
        })
    }

    fn snippet_global_sync_rpc(&self, p: Value) -> Result<Value> {
        let caller_fp = p["fingerprint"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        // Fast path: when the caller's fingerprint matches our current global snippet state,
        // return `{ matched: true }` with 0 record bytes and no write transaction.
        let local_fp = {
            let store = self.store.lock().unwrap();
            store.db().global_snippets_fingerprint()?
        };
        if caller_fp.as_deref() == Some(local_fp.as_str()) {
            return Ok(json!({
                "matched": true,
                "fingerprint": local_fp,
            }));
        }

        // Probe-only request (no `records` field): return current server records so caller can merge.
        let Some(raw_records) = p.get("records").filter(|v| !v.is_null()) else {
            let (fingerprint, records) = {
                let store = self.store.lock().unwrap();
                let db = store.db();
                let records = db.list_global_snippet_sync_records()?;
                let fingerprint =
                    canban_storage::snippets::global_snippets_fingerprint_from_records(&records);
                (fingerprint, records)
            };
            return Ok(json!({
                "matched": false,
                "applied": 0,
                "fingerprint": fingerprint,
                "records": records,
            }));
        };

        let incoming_raw: Vec<GlobalSnippetSyncRecord> =
            serde_json::from_value(raw_records.clone())
                .context("Invalid global snippet sync records payload")?;
        ensure!(
            incoming_raw.len() <= MAX_GLOBAL_SNIPPET_SYNC_RECORDS,
            "global snippet sync payload exceeds maximum {MAX_GLOBAL_SNIPPET_SYNC_RECORDS} records"
        );
        let mut incoming = Vec::with_capacity(incoming_raw.len());
        for rec in incoming_raw {
            incoming.push(rec.validate_and_normalize()?);
        }

        let outcome = self.store.lock().unwrap().write(|db| {
            // Re-check fingerprint inside the write transaction in case a concurrent write
            // just converged to the caller's fingerprint.
            let current_fp = db.global_snippets_fingerprint()?;
            if caller_fp.as_deref() == Some(current_fp.as_str()) {
                return Ok(None);
            }
            db.merge_global_prompt_snippets(&incoming).map(Some)
        })?;

        let Some(outcome) = outcome else {
            return Ok(json!({
                "matched": true,
                "fingerprint": caller_fp.unwrap_or(local_fp),
            }));
        };

        if outcome.applied > 0 {
            self.emit("application", None);
        }

        Ok(json!({
            "matched": false,
            "applied": outcome.applied,
            "fingerprint": outcome.fingerprint,
            "records": outcome.records,
        }))
    }
}
