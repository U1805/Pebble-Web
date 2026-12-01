//! Commands for follow-ups and the agent activity feed (#107, M2).

use crate::events;
use crate::smart_notify::is_from_account;
use crate::state::AppState;
use crate::{blocking::run_blocking, error::ApiError, state::AppStateRef};
use pebble_core::{now_timestamp, PebbleError};
use pebble_store::agent::{AgentEvent, NewThreadWatch, ThreadWatch, WatchStart};
use pebble_store::Store;
use serde::Deserialize;
use serde_json::{json, Value};

type CmdResult<T> = std::result::Result<T, PebbleError>;

/// Follow a thread or an outgoing message.
///
/// - From a received / sent message (`message_id`): waits for a reply in
///   its thread from anyone else (or, for the user's own mail, from its
///   recipients).
/// - For mail being sent (`anchor` = `send:<id>`, no stored message yet):
///   waits for a reply from `participants` with the same subject.
///
/// Replies count from `starts_at` (when a scheduled send goes out; default
/// now) and only if newer than the message replied to.
#[allow(clippy::too_many_arguments)]
pub fn create_thread_watch(
    state: &AppState,
    account_id: String,
    message_id: Option<String>,
    subject: Option<String>,
    participants: Option<Vec<String>>,
    deadline: Option<i64>,
    anchor: Option<String>,
    starts_at: Option<i64>,
) -> CmdResult<ThreadWatch> {
    let watch = create_watch(
        &state.store,
        account_id,
        message_id,
        subject,
        participants,
        deadline,
        anchor,
        starts_at,
        now_timestamp(),
    )?;
    let _ = state.emit(events::AGENT_EVENTS_CHANGED, ());
    Ok(watch)
}

#[allow(clippy::too_many_arguments)]
fn create_watch(
    store: &Store,
    account_id: String,
    message_id: Option<String>,
    subject: Option<String>,
    participants: Option<Vec<String>>,
    deadline: Option<i64>,
    anchor: Option<String>,
    starts_at: Option<i64>,
    now: i64,
) -> CmdResult<ThreadWatch> {
    let mut start = WatchStart {
        sends_at: starts_at,
        after_date: None,
    };
    let mut input = NewThreadWatch {
        account_id: account_id.clone(),
        subject: subject.unwrap_or_default(),
        participants: participants.unwrap_or_default(),
        anchor_message_id: anchor,
        source: "ui".into(),
        deadline,
        ..Default::default()
    };
    if let Some(message_id) = message_id {
        let message = store
            .get_message(&message_id)?
            .ok_or_else(|| PebbleError::Validation("Message not found".into()))?;
        if message.account_id != account_id {
            return Err(PebbleError::Validation(
                "Message belongs to another account".into(),
            ));
        }
        let account = store
            .get_account(&account_id)?
            .ok_or_else(|| PebbleError::Validation("Account not found".into()))?;
        input.thread_id = message.thread_id.clone();
        // The message itself (and anything before it) isn't the answer.
        start.after_date = Some(message.date);
        if input.subject.is_empty() {
            input.subject = message.subject.clone();
        }
        if input.participants.is_empty() && is_from_account(&message, &account) {
            input.participants = message
                .to_list
                .iter()
                .chain(&message.cc_list)
                .map(|addr| addr.address.clone())
                .collect();
        }
        if input.anchor_message_id.is_none() {
            input.anchor_message_id = Some(message.id);
        }
    }
    store.create_thread_watch_starting(&input, now, start)
}

pub fn list_thread_watches(state: &AppState) -> CmdResult<Vec<ThreadWatch>> {
    // Active and paused, plus anything finished in the last week.
    state
        .store
        .list_thread_watches(now_timestamp() - 7 * 24 * 60 * 60)
}

pub fn get_thread_watch_for(
    state: &AppState,
    account_id: String,
    thread_id: String,
) -> CmdResult<Option<ThreadWatch>> {
    state.store.watch_for_thread(&account_id, &thread_id)
}

/// Pause, resume or cancel a follow-up, or change its deadline
/// (`clear_deadline` removes it).
pub fn update_thread_watch(
    state: &AppState,
    id: String,
    status: Option<String>,
    deadline: Option<i64>,
    clear_deadline: Option<bool>,
) -> CmdResult<Option<ThreadWatch>> {
    let deadline_change = if clear_deadline.unwrap_or(false) {
        Some(None)
    } else {
        deadline.map(Some)
    };
    let watch = state.store.update_thread_watch(
        &id,
        status.as_deref(),
        deadline_change,
        now_timestamp(),
    )?;
    let _ = state.emit(events::AGENT_EVENTS_CHANGED, ());
    Ok(watch)
}

/// Cancel the follow-up created for a send (used when sending fails).
pub fn cancel_send_follow_up(state: &AppState, anchor: String) -> CmdResult<usize> {
    let count = state
        .store
        .cancel_thread_watches_by_anchor(&anchor, now_timestamp())?;
    let _ = state.emit(events::AGENT_EVENTS_CHANGED, ());
    Ok(count)
}

pub fn list_agent_events(
    state: &AppState,
    limit: Option<u32>,
    before: Option<i64>,
) -> CmdResult<Vec<AgentEvent>> {
    state.store.list_agent_events(limit.unwrap_or(100), before)
}

pub fn count_unread_agent_events(state: &AppState) -> CmdResult<u32> {
    state.store.count_unread_agent_events()
}

pub fn mark_agent_events_read(state: &AppState, up_to: i64) -> CmdResult<usize> {
    // Only what the user saw: events up to the newest one shown.
    let count = state.store.mark_agent_events_read(up_to, now_timestamp())?;
    let _ = state.emit(events::AGENT_EVENTS_CHANGED, ());
    Ok(count)
}

pub fn dismiss_agent_event(state: &AppState, id: String) -> CmdResult<()> {
    state.store.dismiss_agent_event(&id, now_timestamp())?;
    let _ = state.emit(events::AGENT_EVENTS_CHANGED, ());
    Ok(())
}

/// Answer one of Pebble's messages with a quick reply and act on it:
///
/// - follow-up overdue: `wait` (`days`, default 2) extends the deadline,
///   `stop` cancels the follow-up;
/// - waiting for your reply: `later` (`days`, default 1) raises it again
///   then if still unanswered, `no_reply` never raises it again.
///
/// The choice is stored on the message so the conversation shows it.
pub fn resolve_agent_event(
    state: &AppState,
    id: String,
    action: String,
    days: Option<u32>,
) -> CmdResult<Option<AgentEvent>> {
    let updated = resolve_event(&state.store, &id, &action, days, now_timestamp())?;
    let _ = state.emit(events::AGENT_EVENTS_CHANGED, ());
    Ok(updated)
}

fn resolve_event(
    store: &Store,
    id: &str,
    action: &str,
    days: Option<u32>,
    now: i64,
) -> CmdResult<Option<AgentEvent>> {
    let event = store
        .get_agent_event(id)?
        .ok_or_else(|| PebbleError::Validation("Message not found".into()))?;
    let day = 24 * 60 * 60;
    let resolution = match (event.kind.as_str(), action) {
        ("watch_overdue", "wait") => {
            let days = days.unwrap_or(2).clamp(1, 30);
            let until = now + i64::from(days) * day;
            let watch = match &event.watch_id {
                Some(watch_id) => store.get_thread_watch(watch_id)?,
                None => None,
            };
            match watch.as_ref().map(|w| w.status.as_str()) {
                Some("active" | "paused") => {
                    store.update_thread_watch(
                        &event.watch_id.clone().unwrap_or_default(),
                        Some("active"),
                        Some(Some(until)),
                        now,
                    )?;
                    serde_json::json!({ "action": "wait", "days": days, "until": until, "at": now })
                }
                Some("done") => {
                    return Err(PebbleError::Validation(
                        "They already replied to this follow-up".into(),
                    ));
                }
                // Cancelled (or gone): nothing to wait for; it is stopped.
                _ => serde_json::json!({ "action": "stop", "at": now }),
            }
        }
        ("watch_overdue", "stop") => {
            if let Some(watch_id) = &event.watch_id {
                store.update_thread_watch(watch_id, Some("cancelled"), None, now)?;
            }
            serde_json::json!({ "action": "stop", "at": now })
        }
        ("awaiting_reply", "later") => {
            let days = days.unwrap_or(1).clamp(1, 30);
            serde_json::json!({ "action": "later", "days": days, "until": now + i64::from(days) * day, "at": now })
        }
        ("awaiting_reply", "no_reply") => serde_json::json!({ "action": "no_reply", "at": now }),
        // What the user did with a draft an MCP client proposed (the client
        // can ask with mail_proposal_status).
        ("draft_proposal", "opened" | "dismissed") => {
            serde_json::json!({ "action": action, "at": now })
        }
        // A deadline handled ("done") or misread ("not_deadline"). Settling
        // the reminder settles the deadline too, so it isn't raised again.
        ("deadline" | "deadline_soon", "done") | ("deadline", "not_deadline") => {
            let resolution = serde_json::json!({ "action": action, "at": now });
            if let Some(message_id) = &event.message_id {
                for kind in ["deadline", "deadline_soon"] {
                    for other in store.open_agent_events(kind, Some(message_id))? {
                        if other.id != event.id {
                            store.resolve_agent_event(&other.id, &resolution, now)?;
                        }
                    }
                }
            }
            resolution
        }
        (kind, action) => {
            return Err(PebbleError::Validation(format!(
                "Can't answer {kind} with {action}"
            )));
        }
    };
    store.resolve_agent_event(id, &resolution, now)
}

pub async fn dispatch(state: AppStateRef, command: &str, args: Value) -> Result<Value, ApiError> {
    macro_rules! call {
        ($name:ident, {$($field:ident: $ty:ty),* $(,)?}) => {{
            #[derive(Deserialize)]
            struct Args { $($field: $ty),* }
            let args: Args = serde_json::from_value(args)
                .map_err(|e| ApiError::BadRequest(format!("invalid {command} args: {e}")))?;
            run_blocking(move || Ok(json!($name(&state, $(args.$field),*)?))).await
        }};
    }
    match command {
        "create_thread_watch" => call!(create_thread_watch, {
            account_id: String, message_id: Option<String>, subject: Option<String>,
            participants: Option<Vec<String>>, deadline: Option<i64>, anchor: Option<String>,
            starts_at: Option<i64>,
        }),
        "get_thread_watch_for" => {
            call!(get_thread_watch_for, {account_id: String, thread_id: String})
        }
        "update_thread_watch" => call!(update_thread_watch, {
            id: String, status: Option<String>, deadline: Option<i64>, clear_deadline: Option<bool>,
        }),
        "cancel_send_follow_up" => call!(cancel_send_follow_up, {anchor: String}),
        "list_agent_events" => call!(list_agent_events, {limit: Option<u32>, before: Option<i64>}),
        "dismiss_agent_event" => call!(dismiss_agent_event, {id: String}),
        "resolve_agent_event" => {
            call!(resolve_agent_event, {id: String, action: String, days: Option<u32>})
        }
        "list_thread_watches" => {
            run_blocking(move || Ok(json!(list_thread_watches(&state)?))).await
        }
        "count_unread_agent_events" => {
            run_blocking(move || Ok(json!(count_unread_agent_events(&state)?))).await
        }
        "mark_agent_events_read" => {
            call!(mark_agent_events_read, {up_to: i64})
        }
        _ => Err(ApiError::NotFound(format!("unknown command: {command}"))),
    }
}
