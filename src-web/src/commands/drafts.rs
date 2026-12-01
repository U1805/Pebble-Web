use crate::state::{AppState, AppStateRef};
use pebble_core::{traits::DraftProvider, DraftMessage, EmailAddress, PebbleError, ProviderType};
use tracing::warn;

use super::attachments::{cleanup_staged_attachment_records, stage_local_attachment_records};
use super::compose::validate_staged_attachment_paths;
use super::messages::provider_dispatch::ConnectedProvider;

#[derive(Debug, Clone, PartialEq, Eq)]
struct DraftProvenance {
    local_id: Option<String>,
    remote_id: Option<String>,
}

const INLINE_DRAFT_UNSUPPORTED: &str = "draft_inline_attachments_unsupported";

fn ensure_draft_editable(store: &pebble_store::Store, draft_id: &str) -> Result<(), PebbleError> {
    let has_cid_body = store
        .get_message(draft_id)?
        .is_some_and(|message| message.body_html_raw.to_ascii_lowercase().contains("cid:"));
    if has_cid_body
        || store
            .list_attachments_by_message(draft_id)?
            .iter()
            .any(|attachment| attachment.is_inline || attachment.content_id.is_some())
    {
        return Err(PebbleError::Validation(INLINE_DRAFT_UNSUPPORTED.into()));
    }
    Ok(())
}

trait RemoteDraftOperations {
    async fn create_draft(&self, draft: &DraftMessage) -> Result<RemoteDraftIdentity, PebbleError>;
    async fn update_draft(
        &self,
        draft_id: &str,
        draft: &DraftMessage,
    ) -> Result<RemoteDraftIdentity, PebbleError>;
    async fn delete_draft(&self, draft_id: &str) -> Result<(), PebbleError>;
}

impl RemoteDraftOperations for ConnectedProvider {
    async fn create_draft(&self, draft: &DraftMessage) -> Result<RemoteDraftIdentity, PebbleError> {
        match self {
            Self::Gmail(provider) => {
                provider
                    .save_draft_with_message_id(draft)
                    .await
                    .map(|(draft_id, message_id)| RemoteDraftIdentity {
                        draft_id,
                        message_id,
                    })
            }
            Self::Outlook(provider) => {
                provider
                    .save_draft(draft)
                    .await
                    .map(|draft_id| RemoteDraftIdentity {
                        message_id: Some(draft_id.clone()),
                        draft_id,
                    })
            }
            Self::Imap(_) => Err(PebbleError::UnsupportedProvider(
                "IMAP remote drafts are not supported".to_string(),
            )),
        }
    }

    async fn update_draft(
        &self,
        draft_id: &str,
        draft: &DraftMessage,
    ) -> Result<RemoteDraftIdentity, PebbleError> {
        match self {
            Self::Gmail(provider) => provider
                .update_draft_with_message_id(draft_id, draft)
                .await
                .map(|message_id| RemoteDraftIdentity {
                    draft_id: draft_id.into(),
                    message_id,
                }),
            Self::Outlook(provider) => {
                provider
                    .update_draft(draft_id, draft)
                    .await
                    .map(|()| RemoteDraftIdentity {
                        draft_id: draft_id.into(),
                        message_id: Some(draft_id.into()),
                    })
            }
            Self::Imap(_) => Err(PebbleError::UnsupportedProvider(
                "IMAP remote drafts are not supported".to_string(),
            )),
        }
    }

    async fn delete_draft(&self, draft_id: &str) -> Result<(), PebbleError> {
        match self {
            Self::Gmail(provider) => provider.delete_draft(draft_id).await,
            Self::Outlook(provider) => provider.delete_draft(draft_id).await,
            Self::Imap(_) => Ok(()),
        }
    }
}

struct RemoteDraftIdentity {
    draft_id: String,
    message_id: Option<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct DraftEditorMetadata {
    editor_mode: Option<String>,
    remote_draft_id: Option<String>,
}

fn draft_editor_key(account_id: &str, identity_type: &str, id: &str) -> String {
    format!(
        "draft-editor:{}",
        serde_json::json!([account_id, identity_type, id])
    )
}

fn store_draft_editor_metadata(
    state: &AppState,
    key: &str,
    mode: Option<&str>,
    remote_draft_id: Option<&str>,
) -> Result<(), PebbleError> {
    let editor_mode = mode
        .filter(|mode| matches!(*mode, "rich" | "markdown" | "html"))
        .map(str::to_owned);
    if editor_mode.is_none() && remote_draft_id.is_none() {
        return Ok(());
    }
    let metadata = DraftEditorMetadata {
        editor_mode,
        remote_draft_id: remote_draft_id.map(str::to_owned),
    };
    let value =
        serde_json::to_vec(&metadata).map_err(|error| PebbleError::Internal(error.to_string()))?;
    super::encrypted_store::store_secure_user_data(&state.crypto, &state.store, key, &value)
}

fn load_draft_editor_metadata(
    state: &AppState,
    message: &pebble_core::Message,
) -> Result<Option<DraftEditorMetadata>, PebbleError> {
    let mut keys = vec![draft_editor_key(&message.account_id, "local", &message.id)];
    if !message.remote_id.is_empty() {
        keys.push(draft_editor_key(
            &message.account_id,
            "remote",
            &message.remote_id,
        ));
    }
    // Only local UUIDs can safely read legacy unscoped metadata.
    keys.push(format!("draft-editor:{}", message.id));
    for key in keys {
        let Some(bytes) =
            super::encrypted_store::load_secure_user_data(&state.crypto, &state.store, &key)?
        else {
            continue;
        };
        if let Ok(metadata) = serde_json::from_slice::<DraftEditorMetadata>(&bytes) {
            return Ok(Some(metadata));
        }
        if let Ok(mode) = String::from_utf8(bytes) {
            if matches!(mode.as_str(), "rich" | "markdown" | "html") {
                return Ok(Some(DraftEditorMetadata {
                    editor_mode: Some(mode),
                    remote_draft_id: None,
                }));
            }
        }
    }
    Ok(None)
}

fn resolve_editable_draft_provenance(
    state: &AppState,
    account_id: &str,
    draft_id: Option<&str>,
) -> Result<DraftProvenance, PebbleError> {
    let mut provenance = resolve_draft_provenance(&state.store, account_id, draft_id)?;
    if let Some(id) = provenance.local_id.as_deref() {
        if let Some(message) = state.store.get_message(id)? {
            if let Some(remote_id) = load_draft_editor_metadata(state, &message)?
                .and_then(|metadata| metadata.remote_draft_id)
            {
                provenance.remote_id = Some(remote_id);
            }
        }
    }
    Ok(provenance)
}

fn requires_remote_draft_delete(provider_type: Option<ProviderType>) -> bool {
    matches!(
        provider_type,
        Some(ProviderType::Gmail | ProviderType::Outlook)
    )
}

pub(crate) fn controlled_source_remote_id(
    state: &AppState,
    account_id: &str,
    id: &str,
) -> Result<Option<String>, PebbleError> {
    let account = state
        .store
        .get_account(account_id)?
        .ok_or_else(|| PebbleError::Validation("Draft account not found".into()))?;
    let local = state.store.get_message(id)?;
    if local.is_none()
        && (!requires_remote_draft_delete(Some(account.provider.clone()))
            || id.is_empty()
            || id.len() > 1024
            || id.chars().any(char::is_control))
    {
        return Err(PebbleError::Validation("Source draft not found".into()));
    }
    let provenance = resolve_editable_draft_provenance(state, account_id, Some(id))?;
    // IMAP/POP drafts use device-local UUIDs; OAuth autosave returns a provider draft ID.
    Ok(if requires_remote_draft_delete(Some(account.provider)) {
        provenance.remote_id
    } else {
        None
    })
}

pub(crate) async fn delete_controlled_source(
    state: &AppState,
    account_id: &str,
    id: &str,
    remote_id: Option<&str>,
) -> Result<Vec<String>, PebbleError> {
    let ids = state.store.scheduled_source_draft_ids(account_id)?;
    let mut aliases = Vec::new();
    for alias in ids {
        if alias == id
            || (remote_id.is_some()
                && resolve_editable_draft_provenance(state, account_id, Some(&alias))?
                    .remote_id
                    .as_deref()
                    == remote_id)
        {
            aliases.push(alias);
        }
    }
    if let Some(remote) = remote_id {
        delete_owned_draft(state, account_id.to_string(), remote.to_string()).await?;
    }
    for alias in &aliases {
        delete_local_draft(state, alias)?;
    }
    aliases.push(id.to_string());
    Ok(aliases)
}

fn resolve_draft_provenance(
    store: &pebble_store::Store,
    account_id: &str,
    existing_draft_id: Option<&str>,
) -> std::result::Result<DraftProvenance, PebbleError> {
    let Some(draft_id) = existing_draft_id else {
        return Ok(DraftProvenance {
            local_id: None,
            remote_id: None,
        });
    };

    let Some(existing) = store.get_message(draft_id)? else {
        return Ok(DraftProvenance {
            local_id: None,
            remote_id: Some(draft_id.to_string()),
        });
    };

    if existing.account_id != account_id || !existing.is_draft {
        return Err(PebbleError::Validation(
            "Existing draft does not belong to the selected account".to_string(),
        ));
    }

    Ok(DraftProvenance {
        local_id: Some(existing.id),
        remote_id: (!existing.remote_id.is_empty()).then_some(existing.remote_id),
    })
}

fn cleanup_unreferenced_local_attachment_paths(state: &AppState, local_paths: &[String]) {
    for path in local_paths {
        match state.store.is_attachment_local_path_referenced(path) {
            Ok(true) => continue,
            Ok(false) => {}
            Err(error) => {
                warn!("Failed to check local attachment reference {path}: {error}");
                continue;
            }
        }
        if let Err(error) = std::fs::remove_file(path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                warn!("Failed to delete local draft attachment {path}: {error}");
            }
        }
        if let Some(parent) = std::path::Path::new(path).parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

fn delete_local_draft(state: &AppState, draft_id: &str) -> Result<(), PebbleError> {
    let message = state.store.get_message(draft_id)?;
    let local_paths: Vec<String> = state
        .store
        .list_attachments_by_message(draft_id)?
        .into_iter()
        .filter_map(|attachment| attachment.local_path)
        .collect();
    state.store.hard_delete_messages(&[draft_id.to_string()])?;
    if let Some(message) = message {
        state.store.delete_secure_user_data(&draft_editor_key(
            &message.account_id,
            "local",
            draft_id,
        ))?;
    }
    state
        .store
        .delete_secure_user_data(&format!("draft-editor:{draft_id}"))?;
    cleanup_unreferenced_local_attachment_paths(state, &local_paths);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn save_draft(
    state: AppStateRef,
    account_id: String,
    to: Vec<String>,
    cc: Vec<String>,
    bcc: Vec<String>,
    subject: String,
    body_text: String,
    body_html: Option<String>,
    in_reply_to: Option<String>,
    attachment_paths: Option<Vec<String>>,
    existing_draft_id: Option<String>,
    editor_mode: Option<String>,
) -> std::result::Result<String, PebbleError> {
    let raw_attachment_paths = attachment_paths.unwrap_or_default();
    let attachment_paths = if raw_attachment_paths.is_empty() {
        raw_attachment_paths
    } else {
        validate_staged_attachment_paths(&state.attachments_dir, &raw_attachment_paths)?
    };
    let provenance =
        resolve_editable_draft_provenance(&state, &account_id, existing_draft_id.as_deref())?;
    let account = state
        .store
        .get_account(&account_id)?
        .ok_or_else(|| PebbleError::Validation("Account not found".into()))?;
    if let Some(id) = provenance.local_id.as_deref() {
        ensure_draft_editable(&state.store, id)?;
    }
    let sender = account.sender_identity();
    pebble_mail::sender::sender_mailbox(&sender)?;
    let draft = DraftMessage {
        from: Some(sender),
        id: provenance.remote_id.clone(),
        to: to
            .into_iter()
            .map(|a| EmailAddress {
                name: None,
                address: a,
            })
            .collect(),
        cc: cc
            .into_iter()
            .map(|a| EmailAddress {
                name: None,
                address: a,
            })
            .collect(),
        bcc: bcc
            .into_iter()
            .map(|a| EmailAddress {
                name: None,
                address: a,
            })
            .collect(),
        subject,
        body_text,
        body_html,
        in_reply_to,
        attachment_paths,
    };

    let saved_id = if matches!(
        account.provider,
        ProviderType::Gmail | ProviderType::Outlook
    ) {
        // Reuse the verified connection itself; a second connect could read different credentials.
        let prepared = super::compose::prepare_send_transport(&state, &account)
            .await
            .and_then(|(transport, sender)| {
                use super::compose::PreparedSendTransport;
                let remote = match transport {
                    PreparedSendTransport::Gmail(provider) => ConnectedProvider::Gmail(provider),
                    PreparedSendTransport::Outlook(provider) => {
                        ConnectedProvider::Outlook(provider)
                    }
                    PreparedSendTransport::Smtp(_) => {
                        return Err(PebbleError::UnsupportedProvider(
                            "Remote drafts require OAuth".into(),
                        ))
                    }
                };
                Ok((remote, sender))
            });
        save_prepared_oauth_draft(
            &state,
            &account_id,
            &draft,
            &provenance,
            prepared,
            editor_mode.as_deref(),
        )
        .await
    } else {
        save_local_draft_with_metadata(
            &state,
            &account_id,
            &draft,
            &provenance,
            editor_mode.as_deref(),
        )
    }?;
    Ok(saved_id)
}

#[derive(serde::Serialize)]
pub struct DraftContent {
    message: pebble_core::Message,
    attachments: Vec<pebble_core::Attachment>,
    editor_mode: String,
}

pub async fn get_draft(state: AppStateRef, draft_id: String) -> Result<DraftContent, PebbleError> {
    load_draft_content(&state, &draft_id)
}

fn load_draft_content(state: &AppState, draft_id: &str) -> Result<DraftContent, PebbleError> {
    let message = state
        .store
        .get_message(draft_id)?
        .filter(|message| message.is_draft)
        .ok_or_else(|| PebbleError::Validation("Draft not found".into()))?;
    ensure_draft_editable(&state.store, draft_id)?;
    crate::send_controls::ensure_source_draft_available(state, &message.account_id, draft_id)?;
    let attachments = state.store.list_attachments_by_message(draft_id)?;
    if attachments.iter().any(|attachment| {
        !attachment.is_inline
            && attachment
                .local_path
                .as_deref()
                .is_none_or(|path| !std::path::Path::new(path).is_file())
    }) {
        return Err(PebbleError::Validation(
            "Draft attachments are not available locally; sync the account first".into(),
        ));
    }
    let editor_mode = load_draft_editor_metadata(state, &message)?
        .and_then(|metadata| metadata.editor_mode)
        .filter(|mode| matches!(mode.as_str(), "rich" | "markdown" | "html"))
        .unwrap_or_else(|| {
            if message.body_html_raw.is_empty() {
                "markdown"
            } else {
                "rich"
            }
            .into()
        });
    let source_paths: Vec<String> = attachments
        .iter()
        .filter(|attachment| !attachment.is_inline)
        .filter_map(|attachment| attachment.local_path.clone())
        .collect();
    // Persisted attachment paths must stay under the server-owned attachment root.
    let source_paths = validate_draft_attachment_sources(&state.attachments_dir, &source_paths)?;
    let attachments =
        stage_local_attachment_records(&state.attachments_dir, "compose_staging", &source_paths)?;
    Ok(DraftContent {
        message,
        attachments,
        editor_mode,
    })
}

pub(crate) fn delete_local_only_draft(
    state: &AppState,
    message: &pebble_core::Message,
) -> Result<bool, PebbleError> {
    if !message.is_draft || !message.remote_id.is_empty() {
        return Ok(false);
    }
    delete_local_draft(state, &message.id)?;
    super::messages::remove_search_documents(state, std::slice::from_ref(&message.id))?;
    Ok(true)
}

async fn save_prepared_oauth_draft<R: RemoteDraftOperations>(
    state: &AppState,
    account_id: &str,
    draft: &DraftMessage,
    provenance: &DraftProvenance,
    prepared: Result<(R, EmailAddress), PebbleError>,
    editor_mode: Option<&str>,
) -> Result<String, PebbleError> {
    match prepared {
        Ok((remote, sender)) => {
            let mut verified_draft = draft.clone();
            verified_draft.from = Some(sender);
            save_oauth_draft_with_fallback(
                state,
                account_id,
                &verified_draft,
                provenance,
                &remote,
                editor_mode,
            )
            .await
        }
        Err(error) => {
            warn!("Draft identity verification failed; preserving local draft: {error}");
            save_local_draft_with_metadata(state, account_id, draft, provenance, editor_mode)
        }
    }
}

async fn save_oauth_draft_with_fallback<R: RemoteDraftOperations>(
    state: &AppState,
    account_id: &str,
    draft: &DraftMessage,
    provenance: &DraftProvenance,
    remote: &R,
    editor_mode: Option<&str>,
) -> Result<String, PebbleError> {
    if let Some(id) = provenance.local_id.as_deref() {
        ensure_draft_editable(&state.store, id)?;
    }
    let remote_result = if let Some(remote_id) = provenance.remote_id.as_deref() {
        remote.update_draft(remote_id, draft).await
    } else {
        remote.create_draft(draft).await
    };

    match remote_result {
        Ok(identity) => {
            let remote_id = identity.draft_id;
            let message_id = identity.message_id.as_deref().unwrap_or(&remote_id);
            store_draft_editor_metadata(
                state,
                &draft_editor_key(account_id, "remote", message_id),
                editor_mode,
                Some(&remote_id),
            )?;
            if let Some(local_id) = provenance.local_id.as_deref() {
                if let Err(error) = delete_local_draft(state, local_id) {
                    warn!(
                        "Remote draft {remote_id} was saved, but local fallback {local_id} could not be deleted: {error}"
                    );
                }
            }
            Ok(remote_id)
        }
        Err(error) => {
            warn!("Remote draft save failed; preserving encrypted local fallback: {error}");
            save_local_draft_with_metadata(state, account_id, draft, provenance, editor_mode)
        }
    }
}

fn save_local_draft_with_metadata(
    state: &AppState,
    account_id: &str,
    draft: &DraftMessage,
    provenance: &DraftProvenance,
    editor_mode: Option<&str>,
) -> Result<String, PebbleError> {
    let id = save_draft_locally(
        state,
        account_id,
        draft,
        provenance.local_id.as_deref(),
        provenance.remote_id.as_deref(),
    )?;
    store_draft_editor_metadata(
        state,
        &draft_editor_key(account_id, "local", &id),
        editor_mode,
        provenance.remote_id.as_deref(),
    )?;
    Ok(id)
}

fn save_draft_locally(
    state: &AppState,
    account_id: &str,
    draft: &DraftMessage,
    existing_local_id: Option<&str>,
    remote_draft_id: Option<&str>,
) -> std::result::Result<String, PebbleError> {
    if let Some(id) = existing_local_id {
        ensure_draft_editable(&state.store, id)?;
    }
    let id = existing_local_id
        .map(ToOwned::to_owned)
        .unwrap_or_else(pebble_core::new_id);
    let previous_local_paths: Vec<String> = state
        .store
        .list_attachments_by_message(&id)?
        .into_iter()
        .filter_map(|attachment| attachment.local_path)
        .collect();
    let drafts_folder = crate::patch::drafts::ensure_local_drafts_folder(&state.store, account_id)?;
    let attachment_records =
        stage_local_attachment_records(&state.attachments_dir, &id, &draft.attachment_paths)?;

    let msg = pebble_core::Message {
        id: id.clone(),
        account_id: account_id.to_string(),
        remote_id: remote_draft_id.unwrap_or_default().to_string(),
        message_id_header: None,
        in_reply_to: draft.in_reply_to.clone(),
        references_header: None,
        thread_id: None,
        subject: draft.subject.clone(),
        snippet: draft.body_text.chars().take(200).collect(),
        from_address: draft
            .from
            .as_ref()
            .map(|from| from.address.clone())
            .unwrap_or_default(),
        from_name: draft
            .from
            .as_ref()
            .and_then(|from| from.name.clone())
            .unwrap_or_default(),
        to_list: draft.to.clone(),
        cc_list: draft.cc.clone(),
        bcc_list: draft.bcc.clone(),
        body_text: draft.body_text.clone(),
        body_html_raw: draft.body_html.clone().unwrap_or_default(),
        has_attachments: !attachment_records.is_empty(),
        is_read: true,
        is_starred: false,
        is_draft: true,
        date: pebble_core::now_timestamp(),
        remote_version: None,
        is_deleted: false,
        deleted_at: None,
        created_at: pebble_core::now_timestamp(),
        updated_at: pebble_core::now_timestamp(),
    };
    let folder_ids = vec![drafts_folder.id];
    if let Err(error) =
        state
            .store
            .replace_message_with_attachments(&msg, &folder_ids, &attachment_records)
    {
        cleanup_staged_attachment_records(&attachment_records);
        return Err(error);
    }
    cleanup_unreferenced_local_attachment_paths(state, &previous_local_paths);
    Ok(id)
}

pub async fn delete_draft(
    state: AppStateRef,
    account_id: String,
    draft_id: String,
) -> Result<(), PebbleError> {
    delete_owned_draft(&state, account_id, draft_id).await
}

pub(crate) async fn delete_owned_draft(
    state: &AppState,
    account_id: String,
    draft_id: String,
) -> Result<(), PebbleError> {
    let provenance = resolve_editable_draft_provenance(state, &account_id, Some(&draft_id))?;
    let provider_type = state.store.get_account(&account_id)?.map(|a| a.provider);

    if requires_remote_draft_delete(provider_type.clone()) {
        if let Some(remote_id) = provenance.remote_id.as_deref() {
            let provider = provider_type.as_ref().ok_or_else(|| {
                PebbleError::Internal(
                    "OAuth draft deletion requires a persisted account provider".to_string(),
                )
            })?;
            let conn = ConnectedProvider::connect(state, &account_id, provider)
                .await
                .map_err(|error| {
                    PebbleError::Network(format!(
                        "Could not connect to delete remote draft; local fallback was retained: {error}"
                    ))
                })?;
            let delete_result = conn.delete_draft(remote_id).await;
            conn.disconnect().await;
            delete_result?;
        }
    }

    if let Some(local_id) = provenance.local_id.as_deref() {
        delete_local_draft(state, local_id)?;
    }
    Ok(())
}

fn validate_draft_attachment_sources(
    root: &std::path::Path,
    paths: &[String],
) -> Result<Vec<String>, PebbleError> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let root = root
        .canonicalize()
        .map_err(|error| PebbleError::Internal(error.to_string()))?;
    paths
        .iter()
        .map(|path| {
            let path = std::path::Path::new(path)
                .canonicalize()
                .map_err(|error| PebbleError::Internal(error.to_string()))?;
            if !path.starts_with(&root) || !path.is_file() {
                return Err(PebbleError::Validation(
                    "Attachment path is outside attachment storage".into(),
                ));
            }
            Ok(path.to_string_lossy().into_owned())
        })
        .collect()
}

pub async fn dispatch_command(
    state: AppStateRef,
    command: &str,
    args: serde_json::Value,
) -> Result<serde_json::Value, crate::error::ApiError> {
    use crate::error::ApiError;
    match command {
        "save_draft" => {
            #[derive(serde::Deserialize)]
            struct Args {
                account_id: String,
                to: Vec<String>,
                cc: Vec<String>,
                bcc: Vec<String>,
                subject: String,
                body_text: String,
                #[serde(default)]
                body_html: Option<String>,
                #[serde(default)]
                in_reply_to: Option<String>,
                #[serde(default)]
                attachment_paths: Option<Vec<String>>,
                #[serde(default)]
                existing_draft_id: Option<String>,
                #[serde(default)]
                editor_mode: Option<String>,
            }
            let args: Args = serde_json::from_value(args).map_err(|error| {
                ApiError::BadRequest(format!("invalid save_draft args: {error}"))
            })?;
            let id = save_draft(
                state,
                args.account_id,
                args.to,
                args.cc,
                args.bcc,
                args.subject,
                args.body_text,
                args.body_html,
                args.in_reply_to,
                args.attachment_paths,
                args.existing_draft_id,
                args.editor_mode,
            )
            .await
            .map_err(ApiError::from_pebble)?;
            Ok(serde_json::json!(id))
        }
        "get_draft" => {
            #[derive(serde::Deserialize)]
            struct Args {
                draft_id: String,
            }
            let args: Args = serde_json::from_value(args).map_err(|error| {
                ApiError::BadRequest(format!("invalid get_draft args: {error}"))
            })?;
            serde_json::to_value(
                get_draft(state, args.draft_id)
                    .await
                    .map_err(ApiError::from_pebble)?,
            )
            .map_err(ApiError::from_serialize)
        }
        "delete_draft" => {
            #[derive(serde::Deserialize)]
            struct Args {
                account_id: String,
                draft_id: String,
            }
            let args: Args = serde_json::from_value(args).map_err(|error| {
                ApiError::BadRequest(format!("invalid delete_draft args: {error}"))
            })?;
            delete_draft(state, args.account_id, args.draft_id)
                .await
                .map_err(ApiError::from_pebble)?;
            Ok(serde_json::Value::Null)
        }
        _ => Err(ApiError::NotFound(format!("unknown command: {command}"))),
    }
}

#[cfg(test)]
mod tests;
