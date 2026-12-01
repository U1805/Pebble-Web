use super::*;

#[tokio::test]
async fn follow_up_http_preserves_account_scope_resolution_and_events() {
    let state = TestState::new();
    state.add_account("a", ProviderType::Pop3);
    state.add_account("b", ProviderType::Pop3);
    let message: pebble_core::Message = serde_json::from_value(json!({
        "id":"sent", "account_id":"a", "remote_id":"7", "message_id_header":"<sent@example.test>",
        "thread_id":"thread", "subject":"Proposal", "snippet":"", "from_address":"a@example.test", "from_name":"A",
        "to_list":[{"name":"B","address":"b@example.test"}], "cc_list":[], "bcc_list":[], "body_text":"Proposal", "body_html_raw":"", "has_attachments":false,
        "is_read":true, "is_starred":false, "is_draft":false, "date":1, "is_deleted":false, "created_at":1, "updated_at":1
    })).unwrap();
    state.store.insert_message(&message, &[]).unwrap();
    let (status, error) = command(
        &state,
        "create_thread_watch",
        json!({"account_id":"b","message_id":"sent"}),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error["error"]["message"],
        "Message belongs to another account"
    );
    let mut events = state.ws_broadcast.subscribe();
    let starts_at = pebble_core::now_timestamp() + 3600;
    let (status, watch) = command(
        &state,
        "create_thread_watch",
        json!({"account_id":"a","message_id":"sent","deadline":1,"starts_at":starts_at}),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(watch["accountId"], "a");
    assert_eq!(watch["createdAt"], starts_at);
    assert_eq!(watch["participants"], json!(["b@example.test"]));
    let event: Value = serde_json::from_str(&events.try_recv().unwrap()).unwrap();
    assert_eq!(event, json!({"type":"agent:events-changed","payload":null}));
    let id = watch["id"].as_str().unwrap();
    let (_, paused) = command(
        &state,
        "update_thread_watch",
        json!({"id":id,"status":"paused","clear_deadline":true}),
        true,
    )
    .await;
    assert_eq!(paused["status"], "paused");
    assert_eq!(paused["deadline"], Value::Null);
    assert_eq!(
        command(
            &state,
            "get_thread_watch_for",
            json!({"account_id":"b","thread_id":"thread"}),
            true
        )
        .await
        .1,
        Value::Null
    );
    let inserted = state
        .store
        .insert_agent_event(
            &pebble_store::agent::NewAgentEvent {
                kind: "watch_overdue".into(),
                dedupe_key: "test-overdue".into(),
                account_id: Some("a".into()),
                watch_id: Some(id.into()),
                ..Default::default()
            },
            pebble_core::now_timestamp(),
        )
        .unwrap()
        .unwrap();
    let (_, resolved) = command(
        &state,
        "resolve_agent_event",
        json!({"id":inserted.id,"action":"wait","days":0}),
        true,
    )
    .await;
    assert_eq!(resolved["resolution"]["days"], 1);
    assert_eq!(
        state.store.get_thread_watch(id).unwrap().unwrap().status,
        "active"
    );
    assert_eq!(
        command(
            &state,
            "mark_agent_events_read",
            json!({"up_to":pebble_core::now_timestamp()}),
            true
        )
        .await
        .1,
        0,
        "resolved entries are already read"
    );
    assert_eq!(
        command(&state, "count_unread_agent_events", json!({}), true)
            .await
            .1,
        0
    );
}

#[tokio::test]
async fn model_http_preserves_encrypted_keys_only_for_the_saved_origin() {
    let state = TestState::new();
    let (status, saved) = command(&state, "set_agent_model", json!({"endpoint":"http://localhost:11434/v1/","model":" small ","api_key":"test-private-key"}), true).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(saved["hasApiKey"], true);
    assert_eq!(saved["local"], true);
    assert!(!saved.to_string().contains("test-private-key"));
    let cipher = state
        .store
        .get_secure_user_data("agent_model")
        .unwrap()
        .unwrap();
    assert!(!cipher
        .windows(b"test-private-key".len())
        .any(|bytes| bytes == b"test-private-key"));
    let (_, kept) = command(
        &state,
        "set_agent_model",
        json!({"endpoint":"http://localhost:11434","model":"other","api_key":""}),
        true,
    )
    .await;
    assert_eq!(kept["hasApiKey"], true);
    let (_, changed) = command(
        &state,
        "set_agent_model",
        json!({"endpoint":"https://other.example.test","model":"other"}),
        true,
    )
    .await;
    assert_eq!(changed["hasApiKey"], false);
    assert_eq!(
        command(
            &state,
            "set_agent_model",
            json!({"endpoint":"http://remote.example.test","model":"other"}),
            true
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        command(&state, "get_agent_model", json!({}), true).await.1,
        changed,
        "rejected config retains saved state"
    );
    assert_eq!(
        command(&state, "clear_agent_model", json!({}), true)
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        command(&state, "get_agent_model", json!({}), true).await.1["configured"],
        false
    );
}
