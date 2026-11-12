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
        let mime = attachment.mime_type.to_ascii_lowercase();
        if !matches!(
            mime.as_str(),
            "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "image/bmp"
        ) {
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
        total_size += bytes.len() as u64;
        images.insert(
            cid.trim().trim_matches(['<', '>']).to_string(),
            format!("data:{mime};base64,{}", STANDARD.encode(bytes)),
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
                        let cid = src[4..].trim().trim_matches(['<', '>']);
                        if let Some(data) = images.get(cid).filter(|data| {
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

/// 渲染消息 HTML（隐私模式清洗）。与桌面端一致：信任列表中的发件人可降为 LoadOnce。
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

/// 与桌面端 rendering.rs 相同的隐私模式解析。
fn resolve_privacy_mode(
    store: &pebble_store::Store,
    message: &Message,
    privacy_mode: PrivacyMode,
) -> Result<PrivacyMode, pebble_core::PebbleError> {
    match privacy_mode {
        PrivacyMode::Strict | PrivacyMode::LoadOnce => {
            match store.is_trusted_sender(&message.account_id, &message.from_address)? {
                Some(TrustType::All | TrustType::Images) => Ok(PrivacyMode::LoadOnce),
                None => Ok(privacy_mode),
            }
        }
        PrivacyMode::TrustSender(sender)
            if sender.eq_ignore_ascii_case(message.from_address.trim()) =>
        {
            match store.is_trusted_sender(&message.account_id, &message.from_address)? {
                Some(TrustType::All | TrustType::Images) => Ok(PrivacyMode::LoadOnce),
                None => Ok(PrivacyMode::Strict),
            }
        }
        PrivacyMode::TrustSender(_) => Ok(PrivacyMode::Strict),
        PrivacyMode::Off => Ok(PrivacyMode::Off),
    }
}

#[cfg(test)]
mod tests;
