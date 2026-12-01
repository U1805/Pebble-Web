use axum::{
    extract::rejection::JsonRejection,
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use pebble_core::PebbleError;
use serde_json::json;

/// HTTP 状态与结构化错误响应，保留业务错误的原始消息。
#[derive(Debug)]
pub enum ApiError {
    Unauthorized(String),
    BadRequest(String),
    NotFound(String),
    Internal(String),
}

impl ApiError {
    /// 核心 crate 错误 → Web transport 错误。
    ///
    /// Tauri 直接序列化 `PebbleError`，共享前端读取其中的 `message` 字段。
    /// Web 可以使用不同 HTTP 状态码，但必须保留同一个原始 message。
    pub fn from_pebble(err: PebbleError) -> Self {
        match err {
            // Mail-provider authentication is a command/business failure, not a
            // Pebble Web session failure. HTTP 401 is reserved for the Web login
            // token so the frontend does not log the user out when an IMAP/OAuth
            // account needs re-authentication.
            PebbleError::Validation(msg)
            | PebbleError::Auth(msg)
            | PebbleError::OAuth(msg)
            | PebbleError::UnsupportedProvider(msg) => ApiError::BadRequest(msg),
            PebbleError::Network(msg) => Self::core_failure("Network", msg),
            PebbleError::Storage(msg) => Self::core_failure("Storage", msg),
            PebbleError::Sync(msg) => Self::core_failure("Sync", msg),
            PebbleError::SyncCursorExpired(msg) => Self::core_failure("SyncCursorExpired", msg),
            PebbleError::Rule(msg) => Self::core_failure("Rule", msg),
            PebbleError::Translate(msg) => Self::core_failure("Translate", msg),
            PebbleError::Privacy(msg) => Self::core_failure("Privacy", msg),
            PebbleError::Internal(msg) => Self::core_failure("Internal", msg),
            PebbleError::TokenExpired(msg) => Self::core_failure("TokenExpired", msg),
            PebbleError::TokenRefreshFailed(msg) => Self::core_failure("TokenRefreshFailed", msg),
        }
    }

    fn core_failure(kind: &str, message: String) -> Self {
        // Provider errors may contain response bodies or credentials. Keep
        // their original text in the command response and log only the kind.
        tracing::error!(kind, "core error");
        Self::Internal(message)
    }

    /// 存储层错误便捷映射。
    pub fn from_store(err: PebbleError) -> Self {
        Self::from_pebble(err)
    }

    /// JSON 序列化错误。
    pub fn from_serialize(err: serde_json::Error) -> Self {
        ApiError::Internal(format!("serialization failed: {err}"))
    }
}

/// 核心 crate 错误的一站式转换（命令层 `?` 直接可用）。
impl From<PebbleError> for ApiError {
    fn from(err: PebbleError) -> Self {
        ApiError::from_pebble(err)
    }
}

/// 命令模块 String 错误的统一收口（如 credentials 封装返回 String）。
impl From<String> for ApiError {
    fn from(msg: String) -> Self {
        ApiError::Internal(msg)
    }
}

/// 请求体不是合法 JSON/参数错误时统一走结构化 400，替代 axum 默认文本响应。
impl From<JsonRejection> for ApiError {
    fn from(e: JsonRejection) -> Self {
        ApiError::BadRequest(e.body_text())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, code, message) = match self {
            ApiError::Unauthorized(msg) => (StatusCode::UNAUTHORIZED, "UNAUTHORIZED", msg),
            ApiError::BadRequest(msg) => (StatusCode::BAD_REQUEST, "BAD_REQUEST", msg),
            ApiError::NotFound(msg) => (StatusCode::NOT_FOUND, "NOT_FOUND", msg),
            ApiError::Internal(msg) => (StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL", msg),
        };
        (
            status,
            Json(json!({ "error": { "code": code, "message": message } })),
        )
            .into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct LogWriter(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for LogWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn core_error_keeps_response_details_out_of_logs() {
        let message = "LLM error: private mail body; Bearer synthetic-key";
        let logs = LogWriter::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let error = tracing::subscriber::with_default(subscriber, || {
            ApiError::from_pebble(PebbleError::Translate(message.into()))
        });
        let logged = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        assert!(logged.contains("Translate"));
        assert!(!logged.contains("private mail body"));
        assert!(!logged.contains("synthetic-key"));

        let response = error.into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["message"], message);
    }
}
