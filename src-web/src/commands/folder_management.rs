//! Server-first folder edits and durable, account-scoped Move To operations.
use super::messages::{connect_imap, connect_remote, refresh_search_documents_in};
use crate::blocking::run_blocking_core;
use crate::state::{AppState, AppStateRef};
use pebble_core::traits::{
    CreateFolderRequest, LabelDelta, MoveRequest, RemoteFolderRef, RemoteIdUpdate,
    RemoteMessageRef, RenameFolderRequest,
};
use pebble_core::{new_id, Folder, FolderType, Message, PebbleError, ProviderType, Result};
use pebble_mail::imap::folder_management::encode_folder_segment;
use pebble_mail::provider::mutations::{
    editable_folder, folder_name_collision as collision, imap_rename_changes,
};
use pebble_store::pending_ops::{MailOp, MailOpEnvelope, ManagedMoveOp};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;

// A live sync must not rediscover old names between server RENAME and local
// reconciliation. Folder edits use the native bounded graceful-stop policy.
async fn pause_sync(state: &AppState, account: &str) -> bool {
    state
        .sync_manager
        .stop_account_gracefully_inner(account, std::time::Duration::from_secs(5))
        .await
}

fn validate_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name != name.trim()
        || name.len() > 255
        || name.chars().any(char::is_control)
        || name == "."
        || name == ".."
    {
        return Err(PebbleError::Validation("Use a nonempty name, at most 255 bytes, without control characters or leading/trailing spaces".into()));
    }
    Ok(())
}

fn owned_folder(folders: &[Folder], id: &str) -> Result<Folder> {
    folders
        .iter()
        .find(|f| f.id == id)
        .cloned()
        .ok_or_else(|| PebbleError::Validation("Folder does not belong to this account".into()))
}

async fn load_folder_context(
    state: &AppState,
    account_id: &str,
    require_idle: bool,
) -> Result<(pebble_core::Account, Vec<Folder>)> {
    let store = state.store.clone();
    let account_id = account_id.to_owned();
    run_blocking_core(move || {
        let account = store
            .get_account(&account_id)?
            .ok_or_else(|| PebbleError::Validation("Account not found".into()))?;
        if require_idle
            && store
                .pending_mail_ops_summary(Some(&account_id))?
                .total_active_count
                > 0
        {
            return Err(PebbleError::Validation(
                "Finish or dismiss pending mail operations before renaming folders".into(),
            ));
        }
        Ok((account, store.list_folders(&account_id)?))
    })
    .await
}

async fn commit_folder_rename(
    state: &AppState,
    account_id: &str,
    changes: Vec<Folder>,
) -> Result<Vec<Folder>> {
    let store = state.store.clone();
    let account_id = account_id.to_owned();
    run_blocking_core(move || {
        store.reconcile_folder_rename(&account_id, &changes)?;
        store.list_folders(&account_id)
    })
    .await
}

pub async fn create_mail_folder(
    state: AppStateRef,
    account_id: String,
    name: String,
    parent_id: Option<String>,
    parent_remote_id: Option<String>,
) -> Result<Folder> {
    validate_name(&name)?;
    let lifecycle = state.sync_manager.account_lifecycle_lock(&account_id).await;
    let _lifecycle = lifecycle.lock().await;
    let restart = pause_sync(&state, &account_id).await;
    let result = create_folder_inner(
        &state,
        &account_id,
        &name,
        parent_id.as_deref(),
        parent_remote_id.as_deref(),
    )
    .await;
    if restart {
        let _ = state
            .sync_manager
            .start_account_inner(
                account_id,
                Some(state.sync_manager.preferred_poll_interval_secs()),
            )
            .await;
    }
    result
}

pub async fn get_mail_folder_parents(
    state: AppStateRef,
    account_id: String,
) -> Result<Vec<pebble_mail::imap::folder_management::ImapFolderParent>> {
    let (account, _) = load_folder_context(&state, &account_id, false).await?;
    if account.provider != ProviderType::Imap {
        return Ok(Vec::new());
    }
    let imap = connect_imap(&state, &account_id).await?;
    let result = imap.folder_parents().await;
    let _ = imap.disconnect().await;
    result
}

async fn create_folder_inner(
    state: &AppState,
    account_id: &str,
    name: &str,
    parent_id: Option<&str>,
    parent_remote_id: Option<&str>,
) -> Result<Folder> {
    let (account, folders) = load_folder_context(state, account_id, false).await?;
    let parent = parent_id.map(|id| owned_folder(&folders, id)).transpose()?;
    if parent_remote_id.is_some() && (account.provider != ProviderType::Imap || parent_id.is_some())
    {
        return Err(PebbleError::Validation(
            "A remote parent is only supported for IMAP hierarchy selection".into(),
        ));
    }
    if parent.as_ref().is_some_and(|p| {
        p.folder_type == FolderType::Category
            || (account.provider == ProviderType::Gmail && p.is_system)
    }) {
        return Err(PebbleError::UnsupportedProvider(
            "This folder cannot contain child folders".into(),
        ));
    }
    if parent.as_ref().is_some_and(|f| {
        f.remote_id.starts_with("__local_") && account.provider != ProviderType::Pop3
    }) {
        return Err(PebbleError::Validation(
            "Remote folders cannot be created inside a local folder".into(),
        ));
    }
    collision(&folders, None, name, parent_id, None)?;
    let mut created = if account.provider == ProviderType::Pop3 {
        Folder {
            id: new_id(),
            account_id: account_id.into(),
            remote_id: format!("__local_folder_{}", new_id()),
            name: name.into(),
            folder_type: FolderType::Folder,
            role: None,
            parent_id: parent_id.map(str::to_owned),
            color: None,
            is_system: false,
            sort_order: 100,
        }
    } else {
        let remote = connect_remote(state, account_id, &account.provider).await?;
        let result = remote
            .create_remote_folder(CreateFolderRequest {
                account_id,
                name,
                parent: parent.as_ref(),
                parent_remote_id,
            })
            .await;
        remote.close().await;
        result?
    };
    created.account_id = account_id.into();
    created.parent_id = parent_id.or(parent_remote_id).map(str::to_owned);
    let store = state.store.clone();
    let account_id = account_id.to_owned();
    run_blocking_core(move || {
        created.id = store.insert_folder(&created)?;
        if account.provider == ProviderType::Imap {
            store.include_managed_imap_folder(&account_id, &created.remote_id)?;
        }
        Ok(created)
    })
    .await
}

pub async fn rename_mail_folder(
    state: AppStateRef,
    account_id: String,
    folder_id: String,
    name: String,
) -> Result<Vec<Folder>> {
    validate_name(&name)?;
    let lifecycle = state.sync_manager.account_lifecycle_lock(&account_id).await;
    let _lifecycle = lifecycle.lock().await;
    let restart = pause_sync(&state, &account_id).await;
    let result = rename_folder_inner(&state, &account_id, &folder_id, &name).await;
    if restart {
        let _ = state
            .sync_manager
            .start_account_inner(
                account_id,
                Some(state.sync_manager.preferred_poll_interval_secs()),
            )
            .await;
    }
    result
}

async fn rename_folder_inner(
    state: &AppState,
    account_id: &str,
    folder_id: &str,
    name: &str,
) -> Result<Vec<Folder>> {
    let (account, folders) = load_folder_context(state, account_id, true).await?;
    let folder = owned_folder(&folders, folder_id)?;
    // Older IMAP rows marked every folder as system. The fresh LIST below is
    // authoritative for their attributes; roles/local system IDs stay guarded.
    if account.provider != ProviderType::Imap {
        editable_folder(&folder)?;
    } else if folder.role.is_some() || folder.remote_id.starts_with("__local_") {
        return Err(PebbleError::Validation(
            "System folders cannot be renamed".into(),
        ));
    }
    let changes = if account.provider == ProviderType::Pop3 {
        collision(
            &folders,
            None,
            name,
            folder.parent_id.as_deref(),
            Some(&folder.id),
        )?;
        vec![Folder {
            name: name.into(),
            ..folder
        }]
    } else {
        let remote = connect_remote(state, account_id, &account.provider).await?;
        let result = remote
            .rename_remote_folder(RenameFolderRequest {
                account_id,
                local_folders: &folders,
                folder: &folder,
                name,
            })
            .await;
        remote.close().await;
        result?
    };
    commit_folder_rename(state, account_id, changes).await
}

pub async fn rename_mail_folder_namespace(
    state: AppStateRef,
    account_id: String,
    remote_id: String,
    name: String,
) -> Result<Vec<Folder>> {
    validate_name(&name)?;
    let lifecycle = state.sync_manager.account_lifecycle_lock(&account_id).await;
    let _lifecycle = lifecycle.lock().await;
    let restart = pause_sync(&state, &account_id).await;
    let result = rename_namespace_inner(&state, &account_id, &remote_id, &name).await;
    if restart {
        let _ = state
            .sync_manager
            .start_account_inner(
                account_id,
                Some(state.sync_manager.preferred_poll_interval_secs()),
            )
            .await;
    }
    result
}

async fn rename_namespace_inner(
    state: &AppState,
    account_id: &str,
    remote_id: &str,
    name: &str,
) -> Result<Vec<Folder>> {
    let (account, folders) = load_folder_context(state, account_id, true).await?;
    if account.provider != ProviderType::Imap {
        return Err(PebbleError::Validation(
            "Only IMAP namespaces can be renamed".into(),
        ));
    }
    let imap = connect_imap(state, account_id).await?;
    let result = async {
        let parents = imap.folder_parents().await?;
        let source = parents
            .iter()
            .find(|p| p.remote_id == remote_id && !p.selectable)
            .ok_or_else(|| PebbleError::Validation("Nonselectable namespace not found".into()))?;
        if source.is_system {
            return Err(PebbleError::Validation(
                "System folders cannot be renamed".into(),
            ));
        }
        let delimiter = source.delimiter.as_deref().ok_or_else(|| {
            PebbleError::Validation("Flat namespaces cannot be renamed here".into())
        })?;
        let segment = encode_folder_segment(name, Some(delimiter))?;
        let new_remote = remote_id.rsplit_once(delimiter).map_or_else(
            || segment.clone(),
            |(p, _)| format!("{p}{delimiter}{segment}"),
        );
        let prefix = format!("{remote_id}{delimiter}");
        if parents
            .iter()
            .any(|p| p.remote_id.starts_with(&prefix) && p.is_system)
        {
            return Err(PebbleError::Validation(
                "A hierarchy containing system folders cannot be renamed".into(),
            ));
        }
        for p in parents
            .iter()
            .filter(|p| p.remote_id == remote_id || p.remote_id.starts_with(&prefix))
        {
            let new = format!("{new_remote}{}", &p.remote_id[remote_id.len()..]);
            if parents
                .iter()
                .any(|f| f.remote_id.eq_ignore_ascii_case(&new))
            {
                return Err(PebbleError::Validation(
                    "A folder with that name already exists".into(),
                ));
            }
        }
        let source_folder = Folder {
            id: String::new(),
            account_id: account_id.into(),
            remote_id: remote_id.into(),
            name: source.name.clone(),
            folder_type: FolderType::Folder,
            role: None,
            parent_id: None,
            color: None,
            is_system: false,
            sort_order: 0,
        };
        let mut changes =
            imap_rename_changes(&folders, &source_folder, &new_remote, Some(delimiter));
        for child in &mut changes {
            if child.parent_id.as_deref() == Some(remote_id) {
                child.parent_id = Some(new_remote.clone());
            }
        }
        imap.rename_folder(remote_id, &new_remote).await?;
        commit_folder_rename(state, account_id, changes).await
    }
    .await;
    let _ = imap.disconnect().await;
    result
}

#[derive(Serialize)]
pub struct MoveFailure {
    pub message_id: String,
    pub error: String,
}
#[derive(Default, Serialize)]
pub struct MoveResult {
    pub moved_ids: Vec<String>,
    pub failures: Vec<MoveFailure>,
}

#[derive(Serialize)]
pub struct MailMoveContext {
    pub provider: ProviderType,
    pub folder_ids_by_message: HashMap<String, Vec<String>>,
}

pub fn get_mail_move_context(
    state: AppStateRef,
    account_id: String,
    message_ids: Vec<String>,
) -> Result<MailMoveContext> {
    if message_ids.is_empty() || message_ids.len() > 500 {
        return Err(PebbleError::Validation(
            "Select between 1 and 500 messages".into(),
        ));
    }
    let provider = state
        .store
        .get_account(&account_id)?
        .ok_or_else(|| PebbleError::Validation("Account not found".into()))?
        .provider;
    let mut folder_ids_by_message = HashMap::new();
    for id in message_ids {
        let message = state
            .store
            .get_message(&id)?
            .ok_or_else(|| PebbleError::Validation("Message not found".into()))?;
        if message.account_id != account_id {
            return Err(PebbleError::Validation(
                "Cross-account moves are not supported".into(),
            ));
        }
        folder_ids_by_message.insert(id.clone(), state.store.get_message_folder_ids(&id)?);
    }
    Ok(MailMoveContext {
        provider,
        folder_ids_by_message,
    })
}

pub async fn move_mail_messages(
    state: AppStateRef,
    account_id: String,
    message_ids: Vec<String>,
    source_folder_id: Option<String>,
    target_folder_id: String,
) -> Result<MoveResult> {
    let started = std::time::Instant::now();
    tracing::info!(
        "move_mail_messages: {} message(s), {:?} -> {target_folder_id}",
        message_ids.len(),
        source_folder_id
    );
    let lifecycle = state.sync_manager.account_lifecycle_lock(&account_id).await;
    let _lifecycle = lifecycle.lock().await;
    tracing::info!(
        "move_mail_messages: account lock after {:?}",
        started.elapsed()
    );
    let restart = pause_sync(&state, &account_id).await;
    tracing::info!(
        "move_mail_messages: sync paused (was running: {restart}) after {:?}",
        started.elapsed()
    );
    let result = move_messages_inner(
        &state,
        &account_id,
        message_ids,
        source_folder_id,
        target_folder_id,
    )
    .await;
    match &result {
        Ok(moved) => {
            for failure in &moved.failures {
                tracing::warn!(
                    "move_mail_messages: {} failed: {}",
                    failure.message_id,
                    failure.error
                );
            }
            tracing::info!(
                "move_mail_messages: {} moved, {} failed in {:?}",
                moved.moved_ids.len(),
                moved.failures.len(),
                started.elapsed()
            );
        }
        Err(error) => tracing::warn!(
            "move_mail_messages failed after {:?}: {error}",
            started.elapsed()
        ),
    }
    let _ = state.emit(crate::events::MAIL_PENDING_OPS_CHANGED, ());
    if restart {
        let _ = state
            .sync_manager
            .start_account_inner(
                account_id,
                Some(state.sync_manager.preferred_poll_interval_secs()),
            )
            .await;
    }
    result
}

async fn move_messages_inner(
    state: &AppState,
    account_id: &str,
    message_ids: Vec<String>,
    source_folder_id: Option<String>,
    target_folder_id: String,
) -> Result<MoveResult> {
    if message_ids.is_empty() || message_ids.len() > 500 {
        return Err(PebbleError::Validation(
            "Select between 1 and 500 messages".into(),
        ));
    }
    let store = state.store.clone();
    let account_id_owned = account_id.to_owned();
    let (folders, target, messages) = run_blocking_core(move || {
        let account_id = account_id_owned;
        let folders = store.list_folders(&account_id)?;
        let target = owned_folder(&folders, &target_folder_id)?;
        if target.role == Some(pebble_core::FolderRole::Drafts)
            || target.remote_id == "__local_outbox__"
            || target.folder_type == FolderType::Category
        {
            return Err(PebbleError::Validation(
                "This folder cannot receive moved messages".into(),
            ));
        }
        // Validate the entire batch account boundary before any remote side effects.
        let mut messages = Vec::new();
        for id in message_ids
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>()
        {
            let msg = store
                .get_message(&id)?
                .ok_or_else(|| PebbleError::Validation("Message not found".into()))?;
            if msg.account_id != account_id {
                return Err(PebbleError::Validation(
                    "Cross-account moves are not supported".into(),
                ));
            }
            messages.push(msg);
        }
        Ok((folders, target, messages))
    })
    .await?;
    let mut result = MoveResult::default();
    for message in messages {
        let outcome = async {
            let store = state.store.clone();
            let message = message.clone();
            let folders = folders.clone();
            let target = target.clone();
            let source_folder_id = source_folder_id.clone();
            let message_for_stage = message.clone();
            let (payload, op_id) = run_blocking_core(move || {
                let message = message_for_stage;
                if message.is_draft {
                    return Err(PebbleError::Validation(
                        "Drafts cannot be moved; finish editing first".into(),
                    ));
                }
                let memberships = store.get_message_folder_ids(&message.id)?;
                if memberships.contains(&target.id) {
                    return Err(PebbleError::Validation(
                        "Message is already in this folder".into(),
                    ));
                }
                let source = if let Some(id) = source_folder_id.as_deref() {
                    let source = owned_folder(&folders, id)?;
                    if !memberships.contains(&source.id) {
                        return Err(PebbleError::Validation(
                            "Message is not in the selected source folder".into(),
                        ));
                    }
                    source
                } else {
                    if memberships.len() != 1 {
                        return Err(PebbleError::Validation(
                            "Choose a source folder for messages with multiple labels".into(),
                        ));
                    }
                    owned_folder(&folders, &memberships[0])?
                };
                validate_move_route(&store, &message, &source, &target)?;
                let payload = ManagedMoveOp {
                    source_folder_id: Some(source.id),
                    target_folder_id: Some(target.id),
                    source_folder_remote_id: Some(source.remote_id),
                    target_folder_remote_id: Some(target.remote_id),
                };
                let envelope = MailOpEnvelope::new(
                    &message.account_id,
                    &message.remote_id,
                    MailOp::ManagedMove(payload.clone()),
                );
                let op_id = store.stage_managed_move(
                    &message.account_id,
                    &message.id,
                    &envelope.to_json(),
                )?;
                Ok((payload, op_id))
            })
            .await?;
            let remote_result = replay_managed_move(state, &message, &payload).await;
            let store = state.store.clone();
            run_blocking_core(move || match remote_result {
                Ok(()) => store.mark_pending_mail_op_done(&op_id),
                Err(error) => {
                    store.mark_pending_mail_op_failed(&op_id, &error.to_string())?;
                    Err(PebbleError::Network(format!(
                        "Move failed and is queued for retry: {error}"
                    )))
                }
            })
            .await
        }
        .await;
        match outcome {
            Ok(()) => result.moved_ids.push(message.id),
            Err(error) => result.failures.push(MoveFailure {
                message_id: message.id,
                error: error.to_string(),
            }),
        }
    }
    Ok(result)
}

fn validate_move_route(
    store: &pebble_store::Store,
    message: &Message,
    source: &Folder,
    target: &Folder,
) -> Result<ProviderType> {
    if message.is_draft
        || target.role == Some(pebble_core::FolderRole::Drafts)
        || target.folder_type == FolderType::Category
        || target.remote_id == "__local_outbox__"
    {
        return Err(PebbleError::Validation(
            "Drafts, Outbox and categories cannot be moved with Move To".into(),
        ));
    }
    if source.account_id != message.account_id
        || target.account_id != message.account_id
        || source.id == target.id
    {
        return Err(PebbleError::Validation(
            "Invalid or cross-account move".into(),
        ));
    }
    let provider = store
        .get_account(&message.account_id)?
        .ok_or_else(|| PebbleError::Validation("Account not found".into()))?
        .provider;
    if provider == ProviderType::Gmail && !target.remote_id.starts_with("__local_") {
        let mutable = |f: &Folder| {
            !f.is_system
                || matches!(
                    f.role,
                    Some(
                        pebble_core::FolderRole::Inbox
                            | pebble_core::FolderRole::Spam
                            | pebble_core::FolderRole::Trash
                    )
                )
        };
        if !mutable(source) || !mutable(target) {
            return Err(PebbleError::UnsupportedProvider(
                "Gmail permits moving only between user labels, Inbox, Spam and Trash".into(),
            ));
        }
    }
    if provider != ProviderType::Pop3
        && source.remote_id.starts_with("__local_") != target.remote_id.starts_with("__local_")
    {
        return Err(PebbleError::UnsupportedProvider(
            "Move To cannot transfer messages between server and device-only folders".into(),
        ));
    }
    Ok(provider)
}

/// Called by the pending-op worker too. Completes membership and remote identity
/// together, so replay sees an already-completed move rather than a UID neighbor.
pub async fn replay_managed_move(
    state: &AppState,
    message: &Message,
    payload: &ManagedMoveOp,
) -> Result<()> {
    let store = state.store.clone();
    let message_for_lookup = message.clone();
    let payload = payload.clone();
    let context = run_blocking_core(move || {
        let message = message_for_lookup;
        let field = |value: &Option<String>| {
            value
                .clone()
                .ok_or_else(|| PebbleError::Validation("Invalid move payload".into()))
        };
        let folders = store.list_folders(&message.account_id)?;
        let source = owned_folder(&folders, &field(&payload.source_folder_id)?)?;
        let target = owned_folder(&folders, &field(&payload.target_folder_id)?)?;
        let provider = validate_move_route(&store, &message, &source, &target)?;
        let memberships = store.get_message_folder_ids(&message.id)?;
        if memberships.contains(&target.id) && !memberships.contains(&source.id) {
            return Ok(None);
        }
        if !memberships.contains(&source.id) {
            return Err(PebbleError::Validation(
                "The source folder changed while this move was pending".into(),
            ));
        }
        Ok(Some((source, target, provider)))
    })
    .await?;
    let Some((source, target, provider)) = context else {
        return Ok(());
    };
    let local = provider == ProviderType::Pop3
        || source.remote_id.starts_with("__local_")
        || target.remote_id.starts_with("__local_");
    if local {
        let store = state.store.clone();
        let message_id = message.id.clone();
        let target_id = target.id.clone();
        run_blocking_core(move || store.move_message_to_folder(&message_id, &target_id)).await?;
    } else {
        let remote = connect_remote(state, &message.account_id, &provider).await?;
        let labels = LabelDelta {
            add_labels: vec![target.remote_id.clone()],
            remove_labels: vec![source.remote_id.clone()],
        };
        let result = remote
            .move_to_folder(
                RemoteMessageRef {
                    remote_id: &message.remote_id,
                    message_id_header: message.message_id_header.as_deref(),
                },
                MoveRequest {
                    source: Some(RemoteFolderRef::of(&source)),
                    target: RemoteFolderRef::of(&target),
                    labels: Some(&labels),
                    recover_previous_attempt: true,
                },
            )
            .await;
        remote.close().await;
        let update = result?;
        let store = state.store.clone();
        let message_id = message.id.clone();
        let source_id = source.id.clone();
        let target_id = target.id.clone();
        run_blocking_core(move || match update {
            RemoteIdUpdate::Unchanged => {
                store.move_message_label_membership(&message_id, &source_id, &target_id)
            }
            RemoteIdUpdate::Global(id) | RemoteIdUpdate::InFolder { remote_id: id, .. } => {
                store.move_message_to_folder_with_remote_id(&message_id, &target_id, &id)
            }
        })
        .await?;
    }
    let store = state.store.clone();
    let search = state.search.clone();
    let message_id = message.id.clone();
    run_blocking_core(move || refresh_search_documents_in(&store, &search, &[message_id])).await
}

pub(crate) async fn dispatch_command(
    state: AppStateRef,
    command: &str,
    args: Value,
) -> std::result::Result<Value, crate::error::ApiError> {
    macro_rules! call {
        ($function:ident, $($field:ident : $ty:ty),* $(,)?) => {{
            #[derive(serde::Deserialize)]
            struct Args {
                $($field: $ty,)*
            }
            let args: Args = serde_json::from_value(args).map_err(|error| {
                crate::error::ApiError::BadRequest(format!("invalid {command} args: {error}"))
            })?;
            let result = $function(state, $(args.$field,)*).await?;
            serde_json::to_value(result).map_err(crate::error::ApiError::from_serialize)
        }};
    }
    match command {
        "create_mail_folder" => {
            call!(create_mail_folder, account_id: String, name: String, parent_id: Option<String>, parent_remote_id: Option<String>)
        }
        "rename_mail_folder" => {
            call!(rename_mail_folder, account_id: String, folder_id: String, name: String)
        }
        "rename_mail_folder_namespace" => {
            call!(rename_mail_folder_namespace, account_id: String, remote_id: String, name: String)
        }
        "get_mail_folder_parents" => call!(get_mail_folder_parents, account_id: String),
        "move_mail_messages" => {
            call!(move_mail_messages, account_id: String, message_ids: Vec<String>, source_folder_id: Option<String>, target_folder_id: String)
        }
        "get_mail_move_context" => {
            #[derive(serde::Deserialize)]
            struct Args {
                account_id: String,
                message_ids: Vec<String>,
            }
            let args: Args = serde_json::from_value(args).map_err(|e| {
                crate::error::ApiError::BadRequest(format!("invalid {command} args: {e}"))
            })?;
            let result = crate::blocking::run_blocking(move || {
                get_mail_move_context(state, args.account_id, args.message_ids)
            })
            .await?;
            serde_json::to_value(result).map_err(crate::error::ApiError::from_serialize)
        }
        _ => Err(crate::error::ApiError::NotFound(format!(
            "unknown command: {command}"
        ))),
    }
}

#[cfg(test)]
mod tests;
