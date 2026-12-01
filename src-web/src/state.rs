use pebble_crypto::CryptoService;
use pebble_search::TantivySearch;
use pebble_store::Store;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{broadcast, Mutex};

use crate::commands::sync_cmd::SyncManager;
use crate::config::Config;
use crate::crypto;

pub type KeyedLockRegistry = Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>;
pub type OAuthAccountLockRegistry = KeyedLockRegistry;

/// Web 服务共享状态。
///
/// 挂载方式与桌面端 src-tauri 的 AppState 保持一致：
/// store/search/crypto 由启动逻辑创建后注入，各命令从 State 取用。
/// sync_manager 驱动账户同步，ws_broadcast 推送业务事件。
pub struct AppState {
    pub(crate) runtime: crate::runtime::WorkerRuntime,
    pub(crate) file_transfers: crate::file_transfers::FileTransfers,
    pub(crate) archive_jobs: crate::commands::mail_archive::ArchiveJobs,
    pub(crate) send_controls: crate::send_controls::SendControlRuntime,
    pub(crate) agent_chat: crate::commands::agent_chat::ChatRuntime,
    pub(crate) model_triage: crate::model_triage::ModelRuntime,
    pub(crate) mcp: crate::mcp::server::McpRuntime,
    pub config: Config,
    pub store: Arc<Store>,
    pub search: Arc<TantivySearch>,
    pub crypto: Arc<CryptoService>,
    pub oauth_account_locks: OAuthAccountLockRegistry,
    pub secure_user_data_locks: KeyedLockRegistry,
    pub attachments_dir: PathBuf,
    pub sync_manager: Arc<SyncManager>,
    pub ws_broadcast: broadcast::Sender<String>,
    pub(crate) notification_labels: crate::commands::notifications::NotificationState,
    pub(crate) notification_pages: crate::browser_notifications::NotificationPages,
    /// Server-side OAuth transactions. The PKCE verifier and form data never
    /// leave the service or live in browser-controlled storage.
    pub(crate) oauth_pending: Arc<Mutex<HashMap<String, crate::oauth::PendingOAuth>>>,
    /// Browser OAuth flow state after the redirect callback arrives. This lets
    /// the opener recover the command result even when the popup closes while
    /// token exchange or account persistence is still running.
    pub(crate) oauth_flow_status: Arc<Mutex<HashMap<String, crate::oauth::OAuthFlowStatus>>>,
}

pub type AppStateRef = Arc<AppState>;

impl AppState {
    pub(crate) fn emit(
        &self,
        event: &str,
        payload: impl serde::Serialize,
    ) -> Result<usize, broadcast::error::SendError<String>> {
        self.ws_broadcast
            .send(serde_json::json!({"type": event, "payload": payload}).to_string())
    }

    pub fn init(config: Config) -> Result<AppStateRef, String> {
        Self::init_with_progress(config, &mut |_| {}, Default::default())
    }

    pub(crate) fn init_with_progress(
        config: Config,
        progress: &mut dyn FnMut(pebble_store::migrations::MigrationProgress),
        shutdown: tokio_util::sync::CancellationToken,
    ) -> Result<AppStateRef, String> {
        std::fs::create_dir_all(&config.data_dir)
            .map_err(|e| format!("Failed to create data dir: {e}"))?;
        std::fs::create_dir_all(config.attachments_dir())
            .map_err(|e| format!("Failed to create attachments dir: {e}"))?;
        crate::file_transfers::recover(&config.data_dir)
            .map_err(|e| format!("Failed to recover browser transfers: {e}"))?;

        let store = Store::open_with_progress(&config.db_path(), progress)
            .map_err(|e| format!("Failed to open store: {e}"))?;
        let search = TantivySearch::open(&config.index_dir())
            .map_err(|e| format!("Failed to open search index: {e}"))?;
        let crypto = crypto::load_or_create_crypto(&config.data_dir)
            .map_err(|e| format!("Failed to init crypto: {e}"))?;

        // 先取路径再 move config，避免借用已移动值
        let attachments_dir = config.attachments_dir();

        let store = Arc::new(store);
        let search = Arc::new(search);
        let crypto = Arc::new(crypto);
        if crate::commands::encrypted_store::legacy_ciphertext_migration_done(&crypto, &store) {
            crypto.reject_legacy_ciphertext();
        }

        let (ws_broadcast, _) = broadcast::channel(100);
        let oauth_pending = Arc::new(Mutex::new(HashMap::new()));
        let oauth_flow_status = Arc::new(Mutex::new(HashMap::new()));
        let oauth_account_locks = Arc::new(Mutex::new(HashMap::new()));
        let secure_user_data_locks = Arc::new(Mutex::new(HashMap::new()));
        let runtime = crate::runtime::WorkerRuntime {
            shutdown,
            ..Default::default()
        };
        let notification_labels = crate::commands::notifications::NotificationState::default();
        let model_triage = crate::model_triage::ModelRuntime::default();
        let sync_manager = Arc::new(SyncManager::new(
            store.clone(),
            search.clone(),
            crypto.clone(),
            oauth_account_locks.clone(),
            crate::commands::sync_cmd::SyncSettings {
                attachments_dir: attachments_dir.clone(),
                interval_secs: config.sync_interval_secs,
                oauth: config.oauth.clone(),
                notification_labels: notification_labels.clone(),
                model_triage: model_triage.sender(),
            },
            runtime.clone(),
            ws_broadcast.clone(),
        ));

        store
            .recover_scheduled_sends(pebble_core::now_timestamp())
            .map_err(|e| format!("Failed to recover scheduled sends: {e}"))?;

        let send_controls = crate::send_controls::SendControlRuntime::new(runtime.shutdown.clone());
        Ok(Arc::new(Self {
            runtime,
            file_transfers: Default::default(),
            archive_jobs: Default::default(),
            send_controls,
            agent_chat: Default::default(),
            model_triage,
            mcp: Default::default(),
            config,
            store,
            search,
            crypto,
            oauth_account_locks,
            secure_user_data_locks,
            attachments_dir,
            sync_manager,
            ws_broadcast,
            notification_labels,
            notification_pages: Default::default(),
            oauth_pending,
            oauth_flow_status,
        }))
    }
}
