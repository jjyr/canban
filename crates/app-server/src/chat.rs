//! Chat thread/message RPCs (`chat.*`) and atomic CAS PendingAction RPCs (`action.*`).

use super::*;
use crate::acp_runtime::SessionTurnRequest;
use canban_acp::AcpContentBlock;
use canban_bots::{
    ChatContentPart, ChatMessage, ChatMessageStatus, ChatSenderKind, EmbedField,
    PendingActionStatus, ResourceRef, RichEmbed, SourceTrust, ThreadOwner,
};
use canban_storage::ResolvePendingActionOutcome;
use serde::Deserialize;

/// Maximum decoded image payload size per attachment (8 MiB).
const MAX_CHAT_IMAGE_BYTES: usize = 8 * 1024 * 1024;
/// Maximum base64-encoded length corresponding to `MAX_CHAT_IMAGE_BYTES`.
const MAX_CHAT_IMAGE_BASE64_LEN: usize = (MAX_CHAT_IMAGE_BYTES / 3 + 2) * 4;

pub(crate) fn build_default_bot_thread(
    bot: &canban_bots::Bot,
    now_ms: u64,
) -> canban_bots::ChatThread {
    let is_main = bot.is_main();
    canban_bots::ChatThread {
        id: if is_main {
            canban_bots::MAIN_THREAD_ID.to_owned()
        } else {
            canban_bots::bot_thread_id(&bot.id)
        },
        owner: ThreadOwner::Bot {
            bot_id: bot.id.clone(),
        },
        scope_id: bot.scope_id.clone(),
        bot_id: Some(bot.id.clone()),
        title: bot.name.clone(),
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: is_main,
        last_message_at: now_ms,
        last_sequence: 0,
        archived: false,
        external_channel: None,
        selected_worktree_path: None,
        created_at: now_ms,
    }
}

pub(crate) fn build_default_card_thread(
    thread_id: &str,
    card: &Card,
    now_ms: u64,
) -> canban_bots::ChatThread {
    canban_bots::ChatThread {
        id: thread_id.to_owned(),
        owner: ThreadOwner::Resource(canban_bots::ResourceRef::new(
            "card",
            card.id.clone(),
            Some(card.project_id.clone()),
        )),
        scope_id: Some(card.project_id.clone()),
        bot_id: None,
        title: card.title.clone(),
        acp_agent: None,
        acp_model: None,
        reasoning_effort: None,
        orchestrator: None,
        pinned: false,
        last_message_at: now_ms,
        last_sequence: 0,
        archived: false,
        external_channel: None,
        selected_worktree_path: None,
        created_at: now_ms,
    }
}

#[derive(Deserialize)]
struct ChatImageInput {
    #[serde(default)]
    name: String,
    mime_type: String,
    data_base64: String,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
}

fn validate_chat_image(
    name: &str,
    mime_type: &str,
    data_base64: &str,
) -> Result<(String, String, String)> {
    let mime = mime_type.trim();
    ensure!(
        !mime.is_empty() && mime.to_ascii_lowercase().starts_with("image/"),
        "Image mime_type must be non-empty and start with 'image/'"
    );
    let data = data_base64.trim();
    ensure!(!data.is_empty(), "Image data_base64 cannot be empty");
    let padding = data.bytes().rev().take(2).filter(|&b| b == b'=').count();
    let estimated_bytes = (data.len() / 4).saturating_mul(3).saturating_sub(padding);
    ensure!(
        estimated_bytes <= MAX_CHAT_IMAGE_BYTES && data.len() <= MAX_CHAT_IMAGE_BASE64_LEN,
        "Image payload exceeds maximum allowed size of 8 MiB"
    );
    let clean_name = if name.trim().is_empty() {
        "image".to_owned()
    } else {
        name.trim().to_owned()
    };
    Ok((clean_name, mime.to_owned(), data.to_owned()))
}

fn parse_chat_message_parts(
    p: &Value,
) -> Result<(String, Vec<ChatContentPart>, Vec<AcpContentBlock>)> {
    let text = p
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let explicit_parts: Option<Vec<ChatContentPart>> = match p.get("parts") {
        Some(v) if !v.is_null() => Some(serde_json::from_value(v.clone())?),
        _ => None,
    };
    let explicit_images: Vec<ChatImageInput> = match p.get("images") {
        Some(v) if !v.is_null() => serde_json::from_value(v.clone()).context(
            "images must be an array of { name?, mime_type, data_base64, width?, height? }",
        )?,
        _ => Vec::new(),
    };

    let mut parts = match explicit_parts {
        Some(raw_parts) if !raw_parts.is_empty() => {
            let mut validated = Vec::with_capacity(raw_parts.len());
            for part in raw_parts {
                match part {
                    ChatContentPart::Image {
                        name,
                        mime_type,
                        data_base64,
                        width,
                        height,
                    } => {
                        let (clean_name, clean_mime, clean_data) =
                            validate_chat_image(&name, &mime_type, &data_base64)?;
                        validated.push(ChatContentPart::Image {
                            name: clean_name,
                            mime_type: clean_mime,
                            data_base64: clean_data,
                            width,
                            height,
                        });
                    }
                    other => validated.push(other),
                }
            }
            validated
        }
        _ => {
            if !text.trim().is_empty() {
                vec![ChatContentPart::Text { text: text.clone() }]
            } else {
                Vec::new()
            }
        }
    };

    for img in explicit_images {
        let (clean_name, clean_mime, clean_data) =
            validate_chat_image(&img.name, &img.mime_type, &img.data_base64)?;
        parts.push(ChatContentPart::Image {
            name: clean_name,
            mime_type: clean_mime,
            data_base64: clean_data,
            width: img.width,
            height: img.height,
        });
    }

    ensure!(
        !parts.is_empty(),
        "Either non-empty text, parts, or images is required"
    );

    let mut prompt_blocks = Vec::new();
    for part in &parts {
        match part {
            ChatContentPart::Text { text: t } if !t.trim().is_empty() => {
                prompt_blocks.push(AcpContentBlock::text(t.clone()));
            }
            ChatContentPart::Image {
                mime_type,
                data_base64,
                ..
            } => {
                prompt_blocks.push(AcpContentBlock::image(
                    mime_type.clone(),
                    data_base64.clone(),
                ));
            }
            _ => {}
        }
    }

    Ok((text, parts, prompt_blocks))
}

fn derive_conversation_title(body: &str) -> Option<String> {
    let first_line = body.lines().map(str::trim).find(|line| !line.is_empty())?;
    let truncated: String = first_line.chars().take(60).collect();
    let trimmed = truncated.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn derive_promoted_card_title(body: &str) -> String {
    let first_line = body
        .lines()
        .map(str::trim)
        .map(|line| line.trim_start_matches(['#', '>', '-', '*', ' ']).trim())
        .find(|line| !line.is_empty())
        .unwrap_or("Promoted from chat");
    let mut out = String::new();
    for ch in first_line.chars().take(120) {
        out.push(ch);
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        "Promoted from chat".to_owned()
    } else {
        trimmed.to_owned()
    }
}

impl AppServer {
    pub(super) fn chat_thread_create_rpc(&self, p: Value) -> Result<Value> {
        let raw_project_id = p
            .get("project_id")
            .or_else(|| p.get("scope_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let title = p
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("New conversation")
            .to_owned();
        let cfg = self.config();
        let acp_agent = p
            .get("acp_agent")
            .and_then(Value::as_str)
            .and_then(|s| crate::bots::normalize_acp_agent_from_input(s, &cfg));
        let acp_model = p
            .get("acp_model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let reasoning_effort = match p.get("reasoning_effort") {
            Some(v) => crate::bots::parse_reasoning_effort_param(v)?,
            None => None,
        };
        let orchestrator = match p.get("orchestrator") {
            Some(v) => crate::bots::parse_orchestrator_param(v)?,
            None => None,
        };
        let orchestrator = if p.get("orchestrator").is_none()
            && !acp_model
                .as_deref()
                .is_some_and(canban_bots::is_orchestrator_model_id)
        {
            None
        } else {
            orchestrator
        };
        let requested_thread_id = p
            .get("thread_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let now_ms = self.now_ms();
        let archived_requested = p.get("archived").and_then(Value::as_bool);
        let (thread, created) = self.store.lock().unwrap().write_topic("chat", |db| {
            let project_id = match raw_project_id.as_deref() {
                None => GLOBAL_PROJECT_ID.to_owned(),
                Some(raw) if is_global_project_id(raw) => GLOBAL_PROJECT_ID.to_owned(),
                Some(raw) => super::resolve_project_id(db, raw)?,
            };
            let (conv_id, thread_id) = if let Some(ref raw_tid) = requested_thread_id {
                let raw_conv = raw_tid.strip_prefix("thread:").unwrap_or(raw_tid);
                ensure!(
                    raw_conv.starts_with("conv-") && canban_types::is_valid_client_id(raw_conv),
                    "Invalid client thread_id: {raw_tid}"
                );
                let tid = format!("thread:{raw_conv}");
                if let Some(existing) = db.get_chat_thread(&tid)? {
                    return Ok((existing, false));
                }
                (raw_conv.to_owned(), tid)
            } else {
                let conv_id = format!("conv-{}", self.next_id());
                let tid = format!("thread:{conv_id}");
                (conv_id, tid)
            };
            let thread = canban_bots::ChatThread {
                id: thread_id,
                owner: ThreadOwner::conversation(conv_id, project_id.clone()),
                scope_id: Some(project_id),
                bot_id: None,
                title,
                acp_agent,
                acp_model,
                reasoning_effort,
                orchestrator,
                pinned: false,
                last_message_at: now_ms,
                last_sequence: 0,
                archived: false,
                external_channel: None,
                selected_worktree_path: None,
                created_at: now_ms,
            };
            db.save_chat_thread(&thread)?;
            Ok((thread, true))
        })?;
        if created
            && archived_requested == Some(true)
            && (matches!(
                &thread.owner,
                canban_bots::ThreadOwner::Resource(r) if r.kind == "merge_batch"
            ) || thread.id.starts_with("thread:merge_batch:"))
        {
            let _ = self.cancel_batch_from_thread_close(&thread.id);
        }
        Ok(json!({
            "thread": thread,
            "created": created,
            "idempotent": !created,
        }))
    }

    pub(super) fn chat_thread_update_rpc(&self, p: Value) -> Result<Value> {
        let thread_id = crate::bots::canonical_thread_id(strp(&p, "thread_id")?).to_owned();
        let thread_lock = self.acp_runtime.thread_lock(&thread_id);
        let _thread_guard = thread_lock.lock().unwrap();
        let cfg = self.config();
        let default_acp_agent = self.default_acp_agent();
        let now_ms = self.now_ms();
        let archived_requested = p.get("archived").and_then(Value::as_bool);
        let requested_worktree: Option<Option<String>> =
            if let Some(wt_val) = p.get("selected_worktree_path") {
                if wt_val.is_null() {
                    Some(None)
                } else if let Some(raw) = wt_val.as_str() {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        Some(None)
                    } else {
                        ensure!(
                            !std::path::Path::new(trimmed)
                                .components()
                                .any(|comp| matches!(comp, std::path::Component::ParentDir)),
                            "Worktree path cannot contain '..'"
                        );
                        Some(Some(trimmed.to_owned()))
                    }
                } else {
                    bail!("selected_worktree_path must be a string or null");
                }
            } else {
                None
            };

        // Validate and normalize `selected_worktree_path` OUTSIDE `store.lock()` when a live
        // `git worktree list` fallback is needed, keeping DB lock hold time minimal.
        let validated_worktree: Option<Option<String>> = match requested_worktree {
            None => None,
            Some(None) => Some(None),
            Some(Some(req_path)) => {
                let ops = self.ops();
                let pre = {
                    let store = self.store.lock().unwrap();
                    let db = store.db();
                    let existing_thread = db.get_chat_thread(&thread_id)?;
                    let card_id = thread_id
                        .strip_prefix("thread:card:")
                        .map(str::to_owned)
                        .or_else(|| {
                            existing_thread.as_ref().and_then(|t| match &t.owner {
                                ThreadOwner::Resource(r) if r.kind == "card" => Some(r.id.clone()),
                                _ => None,
                            })
                        });
                    let card_opt = card_id.as_deref().and_then(|cid| db.get::<Card>(cid).ok());
                    let project_id = card_opt
                        .as_ref()
                        .map(|c| c.project_id.clone())
                        .or_else(|| {
                            existing_thread.as_ref().and_then(|t| {
                                t.scope_id
                                    .clone()
                                    .or_else(|| t.owner.scope_id().map(str::to_owned))
                            })
                        })
                        .filter(|pid| {
                            !pid.trim().is_empty() && !canban_types::is_global_project_id(pid)
                        });
                    let project = project_id
                        .as_deref()
                        .and_then(|pid| db.get::<Project>(pid).ok());
                    let Some(project) = project else {
                        bail!("Thread '{thread_id}' is not scoped to a Project");
                    };
                    let default_path = card_opt
                        .as_ref()
                        .and_then(|c| {
                            c.workspace
                                .as_ref()
                                .map(|w| w.path.trim())
                                .filter(|s| !s.is_empty())
                                .or_else(|| {
                                    c.worktree
                                        .as_deref()
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                })
                        })
                        .unwrap_or(project.directory.as_str())
                        .to_owned();
                    let known_match = if ops.paths_match(&req_path, &project.directory) {
                        Some(project.directory.clone())
                    } else {
                        let managed: Vec<ManagedWorktree> = db
                            .list::<ManagedWorktree>()?
                            .into_iter()
                            .filter(|w| w.project_id == project.id)
                            .collect();
                        if let Some(m) = ops.find_matching_path(&req_path, &managed, |w| &w.path) {
                            Some(m.path.clone())
                        } else {
                            let cards: Vec<Card> = db
                                .list::<Card>()?
                                .into_iter()
                                .filter(|c| c.project_id == project.id && c.removed_at.is_none())
                                .collect();
                            cards.iter().find_map(|c| {
                                let p = c
                                    .workspace
                                    .as_ref()
                                    .map(|w| w.path.as_str())
                                    .filter(|s| !s.trim().is_empty())
                                    .or(c.worktree.as_deref())?;
                                ops.paths_match(&req_path, p).then(|| p.to_owned())
                            })
                        }
                    };
                    (project, default_path, known_match)
                };
                let (project, default_path, known_match) = pre;
                let canonical_path = if let Some(matched) = known_match {
                    matched
                } else {
                    let _permit = self.check();
                    let git_wts = ops.list_git_worktrees(Path::new(&project.directory));
                    ops.find_matching_path(&req_path, &git_wts, |w| &w.path)
                        .map(|gw| gw.path.clone())
                        .with_context(|| {
                            format!(
                                "Path '{req_path}' does not belong to any Git worktree of Project '{}'",
                                project.name
                            )
                        })?
                };
                // Normalize to `None` only when matching this thread's default checkout
                // (`card.worktree` for Task threads, `project.directory` for Project Conversations).
                if ops.paths_match(&canonical_path, &default_path) {
                    Some(None)
                } else {
                    Some(Some(canonical_path))
                }
            }
        };
        let thread = self.store.lock().unwrap().write_topic("chat", |db| {
            let mut thread = match db.get_chat_thread(&thread_id)? {
                Some(th) => th,
                None => {
                    if let Some(card_id) = thread_id.strip_prefix("thread:card:")
                        && let Ok(card) = db.get::<Card>(card_id)
                    {
                        build_default_card_thread(&thread_id, &card, now_ms)
                    } else if let Some(raw_bot_id) = thread_id.strip_prefix("thread:bot:")
                        && let Some(bot) = db.get_bot(crate::bots::canonical_bot_id(raw_bot_id))?
                    {
                        db.get_chat_thread_by_owner(&ThreadOwner::Bot {
                            bot_id: bot.id.clone(),
                        })?
                        .unwrap_or_else(|| build_default_bot_thread(&bot, now_ms))
                    } else {
                        anyhow::bail!("Chat thread not found: {thread_id}");
                    }
                }
            };
            let bot_default_agent = thread
                .bot_id
                .as_deref()
                .or(match &thread.owner {
                    ThreadOwner::Bot { bot_id } => Some(bot_id.as_str()),
                    _ => None,
                })
                .and_then(|bid| {
                    db.get_bot(crate::bots::canonical_bot_id(bid))
                        .ok()
                        .flatten()
                })
                .and_then(|b| {
                    let a = b.acp_agent.trim();
                    let raw = if !a.is_empty() {
                        a
                    } else if !canban_types::is_legacy_role_id(&b.profile_id) {
                        b.profile_id.trim()
                    } else {
                        ""
                    };
                    crate::bots::normalize_acp_agent_from_input(raw, &cfg)
                })
                .unwrap_or_else(|| default_acp_agent.clone());
            let prev_effective_agent = thread
                .acp_agent
                .as_deref()
                .and_then(|s| crate::bots::normalize_acp_agent_from_input(s, &cfg))
                .unwrap_or_else(|| bot_default_agent.clone());

            if let Some(title) = p.get("title").and_then(Value::as_str) {
                let trimmed = title.trim();
                ensure!(!trimmed.is_empty(), "Thread title cannot be empty");
                thread.title = trimmed.to_owned();
            }
            if let Some(archived) = p.get("archived").and_then(Value::as_bool) {
                ensure!(
                    !(archived && thread_id == canban_bots::MAIN_THREAD_ID),
                    "Cannot archive the main Bot thread"
                );
                thread.archived = archived;
            }
            if let Some(agent_val) = p.get("acp_agent") {
                if agent_val.is_null() {
                    thread.acp_agent = None;
                } else if let Some(s) = agent_val.as_str() {
                    thread.acp_agent = crate::bots::normalize_acp_agent_from_input(s, &cfg);
                }
            }
            let next_effective_agent = thread
                .acp_agent
                .as_deref()
                .and_then(|s| crate::bots::normalize_acp_agent_from_input(s, &cfg))
                .unwrap_or(bot_default_agent);
            let agent_changed = p.get("acp_agent").is_some()
                && !prev_effective_agent.eq_ignore_ascii_case(&next_effective_agent);
            if agent_changed {
                if p.get("acp_model").is_none() {
                    thread.acp_model = None;
                }
                if p.get("reasoning_effort").is_none() {
                    thread.reasoning_effort = None;
                }
                if p.get("orchestrator").is_none() {
                    thread.orchestrator = None;
                }
            }
            if let Some(model_val) = p.get("acp_model") {
                if model_val.is_null() {
                    thread.acp_model = None;
                } else if let Some(s) = model_val.as_str() {
                    let trimmed = s.trim();
                    thread.acp_model = (!trimmed.is_empty()).then(|| trimmed.to_owned());
                }
            }
            if let Some(effort_val) = p.get("reasoning_effort") {
                thread.reasoning_effort = crate::bots::parse_reasoning_effort_param(effort_val)?;
            }
            if let Some(orch_val) = p.get("orchestrator") {
                thread.orchestrator = crate::bots::parse_orchestrator_param(orch_val)?;
            } else if p.get("acp_model").is_some()
                && !thread
                    .acp_model
                    .as_deref()
                    .is_some_and(canban_bots::is_orchestrator_model_id)
            {
                thread.orchestrator = None;
            }
            if let Some(next_wt) = validated_worktree {
                thread.selected_worktree_path = next_wt;
            }
            db.save_chat_thread(&thread)?;
            if archived_requested == Some(true) {
                let _ = db.close_open_pending_actions_for_thread(&thread.id, now_ms)?;
            }
            Ok(thread)
        })?;
        if archived_requested == Some(true) {
            let _ = self.cancel_acp_turn_inner(&thread.id);
            self.evict_live_session(&thread.id);
        }
        drop(_thread_guard);
        if archived_requested == Some(true)
            && (matches!(
                &thread.owner,
                canban_bots::ThreadOwner::Resource(r) if r.kind == "merge_batch"
            ) || thread.id.starts_with("thread:merge_batch:"))
        {
            let _ = self.cancel_batch_from_thread_close(&thread.id);
        }
        Ok(json!({ "thread": thread }))
    }

    pub(super) fn chat_thread_delete_rpc(&self, p: Value) -> Result<Value> {
        let thread_id = crate::bots::canonical_thread_id(strp(&p, "thread_id")?).to_owned();
        ensure!(
            thread_id != canban_bots::MAIN_THREAD_ID,
            "Cannot delete the main Bot thread"
        );
        ensure!(
            !thread_id.starts_with("thread:card:"),
            "Only conversation threads can be deleted"
        );
        let (is_merge_batch, deleted) = {
            let thread_lock = self.acp_runtime.thread_lock(&thread_id);
            let _thread_guard = thread_lock.lock().unwrap();
            let existing = {
                let store = self.store.lock().unwrap();
                store.db().get_chat_thread(&thread_id)?
            };
            let is_merge_batch = if let Some(thread) = existing {
                let is_mb = matches!(
                    &thread.owner,
                    canban_bots::ThreadOwner::Resource(r) if r.kind == "merge_batch"
                ) || thread.id.starts_with("thread:merge_batch:");
                ensure!(
                    thread.owner.is_conversation() || is_mb,
                    "Only conversation threads can be deleted"
                );
                is_mb
            } else {
                return Ok(json!({
                    "deleted": false,
                    "thread_id": thread_id,
                }));
            };
            let _ = self.cancel_acp_turn_inner(&thread_id);
            self.evict_live_session(&thread_id);
            let deleted = self.store.lock().unwrap().write_topic("chat", |db| {
                let Some(thread) = db.get_chat_thread(&thread_id)? else {
                    return Ok(false);
                };
                let is_mb = matches!(
                    &thread.owner,
                    canban_bots::ThreadOwner::Resource(r) if r.kind == "merge_batch"
                ) || thread.id.starts_with("thread:merge_batch:");
                ensure!(
                    thread.owner.is_conversation() || is_mb,
                    "Only conversation threads can be deleted"
                );
                db.delete_chat_thread(&thread_id)
            })?;
            (is_merge_batch, deleted)
        };
        if is_merge_batch {
            let _ = self.cancel_batch_from_thread_close(&thread_id);
        }
        Ok(json!({
            "deleted": deleted,
            "thread_id": thread_id,
        }))
    }

    pub(super) fn chat_threads_list_rpc(&self, p: Value) -> Result<Value> {
        let limit = p.get("limit").and_then(Value::as_u64).unwrap_or(200) as usize;
        let include_archived = p
            .get("include_archived")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let scope_id = p
            .get("scope_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let bot_id = p
            .get("bot_id")
            .and_then(Value::as_str)
            .map(crate::bots::canonical_bot_id)
            .filter(|s| !s.is_empty());
        let store = self.store.lock().unwrap();
        let mut threads = store
            .db()
            .list_chat_thread_summaries_with_archived(limit, include_archived)?;
        if let Some(scope) = scope_id {
            threads.retain(|t| t.scope_id.as_deref() == Some(scope));
        }
        if let Some(bid) = bot_id {
            threads.retain(|t| t.bot_id.as_deref() == Some(bid));
        }
        Ok(json!({ "threads": threads }))
    }

    pub(super) fn chat_messages_list_rpc(&self, p: Value) -> Result<Value> {
        self.check_failpoint("chat.messages.list")?;
        let thread_id = crate::bots::canonical_thread_id(strp(&p, "thread_id")?);
        let before_sequence = p.get("before_sequence").and_then(Value::as_u64);
        let after_sequence = p.get("after_sequence").and_then(Value::as_u64);
        let limit = p.get("limit").and_then(Value::as_u64).unwrap_or(100) as usize;
        let max_bytes = p
            .get("max_bytes")
            .and_then(Value::as_u64)
            .map(|b| (b as usize).clamp(1024, 16 * 1024 * 1024));
        let store = self.store.lock().unwrap();
        let db = store.db();
        let thread = match db.get_chat_thread(thread_id)? {
            Some(th) => th,
            None => {
                if let Some(card_id) = thread_id.strip_prefix("thread:card:")
                    && let Ok(card) = db.get::<Card>(card_id)
                {
                    let synthetic = build_default_card_thread(thread_id, &card, card.created_at);
                    return Ok(json!({
                        "thread": synthetic,
                        "messages": [],
                        "read_cursor": Value::Null,
                        "has_more_before": false,
                        "oldest_sequence": Value::Null,
                        "truncated_by_bytes": false,
                    }));
                }
                if let Some(raw_bot_id) = thread_id.strip_prefix("thread:bot:")
                    && let Some(bot) = db.get_bot(crate::bots::canonical_bot_id(raw_bot_id))?
                {
                    if let Some(existing) = db.get_chat_thread_by_owner(&ThreadOwner::Bot {
                        bot_id: bot.id.clone(),
                    })? {
                        existing
                    } else {
                        let synthetic = build_default_bot_thread(&bot, bot.created_at);
                        return Ok(json!({
                            "thread": synthetic,
                            "messages": [],
                            "read_cursor": Value::Null,
                            "has_more_before": false,
                            "oldest_sequence": Value::Null,
                            "truncated_by_bytes": false,
                        }));
                    }
                } else {
                    anyhow::bail!("Chat thread not found: {thread_id}");
                }
            }
        };
        let page = db.list_chat_messages_page_bounded(
            &thread.id,
            before_sequence,
            after_sequence,
            limit,
            max_bytes,
        )?;
        let read_cursor = db.get_chat_read(&thread.id)?;
        let session_usage = self.active_session_token_usage_for_thread(&db, &thread.id)?;
        Ok(json!({
            "thread": thread,
            "messages": page.messages,
            "read_cursor": read_cursor,
            "session_usage": session_usage,
            "has_more_before": page.has_more_before,
            "oldest_sequence": page.oldest_sequence,
            "truncated_by_bytes": page.truncated_by_bytes,
        }))
    }

    pub(super) fn chat_session_usage_rpc(&self, p: Value) -> Result<Value> {
        let thread_id = crate::bots::canonical_thread_id(strp(&p, "thread_id")?);
        let store = self.store.lock().unwrap();
        let db = store.db();
        let session_usage = self.active_session_token_usage_for_thread(&db, thread_id)?;
        Ok(json!({
            "thread_id": thread_id,
            "session_usage": session_usage,
        }))
    }

    /// Idempotent `chat.send` using `(thread_id, client_request_key)` partial unique index.
    ///
    /// When `created == false` (duplicate `client_request_key`), returns the existing message
    /// without starting a second ACP turn.
    pub(super) fn chat_send_rpc(&self, p: Value) -> Result<Value> {
        self.chat_send_or_steer(p, false)
    }

    /// Atomic, idempotent `chat.steer`: if an ACP turn is active on `thread_id`, cancels it
    /// cleanly (marking partial assistant messages `interrupted` while preserving accumulated
    /// parts), persists the steering user message idempotently, and immediately launches the
    /// next ACP turn with the steering prompt (including any image blocks).
    ///
    /// If no turn is active, behaves cleanly like `chat.send`.
    /// On duplicate `client_request_key`, returns the existing message immediately without
    /// cancelling any active turn.
    pub(super) fn chat_steer_rpc(&self, p: Value) -> Result<Value> {
        self.chat_send_or_steer(p, true)
    }

    fn chat_send_or_steer(&self, p: Value, steer: bool) -> Result<Value> {
        let thread_id = crate::bots::canonical_thread_id(strp(&p, "thread_id")?).to_owned();
        let client_request_key = p
            .get("client_request_key")
            .or_else(|| p.get("request_key"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let (text, parts, prompt_blocks) = parse_chat_message_parts(&p)?;
        let sender_kind = p
            .get("sender_kind")
            .and_then(Value::as_str)
            .map(ChatSenderKind::from_str_lossy)
            .unwrap_or(ChatSenderKind::User);
        let sender_id = p
            .get("sender_id")
            .and_then(Value::as_str)
            .unwrap_or("user")
            .to_owned();
        let profile_override = p
            .get("runtime_id")
            .or_else(|| p.get("profile_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let bot_override = p
            .get("bot_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let source_trust = p
            .get("source_trust")
            .and_then(Value::as_str)
            .map(SourceTrust::from_str_lossy)
            .unwrap_or(SourceTrust::TrustedOwner);
        let trigger_turn = p
            .get("trigger_turn")
            .and_then(Value::as_bool)
            .unwrap_or(sender_kind == ChatSenderKind::User);
        let cwd_override = p
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let thread_lock = self.acp_runtime.thread_lock(&thread_id);
        let _thread_guard = thread_lock.lock().unwrap();

        // Check idempotency BEFORE cancelling (steer) or busy admission (send) so a replayed
        // `client_request_key` after a dropped ACK never interrupts an active turn or fails busy.
        if let Some(ref key) = client_request_key {
            let existing = self
                .store
                .lock()
                .unwrap()
                .db()
                .get_chat_message_by_request_key(&thread_id, key)?;
            if let Some(existing_msg) = existing {
                if steer {
                    return Ok(json!({
                        "message": existing_msg,
                        "created": false,
                        "idempotent": true,
                        "steered": false,
                        "cancelled_previous": false,
                        "assistant_message_id": Value::Null,
                    }));
                } else {
                    return Ok(json!({
                        "message": existing_msg,
                        "created": false,
                        "idempotent": true,
                        "assistant_message_id": Value::Null,
                    }));
                }
            }
        }

        if sender_kind == ChatSenderKind::User {
            self.on_autopilot_thread_human_message(&thread_id);
        }

        let spawn_ctx = if trigger_turn {
            self.self_weak
                .get()
                .and_then(std::sync::Weak::upgrade)
                .and_then(|srv| {
                    let handle = self.workers.runtime_handle.lock().unwrap().clone()?;
                    Some((srv, handle))
                })
        } else {
            None
        };

        // Native in-turn steer fast path (Codex `turn/steer` and `Agy` concurrent `session/prompt`
        // baton-handoff): if a live `RunningPrompt`/`SteeringNative` session supports native steer
        // with no open pending permissions and matches overrides, persist the user steering message
        // and inject it directly into the running turn without cancelling or respawning!
        if steer
            && trigger_turn
            && let Some((ref server_arc, ref handle)) = spawn_ctx
            && let Some(steer_claim) = self.try_claim_native_steer(
                &thread_id,
                bot_override.as_deref(),
                profile_override.as_deref(),
                cwd_override.as_deref(),
            )
        {
            let now_ms = self.now_ms();
            let config = self.config();
            let persist_res = self.store.lock().unwrap().write_topic("chat", |db| {
                let mut thread = match db.get_chat_thread(&thread_id)? {
                    Some(th) => th,
                    None => anyhow::bail!("Chat thread not found: {thread_id}"),
                };
                ensure!(
                    !thread.archived,
                    "409 Conflict: Chat thread '{}' is archived",
                    thread.id
                );
                let msg = ChatMessage {
                    id: format!("msg-{}", self.next_id()),
                    thread_id: thread.id.clone(),
                    sequence: 0,
                    client_request_key: client_request_key.clone(),
                    sender_kind,
                    sender_id: sender_id.clone(),
                    profile_id: profile_override.clone(),
                    external_sender: None,
                    parts: parts.clone(),
                    status: ChatMessageStatus::Completed,
                    created_at: now_ms,
                    updated_at: now_ms,
                };
                let (inserted, created) = db.append_chat_message(&msg)?;
                if created && sender_kind == ChatSenderKind::User {
                    let _ = db.mark_chat_read(&thread.id, inserted.sequence, now_ms);
                    if thread.owner.is_conversation()
                        && (thread.title.trim().is_empty()
                            || thread.title.trim() == "New conversation")
                    {
                        let title_source = if !text.trim().is_empty() {
                            text.as_str()
                        } else {
                            ""
                        };
                        let derived = derive_conversation_title(title_source).or_else(|| {
                            inserted
                                .preview_text(120)
                                .as_deref()
                                .and_then(derive_conversation_title)
                        });
                        if let Some(new_title) = derived {
                            thread.title = new_title;
                            db.save_chat_thread(&thread)?;
                        }
                    }
                }
                let bot_id_for_turn = if bot_override.is_none() && profile_override.is_some() {
                    None
                } else {
                    bot_override
                        .clone()
                        .or(thread.bot_id.clone())
                        .or(match &thread.owner {
                            ThreadOwner::Bot { bot_id } => Some(bot_id.clone()),
                            ThreadOwner::Resource(_) => None,
                        })
                };
                let _ = &config;
                Ok((inserted, created, bot_id_for_turn))
            });
            match persist_res {
                Ok((saved_msg, created, bot_id_for_turn)) => {
                    if created {
                        self.emit_chat_delta(&thread_id, &saved_msg);
                        let steer_blocks = if !prompt_blocks.is_empty() {
                            prompt_blocks.clone()
                        } else {
                            let prompt_text = if !text.trim().is_empty() {
                                text.clone()
                            } else {
                                saved_msg.preview_text(4000).unwrap_or_default()
                            };
                            vec![canban_acp::AcpContentBlock::text(prompt_text)]
                        };
                        let mut canban_meta = serde_json::Map::new();
                        canban_meta.insert("thread_id".to_owned(), json!(thread_id));
                        canban_meta.insert("trigger_message_id".to_owned(), json!(saved_msg.id));
                        if let Some(ref req_key) = saved_msg.client_request_key {
                            canban_meta.insert("client_request_key".to_owned(), json!(req_key));
                        }
                        let steer_params = canban_acp::AcpSessionSteerParams {
                            session_id: steer_claim.provider_session_id.clone(),
                            prompt: steer_blocks,
                            meta: Some(json!({ "canban": Value::Object(canban_meta) })),
                        };
                        let fallback_prompt_text = if !text.trim().is_empty() {
                            text.clone()
                        } else {
                            saved_msg.preview_text(4000).unwrap_or_default()
                        };
                        let fallback_turn_req = SessionTurnRequest {
                            thread_id: thread_id.clone(),
                            prompt_text: fallback_prompt_text,
                            prompt_blocks: prompt_blocks.clone(),
                            bot_id: bot_id_for_turn,
                            profile_id: profile_override.clone(),
                            cwd: cwd_override.clone(),
                            source_trust,
                            force_new_context: false,
                            extra_system_prompt: None,
                            workflow_run_id: None,
                            workflow_step_key: None,
                            workflow_visit: None,
                            card_id: None,
                            merge_batch_id: None,
                            trigger_message_id: Some(saved_msg.id.clone()),
                            client_request_key: saved_msg.client_request_key.clone(),
                        };
                        server_arc.spawn_native_steer_or_fallback(
                            handle.clone(),
                            thread_id.clone(),
                            steer_claim,
                            steer_params,
                            fallback_turn_req,
                        );
                        return Ok(json!({
                            "message": saved_msg,
                            "created": true,
                            "idempotent": false,
                            "steered": true,
                            "native_steer": true,
                            "cancelled_previous": false,
                            // Post-steer output rotates lazily onto a fresh assistant message
                            // (`sequence > saved_msg.sequence`) once the in-band `SteerBoundary`
                            // is crossed so cancel/reject/empty-steer paths create zero ghost rows.
                            "assistant_message_id": Value::Null,
                        }));
                    } else {
                        drop(steer_claim);
                        self.release_native_steer_claim(&thread_id);
                        return Ok(json!({
                            "message": saved_msg,
                            "created": false,
                            "idempotent": true,
                            "steered": false,
                            "native_steer": false,
                            "cancelled_previous": false,
                            "assistant_message_id": Value::Null,
                        }));
                    }
                }
                Err(err) => {
                    drop(steer_claim);
                    self.release_native_steer_claim(&thread_id);
                    return Err(err);
                }
            }
        }

        struct InheritedHooksGuard<'a> {
            server: &'a AppServer,
            hooks: Option<crate::acp_runtime::InheritedTurnHooks>,
        }
        impl Drop for InheritedHooksGuard<'_> {
            fn drop(&mut self) {
                if let Some(hooks) = self.hooks.take()
                    && !hooks.is_empty()
                {
                    self.server.fire_inherited_hooks_interrupted(hooks);
                }
            }
        }

        struct TurnSlotGuard<'a> {
            server: &'a AppServer,
            thread_id: String,
            armed: bool,
        }
        impl Drop for TurnSlotGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    self.server
                        .acp_runtime
                        .release_active_turn(&self.thread_id, "");
                }
            }
        }

        let mut cancelled_previous = false;
        let mut hooks_guard = InheritedHooksGuard {
            server: self,
            hooks: None,
        };
        let mut slot_guard: Option<TurnSlotGuard<'_>> = None;
        let mut cancel_token = None;

        if steer {
            if let Some(th) = self
                .store
                .lock()
                .unwrap()
                .db()
                .get_chat_thread(&thread_id)?
            {
                ensure!(
                    !th.archived,
                    "409 Conflict: Chat thread '{}' is archived",
                    th.id
                );
            }
            if trigger_turn && spawn_ctx.is_some() {
                // Ensure any card worktree exists BEFORE cancelling Turn 1 so the steer handoff
                // never stalls or opens a window before Turn 2 prepares.
                self.ensure_card_worktree_for_thread(&thread_id, cwd_override.as_deref());
                let (was_cancelled, hooks, token) = self.cancel_acp_turn_and_reserve_steer(
                    &thread_id,
                    bot_override
                        .as_deref()
                        .map(|b| crate::bots::canonical_bot_id(b).to_owned()),
                )?;
                cancelled_previous = was_cancelled;
                hooks_guard.hooks = (!hooks.is_empty()).then_some(hooks);
                slot_guard = Some(TurnSlotGuard {
                    server: self,
                    thread_id: thread_id.clone(),
                    armed: true,
                });
                cancel_token = Some(token);
                // Injectable DST concurrency seam: simulates a competing turn attempting to
                // acquire `active_turns[thread_id]` immediately after steer cancel. With atomic
                // steer slot reservation, the competitor is cleanly rejected as busy.
                if self
                    .check_failpoint("acp.steer.concurrent_competitor_after_cancel")
                    .is_err()
                    && self
                        .acp_runtime
                        .try_acquire_active_turn(
                            &thread_id,
                            crate::acp_runtime::TurnSlotScope::default(),
                        )
                        .is_ok()
                {
                    let _competitor_cleanup = TurnSlotGuard {
                        server: self,
                        thread_id: thread_id.clone(),
                        armed: true,
                    };
                    anyhow::bail!(
                        "Thread '{thread_id}' is busy (concurrent turn stole steer slot)"
                    );
                }
            } else {
                let (was_cancelled, hooks) = self.cancel_acp_turn_inner_mode(
                    &thread_id,
                    crate::acp_runtime::CancelMode::Cancel,
                )?;
                cancelled_previous = was_cancelled;
                hooks_guard.hooks = (!hooks.is_empty()).then_some(hooks);
            }
        }

        let inherited_wf_run = hooks_guard
            .hooks
            .as_ref()
            .and_then(|h| h.workflow.as_ref())
            .map(|w| w.workflow_run_id.clone());
        let inherited_wf_step = hooks_guard
            .hooks
            .as_ref()
            .and_then(|h| h.workflow.as_ref())
            .map(|w| w.workflow_step_key.clone());
        let inherited_wf_visit = hooks_guard
            .hooks
            .as_ref()
            .and_then(|h| h.workflow.as_ref())
            .and_then(|w| w.visit);
        let inherited_card_id = hooks_guard
            .hooks
            .as_ref()
            .and_then(|h| h.workflow.as_ref())
            .and_then(|w| w.card_id.clone());
        let inherited_batch_id = hooks_guard
            .hooks
            .as_ref()
            .and_then(|h| h.merge_batch.as_ref())
            .map(|m| m.batch_id.clone());
        let inherited_delegation_chain = hooks_guard
            .hooks
            .as_ref()
            .map(|h| h.delegation_chain.clone())
            .unwrap_or_default();

        if cancel_token.is_none() && spawn_ctx.is_some() {
            self.ensure_card_worktree_for_thread(&thread_id, cwd_override.as_deref());
            let token = self.acp_runtime.try_acquire_active_turn(
                &thread_id,
                crate::acp_runtime::TurnSlotScope {
                    bot_id: bot_override
                        .as_deref()
                        .map(|b| crate::bots::canonical_bot_id(b).to_owned()),
                    delegation_chain: inherited_delegation_chain,
                    workflow_run_id: inherited_wf_run.clone(),
                    workflow_step_key: inherited_wf_step.clone(),
                    card_id: inherited_card_id.clone(),
                },
            )?;
            slot_guard = Some(TurnSlotGuard {
                server: self,
                thread_id: thread_id.clone(),
                armed: true,
            });
            cancel_token = Some(token);
        }

        let now_ms = self.now_ms();
        let config = self.config();
        let will_spawn = spawn_ctx.is_some();
        // Synchronously drain any already-buffered idle ACP events BEFORE persisting U2/A2
        // so buffered unsolicited idle messages naturally receive `sequence < U2.sequence`
        // with strictly append-only immutable sequences (Bug #2).
        if trigger_turn && will_spawn {
            self.flush_buffered_idle_events_before_turn(&thread_id);
        }
        let (saved_msg, created, prepared_turn) =
            self.store.lock().unwrap().write_topic("chat", |db| {
                let mut thread = match db.get_chat_thread(&thread_id)? {
                    Some(th) => th,
                    None => {
                        if let Some(card_id) = thread_id.strip_prefix("thread:card:")
                            && let Ok(card) = db.get::<Card>(card_id)
                        {
                            let created = build_default_card_thread(&thread_id, &card, now_ms);
                            db.save_chat_thread(&created)?;
                            created
                        } else if let Some(raw_bot_id) = thread_id.strip_prefix("thread:bot:")
                            && let Some(bot) =
                                db.get_bot(crate::bots::canonical_bot_id(raw_bot_id))?
                        {
                            if let Some(existing) =
                                db.get_chat_thread_by_owner(&ThreadOwner::Bot {
                                    bot_id: bot.id.clone(),
                                })?
                            {
                                existing
                            } else {
                                let created = build_default_bot_thread(&bot, now_ms);
                                db.save_chat_thread(&created)?;
                                created
                            }
                        } else {
                            anyhow::bail!("Chat thread not found: {thread_id}");
                        }
                    }
                };
                ensure!(
                    !thread.archived,
                    "409 Conflict: Chat thread '{}' is archived",
                    thread.id
                );
                let mut mention_bot_override = bot_override.clone();
                let mut mention_profile_override = profile_override.clone();
                if trigger_turn
                    && mention_bot_override.is_none()
                    && mention_profile_override.is_none()
                    && thread_id.starts_with("thread:card:")
                    && let Some(bot) = crate::sessions::addressed_bots(db, &text)
                        .into_iter()
                        .next()
                {
                    mention_bot_override = Some(bot.id);
                    mention_profile_override = None;
                }
                if mention_bot_override.is_none()
                    && let Some(raw_pid) = mention_profile_override
                        .as_deref()
                        .map(|s| s.trim().trim_start_matches('@'))
                        .filter(|s| !s.is_empty())
                {
                    if let Some(bot) = crate::sessions::find_bot_by_target(db, raw_pid)? {
                        mention_bot_override = Some(bot.id);
                        mention_profile_override = None;
                    } else if canban_types::is_legacy_role_id(raw_pid) {
                        mention_profile_override = None;
                    }
                }
                if trigger_turn {
                    let target_bid = mention_bot_override.as_deref().or_else(|| {
                        if mention_profile_override.is_some() {
                            None
                        } else {
                            thread.bot_id.as_deref()
                        }
                    });
                    let mut matched_bot = false;
                    if let Some(bid) = target_bid {
                        let cbid = crate::bots::canonical_bot_id(bid);
                        if let Some(bot) = db.get_bot(cbid)?.or(db.get_bot_by_slug(cbid)?) {
                            matched_bot = true;
                            anyhow::ensure!(bot.enabled, "Bot '{}' is disabled", bot.name);
                        }
                    }
                    if !matched_bot
                        && let Some(pid) = mention_profile_override
                            .as_deref()
                            .map(|s| s.trim().trim_start_matches('@'))
                            .filter(|s| !s.is_empty())
                        && let Some(disabled_rt) = config
                            .runtimes
                            .iter()
                            .find(|r| r.id == pid && !r.is_identity() && !r.enabled)
                    {
                        anyhow::bail!("Runtime '{}' is disabled", disabled_rt.id);
                    }
                }
                let msg_profile_id = if mention_bot_override.is_some() {
                    None
                } else {
                    mention_profile_override.clone()
                };
                let msg = ChatMessage {
                    id: format!("msg-{}", self.next_id()),
                    thread_id: thread.id.clone(),
                    sequence: 0,
                    client_request_key: client_request_key.clone(),
                    sender_kind,
                    sender_id: sender_id.clone(),
                    profile_id: msg_profile_id,
                    external_sender: None,
                    parts,
                    status: ChatMessageStatus::Completed,
                    created_at: now_ms,
                    updated_at: now_ms,
                };
                let (inserted, created) = db.append_chat_message(&msg)?;
                if created && sender_kind == ChatSenderKind::User {
                    let _ = db.mark_chat_read(&thread.id, inserted.sequence, now_ms);
                    if thread.owner.is_conversation()
                        && (thread.title.trim().is_empty()
                            || thread.title.trim() == "New conversation")
                    {
                        let title_source = if !text.trim().is_empty() {
                            text.as_str()
                        } else {
                            ""
                        };
                        let derived = derive_conversation_title(title_source).or_else(|| {
                            inserted
                                .preview_text(120)
                                .as_deref()
                                .and_then(derive_conversation_title)
                        });
                        if let Some(new_title) = derived {
                            thread.title = new_title;
                            db.save_chat_thread(&thread)?;
                        }
                    }
                }
                let prepared_turn = if created && trigger_turn && will_spawn {
                    let prompt_text = if !text.trim().is_empty() {
                        text.clone()
                    } else {
                        inserted.preview_text(4000).unwrap_or_default()
                    };
                    let bot_id_for_turn =
                        if mention_bot_override.is_none() && mention_profile_override.is_some() {
                            None
                        } else {
                            mention_bot_override
                                .or(thread.bot_id.clone())
                                .or(match &thread.owner {
                                    ThreadOwner::Bot { bot_id } => Some(bot_id.clone()),
                                    ThreadOwner::Resource(_) => None,
                                })
                        };
                    let turn_req = SessionTurnRequest {
                        thread_id: thread_id.clone(),
                        prompt_text,
                        prompt_blocks: prompt_blocks.clone(),
                        bot_id: bot_id_for_turn,
                        profile_id: mention_profile_override,
                        cwd: cwd_override.clone(),
                        source_trust,
                        force_new_context: false,
                        extra_system_prompt: None,
                        workflow_run_id: inherited_wf_run.clone(),
                        workflow_step_key: inherited_wf_step.clone(),
                        workflow_visit: inherited_wf_visit,
                        card_id: inherited_card_id.clone(),
                        merge_batch_id: inherited_batch_id.clone(),
                        trigger_message_id: Some(inserted.id.clone()),
                        client_request_key: inserted.client_request_key.clone(),
                    };
                    let prepared = self.prepare_acp_turn_in_tx(db, &config, now_ms, &turn_req)?;
                    Some((turn_req, prepared))
                } else {
                    None
                };
                Ok((inserted, created, prepared_turn))
            })?;

        let mut assistant_message_id: Option<String> = None;
        if created {
            self.emit_chat_delta(&thread_id, &saved_msg);

            // If the Owner replies directly from Canban UI into an external channel thread
            // without triggering a Bot turn, forward the reply directly to the channel.
            if !trigger_turn
                && sender_kind == ChatSenderKind::User
                && crate::channels::parse_channel_thread_id(&thread_id).is_some()
            {
                self.deliver_channel_outbound_reply(&thread_id, &saved_msg);
            }

            // Launch the already-prepared ACP turn atomically on the server's Tokio runtime.
            if let (Some((server_arc, handle)), Some((turn_req, prepared)), Some(cancel)) =
                (spawn_ctx, prepared_turn, cancel_token)
            {
                if let Some(ref mut guard) = slot_guard {
                    guard.armed = false;
                }
                let inherited = hooks_guard.hooks.take().unwrap_or_default();
                assistant_message_id = Some(server_arc.spawn_prepared_acp_turn_with_hooks(
                    handle, turn_req, prepared, cancel, inherited, None,
                ));
            }
        }

        if steer {
            Ok(json!({
                "message": saved_msg,
                "created": created,
                "idempotent": !created,
                "steered": created,
                "cancelled_previous": cancelled_previous,
                "assistant_message_id": assistant_message_id,
            }))
        } else {
            Ok(json!({
                "message": saved_msg,
                "created": created,
                "idempotent": !created,
                "assistant_message_id": assistant_message_id,
            }))
        }
    }

    pub(super) fn chat_cancel_rpc(&self, p: Value) -> Result<Value> {
        let thread_id = crate::bots::canonical_thread_id(strp(&p, "thread_id")?);
        let cancelled = self.cancel_acp_turn(thread_id)?;
        Ok(json!({
            "thread_id": thread_id,
            "cancelled": cancelled,
        }))
    }

    pub(super) fn chat_new_context_rpc(&self, p: Value) -> Result<Value> {
        let thread_id = crate::bots::canonical_thread_id(strp(&p, "thread_id")?);
        let generation = self.reset_thread_context(thread_id)?;
        Ok(json!({
            "thread_id": thread_id,
            "generation": generation,
        }))
    }

    pub(super) fn chat_mark_read_rpc(&self, p: Value) -> Result<Value> {
        let thread_id = crate::bots::canonical_thread_id(strp(&p, "thread_id")?);
        let now_ms = self.now_ms();
        let requested_seq = p.get("sequence").and_then(Value::as_u64);
        if requested_seq.is_some_and(|s| s > i64::MAX as u64) {
            let cursor = {
                let store = self.store.lock().unwrap();
                let db = store.db();
                let thread = db
                    .get_chat_thread(thread_id)?
                    .with_context(|| format!("Chat thread not found: {thread_id}"))?;
                db.get_chat_read(&thread.id)?
                    .unwrap_or(canban_types::ChatReadCursor {
                        thread_id: thread.id,
                        last_read_sequence: 0,
                        updated_at: now_ms,
                    })
            };
            return Ok(json!({ "read_cursor": cursor }));
        }
        let cursor = self.store.lock().unwrap().write_topic("chat", |db| {
            let thread = db
                .get_chat_thread(thread_id)?
                .with_context(|| format!("Chat thread not found: {thread_id}"))?;
            let seq = match requested_seq {
                Some(explicit) => explicit,
                None => db.max_settled_chat_sequence(&thread.id)?,
            };
            db.mark_chat_read(&thread.id, seq, now_ms)
        })?;
        Ok(json!({ "read_cursor": cursor }))
    }

    /// One-click `chat.promote_to_card`: creates a Kanban `Card` from any chat message
    /// (defaulting to the thread's `scope_id` project when scoped, or an explicit `project_id`)
    /// and appends a live `RichEmbed` (`kind: "card"`, `resource_ref: Card`) into the source thread.
    pub(super) fn chat_promote_to_card_rpc(&self, p: Value) -> Result<Value> {
        let thread_id = crate::bots::canonical_thread_id(strp(&p, "thread_id")?).to_owned();
        let message_id = strp(&p, "message_id")?.to_owned();
        let explicit_project_id = p
            .get("project_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let explicit_title = p
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let explicit_stage = p
            .get("stage")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let (thread, source_msg, target_project_id) = {
            let store = self.store.lock().unwrap();
            let db = store.db();
            let thread = db
                .get_chat_thread(&thread_id)?
                .with_context(|| format!("Chat thread not found: {thread_id}"))?;
            let source_msg = db
                .get_chat_message(&message_id)?
                .with_context(|| format!("Chat message not found: {message_id}"))?;
            ensure!(
                source_msg.thread_id == thread.id,
                "Chat message '{message_id}' does not belong to thread '{thread_id}'"
            );
            let target_project_id = if let Some(ref raw_pid) = explicit_project_id {
                super::resolve_project_id(db, raw_pid)?
            } else if let Some(ref scope_pid) = thread.scope_id {
                super::resolve_project_id(db, scope_pid)?
            } else {
                let mut active: Vec<Project> = db.list::<Project>()?;
                active.sort_by(|a, b| a.id.cmp(&b.id));
                match active.len() {
                    0 => bail!("No active project available; specify project_id"),
                    1 => active[0].id.clone(),
                    _ => bail!(
                        "project_id is required when promoting from an unscoped thread with multiple projects"
                    ),
                }
            };
            (thread, source_msg, target_project_id)
        };

        let body_parts: Vec<&str> = source_msg
            .parts
            .iter()
            .filter_map(|part| match part {
                ChatContentPart::Text { text } => {
                    let trimmed = text.trim();
                    (!trimmed.is_empty()).then_some(trimmed)
                }
                _ => None,
            })
            .collect();
        let body = if !body_parts.is_empty() {
            body_parts.join("\n\n")
        } else {
            source_msg.preview_text(4000).unwrap_or_default()
        };

        let title = explicit_title.unwrap_or_else(|| derive_promoted_card_title(&body));

        let mut create_params = json!({
            "project_id": target_project_id,
            "title": title,
            "body": body,
            "view": "full",
        });
        if let Some(stage) = explicit_stage
            && let Some(obj) = create_params.as_object_mut()
        {
            obj.insert("stage".to_owned(), json!(stage));
        }

        let card_val = self.call("card.create", create_params)?;
        let card: Card = serde_json::from_value(card_val.clone())
            .context("card.create returned invalid Card")?;

        let embed = RichEmbed {
            kind: "card".to_owned(),
            title: card.title.clone(),
            subtitle: Some(format!("#{} · {}", card.number, card.stage)),
            status: Some(card.stage.clone()),
            resource_ref: Some(ResourceRef::new(
                "card",
                card.id.clone(),
                Some(card.project_id.clone()),
            )),
            fields: vec![
                EmbedField {
                    label: "Card".to_owned(),
                    value: format!("#{}", card.number),
                },
                EmbedField {
                    label: "Stage".to_owned(),
                    value: card.stage.clone(),
                },
            ],
            payload: json!({
                "card_id": card.id,
                "card_number": card.number,
                "project_id": card.project_id,
                "stage": card.stage,
                "source_message_id": source_msg.id,
            }),
        };

        let now_ms = self.now_ms();
        let embed_msg = self.store.lock().unwrap().write_topic("chat", |db| {
            let msg = ChatMessage {
                id: format!("msg-{}", self.next_id()),
                thread_id: thread.id.clone(),
                sequence: 0,
                client_request_key: None,
                sender_kind: ChatSenderKind::System,
                sender_id: "system".to_owned(),
                profile_id: None,
                external_sender: None,
                parts: vec![ChatContentPart::RichEmbed(embed)],
                status: ChatMessageStatus::Completed,
                created_at: now_ms,
                updated_at: now_ms,
            };
            let (inserted, _) = db.append_chat_message(&msg)?;
            Ok(inserted)
        })?;

        self.emit_chat_delta(&thread.id, &embed_msg);

        Ok(json!({
            "card": card_val,
            "message": embed_msg,
            "thread_id": thread.id,
        }))
    }

    pub(super) fn action_list_rpc(&self, p: Value) -> Result<Value> {
        let status = p
            .get("status")
            .and_then(Value::as_str)
            .map(PendingActionStatus::from_str_lossy);
        let limit = p.get("limit").and_then(Value::as_u64).unwrap_or(200) as usize;
        let thread_id = p
            .get("thread_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let bot_id = p
            .get("bot_id")
            .and_then(Value::as_str)
            .map(crate::bots::canonical_bot_id)
            .filter(|s| !s.is_empty());
        let scope_id = p
            .get("scope_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let store = self.store.lock().unwrap();
        let mut actions = store.db().list_pending_actions(status, limit)?;
        if let Some(tid) = thread_id {
            actions.retain(|a| a.thread_id == tid);
        }
        if let Some(bid) = bot_id {
            actions.retain(|a| a.bot_id.as_deref() == Some(bid));
        }
        if let Some(sid) = scope_id {
            actions.retain(|a| a.scope_id.as_deref() == Some(sid));
        }
        Ok(json!({ "actions": actions }))
    }

    /// Atomic CAS `action.resolve` handler.
    ///
    /// Executes side effects (ACP permission response, approved MCP tool execution,
    /// approved bot routing, card proposal dispatch) strictly once when CAS transitions
    /// `open -> resolved`. Returns idempotent OK when replayed with the same
    /// `resolution_request_key` and `409 Conflict` on mismatch.
    pub(crate) fn resolve_action_rpc(&self, p: Value) -> Result<Value> {
        let action_id = p
            .get("action_id")
            .or_else(|| p.get("id"))
            .and_then(Value::as_str)
            .context("action_id is required")?
            .to_owned();
        let request_key = p
            .get("resolution_request_key")
            .or_else(|| p.get("request_key"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let resolved_by = p
            .get("resolved_by")
            .and_then(Value::as_str)
            .unwrap_or("user")
            .to_owned();
        let resolution = p.get("resolution").cloned().unwrap_or_else(|| {
            let mut obj = serde_json::Map::new();
            for key in ["decision", "option_id", "approved", "choice", "feedback"] {
                if let Some(v) = p.get(key) {
                    obj.insert(key.to_owned(), v.clone());
                }
            }
            Value::Object(obj)
        });
        let now_ms = self.now_ms();

        let (outcome, updated_card_msg, cleared_run_delta) =
            self.store.lock().unwrap().write_topic("chat", |db| {
                let outcome = db.resolve_pending_action(
                    &action_id,
                    now_ms,
                    &resolved_by,
                    &request_key,
                    &resolution,
                )?;
                let mut updated_card_msg = None;
                let mut cleared_run_delta = None;
                if let ResolvePendingActionOutcome::Resolved(ref act) = outcome {
                    if let Some(msg_id) = act.message_id.as_deref() {
                        let _ = super::workflow::mark_action_card_status(
                            db, msg_id, &act.id, "resolved", now_ms,
                        );
                        updated_card_msg = db.get_chat_message(msg_id).ok().flatten();
                    }
                    if let Some(cleared) =
                        super::orchestration::clear_permission_from_agent_run_in_tx(
                            db, &act.id, now_ms,
                        )?
                    {
                        if let Some(msg) = cleared.updated_msg {
                            updated_card_msg = Some(msg);
                        }
                        cleared_run_delta =
                            Some((cleared.thread_id, cleared.swarm_id, cleared.run_id));
                    }
                    // Append a durable `bot.action_resolved` event for workflow/event subscribers.
                    let mut ev = canban_timeline::event_at(
                        act.scope_id.as_deref().unwrap_or(GLOBAL_PROJECT_ID),
                        act.resource_ref
                            .as_ref()
                            .filter(|r| r.kind == "card")
                            .map(|r| r.id.as_str())
                            .unwrap_or(""),
                        "bot.action_resolved",
                        &resolved_by,
                        &act.title,
                        json!({
                            "action_id": act.id,
                            "kind": act.kind,
                            "thread_id": act.thread_id,
                            "bot_id": act.bot_id,
                            "source_trust": act.source_trust.as_str(),
                            "resolution": resolution,
                        }),
                        now_ms,
                    );
                    ev.id = self.next_id();
                    let _ = db.append(ev);
                }
                Ok((outcome, updated_card_msg, cleared_run_delta))
            })?;

        match outcome {
            ResolvePendingActionOutcome::NotFound => {
                bail!("Pending action not found: {action_id}")
            }
            ResolvePendingActionOutcome::Conflict(existing) => {
                bail!(
                    "409 Conflict: pending action '{}' is already {} (key={:?})",
                    existing.id,
                    existing.status.as_str(),
                    existing.resolution_request_key
                )
            }
            ResolvePendingActionOutcome::IdempotentDuplicate(existing) => Ok(json!({
                "resolved": true,
                "idempotent": true,
                "action": existing,
            })),
            ResolvePendingActionOutcome::Resolved(action) => {
                let side_effect =
                    match self.execute_action_resolution_side_effect(&action, &resolution) {
                        Ok(effect) => effect,
                        Err(err) => {
                            if action.kind == "card_proposal" {
                                // Revert CAS transition back to `open` so a failed `card.create`
                                // never leaves a permanently stuck `409 Conflict` ActionCard.
                                let mut reopened = action.clone();
                                reopened.status = PendingActionStatus::Open;
                                reopened.resolved_at = None;
                                reopened.resolved_by = None;
                                reopened.resolution_request_key = None;
                                reopened.resolution = None;
                                let reverted_msg = self
                                    .store
                                    .lock()
                                    .unwrap()
                                    .write_topic("chat", |db| {
                                        db.save_pending_action(&reopened)?;
                                        if let Some(msg_id) = reopened.message_id.as_deref() {
                                            let _ = super::workflow::mark_action_card_status(
                                                db,
                                                msg_id,
                                                &reopened.id,
                                                "open",
                                                now_ms,
                                            );
                                            return Ok(db.get_chat_message(msg_id).ok().flatten());
                                        }
                                        Ok(None)
                                    })
                                    .ok()
                                    .flatten();
                                if let Some(msg) = reverted_msg {
                                    self.emit_chat_delta(&reopened.thread_id, &msg);
                                }
                            }
                            return Err(err);
                        }
                    };
                if let Some(msg) = updated_card_msg {
                    self.emit_chat_delta(&action.thread_id, &msg);
                }
                if let Some((run_tid, swarm_id, run_id)) = cleared_run_delta {
                    self.emit_orchestration_delta(&run_tid, swarm_id, Some(run_id), None);
                }
                Ok(json!({
                    "resolved": true,
                    "idempotent": false,
                    "action": action,
                    "side_effect": side_effect,
                }))
            }
        }
    }

    fn execute_action_resolution_side_effect(
        &self,
        action: &canban_bots::PendingAction,
        resolution: &Value,
    ) -> Result<Value> {
        let is_approved = resolution.get("approved").and_then(Value::as_bool) == Some(true)
            || matches!(
                resolution
                    .get("decision")
                    .or_else(|| resolution.get("choice"))
                    .or_else(|| resolution.get("option_id"))
                    .and_then(Value::as_str),
                Some("approve" | "approved" | "dispatch" | "allow" | "allow_once" | "allow_always")
            );

        match action.kind.as_str() {
            "permission" => {
                let delivered = self.resolve_acp_permission(action, resolution)?;
                Ok(json!({ "permission_responded": delivered }))
            }
            "mcp_approval" => {
                if is_approved {
                    let result = self.execute_approved_mcp_action(action)?;
                    Ok(json!({ "executed": true, "result": result }))
                } else {
                    Ok(json!({ "executed": false, "denied": true }))
                }
            }
            "channel_pairing" => {
                let pairing_id = action
                    .payload
                    .get("pairing_id")
                    .and_then(Value::as_str)
                    .context("channel_pairing action missing pairing_id")?;
                let as_owner = resolution
                    .get("as_owner")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.resolve_channel_pairing_from_action(pairing_id, is_approved, as_owner)
            }
            "bot_route" => {
                if is_approved {
                    let target_bot_id = action
                        .payload
                        .get("target_bot_id")
                        .and_then(Value::as_str)
                        .context("bot_route action missing target_bot_id")?;
                    let message = action
                        .payload
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let delivered = self.deliver_routed_bot_message(
                        target_bot_id,
                        action.bot_id.as_deref().unwrap_or("system"),
                        message,
                        action.source_trust,
                    )?;
                    Ok(json!({ "routed": true, "delivery": delivered }))
                } else {
                    Ok(json!({ "routed": false, "denied": true }))
                }
            }
            "bot_ask" => {
                let choice = resolution
                    .get("choice")
                    .or_else(|| resolution.get("option_id"))
                    .or_else(|| resolution.get("decision"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .context(
                        "bot_ask resolution requires a non-empty choice, option_id, or decision",
                    )?;
                let now_ms = self.now_ms();
                let (resumed_workflow, affected_card, resumed_schedule) =
                    self.store.lock().unwrap().write(|db| {
                        if let Some(msg_id) = action.message_id.as_deref() {
                            super::workflow::mark_action_card_status(
                                db, msg_id, &action.id, "resolved", now_ms,
                            )?;
                        }
                        let mut resumed_workflow: Option<String> = None;
                        let mut affected_card: Option<String> = None;
                        let mut resumed_schedule: Option<String> = None;

                        let wf_run_id = action
                            .resource_ref
                            .as_ref()
                            .filter(|r| r.kind == "workflow_run")
                            .map(|r| r.id.as_str())
                            .or_else(|| action.payload["workflow_run_id"].as_str());
                        if let Some(run_id) = wf_run_id {
                            if let Ok(mut run) = db.get::<canban_types::WorkflowRun>(run_id)
                                && run.state == "waiting_bot_ask"
                            {
                                let wf_tx =
                                    canban_workflow_engine::runtime::WorkflowTx::at(db, now_ms);
                                if let Some(card_id) = run.card_id.clone() {
                                    if let Ok(mut card) = db.get::<canban_types::Card>(&card_id) {
                                        wf_tx.resolve_bot_ask_card(&mut card, &mut run, choice)?;
                                        affected_card = Some(card_id);
                                    }
                                } else {
                                    wf_tx.resolve_bot_ask(&mut run, choice)?;
                                }
                                super::workflow::materialize_workflow_run_bot_outputs(
                                    db,
                                    self.platform.id_gen.as_ref(),
                                    &mut run,
                                    now_ms,
                                )?;
                                resumed_workflow = Some(run_id.to_owned());
                            }
                        } else {
                            let sched_run_id = action
                                .resource_ref
                                .as_ref()
                                .filter(|r| r.kind == "scheduled_run")
                                .map(|r| r.id.as_str())
                                .or_else(|| action.payload["scheduled_run_id"].as_str());
                            if let Some(run_id) = sched_run_id
                                && super::schedules::resolve_scheduled_bot_ask_db(
                                    db, run_id, choice, now_ms,
                                )?
                            {
                                resumed_schedule = Some(run_id.to_owned());
                            }
                        }
                        Ok((resumed_workflow, affected_card, resumed_schedule))
                    })?;
                let _ = self.pump_workflow_bot_outputs();
                self.emit("actions", None);
                if resumed_schedule.is_some() {
                    self.emit("schedules", None);
                }
                if let Some(card_id) = affected_card {
                    self.emit("application", Some(card_id));
                }
                Ok(json!({
                    "resolved": true,
                    "choice": choice,
                    "workflow_run_id": resumed_workflow,
                    "scheduled_run_id": resumed_schedule,
                }))
            }
            "card_proposal" => {
                if is_approved {
                    let mut create_params = action.payload.clone();
                    let resolved_pid = create_params
                        .get("project_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .or_else(|| {
                            action
                                .scope_id
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned)
                        })
                        .unwrap_or_else(|| GLOBAL_PROJECT_ID.to_owned());
                    if let Some(obj) = create_params.as_object_mut() {
                        obj.insert("project_id".to_owned(), json!(resolved_pid));
                    }
                    let created = self.call("card.create", create_params)?;
                    self.emit("actions", None);
                    Ok(json!({ "dispatched": true, "card": created }))
                } else {
                    self.emit("actions", None);
                    Ok(json!({ "dispatched": false }))
                }
            }
            _ => Ok(json!({ "acknowledged": true })),
        }
    }
}
