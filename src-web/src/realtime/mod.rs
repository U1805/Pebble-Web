#[path = "../../../src-tauri/src/realtime/mod.rs"]
mod shared;
pub use shared::{RealtimeMode, RealtimeStatusPayload, SyncTrigger};

use axum::{
    extract::{
        ws::{CloseFrame, Message, Utf8Bytes, WebSocket, WebSocketUpgrade},
        State,
    },
    response::Response,
};
use tokio::sync::broadcast;

use crate::auth;
use crate::state::AppStateRef;

/// The first WebSocket message authenticates with a JWT. Subsequent frames
/// carry the shared event names and payloads; authentication failures close with 4001.
pub async fn ws_handler(ws: WebSocketUpgrade, State(state): State<AppStateRef>) -> Response {
    let jwt_secret = state.config.jwt_secret.clone();
    let rx = state.ws_broadcast.subscribe();
    let shutdown = state.runtime.shutdown.clone();
    let pages = state.notification_pages.clone();
    ws.on_upgrade(move |socket| handle_socket(socket, rx, jwt_secret, shutdown, pages))
}

async fn handle_socket(
    mut socket: WebSocket,
    mut rx: broadcast::Receiver<String>,
    jwt_secret: String,
    shutdown: tokio_util::sync::CancellationToken,
    pages: crate::browser_notifications::NotificationPages,
) {
    let authenticated = tokio::select! {
        biased;
        _ = shutdown.cancelled() => return,
        result = tokio::time::timeout(std::time::Duration::from_secs(10), socket.recv()) => {
            match result {
                Ok(Some(Ok(Message::Text(token)))) => auth::validate_token(token.as_str(), &jwt_secret).is_ok(),
                _ => false,
            }
        }
    };

    if !authenticated {
        let _ = socket
            .send(Message::Text(Utf8Bytes::from(
                r#"{"type":"error","message":"unauthorized"}"#.to_string(),
            )))
            .await;
        let _ = socket
            .send(Message::Close(Some(CloseFrame {
                code: 4001,
                reason: Utf8Bytes::from("unauthorized"),
            })))
            .await;
        return;
    }

    let page = pages.register();
    let _ = socket
        .send(Message::Text(Utf8Bytes::from(
            r#"{"type":"authenticated"}"#.to_string(),
        )))
        .await;

    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => {
                let _ = socket.send(Message::Close(Some(CloseFrame {
                    code: 1001,
                    reason: Utf8Bytes::from("service shutdown"),
                }))).await;
                break;
            }
            msg = rx.recv() => {
                match msg {
                    Ok(text) => {
                        if socket.send(Message::Text(Utf8Bytes::from(text))).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(Message::Text(text))) => {
                        if let Ok(frame) = serde_json::from_str::<serde_json::Value>(&text) {
                            if frame["type"] == "web:notification-state" {
                                if let Ok(state) = serde_json::from_value(frame["payload"].clone()) {
                                    page.update(state);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}
