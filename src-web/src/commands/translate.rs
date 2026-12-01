use super::network::get_global_proxy_raw;
use crate::commands::encrypted_store::{ACTIVE_TRANSLATE_CONFIG_ID, TRANSLATE_CONFIG_PURPOSE};
use crate::state::AppState;
use pebble_core::{now_timestamp, PebbleError, TranslateConfig};
use pebble_crypto::CryptoService;
use pebble_store::Store;
use pebble_translate::types::{TranslateProviderConfig, TranslateResult};
use pebble_translate::TranslateService;

/// Decode a hex string to bytes.
pub(crate) fn hex_decode(s: &str) -> std::result::Result<Vec<u8>, PebbleError> {
    let bytes = s.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return Err(PebbleError::Internal(
            "Invalid hex string length".to_string(),
        ));
    }
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let high = hex_nibble(pair[0])
                .ok_or_else(|| PebbleError::Internal("Invalid hex digit".to_string()))?;
            let low = hex_nibble(pair[1])
                .ok_or_else(|| PebbleError::Internal("Invalid hex digit".to_string()))?;
            Ok((high << 4) | low)
        })
        .collect()
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Encode bytes to a hex string.
pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Decrypt the config field of a TranslateConfig using the app's crypto service.
/// If the stored value is legacy plaintext JSON, migrates it to encrypted form in-place.
pub(crate) fn decrypt_config(
    state: &AppState,
    stored: &str,
) -> std::result::Result<String, PebbleError> {
    decrypt_config_with_store(&state.crypto, &state.store, stored)
}

pub(crate) fn decrypt_config_with_store(
    crypto: &CryptoService,
    store: &Store,
    stored: &str,
) -> std::result::Result<String, PebbleError> {
    if serde_json::from_str::<serde_json::Value>(stored).is_ok() {
        // Legacy plaintext config written by old versions — migrate it to
        // encrypted form in-place, but only if it is a well-formed provider
        // config with a safe endpoint. Backup restores never write plaintext
        // configs any more, so this path only serves genuine legacy rows.
        let provider_config: TranslateProviderConfig = serde_json::from_str(stored)
            .map_err(|e| PebbleError::Translate(format!("Invalid config: {e}")))?;
        validate_provider_config(&provider_config)?;
        let encrypted = encrypt_config_with_crypto(crypto, stored)?;
        store.compare_exchange_translate_config_blob(stored, &encrypted)?;
        return Ok(stored.to_string());
    }
    let bytes = hex_decode(stored)?;
    let needs_migration = pebble_crypto::CryptoService::ciphertext_needs_migration(&bytes);
    let decrypted =
        crypto.decrypt_for(TRANSLATE_CONFIG_PURPOSE, ACTIVE_TRANSLATE_CONFIG_ID, &bytes)?;
    let plaintext = String::from_utf8(decrypted)
        .map_err(|e| PebbleError::Internal(format!("Invalid UTF-8 in decrypted config: {e}")))?;
    if needs_migration {
        let encrypted = encrypt_config_with_crypto(crypto, &plaintext)?;
        store.compare_exchange_translate_config_blob(stored, &encrypted)?;
    }
    Ok(plaintext)
}

/// Encrypt a plaintext config string for storage.
pub(crate) fn encrypt_config(
    state: &AppState,
    plaintext: &str,
) -> std::result::Result<String, PebbleError> {
    encrypt_config_with_crypto(&state.crypto, plaintext)
}

fn encrypt_config_with_crypto(
    crypto: &CryptoService,
    plaintext: &str,
) -> std::result::Result<String, PebbleError> {
    let encrypted = crypto.encrypt_for(
        TRANSLATE_CONFIG_PURPOSE,
        ACTIVE_TRANSLATE_CONFIG_ID,
        plaintext.as_bytes(),
    )?;
    Ok(hex_encode(&encrypted))
}

/// Validate a translate config restored from passphrase-encrypted backup
/// secrets. Returns the provider type tag and the normalised config JSON.
pub(crate) fn validate_restored_translate_config(
    config: &str,
) -> std::result::Result<(String, String), PebbleError> {
    let provider_config: TranslateProviderConfig = serde_json::from_str(config)
        .map_err(|e| PebbleError::Validation(format!("Invalid restored translate config: {e}")))?;
    validate_provider_config(&provider_config)?;
    let normalized = serde_json::to_string(&provider_config)
        .map_err(|e| PebbleError::Internal(format!("Failed to serialize config: {e}")))?;
    Ok((provider_type_tag(&provider_config).to_string(), normalized))
}

fn provider_type_tag(config: &TranslateProviderConfig) -> &'static str {
    match config {
        TranslateProviderConfig::DeepLX { .. } => "deeplx",
        TranslateProviderConfig::DeepL { .. } => "deepl",
        TranslateProviderConfig::GenericApi { .. } => "generic_api",
        TranslateProviderConfig::LLM { .. } => "llm",
    }
}

fn provider_api_key(config: &TranslateProviderConfig) -> Option<&str> {
    match config {
        TranslateProviderConfig::DeepLX { .. } => None,
        TranslateProviderConfig::DeepL { api_key, .. } => Some(api_key.as_str()),
        TranslateProviderConfig::GenericApi { api_key, .. } => api_key.as_deref(),
        TranslateProviderConfig::LLM { api_key, .. } => Some(api_key.as_str()),
    }
    .filter(|key| !key.is_empty())
}

fn provider_endpoint(config: &TranslateProviderConfig) -> Option<&str> {
    match config {
        TranslateProviderConfig::DeepLX { endpoint }
        | TranslateProviderConfig::GenericApi { endpoint, .. }
        | TranslateProviderConfig::LLM { endpoint, .. } => Some(endpoint.as_str()),
        TranslateProviderConfig::DeepL { .. } => None,
    }
}

/// Build the config JSON returned to the webview: the API key is blanked and
/// replaced by a `has_api_key` flag.
fn mask_provider_config(config: &str) -> std::result::Result<String, PebbleError> {
    let provider_config: TranslateProviderConfig = serde_json::from_str(config)
        .map_err(|e| PebbleError::Translate(format!("Invalid config: {e}")))?;
    let has_api_key = provider_api_key(&provider_config).is_some();
    let mut value = serde_json::to_value(&provider_config)
        .map_err(|e| PebbleError::Internal(format!("Failed to serialize config: {e}")))?;
    if let Some(object) = value.as_object_mut() {
        if object.contains_key("api_key") {
            object.insert(
                "api_key".to_string(),
                serde_json::Value::String(String::new()),
            );
        }
        object.insert(
            "has_api_key".to_string(),
            serde_json::Value::Bool(has_api_key),
        );
    }
    serde_json::to_string(&value)
        .map_err(|e| PebbleError::Internal(format!("Failed to serialize config: {e}")))
}

/// A blank API key from the webview means "keep the stored key". The stored
/// key is only reused for the same provider and the same endpoint, so a
/// changed endpoint can never receive the previously saved secret.
fn merge_stored_api_key(
    mut submitted: TranslateProviderConfig,
    stored: Option<&TranslateProviderConfig>,
) -> TranslateProviderConfig {
    if provider_api_key(&submitted).is_some() {
        return submitted;
    }
    let Some(stored) = stored else {
        return submitted;
    };
    if provider_type_tag(stored) != provider_type_tag(&submitted)
        || provider_endpoint(stored) != provider_endpoint(&submitted)
    {
        return submitted;
    }
    let Some(stored_key) = provider_api_key(stored).map(str::to_string) else {
        return submitted;
    };
    match &mut submitted {
        TranslateProviderConfig::DeepL { api_key, .. }
        | TranslateProviderConfig::LLM { api_key, .. } => *api_key = stored_key,
        TranslateProviderConfig::GenericApi { api_key, .. } => *api_key = Some(stored_key),
        TranslateProviderConfig::DeepLX { .. } => {}
    }
    submitted
}

pub(crate) fn load_stored_provider_config(
    state: &AppState,
) -> std::result::Result<Option<TranslateProviderConfig>, PebbleError> {
    let Some(stored) = state.store.get_translate_config()? else {
        return Ok(None);
    };
    let decrypted = decrypt_config(state, &stored.config)?;
    Ok(serde_json::from_str(&decrypted).ok())
}

/// Parse a config submitted by the webview, fill in the stored API key when
/// it was left blank, and validate the endpoint.
fn resolve_submitted_config(
    state: &AppState,
    config: &str,
) -> std::result::Result<TranslateProviderConfig, PebbleError> {
    let submitted: TranslateProviderConfig = serde_json::from_str(config)
        .map_err(|e| PebbleError::Translate(format!("Invalid config: {e}")))?;
    let stored = if provider_api_key(&submitted).is_none() {
        load_stored_provider_config(state)?
    } else {
        None
    };
    let merged = merge_stored_api_key(submitted, stored.as_ref());
    validate_provider_config(&merged)?;
    Ok(merged)
}

/// Validate URL(s) in a TranslateProviderConfig.
fn validate_provider_config(
    provider_config: &TranslateProviderConfig,
) -> std::result::Result<(), PebbleError> {
    match provider_config {
        TranslateProviderConfig::DeepLX { endpoint } => validate_translate_url(endpoint),
        TranslateProviderConfig::GenericApi { endpoint, .. } => validate_translate_url(endpoint),
        TranslateProviderConfig::LLM { endpoint, .. } => validate_translate_url(endpoint),
        TranslateProviderConfig::DeepL { .. } => Ok(()), // uses official API, no custom URL
    }
}

/// Validate that a translate endpoint URL is safe: HTTPS is required, plain
/// HTTP is only allowed for real loopback hosts.
fn validate_translate_url(raw: &str) -> std::result::Result<(), PebbleError> {
    let url = url::Url::parse(raw.trim())
        .map_err(|_| PebbleError::Validation("Invalid translate endpoint URL".into()))?;
    if url.host().is_none() {
        return Err(PebbleError::Validation(
            "Translate endpoint URL must include a host".into(),
        ));
    }
    match url.scheme() {
        "https" => Ok(()),
        "http" => {
            if !url.username().is_empty() || url.password().is_some() {
                return Err(PebbleError::Validation(
                    "Credentials are not allowed in plain HTTP endpoint URLs".into(),
                ));
            }
            let is_loopback = match url.host() {
                Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                None => false,
            };
            if is_loopback {
                Ok(())
            } else {
                Err(PebbleError::Validation(
                    "Only HTTPS URLs are allowed for remote services".into(),
                ))
            }
        }
        _ => Err(PebbleError::Validation("Unsupported URL scheme".into())),
    }
}

use crate::{blocking::run_blocking, error::ApiError, state::AppStateRef};
use serde::Deserialize;
use serde_json::{json, Value};

pub async fn translate_text(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    #[derive(Deserialize)]
    struct Args {
        text: String,
        from_lang: String,
        to_lang: String,
    }
    let args: Args = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid translate_text args: {e}")))?;
    let (config, proxy) = run_blocking(move || {
        let config = state
            .store
            .get_translate_config()?
            .ok_or_else(|| PebbleError::Translate("No translate engine configured".into()))?;
        if !config.is_enabled {
            return Err(PebbleError::Translate("Translation is disabled".into()));
        }
        let decrypted = decrypt_config(&state, &config.config)?;
        let config: TranslateProviderConfig = serde_json::from_str(&decrypted)
            .map_err(|e| PebbleError::Translate(format!("Invalid config: {e}")))?;
        validate_provider_config(&config)?;
        Ok((config, get_global_proxy_raw(&state.crypto, &state.store)?))
    })
    .await?;
    let result: TranslateResult = TranslateService::translate_with_proxy(
        &config,
        proxy.as_ref(),
        &args.text,
        &args.from_lang,
        &args.to_lang,
    )
    .await?;
    serde_json::to_value(result).map_err(ApiError::from_serialize)
}

pub async fn get_translate_config(state: AppStateRef, _args: Value) -> Result<Value, ApiError> {
    let config = run_blocking(move || {
        let Some(mut config) = state.store.get_translate_config()? else {
            return Ok(None);
        };
        config.config = mask_provider_config(&decrypt_config(&state, &config.config)?)?;
        Ok(Some(config))
    })
    .await?;
    serde_json::to_value(config).map_err(ApiError::from_serialize)
}

pub async fn save_translate_config(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    #[derive(Deserialize)]
    struct Args {
        #[serde(rename = "provider_type")]
        _provider_type: String,
        config: String,
        is_enabled: bool,
    }
    let args: Args = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid save_translate_config args: {e}")))?;
    run_blocking(move || {
        let config = resolve_submitted_config(&state, &args.config)?;
        let normalized = serde_json::to_string(&config)
            .map_err(|e| PebbleError::Internal(format!("Failed to serialize config: {e}")))?;
        let now = now_timestamp();
        state.store.save_translate_config(&TranslateConfig {
            id: ACTIVE_TRANSLATE_CONFIG_ID.into(),
            provider_type: provider_type_tag(&config).into(),
            config: encrypt_config(&state, &normalized)?,
            is_enabled: args.is_enabled,
            created_at: now,
            updated_at: now,
        })
    })
    .await?;
    Ok(Value::Null)
}

pub async fn test_translate_connection(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    #[derive(Deserialize)]
    struct Args {
        config: String,
    }
    let args: Args = serde_json::from_value(args).map_err(|e| {
        ApiError::BadRequest(format!("invalid test_translate_connection args: {e}"))
    })?;
    let (config, proxy) = run_blocking(move || {
        Ok((
            resolve_submitted_config(&state, &args.config)?,
            get_global_proxy_raw(&state.crypto, &state.store)?,
        ))
    })
    .await?;
    let result =
        TranslateService::translate_with_proxy(&config, proxy.as_ref(), "Hello", "en", "zh")
            .await?;
    Ok(json!(result.translated))
}
