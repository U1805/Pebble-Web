//! Local MCP (#107, M4): Pebble listens on a private local socket (a named
//! pipe on Windows) only while the user has it turned on. MCP clients
//! reach it through the `--mcp` bridge.
//!
//! - **Pairing**: a new client asks to pair; Pebble asks the user, who
//!   picks the accounts and a level for each. Pebble then issues a token
//!   and keeps only its SHA-256 hash.
//! - **Every call** carries the token and is checked against the grant
//!   (see [`tools`]); calls are rate limited per client and recorded in
//!   the audit log without content.
//! - **Trust boundary**: any process of the same user can ask to pair, so
//!   every new pairing needs the user's approval in Pebble. Both ends check
//!   that the other runs as this user (socket in a private folder plus a
//!   peer check on Unix; an owner-only pipe plus a server check on
//!   Windows; see [`pebble_mcp::local`]). What can't be checked: the client
//!   name is self-reported and any program running as the user can read
//!   the stored token, so a grant really means "programs of this user",
//!   not "only this app". The pairing dialog and Settings say so.

pub(crate) mod server;
pub(crate) mod tools;

use pebble_mcp::{Bridge, SocketConnector, TokenFile, TokenStore};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

pub(crate) const PAIR_EVENT: &str = "mcp:pair-request";
pub(crate) const CHANGED_EVENT: &str = "mcp:changed";

pub(crate) fn token_hash(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

/// A fresh random token (256 bits).
pub(crate) fn new_token() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    format!("pmcp_{}", hex::encode(bytes))
}

fn short_hash(text: &str) -> String {
    hex::encode(&Sha256::digest(text.as_bytes())[..6])
}

/// Where Pebble listens for this profile. Unix socket paths must stay
/// short (about 100 bytes), so long data directories fall back to a
/// per-user private folder (never a shared temporary folder directly; the
/// listener checks the folder before binding). On Windows the pipe name
/// carries the user's SID, so users don't share a name.
pub(crate) fn endpoint_for(data_dir: &Path) -> String {
    #[cfg(windows)]
    {
        let user = pebble_mcp::local::current_user_sid().unwrap_or_default();
        windows_pipe_name(&user, data_dir)
    }
    #[cfg(not(windows))]
    {
        let in_data = data_dir.join("mcp.sock");
        if in_data.to_string_lossy().len() < 100 {
            return in_data.to_string_lossy().into_owned();
        }
        pebble_mcp::local::private_runtime_dir()
            .join(format!("{}.sock", short_hash(&data_dir.to_string_lossy())))
            .to_string_lossy()
            .into_owned()
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn windows_pipe_name(user_sid: &str, data_dir: &Path) -> String {
    let hash = short_hash(&data_dir.to_string_lossy());
    if user_sid.is_empty() {
        format!(r"\\.\pipe\pebble-mcp-{hash}")
    } else {
        format!(r"\\.\pipe\pebble-mcp-{user_sid}-{hash}")
    }
}

/// The program an MCP client should start: inside an AppImage that's the
/// AppImage itself (`$APPIMAGE`), not the temporary mount it runs from.
fn client_program(appimage: Option<std::ffi::OsString>) -> String {
    if let Some(appimage) = appimage.filter(|p| !p.is_empty()) {
        return std::path::PathBuf::from(appimage)
            .to_string_lossy()
            .into_owned();
    }
    std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "pebble".into())
}

/// The command an MCP client should run.
pub(crate) fn client_command(
    endpoint: &str,
    data_dir: &Path,
) -> pebble_core::Result<(String, Vec<String>)> {
    let appimage = if cfg!(target_os = "linux") {
        std::env::var_os("APPIMAGE")
    } else {
        None
    };
    let directory = data_dir
        .canonicalize()
        .map_err(|error| pebble_core::PebbleError::Internal(error.to_string()))?;
    Ok((
        client_program(appimage),
        vec![
            "--mcp".into(),
            "--endpoint".into(),
            endpoint.to_string(),
            "--data-dir".into(),
            directory.to_string_lossy().into_owned(),
        ],
    ))
}

/// Shared private-file storage, with lazy import of existing encrypted bridge credentials.
struct BridgeTokens {
    file: TokenFile,
    legacy: PathBuf,
    endpoint: String,
}

impl BridgeTokens {
    fn new(data_dir: &Path, endpoint: String) -> Self {
        Self {
            file: TokenFile::new(Some(data_dir.join("pebble-mcp").join("tokens.json"))),
            legacy: data_dir.join("mcp-bridge"),
            endpoint,
        }
    }

    fn key(&self, client: &str) -> String {
        format!("{}|{client}", self.endpoint)
    }

    fn legacy_path(&self, client: &str) -> PathBuf {
        self.legacy.join(token_hash(&self.key(client)))
    }
}

impl TokenStore for BridgeTokens {
    fn get(&self, client: &str) -> Option<String> {
        let key = self.key(client);
        if let Some(token) = self.file.get(&key) {
            return Some(token);
        }
        let path = self.legacy_path(client);
        let encrypted = std::fs::read(&path).ok()?;
        let old_key = std::fs::read_to_string(self.legacy.join("encryption.key")).ok()?;
        let crypto = pebble_crypto::CryptoService::from_key(
            hex::decode(old_key.trim()).ok()?.try_into().ok()?,
        );
        crypto.reject_legacy_ciphertext();
        let plaintext = crypto
            .decrypt_for("web.mcp.bridge.token", &token_hash(&key), &encrypted)
            .ok()?;
        let token = String::from_utf8(plaintext).ok()?;
        if self.file.set(&key, &token).is_ok() {
            let _ = std::fs::remove_file(path);
        }
        Some(token)
    }

    fn set(&self, client: &str, token: &str) {
        match self.file.set(&self.key(client), token) {
            Ok(()) => {
                let _ = std::fs::remove_file(self.legacy_path(client));
            }
            Err(error) => {
                eprintln!("pebble-web MCP: couldn't save the private bridge credential ({error})")
            }
        }
    }

    fn delete(&self, client: &str) {
        self.file.delete(&self.key(client));
        let _ = std::fs::remove_file(self.legacy_path(client));
    }
}

/// Bridge mode runs before service configuration and logging; stdout is native MCP JSON-RPC only.
pub fn cli_main(args: &[String]) -> i32 {
    let value = |name: &str| {
        args.windows(2)
            .find(|pair| pair[0] == name)
            .map(|pair| pair[1].clone())
    };
    let Some(endpoint) = value("--endpoint") else {
        eprintln!("pebble-web MCP: missing --endpoint; copy the configuration from Settings → Connections");
        return 2;
    };
    let data_dir = value("--data-dir")
        .or_else(|| std::env::var("PEBBLE_DATA_DIR").ok())
        .map(PathBuf::from);
    let Some(data_dir) = data_dir else {
        eprintln!("pebble-web MCP: missing --data-dir; copy the configuration from Settings → Connections");
        return 2;
    };
    let tokens = BridgeTokens::new(&data_dir, endpoint.clone());
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(_) => {
            eprintln!("pebble-web MCP: couldn't start the bridge runtime");
            return 1;
        }
    };
    runtime.block_on(async move {
        let bridge = Bridge::new(SocketConnector::new(endpoint), tokens);
        match pebble_mcp::run_stdio(bridge, tokio::io::stdin(), tokio::io::stdout()).await {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("pebble-web MCP: {error}");
                1
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_credentials_migrate_with_scope_and_preserve_newer_tokens() {
        let directory =
            std::env::temp_dir().join(format!("pebble-mcp-migration-{}", pebble_core::new_id()));
        std::fs::create_dir_all(&directory).unwrap();
        let service_key = "13".repeat(32);
        std::fs::write(directory.join("encryption.key"), &service_key).unwrap();
        let bridge = BridgeTokens::new(&directory, "/profile/a/mcp.sock".into());
        let crypto = crate::crypto::load_or_create_file_crypto(&bridge.legacy).unwrap();
        let token = "pmcp_existing_client_credential";
        let encrypted = crypto
            .encrypt_for(
                "web.mcp.bridge.token",
                &token_hash(&bridge.key("MCP Client")),
                token.as_bytes(),
            )
            .unwrap();
        let legacy = bridge.legacy_path("MCP Client");
        std::fs::write(&legacy, &encrypted).unwrap();
        assert_eq!(bridge.get("MCP Client").as_deref(), Some(token));
        assert!(!legacy.exists());
        let reopened = BridgeTokens::new(&directory, bridge.endpoint.clone());
        assert_eq!(reopened.get("MCP Client").as_deref(), Some(token));

        std::fs::write(bridge.legacy_path("Other client"), &encrypted).unwrap();
        assert!(bridge.get("Other client").is_none());
        let other = BridgeTokens::new(&directory, "/profile/b/mcp.sock".into());
        std::fs::write(other.legacy_path("MCP Client"), &encrypted).unwrap();
        assert!(other.get("MCP Client").is_none());
        bridge.set("MCP Client", "newer-token");
        std::fs::write(&legacy, &encrypted).unwrap();
        assert_eq!(bridge.get("MCP Client").as_deref(), Some("newer-token"));
        bridge.delete("MCP Client");
        assert!(bridge.get("MCP Client").is_none());
        assert!(!legacy.exists());

        let current_file = directory.join("pebble-mcp/tokens.json");
        std::fs::remove_file(&current_file).unwrap();
        std::fs::create_dir(&current_file).unwrap();
        std::fs::write(&legacy, &encrypted).unwrap();
        assert_eq!(bridge.get("MCP Client").as_deref(), Some(token));
        assert!(
            legacy.exists(),
            "failed persistence keeps the original credential"
        );
        std::fs::remove_dir(&current_file).unwrap();
        assert_eq!(bridge.get("MCP Client").as_deref(), Some(token));
        assert!(!legacy.exists());
        assert_eq!(
            std::fs::read_to_string(directory.join("encryption.key")).unwrap(),
            service_key
        );
        std::fs::remove_dir_all(directory).unwrap();
    }
}
