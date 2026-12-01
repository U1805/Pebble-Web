#[path = "../../../src-tauri/src/commands/attachment_preview.rs"]
mod attachment_preview;
use axum::{
    body::Body,
    extract::{Path as AxumPath, State},
    http::{header, HeaderMap},
    response::Response,
};
use pebble_core::{Attachment, PebbleError};
use serde_json::Value;
use std::path::{Path, PathBuf};
use tokio_util::io::ReaderStream;

use crate::auth;
use crate::blocking::run_blocking;
use crate::error::ApiError;
use crate::state::AppStateRef;

/// 列出邮件的附件。
#[derive(serde::Deserialize)]
pub struct ListAttachmentsRequest {
    pub message_id: String,
}

pub async fn list_attachments(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    let req: ListAttachmentsRequest = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid list_attachments args: {e}")))?;
    let attachments = state
        .store
        .list_attachments_by_message(&req.message_id)
        .map_err(ApiError::from_store)?;
    serde_json::to_value(attachments).map_err(ApiError::from_serialize)
}

fn is_windows_reserved_name(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Keep staged names inert across platforms; the path is always generated below
/// the server-owned compose_staging directory.
pub(super) fn sanitize_staged_filename(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    if base == "." || base == ".." {
        return "attachment".to_string();
    }

    let mut cleaned = base.to_string();
    while cleaned.contains("..") {
        cleaned = cleaned.replace("..", ".");
    }

    let sanitized: String = cleaned
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '|' | '?' | '*' => '_',
            _ => c,
        })
        .filter(|c| !c.is_control())
        .collect();
    let trimmed = sanitized
        .trim()
        .trim_matches(|c: char| c == '.' || c == ' ');
    if trimmed.is_empty() {
        return "attachment".to_string();
    }

    let stem = Path::new(trimmed)
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    if is_windows_reserved_name(stem) {
        return "attachment".to_string();
    }

    trimmed.to_string()
}

fn copy_attachment_file_safely(source: &Path, save_path: &Path) -> Result<PathBuf, PebbleError> {
    use std::io::{Read, Write};

    let mut src_file = std::fs::File::open(source)
        .map_err(|e| PebbleError::Internal(format!("Failed to open source: {e}")))?;
    let _total_bytes = src_file
        .metadata()
        .map_err(|e| PebbleError::Internal(format!("Failed to read file metadata: {e}")))?
        .len();

    let (actual_save_path, mut dst_file) = create_unique_target(save_path)?;
    let mut buf = [0u8; 8192];

    let copy_result: Result<(), PebbleError> = (|| {
        loop {
            let n = src_file
                .read(&mut buf)
                .map_err(|e| PebbleError::Internal(format!("Read error: {e}")))?;
            if n == 0 {
                break;
            }
            dst_file
                .write_all(&buf[..n])
                .map_err(|e| PebbleError::Internal(format!("Write error: {e}")))?;
        }
        dst_file
            .sync_all()
            .map_err(|e| PebbleError::Internal(format!("Failed to flush file: {e}")))?;
        Ok(())
    })();

    if let Err(error) = copy_result {
        drop(dst_file);
        let _ = std::fs::remove_file(&actual_save_path);
        return Err(error);
    }

    Ok(actual_save_path)
}

fn create_unique_target(save_path: &Path) -> Result<(PathBuf, std::fs::File), PebbleError> {
    const MAX_UNIQUE_ATTEMPTS: u32 = 1000;

    for attempt in 0..MAX_UNIQUE_ATTEMPTS {
        let candidate = unique_save_path(save_path, attempt);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(PebbleError::Internal(format!(
                    "Failed to create target file: {error}"
                )))
            }
        }
    }

    Err(PebbleError::Validation(
        "Could not choose an unused filename for attachment download".to_string(),
    ))
}

fn unique_save_path(save_path: &Path, attempt: u32) -> PathBuf {
    if attempt == 0 {
        return save_path.to_path_buf();
    }

    let parent = save_path.parent().unwrap_or_else(|| Path::new(""));
    let stem = save_path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("download");
    let extension = save_path
        .extension()
        .and_then(|value| value.to_str())
        .map(|value| format!(".{value}"))
        .unwrap_or_default();
    parent.join(format!("{stem} ({attempt}){extension}"))
}

pub(crate) fn stage_local_attachment_records(
    attachments_root: &Path,
    message_id: &str,
    source_paths: &[String],
) -> Result<Vec<Attachment>, PebbleError> {
    if source_paths.is_empty() {
        return Ok(Vec::new());
    }
    let message_dir = attachments_root.join(message_id);
    std::fs::create_dir_all(&message_dir).map_err(|e| {
        PebbleError::Internal(format!(
            "Failed to create local attachment directory {}: {e}",
            message_dir.display()
        ))
    })?;
    let mut records = Vec::with_capacity(source_paths.len());
    for source in source_paths {
        let source_path = Path::new(source);
        let metadata = source_path.metadata().map_err(|e| {
            cleanup_staged_attachment_records(&records);
            PebbleError::Internal(format!(
                "Attachment source file not available: {source} ({e})"
            ))
        })?;
        if !metadata.is_file() {
            cleanup_staged_attachment_records(&records);
            return Err(PebbleError::Validation(format!(
                "Attachment source is not a file: {source}"
            )));
        }
        let filename = sanitize_staged_filename(
            source_path
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or("attachment"),
        );
        let attachment_dir = message_dir.join(pebble_core::new_id());
        if let Err(error) = std::fs::create_dir_all(&attachment_dir) {
            cleanup_staged_attachment_records(&records);
            return Err(PebbleError::Internal(format!(
                "Failed to create local attachment directory {}: {error}",
                attachment_dir.display()
            )));
        }
        let target = attachment_dir.join(&filename);
        let staged_path = match copy_attachment_file_safely(source_path, &target) {
            Ok(path) => path,
            Err(error) => {
                let _ = std::fs::remove_dir_all(&attachment_dir);
                cleanup_staged_attachment_records(&records);
                return Err(error);
            }
        };
        let size = std::fs::metadata(&staged_path)
            .map(|metadata| metadata.len().min(i64::MAX as u64) as i64)
            .unwrap_or(0);
        records.push(Attachment {
            id: pebble_core::new_id(),
            message_id: message_id.to_string(),
            filename,
            mime_type: "application/octet-stream".to_string(),
            size,
            local_path: Some(staged_path.to_string_lossy().into_owned()),
            content_id: None,
            is_inline: false,
        });
    }
    Ok(records)
}

pub(crate) fn cleanup_staged_attachment_records(records: &[Attachment]) {
    for record in records {
        let Some(path) = record.local_path.as_deref().map(Path::new) else {
            continue;
        };
        if let Err(error) = std::fs::remove_file(path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(
                    path = %path.display(),
                    "Failed to remove staged attachment: {error}"
                );
            }
        }
        if let Some(parent) = path.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

pub async fn get_attachment_path(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    #[derive(serde::Deserialize)]
    struct Args {
        attachment_id: String,
    }
    let args: Args = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid get_attachment_path args: {e}")))?;
    let store = state.store.clone();
    let path = run_blocking(move || {
        Ok(store
            .get_attachment(&args.attachment_id)?
            .and_then(|a| a.local_path))
    })
    .await?;
    serde_json::to_value(path).map_err(ApiError::from_serialize)
}

/// 附件下载端点：GET /api/v1/attachments/{attachment_id}/download（Bearer 鉴权）。
///
/// 浏览器下载走 fetch→blob（token 只能放 header，不放 URL query）。
/// 响应带 Content-Disposition attachment，文件名经 sanitize 防止路径注入。
pub async fn download_attachment(
    State(state): State<AppStateRef>,
    AxumPath(attachment_id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    auth::require_auth(&state, &headers)?;

    let attachment = state
        .store
        .get_attachment(&attachment_id)
        .map_err(ApiError::from_store)?
        .ok_or_else(|| PebbleError::Internal("Attachment not found".to_string()))
        .map_err(ApiError::from_pebble)?;

    let attachments_dir = state.attachments_dir.clone();
    let stored_path = attachment
        .local_path
        .as_deref()
        .ok_or_else(|| PebbleError::Internal("Attachment file not available".to_string()))
        .map_err(ApiError::from_pebble)?;
    let file_path = if Path::new(stored_path).is_absolute() {
        PathBuf::from(stored_path)
    } else {
        // Web 服务只允许从自己的附件根目录读取文件。
        attachments_dir.join(stored_path)
    };

    // Web HTTP 端点的额外安全边界：源文件必须位于 Pebble 附件目录。
    let allowed_dir = attachments_dir
        .canonicalize()
        .unwrap_or_else(|_| attachments_dir.clone());
    tracing::debug!(%attachment_id, file_path = %file_path.display(), allowed = %allowed_dir.display(), "download attachment resolve");
    let canonical_path = file_path.canonicalize().map_err(|e| {
        ApiError::from_pebble(PebbleError::Internal(format!("Failed to open source: {e}")))
    })?;
    if !canonical_path.starts_with(&allowed_dir) {
        return Err(ApiError::BadRequest(
            "attachment path outside allowed directory".to_string(),
        ));
    }

    let file = tokio::fs::File::open(&canonical_path).await.map_err(|e| {
        ApiError::from_pebble(PebbleError::Internal(format!("Failed to open source: {e}")))
    })?;
    let actual_size = file
        .metadata()
        .await
        .map_err(|e| {
            ApiError::from_pebble(PebbleError::Internal(format!(
                "Failed to read file metadata: {e}"
            )))
        })?
        .len();
    let stream = ReaderStream::new(file);
    let body = Body::from_stream(stream);

    let mime = attachment.mime_type.clone();
    let disposition = content_disposition_attachment(&attachment.filename);

    Response::builder()
        .header(
            header::CONTENT_TYPE,
            if mime.is_empty() {
                "application/octet-stream"
            } else {
                &mime
            },
        )
        .header(header::CONTENT_DISPOSITION, disposition)
        .header(header::CONTENT_LENGTH, actual_size.to_string())
        .body(body)
        .map_err(|e| ApiError::Internal(format!("response build failed: {e}")))
}

fn content_disposition_attachment(name: &str) -> String {
    let safe_name = name.replace(['"', '\r', '\n'], "_");
    let ascii_fallback = safe_name
        .chars()
        .map(|ch| {
            if ch.is_ascii() && !ch.is_ascii_control() {
                ch
            } else {
                '_'
            }
        })
        .collect::<String>();
    let encoded = percent_encode_header_value(safe_name.as_bytes());
    format!("attachment; filename=\"{ascii_fallback}\"; filename*=UTF-8''{encoded}")
}

fn percent_encode_header_value(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len());
    for &byte in bytes {
        if byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'!' | b'#' | b'$' | b'&' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
            )
        {
            encoded.push(byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

pub async fn preview_attachment(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    #[derive(serde::Deserialize)]
    struct Args {
        attachment_id: String,
    }
    let args: Args = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid preview_attachment args: {e}")))?;
    let attachment = state
        .store
        .get_attachment(&args.attachment_id)?
        .ok_or_else(|| PebbleError::Validation("Attachment not found".into()))?;
    let preview = attachment_preview::preview(state.attachments_dir.clone(), attachment).await?;
    serde_json::to_value(preview).map_err(ApiError::from_serialize)
}

pub async fn save_all_attachments(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    #[derive(serde::Deserialize)]
    struct Args {
        message_id: String,
    }
    let args: Args = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid save_all_attachments args: {e}")))?;
    run_blocking(move || {
        use std::io::{Read, Write};
        let attachments = state.store.list_attachments_by_message(&args.message_id)?;
        if attachments.len() > 1000 { return Err(PebbleError::Validation("Too many attachments (maximum 1000)".into())); }
        let directory = crate::file_transfers::TransferDirectory::new(&state.config.data_dir)?;
        let mut results = Vec::new();
        let mut total = 0u64;
        for attachment in attachments.into_iter().filter(|a| !a.is_inline) {
            let safe_name = sanitize_staged_filename(&attachment.filename);
            let mut end = safe_name.len().min(200);
            while !safe_name.is_char_boundary(end) { end -= 1; }
            let safe_name = &safe_name[..end];
            let mut target = directory.0.join(safe_name);
            let mut duplicate = 1u32;
            while target.exists() {
                let path = Path::new(safe_name);
                let stem = path.file_stem().unwrap_or_default().to_string_lossy();
                let extension = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
                target = directory.0.join(format!("{stem} ({duplicate}){extension}"));
                duplicate += 1;
            }
            let copied = (|| -> Result<(), PebbleError> {
                let source = attachment_preview::open_attachment_source(&state.attachments_dir, &attachment)?;
                let total_bytes = source.metadata().map_err(|_| PebbleError::Storage("Could not read attachment size".into()))?.len();
                let _ = state.emit("attachment:download-progress", serde_json::json!({
                    "attachment_id": attachment.id, "bytes_copied": 0, "total_bytes": total_bytes,
                }));
                let limit = crate::file_transfers::MAX_TRANSFER_BYTES.saturating_sub(total);
                let mut destination = std::fs::OpenOptions::new().write(true).create_new(true).open(&target).map_err(|_| PebbleError::Storage("Could not prepare attachment download".into()))?;
                let copied = std::io::copy(&mut source.take(limit + 1), &mut destination).map_err(|_| PebbleError::Storage("Could not prepare attachment download".into()))?;
                total += copied;
                if copied > limit { return Err(PebbleError::Validation("Download exceeds 512 MiB".into())); }
                destination.flush().map_err(|_| PebbleError::Storage("Could not finish attachment download".into()))?;
                let _ = state.emit("attachment:download-progress", serde_json::json!({
                    "attachment_id": attachment.id, "bytes_copied": copied, "total_bytes": total_bytes,
                }));
                Ok(())
            })();
            let (saved_path, error) = match copied {
                Ok(()) => (Some(target.file_name().unwrap_or_default().to_string_lossy().into_owned()), None),
                Err(error) => { let _ = std::fs::remove_file(&target); (None, Some(error.to_string())) }
            };
            results.push(serde_json::json!({"attachment_id": attachment.id, "filename": attachment.filename, "saved_path": saved_path, "error": error}));
        }
        let download = if results.iter().any(|r| !r["saved_path"].is_null()) {
            let zip = crate::file_transfers::zip_directory(&directory)?;
            Some(state.file_transfers.register(directory, zip, "attachments.zip".into())?)
        } else { None };
        Ok(serde_json::json!({"results": results, "download": download}))
    }).await
}
