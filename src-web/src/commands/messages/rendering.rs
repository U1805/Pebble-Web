use base64::{engine::general_purpose::STANDARD, Engine};
use pebble_core::{Message, PebbleError, PrivacyMode, RenderedHtml, TrustType};
use pebble_privacy::PrivacyGuard;
use pebble_store::Store;
use serde_json::Value;
use std::{collections::HashMap, path::Path};

use crate::blocking::run_blocking;
use crate::error::ApiError;
use crate::state::AppStateRef;

const MAX_INLINE_EXPANSION_BYTES: usize = 20 * 1024 * 1024;

/// Raster image types an inline (cid:) image may be shown as. SVG is never
/// inlined (it can carry script and external references).
const INLINE_IMAGE_TYPES: [&str; 5] = [
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "image/bmp",
];

/// The declared MIME type, with parameters dropped and common non-standard
/// aliases (`image/jpg`, `image/x-png`…) mapped to their standard names.
fn normalize_image_mime(declared: &str) -> String {
    let base = declared
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "image/jpg" | "image/pjpeg" => "image/jpeg".to_string(),
        "image/x-png" => "image/png".to_string(),
        "image/x-bmp" | "image/x-ms-bmp" => "image/bmp".to_string(),
        _ => base,
    }
}

/// Raster format from the file's leading bytes, for parts sent as
/// `application/octet-stream` or another generic type.
fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(b"BM") {
        Some("image/bmp")
    } else {
        None
    }
}

/// Key for matching a `cid:` reference to a Content-ID: angle brackets and
/// whitespace dropped, %XX escapes decoded (cid URLs may be URL-encoded, RFC
/// 2392) and case folded, since mailers disagree on both.
fn normalize_cid(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches(['<', '>']).trim();
    let bytes = trimmed.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(value) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                decoded.push(value);
                i += 3;
                continue;
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&decoded).to_lowercase()
}

fn resolve_inline_images(
    store: &Store,
    root: &Path,
    message_id: &str,
    rendered: &mut RenderedHtml,
) -> Result<(), PebbleError> {
    if !rendered.html.to_ascii_lowercase().contains("cid:") {
        return Ok(());
    }
    let Ok(root) = root.canonicalize() else {
        return Ok(());
    };
    let mut images = HashMap::new();
    let mut total_size = 0;
    for attachment in store.list_attachments_by_message(message_id)? {
        let Some(cid) = attachment.content_id else {
            continue;
        };
        let declared = normalize_image_mime(&attachment.mime_type);
        // Declared SVG or another non-raster image type: never inlined. Generic
        // types (octet-stream…) are decided from the bytes below.
        if declared.starts_with("image/") && !INLINE_IMAGE_TYPES.contains(&declared.as_str()) {
            continue;
        }
        let Some(path) = attachment.local_path else {
            continue;
        };
        let Ok(path) = Path::new(&path).canonicalize() else {
            continue;
        };
        if !path.starts_with(&root) {
            continue;
        }
        let Ok(metadata) = path.metadata() else {
            continue;
        };
        if metadata.len() > 10 * 1024 * 1024 || total_size + metadata.len() > 20 * 1024 * 1024 {
            continue;
        }
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        let mime = if INLINE_IMAGE_TYPES.contains(&declared.as_str()) {
            declared.as_str()
        } else if let Some(sniffed) = sniff_image_mime(&bytes) {
            sniffed
        } else {
            continue;
        };
        total_size += bytes.len() as u64;
        images.insert(
            normalize_cid(&cid),
            format!("data:{mime};base64,{}", STANDARD.encode(&bytes)),
        );
    }
    let mut expanded_bytes = 0;
    rendered.html = lol_html::rewrite_str(
        &rendered.html,
        lol_html::RewriteStrSettings {
            element_content_handlers: vec![lol_html::element!("img[src]", |element| {
                if let Some(src) = element.get_attribute("src") {
                    if src
                        .get(..4)
                        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("cid:"))
                    {
                        let cid = normalize_cid(&src[4..]);
                        if let Some(data) = images.get(&cid).filter(|data| {
                            data.len() <= MAX_INLINE_EXPANSION_BYTES - expanded_bytes
                        }) {
                            element.set_attribute("src", data)?;
                            expanded_bytes += data.len();
                        } else {
                            element.remove_attribute("src");
                        }
                    }
                }
                Ok(())
            })],
            ..Default::default()
        },
    )
    .map_err(|error| PebbleError::Internal(format!("Inline image rendering failed: {error}")))?;
    Ok(())
}

/// 按共享隐私模式和账户的发件人信任设置渲染邮件 HTML。
pub async fn get_rendered_html(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    #[derive(serde::Deserialize)]
    struct Args {
        message_id: String,
        privacy_mode: PrivacyMode,
    }
    let args: Args = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid get_rendered_html args: {e}")))?;
    let attachments_dir = state.attachments_dir.clone();
    let store = state.store.clone();
    let rendered = run_blocking(move || {
        let message = store.get_message(&args.message_id)?.ok_or_else(|| {
            pebble_core::PebbleError::Internal(format!("Message not found: {}", args.message_id))
        })?;
        let effective_mode = resolve_privacy_mode(&store, &message, args.privacy_mode)?;
        let guard = PrivacyGuard::new();
        let mut rendered =
            guard.render_message_html(&message.body_html_raw, &message.body_text, &effective_mode);
        resolve_inline_images(&store, &attachments_dir, &args.message_id, &mut rendered)?;
        Ok(rendered)
    })
    .await?;
    serde_json::to_value(rendered).map_err(ApiError::from_serialize)
}

pub async fn get_message_with_html(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    #[derive(serde::Deserialize)]
    struct Args {
        message_id: String,
        privacy_mode: PrivacyMode,
    }
    let args: Args = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid get_message_with_html args: {e}")))?;
    let attachments_dir = state.attachments_dir.clone();
    let store = state.store.clone();
    let result = run_blocking(move || {
        let Some(message) = store.get_message(&args.message_id)? else {
            return Ok(None::<(Message, RenderedHtml)>);
        };
        let effective_mode = resolve_privacy_mode(&store, &message, args.privacy_mode)?;
        let guard = PrivacyGuard::new();
        let mut rendered =
            guard.render_message_html(&message.body_html_raw, &message.body_text, &effective_mode);
        resolve_inline_images(&store, &attachments_dir, &args.message_id, &mut rendered)?;
        Ok(Some((message, rendered)))
    })
    .await?;
    serde_json::to_value(result).map_err(ApiError::from_serialize)
}

pub async fn is_trusted_sender(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    #[derive(serde::Deserialize)]
    struct Args {
        account_id: String,
        email: String,
    }
    let args: Args = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid is_trusted_sender args: {e}")))?;
    let store = state.store.clone();
    let trusted = run_blocking(move || {
        Ok(store
            .is_trusted_sender(&args.account_id, &args.email)?
            .is_some())
    })
    .await?;
    serde_json::to_value(trusted).map_err(ApiError::from_serialize)
}

fn resolve_privacy_mode(
    store: &Store,
    message: &Message,
    privacy_mode: PrivacyMode,
) -> std::result::Result<PrivacyMode, PebbleError> {
    // Mail without a sender address can't be trusted: a trust saved for ""
    // would cover every such message in the account.
    if message.from_address.trim().is_empty() {
        return Ok(match privacy_mode {
            PrivacyMode::Off => PrivacyMode::Off,
            PrivacyMode::LoadOnce => PrivacyMode::LoadOnce,
            _ => PrivacyMode::Strict,
        });
    }
    // Trust is only what the user saved for this sender: "images" loads
    // remote images, "all" (Trust sender) also lets trackers through.
    // Trackers in CSS and external stylesheets stay blocked either way.
    let trusted = |stored: Option<TrustType>, untrusted: PrivacyMode| match stored {
        Some(TrustType::All) => PrivacyMode::TrustSender(message.from_address.clone()),
        Some(TrustType::Images) => PrivacyMode::LoadOnce,
        None => untrusted,
    };
    match privacy_mode {
        PrivacyMode::Strict | PrivacyMode::LoadOnce => {
            let stored = store.is_trusted_sender(&message.account_id, &message.from_address)?;
            Ok(trusted(stored, privacy_mode))
        }
        PrivacyMode::TrustSender(sender)
            if sender.eq_ignore_ascii_case(message.from_address.trim()) =>
        {
            let stored = store.is_trusted_sender(&message.account_id, &message.from_address)?;
            Ok(trusted(stored, PrivacyMode::Strict))
        }
        PrivacyMode::TrustSender(_) => Ok(PrivacyMode::Strict),
        PrivacyMode::Off => Ok(PrivacyMode::Off),
    }
}

#[cfg(test)]
mod tests;
