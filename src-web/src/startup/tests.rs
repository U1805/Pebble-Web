use super::*;
use crate::test_support::TestState;
use axum::{body::to_bytes, http::Request};
use serde_json::Value;

async fn request(app: &Router, path: &str, token: Option<&str>) -> (StatusCode, Value) {
    let mut request = Request::builder().uri(path);
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let response = app
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn boot_progress_precedes_authenticated_mail_routes_and_ready_health() {
    let fixture = TestState::new();
    std::fs::create_dir_all(&fixture.config.static_dir).unwrap();
    std::fs::write(fixture.config.static_dir.join("index.html"), "boot-assets").unwrap();
    let config = fixture.config.clone();
    let token = auth::create_token(&config.jwt_secret, 1).unwrap();
    let (begin, begun) = tokio::sync::oneshot::channel();
    let (progressed, progress) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    let state = fixture.state.clone();
    let (app, _, workers) = start_with(config, move |status, _| async move {
        begun.await.unwrap();
        status.set(StartupStage::Migrating { done: 1, total: 3 });
        progressed.send(()).unwrap();
        released.await.unwrap();
        Ok(state)
    });
    assert_eq!(
        request(&app, "/api/v1/startup", None).await.1,
        json!({"stage":"starting"})
    );
    let response = app
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        to_bytes(response.into_body(), 1024).await.unwrap(),
        "boot-assets"
    );
    begin.send(()).unwrap();
    progress.await.unwrap();
    assert_eq!(
        request(&app, "/api/v1/startup", None).await.1,
        json!({"stage":"migrating","done":1,"total":3})
    );
    assert_eq!(
        request(&app, "/api/v1/health", None).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        request(&app, "/api/v1/command/list_accounts", None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        request(&app, "/api/v1/command/list_accounts", Some(&token))
            .await
            .0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    release.send(()).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if request(&app, "/api/v1/startup", None).await.1 == json!({"stage":"ready"}) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        request(&app, "/api/v1/health", None).await.0,
        StatusCode::OK
    );
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/command/list_accounts")
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    drop(app);
    workers.shutdown().await;
}

#[tokio::test]
async fn failed_initialization_keeps_safe_status_and_unready_health_inspectable() {
    let fixture = TestState::new();
    let (app, _, workers) = start_with(fixture.config.clone(), |_, _| async {
        Err("private /home/operator/mail/pebble.db detail".into())
    });
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if request(&app, "/api/v1/startup", None).await.1["stage"] == "failed" {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let (_, stage) = request(&app, "/api/v1/startup", None).await;
    assert_eq!(stage, json!({"stage":"failed","message":STARTUP_FAILED}));
    assert_eq!(
        request(&app, "/api/v1/health", None).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    workers.shutdown().await;
}

#[tokio::test]
async fn shutdown_during_initialization_waits_and_preserves_unclaimed_sends() {
    let fixture = TestState::new();
    fixture.add_account("sender", pebble_core::ProviderType::Pop3);
    let now = pebble_core::now_timestamp();
    fixture
        .store
        .insert_scheduled_send(
            &pebble_store::scheduled_sends::ScheduledSend {
                id: "due".into(),
                account_id: "sender".into(),
                kind: "scheduled".into(),
                due_at: now - 1,
                state: "pending".into(),
                payload: vec![],
                revision: 0,
            },
            now - 2,
        )
        .unwrap();
    let store = fixture.store.clone();
    let weak = Arc::downgrade(&fixture.state);
    let state = fixture.state.clone();
    let (entered, entrance) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    let (app, _, workers) = start_with(fixture.config.clone(), move |_, _| async move {
        entered.send(()).unwrap();
        released.await.unwrap();
        Ok(state)
    });
    entrance.await.unwrap();
    let cancellation = workers.shutdown_token();
    let stopping = tokio::spawn(workers.shutdown());
    cancellation.cancelled().await;
    release.send(()).unwrap();
    stopping.await.unwrap();
    drop(app);
    drop(fixture);
    assert_eq!(
        store.get_scheduled_send("due").unwrap().unwrap().state,
        "pending"
    );
    assert!(weak.upgrade().is_none());
}
