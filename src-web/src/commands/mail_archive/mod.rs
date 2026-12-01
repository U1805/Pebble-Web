#[path = "../../../../src-tauri/src/commands/mail_archive/codec.rs"]
mod codec;
pub mod export;

use crate::blocking::run_blocking_core;
use crate::file_transfers::TransferDirectory;
use crate::state::AppStateRef;
use codec::{fingerprint, invalid, io_error, MAX_FILES, MAX_MESSAGES, MAX_TOTAL_BYTES};
use pebble_core::{PebbleError, Result};
use pebble_store::{mail_archive::*, Store};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

#[derive(Default)]
pub struct ArchiveJobs {
    selection: Mutex<Option<UploadedSelection>>,
    jobs: Mutex<HashMap<String, Arc<AtomicBool>>>,
}

#[derive(Clone)]
struct UploadedSelection {
    id: String,
    paths: Vec<PathBuf>,
    _directory: Arc<TransferDirectory>,
}

#[derive(Clone, Serialize)]
pub struct ArchiveFileInfo {
    pub name: String,
    pub bytes: u64,
}
#[derive(Serialize)]
pub struct ArchiveSelection {
    pub id: String,
    pub files: Vec<ArchiveFileInfo>,
}
#[derive(Clone, Default, Serialize)]
pub struct ArchiveReport {
    pub processed: usize,
    pub imported: usize,
    pub duplicates: usize,
    pub failed: usize,
    pub cancelled: bool,
    pub errors: Vec<String>,
}
#[derive(Clone, Serialize)]
pub struct ArchiveProgress {
    pub job_id: String,
    pub processed: usize,
    pub imported: usize,
    pub duplicates: usize,
    pub failed: usize,
}

#[derive(Deserialize)]
pub struct ArchiveImportRequest {
    pub job_id: String,
    pub selection_id: String,
    pub archive_id: String,
    pub folder_id: String,
    pub preview: bool,
}

fn locked() -> PebbleError {
    PebbleError::Internal("Archive state unavailable".into())
}

impl ArchiveJobs {
    fn register(&self, id: &str) -> Result<Arc<AtomicBool>> {
        let mut jobs = self.jobs.lock().map_err(|_| locked())?;
        if id.len() > 100 || id.is_empty() || jobs.len() >= 2 || jobs.contains_key(id) {
            return Err(invalid("Archive job already running or invalid"));
        }
        let flag = Arc::new(AtomicBool::new(false));
        jobs.insert(id.into(), flag.clone());
        Ok(flag)
    }
    fn finish(&self, id: &str) {
        if let Ok(mut jobs) = self.jobs.lock() {
            jobs.remove(id);
        }
    }
}

fn source_file(path: &Path) -> Result<File> {
    if !path.is_absolute()
        || !std::fs::symlink_metadata(path)
            .map_err(io_error)?
            .file_type()
            .is_file()
    {
        return Err(invalid(
            "Archive source must be a regular, non-symlink file",
        ));
    }
    let extension = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if extension != "eml" && extension != "mbox" {
        return Err(invalid("Choose .eml or .mbox files"));
    }
    let file = File::open(path).map_err(io_error)?;
    if !file.metadata().map_err(io_error)?.is_file() {
        return Err(invalid("Archive source is not a regular file"));
    }
    Ok(file)
}

pub async fn mail_archive_list(state: AppStateRef) -> Result<Vec<MailArchive>> {
    run_blocking_core(move || state.store.list_mail_archives()).await
}
pub async fn mail_archive_create(
    state: AppStateRef,
    account_id: String,
    name: String,
) -> Result<MailArchive> {
    run_blocking_core(move || state.store.create_mail_archive(&account_id, &name)).await
}
pub async fn mail_archive_folders(
    state: AppStateRef,
    archive_id: String,
) -> Result<Vec<ArchiveFolder>> {
    run_blocking_core(move || state.store.list_archive_folders(&archive_id)).await
}
pub async fn mail_archive_create_folder(
    state: AppStateRef,
    archive_id: String,
    name: String,
) -> Result<ArchiveFolder> {
    run_blocking_core(move || state.store.create_archive_folder(&archive_id, &name)).await
}
pub async fn mail_archive_messages(
    state: AppStateRef,
    archive_id: String,
    folder_id: Option<String>,
    query: String,
    offset: u32,
) -> Result<Vec<ArchiveMessageSummary>> {
    run_blocking_core(move || {
        state
            .store
            .list_archive_messages(&archive_id, folder_id.as_deref(), &query, offset)
    })
    .await
}
pub async fn mail_archive_read(
    state: AppStateRef,
    archive_id: String,
    message_id: String,
) -> Result<ArchiveMessageDetail> {
    run_blocking_core(move || state.store.get_archive_message(&archive_id, &message_id)).await
}
pub async fn mail_archive_update(
    state: AppStateRef,
    archive_id: String,
    message_id: String,
    folder_id: String,
    is_read: bool,
    is_starred: bool,
) -> Result<()> {
    run_blocking_core(move || {
        state.store.update_archive_message(
            &archive_id,
            &message_id,
            &folder_id,
            is_read,
            is_starred,
        )
    })
    .await
}
pub async fn mail_archive_delete(
    state: AppStateRef,
    archive_id: String,
    message_id: String,
) -> Result<()> {
    run_blocking_core(move || state.store.delete_archive_message(&archive_id, &message_id)).await
}
pub async fn mail_archive_cancel(jobs: &ArchiveJobs, job_id: String) -> Result<()> {
    if let Some(flag) = jobs.jobs.lock().map_err(|_| locked())?.get(&job_id) {
        flag.store(true, Ordering::Release);
    }
    Ok(())
}

pub async fn mail_archive_import(
    state: AppStateRef,
    request: ArchiveImportRequest,
) -> Result<ArchiveReport> {
    let jobs = &state.archive_jobs;
    let selection = {
        let selected = jobs.selection.lock().map_err(|_| locked())?;
        let selection = selected
            .as_ref()
            .ok_or_else(|| invalid("Choose archive files first"))?;
        if selection.id != request.selection_id {
            return Err(invalid("Archive selection expired; choose files again"));
        }
        selection.clone()
    };
    let paths = selection.paths.clone();
    let cancel = jobs.register(&request.job_id)?;
    let job_id = request.job_id.clone();
    let store = state.store.clone();
    let emitter = state.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _selection = selection;
        run_import(
            &store,
            &paths,
            &request.archive_id,
            &request.folder_id,
            request.preview,
            &cancel,
            |report| {
                let _ = emitter.emit(
                    "mail-archive:progress",
                    ArchiveProgress {
                        job_id: request.job_id.clone(),
                        processed: report.processed,
                        imported: report.imported,
                        duplicates: report.duplicates,
                        failed: report.failed,
                    },
                );
            },
        )
    })
    .await
    .map_err(|_| PebbleError::Internal("Archive worker failed".into()));
    jobs.finish(&job_id);
    result?
}

struct BoundedFile {
    file: File,
    remaining: u64,
}
impl Read for BoundedFile {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            let mut probe = [0u8];
            return if self.file.read(&mut probe)? == 0 {
                Ok(0)
            } else {
                Err(std::io::Error::other("Archive source grew while reading"))
            };
        }
        let len = buffer.len().min(self.remaining as usize);
        let count = self.file.read(&mut buffer[..len])?;
        if count == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "Archive source shrank while reading",
            ));
        }
        self.remaining -= count as u64;
        Ok(count)
    }
}

fn run_import(
    store: &Store,
    paths: &[PathBuf],
    archive_id: &str,
    folder_id: &str,
    preview: bool,
    cancel: &AtomicBool,
    mut progress: impl FnMut(&ArchiveReport),
) -> Result<ArchiveReport> {
    if paths.is_empty() || paths.len() > MAX_FILES {
        return Err(invalid("Choose 1–64 archive files"));
    }
    if !store
        .list_archive_folders(archive_id)?
        .iter()
        .any(|f| f.id == folder_id)
    {
        return Err(invalid("Choose a local archive destination"));
    }
    let mut report = ArchiveReport::default();
    let mut total = 0u64;
    let mut seen = HashSet::new();
    for (file_index, path) in paths.iter().enumerate() {
        if cancel.load(Ordering::Acquire) {
            report.cancelled = true;
            break;
        }
        let mut process_file = || -> Result<()> {
            let file = source_file(path)?;
            let len = file.metadata().map_err(io_error)?.len();
            total = total
                .checked_add(len)
                .ok_or_else(|| invalid("Archive import exceeds 512 MiB"))?;
            if total > MAX_TOTAL_BYTES {
                return Err(invalid("Archive import exceeds 512 MiB"));
            }
            let reader = BufReader::new(BoundedFile {
                file,
                remaining: len,
            });
            let mut accept = |raw: Vec<u8>| -> Result<bool> {
                if cancel.load(Ordering::Acquire) {
                    report.cancelled = true;
                    return Ok(false);
                }
                if report.processed >= MAX_MESSAGES {
                    return Err(invalid("Archive import exceeds 10,000 messages"));
                }
                report.processed += 1;
                let result = (|| -> Result<bool> {
                    let (metadata, _) = codec::parse(&raw)?;
                    let hash = fingerprint(&raw);
                    let exists = if preview {
                        !seen.insert(hash.clone())
                            || store.archive_has_content(archive_id, &hash)?
                    } else {
                        !store
                            .insert_archive_message(archive_id, folder_id, &hash, &raw, &metadata)?
                    };
                    Ok(!exists)
                })();
                match result {
                    Ok(true) => report.imported += 1,
                    Ok(false) => report.duplicates += 1,
                    Err(error) => {
                        let number = report.processed;
                        record_failure(
                            &mut report,
                            format!("File {}, message {number}: {error}", file_index + 1),
                        );
                    }
                }
                progress(&report);
                Ok(true)
            };
            if path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .eq_ignore_ascii_case("eml")
            {
                accept(codec::read_eml(reader)?)?;
            } else {
                codec::read_mbox(reader, accept)?;
            }
            Ok(())
        };
        if let Err(error) = process_file() {
            record_failure(&mut report, format!("File {}: {error}", file_index + 1));
            progress(&report);
        }
        if report.processed >= MAX_MESSAGES || total > MAX_TOTAL_BYTES {
            if file_index + 1 < paths.len() {
                record_failure(
                    &mut report,
                    "Remaining files were not processed because an archive limit was reached"
                        .into(),
                );
                progress(&report);
            }
            break;
        }
    }
    report.cancelled |= cancel.load(Ordering::Acquire);
    Ok(report)
}

fn record_failure(report: &mut ArchiveReport, error: String) {
    report.failed += 1;
    if report.errors.len() < 100 {
        report.errors.push(error);
    }
}

pub(crate) async fn upload(
    axum::extract::State(state): axum::extract::State<AppStateRef>,
    headers: axum::http::HeaderMap,
    mut multipart: axum::extract::Multipart,
) -> std::result::Result<axum::Json<ArchiveSelection>, crate::error::ApiError> {
    use tokio::io::AsyncWriteExt;
    crate::auth::require_auth(&state, &headers)?;
    let directory = TransferDirectory::new(&state.config.data_dir)?;
    let mut paths = Vec::new();
    let mut infos = Vec::new();
    let mut total = 0u64;
    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|_| invalid("Invalid archive upload"))?
    {
        if field.name() != Some("files") {
            return Err(invalid("Expected archive files").into());
        }
        if paths.len() >= MAX_FILES {
            return Err(invalid("Choose at most 64 archive files").into());
        }
        let name = field
            .file_name()
            .unwrap_or("archive.eml")
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or("archive.eml")
            .to_string();
        let ext = Path::new(&name)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext != "eml" && ext != "mbox" {
            return Err(invalid("Choose .eml or .mbox files").into());
        }
        let path = directory
            .0
            .join(format!("{}.{}", pebble_core::new_id(), ext));
        let mut file = tokio::fs::File::create(&path).await.map_err(io_error)?;
        let mut bytes = 0u64;
        while let Some(chunk) = field
            .chunk()
            .await
            .map_err(|_| invalid("Invalid archive upload"))?
        {
            bytes += chunk.len() as u64;
            total += chunk.len() as u64;
            if total > MAX_TOTAL_BYTES {
                return Err(invalid("Archive files exceed 512 MiB").into());
            }
            file.write_all(&chunk).await.map_err(io_error)?;
        }
        file.flush().await.map_err(io_error)?;
        paths.push(path);
        infos.push(ArchiveFileInfo { name, bytes });
    }
    if paths.is_empty() {
        return Err(invalid("Choose 1–64 archive files").into());
    }
    let id = pebble_core::new_id();
    *state.archive_jobs.selection.lock().map_err(|_| locked())? = Some(UploadedSelection {
        id: id.clone(),
        paths,
        _directory: directory,
    });
    Ok(axum::Json(ArchiveSelection { id, files: infos }))
}

pub(crate) async fn dispatch_command(
    state: AppStateRef,
    command: &str,
    args: serde_json::Value,
) -> std::result::Result<serde_json::Value, crate::error::ApiError> {
    use serde_json::Value;
    macro_rules! call {
        ($function:ident, $($field:ident : $ty:ty),* $(,)?) => {{
            #[derive(Deserialize)]
            struct Args {
                $($field: $ty,)*
            }
            let args: Args = serde_json::from_value(args).map_err(|error| {
                crate::error::ApiError::BadRequest(format!("invalid {command} args: {error}"))
            })?;
            let result = $function(state, $(args.$field,)*).await?;
            serde_json::to_value(result).map_err(crate::error::ApiError::from_serialize)
        }};
    }
    match command {
        "mail_archive_list" => serde_json::to_value(mail_archive_list(state).await?)
            .map_err(crate::error::ApiError::from_serialize),
        "mail_archive_create" => call!(mail_archive_create, account_id: String, name: String),
        "mail_archive_folders" => call!(mail_archive_folders, archive_id: String),
        "mail_archive_create_folder" => {
            call!(mail_archive_create_folder, archive_id: String, name: String)
        }
        "mail_archive_messages" => {
            call!(mail_archive_messages, archive_id: String, folder_id: Option<String>, query: String, offset: u32)
        }
        "mail_archive_read" => call!(mail_archive_read, archive_id: String, message_id: String),
        "mail_archive_update" => {
            call!(mail_archive_update, archive_id: String, message_id: String, folder_id: String, is_read: bool, is_starred: bool)
        }
        "mail_archive_delete" => call!(mail_archive_delete, archive_id: String, message_id: String),
        "mail_archive_import" => call!(mail_archive_import, request: ArchiveImportRequest),
        "mail_archive_cancel" => {
            #[derive(Deserialize)]
            struct Args {
                job_id: String,
            }
            let args: Args = serde_json::from_value(args).map_err(|e| {
                crate::error::ApiError::BadRequest(format!("invalid {command} args: {e}"))
            })?;
            mail_archive_cancel(&state.archive_jobs, args.job_id).await?;
            Ok(Value::Null)
        }
        "mail_archive_export" => {
            #[derive(Deserialize)]
            struct Args {
                request: export::ArchiveExportRequest,
            }
            let args: Args = serde_json::from_value(args).map_err(|e| {
                crate::error::ApiError::BadRequest(format!("invalid {command} args: {e}"))
            })?;
            export::mail_archive_export(state, args.request).await
        }
        "mail_archive_save_attachment" => {
            #[derive(Deserialize)]
            struct Args {
                archive_id: String,
                message_id: String,
                attachment_index: usize,
            }
            let args: Args = serde_json::from_value(args).map_err(|e| {
                crate::error::ApiError::BadRequest(format!("invalid {command} args: {e}"))
            })?;
            export::mail_archive_save_attachment(
                state,
                args.archive_id,
                args.message_id,
                args.attachment_index,
            )
            .await
        }
        "mail_archive_choose_files" => Err(invalid("Use the browser archive upload").into()),
        _ => Err(crate::error::ApiError::NotFound(format!(
            "unknown command: {command}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    pub struct Fixture {
        pub root: PathBuf,
        pub store: Store,
        pub archive: MailArchive,
        pub folder: ArchiveFolder,
    }
    impl Fixture {
        pub fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "pebble-mail-archive-test-{}",
                pebble_core::new_id()
            ));
            std::fs::create_dir_all(&root).unwrap();
            let db = root.join("mail.db");
            let store = Store::open(&db).unwrap();
            store
                .insert_account(&pebble_core::Account {
                    id: "account".into(),
                    email: "test@example.invalid".into(),
                    display_name: "Test".into(),
                    account_label: None,
                    provider_display_name: None,
                    color: None,
                    provider: pebble_core::ProviderType::Gmail,
                    created_at: 0,
                    updated_at: 0,
                })
                .unwrap();
            let archive = store
                .create_mail_archive("account", "Local archive")
                .unwrap();
            let folder = store.list_archive_folders(&archive.id).unwrap().remove(0);
            Self {
                root,
                store,
                archive,
                folder,
            }
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn mixed_mbox_failures_are_reported_and_cancel_keeps_only_completed_messages() {
        let fixture = Fixture::new();
        let path = fixture.root.join("mixed.mbox");
        let mut mbox = Vec::new();
        codec::write_mbox(&mut mbox, codec::tests::MIME).unwrap();
        codec::write_mbox(&mut mbox, b"not MIME\n").unwrap();
        codec::write_mbox(&mut mbox, b"Subject: distinct\n\nFrom body\n").unwrap();
        std::fs::write(&path, &mbox).unwrap();
        let result = run_import(
            &fixture.store,
            std::slice::from_ref(&path),
            &fixture.archive.id,
            &fixture.folder.id,
            false,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
        assert_eq!(
            (result.processed, result.imported, result.failed),
            (3, 2, 1)
        );
        assert_eq!(result.errors.len(), 1);
        // Cancellation must retain a newly committed message, independently of
        // the account-wide duplicate receipts created by the first import.
        let mut fresh = Vec::new();
        codec::write_mbox(&mut fresh, b"Subject: fresh first\n\nnew body\n").unwrap();
        codec::write_mbox(&mut fresh, b"Subject: fresh second\n\nnew body\n").unwrap();
        std::fs::write(&path, fresh).unwrap();
        let archive = fixture
            .store
            .create_mail_archive("account", "Cancel")
            .unwrap();
        let folder = fixture
            .store
            .list_archive_folders(&archive.id)
            .unwrap()
            .remove(0);
        let cancel = AtomicBool::new(false);
        let result = run_import(
            &fixture.store,
            &[path],
            &archive.id,
            &folder.id,
            false,
            &cancel,
            |report| {
                if report.processed == 1 {
                    cancel.store(true, Ordering::Release);
                }
            },
        )
        .unwrap();
        assert!(result.cancelled);
        assert_eq!(result.imported, 1);
        assert_eq!(
            fixture
                .store
                .list_archive_messages(&archive.id, None, "", 0)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn reads_bound_changed_files_and_reject_symlinks_or_missing_files() {
        let fixture = Fixture::new();
        let path = fixture.root.join("source.eml");
        std::fs::write(&path, b"Subject: mail\n\nbody").unwrap();
        for remaining in [3, 100] {
            let reader = BoundedFile {
                file: File::open(&path).unwrap(),
                remaining,
            };
            assert!(codec::read_eml(reader).is_err());
        }
        assert!(source_file(&fixture.root).is_err());
        assert!(source_file(&fixture.root.join("missing.eml")).is_err());
        #[cfg(unix)]
        {
            let link = fixture.root.join("link.eml");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            assert!(source_file(&link).is_err());
        }
        std::fs::write(&path, b"invalid MIME").unwrap();
        let result = run_import(
            &fixture.store,
            &[path, fixture.root.join("missing.eml")],
            &fixture.archive.id,
            &fixture.folder.id,
            false,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
        assert_eq!(result.imported, 0);
        assert_eq!(result.failed, 2);
    }
}
