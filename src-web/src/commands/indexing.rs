//! Batched rule application, search indexing and browser mail events.
use crate::{commands::messages::queue_mail_op, events, smart_notify};
use pebble_core::PebbleError;
use pebble_rules::RuleEngine;
use pebble_search::TantivySearch;
use pebble_store::Store;
use serde_json::json;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use tokio::sync::{broadcast, mpsc};
use tracing::{error, info, warn};

/// Serialises "read latest DB state, then write the search index" sections
/// between the live indexer, the full rebuild and other removers, so a stale
/// snapshot can never overwrite a newer one (e.g. the rebuild re-adding a
/// message the indexer just removed). Hold it only around short batches.
static SEARCH_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(crate) fn search_write_guard() -> std::sync::MutexGuard<'static, ()> {
    SEARCH_WRITE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Rebuild the search index from all messages in the store.
///
/// Walks live messages once each in rowid order (`rowid > cursor`, never
/// OFFSET), so every batch is a cheap range seek and Gmail messages with
/// several labels are indexed exactly once with all folder IDs attached.
///
/// Safe to run while sync workers are active: messages committed before the
/// clear are visited by the walk, and anything stored afterwards is indexed
/// by the live indexer; each batch holds [`search_write_guard`] so the two
/// never interleave a read-then-write.
pub fn do_reindex(store: &Store, search: &TantivySearch) -> std::result::Result<u32, PebbleError> {
    const BATCH_SIZE: u32 = 500;
    const COMMIT_EVERY: u32 = 5_000;

    {
        let _guard = search_write_guard();
        search.clear_index()?;
    }

    let mut count: u32 = 0;
    let mut since_commit: u32 = 0;
    let mut after_rowid = 0i64;
    loop {
        let _guard = search_write_guard();
        let messages = store.list_full_messages_after_rowid(after_rowid, BATCH_SIZE)?;
        let Some((last_rowid, _)) = messages.last() else {
            break;
        };
        after_rowid = *last_rowid;

        let ids: Vec<String> = messages.iter().map(|(_, m)| m.id.clone()).collect();
        let mut folder_map = store.get_message_folder_ids_batch(&ids)?;
        let batch: Vec<_> = messages
            .into_iter()
            .map(|(_, msg)| {
                let folder_ids = folder_map.remove(&msg.id).unwrap_or_default();
                (msg, folder_ids)
            })
            .collect();
        let batch_len = batch.len() as u32;
        if let Err(e) = search.index_messages_batch(&batch) {
            warn!("Failed to index batch of {} messages: {}", batch_len, e);
        } else {
            count += batch_len;
            since_commit += batch_len;
        }
        if since_commit >= COMMIT_EVERY {
            // Periodic commits keep search usable during long rebuilds.
            search.commit()?;
            since_commit = 0;
        }
    }

    search.commit()?;
    info!("Reindexed {} messages", count);
    Ok(count)
}

fn new_mail_event_payload(stored: &pebble_mail::StoredMessage) -> serde_json::Value {
    serde_json::json!({
        "account_id": stored.message.account_id,
        "message_id": stored.message.id,
        "folder_ids": stored.folder_ids,
        "thread_id": stored.message.thread_id,
        "subject": stored.message.subject,
        "from": stored.message.from_address,
        "received_at": stored.message.date,
    })
}

fn new_mail_notification_body(
    stored: &pebble_mail::StoredMessage,
    labels: &super::notifications::NotificationLabels,
) -> String {
    let sender = if stored.message.from_name.trim().is_empty() {
        stored.message.from_address.trim()
    } else {
        stored.message.from_name.trim()
    };
    let subject = stored.message.subject.trim();

    match (sender.is_empty(), subject.is_empty()) {
        (true, true) => labels.new_message_fallback.clone(),
        (true, false) => subject.to_string(),
        (false, true) => sender.to_string(),
        (false, false) => format!("{sender}: {subject}"),
    }
}

/// At most this many individual notifications per account per flush; a
/// larger burst (catch-up after sleep, bulk arrival) becomes one summary.
const MAX_INDIVIDUAL_NOTIFICATIONS: usize = 3;

/// A notification-eligible message, trimmed to what the toast needs.
#[derive(Debug, Clone)]
pub(crate) struct NotifyItem {
    pub(crate) account_id: String,
    pub(crate) message_id: String,
    pub(crate) message_key: String,
    pub(crate) body: String,
    pub(crate) date: i64,
}

/// Decide which toasts to show for one flush: per account, up to
/// [`MAX_INDIVIDUAL_NOTIFICATIONS`] individual toasts, otherwise a single
/// summary that opens the newest message. Returns `(body, account, message)`.
fn plan_notifications(
    items: Vec<NotifyItem>,
    labels: &super::notifications::NotificationLabels,
) -> Vec<(String, String, String, Vec<String>)> {
    let mut by_account: Vec<(String, Vec<NotifyItem>)> = Vec::new();
    for item in items {
        match by_account
            .iter_mut()
            .find(|(account, _)| *account == item.account_id)
        {
            Some((_, list)) => list.push(item),
            None => by_account.push((item.account_id.clone(), vec![item])),
        }
    }
    let mut toasts = Vec::new();
    for (account_id, mut list) in by_account {
        if list.len() <= MAX_INDIVIDUAL_NOTIFICATIONS {
            toasts.extend(list.into_iter().map(|item| {
                (
                    item.body,
                    item.account_id,
                    item.message_id,
                    vec![item.message_key],
                )
            }));
        } else {
            list.sort_by_key(|item| item.date);
            let newest = list.last().expect("non-empty");
            toasts.push((
                labels.summary(list.len(), &newest.body),
                account_id,
                newest.message_id.clone(),
                list.iter().map(|item| item.message_key.clone()).collect(),
            ));
        }
    }
    toasts
}

pub(crate) fn send_planned_notifications(state: &crate::state::AppState, items: Vec<NotifyItem>) {
    emit_notifications(
        &state.ws_broadcast,
        &state.notification_labels.labels(),
        items,
    );
}

fn emit_notifications(
    broadcast: &broadcast::Sender<String>,
    labels: &super::notifications::NotificationLabels,
    items: Vec<NotifyItem>,
) {
    for (body, account, message, keys) in plan_notifications(items, labels) {
        crate::browser_notifications::emit_browser_notification(
            broadcast,
            &labels.new_mail_title,
            &body,
            Some(&account),
            Some(&message),
            crate::browser_notifications::NotificationKind::NewMail,
            Some(&keys),
        );
    }
}

/// Replay crash-recovery search operations. Only operations that were applied
/// successfully are eligible for clearing, and their markers remain durable
/// until the Tantivy commit itself succeeds.
pub(crate) fn recover_pending_search_operations(
    store: &Store,
    search: &TantivySearch,
) -> pebble_core::Result<usize> {
    let _guard = search_write_guard();
    let pending = store.list_search_pending()?;
    let mut applied_ids = Vec::with_capacity(pending.len());
    for (message_id, operation) in pending {
        let result = if operation == "remove" {
            search.remove_message(&message_id)
        } else {
            match store.get_message(&message_id) {
                Ok(Some(message)) if !message.is_deleted => {
                    match store.get_message_folder_ids(&message_id) {
                        Ok(folder_ids) if !folder_ids.is_empty() => {
                            search.index_message(&message, &folder_ids)
                        }
                        Ok(_) => search.remove_message(&message_id),
                        Err(error) => Err(error),
                    }
                }
                Ok(_) => search.remove_message(&message_id),
                Err(error) => Err(error),
            }
        };
        match result {
            Ok(()) => applied_ids.push(message_id),
            Err(error) => warn!(
                "Failed to recover search operation for message {}: {}",
                message_id, error
            ),
        }
    }

    if applied_ids.is_empty() {
        return Ok(0);
    }
    search.commit()?;
    store.clear_search_pending(&applied_ids)?;
    Ok(applied_ids.len())
}

/// Flush policy for the live indexer: commit after this many documents or
/// this long after the first unflushed message, whichever comes first.
const FLUSH_MAX_DOCS: usize = 1_000;
const FLUSH_MAX_DELAY: std::time::Duration = std::time::Duration::from_secs(2);

/// Result of processing one flush window on a blocking thread.
#[derive(Default)]
struct FlushOutcome {
    /// One coalesced `mail:new` payload per account.
    events: Vec<serde_json::Value>,
    notifications: Vec<NotifyItem>,
    triaged: Vec<smart_notify::Triaged>,
    agent_events_changed: bool,
    model_candidates: Vec<crate::model_triage::ModelCandidate>,
}

/// Receive newly stored messages from the sync worker, apply rules, index
/// them for search and notify the frontend.
///
/// Messages are processed in flush windows (≤ [`FLUSH_MAX_DOCS`] or
/// [`FLUSH_MAX_DELAY`]); each window does one batched DB read, one Tantivy
/// commit, and emits at most one `mail:new` per account (same event name and
/// payload shape as before; `folder_ids` is the union for that account).
/// All store/index work runs on the blocking pool.
pub(crate) async fn index_new_messages(
    search: &Arc<TantivySearch>,
    store: &Arc<Store>,
    rx: &mut mpsc::UnboundedReceiver<pebble_mail::StoredMessage>,
    broadcast: broadcast::Sender<String>,
    notification_labels: &super::notifications::NotificationState,
    model_triage: &crate::model_triage::Sender,
) {
    let mut engine: Option<Arc<RuleEngine>> = None;
    let mut rules_fingerprint: Option<String> = None;
    let mut reconciliation_pending_ids: Vec<String> = Vec::new();
    let mut closed = false;

    while !closed {
        let Some(first) = rx.recv().await else {
            break;
        };
        let mut batch = vec![first];
        let deadline = tokio::time::Instant::now() + FLUSH_MAX_DELAY;
        while batch.len() < FLUSH_MAX_DOCS {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some(stored)) => batch.push(stored),
                Ok(None) => {
                    closed = true;
                    break;
                }
                Err(_) => break,
            }
        }

        // Reload rules only when the rules' content changed (see
        // `pebble_store::rules::rules_fingerprint`).
        match store
            .with_read_async(pebble_store::rules::rules_fingerprint)
            .await
        {
            Ok(fingerprint) if rules_fingerprint.as_deref() != Some(fingerprint.as_str()) => {
                let store = Arc::clone(store);
                match tokio::task::spawn_blocking(move || store.list_rules()).await {
                    Ok(Ok(rules)) => {
                        engine = (!rules.is_empty()).then(|| Arc::new(RuleEngine::new(&rules)));
                        if let Some(ref e) = engine {
                            info!("Rule engine loaded with {} rules", e.rule_count());
                        }
                        rules_fingerprint = Some(fingerprint);
                    }
                    Ok(Err(e)) => warn!("Failed to load rules: {e}"),
                    Err(e) => warn!("Failed to load rules: {e}"),
                }
            }
            Ok(_) => {}
            Err(e) => warn!("Failed to check rules for changes: {e}"),
        }

        let labels = notification_labels.labels();
        let labels_for_batch = labels.clone();
        let search_for_batch = Arc::clone(search);
        let store_for_batch = Arc::clone(store);
        let engine_for_batch = engine.clone();
        let mut pending_ids = std::mem::take(&mut reconciliation_pending_ids);
        let result = tokio::task::spawn_blocking(move || {
            let outcome = process_flush_window(
                &store_for_batch,
                &search_for_batch,
                engine_for_batch.as_deref(),
                batch,
                &mut pending_ids,
                &labels_for_batch,
            );
            (outcome, pending_ids)
        })
        .await;
        let outcome = match result {
            Ok((outcome, pending_ids)) => {
                reconciliation_pending_ids = pending_ids;
                outcome
            }
            Err(e) => {
                error!("Search indexing task failed: {e}");
                continue;
            }
        };

        for payload in outcome.events {
            let _ = broadcast.send(json!({"type":events::MAIL_NEW,"payload":payload}).to_string());
        }
        if !outcome.triaged.is_empty() {
            let _ =
                broadcast.send(json!({"type":events::NOTIFY_CHANGED,"payload":null}).to_string());
        }
        if outcome.agent_events_changed {
            let _ = broadcast
                .send(json!({"type": events::AGENT_EVENTS_CHANGED, "payload": null}).to_string());
        }
        emit_notifications(&broadcast, &labels, outcome.notifications);
        if !outcome.model_candidates.is_empty()
            && model_triage.send(outcome.model_candidates).is_err()
        {
            warn!("Model-assisted notification worker stopped; pending decisions remain persisted");
        }
    }
}

/// Apply rules, refresh the search documents of a flush window from the
/// latest DB state (one batched read), and commit once.
fn process_flush_window(
    store: &Store,
    search: &TantivySearch,
    engine: Option<&RuleEngine>,
    batch: Vec<pebble_mail::StoredMessage>,
    reconciliation_pending_ids: &mut Vec<String>,
    labels: &super::notifications::NotificationLabels,
) -> FlushOutcome {
    let mut outcome = FlushOutcome::default();
    let mut triage = smart_notify::TriageCache::default();
    let minute_of_day = smart_notify::local_minute_of_day();
    let now = pebble_core::now_timestamp();
    // account_id -> (newest stored message, union of folder ids)
    let mut per_account: Vec<(String, usize, Vec<String>)> = Vec::new();

    for (idx, stored) in batch.iter().enumerate() {
        if stored.reconciliation {
            continue;
        }
        let account_id = &stored.message.account_id;
        match per_account
            .iter_mut()
            .find(|(account, _, _)| account == account_id)
        {
            Some((_, newest, folders)) => {
                if stored.message.date >= batch[*newest].message.date {
                    *newest = idx;
                }
                for folder_id in &stored.folder_ids {
                    if !folders.contains(folder_id) {
                        folders.push(folder_id.clone());
                    }
                }
            }
            None => per_account.push((account_id.clone(), idx, stored.folder_ids.clone())),
        }

        // Rules run first so the notification decision sees what they did
        // (a rule that marks read or files the message away must not notify).
        let actions = engine
            .map(|engine| engine.evaluate(&stored.message))
            .unwrap_or_default();
        for action in &actions {
            if let Err(e) = apply_rule_action(store, account_id, &stored.message.id, action) {
                warn!("Rule action failed for message {}: {e}", stored.message.id);
            }
        }

        if let Err(e) = store.record_message_signals(&stored.message.id, stored.signals) {
            warn!(
                "Failed to record signals for message {}: {e}",
                stored.message.id
            );
        }
        if let Some(account) = triage.account(store, account_id) {
            if smart_notify::is_from_account(&stored.message, &account) {
                if let Err(e) = store.note_sent_recipients(&stored.message) {
                    warn!(
                        "Failed to note recipients of sent message {}: {e}",
                        stored.message.id
                    );
                }
            }
        }

        let from_self = triage
            .account(store, account_id)
            .is_some_and(|account| smart_notify::is_from_account(&stored.message, &account));
        let watch = triage.matching_watch(store, &stored.message, from_self);
        // A person's reply completes the follow-up whatever happens next: a
        // list header, a server filter or a rule may keep it from notifying,
        // and some syncs store new mail without notifying at all (then the
        // conversation entry notifies instead). Auto-replies and bots don't
        // count; matching ignores mail older than the follow-up.
        let machine_reply = stored.signals.auto_submitted
            || pebble_notify::is_automated_sender(
                &stored.message.from_address,
                &stored.message.from_name,
            );
        let watch = match (watch, machine_reply) {
            (Some(watch), false) => {
                if smart_notify::complete_watch(store, &watch, &stored.message, now, !stored.notify)
                {
                    outcome.agent_events_changed = true;
                }
                triage.forget_watch(account_id, &watch.id);
                Some(watch)
            }
            (watch, _) => watch,
        };
        if !stored.notify {
            // First sync, backfill and repairs are never notified or logged.
            continue;
        }
        let facts = smart_notify::gather_facts(
            store,
            &mut triage,
            stored,
            smart_notify::RuleEffect::from_actions(&actions),
            watch.is_some(),
        );
        let prefs = triage.prefs(store, account_id);
        let decision = pebble_notify::decide(&facts, &prefs.to_prefs(), minute_of_day);
        let triaged = smart_notify::Triaged {
            account_id: account_id.clone(),
            message_id: stored.message.id.clone(),
            message_key: pebble_store::notify::notification_message_key(&stored.message),
            decision,
        };
        if triaged.decision.tier == pebble_notify::Tier::Silent
            && matches!(triaged.decision.reason, pebble_notify::Reason::Backfill)
        {
            continue;
        }
        let model_assisted = triaged.decision.model_candidate
            && prefs.model_assist
            && triage
                .account(store, account_id)
                .is_some_and(|account| smart_notify::model_assist_allowed(&account));
        // Held for the model: logged as pending, so a crash or a quit during
        // the call can't lose it (stale pending rows go to the digest).
        let logged = if model_assisted {
            let mut pending = triaged.clone();
            pending.decision.reason = pebble_notify::Reason::ModelPending;
            smart_notify::record(store, &pending, now)
        } else {
            smart_notify::record(store, &triaged, now)
        };
        if !logged {
            continue;
        }
        // Deadlines in mail that reaches the user (not bulk: "offer ends
        // Friday" is not a deadline).
        let has_deadline = triaged.decision.tier != pebble_notify::Tier::Silent
            && !matches!(triaged.decision.reason, pebble_notify::Reason::Bulk)
            && crate::deadlines::detect(store, &stored.message, now);
        outcome.agent_events_changed |= has_deadline;
        let notify_item = NotifyItem {
            account_id: account_id.clone(),
            message_id: stored.message.id.clone(),
            message_key: triaged.message_key.clone(),
            body: new_mail_notification_body(stored, labels),
            date: stored.message.date,
        };
        if model_assisted {
            outcome
                .model_candidates
                .push(crate::model_triage::ModelCandidate {
                    triaged: triaged.clone(),
                    prefs: prefs.clone(),
                    message: stored.message.clone(),
                    to_me: facts.to_me,
                    known_contact: facts.sender_is_favorite || facts.sender_known,
                    times_user_wrote: store
                        .sent_count_to(account_id, &stored.message.from_address)
                        .unwrap_or(0),
                    automated: pebble_notify::is_automated(&facts),
                    notify: notify_item,
                    has_deadline,
                });
        } else if triaged.decision.tier == pebble_notify::Tier::Interrupt {
            outcome.notifications.push(notify_item);
        }
        outcome.triaged.push(triaged);
    }

    for (_, newest, folders) in per_account {
        let mut payload = new_mail_event_payload(&batch[newest]);
        payload["folder_ids"] = json!(folders);
        outcome.events.push(payload);
    }

    let mut ids: Vec<String> = Vec::with_capacity(batch.len());
    let mut seen = HashSet::new();
    for stored in &batch {
        if seen.insert(stored.message.id.as_str()) {
            ids.push(stored.message.id.clone());
        }
    }

    {
        let _guard = search_write_guard();
        let refreshed = store.get_messages_batch(&ids).and_then(|messages| {
            store
                .get_message_folder_ids_batch(&ids)
                .map(|folders| (messages, folders))
        });
        let (messages, mut folder_map) = match refreshed {
            Ok(value) => value,
            Err(e) => {
                warn!(
                    "Failed to reload {} messages before indexing: {e}",
                    ids.len()
                );
                return outcome;
            }
        };
        let mut live: HashMap<String, pebble_core::Message> = messages
            .into_iter()
            .filter(|message| !message.is_deleted)
            .map(|message| (message.id.clone(), message))
            .collect();
        let mut docs = Vec::new();
        let mut applied = HashSet::new();
        for id in &ids {
            let folder_ids = folder_map.remove(id).unwrap_or_default();
            match live.remove(id) {
                Some(message) if !folder_ids.is_empty() => docs.push((message, folder_ids)),
                _ => match search.remove_message(id) {
                    Ok(()) => {
                        applied.insert(id.clone());
                    }
                    Err(e) => warn!("Failed to remove stale search document {id}: {e}"),
                },
            }
        }
        if !docs.is_empty() {
            match search.index_messages_batch(&docs) {
                Ok(()) => applied.extend(docs.iter().map(|(message, _)| message.id.clone())),
                Err(e) => warn!("Failed to index batch of {} messages: {e}", docs.len()),
            }
        }

        for stored in &batch {
            if stored.reconciliation
                && applied.contains(&stored.message.id)
                && !reconciliation_pending_ids.contains(&stored.message.id)
            {
                reconciliation_pending_ids.push(stored.message.id.clone());
            }
        }

        if let Err(e) =
            commit_search_batch_and_clear_recovery(search, store, reconciliation_pending_ids)
        {
            // Documents stay buffered in the writer and markers are kept;
            // the next flush retries the commit.
            error!("Failed to commit search index: {e}");
        }
    }
    outcome
}

fn commit_search_batch_and_clear_recovery(
    search: &TantivySearch,
    store: &Store,
    reconciliation_pending_ids: &mut Vec<String>,
) -> pebble_core::Result<()> {
    finalize_recovery_markers_after_commit(store, reconciliation_pending_ids, || search.commit())
}

fn finalize_recovery_markers_after_commit(
    store: &Store,
    reconciliation_pending_ids: &mut Vec<String>,
    commit: impl FnOnce() -> pebble_core::Result<()>,
) -> pebble_core::Result<()> {
    commit()?;
    if !reconciliation_pending_ids.is_empty() {
        store.clear_search_pending(reconciliation_pending_ids)?;
        reconciliation_pending_ids.clear();
    }
    Ok(())
}

/// Apply a single rule action to a message.
fn apply_rule_action(
    store: &Store,
    account_id: &str,
    message_id: &str,
    action: &pebble_rules::types::RuleAction,
) -> pebble_core::Result<()> {
    use pebble_rules::types::RuleAction;
    match action {
        RuleAction::MarkRead => {
            if queue_remote_rule_action(store, account_id, message_id, action)? {
                info!("Rule: queued remote mark-read for message {}", message_id);
                return Ok(());
            }
            store.update_message_flags(message_id, Some(true), None)?;
            info!("Rule: marked message {} as read", message_id);
        }
        RuleAction::Archive => {
            if queue_remote_rule_action(store, account_id, message_id, action)? {
                info!("Rule: queued remote archive for message {}", message_id);
                return Ok(());
            }
            if let Some(archive_folder) =
                store.find_folder_by_role(account_id, pebble_core::FolderRole::Archive)?
            {
                store.move_message_to_folder(message_id, &archive_folder.id)?;
                info!(
                    "Rule: archived message {} to folder {}",
                    message_id, archive_folder.name
                );
            } else {
                store.soft_delete_message(message_id)?;
                info!(
                    "Rule: archived (soft-deleted) message {} (no archive folder)",
                    message_id
                );
            }
        }
        RuleAction::AddLabel(label) => {
            store.add_label(message_id, label)?;
            info!("Rule: added label '{}' to message {}", label, message_id);
        }
        RuleAction::MoveToFolder(folder_name) => {
            if queue_remote_rule_action(store, account_id, message_id, action)? {
                info!(
                    "Rule: queued remote move for message {} to folder '{}'",
                    message_id, folder_name
                );
                return Ok(());
            }
            if let Some(target_folder) = store.find_folder_by_name(account_id, folder_name)? {
                store.move_message_to_folder(message_id, &target_folder.id)?;
                info!(
                    "Rule: moved message {} to folder '{}'",
                    message_id, target_folder.name
                );
            } else {
                warn!(
                    "Rule: target folder '{}' not found for account {}",
                    folder_name, account_id
                );
            }
        }
        RuleAction::SetKanbanColumn(column) => {
            let now = pebble_core::now_timestamp();
            let card = pebble_core::KanbanCard {
                message_id: message_id.to_string(),
                column: column.clone(),
                position: 0,
                created_at: now,
                updated_at: now,
            };
            store.upsert_kanban_card(&card)?;
            info!(
                "Rule: added message {} to kanban column {:?}",
                message_id, column
            );
        }
    }
    Ok(())
}

fn queue_remote_rule_action(
    store: &Store,
    account_id: &str,
    message_id: &str,
    action: &pebble_rules::types::RuleAction,
) -> pebble_core::Result<bool> {
    use crate::commands::gmail_labels::gmail_move_label_delta;
    use crate::commands::messages::provider_dispatch::{
        archives_without_folder, folder_change, remote_ids_are_folder_scoped,
    };
    use pebble_core::{FolderRole, ProviderType};
    use pebble_rules::types::RuleAction;
    use pebble_store::pending_ops::{FlagsOp, MailOp};

    let Some(account) = store.get_account(account_id)? else {
        return Ok(false);
    };
    let Some(message) = store.get_message(message_id)? else {
        return Ok(false);
    };
    if account.provider == ProviderType::Pop3 {
        return Ok(false);
    }
    let source_folder = store
        .get_message_folder_ids(message_id)?
        .into_iter()
        .next()
        .and_then(|folder_id| {
            store
                .list_folders(account_id)
                .ok()?
                .into_iter()
                .find(|folder| folder.id == folder_id)
        });

    let op = match action {
        RuleAction::MarkRead => {
            if remote_ids_are_folder_scoped(&account.provider)
                && source_folder
                    .as_ref()
                    .is_some_and(|folder| folder.remote_id.starts_with("__local_"))
            {
                return Ok(false);
            }
            MailOp::UpdateFlags(FlagsOp {
                is_read: Some(true),
                is_starred: None,
                folder_remote_id: source_folder
                    .as_ref()
                    .map(|folder| folder.remote_id.clone()),
                ..FlagsOp::default()
            })
        }
        RuleAction::Archive => {
            let archive_folder = store.find_folder_by_role(account_id, FolderRole::Archive)?;
            if let Some(archive) = archive_folder.as_ref() {
                if archive.remote_id.starts_with("__local_") {
                    return Ok(false);
                }
            } else if !archives_without_folder(&account.provider) {
                return Ok(false);
            }
            MailOp::Archive(folder_change(
                source_folder.as_ref(),
                archive_folder.as_ref(),
            ))
        }
        RuleAction::MoveToFolder(folder_name) => {
            let Some(target_folder) = store.find_folder_by_name(account_id, folder_name)? else {
                return Ok(false);
            };
            if target_folder.remote_id.starts_with("__local_") {
                return Ok(false);
            }
            let mut change = folder_change(source_folder.as_ref(), Some(&target_folder));
            if account.provider == ProviderType::Gmail {
                // Record the exact label edit, decided against the folders
                // as they are now.
                let delta = gmail_move_label_delta(
                    source_folder
                        .as_ref()
                        .map(|folder| folder.remote_id.as_str()),
                    &target_folder.remote_id,
                    target_folder.role.clone(),
                );
                change.add_labels = Some(delta.add_labels);
                change.remove_labels = Some(delta.remove_labels);
            }
            MailOp::MoveToFolder(change)
        }
        RuleAction::AddLabel(_) | RuleAction::SetKanbanColumn(_) => return Ok(false),
    };
    // The rule's local change is applied when the op replays. If the op
    // cancels an opposite queued op instead, apply it locally right away.
    let outcome = queue_mail_op(store, &message, op, false, None)?;
    Ok(outcome != crate::commands::messages::RemoteMutationOutcome::LocalOnly)
}

#[cfg(test)]
mod tests;
