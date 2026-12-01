use crate::account_colors::default_account_color;
use pebble_core::{
    new_id, now_timestamp, Account, HttpProxyConfig, OAuthTokens, PebbleError, ProviderType,
};
use pebble_crypto::CryptoService;
use pebble_mail::gmail_sync::TokenRefresher;
use pebble_oauth::{build_http_client, OAuthConfig, OAuthManager, OAuthNetworkConfig};
use pebble_store::Store;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

use crate::blocking::run_blocking;
use crate::commands::encrypted_store::{load_account_auth_data, store_account_auth_data};
use crate::commands::network::{
    account_proxy_setting_from_parts, get_global_proxy_raw, normalize_account_proxy_setting,
    proxy_config_from_parts, resolve_effective_proxy_setting, AccountProxyMode,
    AccountProxySetting,
};
use crate::error::ApiError;
use crate::state::{AppState, AppStateRef, OAuthAccountLockRegistry};

#[derive(Deserialize)]
struct AccountProxyArgs {
    account_id: String,
}

#[derive(Deserialize)]
struct UpdateOAuthProxyArgs {
    account_id: String,
    #[serde(default)]
    proxy_host: Option<String>,
    #[serde(default)]
    proxy_port: Option<u16>,
}

#[derive(Deserialize)]
struct UpdateOAuthProxySettingArgs {
    account_id: String,
    mode: AccountProxyMode,
    #[serde(default)]
    proxy_host: Option<String>,
    #[serde(default)]
    proxy_port: Option<u16>,
}

pub(crate) async fn oauth_account_lock(
    registry: &OAuthAccountLockRegistry,
    account_id: &str,
) -> Arc<tokio::sync::Mutex<()>> {
    let mut locks = registry.lock().await;
    Arc::clone(
        locks
            .entry(account_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
    )
}

fn provider_slug(provider: &ProviderType) -> &'static str {
    match provider {
        ProviderType::Imap => "imap",
        ProviderType::Pop3 => "pop3",
        ProviderType::Gmail => "gmail",
        ProviderType::Outlook => "outlook",
    }
}

fn ensure_oauth_account_provider(state: &AppState, account_id: &str) -> Result<(), PebbleError> {
    let account = state
        .store
        .get_account(account_id)?
        .ok_or_else(|| PebbleError::Internal(format!("Account not found: {account_id}")))?;
    if matches!(
        account.provider,
        ProviderType::Gmail | ProviderType::Outlook
    ) {
        Ok(())
    } else {
        Err(PebbleError::UnsupportedProvider(
            provider_slug(&account.provider).to_string(),
        ))
    }
}

fn persist_oauth_tokens(
    state: &AppState,
    account_id: &str,
    tokens: &OAuthTokens,
) -> Result<(), PebbleError> {
    persist_oauth_tokens_raw(&state.crypto, &state.store, account_id, tokens)
}

fn persist_oauth_tokens_raw(
    crypto: &CryptoService,
    store: &Store,
    account_id: &str,
    tokens: &OAuthTokens,
) -> Result<(), PebbleError> {
    let (proxy_mode, proxy) = read_stored_oauth_auth_data_raw(crypto, store, account_id)?
        .map(|stored| (stored.proxy_mode, stored.proxy))
        .unwrap_or((AccountProxyMode::Inherit, None));
    let stored =
        StoredOAuthAuthData::from_tokens_with_proxy_mode(tokens.clone(), proxy_mode, proxy);
    persist_stored_oauth_auth_data_raw(crypto, store, account_id, &stored)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StoredOAuthAuthData {
    access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires_at: Option<i64>,
    #[serde(default)]
    scopes: Vec<String>,
    #[serde(
        default,
        skip_serializing_if = "crate::commands::network::is_inherit_proxy_mode"
    )]
    proxy_mode: AccountProxyMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    proxy: Option<HttpProxyConfig>,
}

impl StoredOAuthAuthData {
    pub(crate) fn from_tokens(tokens: OAuthTokens, proxy: Option<HttpProxyConfig>) -> Self {
        let proxy_mode = if proxy.is_some() {
            AccountProxyMode::Custom
        } else {
            AccountProxyMode::Inherit
        };
        Self::from_tokens_with_proxy_mode(tokens, proxy_mode, proxy)
    }

    fn from_tokens_with_proxy_mode(
        tokens: OAuthTokens,
        proxy_mode: AccountProxyMode,
        proxy: Option<HttpProxyConfig>,
    ) -> Self {
        Self {
            access_token: tokens.access_token,
            refresh_token: tokens.refresh_token,
            expires_at: tokens.expires_at,
            scopes: tokens.scopes,
            proxy_mode,
            proxy,
        }
    }

    fn with_proxy_setting(mut self, setting: AccountProxySetting) -> Self {
        self.proxy_mode = setting.mode;
        self.proxy = setting.proxy;
        self
    }

    fn tokens(&self) -> OAuthTokens {
        OAuthTokens {
            access_token: self.access_token.clone(),
            refresh_token: self.refresh_token.clone(),
            expires_at: self.expires_at,
            scopes: self.scopes.clone(),
        }
    }
}

fn decode_stored_oauth_auth_data(bytes: &[u8]) -> Result<StoredOAuthAuthData, PebbleError> {
    serde_json::from_slice(bytes)
        .map_err(|e| PebbleError::Internal(format!("Failed to parse OAuth auth data: {e}")))
}

pub(crate) fn persist_stored_oauth_auth_data_raw(
    crypto: &CryptoService,
    store: &Store,
    account_id: &str,
    stored: &StoredOAuthAuthData,
) -> Result<(), PebbleError> {
    let config_bytes = serde_json::to_vec(stored)
        .map_err(|e| PebbleError::Internal(format!("Failed to serialize OAuth auth data: {e}")))?;
    store_account_auth_data(crypto, store, account_id, &config_bytes)
}

fn read_stored_oauth_auth_data_raw(
    crypto: &CryptoService,
    store: &Store,
    account_id: &str,
) -> Result<Option<StoredOAuthAuthData>, PebbleError> {
    let Some(decrypted) = load_account_auth_data(crypto, store, account_id)? else {
        return Ok(None);
    };
    decode_stored_oauth_auth_data(&decrypted).map(Some)
}

fn effective_oauth_proxy(
    crypto: &CryptoService,
    store: &Store,
    stored: &StoredOAuthAuthData,
) -> Result<Option<HttpProxyConfig>, PebbleError> {
    let global_proxy = get_global_proxy_raw(crypto, store)?;
    Ok(resolve_effective_proxy_setting(
        stored.proxy_mode,
        stored.proxy.clone(),
        global_proxy,
    ))
}

pub(crate) struct DecodedOAuthTokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub expires_at: Option<i64>,
    pub proxy: Option<HttpProxyConfig>,
}

pub(crate) struct ResolvedOAuthAuth {
    pub tokens: OAuthTokens,
    pub proxy: Option<HttpProxyConfig>,
}

pub(crate) fn decode_oauth_account_tokens_raw(
    crypto: &CryptoService,
    store: &Store,
    account_id: &str,
) -> Result<DecodedOAuthTokens, PebbleError> {
    let stored = read_stored_oauth_auth_data_raw(crypto, store, account_id)?
        .ok_or_else(|| PebbleError::Internal(format!("No auth data for account {account_id}")))?;
    let proxy = effective_oauth_proxy(crypto, store, &stored)?;
    Ok(DecodedOAuthTokens {
        access_token: stored.access_token,
        refresh_token: stored.refresh_token,
        expires_at: stored.expires_at,
        proxy,
    })
}

pub(crate) fn build_oauth_token_refresher(
    oauth_config: OAuthConfig,
    refresh_token: Option<String>,
    fallback_access_token: String,
    crypto: Arc<CryptoService>,
    store: Arc<Store>,
    account_locks: OAuthAccountLockRegistry,
    account_id: String,
) -> TokenRefresher {
    match refresh_token {
        Some(initial_rt) => Box::new(move || {
            let config = oauth_config.clone();
            let crypto = Arc::clone(&crypto);
            let store = Arc::clone(&store);
            let account_locks = Arc::clone(&account_locks);
            let account_id = account_id.clone();
            let initial_rt = initial_rt.clone();
            Box::pin(async move {
                let account_lock = oauth_account_lock(&account_locks, &account_id).await;
                let _account_guard = account_lock.lock().await;
                let (rt, network) = match load_account_auth_data(&crypto, &store, &account_id)? {
                    Some(decrypted) => {
                        let stored = decode_stored_oauth_auth_data(&decrypted)?;
                        let effective_proxy = effective_oauth_proxy(&crypto, &store, &stored)?;
                        (
                            stored.refresh_token.clone().unwrap_or(initial_rt),
                            OAuthNetworkConfig {
                                proxy: effective_proxy,
                            },
                        )
                    }
                    None => {
                        let effective_proxy = get_global_proxy_raw(&crypto, &store)?;
                        (
                            initial_rt,
                            OAuthNetworkConfig {
                                proxy: effective_proxy,
                            },
                        )
                    }
                };

                let manager = OAuthManager::new_with_network(config, network);
                let token_pair = manager
                    .refresh_token(&rt)
                    .await
                    .map_err(|e| PebbleError::OAuth(format!("Token refresh failed: {e}")))?;
                let tokens = OAuthTokens {
                    access_token: token_pair.access_token.clone(),
                    refresh_token: token_pair.refresh_token.clone().or(Some(rt)),
                    expires_at: token_pair.expires_at,
                    scopes: token_pair.scopes.clone(),
                };
                persist_oauth_tokens_raw(&crypto, &store, &account_id, &tokens)?;
                Ok((token_pair.access_token, token_pair.expires_at))
            })
        }),
        None => Box::new(move || {
            let token = fallback_access_token.clone();
            Box::pin(async move { Ok((token, None)) })
        }),
    }
}

pub(crate) async fn ensure_account_oauth_auth(
    state: &AppState,
    account_id: &str,
    provider: &str,
) -> Result<ResolvedOAuthAuth, PebbleError> {
    let account_lock = oauth_account_lock(&state.oauth_account_locks, account_id).await;
    let _account_guard = account_lock.lock().await;
    let stored = read_stored_oauth_auth_data_raw(&state.crypto, &state.store, account_id)?
        .ok_or_else(|| {
            PebbleError::Internal(format!("No auth data found for account {account_id}"))
        })?;
    let proxy = effective_oauth_proxy(&state.crypto, &state.store, &stored)?;
    let network = OAuthNetworkConfig {
        proxy: proxy.clone(),
    };
    let mut tokens = stored.tokens();

    let needs_refresh = tokens.refresh_token.is_some()
        && tokens
            .expires_at
            .map(|exp| exp - now_timestamp() < 300)
            .unwrap_or(false);

    if needs_refresh {
        let refresh_token = tokens.refresh_token.clone().unwrap_or_default();
        let manager = OAuthManager::new_with_network(
            state
                .config
                .oauth
                .for_provider(&provider.to_ascii_lowercase())?,
            network,
        );
        let token_pair = manager
            .refresh_token(&refresh_token)
            .await
            .map_err(|e| PebbleError::OAuth(format!("Token refresh failed: {e}")))?;

        tokens = OAuthTokens {
            access_token: token_pair.access_token,
            refresh_token: token_pair.refresh_token.or(Some(refresh_token)),
            expires_at: token_pair.expires_at,
            scopes: token_pair.scopes,
        };
        persist_oauth_tokens(state, account_id, &tokens)?;
    }

    Ok(ResolvedOAuthAuth { tokens, proxy })
}

fn get_oauth_account_proxy_setting_raw(
    state: &AppState,
    account_id: &str,
) -> Result<AccountProxySetting, PebbleError> {
    ensure_oauth_account_provider(state, account_id)?;
    let stored = read_stored_oauth_auth_data_raw(&state.crypto, &state.store, account_id)?
        .ok_or_else(|| {
            PebbleError::Internal(format!("No auth data found for account {account_id}"))
        })?;
    Ok(normalize_account_proxy_setting(
        stored.proxy_mode,
        stored.proxy,
    ))
}

fn update_oauth_account_proxy_setting_raw(
    state: &AppState,
    account_id: &str,
    mode: AccountProxyMode,
    proxy_host: Option<String>,
    proxy_port: Option<u16>,
) -> Result<(), PebbleError> {
    ensure_oauth_account_provider(state, account_id)?;
    let setting = account_proxy_setting_from_parts(mode, proxy_host, proxy_port, "OAuth proxy")?;
    let stored = read_stored_oauth_auth_data_raw(&state.crypto, &state.store, account_id)?
        .ok_or_else(|| {
            PebbleError::Internal(format!("No auth data found for account {account_id}"))
        })?
        .with_proxy_setting(setting);
    persist_stored_oauth_auth_data_raw(&state.crypto, &state.store, account_id, &stored)
}

pub async fn get_oauth_account_proxy(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    let args: AccountProxyArgs = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid get_oauth_account_proxy args: {e}")))?;
    let account_id = args.account_id;
    let setting =
        run_blocking(move || get_oauth_account_proxy_setting_raw(&state, &account_id)).await?;
    serde_json::to_value(setting.proxy).map_err(ApiError::from_serialize)
}

pub async fn get_oauth_account_proxy_setting(
    state: AppStateRef,
    args: Value,
) -> Result<Value, ApiError> {
    let args: AccountProxyArgs = serde_json::from_value(args).map_err(|e| {
        ApiError::BadRequest(format!("invalid get_oauth_account_proxy_setting args: {e}"))
    })?;
    let account_id = args.account_id;
    let setting =
        run_blocking(move || get_oauth_account_proxy_setting_raw(&state, &account_id)).await?;
    serde_json::to_value(setting).map_err(ApiError::from_serialize)
}

pub async fn update_oauth_account_proxy(
    state: AppStateRef,
    args: Value,
) -> Result<Value, ApiError> {
    let args: UpdateOAuthProxyArgs = serde_json::from_value(args).map_err(|e| {
        ApiError::BadRequest(format!("invalid update_oauth_account_proxy args: {e}"))
    })?;
    let proxy = proxy_config_from_parts(args.proxy_host, args.proxy_port, "OAuth proxy")
        .map_err(ApiError::from_pebble)?;
    let (mode, proxy_host, proxy_port) = match proxy {
        Some(proxy) => (AccountProxyMode::Custom, Some(proxy.host), Some(proxy.port)),
        None => (AccountProxyMode::Inherit, None, None),
    };
    update_oauth_account_proxy_setting_value(state, args.account_id, mode, proxy_host, proxy_port)
        .await?;
    Ok(Value::Null)
}

pub async fn update_oauth_account_proxy_setting(
    state: AppStateRef,
    args: Value,
) -> Result<Value, ApiError> {
    let args: UpdateOAuthProxySettingArgs = serde_json::from_value(args).map_err(|e| {
        ApiError::BadRequest(format!(
            "invalid update_oauth_account_proxy_setting args: {e}"
        ))
    })?;
    update_oauth_account_proxy_setting_value(
        state,
        args.account_id,
        args.mode,
        args.proxy_host,
        args.proxy_port,
    )
    .await?;
    Ok(Value::Null)
}

async fn update_oauth_account_proxy_setting_value(
    state: AppStateRef,
    account_id: String,
    mode: AccountProxyMode,
    proxy_host: Option<String>,
    proxy_port: Option<u16>,
) -> Result<(), ApiError> {
    let account_lock = oauth_account_lock(&state.oauth_account_locks, &account_id).await;
    let _account_guard = account_lock.lock().await;
    run_blocking(move || {
        update_oauth_account_proxy_setting_raw(&state, &account_id, mode, proxy_host, proxy_port)
    })
    .await
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct OAuthIdentityPreview {
    pub account_id: String,
    pub previous_email: String,
    pub identity: pebble_core::OAuthMailboxIdentity,
}

async fn inspect_oauth_identity(
    state: &AppState,
    account_id: &str,
    expected: Option<&OAuthIdentityPreview>,
) -> Result<OAuthIdentityPreview, PebbleError> {
    ensure_oauth_account_provider(state, account_id)?;
    let account = state
        .store
        .get_account(account_id)?
        .ok_or_else(|| PebbleError::Validation("Account not found".into()))?;
    // Refresh before taking the lock: ensure_account_oauth_auth acquires this same lock.
    ensure_account_oauth_auth(state, account_id, provider_slug(&account.provider)).await?;
    let lock = oauth_account_lock(&state.oauth_account_locks, account_id).await;
    let _guard = lock.lock().await;
    let account = state
        .store
        .get_account(account_id)?
        .ok_or_else(|| PebbleError::Validation("Account not found".into()))?;
    let stored = read_stored_oauth_auth_data_raw(&state.crypto, &state.store, account_id)?
        .ok_or_else(|| PebbleError::Auth("Account authorization is missing".into()))?;
    let auth = ResolvedOAuthAuth {
        tokens: stored.tokens(),
        proxy: effective_oauth_proxy(&state.crypto, &state.store, &stored)?,
    };
    let identity = fetch_mailbox_identity(state, provider_slug(&account.provider), &auth).await?;
    if let Some(expected) = expected {
        if expected.account_id != account_id
            || expected.previous_email != account.email
            || expected.identity.subject != identity.subject
            || expected.identity.email != identity.email
        {
            return Err(PebbleError::Validation(
                "Mailbox details changed since the preview. Verify the mailbox again.".into(),
            ));
        }
        state
            .store
            .apply_verified_oauth_identity(account_id, &account.email, &identity, true)?;
    }
    Ok(OAuthIdentityPreview {
        account_id: account_id.into(),
        previous_email: account.email,
        identity,
    })
}

pub async fn preview_oauth_identity(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    let args: AccountProxyArgs = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid preview_oauth_identity args: {e}")))?;
    let preview = inspect_oauth_identity(&state, &args.account_id, None).await?;
    serde_json::to_value(preview).map_err(ApiError::from_serialize)
}

pub async fn apply_oauth_identity(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    #[derive(Deserialize)]
    struct Args {
        preview: OAuthIdentityPreview,
    }
    let args: Args = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid apply_oauth_identity args: {e}")))?;
    inspect_oauth_identity(&state, &args.preview.account_id, Some(&args.preview)).await?;
    let account = state
        .store
        .get_account(&args.preview.account_id)?
        .ok_or_else(|| PebbleError::Validation("Account not found".into()))?;
    serde_json::to_value(account).map_err(ApiError::from_serialize)
}

fn non_empty_json_string<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value[field]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn parse_userinfo(
    provider: &str,
    response: &serde_json::Value,
) -> Result<(String, String), PebbleError> {
    let provider = provider.to_lowercase();
    let email = match provider.as_str() {
        "gmail" => non_empty_json_string(response, "email"),
        "outlook" => non_empty_json_string(response, "mail")
            .or_else(|| non_empty_json_string(response, "userPrincipalName")),
        _ => return Err(PebbleError::UnsupportedProvider(provider)),
    }
    .ok_or_else(|| {
        PebbleError::OAuth(format!(
            "{provider} user profile did not include a mailbox address"
        ))
    })?;

    let name = match provider.as_str() {
        "outlook" => non_empty_json_string(response, "displayName")
            .or_else(|| non_empty_json_string(response, "name")),
        _ => non_empty_json_string(response, "name")
            .or_else(|| non_empty_json_string(response, "displayName")),
    }
    .unwrap_or_default();

    Ok((email.to_string(), name.to_string()))
}

fn parse_mailbox_identity(
    provider: &str,
    profile: &serde_json::Value,
) -> Result<pebble_core::OAuthMailboxIdentity, PebbleError> {
    let subject = non_empty_json_string(profile, "id").ok_or_else(|| {
        PebbleError::Validation("The provider did not return a stable mailbox identity".into())
    })?;
    // A UPN may be an external login. It is not sufficient for sending or repairing a mailbox.
    let (email_field, _name_field) = match provider {
        "outlook" => ("mail", "displayName"),
        "gmail" => ("email", "name"),
        _ => return Err(PebbleError::UnsupportedProvider(provider.into())),
    };
    let email = non_empty_json_string(profile, email_field).ok_or_else(|| {
        PebbleError::Validation("The provider could not confirm the actual mailbox address. The saved account was not changed.".into())
    })?;
    if provider == "gmail"
        && profile
            .get("verified_email")
            .and_then(serde_json::Value::as_bool)
            == Some(false)
    {
        return Err(PebbleError::Validation(
            "The mailbox address is not verified".into(),
        ));
    }
    let (_, parsed_name) = parse_userinfo(provider, profile)?;
    let identity = pebble_core::OAuthMailboxIdentity {
        subject: format!("{provider}:{subject}"),
        email: email.to_owned(),
        display_name: (!parsed_name.is_empty()).then_some(parsed_name),
    };
    pebble_mail::sender::sender_mailbox(&pebble_core::EmailAddress {
        name: identity.display_name.clone(),
        address: identity.email.clone(),
    })?;
    Ok(identity)
}

pub(crate) async fn fetch_mailbox_identity(
    state: &AppState,
    provider: &str,
    auth: &ResolvedOAuthAuth,
) -> Result<pebble_core::OAuthMailboxIdentity, PebbleError> {
    let default_url = match provider {
        "gmail" => "https://www.googleapis.com/oauth2/v2/userinfo",
        "outlook" => {
            "https://graph.microsoft.com/v1.0/me?$select=id,mail,userPrincipalName,displayName"
        }
        _ => return Err(PebbleError::UnsupportedProvider(provider.into())),
    };
    let url = state
        .config
        .oauth
        .provider_url(provider, "userinfo", default_url);
    let network = OAuthNetworkConfig {
        proxy: auth.proxy.clone(),
    };
    let client = build_http_client(&network)
        .map_err(|e| PebbleError::Network(format!("Mailbox verification failed: {e}")))?;
    let profile: Value = client
        .get(url)
        .bearer_auth(&auth.tokens.access_token)
        .send()
        .await
        .map_err(|e| PebbleError::Network(format!("Mailbox verification failed: {e}")))?
        .error_for_status()
        .map_err(|e| PebbleError::Network(format!("Mailbox verification failed: {e}")))?
        .json()
        .await
        .map_err(|e| PebbleError::Network(format!("Mailbox profile was invalid: {e}")))?;
    parse_mailbox_identity(provider, &profile)
}

fn provider_type(provider: &str) -> Result<ProviderType, PebbleError> {
    match provider {
        "gmail" => Ok(ProviderType::Gmail),
        "outlook" => Ok(ProviderType::Outlook),
        _ => Err(PebbleError::UnsupportedProvider(provider.to_string())),
    }
}

pub(crate) async fn persist_oauth_account(
    state: &AppStateRef,
    provider: String,
    requested_display_name: String,
    account_label: Option<String>,
    sync_range_days: Option<u32>,
    auth: ResolvedOAuthAuth,
    identity: pebble_core::OAuthMailboxIdentity,
) -> Result<Account, String> {
    let email = identity.email.clone();
    let display_name = if provider == "gmail" && !requested_display_name.trim().is_empty() {
        requested_display_name.trim().to_owned()
    } else {
        identity
            .display_name
            .clone()
            .unwrap_or_else(|| requested_display_name.clone())
    };
    pebble_mail::sender::sender_mailbox(&pebble_core::EmailAddress {
        name: Some(display_name.clone()),
        address: email.clone(),
    })
    .map_err(|error| error.to_string())?;
    let account_label = pebble_store::accounts::normalize_account_label(account_label.as_deref())
        .map_err(|error| error.to_string())?;
    let account_proxy = auth.proxy;
    let oauth_tokens = auth.tokens;
    let store = state.store.clone();
    let crypto = state.crypto.clone();
    let provider_type = provider_type(&provider).map_err(|e| e.to_string())?;
    run_blocking(move || {
        let accounts = store.list_accounts()?;
        let now = now_timestamp();
        let color = Some(default_account_color(&accounts, &email));
        let account = Account {
            account_label,
            provider_display_name: identity.display_name.clone(),
            id: new_id(),
            email,
            display_name,
            color,
            provider: provider_type,
            created_at: now,
            updated_at: now,
        };
        store.insert_account(&account)?;
        let result = (|| -> Result<(), PebbleError> {
            store.apply_verified_oauth_identity(&account.id, &account.email, &identity, false)?;
            let stored = StoredOAuthAuthData::from_tokens(oauth_tokens, account_proxy);
            persist_stored_oauth_auth_data_raw(&crypto, &store, &account.id, &stored)?;
            store.update_sync_state(&account.id, |sync_state| {
                sync_state.provider = Some(provider.clone());
                sync_state.sync_range_days = sync_range_days;
                sync_state.sync_since =
                    pebble_store::accounts::sync_range_cutoff(sync_range_days, now);
            })?;
            Ok(())
        })();
        if let Err(error) = result {
            let _ = store.delete_account(&account.id);
            return Err(error);
        }
        Ok(account)
    })
    .await
    .map_err(|error| format!("OAuth account persistence failed: {error:?}"))
}
