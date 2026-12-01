//! Short-lived, authenticated browser downloads of server-generated files.

use axum::{
    body::Body,
    extract::{Path, State},
    http::{header, HeaderMap},
    response::Response,
};
use pebble_core::{new_id, PebbleError, Result};
use serde::Serialize;
use std::{
    collections::HashMap,
    path::{Path as FilePath, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio_util::io::ReaderStream;

use crate::{auth, error::ApiError, state::AppStateRef};

const TTL: Duration = Duration::from_secs(15 * 60);
pub(crate) const MAX_TRANSFER_BYTES: u64 = 512 * 1024 * 1024;

/// An operation keeps its directory alive until all download tickets expire.
pub(crate) struct TransferDirectory(pub PathBuf);

impl TransferDirectory {
    pub(crate) fn new(data_dir: &FilePath) -> Result<Arc<Self>> {
        std::fs::create_dir_all(data_dir).map_err(io_error)?;
        let root = data_dir.join("web_transfers");
        std::fs::create_dir_all(&root).map_err(io_error)?;
        validate_transfer_root(&root)?;
        let directory = root.join(new_id());
        std::fs::create_dir(&directory).map_err(io_error)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))
                .map_err(io_error)?;
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700))
                .map_err(io_error)?;
        }
        Ok(Arc::new(Self(directory)))
    }
}

fn validate_transfer_root(root: &FilePath) -> Result<()> {
    let kind = std::fs::symlink_metadata(root)
        .map_err(io_error)?
        .file_type();
    if !kind.is_dir() || kind.is_symlink() {
        return Err(PebbleError::Validation(
            "Browser transfer storage must be a regular directory".into(),
        ));
    }
    Ok(())
}

/// Tickets and selections belong to a service lifetime. Reclaim its orphan files
/// before accepting requests after a restart, keeping durable mail untouched.
pub(crate) fn recover(data_dir: &FilePath) -> Result<()> {
    let root = data_dir.join("web_transfers");
    if !root.exists() {
        return Ok(());
    }
    validate_transfer_root(&root)?;
    for entry in std::fs::read_dir(root).map_err(io_error)? {
        let entry = entry.map_err(io_error)?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.len() == 36
            && name.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
            && entry.file_type().map_err(io_error)?.is_dir()
        {
            std::fs::remove_dir_all(entry.path()).map_err(io_error)?;
        }
    }
    Ok(())
}

impl Drop for TransferDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone)]
struct PendingDownload {
    path: PathBuf,
    filename: String,
    expires: Instant,
    _directory: Arc<TransferDirectory>,
}

#[derive(Default)]
pub(crate) struct FileTransfers(Mutex<HashMap<String, PendingDownload>>);

#[derive(Serialize)]
pub(crate) struct DownloadTicket {
    pub id: String,
    pub filename: String,
}

fn io_error(error: std::io::Error) -> PebbleError {
    PebbleError::Storage(format!("Browser file transfer failed: {}", error.kind()))
}

impl FileTransfers {
    pub(crate) fn register(
        &self,
        directory: Arc<TransferDirectory>,
        path: PathBuf,
        filename: String,
    ) -> Result<DownloadTicket> {
        let canonical = path.canonicalize().map_err(io_error)?;
        let root = directory.0.canonicalize().map_err(io_error)?;
        if !canonical.starts_with(&root)
            || !canonical.is_file()
            || std::fs::symlink_metadata(&path)
                .map_err(io_error)?
                .file_type()
                .is_symlink()
        {
            return Err(PebbleError::Validation(
                "Invalid browser download file".into(),
            ));
        }
        let mut pending = self
            .0
            .lock()
            .map_err(|_| PebbleError::Internal("File transfer state unavailable".into()))?;
        pending.retain(|_, download| download.expires > Instant::now());
        if pending.len() >= 64 {
            return Err(PebbleError::Validation(
                "Too many pending downloads; retry after existing downloads expire".into(),
            ));
        }
        let id = new_id();
        pending.insert(
            id.clone(),
            PendingDownload {
                path: canonical,
                filename: filename.clone(),
                expires: Instant::now() + TTL,
                _directory: directory,
            },
        );
        Ok(DownloadTicket { id, filename })
    }

    pub(crate) fn prune(&self) {
        if let Ok(mut pending) = self.0.lock() {
            pending.retain(|_, download| download.expires > Instant::now());
        }
    }
}

/// Package a set of files as one browser download, preserving each filename.
pub(crate) fn zip_directory(directory: &TransferDirectory) -> Result<PathBuf> {
    let target = directory.0.join(".download.zip");
    let file = std::fs::File::create(&target).map_err(io_error)?;
    let mut zip = zip::ZipWriter::new(file);
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let mut paths = std::fs::read_dir(&directory.0)
        .map_err(io_error)?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(io_error)?;
    paths.sort_by_key(|entry| entry.file_name());
    let mut total = 0u64;
    for entry in paths {
        if entry.path() == target || !entry.file_type().map_err(io_error)?.is_file() {
            continue;
        }
        let mut source = std::fs::File::open(entry.path()).map_err(io_error)?;
        total = total
            .checked_add(source.metadata().map_err(io_error)?.len())
            .ok_or_else(|| PebbleError::Validation("Download exceeds 512 MiB".into()))?;
        if total > MAX_TRANSFER_BYTES {
            return Err(PebbleError::Validation("Download exceeds 512 MiB".into()));
        }
        zip.start_file(entry.file_name().to_string_lossy(), options)
            .map_err(|_| PebbleError::Storage("Could not package browser download".into()))?;
        std::io::copy(&mut source, &mut zip).map_err(io_error)?;
    }
    zip.finish()
        .map_err(|_| PebbleError::Storage("Could not finish browser download".into()))?;
    Ok(target)
}

pub(crate) async fn download(
    State(state): State<AppStateRef>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> std::result::Result<Response, ApiError> {
    auth::require_auth(&state, &headers)?;
    state.file_transfers.prune();
    let file = state
        .file_transfers
        .0
        .lock()
        .map_err(|_| ApiError::Internal("File transfer state unavailable".into()))?
        .get(&id)
        .cloned()
        .ok_or_else(|| ApiError::NotFound("Download expired; prepare it again".into()))?;
    let source = tokio::fs::File::open(&file.path)
        .await
        .map_err(|_| ApiError::NotFound("Download file unavailable".into()))?;
    let length = source
        .metadata()
        .await
        .map_err(|_| ApiError::Internal("Download metadata unavailable".into()))?
        .len();
    let encoded: String = file
        .filename
        .bytes()
        .map(|byte| format!("%{byte:02X}"))
        .collect();
    Response::builder()
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, length)
        .header(header::CACHE_CONTROL, "no-store")
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename*=UTF-8''{encoded}"),
        )
        .body(Body::from_stream(ReaderStream::new(source)))
        .map_err(|_| ApiError::Internal("Could not prepare browser download".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestState;

    #[test]
    fn expired_ticket_releases_its_files_and_restart_recovers_only_transfer_directories() {
        let state = TestState::new();
        let directory = TransferDirectory::new(&state.config.data_dir).unwrap();
        let path = directory.0.join("mail.eml");
        std::fs::write(&path, b"private mail").unwrap();
        let root = directory.0.clone();
        let ticket = state
            .file_transfers
            .register(directory, path, "mail.eml".into())
            .unwrap();
        state
            .file_transfers
            .0
            .lock()
            .unwrap()
            .get_mut(&ticket.id)
            .unwrap()
            .expires = Instant::now();
        state.file_transfers.prune();
        assert!(!root.exists());

        let directory = TransferDirectory::new(&state.config.data_dir).unwrap();
        let root = directory.0.clone();
        std::fs::write(root.join("orphan.eml"), b"orphan").unwrap();
        let durable = state.config.data_dir.join("durable-mail");
        std::fs::write(&durable, b"preserved").unwrap();
        recover(&state.config.data_dir).unwrap();
        assert!(!root.exists());
        assert_eq!(std::fs::read(durable).unwrap(), b"preserved");
    }

    #[cfg(unix)]
    #[test]
    fn transfer_root_symlink_cannot_write_or_clean_another_directory() {
        let state = TestState::new();
        std::fs::create_dir_all(&state.config.data_dir).unwrap();
        let outside = state.config.data_dir.join("outside");
        std::fs::create_dir(&outside).unwrap();
        let marker = outside.join("keep");
        std::fs::write(&marker, b"preserved").unwrap();
        std::os::unix::fs::symlink(&outside, state.config.data_dir.join("web_transfers")).unwrap();
        assert!(TransferDirectory::new(&state.config.data_dir).is_err());
        assert!(recover(&state.config.data_dir).is_err());
        assert_eq!(std::fs::read(marker).unwrap(), b"preserved");
    }
}
