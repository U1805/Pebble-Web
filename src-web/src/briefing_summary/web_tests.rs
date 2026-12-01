use super::*;
use crate::test_support::TestState;
use axum::{routing::post, Json, Router};
use std::sync::Arc;
use tokio::sync::Notify;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_owns_summary_persistence_and_cancels_waiting_model_io() {
    for stopping in [false, true] {
        let state = TestState::new();
        state.add_account("work", pebble_core::ProviderType::Imap);
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (seen, gate) = (started.clone(), release.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move || {
                let (seen, gate) = (seen.clone(), gate.clone());
                async move {
                    seen.notify_one();
                    gate.notified().await;
                    Json(serde_json::json!({"choices":[{"message":{"role":"assistant","content":"**Summary.**"}}]}))
                }
            }),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        crate::commands::agent_model::dispatch(
            state.state.clone(),
            "set_agent_model",
            serde_json::json!({"endpoint":endpoint,"model":"fixture"}),
        )
        .await
        .unwrap();
        let event = state.store.insert_agent_event(&pebble_store::agent::NewAgentEvent {
            kind: "briefing".into(),
            dedupe_key: "briefing-fixture".into(),
            payload: serde_json::json!({"important":[{"accountId":"work","from":"Sender","subject":"Review"}]}),
            ..Default::default()
        }, 1).unwrap().unwrap();
        let mut events = state.ws_broadcast.subscribe();
        state
            .runtime
            .tasks
            .spawn(summarize(state.state.clone(), event.id.clone()));
        tokio::time::timeout(Duration::from_secs(3), started.notified())
            .await
            .unwrap();
        if stopping {
            state.runtime.shutdown.cancel();
        } else {
            release.notify_one();
        }
        state.runtime.tasks.close();
        tokio::time::timeout(Duration::from_secs(3), state.runtime.tasks.wait())
            .await
            .unwrap();
        let saved = state.store.get_agent_event(&event.id).unwrap().unwrap();
        if stopping {
            assert!(saved.payload.get("summary").is_none());
            assert!(events.try_recv().is_err());
        } else {
            assert_eq!(saved.payload["summary"], "Summary.");
            let changed: Value = serde_json::from_str(&events.try_recv().unwrap()).unwrap();
            assert_eq!(
                changed,
                serde_json::json!({"type":"agent:events-changed","payload":null})
            );
        }
        release.notify_waiters();
        server.abort();
        let _ = server.await;
    }
}
