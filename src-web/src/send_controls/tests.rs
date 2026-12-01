use super::*;
use pebble_core::new_id;

fn fixture() -> (AppState, std::path::PathBuf) {
    let store = Store::open_in_memory().unwrap();
    store
        .insert_account(&pebble_core::Account {
            id: "a".into(),
            email: "from@example.com".into(),
            display_name: "From".into(),
            account_label: None,
            provider_display_name: None,
            color: None,
            provider: pebble_core::ProviderType::Imap,
            created_at: 0,
            updated_at: 0,
        })
        .unwrap();
    let root = std::env::temp_dir().join(format!("pebble-web-send-controls-{}", new_id()));
    std::fs::create_dir_all(&root).unwrap();
    let state = crate::test_support::state_with_store(store, [5; 32], root.clone(), root.clone());
    (state, root)
}
fn snapshot() -> SendSnapshot {
    SendSnapshot {
        source_drafts: vec![],
        account_id: "a".into(),
        to: vec!["to@example.com".into()],
        cc: vec![],
        bcc: vec!["hidden@example.com".into()],
        subject: "Private subject".into(),
        body_text: "Private body".into(),
        body_html: Some("<p>Private body</p>".into()),
        in_reply_to: Some("<parent@example.com>".into()),
        editor_mode: "markdown".into(),
        compose_mode: "reply-all".into(),
        raw_source: "**Private body**".into(),
        rich_text_html: "<p>Private body</p>".into(),
        quoted_reply_html: "<blockquote>quote</blockquote>".into(),
        attachments: vec![],
    }
}

#[tokio::test]
async fn source_ownership_survives_unmount_and_delivery_cleanup_is_durable() {
    let (mut state, root) = fixture();
    let db = root.join("ownership.sqlite");
    let persisted = Store::open(&db).unwrap();
    persisted
        .insert_account(&state.store.get_account("a").unwrap().unwrap())
        .unwrap();
    state.store = persisted.into();
    let message: pebble_core::Message = serde_json::from_value(serde_json::json!({
            "id":"source", "account_id":"a", "remote_id":"", "message_id_header":null,
            "in_reply_to":null, "references_header":null, "thread_id":null, "subject":"draft",
            "snippet":"", "from_address":"from@example.com", "from_name":"", "to_list":[],
            "cc_list":[], "bcc_list":[], "body_text":"draft", "body_html_raw":"", "has_attachments":false,
            "is_read":true, "is_starred":false, "is_draft":true, "date":1, "remote_version":null,
            "is_deleted":false, "deleted_at":null, "created_at":1, "updated_at":1
        })).unwrap();
    state.store.insert_message(&message, &[]).unwrap();
    let runtime = SendControlRuntime::default();
    let mut input = snapshot();
    input.source_drafts.push(SourceDraft {
        account_id: "a".into(),
        id: "source".into(),
        remote_id: Some("untrusted-input".into()),
    });
    let queued = queue_snapshot(
        &state,
        &runtime,
        input.clone(),
        new_id(),
        Some(200),
        None,
        100,
    )
    .unwrap();
    assert!(ensure_source_draft_available(&state, "a", "source").is_err());
    assert!(queue_snapshot(
        &state,
        &runtime,
        input.clone(),
        new_id(),
        Some(200),
        None,
        100
    )
    .is_err());
    // Cancellation releases the original; the restored backup cannot itself dispatch.
    assert!(state
        .store
        .restore_scheduled_send(&queued.id, 0, 110)
        .unwrap());
    assert!(ensure_source_draft_available(&state, "a", "source").is_ok());
    assert!(!state
        .store
        .reschedule_send(&queued.id, 1, 300, 110)
        .unwrap());
    let next = queue_snapshot(&state, &runtime, input, new_id(), Some(200), None, 110).unwrap();
    assert!(state.store.claim_scheduled_send(&next.id, 0, 200).unwrap());
    assert!(state
        .store
        .finish_scheduled_send(&next.id, 1, true, 201)
        .unwrap());
    // Simulate process death after acceptance, before Compose or cleanup runs.
    drop(state);
    let state = crate::test_support::state_with_store(
        Store::open(&db).unwrap(),
        [5; 32],
        root.clone(),
        root.clone(),
    );
    let delivered = state.store.get_scheduled_send(&next.id).unwrap().unwrap();
    assert!(ensure_source_draft_available(&state, "a", "source").is_err());
    // No mounted Compose or UI callback participates in delivery cleanup.
    let removed = Mutex::new(Vec::<String>::new());
    cleanup_delivered_sources(&state, &SendControlRuntime::default(), &delivered, |ids| {
        removed.lock().unwrap().extend(ids)
    })
    .await
    .unwrap();
    assert!(removed.lock().unwrap().iter().any(|id| id == "source"));
    assert!(state.store.get_message("source").unwrap().is_none());
    let receipt = Store::open(&db)
        .unwrap()
        .get_scheduled_send(&next.id)
        .unwrap()
        .unwrap();
    assert_eq!(
        unseal(&state.crypto, &receipt).unwrap().cleaned_sources,
        vec![("a".into(), "source".into())]
    );
    assert_eq!(state.store.recover_scheduled_sends(250).unwrap(), 0);
    cleanup_delivered_sources(&state, &SendControlRuntime::default(), &receipt, |_| {
        panic!("cleanup must not repeat after recovery")
    })
    .await
    .unwrap();
    assert_eq!(
        state
            .store
            .get_scheduled_send(&next.id)
            .unwrap()
            .unwrap()
            .state,
        "sent"
    );
    drop(state);
    std::fs::remove_dir_all(root).unwrap();
}
fn job(state: &AppState) -> ScheduledSend {
    ScheduledSend {
        id: "job".into(),
        account_id: "a".into(),
        kind: "undo".into(),
        due_at: 200,
        state: "pending".into(),
        payload: seal(state, "job", snapshot()).unwrap(),
        revision: 0,
    }
}

#[tokio::test]
async fn accepted_delivery_recovers_after_outcome_writes_fail_without_sending_again() {
    let (state, root) = fixture();
    let job = job(&state);
    state.store.insert_scheduled_send(&job, 100).unwrap();
    let runtime = SendControlRuntime::default();
    let calls = std::cell::Cell::new(0);
    let result = process_job(&state.store, &runtime, &job, 200, || async {
        calls.set(calls.get() + 1);
        state.store.with_write_async(|conn| {
            conn.execute_batch("CREATE TRIGGER fail_send_finish BEFORE UPDATE ON scheduled_sends WHEN NEW.state='sent' BEGIN SELECT RAISE(ABORT,'injected finish failure'); END;")?;
            Ok(())
        }).await.unwrap();
        Ok(SendDispatchOutcome::Accepted)
    }).await;
    assert!(result.is_err());
    assert_eq!(calls.get(), 1);
    assert_eq!(
        state
            .store
            .get_scheduled_send(&job.id)
            .unwrap()
            .unwrap()
            .state,
        "dispatching"
    );
    state
        .store
        .with_write_async(|conn| {
            conn.execute_batch("DROP TRIGGER fail_send_finish;")?;
            Ok(())
        })
        .await
        .unwrap();
    assert!(recover_stuck_dispatches(&state.store, &runtime, 201));
    assert_eq!(
        state
            .store
            .get_scheduled_send(&job.id)
            .unwrap()
            .unwrap()
            .state,
        "sent"
    );
    assert!(!process_job(&state.store, &runtime, &job, 202, || async {
        calls.set(calls.get() + 1);
        Ok(SendDispatchOutcome::Accepted)
    })
    .await
    .unwrap());
    assert_eq!(calls.get(), 1);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn encrypted_full_snapshot_and_attachment_survive_database_close_and_restart() {
    let (state, root) = fixture();
    let path = root.join("persistent.sqlite");
    let source =
        stage_compose_attachment_bytes(&root, "source.txt", b"persistent attachment").unwrap();
    let mut expected = snapshot();
    expected.attachments.push(SnapshotAttachment {
        name: "../source.txt".into(),
        path: source.to_string_lossy().into(),
        size: 21,
    });
    let mut queued = job(&state);
    queued.payload = seal(&state, &queued.id, expected.clone()).unwrap();
    {
        let store = Store::open(&path).unwrap();
        store
            .insert_account(&state.store.get_account("a").unwrap().unwrap())
            .unwrap();
        store.insert_scheduled_send(&queued, 100).unwrap();
    }
    std::fs::remove_file(source).unwrap();
    drop(state);
    let restarted = crate::test_support::state_with_store(
        Store::open(&path).unwrap(),
        [5; 32],
        root.clone(),
        root.clone(),
    );
    assert_eq!(restarted.store.recover_scheduled_sends(300).unwrap(), 1);
    let mut saved = restarted
        .store
        .get_scheduled_send(&queued.id)
        .unwrap()
        .unwrap();
    assert_eq!(saved.state, "review");
    assert_eq!(saved.due_at, 200);
    let mut restored = stage_snapshot(
        &restarted.attachments_dir,
        unseal(&restarted.crypto, &saved).unwrap(),
    )
    .unwrap();
    assert_eq!(
        std::fs::read(&restored.attachments[0].path).unwrap(),
        b"persistent attachment"
    );
    assert!(Path::new(&restored.attachments[0].path)
        .starts_with(root.canonicalize().unwrap().join("compose_staging")));
    restored.attachments.clear();
    expected.attachments.clear();
    assert!(restored == expected);
    saved.id = "other".into();
    assert!(unseal(&restarted.crypto, &saved).is_err());
    drop(restarted);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn only_one_worker_can_dispatch_and_no_write_transaction_spans_transport() {
    let (state, root) = fixture();
    let runtime = SendControlRuntime::default();
    let job = job(&state);
    state.store.insert_scheduled_send(&job, 100).unwrap();
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let dispatch = || async {
        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        assert!(!state.store.restore_scheduled_send(&job.id, 1, 200).unwrap());
        // Storage remains writable while the remote send is in flight.
        state
            .store
            .set_secure_user_data("concurrent-test", b"write")
            .unwrap();
        tokio::task::yield_now().await;
        Ok(SendDispatchOutcome::Accepted)
    };
    let (first, second) = tokio::join!(
        process_job(&state.store, &runtime, &job, 200, &dispatch),
        process_job(&state.store, &runtime, &job, 200, &dispatch),
    );
    assert_eq!(
        usize::from(first.unwrap()) + usize::from(second.unwrap()),
        1
    );
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn cancelled_and_future_jobs_never_invoke_transport() {
    let (state, root) = fixture();
    let runtime = SendControlRuntime::default();
    let job = job(&state);
    state.store.insert_scheduled_send(&job, 100).unwrap();
    assert!(!process_job(&state.store, &runtime, &job, 199, || async {
        panic!("provider called early")
    })
    .await
    .unwrap());
    assert!(state.store.restore_scheduled_send(&job.id, 0, 199).unwrap());
    assert!(!process_job(&state.store, &runtime, &job, 200, || async {
        panic!("provider called after Undo")
    })
    .await
    .unwrap());
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn accepted_ambiguous_and_definite_failures_are_never_automatically_retried() {
    for outcome in [
        Ok(SendDispatchOutcome::Accepted),
        Ok(SendDispatchOutcome::Review),
        Err(PebbleError::Network("test ambiguity".into())),
        Err(PebbleError::Auth("test rejection".into())),
    ] {
        let (state, root) = fixture();
        let runtime = SendControlRuntime::default();
        let job = job(&state);
        let accepted = matches!(outcome, Ok(SendDispatchOutcome::Accepted));
        state.store.insert_scheduled_send(&job, 100).unwrap();
        assert!(
            process_job(&state.store, &runtime, &job, 200, || async { outcome })
                .await
                .unwrap()
        );
        assert_eq!(
            state
                .store
                .get_scheduled_send(&job.id)
                .unwrap()
                .unwrap()
                .state,
            if accepted { "sent" } else { "review" }
        );
        assert!(!process_job(&state.store, &runtime, &job, 300, || async {
            panic!("duplicate provider call")
        })
        .await
        .unwrap());
        state.store.recover_scheduled_sends(400).unwrap();
        assert!(!process_job(&state.store, &runtime, &job, 400, || async {
            panic!("duplicate after restart")
        })
        .await
        .unwrap());
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn stuck_dispatch_moves_to_review_unless_in_flight_or_outcome_known() {
    let (state, root) = fixture();
    let runtime = SendControlRuntime::default();
    let with_id = |id: &str| ScheduledSend {
        id: id.into(),
        ..job(&state)
    };
    let stuck = with_id("stuck");
    let running = with_id("running");
    let accepted = with_id("accepted");
    for job in [&stuck, &running, &accepted] {
        state.store.insert_scheduled_send(job, 100).unwrap();
        assert!(state
            .store
            .claim_scheduled_send(&job.id, job.revision, 200)
            .unwrap());
    }
    lock(&runtime.in_flight).insert(running.id.clone());
    // Transport accepted this one but the outcome write failed earlier.
    lock(&runtime.unpersisted).insert(accepted.id.clone(), (accepted.revision + 1, true));

    // Too recent to be considered stuck.
    assert!(recover_stuck_dispatches(&state.store, &runtime, 201));
    let get = |id: &str| state.store.get_scheduled_send(id).unwrap().unwrap().state;
    assert_eq!(get(&accepted.id), "sent");
    assert_eq!(get(&stuck.id), "dispatching");

    assert!(recover_stuck_dispatches(
        &state.store,
        &runtime,
        200 + STUCK_DISPATCH_SECS
    ));
    assert_eq!(get(&stuck.id), "review");
    assert_eq!(get(&running.id), "dispatching");
    assert!(lock(&runtime.unpersisted).is_empty());
    std::fs::remove_dir_all(root).unwrap();
}
