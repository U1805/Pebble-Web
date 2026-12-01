use super::*;
use pebble_notify::Mode;

fn candidate(tier: Tier) -> ModelCandidate {
    let message = Message {
        id: "m1".into(),
        account_id: "a1".into(),
        remote_id: "r1".into(),
        message_id_header: None,
        in_reply_to: None,
        references_header: None,
        thread_id: None,
        subject: "Q".into(),
        snippet: String::new(),
        from_address: "x@y.example".into(),
        from_name: "X".into(),
        to_list: vec![],
        cc_list: vec![],
        bcc_list: vec![],
        body_text: "Your code is 123456.\n\n> old quoted text".into(),
        body_html_raw: String::new(),
        has_attachments: false,
        is_read: false,
        is_starred: false,
        is_draft: false,
        date: 0,
        remote_version: None,
        is_deleted: false,
        deleted_at: None,
        created_at: 0,
        updated_at: 0,
    };
    let prefs = NotifyPrefsRecord {
        mode: Mode::Smart,
        model_assist: true,
        model_send_body: true,
        ..Default::default()
    };
    ModelCandidate {
        triaged: Triaged {
            account_id: "a1".into(),
            message_id: "m1".into(),
            message_key: "k1".into(),
            decision: Decision {
                tier,
                reason: Reason::Direct,
                base_tier: tier,
                model_candidate: true,
            },
        },
        prefs,
        message,
        to_me: true,
        known_contact: false,
        times_user_wrote: 2,
        automated: false,
        notify: NotifyItem {
            account_id: "a1".into(),
            message_id: "m1".into(),
            message_key: "k1".into(),
            body: "X: Q".into(),
            date: 0,
        },
        has_deadline: false,
    }
}

fn pending(state: &crate::test_support::TestState, index: usize, tier: Tier) -> ModelCandidate {
    let mut candidate = candidate(tier);
    let id = format!("mail-{index}");
    candidate.message.id = id.clone();
    candidate.message.remote_id = id.clone();
    candidate.message.date = now_timestamp();
    candidate.triaged.message_id = id.clone();
    candidate.triaged.message_key = id.clone();
    state.store.insert_message(&candidate.message, &[]).unwrap();
    state
        .store
        .insert_notification_log(&pebble_store::notify::NewNotificationLog {
            account_id: "a1",
            message_key: &id,
            message_id: &id,
            tier: tier_code(tier),
            reason: "model_pending",
            why: None,
            created_at: now_timestamp(),
        })
        .unwrap();
    candidate
}

struct Model {
    address: String,
    calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    started: std::sync::Arc<tokio::sync::Notify>,
    release: std::sync::Arc<tokio::sync::Notify>,
    task: tokio::task::JoinHandle<()>,
}

impl Model {
    async fn new(hold: bool) -> Self {
        use axum::{routing::post, Json, Router};
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let (count, seen, gate) = (calls.clone(), started.clone(), release.clone());
        let app = Router::new().route("/v1/chat/completions", post(move || {
            let (count, seen, gate) = (count.clone(), seen.clone(), gate.clone());
            async move {
                count.fetch_add(1, Ordering::SeqCst);seen.notify_one();
                if hold { gate.notified().await; }
                Json(serde_json::json!({"choices":[{"message":{"role":"assistant","content":"{\"results\":[]}"}}]}))
            }
        }));
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            address,
            calls,
            started,
            release,
            task,
        }
    }

    async fn configure(&self, state: &crate::test_support::TestState) {
        crate::commands::agent_model::dispatch(
            state.state.clone(),
            "set_agent_model",
            serde_json::json!({"endpoint":self.address,"model":"test"}),
        )
        .await
        .unwrap();
    }
}

impl Drop for Model {
    fn drop(&mut self) {
        self.release.notify_waiters();
        self.task.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quota_and_oversized_batches_settle_without_sending_model_requests() {
    let model = Model::new(false).await;
    for quota in [true, false] {
        let state = crate::test_support::TestState::new();
        state.add_account("a1", pebble_core::ProviderType::Imap);
        model.configure(&state).await;
        if quota {
            state
                .store
                .add_model_usage(local_midnight_ts(), DAILY_LIMIT)
                .unwrap();
        }
        let count = if quota { 1 } else { MAX_BATCH + 1 };
        let candidates = (0..count)
            .map(|i| pending(&state, i, Tier::Digest))
            .collect();
        refine(state.state.clone(), candidates).await;
        assert_eq!(model.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(state
            .store
            .list_notification_log(1000)
            .unwrap()
            .iter()
            .filter(|row| row.account_id == "a1")
            .all(|row| row.reason == "model_fallback" && row.tier == "digest"));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tracked_refinement_settles_pending_rules_when_service_stops() {
    let state = crate::test_support::TestState::new();
    state.add_account("a1", pebble_core::ProviderType::Imap);
    let model = Model::new(true).await;
    model.configure(&state).await;
    state
        .runtime
        .tasks
        .spawn(crate::model_triage::run(state.state.clone()));
    state
        .model_triage
        .sender()
        .send(vec![pending(&state, 0, Tier::Interrupt)])
        .unwrap();
    model.started.notified().await;
    state.runtime.shutdown.cancel();
    state.runtime.tasks.close();
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        state.runtime.tasks.wait(),
    )
    .await
    .unwrap();
    let rows = state.store.list_notification_log(10).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (
            rows[0].tier.as_str(),
            rows[0].reason.as_str(),
            rows[0].delivered
        ),
        ("interrupt", "model_fallback", false)
    );
}
