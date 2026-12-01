use super::*;

fn fixture() -> TestState {
    let state = TestState::new();
    for account in ["a", "b"] {
        state.add_account(account, ProviderType::Pop3);
        let folder = serde_json::from_value(json!({
            "id":account,"account_id":account,"remote_id":"INBOX","name":"Inbox",
            "folder_type":"folder","role":"inbox","parent_id":null,"color":null,
            "is_system":true,"sort_order":0
        }))
        .unwrap();
        state.store.insert_folder(&folder).unwrap();
    }
    for (id, account, date) in [
        ("a3", "a", 3),
        ("a2", "a", 2),
        ("a1", "a", 2),
        ("b1", "b", 1),
    ] {
        let message = serde_json::from_value(json!({
            "id":id,"account_id":account,"remote_id":id,"message_id_header":null,
            "in_reply_to":null,"references_header":null,"thread_id":"shared",
            "subject":id,"snippet":"Body","from_address":"sender@example.test","from_name":"Sender",
            "to_list":[],"cc_list":[],"bcc_list":[],"body_text":"Body","body_html_raw":"",
            "has_attachments":false,"is_read":false,"is_starred":false,"is_draft":false,
            "date":date,"remote_version":null,"is_deleted":false,"deleted_at":null,"created_at":1,"updated_at":1
        })).unwrap();
        state
            .store
            .insert_message(&message, &[account.to_string()])
            .unwrap();
    }
    state
}

#[tokio::test]
async fn message_cursor_and_thread_account_scope_reach_the_shared_store() {
    let state = fixture();
    let (status, page) = command(
        &state,
        "list_messages",
        json!({
            "folder_id":"a","limit":2,"offset":0
        }),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page[0]["id"], "a3");
    assert_eq!(page[1]["id"], "a2");
    let (status, page) = command(
        &state,
        "list_messages",
        json!({
            "folder_id":"a","folder_ids":["a","a"],"limit":2,"offset":0,
            "before":{"date":2,"id":"a2"}
        }),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page.as_array().unwrap().len(), 1);
    assert_eq!(page[0]["id"], "a1");
    let (status, messages) = command(
        &state,
        "list_thread_messages",
        json!({
            "thread_id":"shared","account_id":"a"
        }),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{messages}");
    assert_eq!(messages.as_array().unwrap().len(), 3);
    assert!(messages
        .as_array()
        .unwrap()
        .iter()
        .all(|m| m["account_id"] == "a"));
    let (_, threads) = command(
        &state,
        "list_threads",
        json!({
            "folder_id":"a","folder_ids":["a","b"],"limit":10,"offset":0
        }),
        true,
    )
    .await;
    assert_eq!(threads.as_array().unwrap().len(), 2);
    assert!(threads
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["account_id"] == "b"));
}

#[tokio::test]
async fn failed_account_deletion_preserves_search_then_success_cleans_only_that_account() {
    let state = fixture();
    for account in ["a", "b"] {
        let messages = state
            .store
            .list_full_messages_by_account(account, 10, 0)
            .unwrap();
        for message in messages {
            let folders = state.store.get_message_folder_ids(&message.id).unwrap();
            state.search.index_message(&message, &folders).unwrap();
        }
    }
    state.search.commit().unwrap();
    state.store.with_write_async(|conn| {
        conn.execute_batch("CREATE TRIGGER fail_account_delete BEFORE DELETE ON accounts WHEN OLD.id='a' BEGIN SELECT RAISE(ABORT,'injected delete failure'); END;")?;
        Ok(())
    }).await.unwrap();
    let (status, _) = command(&state, "delete_account", json!({"account_id":"a"}), true).await;
    assert!(!status.is_success());
    assert!(state.store.get_account("a").unwrap().is_some());
    assert_eq!(state.search.doc_count(), 4);
    state
        .store
        .with_write_async(|conn| {
            conn.execute_batch("DROP TRIGGER fail_account_delete;")?;
            Ok(())
        })
        .await
        .unwrap();
    let (status, result) = command(&state, "delete_account", json!({"account_id":"a"}), true).await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert!(state.store.get_account("a").unwrap().is_none());
    assert!(state.store.get_account("b").unwrap().is_some());
    assert_eq!(state.search.doc_count(), 1);
    assert!(state
        .sync_manager
        .start_account("a".into(), Some(0))
        .await
        .is_err());
}

#[tokio::test]
async fn unread_queries_keep_cursor_scope_and_complete_thread_summaries() {
    let state = fixture();
    for id in ["a3", "b1"] {
        let (status, body) = command(
            &state,
            "update_message_flags",
            json!({"message_id":id,"is_read":true}),
            true,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let base = json!({"folder_id":"a","limit":10,"offset":0});
    let (_, default) = command(&state, "list_messages", base.clone(), true).await;
    assert_eq!(default.as_array().unwrap().len(), 3);
    for unread in [json!(false), Value::Null] {
        let mut args = base.clone();
        args["unread_only"] = unread;
        assert_eq!(
            command(&state, "list_messages", args, true).await.1,
            default
        );
    }
    let (status, first) = command(
        &state,
        "list_messages",
        json!({"folder_id":"a","folder_ids":["a","a","b"],"limit":1,"offset":0,"unread_only":true}),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first[0]["id"], "a2");
    let (_, next) = command(&state, "list_messages", json!({"folder_id":"a","limit":1,"offset":0,"before":{"date":2,"id":"a2"},"unread_only":true}), true).await;
    assert_eq!(next.as_array().unwrap().len(), 1);
    assert_eq!(next[0]["id"], "a1");
    let (_, offset) = command(
        &state,
        "list_messages",
        json!({"folder_id":"a","limit":1,"offset":1,"unread_only":true}),
        true,
    )
    .await;
    assert_eq!(next, offset);
    let (status, threads) = command(&state, "list_threads", json!({"folder_id":"a","folder_ids":["a","b","a"],"limit":10,"offset":0,"unread_only":true}), true).await;
    assert_eq!(status, StatusCode::OK, "{threads}");
    assert_eq!(threads.as_array().unwrap().len(), 1);
    assert_eq!(threads[0]["account_id"], "a");
    assert_eq!(threads[0]["message_count"], 3);
    assert_eq!(threads[0]["unread_count"], 2);
    assert_eq!(threads[0]["last_date"], 3);
    for name in ["list_messages", "list_threads"] {
        let mut args = base.clone();
        args["folder_id"] = json!("b");
        args["unread_only"] = json!(true);
        assert_eq!(command(&state, name, args, true).await.1, json!([]));
        let mut invalid = base.clone();
        invalid["unread_only"] = json!("true");
        assert_eq!(
            command(&state, name, invalid, true).await.0,
            StatusCode::BAD_REQUEST
        );
    }
}

#[tokio::test]
async fn sender_trust_controls_both_rendering_commands_and_rejects_missing_addresses() {
    let state = fixture();
    let mut message = state.store.get_message("a3").unwrap().unwrap();
    message.id = "privacy".into();
    message.remote_id = "privacy".into();
    message.body_html_raw = r#"<img src="https://remote.example.test/photo.png"><img src="https://tracker.example.test/open.gif" width="1" height="1">"#.into();
    state.store.insert_message(&message, &["a".into()]).unwrap();

    for email in ["", "  ", "sender-without-address"] {
        let (status, error) = command(
            &state,
            "trust_sender",
            json!({
                "account_id":"a", "email":email, "trust_type":"all"
            }),
            true,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            error["error"]["message"],
            "This message has no sender address to trust"
        );
    }
    assert!(state.store.list_trusted_senders("a").unwrap().is_empty());

    for level in [None, Some("images"), Some("all"), None] {
        let (name, args) = match level {
            Some(trust) => (
                "trust_sender",
                json!({"account_id":"a", "email":message.from_address, "trust_type":trust}),
            ),
            None => (
                "remove_trusted_sender",
                json!({"account_id":"a", "email":message.from_address}),
            ),
        };
        let (status, result) = command(&state, name, args, true).await;
        assert_eq!(status, StatusCode::OK, "{result}");
        for name in ["get_rendered_html", "get_message_with_html"] {
            let (status, result) = command(
                &state,
                name,
                json!({"message_id":"privacy", "privacy_mode":"Strict"}),
                true,
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{result}");
            let html = if name == "get_message_with_html" {
                &result[1]
            } else {
                &result
            };
            assert_eq!(html["images_blocked"], if level.is_none() { 1 } else { 0 });
            assert_eq!(
                html["trackers_blocked"].as_array().unwrap().len(),
                if level == Some("all") { 0 } else { 1 }
            );
            assert_eq!(
                html["html"]
                    .as_str()
                    .unwrap()
                    .contains("tracker.example.test"),
                level == Some("all")
            );
        }
    }
}
