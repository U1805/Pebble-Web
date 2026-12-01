//! Browser OAuth flow for the Web transport.
//!
//! The authorization code never passes through the frontend.  The server
//! keeps the PKCE verifier and form data in memory, validates the one-time
//! state on callback, exchanges the code, and stores the resulting token blob
//! with the same encrypted `accounts.auth_data` format as the desktop app.

use axum::{
    extract::{Query, State},
    http::{header, HeaderMap, StatusCode},
    response::Response,
    Json,
};
use oauth2::{
    AuthUrl, AuthorizationCode, ClientId, ClientSecret, CsrfToken, PkceCodeChallenge, RedirectUrl,
    Scope, TokenResponse, TokenUrl,
};
use pebble_core::{now_timestamp, Account, HttpProxyConfig, OAuthTokens};
use pebble_oauth::{build_http_client, OAuthConfig, OAuthNetworkConfig, PkceState, TokenPair};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::commands::network;
use crate::commands::oauth::{fetch_mailbox_identity, persist_oauth_account, ResolvedOAuthAuth};
use crate::error::ApiError;
use crate::state::AppStateRef;

const PENDING_OAUTH_TTL_SECS: i64 = 5 * 60;
const OAUTH_TERMINAL_STATUS_RETENTION_SECS: i64 = 10 * 60;
fn parse_web_oauth_urls(
    config: &OAuthConfig,
    redirect_url: &str,
) -> Result<(AuthUrl, TokenUrl, RedirectUrl), String> {
    let auth_url = AuthUrl::new(config.auth_url.clone())
        .map_err(|e| format!("Invalid OAuth authorization URL: {e}"))?;
    let token_url = TokenUrl::new(config.token_url.clone())
        .map_err(|e| format!("Invalid OAuth token URL: {e}"))?;
    let redirect_url = RedirectUrl::new(redirect_url.to_string())
        .map_err(|e| format!("Invalid OAuth redirect URL: {e}"))?;
    Ok((auth_url, token_url, redirect_url))
}

/// Build the Web authorization request with the public callback URI. The
/// shared OAuth manager intentionally keeps its desktop localhost redirect;
/// this transport-local helper avoids changing that upstream-facing contract.
fn start_web_oauth(
    provider: &str,
    config: &OAuthConfig,
    redirect_url: &str,
) -> Result<(String, PkceState), String> {
    let (auth_url, token_url, redirect_url) = parse_web_oauth_urls(config, redirect_url)?;
    let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
    let client = oauth2::basic::BasicClient::new(ClientId::new(config.client_id.clone()));
    let client = match config
        .client_secret
        .as_deref()
        .filter(|secret| !secret.is_empty())
    {
        Some(secret) => client.set_client_secret(ClientSecret::new(secret.to_string())),
        None => client,
    }
    .set_auth_uri(auth_url)
    .set_token_uri(token_url)
    .set_redirect_uri(redirect_url);
    let mut request = client
        .authorize_url(CsrfToken::new_random)
        .set_pkce_challenge(challenge);
    for scope in &config.scopes {
        request = request.add_scope(Scope::new(scope.clone()));
    }
    for &(key, value) in crate::patch::gmail_oauth::authorization_extra_params(provider) {
        request = request.add_extra_param(key, value);
    }
    let (authorization_url, csrf_token) = request.url();
    Ok((
        authorization_url.to_string(),
        PkceState {
            verifier,
            csrf_token,
        },
    ))
}

fn token_exchange_error_message(provider: &str, detail: &str) -> String {
    let detail_lower = detail.to_ascii_lowercase();
    if detail_lower.contains("client_secret is missing") {
        if provider.eq_ignore_ascii_case("outlook") {
            return "Token exchange failed: Microsoft rejected this OAuth app because it requires a client secret. Set MICROSOFT_CLIENT_SECRET in the service environment and restart Pebble Web.".to_string();
        }
        if provider.eq_ignore_ascii_case("gmail") {
            return "Token exchange failed: Google rejected this OAuth app because it requires a client secret. Set GOOGLE_CLIENT_SECRET in the service environment and restart Pebble Web.".to_string();
        }
    }
    format!("Token exchange failed: {detail}")
}

async fn complete_web_oauth(
    config: &OAuthConfig,
    network: &OAuthNetworkConfig,
    redirect_url: &str,
    code: &str,
    pkce_state: PkceState,
) -> Result<TokenPair, String> {
    let (auth_url, token_url, redirect_url) = parse_web_oauth_urls(config, redirect_url)?;
    let client = oauth2::basic::BasicClient::new(ClientId::new(config.client_id.clone()));
    let client = match config
        .client_secret
        .as_deref()
        .filter(|secret| !secret.is_empty())
    {
        Some(secret) => client.set_client_secret(ClientSecret::new(secret.to_string())),
        None => client,
    }
    .set_auth_uri(auth_url)
    .set_token_uri(token_url)
    .set_redirect_uri(redirect_url);
    let http_client = build_http_client(network).map_err(|e| e.to_string())?;
    let response = client
        .exchange_code(AuthorizationCode::new(code.to_string()))
        .set_pkce_verifier(pkce_state.verifier)
        .request_async(&http_client)
        .await
        .map_err(|e| e.to_string())?;
    Ok(token_response_to_pair(&response, None))
}

fn token_response_to_pair(
    response: &oauth2::basic::BasicTokenResponse,
    fallback_refresh: Option<&str>,
) -> TokenPair {
    let expires_at = response.expires_in().map(|duration| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64
            + duration.as_secs() as i64
    });
    let scopes = response
        .scopes()
        .map(|scopes| {
            scopes
                .iter()
                .map(|scope| scope.as_ref().to_string())
                .collect()
        })
        .unwrap_or_default();
    let refresh_token = response
        .refresh_token()
        .map(|token| token.secret().clone())
        .or_else(|| fallback_refresh.map(str::to_string));
    TokenPair {
        access_token: response.access_token().secret().clone(),
        refresh_token,
        expires_at,
        scopes,
    }
}

/// A pending transaction is deliberately server-side and non-serializable.
/// `csrf_token.secret()` is the map key, so the callback can atomically remove
/// it before doing any network or storage work (one-time use).
pub(crate) struct PendingOAuth {
    pub(crate) provider: String,
    pub(crate) account_label: Option<String>,
    pub(crate) sync_range_days: Option<u32>,
    pub(crate) display_name: String,
    pub(crate) account_proxy: Option<HttpProxyConfig>,
    pub(crate) redirect_url: String,
    pub(crate) config: OAuthConfig,
    pub(crate) network: OAuthNetworkConfig,
    pub(crate) pkce_state: Option<PkceState>,
    pub(crate) created_at: i64,
}

#[derive(Deserialize)]
struct StartOAuthArgs {
    provider: String,
    #[serde(rename = "email")]
    _email: String,
    display_name: String,
    #[serde(default)]
    account_label: Option<String>,
    #[serde(default)]
    sync_range_days: Option<u32>,
    #[serde(default)]
    proxy_host: Option<String>,
    #[serde(default)]
    proxy_port: Option<u16>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct OAuthCallbackQuery {
    pub(crate) state: Option<String>,
    pub(crate) code: Option<String>,
    pub(crate) error: Option<String>,
    #[serde(rename = "error_description")]
    pub(crate) _error_description: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) enum OAuthFlowStatus {
    Processing { updated_at: i64 },
    Success { account: Account, updated_at: i64 },
    Error { message: String, updated_at: i64 },
}

impl OAuthFlowStatus {
    fn updated_at(&self) -> i64 {
        match self {
            Self::Processing { updated_at }
            | Self::Success { updated_at, .. }
            | Self::Error { updated_at, .. } => *updated_at,
        }
    }

    fn is_processing(&self) -> bool {
        matches!(self, Self::Processing { .. })
    }

    fn response_json(&self) -> Value {
        match self {
            Self::Processing { .. } => json!({ "status": "processing" }),
            Self::Success { account, .. } => json!({ "status": "success", "account": account }),
            Self::Error { message, .. } => json!({ "status": "error", "message": message }),
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct OAuthCallbackStatusArgs {
    state: String,
    #[serde(default)]
    cancel_pending: bool,
}

async fn set_oauth_flow_status(state: &AppStateRef, state_key: &str, status: OAuthFlowStatus) {
    state
        .oauth_flow_status
        .lock()
        .await
        .insert(state_key.to_string(), status);
}

async fn callback_page_flow_error(
    state: &AppStateRef,
    state_key: &str,
    message: String,
) -> Response {
    set_oauth_flow_status(
        state,
        state_key,
        OAuthFlowStatus::Error {
            message: message.clone(),
            updated_at: now_timestamp(),
        },
    )
    .await;
    callback_page_error(&message)
}

/// Report the server-side state of a browser OAuth flow. The opener uses this
/// at the 5-minute redirect boundary and after an early popup close so command
/// completion follows the server result instead of the popup lifetime.
pub(crate) async fn oauth_callback_status(
    State(state): State<AppStateRef>,
    headers: HeaderMap,
    Json(args): Json<OAuthCallbackStatusArgs>,
) -> Result<Json<Value>, ApiError> {
    crate::auth::require_auth(&state, &headers)?;
    let state_key = args.state.trim();
    if state_key.is_empty() {
        return Err(ApiError::BadRequest(
            "OAuth callback status requires state".to_string(),
        ));
    }
    let now = now_timestamp();
    {
        let mut pending = state.oauth_pending.lock().await;
        match pending.get(state_key).map(|flow| flow.created_at) {
            Some(created_at) if created_at + PENDING_OAUTH_TTL_SECS > now => {
                if args.cancel_pending {
                    pending.remove(state_key);
                    return Ok(Json(json!({ "status": "expired" })));
                }
                return Ok(Json(json!({ "status": "pending" })));
            }
            Some(_) => {
                pending.remove(state_key);
            }
            None => {}
        }
    }

    let mut statuses = state.oauth_flow_status.lock().await;
    statuses.retain(|_, status| {
        status.is_processing() || status.updated_at() + OAUTH_TERMINAL_STATUS_RETENTION_SECS > now
    });
    if let Some(status) = statuses.get(state_key) {
        return Ok(Json(status.response_json()));
    }
    Ok(Json(json!({ "status": "expired" })))
}

/// Begin an OAuth transaction. The frontend opens the returned URL in a
/// popup; the callback later posts the created account back to that opener.
pub(crate) async fn start_oauth_flow(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    let args: StartOAuthArgs = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid complete_oauth_flow args: {e}")))?;
    pebble_store::accounts::validate_sync_range_days(args.sync_range_days)?;
    let provider = normalize_provider(&args.provider).map_err(ApiError::BadRequest)?;
    let redirect_url = state
        .config
        .oauth
        .redirect_url()
        .map_err(ApiError::BadRequest)?;
    let config = state.config.oauth.for_provider(&provider)?;
    let account_proxy = proxy_from_parts(args.proxy_host, args.proxy_port)?;
    let effective_proxy = match account_proxy.clone() {
        Some(proxy) => Some(proxy),
        None => network::get_global_proxy_raw(&state.crypto, &state.store)
            .map_err(ApiError::from_pebble)?,
    };
    let network = OAuthNetworkConfig {
        proxy: effective_proxy,
    };
    let (authorization_url, pkce_state) = start_web_oauth(&provider, &config, &redirect_url)
        .map_err(|e| ApiError::BadRequest(format!("failed to start {provider} OAuth: {e}")))?;
    let state_key = pkce_state.csrf_token.secret().to_string();

    let now = now_timestamp();
    {
        let mut statuses = state.oauth_flow_status.lock().await;
        statuses.retain(|_, status| {
            status.is_processing()
                || status.updated_at() + OAUTH_TERMINAL_STATUS_RETENTION_SECS > now
        });
    }
    let mut pending = state.oauth_pending.lock().await;
    pending.retain(|_, item| item.created_at + PENDING_OAUTH_TTL_SECS > now);
    pending.insert(
        state_key,
        PendingOAuth {
            provider,
            account_label: args.account_label,
            sync_range_days: args.sync_range_days,
            display_name: args.display_name,
            account_proxy,
            redirect_url,
            config,
            network,
            pkce_state: Some(pkce_state),
            created_at: now,
        },
    );

    Ok(json!({ "authorization_url": authorization_url }))
}

/// OAuth provider callback. It intentionally does not require the normal JWT:
/// the one-time server-side OAuth state is the callback credential.
pub(crate) async fn oauth_callback(
    State(state): State<AppStateRef>,
    Query(query): Query<OAuthCallbackQuery>,
) -> Response {
    let Some(state_key) = query.state.as_deref().filter(|value| !value.is_empty()) else {
        return callback_page_error("OAuth redirect failed: Authorization callback missing state");
    };
    let mut pending_guard = state.oauth_pending.lock().await;
    let pending = pending_guard.remove(state_key);
    let Some(mut pending) = pending else {
        return callback_page_error("OAuth state is invalid, expired, or already used");
    };
    if pending.created_at + PENDING_OAUTH_TTL_SECS <= now_timestamp()
        || pending
            .pkce_state
            .as_ref()
            .is_none_or(|pkce_state| !constant_time_eq(state_key, pkce_state.csrf_token.secret()))
    {
        return callback_page_error("OAuth state is invalid or expired");
    }
    set_oauth_flow_status(
        &state,
        state_key,
        OAuthFlowStatus::Processing {
            updated_at: now_timestamp(),
        },
    )
    .await;
    drop(pending_guard);
    if let Some(error) = query.error.as_deref() {
        return callback_page_flow_error(
            &state,
            state_key,
            format!("OAuth redirect failed: Authorization denied or missing code: {error}"),
        )
        .await;
    }
    let Some(code) = query.code.as_deref().filter(|value| !value.is_empty()) else {
        return callback_page_flow_error(
            &state,
            state_key,
            "OAuth redirect failed: Authorization denied or missing code: unknown".to_string(),
        )
        .await;
    };

    let Some(pkce_state) = pending.pkce_state.take() else {
        return callback_page_flow_error(
            &state,
            state_key,
            "OAuth state is invalid or already used".to_string(),
        )
        .await;
    };
    let tokens = match complete_web_oauth(
        &pending.config,
        &pending.network,
        &pending.redirect_url,
        code,
        pkce_state,
    )
    .await
    {
        Ok(tokens) => tokens,
        Err(error) => {
            return callback_page_flow_error(
                &state,
                state_key,
                token_exchange_error_message(&pending.provider, &error),
            )
            .await;
        }
    };
    let auth = ResolvedOAuthAuth {
        tokens: OAuthTokens {
            access_token: tokens.access_token.clone(),
            refresh_token: tokens.refresh_token.clone(),
            expires_at: tokens.expires_at,
            scopes: tokens.scopes.clone(),
        },
        proxy: pending.network.proxy.clone(),
    };
    let identity = match fetch_mailbox_identity(&state, &pending.provider, &auth).await {
        Ok(identity) => identity,
        Err(error) => {
            return callback_page_flow_error(&state, state_key, error.to_string()).await;
        }
    };

    let account = match persist_oauth_account(
        &state,
        pending.provider,
        pending.display_name,
        pending.account_label,
        pending.sync_range_days,
        ResolvedOAuthAuth {
            tokens: auth.tokens,
            proxy: pending.account_proxy,
        },
        identity,
    )
    .await
    {
        Ok(account) => account,
        Err(error) => {
            return callback_page_flow_error(&state, state_key, error).await;
        }
    };
    set_oauth_flow_status(
        &state,
        state_key,
        OAuthFlowStatus::Success {
            account: account.clone(),
            updated_at: now_timestamp(),
        },
    )
    .await;
    callback_page_success(&account)
}

fn normalize_provider(provider: &str) -> Result<String, String> {
    let normalized = provider.to_ascii_lowercase();
    if matches!(normalized.as_str(), "gmail" | "outlook") {
        Ok(normalized)
    } else {
        Err(format!("Unknown OAuth provider: {provider}"))
    }
}

fn proxy_from_parts(
    host: Option<String>,
    port: Option<u16>,
) -> Result<Option<HttpProxyConfig>, ApiError> {
    match (host, port) {
        (None, None) => Ok(None),
        (Some(host), None) if host.trim().is_empty() => Ok(None),
        (Some(host), Some(port)) => {
            let proxy = HttpProxyConfig {
                host: host.trim().to_string(),
                port,
            };
            proxy.validate().map_err(ApiError::BadRequest)?;
            Ok(Some(proxy))
        }
        (Some(_), None) => Err(ApiError::BadRequest(
            "OAuth proxy port is required when proxy host is set".to_string(),
        )),
        (None, Some(_)) => Err(ApiError::BadRequest(
            "OAuth proxy host is required when proxy port is set".to_string(),
        )),
    }
}

fn constant_time_eq(left: &str, right: &str) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.as_bytes()
        .iter()
        .zip(right.as_bytes())
        .fold(0u8, |difference, (left, right)| difference | (left ^ right))
        == 0
}

fn callback_page_success(account: &Account) -> Response {
    callback_page(json!({ "status": "success", "account": account }))
}

fn callback_page_error(message: &str) -> Response {
    callback_page(json!({ "status": "error", "message": message }))
}

fn callback_page(payload: Value) -> Response {
    // Escape `<` before embedding JSON in a script element. The opener still
    // receives the original JSON value after JavaScript parses it.
    let payload = serde_json::to_string(&payload)
        .unwrap_or_else(|_| r#"{"status":"error","message":"OAuth callback failed"}"#.to_string())
        .replace('<', "\\u003c");
    let html = format!(
        "<!doctype html><meta charset=\"utf-8\"><title>Pebble OAuth</title>\
         <p id=\"message\">Completing sign-in…</p>\
         <script>const payload={payload};\
         if(window.opener&&!window.opener.closed){{window.opener.postMessage({{type:'pebble-oauth',...payload}},window.location.origin);}}\
         document.getElementById('message').textContent=payload.status==='success'?'Sign-in complete. You can close this window.':(payload.message||'Sign-in failed.');\
         if(payload.status==='success'){{setTimeout(()=>window.close(),250);}}</script>",
    );
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        .body(axum::body::Body::from(html))
        .expect("OAuth callback response should be valid")
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use http_body_util::BodyExt;
    use url::Url;

    struct TestState {
        state: AppStateRef,
        data_dir: std::path::PathBuf,
    }

    impl Drop for TestState {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.data_dir);
        }
    }

    fn test_state() -> TestState {
        let data_dir =
            std::env::temp_dir().join(format!("pebble-web-oauth-test-{}", uuid::Uuid::new_v4()));
        let config = crate::config::Config {
            port: 0,
            data_dir: data_dir.clone(),
            password_hash: crate::auth::hash_password("oauth-test-password").unwrap(),
            jwt_secret: "oauth-test-jwt-secret-with-at-least-32-characters".to_string(),
            sync_interval_secs: 300,
            static_dir: data_dir.join("static"),
            oauth: Default::default(),
        };
        TestState {
            state: crate::state::AppState::init(config).unwrap(),
            data_dir,
        }
    }

    fn authenticated_headers(state: &AppStateRef) -> HeaderMap {
        let token = crate::auth::create_token(&state.config.jwt_secret, 1).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
        headers
    }

    async fn insert_pending_flow(state: &AppStateRef, created_at: i64) -> String {
        let redirect_url = "https://mail.example.test/api/v1/oauth/callback";
        let (_, pkce_state) = start_web_oauth("gmail", &test_oauth_config(), redirect_url).unwrap();
        let state_key = pkce_state.csrf_token.secret().to_string();
        state.oauth_pending.lock().await.insert(
            state_key.clone(),
            PendingOAuth {
                provider: "gmail".to_string(),
                account_label: None,
                sync_range_days: None,
                display_name: "OAuth Test".to_string(),
                account_proxy: None,
                redirect_url: redirect_url.to_string(),
                config: test_oauth_config(),
                network: OAuthNetworkConfig { proxy: None },
                pkce_state: Some(pkce_state),
                created_at,
            },
        );
        state_key
    }

    #[tokio::test]
    async fn oauth_account_persists_initial_sync_range() {
        let fixture = test_state();
        let state = &fixture.state;
        let key = insert_pending_flow(state, now_timestamp()).await;
        let mut pending = state.oauth_pending.lock().await.remove(&key).unwrap();
        pending.sync_range_days = Some(90);
        let tokens = OAuthTokens {
            access_token: "controlled-access".into(),
            refresh_token: Some("controlled-refresh".into()),
            expires_at: None,
            scopes: vec![],
        };
        let identity = pebble_core::OAuthMailboxIdentity {
            subject: "controlled-subject".into(),
            email: "controlled@example.test".into(),
            display_name: None,
        };
        let account = persist_oauth_account(
            state,
            pending.provider,
            pending.display_name,
            pending.account_label,
            pending.sync_range_days,
            ResolvedOAuthAuth {
                tokens,
                proxy: pending.account_proxy,
            },
            identity,
        )
        .await
        .unwrap();
        let sync = state.store.get_sync_state(&account.id).unwrap().unwrap();
        assert_eq!(sync.sync_range_days, Some(90));
        assert_eq!(sync.sync_since.unwrap() % 86400, 0);
    }

    fn test_oauth_config() -> OAuthConfig {
        OAuthConfig {
            client_id: "test-client".to_string(),
            client_secret: Some("test-secret".to_string()),
            auth_url: "https://oauth.example.test/authorize".to_string(),
            token_url: "https://oauth.example.test/token".to_string(),
            scopes: vec!["mail.read".to_string(), "offline_access".to_string()],
            redirect_port: 0,
        }
    }

    #[test]
    fn web_oauth_authorization_url_contains_state_pkce_redirect_and_scopes() {
        let redirect_url = "https://mail.example.test/api/v1/oauth/callback";
        let (authorization_url, pkce_state) =
            start_web_oauth("gmail", &test_oauth_config(), redirect_url).unwrap();
        let parsed = Url::parse(&authorization_url).unwrap();
        let params: std::collections::HashMap<_, _> = parsed.query_pairs().into_owned().collect();

        assert_eq!(
            parsed.as_str().split('?').next().unwrap(),
            "https://oauth.example.test/authorize"
        );
        assert_eq!(
            params.get("response_type").map(String::as_str),
            Some("code")
        );
        assert_eq!(
            params.get("client_id").map(String::as_str),
            Some("test-client")
        );
        assert_eq!(
            params.get("redirect_uri").map(String::as_str),
            Some(redirect_url)
        );
        assert_eq!(
            params.get("state").map(String::as_str),
            Some(pkce_state.csrf_token.secret().as_str())
        );
        assert_eq!(
            params.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        assert_eq!(
            params.get("access_type").map(String::as_str),
            Some("offline")
        );
        assert_eq!(params.get("prompt").map(String::as_str), Some("consent"));

        let expected_challenge = PkceCodeChallenge::from_code_verifier_sha256(&pkce_state.verifier);
        assert_eq!(
            params.get("code_challenge").map(String::as_str),
            Some(expected_challenge.as_str())
        );
        let scopes: std::collections::HashSet<_> = params["scope"].split(' ').collect();
        assert_eq!(
            scopes,
            std::collections::HashSet::from(["mail.read", "offline_access"])
        );
    }

    #[test]
    fn oauth_state_comparison_rejects_changes_and_length_mismatches() {
        assert!(constant_time_eq("one-time-state", "one-time-state"));
        assert!(!constant_time_eq("one-time-state", "one-time-statf"));
        assert!(!constant_time_eq("one-time-state", "short"));
    }

    #[tokio::test]
    async fn callback_status_cancellation_atomically_expires_pending_state() {
        let test = test_state();
        let state_key = insert_pending_flow(&test.state, now_timestamp()).await;
        let headers = authenticated_headers(&test.state);

        let Json(pending) = oauth_callback_status(
            State(test.state.clone()),
            headers.clone(),
            Json(OAuthCallbackStatusArgs {
                state: state_key.clone(),
                cancel_pending: false,
            }),
        )
        .await
        .unwrap();
        assert_eq!(pending, json!({ "status": "pending" }));

        let Json(cancelled) = oauth_callback_status(
            State(test.state.clone()),
            headers,
            Json(OAuthCallbackStatusArgs {
                state: state_key.clone(),
                cancel_pending: true,
            }),
        )
        .await
        .unwrap();
        assert_eq!(cancelled, json!({ "status": "expired" }));
        assert!(!test
            .state
            .oauth_pending
            .lock()
            .await
            .contains_key(&state_key));

        let replay = oauth_callback(
            State(test.state.clone()),
            Query(OAuthCallbackQuery {
                state: Some(state_key),
                code: Some("unused-code".to_string()),
                error: None,
                _error_description: None,
            }),
        )
        .await;
        let body = replay.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&body).contains("invalid, expired, or already used"));
    }

    #[tokio::test]
    async fn expired_pending_state_is_removed_before_callback() {
        let test = test_state();
        let state_key =
            insert_pending_flow(&test.state, now_timestamp() - PENDING_OAUTH_TTL_SECS - 1).await;

        let Json(status) = oauth_callback_status(
            State(test.state.clone()),
            authenticated_headers(&test.state),
            Json(OAuthCallbackStatusArgs {
                state: state_key.clone(),
                cancel_pending: false,
            }),
        )
        .await
        .unwrap();
        assert_eq!(status, json!({ "status": "expired" }));
        assert!(!test
            .state
            .oauth_pending
            .lock()
            .await
            .contains_key(&state_key));
    }

    #[tokio::test]
    async fn denied_callback_is_terminal_and_one_time() {
        let test = test_state();
        let state_key = insert_pending_flow(&test.state, now_timestamp()).await;

        let denied = oauth_callback(
            State(test.state.clone()),
            Query(OAuthCallbackQuery {
                state: Some(state_key.clone()),
                code: None,
                error: Some("access_denied".to_string()),
                _error_description: None,
            }),
        )
        .await;
        let denied_body = denied.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&denied_body).contains("access_denied"));

        let Json(status) = oauth_callback_status(
            State(test.state.clone()),
            authenticated_headers(&test.state),
            Json(OAuthCallbackStatusArgs {
                state: state_key.clone(),
                cancel_pending: false,
            }),
        )
        .await
        .unwrap();
        assert_eq!(status["status"], "error");

        let replay = oauth_callback(
            State(test.state.clone()),
            Query(OAuthCallbackQuery {
                state: Some(state_key),
                code: Some("unused-code".to_string()),
                error: None,
                _error_description: None,
            }),
        )
        .await;
        let replay_body = replay.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&replay_body).contains("invalid, expired, or already used"));
    }
}
