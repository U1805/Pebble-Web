use pebble_core::PebbleError;
use pebble_oauth::OAuthConfig;
use std::path::PathBuf;

/// 服务启动时从进程环境读取配置，变量名与 Compose 配置一致。
#[derive(Clone)]
pub struct Config {
    pub port: u16,
    pub data_dir: PathBuf,
    pub password_hash: String,
    pub jwt_secret: String,
    pub sync_interval_secs: u64,
    pub static_dir: PathBuf,
    pub oauth: OAuthSettings,
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let password = std::env::var("PEBBLE_PASSWORD")
            .map_err(|_| "PEBBLE_PASSWORD env var is required".to_string())?;
        let jwt_secret = std::env::var("PEBBLE_JWT_SECRET")
            .map_err(|_| "PEBBLE_JWT_SECRET env var is required".to_string())?;

        if is_insecure_jwt_secret(&jwt_secret) {
            return Err(
                "PEBBLE_JWT_SECRET must be at least 32 chars and not a placeholder".to_string(),
            );
        }
        if is_insecure_default_password(&password) {
            return Err("PEBBLE_PASSWORD must be changed from the default value".to_string());
        }

        let port = std::env::var("PEBBLE_PORT")
            .unwrap_or_else(|_| "8080".to_string())
            .parse::<u16>()
            .map_err(|e| format!("Invalid PEBBLE_PORT: {e}"))?;

        let data_dir =
            PathBuf::from(std::env::var("PEBBLE_DATA_DIR").unwrap_or_else(|_| "/data".to_string()));

        let sync_interval_secs = std::env::var("PEBBLE_SYNC_INTERVAL")
            .unwrap_or_else(|_| "300".to_string())
            .parse::<u64>()
            .map_err(|e| format!("Invalid PEBBLE_SYNC_INTERVAL: {e}"))?;

        let static_dir = PathBuf::from(
            std::env::var("PEBBLE_STATIC_DIR").unwrap_or_else(|_| "./dist".to_string()),
        );

        let password_hash = crate::auth::hash_password(&password)
            .map_err(|e| format!("Failed to hash password: {e}"))?;

        Ok(Self {
            port,
            data_dir,
            password_hash,
            jwt_secret,
            sync_interval_secs,
            static_dir,
            oauth: OAuthSettings::from_env(),
        })
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("pebble.db")
    }

    pub fn index_dir(&self) -> PathBuf {
        self.data_dir.join("index")
    }

    pub fn attachments_dir(&self) -> PathBuf {
        self.data_dir.join("attachments")
    }
}

fn is_insecure_default_password(password: &str) -> bool {
    matches!(password.trim(), "changeme" | "your-password-here")
}

fn is_insecure_jwt_secret(secret: &str) -> bool {
    let trimmed = secret.trim();
    matches!(
        trimmed,
        "change-this-to-a-random-string"
            | "generate-a-random-string-here"
            | "your-random-secret-at-least-32-chars"
    ) || trimmed.len() < 32
}

const CALLBACK_PATH: &str = "/api/v1/oauth/callback";

/// OAuth settings captured from the service environment at startup.
#[derive(Clone)]
pub struct OAuthSettings {
    gmail: OAuthConfig,
    outlook: OAuthConfig,
    redirect_url: String,
    test_base_url: Option<String>,
}

impl Default for OAuthSettings {
    fn default() -> Self {
        Self::from_lookup(|_| None)
    }
}

impl OAuthSettings {
    pub(crate) fn from_env() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let value = |key| lookup(key).filter(|value| !is_placeholder(value));
        #[cfg(debug_assertions)]
        let test_base_url = value("PEBBLE_OAUTH_TEST_BASE_URL");
        #[cfg(not(debug_assertions))]
        let test_base_url = None;
        Self {
            gmail: OAuthConfig {
                client_id: value("GOOGLE_CLIENT_ID").unwrap_or_default(),
                client_secret: value("GOOGLE_CLIENT_SECRET"),
                auth_url: "https://accounts.google.com/o/oauth2/v2/auth".into(),
                token_url: "https://oauth2.googleapis.com/token".into(),
                scopes: vec![
                    "https://mail.google.com/".into(),
                    "https://www.googleapis.com/auth/userinfo.email".into(),
                    "https://www.googleapis.com/auth/userinfo.profile".into(),
                ],
                redirect_port: 0,
            },
            outlook: OAuthConfig {
                client_id: value("MICROSOFT_CLIENT_ID").unwrap_or_default(),
                client_secret: value("MICROSOFT_CLIENT_SECRET"),
                auth_url: "https://login.microsoftonline.com/common/oauth2/v2.0/authorize".into(),
                token_url: "https://login.microsoftonline.com/common/oauth2/v2.0/token".into(),
                scopes: vec![
                    "https://graph.microsoft.com/Mail.ReadWrite".into(),
                    "https://graph.microsoft.com/Mail.Send".into(),
                    "https://graph.microsoft.com/User.Read".into(),
                    "offline_access".into(),
                ],
                redirect_port: 0,
            },
            redirect_url: value("PEBBLE_OAUTH_REDIRECT_URL").unwrap_or_default(),
            test_base_url,
        }
    }

    pub(crate) fn for_provider(&self, provider: &str) -> Result<OAuthConfig, PebbleError> {
        let mut config = match provider {
            "gmail" => self.gmail.clone(),
            "outlook" => self.outlook.clone(),
            _ => return Err(PebbleError::UnsupportedProvider(provider.into())),
        };
        if config.client_id.is_empty() {
            return Err(PebbleError::Internal(format!(
                "OAuth client_id for '{provider}' is not configured. Set the appropriate environment variable before starting the OAuth flow."
            )));
        }
        config.auth_url = self.provider_url(provider, "authorize", &config.auth_url);
        config.token_url = self.provider_url(provider, "token", &config.token_url);
        Ok(config)
    }

    pub(crate) fn provider_url(
        &self,
        provider: &str,
        endpoint: &str,
        production_url: &str,
    ) -> String {
        self.test_base_url
            .as_deref()
            .map(str::trim)
            .map(|base| base.trim_end_matches('/'))
            .filter(|base| !base.is_empty())
            .map(|base| format!("{base}/{provider}/{endpoint}"))
            .unwrap_or_else(|| production_url.into())
    }

    pub(crate) fn redirect_url(&self) -> Result<String, String> {
        if self.redirect_url.trim().is_empty() {
            return Err("PEBBLE_OAUTH_REDIRECT_URL is required for Web OAuth".into());
        }
        let url = url::Url::parse(&self.redirect_url)
            .map_err(|e| format!("invalid PEBBLE_OAUTH_REDIRECT_URL: {e}"))?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            return Err("PEBBLE_OAUTH_REDIRECT_URL must be an absolute HTTP(S) URL".into());
        }
        if url.path() != CALLBACK_PATH {
            return Err(format!(
                "PEBBLE_OAUTH_REDIRECT_URL must end with {CALLBACK_PATH}"
            ));
        }
        Ok(self.redirect_url.clone())
    }
}

fn is_placeholder(value: &str) -> bool {
    let value = value.trim();
    value.is_empty()
        || value.eq_ignore_ascii_case("YOUR_CLIENT_ID")
        || value.eq_ignore_ascii_case("YOUR_CLIENT_SECRET")
        || value.ends_with("_PLACEHOLDER")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_providers_share_the_startup_snapshot_and_validate_redirects() {
        let settings = OAuthSettings::from_lookup(|key| match key {
            "GOOGLE_CLIENT_ID" => Some("google-client".into()),
            "GOOGLE_CLIENT_SECRET" => Some("YOUR_CLIENT_SECRET".into()),
            "PEBBLE_OAUTH_REDIRECT_URL" => {
                Some("https://mail.example.test/api/v1/oauth/callback".into())
            }
            _ => None,
        });
        let gmail = settings.for_provider("gmail").unwrap();
        assert_eq!(gmail.client_id, "google-client");
        assert!(gmail.client_secret.is_none());
        assert!(settings.for_provider("outlook").is_err());
        assert_eq!(
            settings.redirect_url().unwrap(),
            "https://mail.example.test/api/v1/oauth/callback"
        );
        for redirect in [
            "",
            "file:///api/v1/oauth/callback",
            "https://mail.example.test/wrong",
        ] {
            let settings = OAuthSettings::from_lookup(|key| {
                (key == "PEBBLE_OAUTH_REDIRECT_URL").then(|| redirect.into())
            });
            assert!(settings.redirect_url().is_err());
        }
    }
}
