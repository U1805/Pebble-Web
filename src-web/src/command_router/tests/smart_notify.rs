use super::*;

#[tokio::test]
async fn notification_preferences_and_sender_settings_round_trip_through_http() {
    let state = TestState::new();
    state.add_account("a", ProviderType::Imap);
    assert_eq!(
        command(
            &state,
            "set_notify_prefs",
            json!({"account_id":"a","prefs":{"mode":"important_only"}}),
            true
        )
        .await
        .0,
        StatusCode::OK
    );
    let (status, settings) = command(&state, "get_notify_settings", json!({}), true).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(settings["accounts"]["a"]["mode"], "important_only");
    assert_eq!(
        command(
            &state,
            "set_sender_pref",
            json!({"account_id":"a","pattern":"sender@example.test","kind":"vip"}),
            true
        )
        .await
        .0,
        StatusCode::OK
    );
    let (status, senders) = command(&state, "list_sender_prefs", json!({}), true).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(senders[0]["account_id"], "a");
    assert_eq!(senders[0]["pattern"], "sender@example.test");
    assert_eq!(senders[0]["kind"], "vip");
}

#[tokio::test]
async fn log_delivery_receipts_and_digest_use_the_same_persisted_decisions() {
    let state = TestState::new();
    state.add_account("a", ProviderType::Pop3);
    let message: pebble_core::Message = serde_json::from_value(json!({
        "id":"mail", "account_id":"a", "remote_id":"7", "message_id_header":"<mail@example.test>",
        "thread_id":"thread", "subject":"Digest mail", "snippet":"", "from_address":"sender@example.test", "from_name":"Sender",
        "to_list":[], "cc_list":[], "bcc_list":[], "body_text":"body", "body_html_raw":"", "has_attachments":false,
        "is_read":false, "is_starred":false, "is_draft":false, "date":1, "is_deleted":false, "created_at":1, "updated_at":1
    })).unwrap();
    state.store.insert_message(&message, &[]).unwrap();
    state
        .store
        .insert_notification_log(&pebble_store::notify::NewNotificationLog {
            account_id: "a",
            message_key: "mid:mail",
            message_id: "mail",
            tier: "digest",
            reason: "default",
            why: None,
            created_at: 1,
        })
        .unwrap();
    let (_, digest) = command(&state, "list_digest", json!({"limit":10}), true).await;
    assert_eq!(digest[0]["messageId"], "mail");
    assert_eq!(digest[0]["fromAddress"], "sender@example.test");
    assert_eq!(digest[0]["delivered"], false);
    let app = crate::router(state.state.clone());
    for authorized in [false, true] {
        let mut request = Request::post("/api/v1/notifications/delivered")
            .header("content-type", "application/json");
        if authorized {
            request = request.header(
                "authorization",
                format!(
                    "Bearer {}",
                    auth::create_token(&state.config.jwt_secret, 1).unwrap()
                ),
            );
        }
        let response = app
            .clone()
            .oneshot(
                request
                    .body(Body::from(
                        json!({"account_id":"a","message_keys":["mid:mail"]}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            if authorized {
                StatusCode::OK
            } else {
                StatusCode::UNAUTHORIZED
            }
        );
        assert_eq!(
            command(&state, "list_notification_log", json!({}), true)
                .await
                .1[0]["delivered"],
            authorized
        );
    }
    assert_eq!(
        command(&state, "mark_digest_seen", json!({}), true).await.1,
        1
    );
    assert_eq!(
        command(&state, "list_digest", json!({}), true).await.1,
        json!([])
    );
}
