use pebble_core::traits::SearchHit;
use pebble_store::Store;
use serde_json::Value;

use crate::blocking::run_blocking;
use crate::error::ApiError;
use crate::state::AppStateRef;

/// Tag each hit with its owning account (the index does not store it), so
/// result lists spanning several accounts can badge rows by account.
pub(crate) fn attach_account_ids(
    store: &Store,
    mut hits: Vec<SearchHit>,
) -> pebble_core::Result<Vec<SearchHit>> {
    let ids: Vec<String> = hits.iter().map(|hit| hit.message_id.clone()).collect();
    let mut account_ids = store.get_message_account_ids_batch(&ids)?;
    for hit in &mut hits {
        hit.account_id = account_ids.remove(&hit.message_id);
    }
    Ok(hits)
}

/// 简单全文搜索（Tantivy 索引）。
pub async fn search_messages(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    #[derive(serde::Deserialize)]
    struct Args {
        query: String,
        #[serde(default)]
        limit: Option<usize>,
    }
    let args: Args = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid search_messages args: {e}")))?;
    let search = state.search.clone();
    let limit = args.limit.unwrap_or(50);
    let store = state.store.clone();
    let hits = run_blocking(move || {
        let hits = search.search(&args.query, limit)?;
        attach_account_ids(&store, hits)
    })
    .await?;
    serde_json::to_value(hits).map_err(ApiError::from_serialize)
}
