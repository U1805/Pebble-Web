use serde_json::Value;

use crate::blocking::run_blocking;
use crate::error::ApiError;
use crate::state::AppStateRef;

/// 列出文件夹内的线程摘要。folder_ids 非空时按多文件夹查询。
pub async fn list_threads(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    #[derive(serde::Deserialize)]
    struct Args {
        folder_id: String,
        #[serde(default)]
        folder_ids: Option<Vec<String>>,
        limit: u32,
        offset: u32,
        unread_only: Option<bool>,
    }
    let args: Args = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid list_threads args: {e}")))?;
    let store = state.store.clone();
    let threads = run_blocking(move || {
        let folders = match args.folder_ids {
            Some(ids) if !ids.is_empty() => ids,
            _ => vec![args.folder_id],
        };
        store.list_threads_by_folders_filtered(
            &folders,
            args.limit,
            args.offset,
            args.unread_only.unwrap_or(false),
        )
    })
    .await?;
    serde_json::to_value(threads).map_err(ApiError::from_serialize)
}

/// 列出线程内全部消息（按时间序）。
pub async fn list_thread_messages(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    #[derive(serde::Deserialize)]
    struct Args {
        thread_id: String,
        account_id: Option<String>,
    }
    let args: Args = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid list_thread_messages args: {e}")))?;
    let store = state.store.clone();
    let messages = run_blocking(move || {
        store.list_messages_by_thread(args.account_id.as_deref(), &args.thread_id)
    })
    .await?;
    serde_json::to_value(messages).map_err(ApiError::from_serialize)
}
