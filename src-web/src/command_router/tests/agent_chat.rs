use super::*;
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

struct Model {
    endpoint: String,
    started: Arc<Notify>,
    release: Arc<Notify>,
    requests: Arc<Mutex<Vec<Value>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Model {
    async fn new(hold: bool) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (seen, gate, recorded) = (started.clone(), release.clone(), requests.clone());
        let app = Router::new().route("/v1/chat/completions", post(move |axum::Json(body): axum::Json<Value>| {
            let (seen, gate, recorded) = (seen.clone(), gate.clone(), recorded.clone());
            async move {
                recorded.lock().unwrap().push(body.clone());
                seen.notify_one();
                if hold { gate.notified().await; }
                if body["model"] == "fail" {
                    return (StatusCode::UNAUTHORIZED, axum::Json(json!({"error":"private fixture error"})));
                }
                (StatusCode::OK, axum::Json(json!({"choices":[{"message":{"role":"assistant","content":"fixture answer"}}]})))
            }
        }));
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            endpoint,
            started,
            release,
            requests,
            task,
        }
    }

    async fn configure(&self, state: &TestState, model: &str) {
        let (status, value) = command(
            state,
            "set_agent_model",
            json!({"endpoint":self.endpoint,"model":model,"api_key":"fixture-model-key"}),
            true,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
    }
}

impl Drop for Model {
    fn drop(&mut self) {
        self.release.notify_waiters();
        self.task.abort();
    }
}

async fn answer(state: &TestState, run: &str, expected: &str) -> Value {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let (_, rows) = command(state, "agent_chat_list", json!({}), true).await;
            if let Some(row) = rows
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["role"] == "assistant" && r["runId"] == run)
            {
                assert_eq!(row["status"], expected);
                return row.clone();
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_http_validates_before_saving_and_returns_encrypted_answers_and_business_errors() {
    let state = TestState::new();
    state.add_account("a", ProviderType::Pop3);
    state.add_account("b", ProviderType::Pop3);
    for text in ["", "question without a model"] {
        assert_eq!(
            command(&state, "agent_chat_send", json!({"text":text}), true)
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
    }
    let model = Model::new(false).await;
    model.configure(&state, "test").await;
    for account in ["a", "b"] {
        let message = serde_json::from_value(json!({
            "id":format!("context-{account}"),"account_id":account,"remote_id":"context",
            "thread_id":"context-thread","subject":"UNTRUSTED_CONTEXT_SUBJECT","snippet":"",
            "from_address":"sender@example.test","from_name":"Sender","to_list":[],"cc_list":[],"bcc_list":[],
            "body_text":"Private context body","body_html_raw":"","has_attachments":false,
            "is_read":false,"is_starred":false,"is_draft":false,"date":1,"is_deleted":false,"created_at":1,"updated_at":1
        })).unwrap();
        state.store.insert_message(&message, &[]).unwrap();
    }
    assert_eq!(
        command(
            &state,
            "agent_chat_send",
            json!({"text":"this mail", "account_ids":["a"], "context_message_id":"context-b"}),
            true
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        command(
            &state,
            "agent_chat_send",
            json!({"text":"question","account_ids":[]}),
            true
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert!(state.store.list_agent_chat(100).unwrap().is_empty());
    let mut events = state.ws_broadcast.subscribe();
    let (status, run) = command(
        &state,
        "agent_chat_send",
        json!({"text":"private fixture question","account_ids":["a"],"from_account_id":"b","context_message_id":"context-a"}),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let result = answer(&state, run.as_str().unwrap(), "done").await;
    assert_eq!(result["text"], "fixture answer");
    assert_eq!(result["used"], json!([]));
    let (_, rows) = command(&state, "agent_chat_list", json!({}), true).await;
    assert_eq!(rows[0]["scope"], json!(["a"]));
    assert_eq!(rows[0]["context"]["messageId"], "context-a");
    assert_eq!(rows[0]["context"]["accountId"], "a");
    let request = model.requests.lock().unwrap()[0].clone();
    assert!(request["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("message_id context-a"));
    assert!(!request["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("UNTRUSTED_CONTEXT_SUBJECT"));
    assert!(request["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("a@example.test"));
    assert!(!request["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("b@example.test"));
    for row in state.store.list_agent_chat(100).unwrap() {
        let text = if row.role == "user" {
            b"private fixture question".as_slice()
        } else {
            b"fixture answer".as_slice()
        };
        assert!(!row.payload.windows(text.len()).any(|part| part == text));
        assert!(state
            .crypto
            .decrypt_for("agent_chat.payload", &row.id, &row.payload)
            .is_ok());
    }
    let mut changed = false;
    let mut thinking = false;
    while let Ok(raw) = events.try_recv() {
        let event: Value = serde_json::from_str(&raw).unwrap();
        changed |= event == json!({"type":"agent:chat-changed","payload":null});
        thinking |= event["type"] == "agent:chat-progress"
            && event["payload"]["runId"] == run
            && event["payload"]["step"] == "thinking";
    }
    assert!(changed && thinking);
    model.configure(&state, "fail").await;
    let (_, run) = command(
        &state,
        "agent_chat_send",
        json!({"text":"error question","account_ids":["a"]}),
        true,
    )
    .await;
    let result = answer(&state, run.as_str().unwrap(), "error").await;
    assert!(result["error"].as_str().unwrap().contains("HTTP 401"));
    assert_eq!(
        command(&state, "list_accounts", json!({}), true).await.0,
        StatusCode::OK
    );
    assert_eq!(
        command(&state, "agent_chat_clear", json!({}), true).await.0,
        StatusCode::OK
    );
    assert!(state.store.list_agent_chat(100).unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chat_runs_belong_to_their_service_and_cancel_at_native_checkpoints() {
    let state = TestState::new();
    let other = TestState::new();
    state.add_account("a", ProviderType::Pop3);
    let model = Model::new(true).await;
    model.configure(&state, "test").await;
    let (_, run) = command(
        &state,
        "agent_chat_send",
        json!({"text":"held question"}),
        true,
    )
    .await;
    model.started.notified().await;
    assert_eq!(
        command(&state, "agent_chat_running", json!({}), true)
            .await
            .1,
        json!([run])
    );
    assert_eq!(
        command(&other, "agent_chat_running", json!({}), true)
            .await
            .1,
        json!([])
    );
    assert_eq!(
        command(&other, "agent_chat_cancel", json!({"run_id":run}), true)
            .await
            .1,
        false
    );
    assert_eq!(
        command(&state, "agent_chat_cancel", json!({"run_id":run}), true)
            .await
            .1,
        true
    );
    model.release.notify_one();
    answer(&state, run.as_str().unwrap(), "cancelled").await;
    state.runtime.tasks.close();
    state.runtime.tasks.wait().await;
    assert_eq!(
        command(&state, "agent_chat_running", json!({}), true)
            .await
            .1,
        json!([])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn service_shutdown_cancels_inflight_model_io_and_persists_a_terminal_answer() {
    let state = TestState::new();
    state.add_account("a", ProviderType::Pop3);
    let model = Model::new(true).await;
    model.configure(&state, "test").await;
    let (_, run) = command(
        &state,
        "agent_chat_send",
        json!({"text":"shutdown question"}),
        true,
    )
    .await;
    model.started.notified().await;
    state.runtime.shutdown.cancel();
    state.runtime.tasks.close();
    tokio::time::timeout(
        std::time::Duration::from_secs(3),
        state.runtime.tasks.wait(),
    )
    .await
    .unwrap();
    answer(&state, run.as_str().unwrap(), "cancelled").await;
    assert_eq!(
        command(&state, "agent_chat_running", json!({}), true)
            .await
            .1,
        json!([])
    );
    assert_eq!(state.store.list_agent_chat(100).unwrap().len(), 2);
}
