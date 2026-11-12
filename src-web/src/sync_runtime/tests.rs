use super::*;
use crate::test_support::TestState;

#[tokio::test]
async fn range_change_waits_for_cancelled_worker_before_persisting_new_scope() {
    let state = TestState::new();
    state.add_account("imap", ProviderType::Imap);
    state.store.update_sync_state("imap", |sync| {
        sync.sync_range_days = Some(90);
        sync.last_sync_cursor = Some("keep-checkpoint".into());
        sync.imap = Some(json!({"host":"127.0.0.1", "port":9, "username":"test", "password":"test", "security":"plain"}));
    }).unwrap();

    struct OldWorker {
        store: Arc<Store>,
        finished: Arc<std::sync::atomic::AtomicBool>,
    }
    impl Drop for OldWorker {
        fn drop(&mut self) {
            // Simulate the old worker's final write. Without awaiting abort,
            // this could overwrite a freshly saved range.
            self.store
                .update_sync_state("imap", |sync| sync.sync_range_days = Some(90))
                .unwrap();
            self.finished.store(true, Ordering::SeqCst);
        }
    }
    let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let guard = OldWorker {
        store: state.store.clone(),
        finished: finished.clone(),
    };
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let _guard = guard;
        ready_tx.send(()).unwrap();
        std::future::pending::<()>().await;
    });
    ready_rx.await.unwrap();
    let (stop_tx, _) = watch::channel(false);
    let (trigger_tx, _) = mpsc::unbounded_channel();
    state.sync_manager.handles.lock().await.insert(
        "imap".into(),
        SyncHandle {
            stop_tx,
            trigger_tx,
            task,
        },
    );

    state
        .sync_manager
        .update_account_sync_range("imap".into(), Some(30), Some(0))
        .await
        .unwrap();
    assert!(finished.load(Ordering::SeqCst));
    let sync = state.store.get_sync_state("imap").unwrap().unwrap();
    assert_eq!(sync.sync_range_days, Some(30));
    assert_eq!(sync.last_sync_cursor.as_deref(), Some("keep-checkpoint"));
    assert_eq!(sync.sync_since.unwrap() % 86400, 0);
    state.sync_manager.stop_account("imap").await;
}

#[tokio::test]
async fn restored_manual_preference_does_not_start_background_workers() {
    let state = TestState::new();
    state.add_account("imap", ProviderType::Imap);
    persist_poll_interval(&state.crypto, &state.store, 0).unwrap();
    let restored = Arc::new(SyncManager::new(
        state.store.clone(),
        state.search.clone(),
        state.crypto.clone(),
        state.oauth_account_locks.clone(),
        state.attachments_dir.clone(),
        300,
        state.ws_broadcast.clone(),
    ));
    assert_eq!(restored.preferred_poll_interval_secs(), 0);
    let mut events = state.ws_broadcast.subscribe();
    restored.spawn();
    tokio::time::timeout(std::time::Duration::from_secs(2), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(restored.handles.lock().await.is_empty());
}
