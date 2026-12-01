use crate::commands::encrypted_store::{
    self, encrypt_account_auth_data, load_account_auth_data, ACTIVE_TRANSLATE_CONFIG_ID,
};
use crate::commands::kanban::{
    encrypt_kanban_context_notes_for_state, load_kanban_context_notes_for_state,
    KANBAN_CONTEXT_NOTES_KEY,
};
use crate::commands::translate::{
    decrypt_config as decrypt_translate_config, encrypt_config, validate_restored_translate_config,
};
use crate::{blocking::run_blocking_core, error::ApiError, state::AppStateRef};
use pebble_core::PebbleError;
use pebble_crypto::passphrase::{
    decrypt_with_passphrase, encrypt_with_passphrase, encrypt_with_stored_passphrase,
    validate_new_passphrase, PassphraseEncryptedBlob, MIN_PASSPHRASE_CHARS,
};
use pebble_store::cloud_sync::{
    preview_backup, serialize_backup, BackupPreview, BackupSecretSummary, RestoredAuthData,
    RestoredPrivateData, RestoredSecureUserData, SettingsBackup, MAX_BACKUP_SIZE_BYTES,
    SETTINGS_BACKUP_FILENAME,
};
use pebble_webdav::WebDavClient;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 备份文件导出参数（后端 snake_case 契约，调用层已由前端转换）。
#[derive(Deserialize)]
pub struct ExportArgs {
    #[serde(default)]
    pub secret_passphrase: Option<String>,
}

#[derive(Deserialize)]
pub struct PreviewArgs {
    pub data: String,
}

#[derive(Deserialize)]
pub struct ImportArgs {
    pub data: String,
    #[serde(default)]
    pub secret_passphrase: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct AccountAuthBackup {
    account_id: String,
    provider: String,
    auth_data: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct BackupSecrets {
    #[serde(default)]
    account_auth: Vec<AccountAuthBackup>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    translate_config: Option<String>,
}

impl BackupSecrets {
    fn is_empty(&self) -> bool {
        self.account_auth.is_empty() && self.translate_config.is_none()
    }
}

fn secret_summary(secrets: &BackupSecrets) -> BackupSecretSummary {
    BackupSecretSummary {
        account_auth_count: secrets.account_auth.len(),
        has_translate_config: secrets.translate_config.is_some(),
    }
}

/// A passphrase used to create a backup, and where it came from.
#[derive(Debug, Clone, PartialEq)]
struct BackupPassphrase {
    value: String,
    /// Already saved in the auto-backup config. Such passphrases may predate
    /// the minimum-length policy and must keep working; the policy is only
    /// enforced when the user sets or changes a passphrase.
    stored: bool,
}

impl BackupPassphrase {
    fn entered(value: String) -> Self {
        Self {
            value,
            stored: false,
        }
    }

    fn stored(value: String) -> Self {
        Self {
            value,
            stored: true,
        }
    }
}

fn encrypt_backup_secrets(
    secrets: &BackupSecrets,
    passphrase: &BackupPassphrase,
) -> std::result::Result<PassphraseEncryptedBlob, PebbleError> {
    let plaintext = serde_json::to_vec(secrets)
        .map_err(|e| PebbleError::Internal(format!("Failed to serialize backup secrets: {e}")))?;
    if passphrase.stored {
        encrypt_with_stored_passphrase(&plaintext, &passphrase.value)
    } else {
        encrypt_with_passphrase(&plaintext, &passphrase.value)
    }
}

fn decrypt_backup_secrets(
    encrypted: &PassphraseEncryptedBlob,
    passphrase: &str,
) -> std::result::Result<BackupSecrets, PebbleError> {
    let plaintext = decrypt_with_passphrase(encrypted, passphrase)?;
    serde_json::from_slice(&plaintext)
        .map_err(|e| PebbleError::Validation(format!("Failed to parse backup secrets: {e}")))
}

fn collect_backup_secrets(state: &AppStateRef) -> std::result::Result<BackupSecrets, PebbleError> {
    let mut account_auth = Vec::new();
    for account in state.store.list_accounts()? {
        let Some(decrypted) = load_account_auth_data(&state.crypto, &state.store, &account.id)?
        else {
            continue;
        };
        let auth_data = serde_json::from_slice(&decrypted).map_err(|e| {
            PebbleError::Internal(format!(
                "Failed to parse decrypted auth data for {}: {e}",
                account.email
            ))
        })?;
        account_auth.push(AccountAuthBackup {
            account_id: account.id,
            provider: provider_slug(&account.provider).to_string(),
            auth_data,
        });
    }

    let translate_config = state
        .store
        .get_translate_config()?
        .map(|tc| decrypt_translate_config(state, &tc.config))
        .transpose()?;

    Ok(BackupSecrets {
        account_auth,
        translate_config,
    })
}

fn attach_encrypted_secrets(
    state: &AppStateRef,
    backup: &mut SettingsBackup,
    secret_passphrase: Option<BackupPassphrase>,
) -> std::result::Result<(), PebbleError> {
    let Some(passphrase) = secret_passphrase else {
        return Ok(());
    };
    let secrets = collect_backup_secrets(state)?;
    if secrets.is_empty() {
        return Ok(());
    }
    let encrypted = encrypt_backup_secrets(&secrets, &passphrase)?;
    backup.secret_summary = Some(secret_summary(&secrets));
    backup.encrypted_secrets = Some(serde_json::to_value(encrypted).map_err(|e| {
        PebbleError::Internal(format!("Failed to serialize encrypted backup secrets: {e}"))
    })?);
    Ok(())
}

fn decrypt_secrets_from_backup(
    backup: &SettingsBackup,
    secret_passphrase: Option<String>,
) -> std::result::Result<Option<BackupSecrets>, PebbleError> {
    let Some(value) = &backup.encrypted_secrets else {
        return Ok(None);
    };
    let Some(passphrase) = secret_passphrase else {
        return Err(PebbleError::Validation(
            "This backup contains encrypted account passwords, OAuth tokens, or API keys. Enter the backup encryption password to restore them.".to_string(),
        ));
    };
    let encrypted: PassphraseEncryptedBlob =
        serde_json::from_value(value.clone()).map_err(|e| {
            PebbleError::Validation(format!("Invalid encrypted backup secret payload: {e}"))
        })?;
    decrypt_backup_secrets(&encrypted, &passphrase).map(Some)
}

fn prepare_restored_private_data(
    state: &AppStateRef,
    backup: &SettingsBackup,
    has_kanban_context_notes: bool,
    secrets: Option<BackupSecrets>,
) -> std::result::Result<RestoredPrivateData, PebbleError> {
    let mut private_data = RestoredPrivateData::default();

    if has_kanban_context_notes {
        private_data.secure_user_data.push(RestoredSecureUserData {
            key: KANBAN_CONTEXT_NOTES_KEY.to_string(),
            encrypted: encrypt_kanban_context_notes_for_state(
                state,
                backup.kanban_context_notes.clone(),
            )?,
        });
    }

    let Some(secrets) = secrets else {
        return Ok(private_data);
    };

    for account in secrets.account_auth {
        let auth_bytes = serde_json::to_vec(&account.auth_data).map_err(|e| {
            PebbleError::Internal(format!(
                "Failed to serialize restored auth data for account {}: {e}",
                account.account_id
            ))
        })?;
        let encrypted = encrypt_account_auth_data(&state.crypto, &account.account_id, &auth_bytes)?;
        private_data.auth_data.push(RestoredAuthData {
            account_id: account.account_id,
            provider: account.provider,
            encrypted,
        });
    }

    // The translate config is restored only from the passphrase-encrypted
    // secrets. The plaintext section of the backup is unauthenticated, so it
    // may only contribute the harmless `is_enabled` flag; the provider type is
    // derived from the authenticated config itself.
    if let Some(secret_config) = secrets.translate_config {
        let (provider_type, normalized) = validate_restored_translate_config(&secret_config)?;
        let now = pebble_core::now_timestamp();
        private_data.translate_config = Some(pebble_core::TranslateConfig {
            id: ACTIVE_TRANSLATE_CONFIG_ID.to_string(),
            provider_type,
            config: encrypt_config(state, &normalized)?,
            is_enabled: backup
                .translate_config
                .as_ref()
                .map(|config| config.is_enabled)
                .unwrap_or(true),
            created_at: now,
            updated_at: now,
        });
    }

    Ok(private_data)
}

fn provider_slug(provider: &pebble_core::ProviderType) -> &'static str {
    match provider {
        pebble_core::ProviderType::Imap => "imap",
        pebble_core::ProviderType::Pop3 => "pop3",
        pebble_core::ProviderType::Gmail => "gmail",
        pebble_core::ProviderType::Outlook => "outlook",
    }
}

fn build_backup_data(
    state: &AppStateRef,
    secret_passphrase: Option<BackupPassphrase>,
) -> std::result::Result<Vec<u8>, PebbleError> {
    let exported = state.store.export_settings()?;
    let mut backup: SettingsBackup = serde_json::from_slice(&exported)
        .map_err(|e| PebbleError::Internal(format!("Failed to build backup payload: {e}")))?;
    backup.kanban_context_notes = load_kanban_context_notes_for_state(state)?;
    attach_encrypted_secrets(state, &mut backup, secret_passphrase)?;
    serialize_backup(&backup)
}

fn restore_backup_data(
    state: &AppStateRef,
    data: &[u8],
    secret_passphrase: Option<String>,
) -> std::result::Result<String, PebbleError> {
    // Re-validate before import; `import_settings` enforces size + version too.
    let _ = preview_backup(data)?;
    let backup_value: serde_json::Value = serde_json::from_slice(data)
        .map_err(|e| PebbleError::Validation(format!("Failed to parse backup: {e}")))?;
    let has_kanban_context_notes = backup_value.get("kanban_context_notes").is_some();
    let backup: SettingsBackup = serde_json::from_value(backup_value)
        .map_err(|e| PebbleError::Validation(format!("Failed to parse backup: {e}")))?;
    let backup_secrets = decrypt_secrets_from_backup(&backup, secret_passphrase)?;
    let restored_secrets = backup_secrets.is_some();
    let private_data =
        prepare_restored_private_data(state, &backup, has_kanban_context_notes, backup_secrets)?;
    state
        .store
        .import_settings_with_private_data(data, private_data)?;
    if restored_secrets {
        return Ok(
            "Settings backup restored with saved credentials. Existing OAuth connections and mailboxes with local data were preserved."
                .to_string(),
        );
    }
    Ok("Settings backup restored. Reconnect accounts to continue syncing.".to_string())
}

pub async fn export_backup_file(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    let args: ExportArgs = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid export_backup args: {e}")))?;
    let data = run_blocking_core(move || {
        let passphrase = resolve_secret_passphrase(&state, args.secret_passphrase)?;
        build_backup_data(&state, passphrase)
    })
    .await?;
    let text = String::from_utf8(data)
        .map_err(|e| PebbleError::Internal(format!("Backup JSON was not valid UTF-8: {e}")))?;
    Ok(Value::String(text))
}

pub async fn preview_backup_file(_state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    let args: PreviewArgs = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid preview_backup args: {e}")))?;
    let preview: BackupPreview =
        run_blocking_core(move || preview_backup(args.data.as_bytes())).await?;
    serde_json::to_value(preview).map_err(ApiError::from_serialize)
}

pub async fn import_backup_file(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    let args: ImportArgs = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid import_backup args: {e}")))?;
    let message = run_blocking_core(move || {
        restore_backup_data(&state, args.data.as_bytes(), args.secret_passphrase)
    })
    .await?;
    Ok(Value::String(message))
}

/// WebDAV 连接凭据（后端 snake_case 契约，调用层已由前端转换）。
#[derive(Deserialize)]
pub struct WebdavCredentialsArgs {
    pub url: String,
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub secret_passphrase: Option<String>,
}

fn webdav_client(
    url: String,
    username: String,
    password: String,
) -> Result<WebDavClient, PebbleError> {
    Ok(WebDavClient::new(url, username, password)?.with_max_download_bytes(MAX_BACKUP_SIZE_BYTES))
}

fn resolve_webdav_password(
    state: &AppStateRef,
    url: &str,
    username: &str,
    password: String,
) -> std::result::Result<String, PebbleError> {
    if !password.is_empty() {
        return Ok(password);
    }
    let stored = load_config(state)?;
    Ok(stored
        .filter(|config| config.url == url && config.username == username)
        .map(|config| config.password)
        .unwrap_or_default())
}

/// A blank backup passphrase from the UI means "use the saved one".
fn resolve_secret_passphrase(
    state: &AppStateRef,
    passphrase: Option<String>,
) -> std::result::Result<Option<BackupPassphrase>, PebbleError> {
    match passphrase {
        Some(value) if value.trim().is_empty() => {
            let stored = load_config(state)?
                .and_then(|config| config.secret_passphrase)
                .filter(|stored| !stored.trim().is_empty());
            Ok(Some(match stored {
                Some(stored) => BackupPassphrase::stored(stored),
                None => BackupPassphrase::entered(value),
            }))
        }
        other => Ok(other.map(BackupPassphrase::entered)),
    }
}

const AUTO_BACKUP_CONFIG_KEY: &str = "auto-backup-config";
const AUTO_BACKUP_CHECK_INTERVAL_SECS: u64 = 60;
const SUPPORTED_AUTO_BACKUP_INTERVAL_MINUTES: &[u64] = &[30, 60, 180, 360, 720, 1440];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoBackupConfig {
    pub url: String,
    pub username: String,
    pub password: String,
    pub secret_passphrase: Option<String>,
    pub interval_minutes: u64,
    pub enabled: bool,
}

fn auto_backup_interval_duration(
    interval_minutes: u64,
) -> std::result::Result<std::time::Duration, PebbleError> {
    if !SUPPORTED_AUTO_BACKUP_INTERVAL_MINUTES.contains(&interval_minutes) {
        return Err(PebbleError::Internal(format!(
            "Unsupported auto-backup interval: {interval_minutes} minutes"
        )));
    }
    let seconds = interval_minutes
        .checked_mul(60)
        .ok_or_else(|| PebbleError::Internal("Auto-backup interval is too large".to_string()))?;
    Ok(std::time::Duration::from_secs(seconds))
}

/// What the webview sees of the stored auto-backup configuration: secrets are
/// never returned, only whether they are set.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct AutoBackupConfigView {
    pub url: String,
    pub username: String,
    pub has_password: bool,
    pub has_secret_passphrase: bool,
    /// The stored passphrase predates the minimum-length policy. Backups keep
    /// working; the UI only suggests updating it.
    pub secret_passphrase_is_weak: bool,
    pub interval_minutes: u64,
    pub enabled: bool,
}

impl From<&AutoBackupConfig> for AutoBackupConfigView {
    fn from(config: &AutoBackupConfig) -> Self {
        Self {
            url: config.url.clone(),
            username: config.username.clone(),
            has_password: !config.password.is_empty(),
            has_secret_passphrase: config
                .secret_passphrase
                .as_deref()
                .is_some_and(|passphrase| !passphrase.trim().is_empty()),
            secret_passphrase_is_weak: config.secret_passphrase.as_deref().is_some_and(
                |passphrase| {
                    !passphrase.trim().is_empty()
                        && passphrase.trim().chars().count() < MIN_PASSPHRASE_CHARS
                },
            ),
            interval_minutes: config.interval_minutes,
            enabled: config.enabled,
        }
    }
}

/// Merge an auto-backup config submitted by the webview with the stored one.
///
/// * A blank password keeps the stored password, but only when the URL and
///   username are unchanged (the secret must never follow a new server).
/// * `secret_passphrase: None` disables secret backup; `Some("")` keeps the
///   stored passphrase; any other value must satisfy the passphrase policy.
fn merge_auto_backup_config(
    mut submitted: AutoBackupConfig,
    stored: Option<AutoBackupConfig>,
) -> std::result::Result<AutoBackupConfig, PebbleError> {
    let stored = stored.as_ref();
    if submitted.password.is_empty() {
        if let Some(stored) = stored
            .filter(|stored| stored.url == submitted.url && stored.username == submitted.username)
        {
            submitted.password = stored.password.clone();
        }
    }
    submitted.secret_passphrase = match submitted.secret_passphrase.take() {
        None => None,
        Some(passphrase) if passphrase.trim().is_empty() => {
            let stored_passphrase = stored
                .and_then(|stored| stored.secret_passphrase.clone())
                .filter(|stored| !stored.trim().is_empty());
            Some(stored_passphrase.ok_or_else(|| {
                PebbleError::Validation(
                    "Enter a backup encryption password before including secrets".to_string(),
                )
            })?)
        }
        Some(passphrase) => {
            validate_new_passphrase(&passphrase)?;
            Some(passphrase)
        }
    };
    Ok(submitted)
}

fn new_client(
    state: &AppStateRef,
    args: &WebdavCredentialsArgs,
) -> Result<WebDavClient, PebbleError> {
    let password =
        resolve_webdav_password(state, &args.url, &args.username, args.password.clone())?;
    webdav_client(args.url.clone(), args.username.clone(), password)
}

pub async fn test_webdav_connection(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    let args: WebdavCredentialsArgs = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid args: {e}")))?;
    let client = run_blocking_core(move || new_client(&state, &args)).await?;
    client.test_connection().await?;
    Ok(Value::String("Connection successful".into()))
}

pub async fn backup_to_webdav(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    let args: WebdavCredentialsArgs = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid args: {e}")))?;
    let (client, data) = run_blocking_core(move || {
        let client = new_client(&state, &args)?;
        let passphrase = resolve_secret_passphrase(&state, args.secret_passphrase)?;
        Ok((client, build_backup_data(&state, passphrase)?))
    })
    .await?;
    client.upload(SETTINGS_BACKUP_FILENAME, &data).await?;
    Ok(Value::String(
        "Settings backup completed successfully".into(),
    ))
}

pub async fn preview_webdav_backup(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    let args: WebdavCredentialsArgs = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid args: {e}")))?;
    let client = run_blocking_core(move || new_client(&state, &args)).await?;
    let data = client.download(SETTINGS_BACKUP_FILENAME).await?;
    let preview: BackupPreview = run_blocking_core(move || preview_backup(&data)).await?;
    serde_json::to_value(preview).map_err(ApiError::from_serialize)
}

pub async fn restore_from_webdav(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    let args: WebdavCredentialsArgs = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid args: {e}")))?;
    let (client, passphrase) = run_blocking_core({
        let state = state.clone();
        move || {
            Ok((
                new_client(&state, &args)?,
                resolve_secret_passphrase(&state, args.secret_passphrase)?.map(|p| p.value),
            ))
        }
    })
    .await?;
    let data = client.download(SETTINGS_BACKUP_FILENAME).await?;
    let message = run_blocking_core(move || restore_backup_data(&state, &data, passphrase)).await?;
    Ok(Value::String(message))
}

pub async fn save_auto_backup_config(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    let config: AutoBackupConfig =
        serde_json::from_value(args.get("config").cloned().unwrap_or(Value::Null))
            .map_err(|e| ApiError::BadRequest(format!("invalid args: {e}")))?;
    auto_backup_interval_duration(config.interval_minutes)?;
    run_blocking_core(move || {
        let stored = load_config(&state).ok().flatten();
        let config = merge_auto_backup_config(config, stored)?;
        let json = serde_json::to_vec(&config)
            .map_err(|e| PebbleError::Internal(format!("Failed to serialize config: {e}")))?;
        encrypted_store::store_secure_user_data(
            &state.crypto,
            &state.store,
            AUTO_BACKUP_CONFIG_KEY,
            &json,
        )
    })
    .await?;
    Ok(Value::Null)
}

pub async fn load_auto_backup_config(state: AppStateRef, _args: Value) -> Result<Value, ApiError> {
    let config = run_blocking_core(move || {
        Ok(load_config(&state)?
            .as_ref()
            .map(AutoBackupConfigView::from))
    })
    .await?;
    serde_json::to_value(config).map_err(ApiError::from_serialize)
}

pub async fn delete_auto_backup_config(
    state: AppStateRef,
    _args: Value,
) -> Result<Value, ApiError> {
    run_blocking_core(move || state.store.delete_secure_user_data(AUTO_BACKUP_CONFIG_KEY)).await?;
    Ok(Value::Null)
}
fn load_config(state: &AppStateRef) -> Result<Option<AutoBackupConfig>, PebbleError> {
    let Some(plaintext) = encrypted_store::load_secure_user_data(
        &state.crypto,
        &state.store,
        AUTO_BACKUP_CONFIG_KEY,
    )?
    else {
        return Ok(None);
    };
    let config: AutoBackupConfig = serde_json::from_slice(&plaintext)
        .map_err(|e| PebbleError::Internal(format!("Failed to deserialize config: {e}")))?;
    auto_backup_interval_duration(config.interval_minutes)?;
    Ok(Some(config))
}

/// Auto-backup worker. The 60-second timer only checks whether the configured
/// interval has elapsed; it does not perform a backup on every check.
pub async fn run_auto_backup_worker(state: AppStateRef) {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(
        AUTO_BACKUP_CHECK_INTERVAL_SECS,
    ));
    let mut last_backup_at: Option<std::time::Instant> = None;

    loop {
        tokio::select! {
            biased;
            _ = state.runtime.shutdown.cancelled() => return,
            _ = interval.tick() => {}
        }

        let config = match run_blocking_core({
            let state = state.clone();
            move || load_config(&state)
        })
        .await
        {
            Ok(Some(config)) if config.enabled => config,
            Ok(_) => continue,
            Err(error) => {
                tracing::warn!("[auto-backup] invalid stored config; backup disabled: {error}");
                continue;
            }
        };
        let backup_interval = match auto_backup_interval_duration(config.interval_minutes) {
            Ok(interval) => interval,
            Err(error) => {
                tracing::warn!("[auto-backup] invalid interval; backup disabled: {error}");
                continue;
            }
        };
        if last_backup_at.is_some_and(|last| last.elapsed() < backup_interval) {
            continue;
        }

        tracing::info!("[auto-backup] starting scheduled WebDAV backup");
        match run_backup_once(&state, &config).await {
            Ok(()) => {
                last_backup_at = Some(std::time::Instant::now());
                tracing::info!("[auto-backup] backup completed successfully");
                let _ = state.ws_broadcast.send(
                    serde_json::json!({
                        "type": "cloud-sync:auto-backup-complete",
                        "payload": serde_json::Value::Null,
                    })
                    .to_string(),
                );
            }
            Err(error) => tracing::warn!("[auto-backup] backup failed: {error}"),
        }
    }
}

async fn run_backup_once(
    state: &AppStateRef,
    config: &AutoBackupConfig,
) -> Result<(), PebbleError> {
    let state_for_backup = state.clone();
    let passphrase = config
        .secret_passphrase
        .clone()
        .map(BackupPassphrase::stored);
    let data = run_blocking_core(move || build_backup_data(&state_for_backup, passphrase)).await?;
    let client = webdav_client(
        config.url.clone(),
        config.username.clone(),
        config.password.clone(),
    )?;
    client.upload(SETTINGS_BACKUP_FILENAME, &data).await?;
    Ok(())
}
