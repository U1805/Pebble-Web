use std::net::SocketAddr;

use tracing::info;
use tracing_subscriber::prelude::*; // SubscriberExt（registry.with）

/// Pebble Web 入口：配置和日志初始化后，监听 HTTP 并提供服务启动进度。
fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|arg| arg == "--mcp") {
        std::process::exit(pebble_web::mcp::cli_main(&args));
    }
    run_service();
}

#[tokio::main]
async fn run_service() {
    let config = pebble_web::config::Config::from_env().expect("invalid configuration");

    use pebble_web::commands::diagnostics::{
        app_log_dir, LOG_FILE_PREFIX, LOG_FILE_SUFFIX, LOG_MAX_FILES,
    };
    let log_dir = app_log_dir(&config.data_dir);
    std::fs::create_dir_all(&log_dir).expect("failed to create log dir");
    let file_appender = tracing_appender::rolling::Builder::new()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_prefix(LOG_FILE_PREFIX)
        .filename_suffix(LOG_FILE_SUFFIX)
        .max_log_files(LOG_MAX_FILES)
        .build(&log_dir)
        .expect("failed to initialise log file");
    let (non_blocking, _log_guard) = tracing_appender::non_blocking(file_appender);
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with(tracing_subscriber::fmt::layer()) // stderr
        .with(
            tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(non_blocking),
        ) // 日志文件
        .init();

    info!(
        port = config.port,
        data_dir = %config.data_dir.display(),
        log_dir = %log_dir.display(),
        "pebble-web starting"
    );

    let (app, port, workers) = pebble_web::startup::start(config);
    let addr: SocketAddr = format!("0.0.0.0:{port}")
        .parse()
        .expect("invalid listen address");

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("failed to bind listener");
    info!(%addr, "pebble-web listening");
    let shutdown = workers.shutdown_token();
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            shutdown.cancel();
            info!("service shutdown requested");
        })
        .await
        .expect("server error");
    workers.shutdown().await;
}

async fn shutdown_signal() {
    let interrupt = async {
        tokio::signal::ctrl_c()
            .await
            .expect("install Ctrl-C handler");
    };
    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install termination handler")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! { _ = interrupt => {}, _ = terminate => {} }
}
