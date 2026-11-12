use super::*;
use pebble_core::{new_id, now_timestamp, Account, Message, ProviderType};
use pebble_store::Store;
use std::sync::Mutex;

#[test]
fn local_only_draft_deletion_needs_no_imap_uid_or_connection() {
    let state = test_state();
    let message = make_local_draft("account-a", "local-draft", "");
    state.store.insert_message(&message, &[]).unwrap();
    assert!(delete_local_only_draft(&state, &message).unwrap());
    assert!(state.store.get_message(&message.id).unwrap().is_none());
    let remote = make_local_draft("account-a", "remote-draft", "123");
    state.store.insert_message(&remote, &[]).unwrap();
    assert!(!delete_local_only_draft(&state, &remote).unwrap());
    assert!(state.store.get_message(&remote.id).unwrap().is_some());
}

#[test]
fn resumed_draft_keeps_metadata_and_stable_attachment_sources_across_saves() {
    let state = test_state();
    std::fs::create_dir_all(&state.attachments_dir).unwrap();
    let source = state.attachments_dir.join("original.txt");
    std::fs::write(&source, b"payload").unwrap();
    let mut draft = draft_message("正文");
    draft.bcc.push(EmailAddress {
        name: None,
        address: "hidden@example.com".into(),
    });
    draft.in_reply_to = Some("<parent@example.com>".into());
    draft.body_text = "**正文**".into();
    draft.attachment_paths = vec![source.to_string_lossy().into_owned()];
    let id = save_draft_locally(&state, "account-a", &draft, None, None).unwrap();
    super::super::encrypted_store::store_secure_user_data(
        &state.crypto,
        &state.store,
        &format!("draft-editor:{id}"),
        b"markdown",
    )
    .unwrap();
    let loaded = load_draft_content(&state, &id).unwrap();
    assert_eq!(loaded.editor_mode, "markdown");
    assert_eq!(loaded.message.bcc_list[0].address, "hidden@example.com");
    assert_eq!(loaded.message.in_reply_to, draft.in_reply_to);
    let staged = loaded.attachments[0].local_path.clone().unwrap();
    assert!(
        std::path::Path::new(&staged).starts_with(state.attachments_dir.join("compose_staging"))
    );
    draft.attachment_paths = vec![staged.clone()];
    for subject in ["First edit", "Second edit"] {
        draft.subject = subject.into();
        assert_eq!(
            save_draft_locally(&state, "account-a", &draft, Some(&id), None).unwrap(),
            id
        );
        assert_eq!(std::fs::read(&staged).unwrap(), b"payload");
    }
    delete_local_draft(&state, &id).unwrap();
    assert!(state.store.get_message(&id).unwrap().is_none());
    assert!(state
        .store
        .get_secure_user_data(&format!("draft-editor:{id}"))
        .unwrap()
        .is_none());
    let _ = std::fs::remove_dir_all(&state.attachments_dir);
}

#[test]
fn resume_rejects_missing_attachments_and_non_drafts() {
    let state = test_state();
    let mut message = make_local_draft("account-a", "draft", "");
    message.is_draft = false;
    state.store.insert_message(&message, &[]).unwrap();
    assert!(load_draft_content(&state, &message.id).is_err());
    message.id = "draft-with-missing-attachment".into();
    message.is_draft = true;
    state.store.insert_message(&message, &[]).unwrap();
    state
        .store
        .insert_attachment(&pebble_core::Attachment {
            id: new_id(),
            message_id: message.id.clone(),
            filename: "lost.txt".into(),
            mime_type: "text/plain".into(),
            size: 2,
            local_path: None,
            content_id: None,
            is_inline: false,
        })
        .unwrap();
    assert!(load_draft_content(&state, &message.id).is_err());
}

#[test]
fn inline_drafts_cannot_be_resumed_or_overwritten_and_keep_original_payload() {
    for inline_flag in [true, false] {
        let state = test_state();
        std::fs::create_dir_all(&state.attachments_dir).unwrap();
        let path = state.attachments_dir.join("inline.png");
        std::fs::write(&path, b"original inline image").unwrap();
        let mut message = make_local_draft("account-a", "inline-draft", "");
        message.body_html_raw = "<img src=\"cid:original\">".into();
        state.store.insert_message(&message, &[]).unwrap();
        let attachment = pebble_core::Attachment {
            id: new_id(),
            message_id: message.id.clone(),
            filename: "inline.png".into(),
            mime_type: "image/png".into(),
            size: 21,
            local_path: Some(path.to_string_lossy().into_owned()),
            content_id: Some("original".into()),
            is_inline: inline_flag,
        };
        state.store.insert_attachment(&attachment).unwrap();
        assert!(
            matches!(load_draft_content(&state, &message.id), Err(PebbleError::Validation(error)) if error == INLINE_DRAFT_UNSUPPORTED)
        );
        assert!(save_draft_locally(
            &state,
            "account-a",
            &draft_message("replacement"),
            Some(&message.id),
            None
        )
        .is_err());
        let original = state.store.get_message(&message.id).unwrap().unwrap();
        assert_eq!(original.body_html_raw, message.body_html_raw);
        assert_eq!(
            state
                .store
                .list_attachments_by_message(&message.id)
                .unwrap()[0]
                .id,
            attachment.id
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"original inline image");
        let _ = std::fs::remove_dir_all(&state.attachments_dir);
    }
}

#[test]
fn cid_body_is_protected_even_when_attachment_records_are_missing() {
    let state = test_state();
    let mut message = make_local_draft("account-a", "cid-draft", "");
    message.body_html_raw = "<img src=\"CID:not-downloaded\">".into();
    state.store.insert_message(&message, &[]).unwrap();
    assert!(
        matches!(load_draft_content(&state, &message.id), Err(PebbleError::Validation(error)) if error == INLINE_DRAFT_UNSUPPORTED)
    );
    assert!(save_draft_locally(
        &state,
        "account-a",
        &draft_message("replacement"),
        Some(&message.id),
        None
    )
    .is_err());
    assert_eq!(
        state
            .store
            .get_message(&message.id)
            .unwrap()
            .unwrap()
            .body_html_raw,
        message.body_html_raw
    );
}

fn make_account(id: &str, email: &str, provider: ProviderType) -> Account {
    let now = now_timestamp();
    Account {
        account_label: None,
        provider_display_name: None,
        id: id.to_string(),
        email: email.to_string(),
        display_name: email.to_string(),
        color: None,
        provider,
        created_at: now,
        updated_at: now,
    }
}

fn make_local_draft(account_id: &str, id: &str, remote_id: &str) -> Message {
    let now = now_timestamp();
    Message {
        id: id.to_string(),
        account_id: account_id.to_string(),
        remote_id: remote_id.to_string(),
        message_id_header: None,
        in_reply_to: None,
        references_header: None,
        thread_id: None,
        subject: "Draft".to_string(),
        snippet: "Draft body".to_string(),
        from_address: String::new(),
        from_name: String::new(),
        to_list: Vec::new(),
        cc_list: Vec::new(),
        bcc_list: Vec::new(),
        body_text: "Draft body".to_string(),
        body_html_raw: String::new(),
        has_attachments: false,
        is_read: true,
        is_starred: false,
        is_draft: true,
        date: now,
        remote_version: None,
        is_deleted: false,
        deleted_at: None,
        created_at: now,
        updated_at: now,
    }
}

fn draft_message(subject: &str) -> DraftMessage {
    DraftMessage {
        from: None,
        id: None,
        to: Vec::new(),
        cc: Vec::new(),
        bcc: Vec::new(),
        subject: subject.to_string(),
        body_text: format!("{subject} body"),
        body_html: None,
        in_reply_to: None,
        attachment_paths: Vec::new(),
    }
}

fn test_state() -> crate::test_support::TestState {
    let state = crate::test_support::TestState::new();
    state
        .store
        .insert_account(&make_account(
            "account-a",
            "a@example.com",
            ProviderType::Gmail,
        ))
        .unwrap();
    state
}

struct SuccessfulRemote {
    created_id: String,
    message_id: Option<String>,
    updated_ids: Mutex<Vec<String>>,
    created_from: std::sync::Arc<Mutex<Vec<Option<EmailAddress>>>>,
}

impl SuccessfulRemote {
    fn new(created_id: &str) -> Self {
        Self {
            created_id: created_id.to_string(),
            message_id: None,
            updated_ids: Mutex::new(Vec::new()),
            created_from: Default::default(),
        }
    }
}

impl RemoteDraftOperations for SuccessfulRemote {
    async fn create_draft(&self, draft: &DraftMessage) -> Result<RemoteDraftIdentity, PebbleError> {
        self.created_from.lock().unwrap().push(draft.from.clone());
        Ok(RemoteDraftIdentity {
            draft_id: self.created_id.clone(),
            message_id: Some(
                self.message_id
                    .clone()
                    .unwrap_or_else(|| self.created_id.clone()),
            ),
        })
    }

    async fn update_draft(
        &self,
        draft_id: &str,
        _draft: &DraftMessage,
    ) -> Result<RemoteDraftIdentity, PebbleError> {
        self.updated_ids.lock().unwrap().push(draft_id.to_string());
        Ok(RemoteDraftIdentity {
            draft_id: draft_id.into(),
            message_id: Some(self.message_id.clone().unwrap_or_else(|| draft_id.into())),
        })
    }

    async fn delete_draft(&self, _draft_id: &str) -> Result<(), PebbleError> {
        Ok(())
    }
}

struct FailingRemote;

#[tokio::test]
async fn inline_oauth_drafts_are_rejected_before_any_remote_write_or_local_fallback() {
    let state = test_state();
    let mut message = make_local_draft("account-a", "inline-oauth", "gmail-message");
    message.body_html_raw = "<img src=\"cid:original\">".into();
    state.store.insert_message(&message, &[]).unwrap();
    let provenance =
        resolve_editable_draft_provenance(&state, "account-a", Some(&message.id)).unwrap();
    let remote = SuccessfulRemote::new("must-not-create");
    let error = save_oauth_draft_with_fallback(
        &state,
        "account-a",
        &draft_message("replacement"),
        &provenance,
        &remote,
        Some("html"),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, PebbleError::Validation(error) if error == INLINE_DRAFT_UNSUPPORTED));
    assert!(remote.created_from.lock().unwrap().is_empty());
    assert!(remote.updated_ids.lock().unwrap().is_empty());
    assert_eq!(
        state
            .store
            .get_message(&message.id)
            .unwrap()
            .unwrap()
            .body_html_raw,
        message.body_html_raw
    );
    assert!(!state.attachments_dir.exists());
}

#[tokio::test]
async fn oauth_modes_follow_synced_message_identity_on_create_and_update() {
    for provider in [ProviderType::Gmail, ProviderType::Outlook] {
        for mode in ["html", "markdown", "rich"] {
            let state = test_state();
            let account_id = if provider == ProviderType::Gmail {
                "account-a"
            } else {
                "account-outlook"
            };
            if provider == ProviderType::Outlook {
                state
                    .store
                    .insert_account(&make_account(
                        account_id,
                        "outlook@example.com",
                        provider.clone(),
                    ))
                    .unwrap();
            }
            let draft_id = "remote-draft";
            let message_id = if provider == ProviderType::Gmail {
                "gmail-message"
            } else {
                draft_id
            };
            let mut remote = SuccessfulRemote::new(draft_id);
            remote.message_id = Some(message_id.into());
            let mut original = draft_message("original source");
            original.body_html =
                Some("<table style=\"width:73%\"><tr><td>HTML source</td></tr></table>".into());
            original.body_text = "# Original Markdown source".into();
            let provenance = DraftProvenance {
                local_id: None,
                remote_id: None,
            };
            let saved = save_oauth_draft_with_fallback(
                &state,
                account_id,
                &original,
                &provenance,
                &remote,
                Some(mode),
            )
            .await
            .unwrap();
            assert_eq!(saved, draft_id);
            let mut synced = make_local_draft(account_id, &new_id(), message_id);
            synced.body_html_raw = original.body_html.clone().unwrap();
            synced.body_text = original.body_text.clone();
            state.store.insert_message(&synced, &[]).unwrap();
            assert_ne!(synced.id, saved);
            let loaded = load_draft_content(&state, &synced.id).unwrap();
            assert_eq!(loaded.editor_mode, mode);
            assert_eq!(
                loaded.message.body_html_raw,
                original.body_html.clone().unwrap()
            );
            assert_eq!(loaded.message.body_text, original.body_text);
            let provenance =
                resolve_editable_draft_provenance(&state, account_id, Some(&synced.id)).unwrap();
            assert_eq!(provenance.remote_id.as_deref(), Some(draft_id));

            let updated_message_id = if provider == ProviderType::Gmail {
                "gmail-replaced-message"
            } else {
                draft_id
            };
            remote.message_id = Some(updated_message_id.into());
            let updated_mode = match mode {
                "html" => "markdown",
                "markdown" => "rich",
                _ => "html",
            };
            save_oauth_draft_with_fallback(
                &state,
                account_id,
                &draft_message("updated"),
                &provenance,
                &remote,
                Some(updated_mode),
            )
            .await
            .unwrap();
            assert_eq!(remote.updated_ids.lock().unwrap().as_slice(), &[draft_id]);
            let resynced = make_local_draft(account_id, &new_id(), updated_message_id);
            state.store.insert_message(&resynced, &[]).unwrap();
            assert_eq!(
                load_draft_content(&state, &resynced.id)
                    .unwrap()
                    .editor_mode,
                updated_mode
            );
            assert_eq!(
                resolve_editable_draft_provenance(&state, account_id, Some(&resynced.id))
                    .unwrap()
                    .remote_id
                    .as_deref(),
                Some(draft_id)
            );
        }
    }
}

#[tokio::test]
async fn oauth_local_fallback_keeps_modes_through_promotion_and_offline_updates() {
    for mode in ["html", "markdown", "rich"] {
        let state = test_state();
        let provenance = DraftProvenance {
            local_id: None,
            remote_id: None,
        };
        let draft = draft_message("offline");
        let local_id = save_oauth_draft_with_fallback(
            &state,
            "account-a",
            &draft,
            &provenance,
            &FailingRemote,
            Some(mode),
        )
        .await
        .unwrap();
        assert_eq!(
            load_draft_content(&state, &local_id).unwrap().editor_mode,
            mode
        );
        let provenance =
            resolve_editable_draft_provenance(&state, "account-a", Some(&local_id)).unwrap();
        let mut remote = SuccessfulRemote::new("gmail-draft");
        remote.message_id = Some("gmail-message".into());
        save_oauth_draft_with_fallback(
            &state,
            "account-a",
            &draft,
            &provenance,
            &remote,
            Some(mode),
        )
        .await
        .unwrap();
        assert!(state.store.get_message(&local_id).unwrap().is_none());
        let synced = make_local_draft("account-a", &new_id(), "gmail-message");
        state.store.insert_message(&synced, &[]).unwrap();
        assert_eq!(
            load_draft_content(&state, &synced.id).unwrap().editor_mode,
            mode
        );
        let provenance =
            resolve_editable_draft_provenance(&state, "account-a", Some(&synced.id)).unwrap();
        let fallback = save_oauth_draft_with_fallback(
            &state,
            "account-a",
            &draft,
            &provenance,
            &FailingRemote,
            Some(mode),
        )
        .await
        .unwrap();
        let provenance =
            resolve_editable_draft_provenance(&state, "account-a", Some(&fallback)).unwrap();
        assert_eq!(provenance.remote_id.as_deref(), Some("gmail-draft"));
        assert_eq!(
            load_draft_content(&state, &fallback).unwrap().editor_mode,
            mode
        );
        remote.message_id = Some("gmail-new-message".into());
        save_oauth_draft_with_fallback(
            &state,
            "account-a",
            &draft,
            &provenance,
            &remote,
            Some(mode),
        )
        .await
        .unwrap();
        assert_eq!(
            remote.updated_ids.lock().unwrap().as_slice(),
            &["gmail-draft"]
        );
        let resynced = make_local_draft("account-a", &new_id(), "gmail-new-message");
        state.store.insert_message(&resynced, &[]).unwrap();
        assert_eq!(
            load_draft_content(&state, &resynced.id)
                .unwrap()
                .editor_mode,
            mode
        );
    }
}

#[test]
fn editor_metadata_is_account_scoped_and_does_not_alias_local_and_remote_ids() {
    let state = test_state();
    state
        .store
        .insert_account(&make_account(
            "account-b",
            "b@example.com",
            ProviderType::Outlook,
        ))
        .unwrap();
    for (account, mode) in [("account-a", "html"), ("account-b", "markdown")] {
        let key = draft_editor_key(account, "remote", "same-remote-id");
        store_draft_editor_metadata(&state, &key, Some(mode), Some("same-draft-id")).unwrap();
        let message = make_local_draft(account, &new_id(), "same-remote-id");
        state.store.insert_message(&message, &[]).unwrap();
        assert_eq!(
            load_draft_content(&state, &message.id).unwrap().editor_mode,
            mode
        );
    }
    let first_account_again = make_local_draft("account-a", &new_id(), "same-remote-id");
    assert_eq!(
        load_draft_editor_metadata(&state, &first_account_again)
            .unwrap()
            .unwrap()
            .editor_mode
            .as_deref(),
        Some("html")
    );
    assert_ne!(
        draft_editor_key("account-a", "local", "same-remote-id"),
        draft_editor_key("account-a", "remote", "same-remote-id")
    );
    assert_ne!(
        draft_editor_key("a:b", "remote", "c"),
        draft_editor_key("a", "remote", "b:c")
    );
    let unrelated = make_local_draft("account-b", &new_id(), "other-id");
    state.store.insert_message(&unrelated, &[]).unwrap();
    assert!(load_draft_editor_metadata(&state, &unrelated)
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn prepared_draft_uses_verified_sender_from_the_same_connection() {
    let state = test_state();
    let draft = draft_message("Legacy draft");
    let remote = SuccessfulRemote::new("verified-remote");
    let observed = remote.created_from.clone();
    let sender = EmailAddress {
        name: Some("Verified sender".into()),
        address: "a@example.com".into(),
    };
    let provenance = DraftProvenance {
        local_id: None,
        remote_id: None,
    };
    save_prepared_oauth_draft(
        &state,
        "account-a",
        &draft,
        &provenance,
        Ok((remote, sender.clone())),
        None,
    )
    .await
    .unwrap();
    let observed = observed.lock().unwrap();
    assert_eq!(observed.len(), 1);
    let from = observed[0]
        .as_ref()
        .expect("Verified sender must reach the remote draft");
    assert_eq!(from.address, sender.address);
    assert_eq!(from.name, sender.name);
}

#[tokio::test]
async fn prepared_draft_identity_mismatch_stays_local_without_remote_calls() {
    let state = test_state();
    let draft = draft_message("Keep private draft");
    let remote = SuccessfulRemote::new("must-not-upload");
    let observed = remote.created_from.clone();
    let identity = pebble_core::OAuthMailboxIdentity {
        subject: "gmail:other".into(),
        email: "other@example.com".into(),
        display_name: None,
    };
    let prepared = state
        .store
        .apply_verified_oauth_identity("account-a", "a@example.com", &identity, false)
        .map(|()| {
            (
                remote,
                EmailAddress {
                    name: identity.display_name.clone(),
                    address: identity.email.clone(),
                },
            )
        });
    assert!(prepared.is_err());
    let provenance = DraftProvenance {
        local_id: None,
        remote_id: None,
    };
    let id = save_prepared_oauth_draft(&state, "account-a", &draft, &provenance, prepared, None)
        .await
        .unwrap();
    assert!(observed.lock().unwrap().is_empty());
    let stored = state.store.get_message(&id).unwrap().unwrap();
    assert!(stored.is_draft);
    assert_eq!(stored.subject, "Keep private draft");
    assert_eq!(stored.body_text, draft.body_text);
}

impl RemoteDraftOperations for FailingRemote {
    async fn create_draft(
        &self,
        _draft: &DraftMessage,
    ) -> Result<RemoteDraftIdentity, PebbleError> {
        Err(PebbleError::Network("provider unavailable".to_string()))
    }

    async fn update_draft(
        &self,
        _draft_id: &str,
        _draft: &DraftMessage,
    ) -> Result<RemoteDraftIdentity, PebbleError> {
        Err(PebbleError::Network("provider unavailable".to_string()))
    }

    async fn delete_draft(&self, _draft_id: &str) -> Result<(), PebbleError> {
        Err(PebbleError::Network("provider unavailable".to_string()))
    }
}

#[test]
fn draft_delete_does_not_require_remote_delete_for_local_or_imap() {
    assert!(!requires_remote_draft_delete(None));
    assert!(!requires_remote_draft_delete(Some(ProviderType::Imap)));
}

#[test]
fn draft_delete_requires_remote_delete_for_oauth_providers() {
    assert!(requires_remote_draft_delete(Some(ProviderType::Gmail)));
    assert!(requires_remote_draft_delete(Some(ProviderType::Outlook)));
}

#[test]
fn draft_provenance_rejects_cross_account_local_id() {
    let store = Store::open_in_memory().unwrap();
    let account_a = make_account("account-a", "a@example.com", ProviderType::Gmail);
    let account_b = make_account("account-b", "b@example.com", ProviderType::Gmail);
    store.insert_account(&account_a).unwrap();
    store.insert_account(&account_b).unwrap();
    let draft_id = new_id();
    let draft = make_local_draft(&account_a.id, &draft_id, "");
    store.insert_message(&draft, &[]).unwrap();

    let err = resolve_draft_provenance(&store, &account_b.id, Some(&draft_id)).unwrap_err();

    assert!(matches!(err, PebbleError::Validation(_)));
}

#[test]
fn provenance_distinguishes_local_fallback_from_remote_id() {
    let store = Store::open_in_memory().unwrap();
    let account = make_account("account-a", "a@example.com", ProviderType::Gmail);
    store.insert_account(&account).unwrap();
    let draft_id = new_id();
    let draft = make_local_draft(&account.id, &draft_id, "remote-draft-1");
    store.insert_message(&draft, &[]).unwrap();

    assert_eq!(
        resolve_draft_provenance(&store, &account.id, Some(&draft_id)).unwrap(),
        DraftProvenance {
            local_id: Some(draft_id),
            remote_id: Some("remote-draft-1".to_string()),
        }
    );
    assert_eq!(
        resolve_draft_provenance(&store, &account.id, Some("remote-draft-2")).unwrap(),
        DraftProvenance {
            local_id: None,
            remote_id: Some("remote-draft-2".to_string()),
        }
    );
}

#[tokio::test]
async fn local_only_fallback_is_promoted_to_remote_without_reusing_local_id() {
    let state = test_state();
    let local_id = new_id();
    state
        .store
        .insert_message(&make_local_draft("account-a", &local_id, ""), &[])
        .unwrap();
    let provenance = resolve_draft_provenance(&state.store, "account-a", Some(&local_id)).unwrap();
    let remote = SuccessfulRemote::new("remote-created");

    let saved_id = save_oauth_draft_with_fallback(
        &state,
        "account-a",
        &draft_message("online"),
        &provenance,
        &remote,
        None,
    )
    .await
    .unwrap();

    assert_eq!(saved_id, "remote-created");
    assert!(state.store.get_message(&local_id).unwrap().is_none());
}

#[tokio::test]
async fn failed_remote_update_persists_origin_and_recovers_online() {
    let state = test_state();
    let remote_provenance = DraftProvenance {
        local_id: None,
        remote_id: Some("remote-original".to_string()),
    };
    let local_id = save_oauth_draft_with_fallback(
        &state,
        "account-a",
        &draft_message("offline edit"),
        &remote_provenance,
        &FailingRemote,
        None,
    )
    .await
    .unwrap();
    let local = state.store.get_message(&local_id).unwrap().unwrap();
    assert_eq!(local.remote_id, "remote-original");
    assert_eq!(local.subject, "offline edit");

    let recovered = resolve_draft_provenance(&state.store, "account-a", Some(&local_id)).unwrap();
    let remote = SuccessfulRemote::new("must-not-create");
    let saved_id = save_oauth_draft_with_fallback(
        &state,
        "account-a",
        &draft_message("online edit"),
        &recovered,
        &remote,
        None,
    )
    .await
    .unwrap();

    assert_eq!(saved_id, "remote-original");
    assert_eq!(
        remote.updated_ids.lock().unwrap().as_slice(),
        &["remote-original".to_string()]
    );
    assert!(state.store.get_message(&local_id).unwrap().is_none());
}

#[tokio::test]
async fn failed_new_remote_draft_is_saved_as_local_only() {
    let state = test_state();
    let local_id = save_oauth_draft_with_fallback(
        &state,
        "account-a",
        &draft_message("new offline"),
        &DraftProvenance {
            local_id: None,
            remote_id: None,
        },
        &FailingRemote,
        None,
    )
    .await
    .unwrap();
    let local = state.store.get_message(&local_id).unwrap().unwrap();
    assert!(local.remote_id.is_empty());
    assert_eq!(local.subject, "new offline");
}

#[test]
fn failed_local_store_removes_newly_staged_attachment_files() {
    fn count_files(path: &std::path::Path) -> usize {
        let Ok(entries) = std::fs::read_dir(path) else {
            return 0;
        };
        entries
            .filter_map(|entry| entry.ok())
            .map(|entry| {
                if entry.file_type().is_ok_and(|file_type| file_type.is_dir()) {
                    count_files(&entry.path())
                } else {
                    usize::from(entry.file_type().is_ok_and(|file_type| file_type.is_file()))
                }
            })
            .sum()
    }

    let state = test_state();
    let source_dir = std::env::temp_dir().join(format!("pebble-draft-source-{}", new_id()));
    std::fs::create_dir_all(&source_dir).unwrap();
    let source = source_dir.join("report.txt");
    std::fs::write(&source, b"draft attachment").unwrap();
    let mut draft = draft_message("local failure");
    draft.attachment_paths = vec![source.to_string_lossy().to_string()];

    let result = save_draft_locally(&state, "missing-account", &draft, None, None);

    assert!(result.is_err());
    let stored_files = count_files(&state.attachments_dir);
    assert_eq!(stored_files, 0);

    let _ = std::fs::remove_dir_all(source_dir);
    let _ = std::fs::remove_dir_all(&state.attachments_dir);
}
