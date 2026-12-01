use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use pebble_core::{Account, PebbleError, ProviderType};
use pebble_crypto::CryptoService;
use pebble_mail::{
    GmailProvider, GmailSyncWorker, ImapMailProvider, OutlookProvider, OutlookSyncWorker,
    Pop3Provider, Pop3SyncWorker, SyncConfig, SyncRuntimeStatus, SyncWorker,
};
use pebble_search::TantivySearch;
use pebble_store::Store;
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc, watch, Mutex};
use tracing::{info, warn};

use crate::blocking::run_blocking;
use crate::commands::indexing;
use crate::error::ApiError;
use crate::realtime::{RealtimeMode, RealtimeStatusPayload, SyncTrigger};
use crate::state::{AppStateRef, OAuthAccountLockRegistry};
use crate::{config::OAuthSettings, events, runtime::WorkerRuntime};

const WEB_REALTIME_INTERVAL_KEY: &str = "web_realtime_interval_secs";

fn initial_poll_interval(
    crypto: &pebble_crypto::CryptoService,
    store: &Store,
    fallback: u64,
) -> u64 {
    let fallback = if fallback == 0 { 0 } else { fallback.max(10) };
    match crate::commands::encrypted_store::load_secure_user_data(
        crypto,
        store,
        WEB_REALTIME_INTERVAL_KEY,
    ) {
        Ok(Some(bytes)) => match serde_json::from_slice::<u64>(&bytes) {
            Ok(interval) => interval,
            Err(error) => {
                warn!("Ignoring invalid persisted Web realtime preference: {error}");
                fallback
            }
        },
        Ok(None) => fallback,
        Err(error) => {
            warn!("Failed to load persisted Web realtime preference: {error}");
            fallback
        }
    }
}

fn persist_poll_interval(
    crypto: &pebble_crypto::CryptoService,
    store: &Store,
    interval: u64,
) -> Result<(), PebbleError> {
    let bytes = serde_json::to_vec(&interval).map_err(|error| {
        PebbleError::Internal(format!("Failed to serialize realtime preference: {error}"))
    })?;
    crate::commands::encrypted_store::store_secure_user_data(
        crypto,
        store,
        WEB_REALTIME_INTERVAL_KEY,
        &bytes,
    )
}

struct SyncHandle {
    generation: u64,
    stop_tx: watch::Sender<bool>,
    trigger_tx: mpsc::UnboundedSender<SyncTrigger>,
    task: tokio::task::JoinHandle<()>,
}

fn spawn_sync_start_placeholder(
    stop_rx: watch::Receiver<bool>,
    trigger_rx: mpsc::UnboundedReceiver<SyncTrigger>,
    runtime: &WorkerRuntime,
) -> tokio::task::JoinHandle<()> {
    runtime.tasks.spawn(async move {
        let _keepalive = (stop_rx, trigger_rx);
        std::future::pending::<()>().await;
    })
}

pub(crate) struct SyncSettings {
    pub(crate) attachments_dir: PathBuf,
    pub(crate) interval_secs: u64,
    pub(crate) oauth: OAuthSettings,
    pub(crate) notification_labels: crate::commands::notifications::NotificationState,
    pub(crate) model_triage: crate::model_triage::Sender,
}

/// Long-lived Web sync runtime.
///
/// The lifecycle mirrors the desktop adapter: each account owns one worker
/// handle with independent stop/trigger channels. Shared `pebble-mail`
/// workers retain their provider-specific polling/backoff behavior and IMAP
/// can promote itself to IDLE when the server advertises that capability.
pub struct SyncManager {
    store: Arc<Store>,
    search: Arc<TantivySearch>,
    crypto: Arc<CryptoService>,
    oauth_account_locks: OAuthAccountLockRegistry,
    attachments_dir: PathBuf,
    oauth: OAuthSettings,
    notification_labels: crate::commands::notifications::NotificationState,
    model_triage: crate::model_triage::Sender,
    runtime: WorkerRuntime,
    preferred_poll_interval_secs: AtomicU64,
    next_generation: AtomicU64,
    ws_broadcast: broadcast::Sender<String>,
    handles: Mutex<HashMap<String, SyncHandle>>,
    lifecycle_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl SyncManager {
    pub(crate) fn new(
        store: Arc<Store>,
        search: Arc<TantivySearch>,
        crypto: Arc<CryptoService>,
        oauth_account_locks: OAuthAccountLockRegistry,
        settings: SyncSettings,
        runtime: WorkerRuntime,
        ws_broadcast: broadcast::Sender<String>,
    ) -> Self {
        let preferred_poll_interval_secs =
            initial_poll_interval(&crypto, &store, settings.interval_secs);
        Self {
            store,
            search,
            crypto,
            oauth_account_locks,
            attachments_dir: settings.attachments_dir,
            oauth: settings.oauth,
            notification_labels: settings.notification_labels,
            model_triage: settings.model_triage,
            runtime,
            preferred_poll_interval_secs: AtomicU64::new(preferred_poll_interval_secs),
            next_generation: AtomicU64::new(1),
            ws_broadcast,
            handles: Mutex::new(HashMap::new()),
            lifecycle_locks: Mutex::new(HashMap::new()),
        }
    }

    pub fn preferred_poll_interval_secs(&self) -> u64 {
        self.preferred_poll_interval_secs.load(Ordering::Relaxed)
    }

    /// Resume configured account workers as the service starts.
    pub(crate) async fn resume_accounts(self: &Arc<Self>) {
        let accounts = match crate::blocking::run_blocking_core({
            let store = self.store.clone();
            move || store.list_accounts()
        })
        .await
        {
            Ok(accounts) => accounts,
            Err(error) => {
                warn!("Failed to list accounts for auto-sync: {error}");
                return;
            }
        };
        let interval = self.preferred_poll_interval_secs();
        if interval == 0 {
            for account in accounts {
                self.emit_realtime_status(
                    &account,
                    RealtimeMode::Manual,
                    None,
                    None,
                    Some("Manual only".to_string()),
                );
            }
            return;
        }
        for account in accounts {
            if let Err(error) = self.start_account(account.id.clone(), Some(interval)).await {
                warn!(
                    account_id = %account.id,
                    "Failed to auto-resume sync: {error}"
                );
            }
        }
    }

    pub(crate) async fn stop_all(&self) {
        let accounts = self
            .handles
            .lock()
            .await
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for account_id in accounts {
            self.stop_account(&account_id).await;
        }
    }

    pub async fn start_account(
        self: &Arc<Self>,
        account_id: String,
        poll_interval_secs: Option<u64>,
    ) -> Result<(), PebbleError> {
        let lock = self.account_lifecycle_lock(&account_id).await;
        let _guard = lock.lock().await;
        self.start_account_inner(account_id, poll_interval_secs)
            .await
    }

    pub(crate) async fn account_lifecycle_lock(&self, account_id: &str) -> Arc<Mutex<()>> {
        self.lifecycle_locks
            .lock()
            .await
            .entry(account_id.to_owned())
            .or_default()
            .clone()
    }

    pub(crate) async fn start_account_inner(
        self: &Arc<Self>,
        account_id: String,
        poll_interval_secs: Option<u64>,
    ) -> Result<(), PebbleError> {
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
        {
            let mut handles = self.handles.lock().await;
            if self.runtime.shutdown.is_cancelled() {
                return Err(PebbleError::Internal("Service is stopping".into()));
            }
            if let Some(existing) = handles.get(&account_id) {
                if !existing.task.is_finished() {
                    return Ok(());
                }
                handles.remove(&account_id);
            }

            let (placeholder_stop_tx, placeholder_stop_rx) = watch::channel(false);
            let (placeholder_trigger_tx, placeholder_trigger_rx) = mpsc::unbounded_channel();
            let placeholder_task = spawn_sync_start_placeholder(
                placeholder_stop_rx,
                placeholder_trigger_rx,
                &self.runtime,
            );
            handles.insert(
                account_id.clone(),
                SyncHandle {
                    generation,
                    stop_tx: placeholder_stop_tx,
                    trigger_tx: placeholder_trigger_tx,
                    task: placeholder_task,
                },
            );
        }

        let account = match crate::blocking::run_blocking_core({
            let store = self.store.clone();
            let account_id = account_id.clone();
            move || store.get_account(&account_id)
        })
        .await
        {
            Ok(Some(account)) => account,
            Ok(None) => {
                self.remove_placeholder(&account_id, generation).await;
                return Err(PebbleError::Internal(format!(
                    "Account not found: {account_id}"
                )));
            }
            Err(error) => {
                self.remove_placeholder(&account_id, generation).await;
                return Err(error);
            }
        };

        let interval = poll_interval_secs.unwrap_or_else(|| self.preferred_poll_interval_secs());
        let (stop_tx, stop_rx) = watch::channel(false);
        let (trigger_tx, trigger_rx) = mpsc::unbounded_channel();

        let task = match crate::blocking::run_blocking_core({
            let manager = self.clone();
            move || manager.build_sync_task(account, stop_rx, trigger_rx, interval)
        })
        .await
        {
            Ok(task) => task,
            Err(error) => {
                self.remove_placeholder(&account_id, generation).await;
                return Err(error);
            }
        };

        let account_exists = crate::blocking::run_blocking_core({
            let store = self.store.clone();
            let account_id = account_id.clone();
            move || Ok(store.get_account(&account_id)?.is_some())
        })
        .await;
        let mut handles = self.handles.lock().await;
        let reserved = handles
            .get(&account_id)
            .is_some_and(|handle| handle.generation == generation);
        if self.runtime.shutdown.is_cancelled() || !reserved || !matches!(account_exists, Ok(true))
        {
            if reserved {
                if let Some(placeholder) = handles.remove(&account_id) {
                    placeholder.task.abort();
                }
            }
            drop(handles);
            let _ = stop_tx.send(true);
            task.abort();
            let _ = task.await;
            if !account_exists? {
                return Err(PebbleError::Internal(format!(
                    "Account not found: {account_id}"
                )));
            }
            return if self.runtime.shutdown.is_cancelled() {
                Err(PebbleError::Internal("Service is stopping".into()))
            } else {
                Ok(())
            };
        }
        if let Some(previous) = handles.insert(
            account_id,
            SyncHandle {
                generation,
                stop_tx,
                trigger_tx,
                task,
            },
        ) {
            previous.task.abort();
        }
        Ok(())
    }

    async fn remove_placeholder(&self, account_id: &str, generation: u64) {
        let mut handles = self.handles.lock().await;
        if handles
            .get(account_id)
            .is_some_and(|handle| handle.generation == generation)
        {
            if let Some(handle) = handles.remove(account_id) {
                handle.task.abort();
            }
        }
    }

    pub async fn trigger_account(
        self: &Arc<Self>,
        account_id: &str,
        reason: &str,
    ) -> Result<(), PebbleError> {
        let trigger = SyncTrigger::from_reason(reason);
        let should_start_one_shot = {
            let mut handles = self.handles.lock().await;
            match handles.get(account_id) {
                Some(handle) if handle.task.is_finished() => {
                    handles.remove(account_id);
                    true
                }
                Some(handle) => {
                    let send_failed = handle.trigger_tx.send(trigger).is_err();
                    if send_failed {
                        warn!(
                            "Sync trigger channel was already closed for account {}",
                            account_id
                        );
                        handles.remove(account_id);
                    }
                    send_failed
                }
                None => true,
            }
        };

        if should_start_one_shot {
            self.start_account(account_id.to_string(), Some(0)).await?;
        }
        Ok(())
    }

    pub async fn stop_account(&self, account_id: &str) -> bool {
        let lock = self.account_lifecycle_lock(account_id).await;
        let _guard = lock.lock().await;
        self.stop_account_inner(account_id).await
    }

    pub(crate) async fn stop_account_inner(&self, account_id: &str) -> bool {
        let handle = self.handles.lock().await.remove(account_id);
        let Some(handle) = handle else {
            return false;
        };
        if !handle.task.is_finished() {
            let _ = handle.stop_tx.send(true);
            handle.task.abort();
        }
        // Cancellation must complete before writing a new sync scope. The old
        // worker may otherwise persist a stale cursor after the range update.
        let _ = handle.task.await;
        true
    }

    pub(crate) async fn stop_account_gracefully_inner(
        &self,
        account_id: &str,
        timeout: std::time::Duration,
    ) -> bool {
        let Some(mut handle) = self.handles.lock().await.remove(account_id) else {
            return false;
        };
        let _ = handle.stop_tx.send(true);
        if tokio::time::timeout(timeout, &mut handle.task)
            .await
            .is_err()
        {
            warn!("Sync worker for {account_id} did not stop within {timeout:?}; aborting");
            handle.task.abort();
            if tokio::time::timeout(timeout, handle.task).await.is_err() {
                warn!("Sync worker for {account_id} is still winding down; continuing without it");
            }
        }
        true
    }

    pub async fn update_account_sync_range(
        self: &Arc<Self>,
        account_id: String,
        days: Option<u32>,
        poll_interval_secs: Option<u64>,
    ) -> Result<(), PebbleError> {
        pebble_store::accounts::validate_sync_range_days(days)?;
        let lock = self.account_lifecycle_lock(&account_id).await;
        let guard = lock.lock_owned().await;
        let current = crate::blocking::run_blocking_core({
            let store = self.store.clone();
            let account_id = account_id.clone();
            move || {
                let account = store.get_account(&account_id)?.ok_or_else(|| {
                    PebbleError::Internal(format!("Account not found: {account_id}"))
                })?;
                if account.provider == ProviderType::Pop3 && days.is_some() {
                    return Err(PebbleError::Validation(
                        "POP3 does not support a bounded sync range".into(),
                    ));
                }
                Ok(store
                    .get_sync_state(&account_id)?
                    .and_then(|state| state.sync_range_days))
            }
        })
        .await?;
        let worker_active = self
            .handles
            .lock()
            .await
            .get(&account_id)
            .is_some_and(|handle| !handle.task.is_finished());
        if current == days && worker_active {
            return Ok(());
        }
        let _guard = if current != days {
            self.stop_account_inner(&account_id).await;
            crate::blocking::run_blocking_core({
                let store = self.store.clone();
                let account_id = account_id.clone();
                move || {
                    // Keep the lifecycle lock until persistence finishes,
                    // including when the caller stops awaiting this phase.
                    let now = pebble_core::now_timestamp();
                    store.update_sync_state(&account_id, |state| {
                        state.sync_range_days = days;
                        state.sync_since = pebble_store::accounts::sync_range_cutoff(days, now);
                    })?;
                    Ok(guard)
                }
            })
            .await?
        } else {
            guard
        };
        self.start_account_inner(account_id, poll_interval_secs)
            .await
    }

    pub async fn apply_realtime_preference(
        self: &Arc<Self>,
        interval: u64,
    ) -> Result<(), PebbleError> {
        let accounts = crate::blocking::run_blocking_core({
            let store = self.store.clone();
            let crypto = self.crypto.clone();
            move || {
                let accounts = store.list_accounts()?;
                persist_poll_interval(&crypto, &store, interval)?;
                Ok(accounts)
            }
        })
        .await?;
        self.preferred_poll_interval_secs
            .store(interval, Ordering::Relaxed);
        let running_ids = {
            let handles = self.handles.lock().await;
            handles.keys().cloned().collect::<Vec<_>>()
        };
        for account_id in running_ids {
            let _ = self.stop_account(&account_id).await;
        }

        if interval == 0 {
            for account in accounts {
                self.emit_realtime_status(
                    &account,
                    RealtimeMode::Manual,
                    None,
                    None,
                    Some("Manual only".to_string()),
                );
            }
            return Ok(());
        }

        let mut started_count = 0usize;
        let mut failures = Vec::new();
        for account in accounts {
            match self.start_account(account.id.clone(), Some(interval)).await {
                Ok(()) => started_count += 1,
                Err(error) => failures.push((account.id, error.to_string())),
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(PebbleError::Internal(format!(
                "Realtime preference applied with {} account start failure(s); {} account(s) started; failures: {}",
                failures.len(),
                started_count,
                failures
                    .into_iter()
                    .map(|(id, error)| format!("{id}: {error}"))
                    .collect::<Vec<_>>()
                    .join("; ")
            )))
        }
    }

    fn build_sync_task(
        self: &Arc<Self>,
        account: Account,
        stop_rx: watch::Receiver<bool>,
        trigger_rx: mpsc::UnboundedReceiver<SyncTrigger>,
        poll_interval_secs: u64,
    ) -> Result<tokio::task::JoinHandle<()>, PebbleError> {
        let account_id = account.id.clone();
        let tasks = self.runtime.tasks.clone();
        let (error_tx, progress_tx, message_tx) = self.spawn_event_forwarders(&account);
        let store = Arc::clone(&self.store);
        let attachments_dir = self.attachments_dir.clone();
        let broadcast = self.ws_broadcast.clone();

        let task = match account.provider {
            ProviderType::Gmail => {
                let tokens = crate::commands::oauth::decode_oauth_account_tokens_raw(
                    &self.crypto,
                    &self.store,
                    &account_id,
                )
                .inspect_err(|error| {
                    emit_realtime_status_to(
                        &broadcast,
                        &account_id,
                        &ProviderType::Gmail,
                        RealtimeMode::AuthRequired,
                        None,
                        None,
                        Some(error.to_string()),
                    );
                })?;
                let expires_at = tokens.expires_at;
                let provider = Arc::new(GmailProvider::new_with_proxy(
                    tokens.access_token.clone(),
                    tokens.proxy.clone(),
                )?);
                let refresher = crate::commands::oauth::build_oauth_token_refresher(
                    self.oauth.for_provider("gmail")?,
                    tokens.refresh_token,
                    tokens.access_token,
                    Arc::clone(&self.crypto),
                    Arc::clone(&self.store),
                    Arc::clone(&self.oauth_account_locks),
                    account_id.clone(),
                );
                self.runtime.tasks.spawn(async move {
                    let config = SyncConfig {
                        poll_interval_secs,
                        ..Default::default()
                    };
                    emit_realtime_status_to(
                        &broadcast,
                        &account_id,
                        &ProviderType::Gmail,
                        RealtimeMode::Polling,
                        Some(now_timestamp_secs()),
                        None,
                        Some(polling_status_message(&config)),
                    );
                    let mut worker = GmailSyncWorker::new(
                        account_id.clone(),
                        provider,
                        store,
                        stop_rx,
                        attachments_dir,
                    )
                    .with_error_tx(error_tx)
                    .with_message_tx(message_tx)
                    .with_progress_tx(progress_tx);
                    worker = worker.with_token_refresher(refresher, expires_at);
                    worker.run(config, Some(trigger_rx)).await;
                    emit_sync_complete_to(&broadcast, &account_id);
                    info!("Gmail sync task completed for account {}", account_id);
                })
            }
            ProviderType::Outlook => {
                let tokens = crate::commands::oauth::decode_oauth_account_tokens_raw(
                    &self.crypto,
                    &self.store,
                    &account_id,
                )
                .inspect_err(|error| {
                    emit_realtime_status_to(
                        &broadcast,
                        &account_id,
                        &ProviderType::Outlook,
                        RealtimeMode::AuthRequired,
                        None,
                        None,
                        Some(error.to_string()),
                    );
                })?;
                let expires_at = tokens.expires_at;
                let provider = Arc::new(OutlookProvider::new_with_proxy(
                    tokens.access_token.clone(),
                    account_id.clone(),
                    tokens.proxy.clone(),
                )?);
                let refresher = crate::commands::oauth::build_oauth_token_refresher(
                    self.oauth.for_provider("outlook")?,
                    tokens.refresh_token,
                    tokens.access_token,
                    Arc::clone(&self.crypto),
                    Arc::clone(&self.store),
                    Arc::clone(&self.oauth_account_locks),
                    account_id.clone(),
                );
                self.runtime.tasks.spawn(async move {
                    let config = SyncConfig {
                        poll_interval_secs,
                        ..Default::default()
                    };
                    emit_realtime_status_to(
                        &broadcast,
                        &account_id,
                        &ProviderType::Outlook,
                        RealtimeMode::Polling,
                        Some(now_timestamp_secs()),
                        None,
                        Some(polling_status_message(&config)),
                    );
                    let mut worker = OutlookSyncWorker::new(
                        account_id.clone(),
                        provider,
                        store,
                        attachments_dir,
                    )
                    .with_error_tx(error_tx)
                    .with_message_tx(message_tx)
                    .with_progress_tx(progress_tx);
                    worker = worker.with_token_refresher(refresher, expires_at);
                    worker.run(config, stop_rx, Some(trigger_rx)).await;
                    emit_sync_complete_to(&broadcast, &account_id);
                    info!("Outlook sync task completed for account {}", account_id);
                })
            }
            ProviderType::Pop3 => {
                let pop3_config = crate::commands::messages::load_pop3_config(
                    &self.store,
                    &self.crypto,
                    &account_id,
                )
                .inspect_err(|error| {
                    emit_realtime_status_to(
                        &broadcast,
                        &account_id,
                        &ProviderType::Pop3,
                        RealtimeMode::Error,
                        None,
                        None,
                        Some(error.to_string()),
                    );
                })?;
                let provider = Arc::new(Pop3Provider::new(pop3_config));
                self.runtime.tasks.spawn(async move {
                    let config = SyncConfig {
                        poll_interval_secs,
                        ..Default::default()
                    };
                    emit_realtime_status_to(
                        &broadcast,
                        &account_id,
                        &ProviderType::Pop3,
                        if config.manual_only() {
                            RealtimeMode::Manual
                        } else {
                            RealtimeMode::Polling
                        },
                        Some(now_timestamp_secs()),
                        None,
                        Some(polling_status_message(&config)),
                    );
                    let worker = Pop3SyncWorker::new(
                        account_id.clone(),
                        provider,
                        store,
                        stop_rx,
                        attachments_dir,
                    )
                    .with_error_tx(error_tx)
                    .with_message_tx(message_tx)
                    .with_progress_tx(progress_tx);
                    worker.run(config, Some(trigger_rx)).await;
                    emit_sync_complete_to(&broadcast, &account_id);
                    info!("POP3 sync task completed for account {}", account_id);
                })
            }
            ProviderType::Imap => {
                let imap_config = crate::commands::messages::load_imap_config(
                    &self.store,
                    &self.crypto,
                    &account_id,
                )
                .inspect_err(|error| {
                    emit_realtime_status_to(
                        &broadcast,
                        &account_id,
                        &ProviderType::Imap,
                        RealtimeMode::Error,
                        None,
                        None,
                        Some(error.to_string()),
                    );
                })?;
                let provider = Arc::new(ImapMailProvider::new(imap_config));
                self.runtime.tasks.spawn(async move {
                    let config = SyncConfig {
                        poll_interval_secs,
                        ..Default::default()
                    };
                    emit_realtime_status_to(
                        &broadcast,
                        &account_id,
                        &ProviderType::Imap,
                        if config.manual_only() {
                            RealtimeMode::Manual
                        } else {
                            RealtimeMode::Polling
                        },
                        Some(now_timestamp_secs()),
                        None,
                        Some(polling_status_message(&config)),
                    );
                    let (runtime_status_tx, mut runtime_status_rx) = mpsc::unbounded_channel();
                    let status_broadcast = broadcast.clone();
                    let status_account_id = account_id.clone();
                    let status_config = config.clone();
                    tasks.spawn(async move {
                        while let Some(status) = runtime_status_rx.recv().await {
                            let supports_idle =
                                matches!(status, SyncRuntimeStatus::ImapIdleAvailable);
                            emit_realtime_status_to(
                                &status_broadcast,
                                &status_account_id,
                                &ProviderType::Imap,
                                if status_config.manual_only() {
                                    RealtimeMode::Manual
                                } else if supports_idle {
                                    RealtimeMode::Realtime
                                } else {
                                    RealtimeMode::Polling
                                },
                                Some(now_timestamp_secs()),
                                None,
                                if supports_idle {
                                    None
                                } else {
                                    Some(polling_status_message(&status_config))
                                },
                            );
                        }
                    });
                    let worker = SyncWorker::new(
                        account_id.clone(),
                        provider,
                        store,
                        stop_rx,
                        attachments_dir,
                    )
                    .with_error_tx(error_tx)
                    .with_message_tx(message_tx)
                    .with_progress_tx(progress_tx)
                    .with_runtime_status_tx(runtime_status_tx);
                    worker.run(config, Some(trigger_rx)).await;
                    emit_sync_complete_to(&broadcast, &account_id);
                    info!("IMAP sync task completed for account {}", account_id);
                })
            }
        };
        Ok(task)
    }

    fn spawn_event_forwarders(
        &self,
        account: &Account,
    ) -> (
        mpsc::UnboundedSender<pebble_mail::SyncError>,
        mpsc::UnboundedSender<pebble_mail::SyncProgress>,
        mpsc::UnboundedSender<pebble_mail::StoredMessage>,
    ) {
        let (error_tx, mut error_rx) = mpsc::unbounded_channel::<pebble_mail::SyncError>();
        let (progress_tx, mut progress_rx) = mpsc::unbounded_channel::<pebble_mail::SyncProgress>();
        let (message_tx, mut message_rx) = mpsc::unbounded_channel::<pebble_mail::StoredMessage>();
        let broadcast = self.ws_broadcast.clone();
        let account_id = account.id.clone();
        let provider = account.provider.clone();
        let search = Arc::clone(&self.search);
        let store = Arc::clone(&self.store);

        let index_broadcast = broadcast.clone();
        let notification_labels = self.notification_labels.clone();
        let model_triage = self.model_triage.clone();
        self.runtime.tasks.spawn(async move {
            crate::commands::indexing::index_new_messages(
                &search,
                &store,
                &mut message_rx,
                index_broadcast,
                &notification_labels,
                &model_triage,
            )
            .await;
        });

        self.runtime.tasks.spawn(async move {
            loop {
                tokio::select! {
                    Some(error) = error_rx.recv() => {
                        let mode = realtime_error_mode(&error);
                        let error_message = error.message.clone();
                        let payload = serde_json::to_value(&error).unwrap_or_else(|_| json!({
                            "error_type": error.error_type,
                            "message": error.message,
                        }));
                        emit_event_to(&broadcast, events::MAIL_ERROR, &account_id, payload);
                        emit_realtime_status_to(
                            &broadcast,
                            &account_id,
                            &provider,
                            mode,
                            None,
                            None,
                            Some(error_message),
                        );
                    }
                    Some(progress) = progress_rx.recv() => {
                        let payload = serde_json::to_value(&progress).unwrap_or_else(|_| json!({
                            "account_id": progress.account_id,
                            "status": progress.status,
                            "phase": progress.phase,
                            "message": progress.message,
                        }));
                        emit_event_to(
                            &broadcast,
                            events::MAIL_SYNC_PROGRESS,
                            &progress.account_id,
                            payload,
                        );
                    }
                    else => break,
                }
            }
        });

        (error_tx, progress_tx, message_tx)
    }

    fn emit_realtime_status(
        &self,
        account: &Account,
        mode: RealtimeMode,
        last_success_at: Option<i64>,
        next_retry_at: Option<i64>,
        message: Option<String>,
    ) {
        emit_realtime_status_to(
            &self.ws_broadcast,
            &account.id,
            &account.provider,
            mode,
            last_success_at,
            next_retry_at,
            message,
        );
    }
}

fn emit_event_to(
    broadcast: &broadcast::Sender<String>,
    event_type: &str,
    account_id: &str,
    payload: Value,
) {
    let _ = broadcast.send(
        json!({
            "type": event_type,
            "account_id": account_id,
            "payload": payload,
        })
        .to_string(),
    );
}

fn emit_sync_complete_to(broadcast: &broadcast::Sender<String>, account_id: &str) {
    emit_event_to(
        broadcast,
        events::MAIL_SYNC_COMPLETE,
        account_id,
        json!({ "account_id": account_id }),
    );
}

fn emit_realtime_status_to(
    broadcast: &broadcast::Sender<String>,
    account_id: &str,
    provider: &ProviderType,
    mode: RealtimeMode,
    last_success_at: Option<i64>,
    next_retry_at: Option<i64>,
    message: Option<String>,
) {
    emit_event_to(
        broadcast,
        events::MAIL_REALTIME_STATUS,
        account_id,
        json!(RealtimeStatusPayload {
            account_id: account_id.to_string(),
            mode,
            provider: provider_slug(provider).to_string(),
            last_success_at,
            next_retry_at,
            message,
        }),
    );
}

fn provider_slug(provider: &ProviderType) -> &'static str {
    match provider {
        ProviderType::Imap => "imap",
        ProviderType::Pop3 => "pop3",
        ProviderType::Gmail => "gmail",
        ProviderType::Outlook => "outlook",
    }
}

fn now_timestamp_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn polling_status_message(config: &SyncConfig) -> String {
    if config.manual_only() {
        "Manual only".to_string()
    } else {
        format!("Polling every {}s", config.poll_interval_secs)
    }
}

fn realtime_error_mode(error: &pebble_mail::SyncError) -> RealtimeMode {
    let text = format!(
        "{} {}",
        error.error_type.to_ascii_lowercase(),
        error.message.to_ascii_lowercase()
    );
    if text.contains("auth")
        || text.contains("token")
        || text.contains("unauthorized")
        || text.contains("401")
    {
        RealtimeMode::AuthRequired
    } else if text.contains("offline") || text.contains("network") {
        RealtimeMode::Offline
    } else if text.contains("circuit") || text.contains("backoff") {
        RealtimeMode::Backoff
    } else {
        RealtimeMode::Error
    }
}

fn realtime_preference_interval(mode: &str) -> Result<u64, pebble_core::PebbleError> {
    match mode {
        "realtime" => Ok(3),
        "balanced" => Ok(15),
        "battery" => Ok(60),
        "manual" => Ok(0),
        other => Err(pebble_core::PebbleError::Validation(format!(
            "Invalid realtime preference: {other}"
        ))),
    }
}
/// Trigger an existing long-lived account worker. If no worker exists,
/// start a manual one-shot worker, matching the desktop command semantics.
pub async fn trigger_sync(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    #[derive(serde::Deserialize)]
    struct Args {
        account_id: String,
        reason: String,
    }
    let args: Args = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid trigger_sync args: {e}")))?;
    state
        .sync_manager
        .trigger_account(&args.account_id, &args.reason)
        .await
        .map_err(ApiError::from_pebble)?;
    Ok(Value::Null)
}

/// Start one long-lived sync worker for the account.
pub async fn start_sync(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    #[derive(serde::Deserialize)]
    struct Args {
        account_id: String,
        #[serde(default)]
        poll_interval_secs: Option<u64>,
    }
    let args: Args = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid start_sync args: {e}")))?;
    state
        .sync_manager
        .start_account(args.account_id.clone(), args.poll_interval_secs)
        .await
        .map_err(ApiError::from_pebble)?;
    Ok(json!(format!(
        "Sync started for account {}",
        args.account_id
    )))
}

/// Stop and remove the account's long-lived sync worker.
pub async fn stop_sync(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    #[derive(serde::Deserialize)]
    struct Args {
        account_id: String,
    }
    let args: Args = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid stop_sync args: {e}")))?;
    let _ = state.sync_manager.stop_account(&args.account_id).await;
    Ok(Value::Null)
}

/// Apply the same realtime preference intervals used by the desktop adapter.
pub async fn set_realtime_preference(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    #[derive(serde::Deserialize)]
    struct Args {
        mode: String,
    }
    let args: Args = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid set_realtime_preference args: {e}")))?;
    let interval = realtime_preference_interval(&args.mode).map_err(ApiError::from_pebble)?;
    state
        .sync_manager
        .apply_realtime_preference(interval)
        .await
        .map_err(ApiError::from_pebble)?;
    Ok(Value::Null)
}

/// Rebuild the search index from all messages currently in the store.
pub async fn reindex_search(state: AppStateRef, _args: Value) -> Result<Value, ApiError> {
    let store = state.store.clone();
    let search = state.search.clone();
    let count = tokio::task::spawn_blocking(move || indexing::do_reindex(&store, &search))
        .await
        .map_err(|e| {
            ApiError::from_pebble(pebble_core::PebbleError::Internal(format!(
                "Reindex task failed: {e}"
            )))
        })?
        .map_err(ApiError::from_pebble)?;
    Ok(json!(count))
}

pub async fn get_account_sync_range(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    #[derive(serde::Deserialize)]
    struct Args {
        account_id: String,
    }
    let args: Args = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid get_account_sync_range args: {e}")))?;
    let days = run_blocking(move || {
        if state.store.get_account(&args.account_id)?.is_none() {
            return Err(pebble_core::PebbleError::Internal(format!(
                "Account not found: {}",
                args.account_id
            )));
        }
        Ok(state
            .store
            .get_sync_state(&args.account_id)?
            .and_then(|state| state.sync_range_days))
    })
    .await?;
    Ok(json!(days))
}

pub async fn update_account_sync_range(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    #[derive(serde::Deserialize)]
    struct Args {
        account_id: String,
        days: Option<u32>,
        poll_interval_secs: Option<u64>,
    }
    let args: Args = serde_json::from_value(args).map_err(|e| {
        ApiError::BadRequest(format!("invalid update_account_sync_range args: {e}"))
    })?;
    state
        .sync_manager
        .update_account_sync_range(args.account_id, args.days, args.poll_interval_secs)
        .await?;
    Ok(Value::Null)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestState;

    #[tokio::test]
    async fn service_shutdown_joins_account_tasks_and_prevents_restart() {
        let state = TestState::new();
        state.add_account("stopping", ProviderType::Pop3);
        let (stop_tx, _) = watch::channel(false);
        let (trigger_tx, _) = mpsc::unbounded_channel();
        let task = state.runtime.tasks.spawn(std::future::pending());
        state.sync_manager.handles.lock().await.insert(
            "stopping".into(),
            SyncHandle {
                generation: 0,
                stop_tx,
                trigger_tx,
                task,
            },
        );
        state.runtime.shutdown.cancel();
        state.sync_manager.stop_all().await;
        state.runtime.tasks.close();
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            state.runtime.tasks.wait(),
        )
        .await
        .unwrap();
        assert!(state.sync_manager.handles.lock().await.is_empty());
        assert!(state
            .sync_manager
            .start_account("stopping".into(), None)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn range_change_waits_for_cancelled_worker_before_persisting_new_scope() {
        let state = TestState::new();
        state.add_account("imap", ProviderType::Imap);
        state.store.update_sync_state("imap", |sync| {
        sync.sync_range_days = Some(90);
        sync.last_sync_cursor = Some("keep-checkpoint".into());
        sync.imap = Some(json!({"host":"127.0.0.1", "port":9, "username":"test", "password":"test", "security":"plain"}));
    }).unwrap();

        struct OldWorker {
            store: Arc<Store>,
            finished: Arc<std::sync::atomic::AtomicBool>,
        }
        impl Drop for OldWorker {
            fn drop(&mut self) {
                // Simulate the old worker's final write. Without awaiting abort,
                // this could overwrite a freshly saved range.
                self.store
                    .update_sync_state("imap", |sync| sync.sync_range_days = Some(90))
                    .unwrap();
                self.finished.store(true, Ordering::SeqCst);
            }
        }
        let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let guard = OldWorker {
            store: state.store.clone(),
            finished: finished.clone(),
        };
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _guard = guard;
            ready_tx.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        ready_rx.await.unwrap();
        let (stop_tx, _) = watch::channel(false);
        let (trigger_tx, _) = mpsc::unbounded_channel();
        state.sync_manager.handles.lock().await.insert(
            "imap".into(),
            SyncHandle {
                generation: 0,
                stop_tx,
                trigger_tx,
                task,
            },
        );

        state
            .sync_manager
            .update_account_sync_range("imap".into(), Some(30), Some(0))
            .await
            .unwrap();
        assert!(finished.load(Ordering::SeqCst));
        let sync = state.store.get_sync_state("imap").unwrap().unwrap();
        assert_eq!(sync.sync_range_days, Some(30));
        assert_eq!(sync.last_sync_cursor.as_deref(), Some("keep-checkpoint"));
        assert_eq!(sync.sync_since.unwrap() % 86400, 0);
        state.sync_manager.stop_account("imap").await;
    }

    #[tokio::test]
    async fn restored_manual_preference_does_not_start_background_workers() {
        let state = TestState::new();
        state.add_account("imap", ProviderType::Imap);
        persist_poll_interval(&state.crypto, &state.store, 0).unwrap();
        let restored = Arc::new(SyncManager::new(
            state.store.clone(),
            state.search.clone(),
            state.crypto.clone(),
            state.oauth_account_locks.clone(),
            SyncSettings {
                attachments_dir: state.attachments_dir.clone(),
                interval_secs: 300,
                oauth: state.config.oauth.clone(),
                notification_labels: state.notification_labels.clone(),
                model_triage: state.model_triage.sender(),
            },
            state.runtime.clone(),
            state.ws_broadcast.clone(),
        ));
        assert_eq!(restored.preferred_poll_interval_secs(), 0);
        let mut events = state.ws_broadcast.subscribe();
        restored.resume_accounts().await;
        let event = tokio::time::timeout(std::time::Duration::from_secs(2), events.recv())
            .await
            .unwrap()
            .unwrap();
        let event: Value = serde_json::from_str(&event).unwrap();
        assert_eq!(event["type"], events::MAIL_REALTIME_STATUS);
        assert_eq!(event["account_id"], "imap");
        assert_eq!(
            event["payload"],
            json!({
                "account_id": "imap", "mode": "manual", "provider": "imap",
                "last_success_at": null, "next_retry_at": null, "message": "Manual only",
            })
        );
        assert!(restored.handles.lock().await.is_empty());
    }

    #[tokio::test]
    async fn bounded_pause_keeps_stuck_blocking_work_owned_until_it_finishes() {
        let state = TestState::new();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let task = state.runtime.tasks.spawn_blocking(move || {
            let _ = started_tx.send(());
            let _ = release_rx.blocking_recv();
        });
        started_rx.await.unwrap();
        let (stop_tx, _) = watch::channel(false);
        let (trigger_tx, _) = mpsc::unbounded_channel();
        state.sync_manager.handles.lock().await.insert(
            "stuck".into(),
            SyncHandle {
                generation: 0,
                stop_tx,
                trigger_tx,
                task,
            },
        );
        let paused = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            state
                .sync_manager
                .stop_account_gracefully_inner("stuck", std::time::Duration::from_millis(10)),
        )
        .await
        .unwrap();
        assert!(paused);
        assert!(state.sync_manager.handles.lock().await.is_empty());
        assert!(!state.runtime.tasks.is_empty());
        release_tx.send(()).unwrap();
        state.runtime.tasks.close();
        state.runtime.tasks.wait().await;
    }
}
