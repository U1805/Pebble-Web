use super::*;

async fn seeded_batch() -> (TestState, Vec<String>) {
    let state = TestState::new();
    state.add_account("local", ProviderType::Pop3);
    let ids: Vec<String> = (0..501).map(|i| format!("item-{i}")).collect();
    let inserted = ids.clone();
    state
        .store
        .with_write_async(move |conn| {
            let tx = conn.unchecked_transaction()?;
            for id in inserted {
                tx.execute(
                    "INSERT INTO messages (id, account_id, remote_id, date, created_at, updated_at)
                     VALUES (?1, 'local', ?1, 0, 0, 0)",
                    [id],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
        .unwrap();
    (state, ids)
}

#[tokio::test]
async fn soft_delete_command_rolls_back_later_chunk_failure_then_retries_the_whole_batch() {
    let (state, ids) = seeded_batch().await;
    state
        .store
        .with_write_async(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER fail_later_chunk BEFORE UPDATE ON messages
                 WHEN NEW.id = 'item-500'
                 BEGIN SELECT RAISE(ABORT, 'forced delete failure'); END;",
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let (status, error) = command(&state, "batch_delete", json!({"message_ids":ids}), true).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{error}");
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .contains("forced delete failure"));
    assert!(state
        .store
        .get_messages_batch(&ids)
        .unwrap()
        .iter()
        .all(|m| { !m.is_deleted && m.deleted_at.is_none() && m.updated_at == 0 }));
    assert_eq!(
        state
            .store
            .pending_mail_ops_summary(None)
            .unwrap()
            .total_active_count,
        0
    );

    state
        .store
        .with_write_async(|conn| {
            conn.execute_batch("DROP TRIGGER fail_later_chunk")?;
            Ok(())
        })
        .await
        .unwrap();
    let (status, count) = command(&state, "batch_delete", json!({"message_ids":ids}), true).await;
    assert_eq!(status, StatusCode::OK, "{count}");
    assert_eq!(count, 501);
    let messages = state.store.get_messages_batch(&ids).unwrap();
    assert_eq!(messages.len(), 501);
    assert!(messages
        .iter()
        .all(|m| m.is_deleted && m.deleted_at == messages[0].deleted_at));
    assert!(messages[0].deleted_at.is_some());
}

#[tokio::test]
async fn mixed_batch_preserves_trash_visibility_and_permanent_delete_semantics() {
    let (state, mut ids) = seeded_batch().await;
    state.add_account("trash-account", ProviderType::Pop3);
    state
        .store
        .with_write_async(|conn| {
            conn.execute_batch(
                "INSERT INTO folders (id, account_id, remote_id, name, folder_type, role)
                 VALUES ('inbox', 'trash-account', 'INBOX', 'Inbox', 'folder', 'inbox'),
                        ('trash', 'trash-account', 'Trash', 'Trash', 'folder', 'trash');
                 INSERT INTO messages (id, account_id, remote_id, date, created_at, updated_at)
                 VALUES ('move-to-trash', 'trash-account', 'move', 0, 0, 0),
                        ('remove-from-trash', 'trash-account', 'remove', 0, 0, 0);
                 INSERT INTO message_folders (message_id, folder_id)
                 VALUES ('move-to-trash', 'inbox'), ('remove-from-trash', 'trash');",
            )?;
            Ok(())
        })
        .await
        .unwrap();
    ids.extend(["move-to-trash".into(), "remove-from-trash".into()]);
    let (status, count) = command(&state, "batch_delete", json!({"message_ids":ids}), true).await;
    assert_eq!(status, StatusCode::OK, "{count}");
    assert_eq!(count, 503);
    assert!(
        !state
            .store
            .get_message("move-to-trash")
            .unwrap()
            .unwrap()
            .is_deleted
    );
    assert_eq!(
        state.store.get_message_folder_ids("move-to-trash").unwrap(),
        ["trash"]
    );
    assert!(state
        .store
        .get_message("remove-from-trash")
        .unwrap()
        .is_none());
    assert!(
        state
            .store
            .get_message("item-500")
            .unwrap()
            .unwrap()
            .is_deleted
    );
}
