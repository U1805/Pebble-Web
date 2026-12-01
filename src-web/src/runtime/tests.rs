use super::*;
use crate::test_support::TestState;
use pebble_core::ProviderType;

#[tokio::test]
async fn shutdown_waits_for_workers_and_releases_the_service_state() {
    let fixture = TestState::new();
    fixture.add_account("manual", ProviderType::Pop3);
    let state = fixture.state.clone();
    let weak = std::sync::Arc::downgrade(&state);
    let mut events = state.ws_broadcast.subscribe();
    let workers = BackgroundTasks::start(state);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Ok(event) = events.recv().await {
            if event.contains("mail:realtime-status") {
                return;
            }
        }
        panic!("startup did not announce the manual account");
    })
    .await
    .unwrap();
    drop(fixture);
    tokio::time::timeout(std::time::Duration::from_secs(5), workers.shutdown())
        .await
        .unwrap();
    assert!(weak.upgrade().is_none());
}
