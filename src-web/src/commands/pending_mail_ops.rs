use serde_json::{json, Value};

use crate::error::ApiError;
use crate::state::{AppState, AppStateRef};

use super::compose::{self, LocalOutgoingState};
use super::messages::{
    connect_remote, execute_mail_op, refresh_search_document, refresh_search_documents,
    remove_search_documents,
};
use crate::blocking::run_blocking_borrowed;
use crate::commands::attachments::cleanup_staged_attachment_records;
use pebble_core::{FolderRole, PebbleError, ProviderType};
use pebble_store::pending_ops::{
    AbandonedPendingMailOp, MailOp, PendingMailOp, PendingMailOpCompensation,
    MAX_PENDING_MAIL_OP_ATTEMPTS,
};
use pebble_store::Store;
use tracing::{debug, warn};

const WORKER_INTERVAL_SECS: u64 = 30;
const WORKER_BATCH_LIMIT: i64 = 20;

pub async fn retry_failed_send(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    #[derive(serde::Deserialize)]
    struct Args {
        op_id: String,
        confirm_duplicate_risk: bool,
    }
    let args: Args = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid retry_failed_send args: {e}")))?;
    if !args.confirm_duplicate_risk {
        return Err(PebbleError::Validation(
            "Check Sent and confirm the risk of duplicate delivery before retrying".into(),
        )
        .into());
    }
    run_blocking_borrowed(|| state.store.retry_failed_send(&args.op_id))?;
    emit_pending_ops_changed(&state);
    Ok(Value::Null)
}

/// 待处理操作统计（失败/重试队列）。
pub async fn get_pending_mail_ops_summary(
    state: AppStateRef,
    args: Value,
) -> Result<Value, ApiError> {
    #[derive(serde::Deserialize)]
    struct Args {
        #[serde(default)]
        account_id: Option<String>,
    }
    let args: Args = serde_json::from_value(args).map_err(|e| {
        ApiError::BadRequest(format!("invalid get_pending_mail_ops_summary args: {e}"))
    })?;
    let s = state
        .store
        .pending_mail_ops_summary(args.account_id.as_deref())
        .map_err(ApiError::from_store)?;
    Ok(json!({
        "pending_count": s.pending_count,
        "in_progress_count": s.in_progress_count,
        "failed_count": s.failed_count,
        "total_active_count": s.total_active_count,
        "last_error": s.last_error,
        "updated_at": s.updated_at,
    }))
}

/// 列出账户的待处理操作。
pub async fn list_pending_mail_ops(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    #[derive(serde::Deserialize)]
    struct Args {
        #[serde(default)]
        account_id: Option<String>,
        #[serde(default)]
        limit: Option<i64>,
    }
    let args: Args = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid list_pending_mail_ops args: {e}")))?;
    let limit = args.limit.unwrap_or(100).clamp(1, 500);
    let ops = state
        .store
        .list_active_pending_mail_ops(args.account_id.as_deref(), limit)
        .map_err(ApiError::from_store)?;
    let items: Vec<Value> = ops
        .iter()
        .map(|op| {
            json!({
                "id": op.id,
                "account_id": op.account_id,
                "message_id": op.message_id,
                "op_type": op.op_type,
                "status": op.status.as_str(),
                "attempts": op.attempts,
                "last_error": op.last_error,
                "created_at": op.created_at,
                "updated_at": op.updated_at,
                "next_retry_at": op.next_retry_at,
            })
        })
        .collect();
    Ok(Value::Array(items))
}

/// 清理失败状态的操作（用户认可后）。
pub async fn dismiss_failed_pending_mail_ops(
    state: AppStateRef,
    args: Value,
) -> Result<Value, ApiError> {
    #[derive(serde::Deserialize)]
    struct Args {
        #[serde(default)]
        account_id: Option<String>,
    }
    let args: Args = serde_json::from_value(args).map_err(|e| {
        ApiError::BadRequest(format!("invalid dismiss_failed_pending_mail_ops args: {e}"))
    })?;
    let abandoned = run_blocking_borrowed(|| {
        state
            .store
            .dismiss_failed_pending_mail_ops_with_compensation(args.account_id.as_deref())
    })?;
    let dismissed = abandoned.len();
    if dismissed > 0 {
        finish_abandoned_ops(&state, abandoned).await;
    }
    Ok(json!(dismissed))
}

pub async fn run_pending_mail_ops_worker(state: AppStateRef) {
    let mut interval =
        tokio::time::interval(tokio::time::Duration::from_secs(WORKER_INTERVAL_SECS));
    if let Err(error) = run_blocking_borrowed(|| state.store.reset_in_progress_pending_mail_ops()) {
        warn!("Failed to reset interrupted pending mail ops: {error}");
    }

    loop {
        tokio::select! {
            biased;
            _ = state.runtime.shutdown.cancelled() => return,
            _ = interval.tick() => {}
        }
        if let Err(error) = process_pending_mail_ops(&state).await {
            warn!("Pending mail op worker pass failed: {error}");
        }
    }
}

pub async fn process_pending_mail_ops(state: &AppState) -> std::result::Result<usize, PebbleError> {
    let ops = run_blocking_borrowed(|| {
        state
            .store
            .list_retryable_pending_mail_ops(WORKER_BATCH_LIMIT)
    })?;
    let mut changed = false;
    let mut completed = 0usize;
    let mut abandoned = Vec::new();

    for op in ops {
        if state.runtime.shutdown.is_cancelled() {
            break;
        }
        run_blocking_borrowed(|| state.store.mark_pending_mail_op_in_progress(&op.id))?;
        changed = true;

        match replay_pending_mail_op(state, &op).await {
            Ok(()) => {
                run_blocking_borrowed(|| state.store.mark_pending_mail_op_done(&op.id))?;
                completed += 1;
            }
            Err(ReplayPendingMailOpError::Retryable(ref e)) if is_permanent_error(e) => {
                // Compensate before marking done so the revert sees this op
                // as the latest one for the message.
                abandoned.extend(compensate_abandoned(state, &op.id));
                run_blocking_borrowed(|| state.store.mark_pending_mail_op_done(&op.id))?;
                warn!(
                    "Pending mail op {} permanently failed (non-retryable): {e}",
                    op.id
                );
                completed += 1;
            }
            Err(ReplayPendingMailOpError::RemoteSendOutcomeUnknown(e)) => {
                let error = compose::send_outcome_unknown_message(&e);
                // If this write also fails, leave the row in_progress. Startup
                // recovery treats interrupted sends as outcome-unknown instead
                // of ever putting them back on the automatic retry queue.
                run_blocking_borrowed(|| {
                    state
                        .store
                        .mark_pending_mail_op_outcome_unknown(&op.id, &error)
                })?;
                warn!("Pending mail op {} has an unknown send outcome: {e}", op.id);
            }
            Err(ReplayPendingMailOpError::Retryable(e)) => {
                run_blocking_borrowed(|| {
                    state
                        .store
                        .mark_pending_mail_op_failed(&op.id, &e.to_string())
                })?;
                warn!("Pending mail op {} retry failed: {e}", op.id);
                if retries_exhausted_after_failure(op.attempts) {
                    warn!(
                        "Pending mail op {} gave up after {MAX_PENDING_MAIL_OP_ATTEMPTS} attempts",
                        op.id
                    );
                    abandoned.extend(compensate_abandoned(state, &op.id));
                }
            }
            Err(ReplayPendingMailOpError::SenderIdentityBlocked(e)) => {
                run_blocking_borrowed(|| {
                    state.store.mark_pending_mail_op_stopped(
                        &op.id,
                        &format!("Sender identity requires attention; no message was sent. {e}"),
                    )
                })?;
            }
        }
    }

    finish_abandoned_ops(state, abandoned).await;
    if changed {
        emit_pending_ops_changed(state);
    }
    Ok(completed)
}

fn retries_exhausted_after_failure(attempts_before_failure: i64) -> bool {
    attempts_before_failure + 1 >= MAX_PENDING_MAIL_OP_ATTEMPTS
}

fn compensate_abandoned(state: &AppState, op_id: &str) -> Option<AbandonedPendingMailOp> {
    crate::blocking::run_blocking_borrowed(|| {
        match state.store.compensate_abandoned_pending_mail_op(op_id) {
            Ok(result) => result,
            Err(e) => {
                warn!("Failed to compensate abandoned pending mail op {op_id}: {e}");
                None
            }
        }
    })
}

/// Accounts whose local state must be refreshed from the server after the
/// given ops were abandoned, and messages whose search docs need refreshing.
fn abandoned_followups(abandoned: &[AbandonedPendingMailOp]) -> (Vec<String>, Vec<String>) {
    let mut resync_accounts = Vec::new();
    let mut reverted_messages = Vec::new();
    for op in abandoned {
        match op.compensation {
            PendingMailOpCompensation::Reverted => {
                if !reverted_messages.contains(&op.message_id) {
                    reverted_messages.push(op.message_id.clone());
                }
            }
            PendingMailOpCompensation::NeedsResync => {
                if !resync_accounts.contains(&op.account_id) {
                    resync_accounts.push(op.account_id.clone());
                }
            }
            PendingMailOpCompensation::NotNeeded => {}
        }
    }
    (resync_accounts, reverted_messages)
}

/// After ops are abandoned: refresh search docs for reverted messages and ask
/// the sync worker for an authoritative refetch where no revert was possible.
async fn finish_abandoned_ops(state: &AppState, abandoned: Vec<AbandonedPendingMailOp>) {
    if abandoned.is_empty() {
        return;
    }
    let (resync_accounts, reverted_messages) = abandoned_followups(&abandoned);
    if let Err(e) = refresh_search_documents(state, &reverted_messages) {
        warn!("Failed to refresh search after reverting abandoned ops: {e}");
    }
    for account_id in resync_accounts {
        if let Err(e) = state
            .sync_manager
            .trigger_account(&account_id, "manual")
            .await
        {
            warn!("Failed to request resync for {account_id} after abandoned ops: {e}");
        }
    }
    emit_pending_ops_changed(state);
}

#[derive(Debug)]
enum ReplayPendingMailOpError {
    SenderIdentityBlocked(PebbleError),
    Retryable(PebbleError),
    RemoteSendOutcomeUnknown(PebbleError),
}

impl From<PebbleError> for ReplayPendingMailOpError {
    fn from(error: PebbleError) -> Self {
        Self::Retryable(error)
    }
}

fn classify_remote_send_receipt_write(
    result: std::result::Result<(), PebbleError>,
) -> std::result::Result<(), ReplayPendingMailOpError> {
    result.map_err(ReplayPendingMailOpError::RemoteSendOutcomeUnknown)
}

fn classify_remote_send_call(
    result: std::result::Result<(), PebbleError>,
) -> std::result::Result<(), ReplayPendingMailOpError> {
    match result {
        Err(error @ PebbleError::Network(_)) => {
            Err(ReplayPendingMailOpError::RemoteSendOutcomeUnknown(error))
        }
        Err(error) => Err(ReplayPendingMailOpError::Retryable(error)),
        Ok(()) => Ok(()),
    }
}

fn is_permanent_error(e: &PebbleError) -> bool {
    matches!(e, PebbleError::UnsupportedProvider(_))
}

pub(super) fn emit_pending_ops_changed(state: &AppState) {
    let _ = state.emit(crate::events::MAIL_PENDING_OPS_CHANGED, ());
}

async fn replay_pending_mail_op(
    state: &AppState,
    op: &PendingMailOp,
) -> std::result::Result<(), ReplayPendingMailOpError> {
    let Some(message) = run_blocking_borrowed(|| state.store.get_message(&op.message_id))? else {
        debug!("Pending mail op {} skipped because message is gone", op.id);
        return Ok(());
    };
    let Some(account) = run_blocking_borrowed(|| state.store.get_account(&op.account_id))? else {
        debug!("Pending mail op {} skipped because account is gone", op.id);
        return Ok(());
    };

    let envelope = op.envelope()?;
    match &envelope.op {
        MailOp::Send(_) => {
            if !envelope.remote_succeeded {
                replay_remote_send(state, &account, &message).await?;
                classify_remote_send_receipt_write(run_blocking_borrowed(|| {
                    state.store.mark_pending_mail_op_remote_succeeded(&op.id)
                }))?;
            }
        }
        MailOp::ManagedMove(managed) => {
            super::folder_management::replay_managed_move(state, &message, managed).await?;
        }
        // POP3 has no remote state; the local commit below is all there is.
        _ if account.provider == ProviderType::Pop3 => {}
        mutation => {
            let remote = connect_remote(state, &message.account_id, &account.provider).await?;
            let result = execute_mail_op(state, remote.as_ref(), &message, mutation).await;
            remote.close().await;
            result?;
        }
    }

    run_blocking_borrowed(|| {
        apply_pending_local_commit(&state.store, op)?;
        refresh_after_pending_commit(state, op)
    })?;
    Ok(())
}

async fn replay_remote_send(
    state: &AppState,
    account: &pebble_core::Account,
    message: &pebble_core::Message,
) -> std::result::Result<(), ReplayPendingMailOpError> {
    let attachment_paths =
        run_blocking_borrowed(|| state.store.list_attachments_by_message(&message.id))?
            .into_iter()
            .filter_map(|attachment| attachment.local_path)
            .collect::<Vec<_>>();
    let outgoing = compose::outgoing_message_from_stored(message, attachment_paths);
    pebble_mail::sender::sender_mailbox(&outgoing.from)
        .map_err(ReplayPendingMailOpError::SenderIdentityBlocked)?;
    // Preparation errors are pre-dispatch and must never become outcome-unknown.
    let (transport, verified_from) = compose::prepare_send_transport(state, account)
        .await
        .map_err(|error| {
            if matches!(error, PebbleError::Validation(_)) {
                ReplayPendingMailOpError::SenderIdentityBlocked(error)
            } else {
                ReplayPendingMailOpError::Retryable(error)
            }
        })?;
    replay_prepared_send(&outgoing, &verified_from, || transport.send(&outgoing)).await
}

async fn replay_prepared_send<F, Fut>(
    outgoing: &pebble_core::traits::OutgoingMessage,
    verified_from: &pebble_core::EmailAddress,
    send: F,
) -> std::result::Result<(), ReplayPendingMailOpError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = std::result::Result<(), PebbleError>>,
{
    if !outgoing
        .from
        .address
        .eq_ignore_ascii_case(&verified_from.address)
    {
        return Err(ReplayPendingMailOpError::SenderIdentityBlocked(PebbleError::Validation(
            "The queued message belongs to a different mailbox. Review it and compose a new message if needed.".into(),
        )));
    }
    classify_remote_send_call(send().await)
}

fn apply_pending_local_commit(
    store: &Store,
    op: &PendingMailOp,
) -> std::result::Result<(), PebbleError> {
    let envelope = op.envelope()?;
    let role_folder = |role: FolderRole| {
        store
            .find_folder_by_role(&op.account_id, role)
            .ok()
            .flatten()
            .map(|folder| folder.id)
    };
    let mut placeholder_attachments = Vec::new();
    match &envelope.op {
        MailOp::UpdateFlags(flags) => {
            store.update_message_flags(&op.message_id, flags.is_read, flags.is_starred)?;
        }
        MailOp::Archive(change) => {
            if let Some(folder_id) = change
                .target_id()
                .map(str::to_owned)
                .or_else(|| role_folder(FolderRole::Archive))
            {
                store.move_message_to_folder(&op.message_id, &folder_id)?;
            } else {
                store.soft_delete_message(&op.message_id)?;
            }
        }
        MailOp::Unarchive(change) | MailOp::Restore(change) => {
            let folder_id = change
                .target_id()
                .map(str::to_owned)
                .or_else(|| role_folder(FolderRole::Inbox))
                .ok_or_else(|| PebbleError::Internal("No restore target folder".to_string()))?;
            store.move_message_to_folder(&op.message_id, &folder_id)?;
        }
        MailOp::Delete(delete) => {
            crate::patch::batch_delete::finalize_pending_trash(
                store,
                &op.account_id,
                &op.message_id,
                delete.trash_folder_id.clone(),
            )?;
        }
        MailOp::DeletePermanent(_) => {
            store.hard_delete_messages(std::slice::from_ref(&op.message_id))?;
        }
        MailOp::MoveToFolder(change) => {
            let folder_id = change
                .target_id()
                .ok_or_else(|| PebbleError::Internal("No move target folder".to_string()))?;
            store.move_message_to_folder(&op.message_id, folder_id)?;
        }
        // The provider-aware replay commits membership and destination identity atomically.
        MailOp::ManagedMove(_) => {}
        MailOp::Send(send) => {
            let payload = envelope.op.payload();
            if compose::send_finalize_deletes_placeholder(&payload) {
                placeholder_attachments = store.list_attachments_by_message(&op.message_id)?;
                store.complete_outgoing_send(&op.message_id, &op.id, None)?;
            } else {
                let sent_folder_id = send.sent_folder_id.clone().map(Ok).unwrap_or_else(|| {
                    compose::ensure_local_outgoing_folder(
                        store,
                        &op.account_id,
                        LocalOutgoingState::Sent,
                    )
                    .map(|folder| folder.id)
                })?;
                store.complete_outgoing_send(&op.message_id, &op.id, Some(&sent_folder_id))?;
            }
        }
    }
    cleanup_staged_attachment_records(&placeholder_attachments);
    Ok(())
}

fn refresh_after_pending_commit(
    state: &AppState,
    op: &PendingMailOp,
) -> std::result::Result<(), PebbleError> {
    if op.op_type == "delete_permanent" {
        remove_search_documents(state, std::slice::from_ref(&op.message_id))
    } else {
        refresh_search_document(state, &op.message_id)
    }
}

#[cfg(test)]
fn remote_side_effect_already_applied(
    op: &PendingMailOp,
) -> std::result::Result<bool, PebbleError> {
    Ok(op.envelope()?.remote_succeeded)
}

#[cfg(test)]
mod tests {
    use super::{
        apply_pending_local_commit, classify_remote_send_call, classify_remote_send_receipt_write,
        remote_side_effect_already_applied, ReplayPendingMailOpError,
    };
    use crate::commands::compose;
    use crate::commands::messages::classify_remote_delete_result;
    use pebble_core::*;
    use pebble_store::Store;

    #[tokio::test]
    async fn queued_send_stops_before_dispatch_after_mailbox_address_changes() {
        for provider in [ProviderType::Imap, ProviderType::Pop3] {
            let store = Store::open_in_memory().unwrap();
            let mut account = test_account();
            account.provider = provider;
            store.insert_account(&account).unwrap();
            let mut message = test_message(&account.id);
            message.from_address = account.email.clone();
            message.from_name = "Original sender".into();
            store.insert_message(&message, &[]).unwrap();
            store
                .update_account_details(&account.id, "other@example.com", "New sender", None, None)
                .unwrap();
            let changed = store.get_account(&account.id).unwrap().unwrap();
            let stored = store.get_message(&message.id).unwrap().unwrap();
            let outgoing = compose::outgoing_message_from_stored(&stored, vec![]);
            let calls = std::cell::Cell::new(0);
            let result =
                super::replay_prepared_send(&outgoing, &changed.sender_identity(), || async {
                    calls.set(calls.get() + 1);
                    Ok(())
                })
                .await;
            assert!(matches!(
                result,
                Err(ReplayPendingMailOpError::SenderIdentityBlocked(_))
            ));
            assert_eq!(calls.get(), 0);
        }
    }

    #[tokio::test]
    async fn queued_send_keeps_original_name_when_only_name_changes() {
        let mut account = test_account();
        account.provider = ProviderType::Imap;
        let mut message = test_message(&account.id);
        message.from_address = account.email.to_uppercase();
        message.from_name = "Original sender".into();
        account.display_name = "New sender".into();
        let outgoing = compose::outgoing_message_from_stored(&message, vec![]);
        let calls = std::cell::Cell::new(0);
        super::replay_prepared_send(&outgoing, &account.sender_identity(), || async {
            calls.set(calls.get() + 1);
            assert_eq!(outgoing.from.name.as_deref(), Some("Original sender"));
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(calls.get(), 1);
    }

    fn test_account() -> Account {
        let now = now_timestamp();
        Account {
            account_label: None,
            provider_display_name: None,
            id: new_id(),
            email: "test@example.com".to_string(),
            display_name: "Test".to_string(),
            color: None,
            provider: ProviderType::Gmail,
            created_at: now,
            updated_at: now,
        }
    }

    fn test_folder(account_id: &str, role: FolderRole, remote_id: &str, name: &str) -> Folder {
        Folder {
            id: new_id(),
            account_id: account_id.to_string(),
            remote_id: remote_id.to_string(),
            name: name.to_string(),
            folder_type: FolderType::Folder,
            role: Some(role),
            parent_id: None,
            color: None,
            is_system: true,
            sort_order: 0,
        }
    }

    fn test_message(account_id: &str) -> Message {
        let now = now_timestamp();
        Message {
            id: new_id(),
            account_id: account_id.to_string(),
            remote_id: "remote-123".to_string(),
            message_id_header: None,
            in_reply_to: None,
            references_header: None,
            thread_id: None,
            subject: "Test".to_string(),
            snippet: "test".to_string(),
            from_address: "from@example.com".to_string(),
            from_name: "From".to_string(),
            to_list: vec![],
            cc_list: vec![],
            bcc_list: vec![],
            body_text: "body".to_string(),
            body_html_raw: String::new(),
            has_attachments: false,
            is_read: false,
            is_starred: false,
            is_draft: false,
            date: now,
            remote_version: None,
            is_deleted: false,
            deleted_at: None,
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn remote_send_receipt_write_failure_is_never_classified_as_retryable() {
        let result =
            classify_remote_send_receipt_write(Err(PebbleError::Storage("disk full".to_string())));
        assert!(matches!(
            result,
            Err(ReplayPendingMailOpError::RemoteSendOutcomeUnknown(_))
        ));
    }

    #[test]
    fn network_send_call_failure_is_never_classified_as_retryable() {
        let result = classify_remote_send_call(Err(PebbleError::Network(
            "connection closed after DATA".to_string(),
        )));
        assert!(matches!(
            result,
            Err(ReplayPendingMailOpError::RemoteSendOutcomeUnknown(_))
        ));

        let rejected = classify_remote_send_call(Err(PebbleError::Auth(
            "server rejected the sender".to_string(),
        )));
        assert!(matches!(
            rejected,
            Err(ReplayPendingMailOpError::Retryable(_))
        ));
    }

    #[test]
    fn pending_permanent_delete_treats_remote_absence_as_success() {
        let absent = classify_remote_delete_result(
            Err(PebbleError::Network(
                "Failed to permanently delete message (status 404 Not Found)".to_string(),
            )),
            true,
        );
        assert!(absent.is_ok());

        let non_permanent = classify_remote_delete_result(
            Err(PebbleError::Network("status 404 Not Found".to_string())),
            false,
        );
        assert!(non_permanent.is_err());
    }

    #[test]
    fn completed_remote_send_is_not_replayed_when_local_finalize_retries() {
        let store = Store::open_in_memory().unwrap();
        let account = test_account();
        store.insert_account(&account).unwrap();
        let inbox = test_folder(&account.id, FolderRole::Inbox, "INBOX", "Inbox");
        store.insert_folder(&inbox).unwrap();
        let message = test_message(&account.id);
        store.insert_message(&message, &[inbox.id]).unwrap();
        let op_id = store
            .insert_pending_mail_op(
                &account.id,
                &message.id,
                "send",
                r#"{"op":"send","payload":{}}"#,
            )
            .unwrap();
        let before = store.list_pending_mail_ops(&account.id).unwrap().remove(0);
        assert!(!remote_side_effect_already_applied(&before).unwrap());

        store.mark_pending_mail_op_remote_succeeded(&op_id).unwrap();
        let after = store.list_pending_mail_ops(&account.id).unwrap().remove(0);
        assert!(remote_side_effect_already_applied(&after).unwrap());
    }

    #[test]
    fn remote_succeeded_api_send_recovery_deletes_local_placeholder() {
        let store = Store::open_in_memory().unwrap();
        let account = test_account();
        store.insert_account(&account).unwrap();
        let outbox = test_folder(&account.id, FolderRole::Inbox, "__local_outbox__", "Outbox");
        store.insert_folder(&outbox).unwrap();
        let message = test_message(&account.id);
        store
            .insert_message(&message, std::slice::from_ref(&outbox.id))
            .unwrap();
        let attachment_dir = std::env::temp_dir().join(format!("pebble-api-replay-{}", new_id()));
        std::fs::create_dir_all(&attachment_dir).unwrap();
        let attachment_path = attachment_dir.join("placeholder.txt");
        std::fs::write(&attachment_path, b"placeholder").unwrap();
        store
            .insert_attachment(&Attachment {
                id: new_id(),
                message_id: message.id.clone(),
                filename: "placeholder.txt".to_string(),
                mime_type: "text/plain".to_string(),
                size: 11,
                local_path: Some(attachment_path.to_string_lossy().into_owned()),
                content_id: None,
                is_inline: false,
            })
            .unwrap();
        let op_id = store
            .insert_pending_mail_op(
                &account.id,
                &message.id,
                "send",
                &serde_json::json!({
                    "op": "send",
                    "payload": {
                        "local_finalize": compose::SEND_FINALIZE_DELETE_PLACEHOLDER,
                    }
                })
                .to_string(),
            )
            .unwrap();
        store.mark_pending_mail_op_in_progress(&op_id).unwrap();
        store.mark_pending_mail_op_remote_succeeded(&op_id).unwrap();

        // Crash after the remote receipt but before local finalize. Startup
        // safely requeues because remote_succeeded prevents another send.
        store.reset_in_progress_pending_mail_ops().unwrap();
        let op = store.list_pending_mail_ops(&account.id).unwrap().remove(0);
        assert!(remote_side_effect_already_applied(&op).unwrap());
        apply_pending_local_commit(&store, &op).unwrap();

        assert!(store.get_message(&message.id).unwrap().is_none());
        assert!(store.list_pending_mail_ops(&account.id).unwrap().is_empty());
        assert!(!attachment_path.exists());
        assert!(!attachment_dir.exists());
    }

    #[test]
    fn remote_succeeded_smtp_send_recovery_moves_placeholder_to_sent() {
        let store = Store::open_in_memory().unwrap();
        let account = test_account();
        store.insert_account(&account).unwrap();
        let outbox = test_folder(&account.id, FolderRole::Inbox, "__local_outbox__", "Outbox");
        let sent = test_folder(&account.id, FolderRole::Sent, "__local_sent__", "Sent");
        store.insert_folder(&outbox).unwrap();
        store.insert_folder(&sent).unwrap();
        let message = test_message(&account.id);
        store
            .insert_message(&message, std::slice::from_ref(&outbox.id))
            .unwrap();
        let op_id = store
            .insert_pending_mail_op(
                &account.id,
                &message.id,
                "send",
                &serde_json::json!({
                    "op": "send",
                    "payload": {
                        "local_finalize": compose::SEND_FINALIZE_MOVE_TO_SENT,
                        "sent_folder_id": sent.id,
                    }
                })
                .to_string(),
            )
            .unwrap();
        store.mark_pending_mail_op_in_progress(&op_id).unwrap();
        store.mark_pending_mail_op_remote_succeeded(&op_id).unwrap();
        store.reset_in_progress_pending_mail_ops().unwrap();
        let op = store.list_pending_mail_ops(&account.id).unwrap().remove(0);

        apply_pending_local_commit(&store, &op).unwrap();

        assert!(store.get_message(&message.id).unwrap().is_some());
        assert_eq!(
            store.get_message_folder_ids(&message.id).unwrap(),
            vec![sent.id]
        );
        let op = store.list_pending_mail_ops(&account.id).unwrap().remove(0);
        assert_eq!(op.status.as_str(), "done");
    }

    #[test]
    fn local_commit_replays_archived_pending_op_after_remote_success() {
        let store = Store::open_in_memory().unwrap();
        let account = test_account();
        store.insert_account(&account).unwrap();
        let inbox = test_folder(&account.id, FolderRole::Inbox, "INBOX", "Inbox");
        let archive = test_folder(&account.id, FolderRole::Archive, "ARCHIVE", "Archive");
        store.insert_folder(&inbox).unwrap();
        store.insert_folder(&archive).unwrap();
        let message = test_message(&account.id);
        store
            .insert_message(&message, std::slice::from_ref(&inbox.id))
            .unwrap();

        let op_id = store
            .insert_pending_mail_op(
                &account.id,
                &message.id,
                "archive",
                &serde_json::json!({
                    "remote_id": message.remote_id,
                    "op": "archive",
                    "payload": {
                        "source_folder_id": inbox.id,
                        "target_folder_id": archive.id,
                    }
                })
                .to_string(),
            )
            .unwrap();
        let op = store.list_pending_mail_ops(&account.id).unwrap().remove(0);

        apply_pending_local_commit(&store, &op).unwrap();

        let folder_ids = store.get_message_folder_ids(&message.id).unwrap();
        assert_eq!(folder_ids, vec![archive.id]);
        store.mark_pending_mail_op_done(&op_id).unwrap();
    }
}
