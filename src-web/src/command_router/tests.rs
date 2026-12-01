use crate::{auth, test_support::TestState};
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    routing::post,
    Router,
};
use pebble_core::ProviderType;
use serde_json::{json, Value};
use tower::ServiceExt;

mod agent;
mod agent_chat;
mod batch_storage;
#[cfg(unix)]
mod mcp;
mod query;
mod scoped_read;
mod secrets;
mod sending;
mod smart_notify;
mod workflows;

#[tokio::test]
async fn unknown_commands_require_auth_and_return_a_structured_not_found() {
    let state = TestState::new();
    assert_eq!(
        command(&state, "unknown", json!({}), false).await.0,
        StatusCode::UNAUTHORIZED
    );
    let (status, body) = command(&state, "unknown", json!({}), true).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "NOT_FOUND");
    assert_eq!(body["error"]["message"], "unknown command: unknown");
}

async fn command(
    state: &TestState,
    name: &str,
    args: Value,
    authenticated: bool,
) -> (StatusCode, Value) {
    let app = Router::new()
        .route("/command/{command}", post(super::handle_command))
        .with_state(state.state.clone());
    let mut request =
        Request::post(format!("/command/{name}")).header("content-type", "application/json");
    if authenticated {
        request = request.header(
            "authorization",
            format!(
                "Bearer {}",
                auth::create_token(&state.config.jwt_secret, 1).unwrap()
            ),
        );
    }
    let response = app
        .oneshot(request.body(Body::from(args.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn draft_round_trip_preserves_mode_attachments_and_local_visibility() {
    let state = TestState::new();
    state.add_account("imap", ProviderType::Imap);
    let source = crate::commands::compose::stage_compose_attachment_bytes(
        &state.attachments_dir,
        "report.txt",
        b"payload",
    )
    .unwrap();
    let (status, id) = command(&state, "save_draft", json!({
        "account_id":"imap", "to":["recipient@example.test"], "cc":[], "bcc":["hidden@example.test"],
        "subject":"Resume me", "body_text":"# Draft", "editor_mode":"markdown",
        "in_reply_to":"<parent@example.test>", "attachment_paths":[source],
    }), true).await;
    assert_eq!(status, StatusCode::OK);
    let id = id.as_str().unwrap();
    let (status, loaded) = command(&state, "get_draft", json!({"draft_id":id}), true).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(loaded["editor_mode"], "markdown");
    assert_eq!(loaded["message"]["in_reply_to"], "<parent@example.test>");
    assert_eq!(
        loaded["message"]["bcc_list"][0]["address"],
        "hidden@example.test"
    );
    let path = loaded["attachments"][0]["local_path"].as_str().unwrap();
    assert_eq!(std::fs::read(path).unwrap(), b"payload");
    assert!(std::path::Path::new(path).starts_with(state.attachments_dir.join("compose_staging")));
    for subject in ["First edit", "Second edit"] {
        let (status, saved) = command(
            &state,
            "save_draft",
            json!({
                "account_id":"imap", "existing_draft_id":id,
                "to":["recipient@example.test"], "cc":[], "bcc":["hidden@example.test"],
                "subject":subject, "body_text":"# Draft", "editor_mode":"markdown",
                "in_reply_to":"<parent@example.test>", "attachment_paths":[path],
            }),
            true,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{saved}");
        assert_eq!(saved, json!(id));
        assert_eq!(std::fs::read(path).unwrap(), b"payload");
    }
    let (status, edited) = command(&state, "get_draft", json!({"draft_id":id}), true).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(edited["message"]["subject"], "Second edit");
    assert_eq!(edited["editor_mode"], "markdown");
    assert_eq!(edited["attachments"].as_array().unwrap().len(), 1);
    let folder_id = state
        .store
        .get_message_folder_ids(id)
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(
        state
            .store
            .list_threads_by_folder(&folder_id, 20, 0)
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        command(&state, "delete_message", json!({"message_id":id}), true)
            .await
            .0,
        StatusCode::OK
    );
    assert!(state.store.get_message(id).unwrap().is_none());
    assert!(state
        .store
        .get_secure_user_data(&format!("draft-editor:{id}"))
        .unwrap()
        .is_none());
    assert_eq!(
        state
            .store
            .pending_mail_ops_summary(None)
            .unwrap()
            .total_active_count,
        0
    );
}

#[tokio::test]
async fn sync_range_reads_legacy_defaults_and_rejects_invalid_pop3_ranges() {
    let state = TestState::new();
    state.add_account("pop", ProviderType::Pop3);
    assert_eq!(
        command(
            &state,
            "get_account_sync_range",
            json!({"account_id":"pop"}),
            true
        )
        .await,
        (StatusCode::OK, Value::Null)
    );
    for days in [0, 30, 36501] {
        assert_eq!(
            command(
                &state,
                "update_account_sync_range",
                json!({"account_id":"pop", "days":days}),
                true
            )
            .await
            .0,
            StatusCode::BAD_REQUEST
        );
    }
    assert!(state
        .store
        .get_sync_state("pop")
        .unwrap()
        .unwrap()
        .sync_range_days
        .is_none());
}

#[tokio::test]
async fn manual_retry_requires_confirmation_and_preserves_remote_receipts() {
    let state = TestState::new();
    state.add_account("imap", ProviderType::Imap);
    let (_, id) = command(&state, "save_draft", json!({"account_id":"imap", "to":[], "cc":[], "bcc":[], "subject":"Queued", "body_text":"body"}), true).await;
    let id = id.as_str().unwrap();
    let op = state
        .store
        .insert_pending_mail_op("imap", id, "send", "{\"remote_succeeded\":true}")
        .unwrap();
    state
        .store
        .mark_pending_mail_op_stopped(&op, "local finalize failed")
        .unwrap();
    assert_eq!(
        command(
            &state,
            "retry_failed_send",
            json!({"op_id":op, "confirm_duplicate_risk":false}),
            true
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert!(state
        .store
        .list_retryable_pending_mail_ops(10)
        .unwrap()
        .is_empty());
    let mut events = state.ws_broadcast.subscribe();
    assert_eq!(
        command(
            &state,
            "retry_failed_send",
            json!({"op_id":op, "confirm_duplicate_risk":true}),
            true
        )
        .await
        .0,
        StatusCode::OK
    );
    assert!(events.try_recv().is_ok());
    let retry = state
        .store
        .list_retryable_pending_mail_ops(10)
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&retry.payload_json).unwrap()["remote_succeeded"],
        true
    );
    state
        .store
        .mark_pending_mail_op_stopped(&op, "stopped")
        .unwrap();
    state.store.soft_delete_message(id).unwrap();
    assert_eq!(
        command(
            &state,
            "retry_failed_send",
            json!({"op_id":op, "confirm_duplicate_risk":true}),
            true
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
}
