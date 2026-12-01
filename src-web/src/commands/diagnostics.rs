use regex::Regex;
use serde::Serialize;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Log files are rotated daily as `pebble-web.YYYY-MM-DD.log`.
pub const LOG_FILE_PREFIX: &str = "pebble-web";
pub const LOG_FILE_SUFFIX: &str = "log";
/// Number of daily log files kept on disk.
pub const LOG_MAX_FILES: usize = 7;
/// Pre-rotation log file name, still read if no rotated file exists yet.
const LEGACY_LOG_FILE_NAME: &str = "pebble-web.log";
const DEFAULT_LOG_MAX_BYTES: u64 = 64 * 1024;
const MAX_LOG_MAX_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AppLogSnapshot {
    pub path: String,
    pub content: String,
    pub truncated: bool,
}

pub fn app_log_dir(app_data_dir: &Path) -> PathBuf {
    app_data_dir.join("logs")
}

/// The most recent log file: the newest rotated `pebble-web.<date>.log`, or the
/// legacy `pebble-web.log` when no rotated file exists.
fn current_log_path(log_dir: &Path) -> PathBuf {
    let prefix = format!("{LOG_FILE_PREFIX}.");
    let suffix = format!(".{LOG_FILE_SUFFIX}");
    let newest_rotated = fs::read_dir(log_dir).ok().and_then(|entries| {
        entries
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| {
                name != LEGACY_LOG_FILE_NAME && name.starts_with(&prefix) && name.ends_with(&suffix)
            })
            // Date-stamped names sort chronologically.
            .max()
    });
    log_dir.join(newest_rotated.unwrap_or_else(|| LEGACY_LOG_FILE_NAME.to_string()))
}

fn email_pattern() -> &'static Regex {
    static EMAIL: OnceLock<Regex> = OnceLock::new();
    EMAIL.get_or_init(|| {
        Regex::new(r"[A-Za-z0-9._%+\-]+@[A-Za-z0-9\-]+(?:\.[A-Za-z0-9\-]+)+")
            .expect("email pattern is valid")
    })
}

/// Remove personal data from log text before it leaves the app: email
/// addresses and the user's home directory path.
fn redact_log_text(text: &str, home: Option<&Path>) -> String {
    let mut redacted = text.to_string();
    if let Some(home) = home {
        let home = home.to_string_lossy();
        let home = home.trim_end_matches(['/', '\\']);
        if home.len() > 1 {
            redacted = redacted.replace(home, "~");
            let alternate = if home.contains('\\') {
                home.replace('\\', "/")
            } else {
                home.replace('/', "\\")
            };
            redacted = redacted.replace(&alternate, "~");
        }
    }
    email_pattern()
        .replace_all(&redacted, "<email>")
        .into_owned()
}

fn read_log_tail(path: &Path, max_bytes: u64) -> Result<AppLogSnapshot, String> {
    let path_display = path.display().to_string();
    let Ok(metadata) = fs::metadata(path) else {
        return Ok(AppLogSnapshot {
            path: path_display,
            content: String::new(),
            truncated: false,
        });
    };

    let file_len = metadata.len();
    let truncated = file_len > max_bytes;
    let start = if truncated { file_len - max_bytes } else { 0 };
    let mut file = fs::File::open(path).map_err(|e| format!("Failed to open app log: {e}"))?;
    file.seek(SeekFrom::Start(start))
        .map_err(|e| format!("Failed to seek app log: {e}"))?;

    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|e| format!("Failed to read app log: {e}"))?;

    Ok(AppLogSnapshot {
        path: path_display,
        content: String::from_utf8_lossy(&bytes).into_owned(),
        truncated,
    })
}

fn redact_snapshot(snapshot: AppLogSnapshot, home: Option<&Path>) -> AppLogSnapshot {
    AppLogSnapshot {
        path: redact_log_text(&snapshot.path, home),
        content: redact_log_text(&snapshot.content, home),
        truncated: snapshot.truncated,
    }
}

use crate::{error::ApiError, state::AppStateRef};
use serde_json::Value;

pub async fn read_app_log(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    #[derive(serde::Deserialize)]
    struct Args {
        max_bytes: Option<u64>,
    }
    let args: Args = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid read_app_log args: {e}")))?;
    let max_bytes = args
        .max_bytes
        .unwrap_or(DEFAULT_LOG_MAX_BYTES)
        .clamp(1, MAX_LOG_MAX_BYTES);
    let snapshot = crate::blocking::run_blocking(move || {
        let snapshot = read_log_tail(
            &current_log_path(&app_log_dir(&state.config.data_dir)),
            max_bytes,
        )
        .map_err(pebble_core::PebbleError::Internal)?;
        let home = std::env::var_os("HOME").map(PathBuf::from);
        Ok(redact_snapshot(snapshot, home.as_deref()))
    })
    .await?;
    serde_json::to_value(snapshot).map_err(ApiError::from_serialize)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_log_path() -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time should be available")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "pebble-diagnostics-test-{}-{nonce}.log",
            std::process::id()
        ))
    }

    #[test]
    fn redaction_removes_emails_and_home_dir() {
        let home = std::path::Path::new("/Users/alice");
        let text = "sync alice.smith+tag@example.co.uk at /Users/alice/Library/x and C:\\Users\\bob ok bob@host.io";
        let redacted = super::redact_log_text(text, Some(home));

        assert!(!redacted.contains("alice.smith"));
        assert!(!redacted.contains("example.co.uk"));
        assert!(!redacted.contains("bob@host.io"));
        assert!(!redacted.contains("/Users/alice"));
        assert!(redacted.contains("~/Library/x"));
        assert_eq!(redacted.matches("<email>").count(), 2);
    }

    #[test]
    fn current_log_path_prefers_newest_rotated_file() {
        let dir = temp_log_path();
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(super::current_log_path(&dir), dir.join("pebble-web.log"));

        fs::write(dir.join("pebble-web.log"), "legacy").unwrap();
        fs::write(dir.join("pebble-web.2026-11-24.log"), "old").unwrap();
        fs::write(dir.join("pebble-web.2026-11-25.log"), "new").unwrap();
        fs::write(dir.join("other.2027-01-01.log"), "x").unwrap();

        assert_eq!(
            super::current_log_path(&dir),
            dir.join("pebble-web.2026-11-25.log")
        );
        let _ = fs::remove_dir_all(dir);
    }
}
