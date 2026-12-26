//! Dedicated DST regression scenario (`chat_long_history`) for Card #217:
//! Long conversation & timeline history pagination, live retention while browsing earlier
//! history, `has_more_before` flag preservation across trimming/caches, `ChatHistoryCache`
//! older-page prepending, and Card Timeline older-activity retention.

use anyhow::{Context, Result, ensure};
use canban_sync::{MAX_CACHED_CHAT_MESSAGES_PER_THREAD, ReadCache};
use canban_types::{
    ChatContentPart, ChatDeltaPatch, ChatHistoryCache, ChatMessage, ChatMessageStatus,
    ChatSenderKind, Event, MAIN_BOT_ID, MAX_MESSAGES_PER_THREAD, unqualified_entity_id,
};
use canban_ui::{
    chats::state::{self as chats_state, DESKTOP_CHAT_CACHE_MAX_MESSAGES_PER_THREAD},
    presenter::{
        CardTimelineState, CommittedWrites, DESKTOP_CARD_TIMELINE_MAX_EVENTS,
        apply_incremental_page, apply_older_page, apply_tail_page,
    },
};
use serde_json::json;

use crate::{
    oracle::InvariantOracle,
    oracle_bots::check_bots_invariants,
    scenarios::{
        finalize_digest,
        ui_harness::{DesktopSimSession, MobileSimSession, bootstrap_devpc_mounted_ui},
    },
    world::{SimWorld, SimWorldConfig, run_with_world},
};

pub const CHAT_LONG_HISTORY_REQUIRED_COVERAGE: &[&str] = &[
    "chat_long_history.desktop_paginates_to_seq_1",
    "chat_long_history.desktop_expanded_survives_live_deltas",
    "chat_long_history.live_trim_sets_has_more_before",
    "chat_long_history.read_cache_cap_sets_has_more_before",
    "chat_long_history.chat_history_cache_prepend_and_bounded_json",
    "chat_long_history.card_timeline_expanded_survives_incremental",
];

fn make_chat_msg(thread_id: &str, seq: u64, now_ms: u64, prefix: &str) -> ChatMessage {
    let is_user = seq % 2 == 1;
    ChatMessage {
        id: format!("{prefix}-msg-{seq:04}"),
        thread_id: thread_id.to_owned(),
        sequence: seq,
        client_request_key: None,
        sender_kind: if is_user {
            ChatSenderKind::User
        } else {
            ChatSenderKind::Bot
        },
        sender_id: if is_user {
            "user".to_owned()
        } else {
            MAIN_BOT_ID.to_owned()
        },
        profile_id: None,
        external_sender: None,
        parts: vec![ChatContentPart::Text {
            text: format!("{prefix} history message seq-{seq:04}"),
        }],
        status: ChatMessageStatus::Completed,
        created_at: now_ms.saturating_add(seq * 100),
        updated_at: now_ms.saturating_add(seq * 100),
    }
}

fn make_timeline_event(card_id: &str, seq: u64, now_ms: u64) -> Event {
    Event {
        id: format!("ev-{seq:04}"),
        project_id: "proj-long-timeline".to_owned(),
        card_id: card_id.to_owned(),
        sequence: seq,
        created_at: now_ms.saturating_add(seq * 100),
        actor: "bot".to_owned(),
        kind: "comment.added".to_owned(),
        message: format!("timeline activity #{seq:04}"),
        data: json!({ "body": format!("timeline activity #{seq:04}") }),
    }
}

fn seed_thread_messages_range_in_db(
    world: &SimWorld,
    host: &str,
    raw_thread_id: &str,
    start_seq: u64,
    end_seq: u64,
    prefix: &str,
) -> Result<()> {
    let home = &world.servers[host].home;
    let mut store = canban_storage::Store::open(home)?;
    let now_ms = world.now_ms().saturating_sub(end_seq * 1000);
    store.write_topic("chat", |db| {
        for seq in start_seq..=end_seq {
            let msg = make_chat_msg(raw_thread_id, seq, now_ms, prefix);
            let _ = db.append_chat_message(&msg)?;
        }
        Ok(())
    })?;
    Ok(())
}

fn seed_thread_messages_in_db(
    world: &SimWorld,
    host: &str,
    raw_thread_id: &str,
    count: u64,
    prefix: &str,
) -> Result<()> {
    seed_thread_messages_range_in_db(world, host, raw_thread_id, 1, count, prefix)
}

pub fn run(seed: u64) -> Result<u64> {
    let mut cfg = SimWorldConfig::desktop_default(seed, "chat_long_history");
    cfg.remote_hosts = vec!["devpc".into()];
    cfg.min_latency_ms = 2;
    cfg.max_latency_ms = 10;

    run_with_world(cfg, |world| {
        let mut oracle = InvariantOracle::default();
        let mut ui = bootstrap_devpc_mounted_ui(world, seed)?;
        let mut failures: Vec<String> = Vec::new();

        if let Err(e) = check_desktop_and_mobile_long_history(
            world,
            &mut ui.desktop,
            &mut ui.mobile,
            &ui.devpc_proj,
            seed,
        ) {
            failures.push(format!("[Desktop/Mobile Long History] {e:#}"));
        }

        if let Err(e) = check_live_trim_sets_has_more_before(
            world,
            &mut ui.desktop,
            &mut ui.mobile,
            &ui.devpc_proj,
            seed,
        ) {
            failures.push(format!("[Live Trim has_more_before] {e:#}"));
        }

        if let Err(e) = check_read_cache_cap_preserves_has_more_before(world) {
            failures.push(format!("[ReadCache Cap] {e:#}"));
        }

        if let Err(e) = check_chat_history_cache_prepend_and_bounded_json(world) {
            failures.push(format!("[ChatHistoryCache Prepend] {e:#}"));
        }

        if let Err(e) = check_card_timeline_expanded_retention(world) {
            failures.push(format!("[CardTimeline Retention] {e:#}"));
        }

        ensure!(
            failures.is_empty(),
            "chat_long_history failed {} check(s):\n{}",
            failures.len(),
            failures.join("\n")
        );

        world.heal_and_quiesce(10_000)?;
        oracle.check_final_invariants(world)?;
        check_bots_invariants(world)?;
        Ok(finalize_digest(world))
    })
}

fn check_desktop_and_mobile_long_history(
    world: &mut SimWorld,
    s: &mut DesktopSimSession,
    ms: &mut MobileSimSession,
    devpc_proj: &str,
    seed: u64,
) -> Result<()> {
    let title = format!("Long History 360 {seed}");
    let created = world.client_call(
        "chat.thread.create",
        json!({
            "host_id": "devpc",
            "scope_id": canban_types::GLOBAL_PROJECT_ID,
            "title": title,
        }),
        Some(devpc_proj),
    )?;
    let tid = created["thread"]["id"]
        .as_str()
        .context("chat.thread.create missing thread.id")?
        .to_owned();
    let raw_tid = unqualified_entity_id(&tid).to_owned();
    seed_thread_messages_in_db(world, "devpc", &raw_tid, 360, "long360")?;
    world.heal_and_quiesce(10_000)?;
    s.sync_world_snapshot(world)?;
    ms.sync_world_snapshot(world)?;

    let q_tid = world
        .client_merged_snapshot()?
        .chat_threads
        .iter()
        .find(|t| unqualified_entity_id(&t.id) == raw_tid)
        .map(|t| t.id.clone())
        .unwrap_or_else(|| format!("host::devpc::{raw_tid}"));

    // Open thread on Desktop (ensure Desktop is on the Chats page).
    {
        let open_tid = q_tid.clone();
        s.act(move |ui| {
            ui.page.set("chats".into());
            chats_state::open_thread(ui, open_tid);
        })?;
    }
    s.pump_until(world, 15_000, true, |sess, _| {
        let tid = q_tid.clone();
        sess.read(move |ui| {
            ui.chats.threads.with_untracked(|m| {
                m.get(&tid)
                    .is_some_and(|st| st.initialized && !st.loading && !st.messages.is_empty())
            })
        })
    })?;
    let (init_len, init_first, init_last, init_has_more, first_text, last_text) = {
        let tid = q_tid.clone();
        s.read(move |ui| {
            ui.chats.threads.with_untracked(|m| {
                let st = m.get(&tid).cloned().unwrap_or_default();
                let f_txt = st.messages.first().and_then(|m| match m.parts.first() {
                    Some(ChatContentPart::Text { text }) => Some(text.clone()),
                    _ => None,
                });
                let l_txt = st.messages.last().and_then(|m| match m.parts.first() {
                    Some(ChatContentPart::Text { text }) => Some(text.clone()),
                    _ => None,
                });
                (
                    st.messages.len(),
                    st.messages.first().map(|m| m.sequence),
                    st.messages.last().map(|m| m.sequence),
                    st.has_more_before,
                    f_txt,
                    l_txt,
                )
            })
        })?
    };
    ensure!(
        init_len == 100 && init_first == Some(261) && init_last == Some(360) && init_has_more,
        "Unexpected initial page for 360-message thread: len={init_len} first={init_first:?} last={init_last:?} has_more={init_has_more}"
    );
    ensure!(
        s.mounted.contains_text("long360 history message seq-0261"),
        "DOM missing seq-0261: first_text={first_text:?} last_text={last_text:?} has_load_btn={}",
        s.mounted.find_button("Load earlier").is_some(),
    );

    // Must show "Load earlier" button in Desktop DOM for a 360-message thread.
    let _load_btn = s.mounted.find_button("Load earlier").context(
        "Desktop chat feed did not render 'Load earlier' button when has_more_before == true",
    )?;

    // Click "Load earlier" repeatedly until we reach sequence #1.
    for round in 0..8 {
        let tid = q_tid.clone();
        let has_more = s.read(move |ui| {
            ui.chats
                .threads
                .with_untracked(|m| m.get(&tid).is_some_and(|st| st.has_more_before))
        })?;
        if !has_more {
            break;
        }
        let tid = q_tid.clone();
        let prev_min_seq = s.read(move |ui| {
            ui.chats.threads.with_untracked(|m| {
                m.get(&tid)
                    .and_then(|st| st.messages.iter().map(|msg| msg.sequence).min())
                    .unwrap_or(u64::MAX)
            })
        })?;
        s.press_enabled_button("Load earlier").with_context(|| {
            format!("Round {round}: has_more_before=true but 'Load earlier' press failed")
        })?;
        s.pump_until(world, 15_000, true, |sess, _| {
            let tid = q_tid.clone();
            let progressed = sess.read(move |ui| {
                ui.chats.threads.with_untracked(|m| {
                    m.get(&tid).is_some_and(|st| {
                        let min_seq = st
                            .messages
                            .iter()
                            .map(|msg| msg.sequence)
                            .min()
                            .unwrap_or(u64::MAX);
                        !st.loading_older && min_seq < prev_min_seq
                    })
                })
            })?;
            Ok(progressed)
        })?;
    }

    let tid = q_tid.clone();
    let (count, min_seq, max_seq, has_more) = s.read(move |ui| {
        ui.chats.threads.with_untracked(|m| {
            let st = m.get(&tid).cloned().unwrap_or_default();
            let min_s = st.messages.iter().map(|m| m.sequence).min().unwrap_or(0);
            let max_s = st.messages.iter().map(|m| m.sequence).max().unwrap_or(0);
            (st.messages.len(), min_s, max_s, st.has_more_before)
        })
    })?;
    ensure!(
        count == 360 && min_seq == 1 && max_seq == 360 && !has_more,
        "Desktop pagination did not reach full 1..=360 history: count={count} min={min_seq} max={max_seq} has_more={has_more}"
    );
    ensure!(
        s.mounted.contains_text("long360 history message seq-0001")
            && s.mounted.find_button("Load earlier").is_none(),
        "Desktop DOM must render message seq-0001 and hide 'Load earlier' once at sequence 1"
    );
    world.hit("chat_long_history.desktop_paginates_to_seq_1");

    // While viewing expanded 360-message history, persist & deliver 5 new live ChatDelta
    // FullMessages (`seq 361..=365`). The expanded history must NOT be trimmed back down to 300!
    seed_thread_messages_range_in_db(world, "devpc", &raw_tid, 361, 365, "long360")?;
    let base_ms = world.now_ms();
    for seq in 361..=365u64 {
        let delta_msg = make_chat_msg(&raw_tid, seq, base_ms, "long360");
        let patch_val = serde_json::to_value(ChatDeltaPatch::FullMessage {
            message: delta_msg.clone(),
        })?;
        let msg_val = serde_json::to_value(delta_msg)?;
        let raw_clone = raw_tid.clone();
        s.act(move |ui| {
            chats_state::apply_chat_delta_event(
                ui,
                "devpc",
                &raw_clone,
                Some(patch_val),
                Some(msg_val),
            );
        })?;
    }
    s.pump_until(world, 5_000, true, |sess, _| {
        let tid = q_tid.clone();
        sess.read(move |ui| {
            ui.chats.threads.with_untracked(|m| {
                m.get(&tid)
                    .is_some_and(|st| st.messages.iter().any(|msg| msg.sequence == 365))
            })
        })
    })?;

    let tid = q_tid.clone();
    let (after_count, after_min, after_max) = s.read(move |ui| {
        ui.chats.threads.with_untracked(|m| {
            let st = m.get(&tid).cloned().unwrap_or_default();
            let min_s = st.messages.iter().map(|m| m.sequence).min().unwrap_or(0);
            let max_s = st.messages.iter().map(|m| m.sequence).max().unwrap_or(0);
            (st.messages.len(), min_s, max_s)
        })
    })?;
    ensure!(
        after_count == 365 && after_min == 1 && after_max == 365,
        "Live ChatDelta evicted expanded older history back to 300: count={after_count} min={after_min} max={after_max}"
    );
    world.hit("chat_long_history.desktop_expanded_survives_live_deltas");
    Ok(())
}

fn check_live_trim_sets_has_more_before(
    world: &mut SimWorld,
    s: &mut DesktopSimSession,
    _ms: &mut MobileSimSession,
    devpc_proj: &str,
    seed: u64,
) -> Result<()> {
    let title = format!("Live Trim 295 {seed}");
    let created = world.client_call(
        "chat.thread.create",
        json!({
            "host_id": "devpc",
            "scope_id": canban_types::GLOBAL_PROJECT_ID,
            "title": title,
        }),
        Some(devpc_proj),
    )?;
    let tid = created["thread"]["id"]
        .as_str()
        .context("chat.thread.create missing thread.id")?
        .to_owned();
    let raw_tid = unqualified_entity_id(&tid).to_owned();
    seed_thread_messages_in_db(world, "devpc", &raw_tid, 90, "trimlive")?;
    world.heal_and_quiesce(10_000)?;
    s.sync_world_snapshot(world)?;

    let q_tid = world
        .client_merged_snapshot()?
        .chat_threads
        .iter()
        .find(|t| unqualified_entity_id(&t.id) == raw_tid)
        .map(|t| t.id.clone())
        .unwrap_or_else(|| format!("host::devpc::{raw_tid}"));

    // Open thread: 90 messages fits in initial 100-message page, so `has_more_before == false`.
    {
        let open_tid = q_tid.clone();
        s.act(move |ui| {
            chats_state::open_thread(ui, open_tid);
        })?;
    }
    s.pump_until(world, 15_000, true, |sess, _| {
        let tid = q_tid.clone();
        sess.read(move |ui| {
            ui.chats.threads.with_untracked(|m| {
                m.get(&tid)
                    .is_some_and(|st| st.initialized && !st.loading && st.messages.len() == 90)
            })
        })
    })?;

    let tid = q_tid.clone();
    let initial_has_more = s.read(move |ui| {
        ui.chats
            .threads
            .with_untracked(|m| m.get(&tid).is_some_and(|st| st.has_more_before))
    })?;
    ensure!(
        !initial_has_more,
        "90-message thread should start with has_more_before=false"
    );

    // Persist & push live ChatDelta messages until we exceed DESKTOP_CHAT_CACHE_MAX_MESSAGES_PER_THREAD (300).
    let base_ms = world.now_ms();
    let target_seq = (DESKTOP_CHAT_CACHE_MAX_MESSAGES_PER_THREAD as u64) + 15;
    seed_thread_messages_range_in_db(world, "devpc", &raw_tid, 91, target_seq, "trimlive")?;
    {
        let raw_clone = raw_tid.clone();
        let deltas: Vec<(serde_json::Value, serde_json::Value)> = (91..=target_seq)
            .map(|seq| {
                let msg = make_chat_msg(&raw_clone, seq, base_ms, "trimlive");
                let patch_val = serde_json::to_value(ChatDeltaPatch::FullMessage {
                    message: msg.clone(),
                })
                .unwrap();
                let msg_val = serde_json::to_value(msg).unwrap();
                (patch_val, msg_val)
            })
            .collect();
        s.act(move |ui| {
            for (patch_val, msg_val) in deltas {
                chats_state::apply_chat_delta_event(
                    ui,
                    "devpc",
                    &raw_clone,
                    Some(patch_val),
                    Some(msg_val),
                );
            }
        })?;
    }
    s.pump_until(world, 5_000, true, |sess, _| {
        let tid = q_tid.clone();
        sess.read(move |ui| {
            ui.chats.threads.with_untracked(|m| {
                m.get(&tid)
                    .is_some_and(|st| st.messages.iter().any(|msg| msg.sequence == target_seq))
            })
        })
    })?;

    let tid = q_tid.clone();
    let (len_after, min_seq_after, has_more_after) = s.read(move |ui| {
        ui.chats.threads.with_untracked(|m| {
            let st = m.get(&tid).cloned().unwrap_or_default();
            let min_s = st.messages.iter().map(|m| m.sequence).min().unwrap_or(0);
            (st.messages.len(), min_s, st.has_more_before)
        })
    })?;
    ensure!(
        len_after <= DESKTOP_CHAT_CACHE_MAX_MESSAGES_PER_THREAD && min_seq_after > 1,
        "Expected non-expanded thread to stay memory-bounded at <= {DESKTOP_CHAT_CACHE_MAX_MESSAGES_PER_THREAD}: len={len_after} min_seq={min_seq_after}"
    );
    ensure!(
        has_more_after,
        "trim_thread_messages dropped older messages (min_seq={min_seq_after}) without setting has_more_before=true!"
    );
    ensure!(
        s.mounted.find_button("Load earlier").is_some(),
        "Desktop DOM must surface 'Load earlier' button once live trim drops older messages"
    );
    world.hit("chat_long_history.live_trim_sets_has_more_before");
    Ok(())
}

fn check_read_cache_cap_preserves_has_more_before(world: &mut SimWorld) -> Result<()> {
    let mut cache = ReadCache::new_in_memory(16 * 1024 * 1024);
    let tid = "thread:readcache-cap";
    let now_ms = world.now_ms();
    let initial_count = (MAX_CACHED_CHAT_MESSAGES_PER_THREAD as u64) - 5;
    let initial_msgs: Vec<ChatMessage> = (1..=initial_count)
        .map(|seq| make_chat_msg(tid, seq, now_ms, "rc"))
        .collect();
    let initial_page = json!({
        "thread": { "id": tid, "last_sequence": initial_count },
        "messages": initial_msgs,
        "has_more_before": false,
    });
    cache.put_chat_messages_page(
        tid,
        &json!({ "thread_id": tid, "limit": 200 }),
        &initial_page,
        now_ms,
    )?;

    for seq in (initial_count + 1)..=(MAX_CACHED_CHAT_MESSAGES_PER_THREAD as u64 + 15) {
        let msg = make_chat_msg(tid, seq, now_ms, "rc");
        let _ = cache.upsert_chat_message_if_cached(tid, &msg, now_ms + seq)?;
    }

    let cached = cache
        .get(
            "chat.messages.list",
            &json!({ "thread_id": tid }),
            now_ms + 10_000,
        )
        .context("ReadCache missing thread entry after upserts")?;
    let msgs: Vec<ChatMessage> = serde_json::from_value(cached["messages"].clone())?;
    let has_more = cached["has_more_before"].as_bool().unwrap_or(false);
    ensure!(
        msgs.len() == MAX_CACHED_CHAT_MESSAGES_PER_THREAD && msgs[0].sequence > 1,
        "ReadCache should cap messages at {MAX_CACHED_CHAT_MESSAGES_PER_THREAD}: got len={} first_seq={}",
        msgs.len(),
        msgs.first().map(|m| m.sequence).unwrap_or(0)
    );
    ensure!(
        has_more,
        "ReadCache::cap_chat_messages dropped older messages without setting has_more_before=true!"
    );
    world.hit("chat_long_history.read_cache_cap_sets_has_more_before");
    Ok(())
}

fn check_chat_history_cache_prepend_and_bounded_json(world: &mut SimWorld) -> Result<()> {
    let mut cache = ChatHistoryCache::new(Some("sess-long-history".into()));
    let tid = "thread:web-cache-long";
    let now_ms = world.now_ms();
    let tail_page: Vec<ChatMessage> = (101..=300)
        .map(|seq| make_chat_msg(tid, seq, now_ms, "web"))
        .collect();
    cache.store_full_page(tid, tail_page, now_ms);

    let older_page: Vec<ChatMessage> = (1..=100)
        .map(|seq| make_chat_msg(tid, seq, now_ms, "web"))
        .collect();
    cache.prepend_earlier_page(tid, older_page, now_ms + 10);

    let after_prepend = cache.messages(tid);
    ensure!(
        after_prepend.len() == 300 && after_prepend.first().map(|m| m.sequence) == Some(1),
        "ChatHistoryCache::prepend_earlier_page immediately dropped prepended older messages: len={} first_seq={:?}",
        after_prepend.len(),
        after_prepend.first().map(|m| m.sequence)
    );

    // Live delta and incremental page must NOT wipe prepended older messages.
    let delta_msg = make_chat_msg(tid, 301, now_ms, "web");
    let applied = cache.apply_delta_patch(
        tid,
        &ChatDeltaPatch::FullMessage { message: delta_msg },
        now_ms + 20,
    );
    ensure!(
        applied,
        "apply_delta_patch failed on expanded ChatHistoryCache"
    );
    let inc_msg = make_chat_msg(tid, 302, now_ms, "web");
    let _ = cache.merge_incremental_page(tid, 301, vec![inc_msg], now_ms + 30);

    let after_live = cache.messages(tid);
    ensure!(
        after_live.len() == 302 && after_live.first().map(|m| m.sequence) == Some(1),
        "ChatHistoryCache live delta/incremental wiped prepended older history: len={} first_seq={:?}",
        after_live.len(),
        after_live.first().map(|m| m.sequence)
    );

    // Serializing to JSON must keep disk payload bounded (<= 200) WITHOUT truncating in-memory messages.
    let serialized = cache.to_json_bounded();
    let in_mem_after_persist = cache.messages(tid);
    ensure!(
        in_mem_after_persist.len() == 302
            && in_mem_after_persist.first().map(|m| m.sequence) == Some(1),
        "to_json_bounded truncated in-memory expanded history: len={} first_seq={:?}",
        in_mem_after_persist.len(),
        in_mem_after_persist.first().map(|m| m.sequence)
    );
    let restored = ChatHistoryCache::from_json_lossy(&serialized, Some("sess-long-history"));
    let restored_msgs = restored.messages(tid);
    ensure!(
        restored_msgs.len() <= MAX_MESSAGES_PER_THREAD,
        "Serialized ChatHistoryCache exceeded bounded disk limit: len={}",
        restored_msgs.len()
    );
    world.hit("chat_long_history.chat_history_cache_prepend_and_bounded_json");
    Ok(())
}

fn check_card_timeline_expanded_retention(world: &mut SimWorld) -> Result<()> {
    let cid = "card-long-timeline";
    let now_ms = world.now_ms();
    let mut state = CardTimelineState::default();
    let mut writes = CommittedWrites::default();

    let tail: Vec<Event> = (101..=350)
        .map(|seq| make_timeline_event(cid, seq, now_ms))
        .collect();
    apply_tail_page(&mut state, tail, 350, true, Some(101), &mut writes, cid);

    let older: Vec<Event> = (1..=100)
        .map(|seq| make_timeline_event(cid, seq, now_ms))
        .collect();
    apply_older_page(&mut state, older, false, Some(1), &mut writes, cid);
    ensure!(
        state.events.len() == 350 && state.events.first().map(|e| e.sequence) == Some(1),
        "apply_older_page did not retain 1..=350: len={} first={:?}",
        state.events.len(),
        state.events.first().map(|e| e.sequence)
    );

    let inc = vec![make_timeline_event(cid, 351, now_ms)];
    apply_incremental_page(&mut state, inc, 351, &mut writes, cid);
    ensure!(
        state.events.len() == 351
            && state.events.first().map(|e| e.sequence) == Some(1)
            && state.events.len() > DESKTOP_CARD_TIMELINE_MAX_EVENTS,
        "CardTimeline apply_incremental_page evicted user-loaded older activity back to {DESKTOP_CARD_TIMELINE_MAX_EVENTS}: len={} first={:?}",
        state.events.len(),
        state.events.first().map(|e| e.sequence)
    );
    world.hit("chat_long_history.card_timeline_expanded_survives_incremental");
    Ok(())
}
