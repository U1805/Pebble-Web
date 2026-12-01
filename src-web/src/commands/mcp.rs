//! Settings → Connections: turn local MCP on or off, answer pairing
//! requests, manage paired clients (#107, M4).

use crate::mcp::{self, server, tools};
use crate::{blocking::run_blocking, error::ApiError, state::AppStateRef};
use pebble_core::{now_timestamp, PebbleError};
use pebble_store::mcp::{McpAuditRow, McpClient};
use serde::Deserialize;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;

type CmdResult<T> = std::result::Result<T, PebbleError>;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpStatus {
    pub enabled: bool,
    pub running: bool,
    pub endpoint: String,
    pub command: String,
    pub args: Vec<String>,
    /// Ready to paste into an MCP client's configuration.
    pub config_json: String,
}

fn endpoint(state: &AppStateRef) -> CmdResult<String> {
    let dir = state
        .config
        .data_dir
        .canonicalize()
        .map_err(|e| PebbleError::Internal(e.to_string()))?;
    Ok(mcp::endpoint_for(&dir))
}

pub fn mcp_get_status(state: AppStateRef) -> CmdResult<McpStatus> {
    let endpoint = endpoint(&state)?;
    let (command, args) = mcp::client_command(&endpoint, &state.config.data_dir)?;
    let config_json = serde_json::to_string_pretty(&serde_json::json!({
        "mcpServers": { "pebble": { "command": command, "args": args } }
    }))
    .unwrap_or_default();
    Ok(McpStatus {
        enabled: state.store.mcp_enabled()?,
        running: server::is_running(&state.mcp),
        endpoint,
        command,
        args,
        config_json,
    })
}

pub async fn mcp_set_enabled(state: AppStateRef, enabled: bool) -> CmdResult<()> {
    crate::blocking::run_blocking_borrowed(|| state.store.set_mcp_enabled(enabled))?;
    if enabled {
        server::start(
            state.clone(),
            crate::blocking::run_blocking_borrowed(|| endpoint(&state))?,
        )
        .await
        .map_err(PebbleError::Internal)?;
    } else {
        server::stop(&state.mcp);
    }
    let _ = state.emit(mcp::CHANGED_EVENT, ());
    Ok(())
}

/// Start listening at launch when the user turned MCP on.
pub(crate) async fn start_if_enabled(state: AppStateRef) {
    let enabled =
        crate::blocking::run_blocking_borrowed(|| state.store.mcp_enabled().unwrap_or(false));
    if !enabled {
        return;
    }
    match crate::blocking::run_blocking_borrowed(|| endpoint(&state)) {
        Ok(endpoint) => {
            if let Err(e) = server::start(state, endpoint).await {
                tracing::warn!("MCP: couldn't start: {e}");
            }
        }
        Err(e) => tracing::warn!("MCP: {e}"),
    }
}

pub fn mcp_pending_pairs(state: AppStateRef) -> CmdResult<Vec<server::PendingPair>> {
    Ok(server::pending_pairs(&state.mcp))
}

/// Answer a pairing request. `grants` maps account id → level; Gmail and
/// unknown accounts are dropped.
pub fn mcp_respond_pair(
    state: AppStateRef,
    id: String,
    approve: bool,
    grants: BTreeMap<String, String>,
) -> CmdResult<()> {
    let grants = tools::sanitize_grants(&state.store, &grants);
    if approve && grants.is_empty() {
        return Err(PebbleError::Validation("Allow at least one account".into()));
    }
    server::respond_to_pairing(&state.mcp, &state.store, &id, approve, &grants)
        .map_err(PebbleError::Validation)?;
    let _ = state.emit(mcp::CHANGED_EVENT, ());
    Ok(())
}

pub fn mcp_list_clients(state: AppStateRef) -> CmdResult<Vec<McpClient>> {
    state.store.list_mcp_clients()
}

pub fn mcp_set_grants(
    state: AppStateRef,
    client_id: String,
    grants: BTreeMap<String, String>,
) -> CmdResult<()> {
    let grants = tools::sanitize_grants(&state.store, &grants);
    state.store.set_mcp_grants(&client_id, &grants)?;
    let _ = state.emit(mcp::CHANGED_EVENT, ());
    Ok(())
}

pub fn mcp_revoke(state: AppStateRef, client_id: String) -> CmdResult<()> {
    state.store.revoke_mcp_client(&client_id, now_timestamp())?;
    let _ = state.emit(mcp::CHANGED_EVENT, ());
    Ok(())
}

pub fn mcp_list_audit(
    state: AppStateRef,
    client_id: Option<String>,
    limit: Option<u32>,
) -> CmdResult<Vec<McpAuditRow>> {
    state
        .store
        .list_mcp_audit(client_id.as_deref(), limit.unwrap_or(50).min(500))
}

pub async fn dispatch(state: AppStateRef, command: &str, args: Value) -> Result<Value, ApiError> {
    macro_rules! call {
        ($name:ident, {$($field:ident: $ty:ty),* $(,)?}) => {{
            #[derive(Deserialize)] struct Args { $($field: $ty),* }
            let args: Args = serde_json::from_value(args).map_err(|e| ApiError::BadRequest(format!("invalid {command} args: {e}")))?;
            run_blocking(move || Ok(json!($name(state, $(args.$field),*)?))).await
        }};
    }
    match command {
        "mcp_get_status" => run_blocking(move || Ok(json!(mcp_get_status(state)?))).await,
        "mcp_pending_pairs" => run_blocking(move || Ok(json!(mcp_pending_pairs(state)?))).await,
        "mcp_list_clients" => run_blocking(move || Ok(json!(mcp_list_clients(state)?))).await,
        "mcp_set_enabled" => {
            #[derive(Deserialize)]
            struct Args {
                enabled: bool,
            }
            let args: Args = serde_json::from_value(args)
                .map_err(|e| ApiError::BadRequest(format!("invalid {command} args: {e}")))?;
            Ok(json!(mcp_set_enabled(state, args.enabled).await?))
        }
        "mcp_respond_pair" => {
            call!(mcp_respond_pair, {id: String, approve: bool, grants: BTreeMap<String, String>})
        }
        "mcp_set_grants" => {
            call!(mcp_set_grants, {client_id: String, grants: BTreeMap<String, String>})
        }
        "mcp_revoke" => call!(mcp_revoke, {client_id: String}),
        "mcp_list_audit" => {
            #[derive(Deserialize)]
            struct Args {
                client_id: Option<String>,
                limit: Option<u32>,
            }
            let args: Args = serde_json::from_value(args)
                .map_err(|e| ApiError::BadRequest(format!("invalid {command} args: {e}")))?;
            run_blocking(move || Ok(json!(mcp_list_audit(state, args.client_id, args.limit)?)))
                .await
        }
        _ => Err(ApiError::NotFound(format!("unknown command: {command}"))),
    }
}
