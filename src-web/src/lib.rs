//! Pebble Web 服务库入口。
//!
//! main.rs 仅为薄壳；真正组装逻辑在此，便于集成测试直接构造 Router。

#[path = "../../src-tauri/src/account_colors.rs"]
pub mod account_colors;
pub(crate) mod agent;
pub mod auth;
pub(crate) mod blocking;
pub(crate) mod briefing_summary;
pub(crate) mod browser_notifications;
pub mod command_router;
pub mod commands;
pub mod config;
pub mod crypto;
#[path = "../../src-tauri/src/deadlines.rs"]
pub(crate) mod deadlines;
pub mod error;
#[path = "../../src-tauri/src/events.rs"]
pub mod events;
pub(crate) mod file_transfers;
pub mod mcp;
pub(crate) mod model_triage;
pub(crate) mod oauth;
#[path = "../patch/mod.rs"]
pub(crate) mod patch;
pub(crate) mod proactive;
pub mod profile;
pub mod realtime;
pub mod runtime;
pub(crate) mod send_controls;
#[path = "../../src-tauri/src/smart_notify.rs"]
pub(crate) mod smart_notify;
pub mod snooze_watcher;
pub mod startup;
pub mod state;
#[cfg(test)]
pub(crate) mod test_support;

/// Initialize persistent state, construct the HTTP router, and start service workers.
/// The returned owner cancels workers on drop; call `shutdown()` to await their completion.
pub async fn build_app(
    config: config::Config,
) -> Result<(axum::Router, u16, runtime::BackgroundTasks), String> {
    let state = tokio::task::spawn_blocking(move || state::AppState::init(config))
        .await
        .map_err(|error| format!("state init task failed: {error}"))??;
    let port = state.config.port;
    let app = router(state.clone());
    let workers = runtime::BackgroundTasks::start(state);
    Ok((app, port, workers))
}

use axum::{extract::DefaultBodyLimit, routing::post, Router};
use tower_http::{
    services::{ServeDir, ServeFile},
    trace::TraceLayer,
};

use crate::blocking::run_blocking_core;
use crate::state::{AppState, AppStateRef};

pub(crate) fn router(state: AppStateRef) -> Router {
    let static_dir = state.config.static_dir.clone();
    Router::new()
        .route(
            "/api/v1/startup",
            axum::routing::get(crate::startup::ready_status),
        )
        .route("/api/v1/health", axum::routing::get(command_router::health))
        .route(
            "/api/v1/files/{id}",
            axum::routing::get(file_transfers::download),
        )
        .route(
            "/api/v1/mail-archive/upload",
            post(commands::mail_archive::upload).layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/api/v1/notifications/delivered",
            post(commands::smart_notify::acknowledge_delivery),
        )
        .route("/api/v1/ws", axum::routing::get(realtime::ws_handler))
        .route(
            "/api/v1/attachments/{attachment_id}/download",
            axum::routing::get(commands::attachments::download_attachment),
        )
        .route(
            "/api/v1/attachments/stage",
            post(commands::compose::stage_compose_attachment_multipart)
                .layer(DefaultBodyLimit::disable()),
        )
        .route(
            "/api/v1/background-images/import",
            post(commands::appearance::import_background_image_multipart).layer(
                DefaultBodyLimit::max(commands::appearance::MAX_BACKGROUND_MULTIPART_BODY_BYTES),
            ),
        )
        .route(
            "/api/v1/background-images/{filename}",
            axum::routing::get(commands::appearance::get_background_image),
        )
        .route(
            "/api/v1/oauth/callback",
            axum::routing::get(oauth::oauth_callback),
        )
        .route(
            "/api/v1/oauth/callback-status",
            post(oauth::oauth_callback_status),
        )
        .route(
            "/api/v1/command/{command}",
            axum::routing::post(command_router::handle_command)
                .layer(DefaultBodyLimit::max(32 * 1024 * 1024)),
        )
        .fallback_service(
            ServeDir::new(&static_dir)
                .not_found_service(ServeFile::new(static_dir.join("index.html"))),
        )
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

async fn run_background_tasks(state: AppStateRef) {
    if state.runtime.shutdown.is_cancelled() {
        return;
    }
    state
        .runtime
        .tasks
        .spawn(migrate_ciphertexts(state.clone()));
    state.runtime.tasks.spawn(prune_transfers(state.clone()));
    state
        .runtime
        .tasks
        .spawn(crate::snooze_watcher::run_snooze_watcher(
            state.store.clone(),
            state.ws_broadcast.clone(),
            state.runtime.shutdown.clone(),
            state.notification_labels.clone(),
        ));

    state
        .runtime
        .tasks
        .spawn(recover_search_task(state.clone()));
    state.runtime.tasks.spawn(check_database(state.clone()));
    state
        .runtime
        .tasks
        .spawn(commands::mcp::start_if_enabled(state.clone()));
    state
        .runtime
        .tasks
        .spawn(crate::model_triage::run(state.clone()));
    state
        .runtime
        .tasks
        .spawn(prune_notification_log(state.clone()));
    state
        .runtime
        .tasks
        .spawn(crate::proactive::run(state.clone()));
    if !state.runtime.shutdown.is_cancelled() {
        state.sync_manager.resume_accounts().await;
        state
            .runtime
            .tasks
            .spawn(crate::send_controls::run_worker(state.clone()));
        state
            .runtime
            .tasks
            .spawn(commands::pending_mail_ops::run_pending_mail_ops_worker(
                state.clone(),
            ));
        state
            .runtime
            .tasks
            .spawn(commands::cloud_sync::run_auto_backup_worker(state.clone()));
    }
    state.runtime.shutdown.cancelled().await;
    crate::mcp::server::stop(&state.mcp);
    state.sync_manager.stop_all().await;
}

async fn migrate_ciphertexts(state: AppStateRef) {
    match run_blocking_core(move || {
        commands::encrypted_store::migrate_legacy_ciphertexts(&state.crypto, &state.store)
    })
    .await
    {
        Ok(outcome) => tracing::info!(
            migrated = outcome.migrated,
            failed = outcome.failed,
            completed = outcome.completed,
            "Legacy ciphertext migration finished"
        ),
        Err(error) => tracing::warn!("Legacy ciphertext migration failed: {error}"),
    }
}

async fn prune_transfers(state: AppStateRef) {
    let mut timer = tokio::time::interval(std::time::Duration::from_secs(60));
    loop {
        tokio::select! {
            biased;
            _ = state.runtime.shutdown.cancelled() => return,
            _ = timer.tick() => {}
        }
        let state = state.clone();
        if let Err(error) = run_blocking_core(move || {
            state.file_transfers.prune();
            Ok(())
        })
        .await
        {
            tracing::warn!("Browser transfer cleanup failed: {error}");
        }
    }
}

async fn recover_search_task(state: AppStateRef) {
    if let Err(error) = run_blocking_core(move || recover_search(&state)).await {
        tracing::error!("Search startup recovery failed: {error}");
    }
}

async fn check_database(state: AppStateRef) {
    tokio::select! {
        biased;
        _ = state.runtime.shutdown.cancelled() => return,
        _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => {}
    }
    match run_blocking_core(move || state.store.quick_check()).await {
        Ok(result) if result == "ok" => tracing::info!("Database integrity check passed"),
        Ok(result) => tracing::warn!("Database integrity check warning: {result}"),
        Err(error) => tracing::warn!("Database integrity check failed: {error}"),
    }
}

fn recover_search(state: &AppState) -> pebble_core::Result<()> {
    let store = state.store.clone();
    let search = state.search.clone();
    let ws_broadcast = state.ws_broadcast.clone();
    let search_needs_reindex = search.needs_reindex();
    match commands::indexing::recover_pending_search_operations(&store, &search) {
        Ok(recovered) if recovered > 0 => {
            tracing::info!("Recovered {recovered} pending search operations from previous session")
        }
        Ok(_) => {}
        Err(error) => tracing::warn!(
            "Search recovery did not commit; pending operations were retained: {error}"
        ),
    }

    let needs_rebuild = if search_needs_reindex {
        tracing::info!("Search index schema changed, rebuild required");
        true
    } else {
        let index_count = search.doc_count();
        let db_count = store.count_all_messages()?;
        if index_count == 0 && db_count > 0 {
            tracing::info!("Search index empty but DB has {db_count} messages, rebuild required");
            true
        } else if index_count > 0 && index_count != db_count {
            tracing::warn!(
                "SQLite/Tantivy count mismatch (db={db_count}, index={index_count}), rebuilding"
            );
            true
        } else {
            false
        }
    };

    if needs_rebuild {
        match commands::indexing::do_reindex(&store, &search) {
            Ok(count) => {
                tracing::info!("Background reindex complete: {count} messages indexed");
                if let Err(error) = store.clear_all_search_pending() {
                    tracing::warn!(
                        "Search rebuild committed but recovery markers could not be cleared: {error}"
                    );
                }
                let _ = ws_broadcast.send(
                    serde_json::json!({
                        "type": "search:reindex-complete",
                        "payload": count,
                    })
                    .to_string(),
                );
            }
            Err(error) => tracing::error!("Background reindex failed: {error}"),
        }
    }
    Ok(())
}

async fn prune_notification_log(state: AppStateRef) {
    if let Err(error) = run_blocking_core(move || {
        state
            .store
            .prune_notification_log(pebble_core::now_timestamp() - 60 * 24 * 60 * 60)
    })
    .await
    {
        tracing::warn!(%error, "Failed to prune notification log");
    }
}
