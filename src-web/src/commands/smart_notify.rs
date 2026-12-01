//! Commands for smart notifications (#107): preferences, VIP / muted
//! senders, the decision log and the digest.

use crate::events;
use crate::smart_notify::{load_prefs, NotifyPrefsRecord};
use crate::state::AppState;
use crate::{blocking::run_blocking, error::ApiError, state::AppStateRef};
use axum::{extract::State, http::HeaderMap, Json};
use pebble_core::{now_timestamp, PebbleError};
use pebble_store::notify::{NotificationLogRow, SenderPrefRow};
use serde::Deserialize;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;

type CmdResult<T> = std::result::Result<T, PebbleError>;

/// Defaults plus the accounts that override them.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NotifySettings {
    pub defaults: NotifyPrefsRecord,
    pub accounts: HashMap<String, NotifyPrefsRecord>,
}

pub fn get_notify_settings(state: &AppState) -> CmdResult<NotifySettings> {
    let mut accounts = HashMap::new();
    for (account_id, json) in state.store.list_notify_prefs_json()? {
        if account_id.is_empty() {
            continue;
        }
        if let Ok(prefs) = serde_json::from_str::<NotifyPrefsRecord>(&json) {
            accounts.insert(account_id, prefs);
        }
    }
    Ok(NotifySettings {
        defaults: load_prefs(&state.store, ""),
        accounts,
    })
}

/// Quiet hours must be within a day and must not start when they end
/// (an empty range would silently turn them off).
fn validate_quiet_hours(quiet: Option<pebble_notify::QuietHours>) -> CmdResult<()> {
    let Some(quiet) = quiet else {
        return Ok(());
    };
    if quiet.start_minute >= 24 * 60 || quiet.end_minute >= 24 * 60 {
        return Err(PebbleError::Validation(
            "Quiet hours must be within a day".into(),
        ));
    }
    if quiet.start_minute == quiet.end_minute {
        return Err(PebbleError::Validation(
            "Quiet hours must start and end at different times".into(),
        ));
    }
    Ok(())
}

/// Save preferences for an account, or the defaults when `account_id` is
/// empty / absent.
pub fn set_notify_prefs(
    state: &AppState,
    account_id: Option<String>,
    prefs: NotifyPrefsRecord,
) -> CmdResult<()> {
    validate_quiet_hours(prefs.quiet_hours)?;
    if prefs.model_assist {
        if let Some(account) = account_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .and_then(|id| state.store.get_account(id).ok().flatten())
        {
            if !crate::smart_notify::model_assist_allowed(&account) {
                return Err(PebbleError::Validation(
                    "AI help with notifications isn't available for Gmail accounts yet".into(),
                ));
            }
        }
    }
    let json = serde_json::to_string(&prefs).map_err(|e| PebbleError::Internal(e.to_string()))?;
    state.store.set_notify_prefs_json(
        account_id.as_deref().unwrap_or(""),
        &json,
        now_timestamp(),
    )?;
    let _ = state.emit(events::NOTIFY_CHANGED, ());
    Ok(())
}

/// Make an account follow the defaults again.
pub fn reset_account_notify_prefs(state: &AppState, account_id: String) -> CmdResult<()> {
    if account_id.is_empty() {
        return Err(PebbleError::Validation(
            "The defaults cannot be reset".into(),
        ));
    }
    state.store.delete_notify_prefs(&account_id)?;
    let _ = state.emit(events::NOTIFY_CHANGED, ());
    Ok(())
}

pub fn list_sender_prefs(state: &AppState) -> CmdResult<Vec<SenderPrefRow>> {
    state.store.list_sender_prefs()
}

/// Mark a sender (address or `@domain`) as VIP or muted, for one account or
/// all of them. Returns the normalised pattern.
pub fn set_sender_pref(
    state: &AppState,
    account_id: Option<String>,
    pattern: String,
    kind: String,
) -> CmdResult<String> {
    let stored = state.store.set_sender_pref(
        account_id.as_deref().unwrap_or(""),
        &pattern,
        &kind,
        now_timestamp(),
    )?;
    let _ = state.emit(events::NOTIFY_CHANGED, ());
    Ok(stored)
}

pub fn remove_sender_pref(
    state: &AppState,
    account_id: Option<String>,
    pattern: String,
) -> CmdResult<()> {
    state
        .store
        .remove_sender_pref(account_id.as_deref().unwrap_or(""), &pattern)?;
    let _ = state.emit(events::NOTIFY_CHANGED, ());
    Ok(())
}

/// A logged decision with enough of the message to show it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NotificationEntry {
    pub account_id: String,
    pub message_id: String,
    pub tier: String,
    pub reason: String,
    pub why: Option<String>,
    pub delivered: bool,
    pub created_at: i64,
    pub seen: bool,
    pub subject: String,
    pub from_name: String,
    pub from_address: String,
    pub thread_id: Option<String>,
    pub date: i64,
    /// The user's correction: `true` "should notify", `false` "not important".
    pub feedback: Option<bool>,
}

fn with_messages(
    state: &AppState,
    rows: Vec<NotificationLogRow>,
) -> CmdResult<Vec<NotificationEntry>> {
    let ids: Vec<String> = rows.iter().map(|row| row.message_id.clone()).collect();
    let messages: HashMap<String, pebble_core::Message> = state
        .store
        .get_messages_batch(&ids)?
        .into_iter()
        .map(|message| (message.id.clone(), message))
        .collect();
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            let message = messages.get(&row.message_id)?;
            if message.is_deleted {
                return None;
            }
            let feedback = state
                .store
                .notify_feedback_for(&row.account_id, &row.message_id)
                .ok()
                .flatten();
            Some(NotificationEntry {
                account_id: row.account_id,
                message_id: row.message_id,
                tier: row.tier,
                reason: row.reason,
                why: row.why,
                delivered: row.delivered,
                created_at: row.created_at,
                seen: row.seen_at.is_some(),
                subject: message.subject.clone(),
                from_name: message.from_name.clone(),
                from_address: message.from_address.clone(),
                thread_id: message.thread_id.clone(),
                date: message.date,
                feedback,
            })
        })
        .collect())
}

/// Recent decisions ("why was / wasn't I notified"), newest first.
pub fn list_notification_log(
    state: &AppState,
    limit: Option<u32>,
) -> CmdResult<Vec<NotificationEntry>> {
    let rows = state.store.list_notification_log(limit.unwrap_or(100))?;
    with_messages(state, rows)
}

/// Unseen digest entries, newest first.
pub fn list_digest(state: &AppState, limit: Option<u32>) -> CmdResult<Vec<NotificationEntry>> {
    let rows = state.store.list_unseen_digest(limit.unwrap_or(200))?;
    with_messages(state, rows)
}

pub fn mark_digest_seen(state: &AppState) -> CmdResult<usize> {
    let count = state.store.mark_digest_seen(now_timestamp())?;
    let _ = state.emit(events::NOTIFY_CHANGED, ());
    Ok(count)
}

/// Corrections in one direction after which a sender rule is suggested.
const SUGGEST_AFTER: u32 = 3;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FeedbackResult {
    pub sender: String,
    /// `vip` or `mute` when the user keeps correcting this sender the same
    /// way and has no rule for them yet.
    pub suggest: Option<String>,
}

/// The user says a message was not important (`important = false`) or
/// should have notified (`true`). Kept on this device; recent corrections
/// guide model-assisted notifications.
pub fn notify_feedback(
    state: &AppState,
    account_id: String,
    message_id: String,
    important: bool,
) -> CmdResult<FeedbackResult> {
    let message = state
        .store
        .get_message(&message_id)?
        .filter(|message| message.account_id == account_id)
        .ok_or_else(|| PebbleError::Validation("Message not found".into()))?;
    let count = state.store.record_notify_feedback(
        &account_id,
        &message_id,
        &message.from_address,
        &message.subject,
        important,
        now_timestamp(),
    )?;
    let has_rule = state
        .store
        .sender_pref_for(&account_id, &message.from_address)?
        .is_some();
    let suggest = (count >= SUGGEST_AFTER && !has_rule)
        .then(|| if important { "vip" } else { "mute" }.to_string());
    let _ = state.emit(events::NOTIFY_CHANGED, ());
    Ok(FeedbackResult {
        sender: message.from_address.trim().to_lowercase(),
        suggest,
    })
}

pub async fn dispatch(state: AppStateRef, command: &str, args: Value) -> Result<Value, ApiError> {
    macro_rules! call {
        ($name:ident, {$($field:ident: $ty:ty),* $(,)?}) => {{
            #[derive(Deserialize)] struct Args { $($field: $ty),* }
            let args: Args = serde_json::from_value(args).map_err(|e| ApiError::BadRequest(format!("invalid {command} args: {e}")))?;
            run_blocking(move || Ok(json!($name(&state, $(args.$field),*)?))).await
        }};
    }
    match command {
        "get_notify_settings" => {
            run_blocking(move || Ok(json!(get_notify_settings(&state)?))).await
        }
        "set_notify_prefs" => {
            call!(set_notify_prefs, {account_id: Option<String>, prefs: NotifyPrefsRecord})
        }
        "reset_account_notify_prefs" => call!(reset_account_notify_prefs, {account_id: String}),
        "list_sender_prefs" => run_blocking(move || Ok(json!(list_sender_prefs(&state)?))).await,
        "set_sender_pref" => {
            call!(set_sender_pref, {account_id: Option<String>, pattern: String, kind: String})
        }
        "remove_sender_pref" => {
            call!(remove_sender_pref, {account_id: Option<String>, pattern: String})
        }
        "list_notification_log" => call!(list_notification_log, {limit: Option<u32>}),
        "list_digest" => call!(list_digest, {limit: Option<u32>}),
        "mark_digest_seen" => run_blocking(move || Ok(json!(mark_digest_seen(&state)?))).await,
        "notify_feedback" => {
            call!(notify_feedback, {account_id: String, message_id: String, important: bool})
        }
        _ => Err(ApiError::NotFound(format!("unknown command: {command}"))),
    }
}

/// Browser delivery is acknowledged only after an authorized page creates the notification.
#[derive(Deserialize)]
pub struct DeliveryReceipt {
    account_id: String,
    message_keys: Vec<String>,
}

pub async fn acknowledge_delivery(
    State(state): State<AppStateRef>,
    headers: HeaderMap,
    Json(receipt): Json<DeliveryReceipt>,
) -> Result<Json<()>, ApiError> {
    crate::auth::require_auth(&state, &headers)?;
    run_blocking(move || {
        for key in receipt.message_keys {
            state
                .store
                .mark_notification_delivered(&receipt.account_id, &key)?;
        }
        let _ = state.emit(events::NOTIFY_CHANGED, ());
        Ok(())
    })
    .await?;
    Ok(Json(()))
}
