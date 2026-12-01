use super::*;
use pebble_mcp::protocol::{BridgeRequest, BridgeResponse, ErrorCode, TOOL_SEARCH};
use tokio::{
    net::UnixStream,
    time::{timeout, Duration},
};

async fn exchange(endpoint: String, request: BridgeRequest) -> BridgeResponse {
    pebble_mcp::transport::exchange(
        UnixStream::connect(endpoint).await.unwrap(),
        &request,
        Duration::from_secs(5),
    )
    .await
    .unwrap()
}
async fn pending(state: &TestState) -> Value {
    for _ in 0..100 {
        let pairs = command(state, "mcp_pending_pairs", json!({}), true).await.1;
        if !pairs.as_array().unwrap().is_empty() {
            return pairs;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("Pair request did not reach authenticated settings");
}
async fn enable(state: &TestState) -> String {
    std::fs::create_dir_all(&state.config.data_dir).unwrap();
    assert_eq!(
        command(state, "mcp_set_enabled", json!({"enabled":true}), true)
            .await
            .0,
        StatusCode::OK
    );
    let status = command(state, "mcp_get_status", json!({}), true).await.1;
    assert_eq!(status["running"], true);
    status["endpoint"].as_str().unwrap().to_string()
}
async fn stop(state: &TestState) {
    state.runtime.shutdown.cancel();
    state.runtime.tasks.close();
    timeout(Duration::from_secs(3), state.runtime.tasks.wait())
        .await
        .unwrap();
}
fn call(token: &str, args: Value) -> BridgeRequest {
    BridgeRequest::Call {
        token: token.to_string(),
        tool: TOOL_SEARCH.into(),
        args,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn authenticated_pairing_grants_revocation_and_account_removal_apply_to_real_socket_calls() {
    let state = TestState::new();
    state.add_account("work", ProviderType::Imap);
    state.add_account("other", ProviderType::Pop3);
    state.add_account("gmail", ProviderType::Gmail);
    std::fs::create_dir_all(&state.config.data_dir).unwrap();
    let status = command(&state, "mcp_get_status", json!({}), true).await.1;
    assert_eq!(status["enabled"], false);
    assert_eq!(status["running"], false);
    assert!(status["args"]
        .as_array()
        .unwrap()
        .contains(&json!("--data-dir")));
    let endpoint = enable(&state).await;
    let pair = tokio::spawn(exchange(
        endpoint.clone(),
        BridgeRequest::Pair {
            client: "HTTP transport fixture".into(),
        },
    ));
    let pairs = pending(&state).await;
    let id = pairs[0]["id"].as_str().unwrap();
    assert_eq!(
        command(
            &state,
            "mcp_respond_pair",
            json!({"id":id,"approve":true,"grants":{"gmail":"drafts","missing":"body"}}),
            true
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        command(
            &state,
            "mcp_respond_pair",
            json!({"id":id,"approve":true,"grants":{"work":"metadata","gmail":"drafts"}}),
            true
        )
        .await
        .0,
        StatusCode::OK
    );
    let response = pair.await.unwrap();
    let token = response.token.unwrap();
    assert!(token.starts_with("pmcp_"));
    let clients = command(&state, "mcp_list_clients", json!({}), true).await.1;
    let client = clients[0]["id"].as_str().unwrap();
    assert_eq!(clients[0]["grants"], json!({"work":"metadata"}));
    assert!(!clients.to_string().contains(&token));
    assert!(clients[0].get("tokenHash").is_none());
    let good = exchange(
        endpoint.clone(),
        call(&token, json!({"query":"PRIVATE_SEARCH_CONTENT"})),
    )
    .await;
    assert!(good.ok);
    assert!(good.result.unwrap()["coverage"]["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .all(|a| a["account"] == "work@example.test"));
    let jwt = auth::create_token(&state.config.jwt_secret, 1).unwrap();
    assert_eq!(
        exchange(endpoint.clone(), call(&jwt, json!({}))).await.code,
        Some(ErrorCode::Unauthorized)
    );
    assert_eq!(
        command(&state, "mcp_list_clients", json!({}), true).await.0,
        StatusCode::OK
    );
    assert_eq!(command(&state,"mcp_set_grants",json!({"client_id":client,"grants":{"work":"metadata","other":"body","gmail":"drafts"}}),true).await.0,StatusCode::OK);
    assert_eq!(
        command(
            &state,
            "delete_account",
            json!({"account_id":"other"}),
            true
        )
        .await
        .0,
        StatusCode::OK
    );
    let clients = command(&state, "mcp_list_clients", json!({}), true).await.1;
    assert_eq!(clients[0]["grants"], json!({"work":"metadata"}));
    assert_eq!(
        exchange(
            endpoint.clone(),
            call(&token, json!({"account":"other@example.test"}))
        )
        .await
        .code,
        Some(ErrorCode::Forbidden)
    );
    let audit = command(
        &state,
        "mcp_list_audit",
        json!({"client_id":client,"limit":5000}),
        true,
    )
    .await
    .1;
    assert!(!audit.to_string().contains("PRIVATE_SEARCH_CONTENT"));
    assert!(!audit.to_string().contains(&token));
    assert!(!audit.as_array().unwrap().is_empty());
    assert_eq!(
        command(&state, "mcp_revoke", json!({"client_id":client}), true)
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(
        exchange(endpoint, call(&token, json!({}))).await.code,
        Some(ErrorCode::Unauthorized)
    );
    stop(&state).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_instances_isolate_pairing_and_shutdown_joins_pending_and_idle_connections() {
    let first = TestState::new();
    let second = TestState::new();
    let a = enable(&first).await;
    let b = enable(&second).await;
    assert_ne!(a, b);
    let pair = tokio::spawn(exchange(
        a.clone(),
        BridgeRequest::Pair {
            client: "Waiting".into(),
        },
    ));
    pending(&first).await;
    assert_eq!(
        command(&second, "mcp_pending_pairs", json!({}), true)
            .await
            .1,
        json!([])
    );
    let idle = UnixStream::connect(&a).await.unwrap();
    assert_eq!(
        command(&first, "mcp_set_enabled", json!({"enabled":false}), true)
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(pair.await.unwrap().code, Some(ErrorCode::Disabled));
    assert!(crate::mcp::server::is_running(&second.mcp));
    let a = enable(&first).await;
    let pair = tokio::spawn(exchange(
        a.clone(),
        BridgeRequest::Pair {
            client: "Stopping".into(),
        },
    ));
    pending(&first).await;
    stop(&first).await;
    assert_eq!(pair.await.unwrap().code, Some(ErrorCode::Disabled));
    assert!(!std::path::Path::new(&a).exists());
    drop(idle);
    assert_eq!(
        command(&second, "mcp_get_status", json!({}), true).await.1["running"],
        true
    );
    stop(&second).await;
    assert!(!std::path::Path::new(&b).exists());
}
