use crate::AppServer;
use anyhow::{Result, bail, ensure};
use canban_storage::snippets::{MAX_PROMPT_SNIPPETS_TOTAL_BYTES, prompt_snippet_bytes};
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
            db.insert_prompt_snippet(&snippet)?;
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
            snippet.updated_at = now;
            db.update_prompt_snippet(&snippet)?;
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

        self.mutate("snippet.delete", &p, |db| {
            let existing = db.get_prompt_snippet(&id)?;
            let next_rev = existing
                .as_ref()
                .map(|s| s.revision.saturating_add(1))
                .unwrap_or(1);
            let deleted = db.delete_prompt_snippet(&id)?;
            Ok(json!({
                "id": id,
                "deleted": deleted,
                "revision": next_rev,
            }))
        })
    }
}
