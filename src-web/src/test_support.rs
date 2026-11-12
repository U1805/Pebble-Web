use std::{ops::Deref, path::PathBuf, sync::Arc};

use crate::{config::Config, state::AppState, sync_runtime::SyncManager};
use pebble_core::{now_timestamp, Account, ProviderType};
use pebble_crypto::CryptoService;
use pebble_search::TantivySearch;
use pebble_store::Store;

pub(crate) struct TestState {
    pub(crate) state: Arc<AppState>,
    data_dir: PathBuf,
}

impl TestState {
    pub(crate) fn new() -> Self {
        let data_dir =
            std::env::temp_dir().join(format!("pebble-web-test-{}", pebble_core::new_id()));
        let config = Config {
            port: 0,
            data_dir: data_dir.clone(),
            password_hash: String::new(),
            jwt_secret: "test-only-secret-with-at-least-32-characters".into(),
            sync_interval_secs: 0,
            static_dir: data_dir.join("static"),
        };
        let store = Arc::new(Store::open_in_memory().unwrap());
        let search = Arc::new(TantivySearch::open_in_memory().unwrap());
        let crypto = Arc::new(CryptoService::from_key([7; 32]));
        let oauth_account_locks = Default::default();
        let (ws_broadcast, _) = tokio::sync::broadcast::channel(100);
        let attachments_dir = config.attachments_dir();
        let sync_manager = Arc::new(SyncManager::new(
            store.clone(),
            search.clone(),
            crypto.clone(),
            Arc::clone(&oauth_account_locks),
            attachments_dir.clone(),
            0,
            ws_broadcast.clone(),
        ));
        let state = Arc::new(AppState {
            config,
            store,
            search,
            crypto,
            oauth_account_locks,
            attachments_dir,
            sync_manager,
            ws_broadcast,
            secure_user_data_locks: Default::default(),
            oauth_pending: Default::default(),
            oauth_flow_status: Default::default(),
        });
        Self { state, data_dir }
    }

    pub(crate) fn add_account(&self, id: &str, provider: ProviderType) {
        let now = now_timestamp();
        self.store
            .insert_account(&Account {
                id: id.into(),
                email: format!("{id}@example.test"),
                display_name: id.into(),
                account_label: None,
                provider_display_name: None,
                color: None,
                provider,
                created_at: now,
                updated_at: now,
            })
            .unwrap();
    }
}

impl Deref for TestState {
    type Target = Arc<AppState>;
    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

impl Drop for TestState {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.data_dir);
    }
}
