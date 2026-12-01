use axum::{
    extract::{Multipart, State},
    http::HeaderMap,
    Json,
};
use std::path::{Path, PathBuf};
use tokio::sync::Mutex;

use crate::commands::oauth::ensure_account_oauth_auth;
use pebble_core::traits::{MailTransport, OutgoingMessage};
use pebble_core::{
    new_id, now_timestamp, Account, EmailAddress, Folder, FolderRole, FolderType, Message,
    PebbleError, ProviderType,
};
use pebble_mail::smtp::SmtpSender;
use pebble_mail::{GmailProvider, OutlookProvider, SmtpConfig};
use serde_json::Value;

use crate::auth;
use crate::blocking::{run_blocking, run_blocking_core};
use crate::commands::accounts::StoredMailConfig;
use crate::commands::attachments::{
    cleanup_staged_attachment_records, sanitize_staged_filename, stage_local_attachment_records,
};
use crate::commands::encrypted_store;
use crate::commands::messages::refresh_search_document;
use crate::commands::pending_mail_ops::emit_pending_ops_changed;
use crate::error::ApiError;
use crate::state::{AppState, AppStateRef};

// 与桌面端 compose.rs 对齐的本地外发文件夹状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalOutgoingState {
    Sent,
    Queued,
}

fn local_outgoing_folder_spec(
    state: LocalOutgoingState,
) -> (&'static str, &'static str, Option<FolderRole>, i32) {
    match state {
        LocalOutgoingState::Sent => ("__local_sent__", "Sent", Some(FolderRole::Sent), 2),
        LocalOutgoingState::Queued => ("__local_outbox__", "Outbox", None, 3),
    }
}

pub(crate) fn ensure_local_outgoing_folder(
    store: &pebble_store::Store,
    account_id: &str,
    state: LocalOutgoingState,
) -> Result<Folder, PebbleError> {
    if state == LocalOutgoingState::Sent {
        if let Some(folder) = store.find_folder_by_role(account_id, FolderRole::Sent)? {
            return Ok(folder);
        }
    }
    let (remote_id, name, role, sort_order) = local_outgoing_folder_spec(state);
    if let Some(folder) = store.find_folder_by_name(account_id, name)? {
        return Ok(folder);
    }
    let folder = Folder {
        id: new_id(),
        account_id: account_id.to_string(),
        remote_id: remote_id.to_string(),
        name: name.to_string(),
        folder_type: FolderType::Folder,
        role,
        parent_id: None,
        color: None,
        is_system: true,
        sort_order,
    };
    let id = store.insert_folder(&folder)?;
    Ok(Folder { id, ..folder })
}

fn parse_recipients(addresses: Vec<String>) -> Vec<EmailAddress> {
    addresses
        .into_iter()
        .map(|address| EmailAddress {
            name: None,
            address: address.trim().to_string(),
        })
        .filter(|address| !address.address.is_empty())
        .collect()
}

/// 读取账户 SMTP 配置（auth_data 解密）。
/// 加载账户 SMTP 配置并按代理模式解析生效代理（Inherit→账户或全局代理）。
fn load_smtp_config(
    store: &pebble_store::Store,
    crypto: &pebble_crypto::CryptoService,
    account_id: &str,
) -> Result<SmtpConfig, PebbleError> {
    let decrypted = encrypted_store::load_account_auth_data(crypto, store, account_id)?
        .ok_or_else(|| {
            PebbleError::Internal(format!("No auth data found for account {account_id}"))
        })?;
    let config: serde_json::Value = serde_json::from_slice(&decrypted)
        .map_err(|e| PebbleError::Internal(format!("Failed to parse decrypted config: {e}")))?;
    let stored: StoredMailConfig = serde_json::from_value(
        config
            .get("smtp")
            .cloned()
            .ok_or_else(|| PebbleError::Internal("No SMTP config in auth data".to_string()))?,
    )
    .map_err(|e| PebbleError::Internal(format!("Failed to deserialize SMTP config: {e}")))?;
    let mut smtp = stored.into_smtp();
    let mode = crate::commands::network::account_proxy_mode_from_auth_value(&config);
    smtp.proxy =
        crate::commands::network::resolve_mail_proxy_from_mode(crypto, store, mode, smtp.proxy)?;
    Ok(smtp)
}

/// 将已准备的外发消息写入本地 Outbox 并登记 pending op。
fn prepare_outgoing_send_locally(
    state: &AppStateRef,
    account: &Account,
    outgoing: &OutgoingMessage,
) -> Result<PreparedOutgoingSend, PebbleError> {
    let outbox =
        ensure_local_outgoing_folder(&state.store, &account.id, LocalOutgoingState::Queued)?;
    let delete_placeholder_after_send = matches!(
        account.provider,
        ProviderType::Gmail | ProviderType::Outlook
    );
    let sent_folder_id = if delete_placeholder_after_send {
        None
    } else {
        Some(ensure_local_outgoing_folder(&state.store, &account.id, LocalOutgoingState::Sent)?.id)
    };

    let now = now_timestamp();
    let id = new_id();
    let attachment_paths =
        validate_staged_attachment_paths(&state.attachments_dir, &outgoing.attachment_paths)?;
    let attachment_records =
        stage_local_attachment_records(&state.attachments_dir, &id, &attachment_paths)?;
    let mut message = Message {
        id: id.clone(),
        account_id: account.id.clone(),
        remote_id: format!("local-outbox-{id}"),
        message_id_header: Some(format!("<{id}@pebble.local>")),
        in_reply_to: outgoing.in_reply_to.clone(),
        references_header: outgoing.in_reply_to.clone(),
        thread_id: None,
        subject: outgoing.subject.clone(),
        snippet: outgoing.body_text.chars().take(200).collect(),
        from_address: outgoing.from.address.clone(),
        from_name: outgoing.from.name.clone().unwrap_or_default(),
        to_list: outgoing.to.clone(),
        cc_list: outgoing.cc.clone(),
        bcc_list: outgoing.bcc.clone(),
        body_text: outgoing.body_text.clone(),
        body_html_raw: outgoing.body_html.clone().unwrap_or_default(),
        has_attachments: !attachment_records.is_empty(),
        is_read: true,
        is_starred: false,
        is_draft: false,
        date: now,
        remote_version: None,
        is_deleted: false,
        deleted_at: None,
        created_at: now,
        updated_at: now,
    };
    crate::patch::outgoing::assign_thread_id(&state.store, &mut message)?;

    let payload = serde_json::json!({
        "provider_account_id": message.account_id,
        "remote_id": message.remote_id,
        "op": "send",
        "payload": {
            "local_finalize": if delete_placeholder_after_send {
                SEND_FINALIZE_DELETE_PLACEHOLDER
            } else {
                SEND_FINALIZE_MOVE_TO_SENT
            },
            "sent_folder_id": sent_folder_id,
        },
    });
    let op_id = match state.store.prepare_outgoing_send(
        &message,
        std::slice::from_ref(&outbox.id),
        &attachment_records,
        &payload.to_string(),
    ) {
        Ok(op_id) => op_id,
        Err(error) => {
            cleanup_staged_attachment_records(&attachment_records);
            return Err(error);
        }
    };

    // Keep the durable local Outbox state searchable before dispatch. This is
    // especially important for outcome-unknown sends, which intentionally stay
    // queued for manual review instead of being retried automatically.
    if let Err(error) = refresh_search_document(state, &message.id) {
        tracing::warn!(
            message_id = %message.id,
            "Failed to index prepared outgoing message: {error}"
        );
    }

    Ok(PreparedOutgoingSend {
        message,
        op_id,
        sent_folder_id,
        attachments: attachment_records,
        delete_placeholder_after_send,
    })
}

struct PreparedOutgoingSend {
    message: Message,
    op_id: String,
    sent_folder_id: Option<String>,
    attachments: Vec<pebble_core::Attachment>,
    delete_placeholder_after_send: bool,
}

pub(super) const SEND_FINALIZE_DELETE_PLACEHOLDER: &str = "delete_placeholder";
pub(super) const SEND_FINALIZE_MOVE_TO_SENT: &str = "move_to_sent";

pub(super) fn send_finalize_deletes_placeholder(payload: &serde_json::Value) -> bool {
    payload
        .get("local_finalize")
        .and_then(serde_json::Value::as_str)
        == Some(SEND_FINALIZE_DELETE_PLACEHOLDER)
}

pub(super) fn send_outcome_unknown_message(error: &PebbleError) -> String {
    format!(
        "Remote send outcome is unknown: {error}. Check Sent before dismissing or sending again."
    )
}

fn send_call_outcome_is_unknown(error: &PebbleError) -> bool {
    matches!(error, PebbleError::Network(_))
}

pub(crate) fn outgoing_message_from_stored(
    message: &Message,
    attachment_paths: Vec<String>,
) -> OutgoingMessage {
    OutgoingMessage {
        from: EmailAddress {
            name: (!message.from_name.is_empty()).then(|| message.from_name.clone()),
            address: message.from_address.clone(),
        },
        to: message.to_list.clone(),
        cc: message.cc_list.clone(),
        bcc: message.bcc_list.clone(),
        subject: message.subject.clone(),
        body_text: message.body_text.clone(),
        body_html: if message.body_html_raw.is_empty() {
            None
        } else {
            Some(message.body_html_raw.clone())
        },
        in_reply_to: message.in_reply_to.clone(),
        attachment_paths,
    }
}

async fn send_smtp_message(
    sender: &SmtpSender,
    outgoing: &OutgoingMessage,
) -> Result<(), PebbleError> {
    let to = outgoing
        .to
        .iter()
        .map(|address| address.address.clone())
        .collect::<Vec<_>>();
    let cc = outgoing
        .cc
        .iter()
        .map(|address| address.address.clone())
        .collect::<Vec<_>>();
    let bcc = outgoing
        .bcc
        .iter()
        .map(|address| address.address.clone())
        .collect::<Vec<_>>();
    sender
        .send(
            &outgoing.from,
            &to,
            &cc,
            &bcc,
            &outgoing.subject,
            &outgoing.body_text,
            outgoing.body_html.as_deref(),
            outgoing.in_reply_to.as_deref(),
            &outgoing.attachment_paths,
        )
        .await
}

pub(crate) enum PreparedSendTransport {
    Gmail(GmailProvider),
    Outlook(OutlookProvider),
    Smtp(SmtpSender),
}

impl PreparedSendTransport {
    pub(crate) async fn send(
        &self,
        outgoing: &OutgoingMessage,
    ) -> std::result::Result<(), PebbleError> {
        match self {
            Self::Gmail(provider) => provider.send_message(outgoing).await,
            Self::Outlook(provider) => provider.send_message(outgoing).await,
            Self::Smtp(sender) => send_smtp_message(sender, outgoing).await,
        }
    }
}

pub(crate) async fn prepare_send_transport(
    state: &AppState,
    account: &Account,
) -> std::result::Result<(PreparedSendTransport, EmailAddress), PebbleError> {
    let mut from = account.sender_identity();
    pebble_mail::sender::sender_mailbox(&from)?;
    match account.provider {
        ProviderType::Gmail => {
            let auth = ensure_account_oauth_auth(state, &account.id, "gmail").await?;
            let identity = super::oauth::fetch_mailbox_identity(state, "gmail", &auth).await?;
            run_blocking_core({
                let store = state.store.clone();
                let account = account.clone();
                let identity = identity.clone();
                move || {
                    store.apply_verified_oauth_identity(
                        &account.id,
                        &account.email,
                        &identity,
                        false,
                    )
                }
            })
            .await?;
            from.address = identity.email;
            Ok((
                PreparedSendTransport::Gmail(GmailProvider::new_with_proxy(
                    auth.tokens.access_token,
                    auth.proxy,
                )?),
                from,
            ))
        }
        ProviderType::Outlook => {
            let auth = ensure_account_oauth_auth(state, &account.id, "outlook").await?;
            let identity = super::oauth::fetch_mailbox_identity(state, "outlook", &auth).await?;
            run_blocking_core({
                let store = state.store.clone();
                let account = account.clone();
                let identity = identity.clone();
                move || {
                    store.apply_verified_oauth_identity(
                        &account.id,
                        &account.email,
                        &identity,
                        false,
                    )
                }
            })
            .await?;
            from = EmailAddress {
                name: identity.display_name,
                address: identity.email,
            };
            Ok((
                PreparedSendTransport::Outlook(OutlookProvider::new_with_proxy(
                    auth.tokens.access_token,
                    account.id.clone(),
                    auth.proxy,
                )?),
                from,
            ))
        }
        ProviderType::Imap | ProviderType::Pop3 => {
            let store = state.store.clone();
            let crypto = state.crypto.clone();
            let account_id = account.id.clone();
            let smtp_config =
                run_blocking_core(move || load_smtp_config(&store, &crypto, &account_id)).await?;
            Ok((
                PreparedSendTransport::Smtp(SmtpSender::new(
                    smtp_config.host,
                    smtp_config.port,
                    smtp_config.username,
                    smtp_config.password,
                    smtp_config.security,
                    smtp_config.accept_invalid_certs,
                    smtp_config.proxy,
                )),
                from,
            ))
        }
    }
}

/// 发送邮件：验证发件身份后复用共享 SMTP/Gmail/Outlook transport。
/// 暂存附件先复制到本地外发记录，再由 SMTP 发送；pending op 状态机与桌面端一致。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SendDispatchOutcome {
    Accepted,
    Review,
}

#[derive(serde::Deserialize)]
pub(crate) struct SendEmailRequest {
    pub(crate) account_id: String,
    pub(crate) to: Vec<String>,
    pub(crate) cc: Vec<String>,
    pub(crate) bcc: Vec<String>,
    pub(crate) subject: String,
    pub(crate) body_text: String,
    #[serde(default)]
    pub(crate) body_html: Option<String>,
    #[serde(default)]
    pub(crate) in_reply_to: Option<String>,
    #[serde(default)]
    pub(crate) attachment_paths: Option<Vec<String>>,
}

pub async fn send_email(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    let request = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid send_email args: {e}")))?;
    dispatch_send_email(state, request).await?;
    Ok(Value::Null)
}

pub(crate) async fn dispatch_send_email(
    state: AppStateRef,
    args: SendEmailRequest,
) -> Result<SendDispatchOutcome, PebbleError> {
    let state_for_account = state.clone();
    let account = run_blocking_core(move || {
        state_for_account
            .store
            .get_account(&args.account_id)?
            .ok_or_else(|| PebbleError::Internal(format!("Account not found: {}", args.account_id)))
    })
    .await?;

    // Resolve every provider credential/token before creating a durable
    // in-progress send. A token refresh or provider-construction failure is a
    // known pre-dispatch failure and must never be recorded as an
    // outcome-unknown send.
    let (transport, from) = prepare_send_transport(&state, &account).await?;
    let outgoing = OutgoingMessage {
        from,
        to: parse_recipients(args.to),
        cc: parse_recipients(args.cc),
        bcc: parse_recipients(args.bcc),
        subject: args.subject,
        body_text: args.body_text,
        body_html: args.body_html,
        in_reply_to: args.in_reply_to,
        attachment_paths: args.attachment_paths.unwrap_or_default(),
    };

    let prepared = {
        let state_for_prepare = state.clone();
        let account_for_prepare = account.clone();
        run_blocking_core(move || {
            prepare_outgoing_send_locally(&state_for_prepare, &account_for_prepare, &outgoing)
        })
        .await?
    };
    let durable_attachment_paths: Vec<String> = prepared
        .attachments
        .iter()
        .filter_map(|attachment| attachment.local_path.clone())
        .collect();
    let durable_outgoing =
        outgoing_message_from_stored(&prepared.message, durable_attachment_paths);
    let send_result = transport.send(&durable_outgoing).await;

    match send_result {
        Ok(()) => {
            let receipt_result = run_blocking_core({
                let state = state.clone();
                let op_id = prepared.op_id.clone();
                move || state.store.mark_pending_mail_op_remote_succeeded(&op_id)
            })
            .await;
            if let Err(receipt_error) = receipt_result {
                let transition = run_blocking_core({
                    let state = state.clone();
                    let op_id = prepared.op_id.clone();
                    let message = send_outcome_unknown_message(&receipt_error);
                    move || {
                        state
                            .store
                            .mark_pending_mail_op_outcome_unknown(&op_id, &message)
                    }
                })
                .await;
                emit_pending_ops_changed(&state);
                if let Err(error) = transition {
                    tracing::warn!(
                        "Send operation {} could not persist outcome-unknown state: {error}",
                        prepared.op_id
                    );
                }
                return Ok(SendDispatchOutcome::Review);
            }

            let finalize_result = run_blocking_core({
                let state = state.clone();
                let message_id = prepared.message.id.clone();
                let op_id = prepared.op_id.clone();
                let sent_folder_id = prepared.sent_folder_id.clone();
                move || {
                    state.store.complete_outgoing_send(
                        &message_id,
                        &op_id,
                        sent_folder_id.as_deref(),
                    )?;
                    if let Err(error) = refresh_search_document(&state, &message_id) {
                        tracing::warn!("Failed to index sent message {message_id}: {error}");
                    }
                    Ok(())
                }
            })
            .await;

            if let Err(finalize_error) = finalize_result {
                let transition = run_blocking_core({
                    let state = state.clone();
                    let op_id = prepared.op_id.clone();
                    let error = finalize_error.to_string();
                    move || state.store.mark_pending_mail_op_failed(&op_id, &error)
                })
                .await;
                if let Err(error) = transition {
                    tracing::warn!(
                        "Send operation {} could not persist local-finalize retry state: {error}",
                        prepared.op_id
                    );
                }
            } else if prepared.delete_placeholder_after_send {
                cleanup_staged_attachment_records(&prepared.attachments);
            }
            emit_pending_ops_changed(&state);
            Ok(SendDispatchOutcome::Accepted)
        }
        Err(error) if send_call_outcome_is_unknown(&error) => {
            let transition = run_blocking_core({
                let state = state.clone();
                let op_id = prepared.op_id.clone();
                let message = send_outcome_unknown_message(&error);
                move || {
                    state
                        .store
                        .mark_pending_mail_op_outcome_unknown(&op_id, &message)
                }
            })
            .await;
            if let Err(transition_error) = transition {
                tracing::warn!(
                    "Send operation {} could not persist outcome-unknown state: {transition_error}",
                    prepared.op_id
                );
            }
            emit_pending_ops_changed(&state);
            Ok(SendDispatchOutcome::Review)
        }
        Err(error) => {
            let op_id = prepared.op_id.clone();
            let message_id = prepared.message.id.clone();
            let attachments = prepared.attachments.clone();
            let state_for_cleanup = state.clone();
            let cleanup_result = run_blocking_core(move || {
                state_for_cleanup
                    .store
                    .discard_prepared_outgoing_send(&message_id, &op_id)?;
                cleanup_staged_attachment_records(&attachments);
                if let Err(index_error) = refresh_search_document(&state_for_cleanup, &message_id) {
                    tracing::warn!(
                        "Failed to remove discarded outgoing message {message_id} from search: {index_error}"
                    );
                }
                Ok::<(), PebbleError>(())
            })
            .await;
            emit_pending_ops_changed(&state);
            if let Err(cleanup_error) = cleanup_result {
                tracing::warn!(
                    "Known send failure cleanup also failed for {}: {cleanup_error}",
                    prepared.op_id
                );
            }
            Err(error)
        }
    }
}

static COMPOSE_STAGING_LOCK: Mutex<()> = Mutex::const_new(());

pub(crate) fn stage_compose_attachment_bytes(
    attachments_dir: &Path,
    filename: &str,
    bytes: &[u8],
) -> Result<PathBuf, PebbleError> {
    let staging_dir = attachments_dir.join("compose_staging");
    std::fs::create_dir_all(&staging_dir).map_err(|e| {
        PebbleError::Internal(format!(
            "Failed to create compose attachment staging directory {}: {e}",
            staging_dir.display()
        ))
    })?;
    let canonical_staging_dir = staging_dir.canonicalize().map_err(|e| {
        PebbleError::Internal(format!(
            "Failed to resolve compose attachment staging directory {}: {e}",
            staging_dir.display()
        ))
    })?;
    let safe_filename = sanitize_staged_filename(filename);
    let staged_dir = canonical_staging_dir.join(pebble_core::new_id());
    std::fs::create_dir_all(&staged_dir).map_err(|e| {
        PebbleError::Internal(format!(
            "Failed to create compose attachment staging directory {}: {e}",
            staged_dir.display()
        ))
    })?;
    let staged_path = staged_dir.join(safe_filename);
    std::fs::write(&staged_path, bytes).map_err(|e| {
        PebbleError::Internal(format!(
            "Failed to stage compose attachment {}: {e}",
            staged_path.display()
        ))
    })?;
    Ok(staged_path)
}

pub(crate) fn cleanup_staged_compose_attachment_path(
    attachments_dir: &Path,
    path: &Path,
) -> Result<(), PebbleError> {
    let staging_dir = attachments_dir.join("compose_staging");
    let canonical_staging_dir = staging_dir.canonicalize().map_err(|e| {
        PebbleError::Internal(format!(
            "Failed to resolve compose attachment staging directory {}: {e}",
            staging_dir.display()
        ))
    })?;
    let canonical_path = path.canonicalize().map_err(|e| {
        PebbleError::Internal(format!(
            "Failed to resolve staged compose attachment {}: {e}",
            path.display()
        ))
    })?;
    let parent = canonical_path.parent().ok_or_else(|| {
        PebbleError::Validation("Staged compose attachment has no parent directory".to_string())
    })?;
    if !canonical_path.starts_with(&canonical_staging_dir)
        || parent.parent() != Some(canonical_staging_dir.as_path())
        || !canonical_path.is_file()
    {
        return Err(PebbleError::Validation(format!(
            "Path is not a staged compose attachment: {}",
            canonical_path.display()
        )));
    }

    std::fs::remove_file(&canonical_path).map_err(|e| {
        PebbleError::Internal(format!(
            "Failed to remove staged compose attachment {}: {e}",
            canonical_path.display()
        ))
    })?;
    if let Err(error) = std::fs::remove_dir(parent) {
        if error.kind() != std::io::ErrorKind::DirectoryNotEmpty
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(PebbleError::Internal(format!(
                "Failed to remove staged compose attachment directory {}: {error}",
                parent.display()
            )));
        }
    }
    Ok(())
}

pub(crate) fn validate_staged_attachment_paths(
    attachments_dir: &Path,
    paths: &[String],
) -> Result<Vec<String>, PebbleError> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let staging_dir = attachments_dir
        .join("compose_staging")
        .canonicalize()
        .map_err(|e| {
            PebbleError::Internal(format!("Failed to resolve compose staging directory: {e}"))
        })?;
    let mut validated = Vec::with_capacity(paths.len());
    for raw_path in paths {
        let canonical = Path::new(raw_path).canonicalize().map_err(|e| {
            PebbleError::Internal(format!("Attachment path not found: {raw_path} ({e})"))
        })?;
        let parent = canonical.parent();
        if !canonical.starts_with(&staging_dir)
            || parent.and_then(Path::parent) != Some(staging_dir.as_path())
            || !canonical.is_file()
        {
            return Err(PebbleError::Validation(
                "Attachment path is outside compose staging".to_string(),
            ));
        }
        validated.push(canonical.to_string_lossy().into_owned());
    }
    Ok(validated)
}

/// Browser upload endpoint for compose attachments.
///
/// The command-style JSON endpoint remains available for desktop parity, but
/// browsers must not expand binary data into a JSON number array: that makes
/// ordinary 25 MiB attachments exceed the server's buffered request limit.
pub async fn stage_compose_attachment_multipart(
    State(state): State<AppStateRef>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Result<Json<Value>, ApiError> {
    auth::require_auth(&state, &headers)?;

    let mut filename = None;
    let mut file_bytes = None;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|error| ApiError::BadRequest(format!("invalid multipart upload: {error}")))?
    {
        let field_name = field.name().map(str::to_owned);
        let field_filename = field.file_name().map(str::to_owned);
        match field_name.as_deref() {
            Some("filename") => {
                filename = Some(field.text().await.map_err(|error| {
                    ApiError::BadRequest(format!("invalid attachment filename: {error}"))
                })?);
            }
            Some("file") => {
                if filename.is_none() {
                    filename = field_filename;
                }
                file_bytes = Some(field.bytes().await.map_err(|error| {
                    ApiError::BadRequest(format!("invalid attachment bytes: {error}"))
                })?);
            }
            _ => {}
        }
    }

    let filename = filename
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "attachment".to_string());
    let bytes = file_bytes.ok_or_else(|| {
        ApiError::BadRequest("multipart upload is missing the file field".to_string())
    })?;

    let _guard = COMPOSE_STAGING_LOCK.lock().await;
    let attachments_dir = state.attachments_dir.clone();
    let path =
        run_blocking(move || stage_compose_attachment_bytes(&attachments_dir, &filename, &bytes))
            .await?;
    Ok(Json(Value::String(path.to_string_lossy().into_owned())))
}

pub async fn stage_compose_attachment(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    #[derive(serde::Deserialize)]
    struct Args {
        filename: String,
        bytes: Vec<u8>,
    }
    let args: Args = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid stage_compose_attachment args: {e}")))?;
    let _guard = COMPOSE_STAGING_LOCK.lock().await;
    let attachments_dir = state.attachments_dir.clone();
    let path = run_blocking(move || {
        stage_compose_attachment_bytes(&attachments_dir, &args.filename, &args.bytes)
    })
    .await?;
    serde_json::to_value(path.to_string_lossy().into_owned()).map_err(ApiError::from_serialize)
}

pub async fn cleanup_staged_compose_attachment(
    state: AppStateRef,
    args: Value,
) -> Result<Value, ApiError> {
    #[derive(serde::Deserialize)]
    struct Args {
        path: String,
    }
    let args: Args = serde_json::from_value(args).map_err(|e| {
        ApiError::BadRequest(format!(
            "invalid cleanup_staged_compose_attachment args: {e}"
        ))
    })?;
    let _guard = COMPOSE_STAGING_LOCK.lock().await;
    let attachments_dir = state.attachments_dir.clone();
    run_blocking(move || {
        cleanup_staged_compose_attachment_path(&attachments_dir, Path::new(&args.path))
    })
    .await?;
    Ok(Value::Null)
}
