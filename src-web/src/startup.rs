//! Public boot progress and service-owned initialization, before mail routes are ready.

use crate::{
    auth,
    config::Config,
    runtime::BackgroundTasks,
    state::{AppState, AppStateRef},
};
use axum::{
    body::Body,
    extract::{Request, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::{any, get, post},
    Json, Router,
};
use serde::Serialize;
use serde_json::json;
use std::{
    future::Future,
    sync::{Arc, Mutex},
};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use tower_http::services::{ServeDir, ServeFile};

const STARTUP_FAILED: &str = "Service startup failed. Check the service logs and restart.";

/// Same public shape as the desktop startup command.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(tag = "stage", rename_all = "camelCase")]
pub enum StartupStage {
    Starting,
    Migrating { done: u32, total: u32 },
    Ready,
    Failed { message: String },
}

#[derive(Clone)]
struct StartupStatus(Arc<Mutex<StartupStage>>);
impl Default for StartupStatus {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(StartupStage::Starting)))
    }
}
impl StartupStatus {
    fn stage(&self) -> StartupStage {
        self.0.lock().expect("startup status lock poisoned").clone()
    }
    fn set(&self, stage: StartupStage) {
        if self.stage() != stage {
            tracing::info!(?stage, "Startup status changed");
            *self.0.lock().expect("startup status lock poisoned") = stage;
        }
    }
}

struct BootState {
    status: StartupStatus,
    ready: Mutex<Option<Router>>,
    static_app: Router,
    jwt_secret: String,
}

fn stage_response(stage: StartupStage) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], Json(stage)).into_response()
}
pub(crate) async fn ready_status() -> Response {
    stage_response(StartupStage::Ready)
}
async fn status(State(state): State<Arc<BootState>>) -> Response {
    stage_response(state.status.stage())
}

async fn forward(State(state): State<Arc<BootState>>, request: Request<Body>) -> Response {
    let app = state
        .ready
        .lock()
        .expect("boot router lock poisoned")
        .clone();
    if let Some(app) = app {
        return app.oneshot(request).await.unwrap();
    }
    let path = request.uri().path();
    if !path.starts_with("/api/") {
        return state.static_app.clone().oneshot(request).await.unwrap();
    }
    if path == "/api/v1/health" {
        let failed = matches!(state.status.stage(), StartupStage::Failed { .. });
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": if failed { "failed" } else { "starting" },
                "version": env!("PEBBLE_APP_VERSION"),
            })),
        )
            .into_response();
    }
    if !matches!(
        path,
        "/api/v1/command/login" | "/api/v1/command/health_check"
    ) {
        if let Err(error) = auth::require_auth_with_secret(&state.jwt_secret, request.headers()) {
            return error.into_response();
        }
    }
    (StatusCode::SERVICE_UNAVAILABLE, Json(json!({"error": {
        "code": "SERVICE_UNAVAILABLE", "message": "Mail services are not ready. Check startup status.",
    }}))).into_response()
}

/// Owns initialization and all ready-state service workers. Dropping it requests
/// cancellation; shutdown waits for any running migration and worker cleanup.
pub struct StartupTasks {
    shutdown: CancellationToken,
    initialization: Option<tokio::task::JoinHandle<Option<BackgroundTasks>>>,
}
impl StartupTasks {
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }
    pub async fn shutdown(mut self) {
        self.shutdown.cancel();
        if let Some(task) = self.initialization.take() {
            match task.await {
                Ok(Some(workers)) => workers.shutdown().await,
                Ok(None) => {}
                Err(error) => tracing::error!(%error, "Startup task failed"),
            }
        }
    }
}
impl Drop for StartupTasks {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

/// Serve static boot assets and status while opening the shared data/services.
/// Failed initialization stays inspectable over HTTP until the process is restarted.
pub fn start(config: Config) -> (Router, u16, StartupTasks) {
    let init_config = config.clone();
    start_with(config, move |status, shutdown| async move {
        tokio::task::spawn_blocking(move || {
            let pending =
                match pebble_store::migrations::pending_migration_from(&init_config.db_path()) {
                    Ok(version) => version.is_some(),
                    Err(error) => {
                        tracing::warn!(%error, "Could not inspect database version before opening");
                        false
                    }
                };
            if pending {
                status.set(StartupStage::Migrating { done: 0, total: 0 });
            }
            AppState::init_with_progress(
                init_config,
                &mut |progress| {
                    if pending {
                        status.set(StartupStage::Migrating {
                            done: progress.done,
                            total: progress.total,
                        });
                    }
                },
                shutdown,
            )
        })
        .await
        .map_err(|error| format!("State initialization task failed: {error}"))?
    })
}

fn start_with<F, Fut>(config: Config, initialize: F) -> (Router, u16, StartupTasks)
where
    F: FnOnce(StartupStatus, CancellationToken) -> Fut + Send + 'static,
    Fut: Future<Output = Result<AppStateRef, String>> + Send + 'static,
{
    let port = config.port;
    let shutdown = CancellationToken::new();
    let state = Arc::new(BootState {
        status: Default::default(),
        ready: Mutex::new(None),
        jwt_secret: config.jwt_secret,
        static_app: Router::new().fallback_service(
            ServeDir::new(&config.static_dir)
                .not_found_service(ServeFile::new(config.static_dir.join("index.html"))),
        ),
    });
    let init_state = state.clone();
    let cancellation = shutdown.clone();
    let task = tokio::spawn(async move {
        match initialize(init_state.status.clone(), cancellation.clone()).await {
            Ok(state) if !cancellation.is_cancelled() => {
                let app = crate::router(state.clone());
                let workers = BackgroundTasks::start(state.clone());
                *init_state.ready.lock().expect("boot router lock poisoned") = Some(app);
                init_state.status.set(StartupStage::Ready);
                let _ = state.emit("startup:status", StartupStage::Ready);
                Some(workers)
            }
            Ok(_) => None,
            Err(error) => {
                tracing::error!(%error, "Service initialization failed");
                init_state.status.set(StartupStage::Failed {
                    message: STARTUP_FAILED.into(),
                });
                None
            }
        }
    });
    let app = Router::new()
        .route("/api/v1/startup", get(status))
        .route("/api/v1/command/get_startup_status", post(status))
        .fallback(any(forward))
        .with_state(state);
    (
        app,
        port,
        StartupTasks {
            shutdown,
            initialization: Some(task),
        },
    )
}

#[cfg(test)]
mod tests;
