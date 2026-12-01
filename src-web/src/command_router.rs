use axum::{
    body::Bytes,
    extract::{Path, State},
    http::HeaderMap,
    Json,
};
use serde_json::{json, Value};

use crate::auth;
use crate::commands::{
    accounts, advanced_search, appearance, attachments, batch, cloud_sync, compose, contacts,
    diagnostics, drafts, folder_counts, folders, health, kanban, labels, messages, network,
    notifications, oauth, pending_mail_ops, rules, search, snooze, sync_cmd, threads, translate,
    trusted_senders, user_data,
};
use crate::error::ApiError;
use crate::state::AppStateRef;

#[cfg(test)]
mod tests;

/// Decode command arguments and authenticate protected commands before dispatch.
/// `login`, `health_check` and `get_startup_status` are public; the dispatch match defines supported commands.
pub async fn handle_command(
    State(state): State<AppStateRef>,
    Path(command): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<Value>, ApiError> {
    // 手动解析 JSON body：统一走结构化错误（替代 axum Json extractor 的默认纯文本拒绝）
    let args: Value = serde_json::from_slice(&body)
        .map_err(|e| ApiError::BadRequest(format!("invalid JSON body: {e}")))?;
    match command.as_str() {
        "login" => Ok(Json(auth::login(state, args)?)),
        "health_check" => Ok(Json(health::health_check_command(state).await?)),
        "get_startup_status" => Ok(Json(json!({"stage":"ready"}))),
        _ => {
            auth::require_auth(&state, &headers)?;
            dispatch(state, &command, args).await
        }
    }
}

/// Authenticated command dispatch, grouped by the corresponding Tauri domain.
async fn dispatch(state: AppStateRef, command: &str, args: Value) -> Result<Json<Value>, ApiError> {
    match command {
        "agent_chat_list" | "agent_chat_send" | "agent_chat_running" | "agent_chat_cancel"
        | "agent_chat_clear" => Ok(Json(
            crate::commands::agent_chat::dispatch(state, command, args).await?,
        )),
        "create_thread_watch"
        | "list_thread_watches"
        | "get_thread_watch_for"
        | "update_thread_watch"
        | "cancel_send_follow_up"
        | "list_agent_events"
        | "count_unread_agent_events"
        | "mark_agent_events_read"
        | "dismiss_agent_event"
        | "resolve_agent_event" => Ok(Json(
            crate::commands::agent_feed::dispatch(state, command, args).await?,
        )),
        "get_agent_model"
        | "set_agent_model"
        | "clear_agent_model"
        | "import_agent_model_from_translate"
        | "test_agent_model" => Ok(Json(
            crate::commands::agent_model::dispatch(state, command, args).await?,
        )),
        "set_notification_labels" => Ok(Json(
            notifications::set_notification_labels(state, args).await?,
        )),
        "get_profile_storage_namespace" => Ok(Json(Value::String("web".to_string()))),
        "list_accounts" => Ok(Json(accounts::list_accounts(state.clone(), args).await?)),
        "add_account" => Ok(Json(accounts::add_account(state.clone(), args).await?)),
        "update_account" => Ok(Json(accounts::update_account(state.clone(), args).await?)),
        "get_account_proxy" => Ok(Json(
            accounts::get_account_proxy(state.clone(), args).await?,
        )),
        "get_account_proxy_setting" => Ok(Json(
            accounts::get_account_proxy_setting(state.clone(), args).await?,
        )),
        "update_account_proxy" => Ok(Json(
            accounts::update_account_proxy(state.clone(), args).await?,
        )),
        "update_account_proxy_setting" => Ok(Json(
            accounts::update_account_proxy_setting(state.clone(), args).await?,
        )),
        "preview_oauth_identity" => Ok(Json(oauth::preview_oauth_identity(state, args).await?)),
        "apply_oauth_identity" => Ok(Json(oauth::apply_oauth_identity(state, args).await?)),
        // Web OAuth is a two-step browser flow: this command creates the
        // server-side PKCE transaction and returns the authorization URL;
        // the callback completes it and posts the account to the opener.
        "complete_oauth_flow" => Ok(Json(crate::oauth::start_oauth_flow(state, args).await?)),
        "delete_account" => Ok(Json(accounts::delete_account(state, args).await?)),
        "import_background_image" => Ok(Json(
            appearance::import_background_image(state, args).await?,
        )),
        "delete_background_image" => Ok(Json(
            appearance::delete_background_image(state, args).await?,
        )),
        "get_oauth_account_proxy" => Ok(Json(oauth::get_oauth_account_proxy(state, args).await?)),
        "get_oauth_account_proxy_setting" => Ok(Json(
            oauth::get_oauth_account_proxy_setting(state, args).await?,
        )),
        "update_oauth_account_proxy" => {
            Ok(Json(oauth::update_oauth_account_proxy(state, args).await?))
        }
        "update_oauth_account_proxy_setting" => Ok(Json(
            oauth::update_oauth_account_proxy_setting(state, args).await?,
        )),
        "export_backup_file" => Ok(Json(cloud_sync::export_backup_file(state, args).await?)),
        "preview_backup_file" => Ok(Json(cloud_sync::preview_backup_file(state, args).await?)),
        "import_backup_file" => Ok(Json(cloud_sync::import_backup_file(state, args).await?)),
        // WebDAV 云端同步（Web 后端真实实现，能力对齐桌面端）
        "test_webdav_connection" => {
            Ok(Json(cloud_sync::test_webdav_connection(state, args).await?))
        }
        "backup_to_webdav" => Ok(Json(cloud_sync::backup_to_webdav(state, args).await?)),
        "preview_webdav_backup" => Ok(Json(cloud_sync::preview_webdav_backup(state, args).await?)),
        "restore_from_webdav" => Ok(Json(cloud_sync::restore_from_webdav(state, args).await?)),
        "save_auto_backup_config" => Ok(Json(
            cloud_sync::save_auto_backup_config(state, args).await?,
        )),
        "load_auto_backup_config" => Ok(Json(
            cloud_sync::load_auto_backup_config(state, args).await?,
        )),
        "delete_auto_backup_config" => Ok(Json(
            cloud_sync::delete_auto_backup_config(state, args).await?,
        )),
        // 全局网络代理（Web 端真实实现，作用于后端 IMAP/SMTP/连接测试装配）
        "get_global_proxy" => Ok(Json(network::get_global_proxy(state, args).await?)),
        "update_global_proxy" => Ok(Json(network::update_global_proxy(state, args).await?)),
        "list_attachments" => Ok(Json(attachments::list_attachments(state, args).await?)),
        "stage_compose_attachment" => {
            Ok(Json(compose::stage_compose_attachment(state, args).await?))
        }
        "cleanup_staged_compose_attachment" => Ok(Json(
            compose::cleanup_staged_compose_attachment(state, args).await?,
        )),
        "get_attachment_path" => Ok(Json(attachments::get_attachment_path(state, args).await?)),
        "save_draft" | "delete_draft" | "get_draft" => {
            Ok(Json(drafts::dispatch_command(state, command, args).await?))
        }
        "list_email_templates" => Ok(Json(user_data::list_email_templates(state, args).await?)),
        "save_email_template" => Ok(Json(user_data::save_email_template(state, args).await?)),
        "delete_email_template" => Ok(Json(user_data::delete_email_template(state, args).await?)),
        "get_email_signature" => Ok(Json(user_data::get_email_signature(state, args).await?)),
        "set_email_signature" => Ok(Json(user_data::set_email_signature(state, args).await?)),
        "migrate_email_signature_if_absent" => Ok(Json(
            user_data::migrate_email_signature_if_absent(state, args).await?,
        )),
        "list_folders" => Ok(Json(folders::list_folders(state, args).await?)),
        "get_folder_unread_counts" => Ok(Json(
            folder_counts::get_folder_unread_counts(state, args).await?,
        )),
        "get_imap_sync_folders" => Ok(Json(folders::get_imap_sync_folders(state, args).await?)),
        "update_imap_sync_folders" => {
            Ok(Json(folders::update_imap_sync_folders(state, args).await?))
        }
        "list_threads" => Ok(Json(threads::list_threads(state, args).await?)),
        "list_thread_messages" => Ok(Json(threads::list_thread_messages(state, args).await?)),
        "list_messages" => Ok(Json(messages::list_messages(state, args).await?)),
        "list_starred_messages" => Ok(Json(messages::list_starred_messages(state, args).await?)),
        "get_message" => Ok(Json(messages::get_message(state, args).await?)),
        "get_messages_batch" => Ok(Json(messages::get_messages_batch(state, args).await?)),
        "get_rendered_html" => Ok(Json(messages::get_rendered_html(state, args).await?)),
        "get_message_with_html" => Ok(Json(messages::get_message_with_html(state, args).await?)),
        "is_trusted_sender" => Ok(Json(messages::is_trusted_sender(state, args).await?)),
        "get_message_labels" => Ok(Json(labels::get_message_labels(state, args).await?)),
        "get_message_labels_batch" => {
            Ok(Json(labels::get_message_labels_batch(state, args).await?))
        }
        "add_message_label" => Ok(Json(labels::add_message_label(state, args).await?)),
        "remove_message_label" => Ok(Json(labels::remove_message_label(state, args).await?)),
        "list_labels" => Ok(Json(labels::list_labels(state, args).await?)),
        "mcp_get_status" | "mcp_set_enabled" | "mcp_pending_pairs" | "mcp_respond_pair"
        | "mcp_list_clients" | "mcp_set_grants" | "mcp_revoke" | "mcp_list_audit" => Ok(Json(
            crate::commands::mcp::dispatch(state, command, args).await?,
        )),
        "get_notify_settings"
        | "set_notify_prefs"
        | "reset_account_notify_prefs"
        | "list_sender_prefs"
        | "set_sender_pref"
        | "remove_sender_pref"
        | "list_notification_log"
        | "list_digest"
        | "mark_digest_seen"
        | "notify_feedback" => Ok(Json(
            crate::commands::smart_notify::dispatch(state, command, args).await?,
        )),
        "list_trusted_senders" => Ok(Json(
            trusted_senders::list_trusted_senders(state, args).await?,
        )),
        "trust_sender" => Ok(Json(trusted_senders::trust_sender(state, args).await?)),
        "remove_trusted_sender" => Ok(Json(
            trusted_senders::remove_trusted_sender(state, args).await?,
        )),
        "snooze_message" => Ok(Json(snooze::snooze_message(state, args).await?)),
        "unsnooze_message" => Ok(Json(snooze::unsnooze_message(state, args).await?)),
        "list_snoozed" => Ok(Json(snooze::list_snoozed(state, args).await?)),
        "move_to_kanban" => Ok(Json(kanban::move_to_kanban(state, args).await?)),
        "list_kanban_cards" => Ok(Json(kanban::list_kanban_cards(state, args).await?)),
        "remove_from_kanban" => Ok(Json(kanban::remove_from_kanban(state, args).await?)),
        "list_kanban_context_notes" => {
            Ok(Json(kanban::list_kanban_context_notes(state, args).await?))
        }
        "set_kanban_context_note" => Ok(Json(kanban::set_kanban_context_note(state, args).await?)),
        "merge_kanban_context_notes" => {
            Ok(Json(kanban::merge_kanban_context_notes(state, args).await?))
        }
        "translate_text" => Ok(Json(translate::translate_text(state, args).await?)),
        "get_translate_config" => Ok(Json(translate::get_translate_config(state, args).await?)),
        "save_translate_config" => Ok(Json(translate::save_translate_config(state, args).await?)),
        "test_translate_connection" => Ok(Json(
            translate::test_translate_connection(state, args).await?,
        )),
        "search_messages" => Ok(Json(search::search_messages(state, args).await?)),
        "advanced_search" => Ok(Json(advanced_search::advanced_search(state, args).await?)),
        "queue_controlled_send"
        | "list_controlled_sends"
        | "restore_controlled_send"
        | "reschedule_controlled_send"
        | "delete_controlled_send" => Ok(Json(
            crate::send_controls::dispatch_command(state, command, args).await?,
        )),
        "create_mail_folder"
        | "rename_mail_folder"
        | "rename_mail_folder_namespace"
        | "get_mail_folder_parents"
        | "get_mail_move_context"
        | "move_mail_messages" => Ok(Json(
            crate::commands::folder_management::dispatch_command(state, command, args).await?,
        )),
        "mail_archive_choose_files"
        | "mail_archive_list"
        | "mail_archive_create"
        | "mail_archive_folders"
        | "mail_archive_create_folder"
        | "mail_archive_messages"
        | "mail_archive_read"
        | "mail_archive_update"
        | "mail_archive_delete"
        | "mail_archive_cancel"
        | "mail_archive_import"
        | "mail_archive_export"
        | "mail_archive_save_attachment" => Ok(Json(
            crate::commands::mail_archive::dispatch_command(state, command, args).await?,
        )),
        "preview_attachment" => Ok(Json(attachments::preview_attachment(state, args).await?)),
        "save_all_attachments" => Ok(Json(attachments::save_all_attachments(state, args).await?)),
        "send_email" => Ok(Json(compose::send_email(state, args).await?)),
        "list_rules" => Ok(Json(rules::list_rules(state, args).await?)),
        "create_rule" => Ok(Json(rules::create_rule(state, args).await?)),
        "update_rule" => Ok(Json(rules::update_rule(state, args).await?)),
        "delete_rule" => Ok(Json(rules::delete_rule(state, args).await?)),
        "list_contacts" => Ok(Json(contacts::list_contacts(state, args).await?)),
        "get_contact_by_email" => Ok(Json(contacts::get_contact_by_email(state, args).await?)),
        "save_contact" => Ok(Json(contacts::save_contact(state, args).await?)),
        "delete_contact" => Ok(Json(contacts::delete_contact(state, args).await?)),
        "set_contact_favorite" => Ok(Json(contacts::set_contact_favorite(state, args).await?)),
        "search_contact_suggestions" => Ok(Json(
            contacts::search_contact_suggestions(state, args).await?,
        )),
        "suppress_contact_suggestion" => Ok(Json(
            contacts::suppress_contact_suggestion(state, args).await?,
        )),
        "import_contacts_vcard" => Ok(Json(contacts::import_contacts_vcard(state, args).await?)),
        "export_contacts_vcard" => Ok(Json(contacts::export_contacts_vcard(state, args).await?)),
        "search_contacts" => Ok(Json(contacts::search_contacts(state, args).await?)),
        // 账户连接测试
        "test_imap_connection" => Ok(Json(accounts::test_imap_connection(state, args).await?)),
        "test_pop3_connection" => Ok(Json(accounts::test_pop3_connection(state, args).await?)),
        "test_account_connection" => {
            Ok(Json(accounts::test_account_connection(state, args).await?))
        }
        // 服务端诊断日志
        "read_app_log" => Ok(Json(diagnostics::read_app_log(state, args).await?)),
        // 更新检查（Web 端指向上游 fork Release，真实可用）
        "check_for_update" => Ok(Json(health::check_for_update(state, args).await?)),
        // 消息生命周期（本地提交 + 远端排队）
        "archive_message" | "restore_message" | "delete_message" | "move_to_folder"
        | "empty_trash" => Ok(Json(
            messages::lifecycle::dispatch_command(state, command, args).await?,
        )),
        "update_message_flags" | "update_thread_read_flags_in_folders" => Ok(Json(
            messages::flags::dispatch_command(state, command, args).await?,
        )),
        "batch_archive" | "batch_delete" | "batch_mark_read" | "batch_star" => {
            Ok(Json(batch::dispatch_command(state, command, args).await?))
        }
        // 同步与待处理队列
        "get_account_sync_range" => Ok(Json(sync_cmd::get_account_sync_range(state, args).await?)),
        "update_account_sync_range" => Ok(Json(
            sync_cmd::update_account_sync_range(state, args).await?,
        )),
        "retry_failed_send" => Ok(Json(
            pending_mail_ops::retry_failed_send(state, args).await?,
        )),
        "trigger_sync" => Ok(Json(sync_cmd::trigger_sync(state, args).await?)),
        "start_sync" => Ok(Json(sync_cmd::start_sync(state, args).await?)),
        "stop_sync" => Ok(Json(sync_cmd::stop_sync(state, args).await?)),
        "set_realtime_preference" => {
            Ok(Json(sync_cmd::set_realtime_preference(state, args).await?))
        }
        "reindex_search" => Ok(Json(sync_cmd::reindex_search(state, args).await?)),
        "get_pending_mail_ops_summary" => Ok(Json(
            pending_mail_ops::get_pending_mail_ops_summary(state, args).await?,
        )),
        "list_pending_mail_ops" => Ok(Json(
            pending_mail_ops::list_pending_mail_ops(state, args).await?,
        )),
        "dismiss_failed_pending_mail_ops" => Ok(Json(
            pending_mail_ops::dismiss_failed_pending_mail_ops(state, args).await?,
        )),
        _ => Err(ApiError::NotFound(format!("unknown command: {command}"))),
    }
}

/// 健康检查（无需登录）。
pub async fn health(State(_state): State<AppStateRef>) -> Json<Value> {
    Json(json!({
        "status": "ok",
        "service": "pebble-web",
        "version": env!("PEBBLE_APP_VERSION"),
    }))
}
