use crate::blocking::run_blocking_core;
use crate::commands::compose::{
    dispatch_send_email, stage_compose_attachment_bytes, validate_staged_attachment_paths,
    SendDispatchOutcome, SendEmailRequest,
};
use crate::state::{AppState, AppStateRef};
use base64::{engine::general_purpose::STANDARD, Engine};
use pebble_core::{now_timestamp, EmailAddress, PebbleError, Result};
use pebble_store::{scheduled_sends::ScheduledSend, Store};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    io::Read,
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

const PURPOSE: &str = "scheduled_sends.payload";
const MAX_BYTES: usize = 25 * 1024 * 1024;
pub const CHANGED: &str = "send-controls-changed";

#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotAttachment {
    pub name: String,
    pub path: String,
    pub size: u64,
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SendSnapshot {
    /// Immutable source identities, encrypted with the message, owned until cancellation/delivery.
    #[serde(default)]
    pub source_drafts: Vec<SourceDraft>,
    pub account_id: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub bcc: Vec<String>,
    pub subject: String,
    pub body_text: String,
    pub body_html: Option<String>,
    pub in_reply_to: Option<String>,
    pub editor_mode: String,
    pub compose_mode: String,
    pub raw_source: String,
    pub rich_text_html: String,
    pub quoted_reply_html: String,
    pub attachments: Vec<SnapshotAttachment>,
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SourceDraft {
    pub account_id: String,
    pub id: String,
    #[serde(default)]
    pub remote_id: Option<String>,
}

/// A saved draft may not be edited/sent as a second copy while a durable job owns it.
pub(crate) fn ensure_source_draft_available(
    state: &AppState,
    account: &str,
    id: &str,
) -> Result<()> {
    let remote_id = crate::commands::drafts::controlled_source_remote_id(state, account, id)?;
    for job in state.store.list_scheduled_sends()? {
        if job.state != "draft"
            && unseal(&state.crypto, &job)?
                .snapshot
                .source_drafts
                .iter()
                .any(|source| {
                    source.account_id == account
                        && (source.id == id
                            || (remote_id.is_some() && source.remote_id == remote_id))
                })
        {
            return Err(PebbleError::Validation("This draft belongs to a queued or delivered message. Manage it in Settings → General → Scheduled sends; check Sent before restoring.".into()));
        }
    }
    Ok(())
}

fn validate_source_drafts(state: &AppState, snapshot: &mut SendSnapshot) -> Result<()> {
    if snapshot.source_drafts.len() > 64 {
        return Err(conflict());
    }
    for source in &mut snapshot.source_drafts {
        source.remote_id = crate::commands::drafts::controlled_source_remote_id(
            state,
            &source.account_id,
            &source.id,
        )?;
    }
    Ok(())
}

async fn cleanup_delivered_sources(
    state: &AppState,
    runtime: &SendControlRuntime,
    job: &ScheduledSend,
    on_removed: impl Fn(Vec<String>),
) -> Result<()> {
    let _cleanup = runtime.cleanup.lock().await;
    let mut sealed = run_blocking_core({
        let store = state.store.clone();
        let crypto = state.crypto.clone();
        let job = job.clone();
        move || {
            let current = store
                .get_scheduled_send(&job.id)?
                .filter(|current| current.state == "sent" && current.revision == job.revision)
                .ok_or_else(conflict)?;
            unseal(&crypto, &current)
        }
    })
    .await?;
    for source in sealed.snapshot.source_drafts.clone() {
        let key = (source.account_id.clone(), source.id.clone());
        if sealed.cleaned_sources.contains(&key) {
            continue;
        }
        let removed = crate::commands::drafts::delete_controlled_source(
            state,
            &source.account_id,
            &source.id,
            source.remote_id.as_deref(),
        )
        .await?;
        sealed.cleaned_sources.push(key);
        sealed = run_blocking_core({
            let store = state.store.clone();
            let crypto = state.crypto.clone();
            let job = job.clone();
            move || {
                let payload = crypto.encrypt_for(
                    PURPOSE,
                    &job.id,
                    &serde_json::to_vec(&sealed).map_err(invalid_data)?,
                )?;
                store.update_delivered_send_payload(&job.id, job.revision, &payload)?;
                Ok(sealed)
            }
        })
        .await?;
        on_removed(removed);
    }
    Ok(())
}

#[derive(Serialize, Deserialize, PartialEq)]
struct SealedAttachment {
    name: String,
    data: String,
}

#[derive(Serialize, Deserialize, PartialEq)]
struct SealedSend {
    snapshot: SendSnapshot,
    attachments: Vec<SealedAttachment>,
    #[serde(default)]
    cleaned_sources: Vec<(String, String)>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SendSummary {
    id: String,
    account_id: String,
    subject: String,
    due_at: i64,
    state: String,
    kind: String,
    revision: i64,
}

#[derive(Default)]
pub struct SendControlRuntime {
    gate: Arc<Mutex<()>>,
    cleanup: tokio::sync::Mutex<()>,
    shutdown: tokio_util::sync::CancellationToken,
    in_flight: Mutex<HashSet<String>>,
    unpersisted: Mutex<HashMap<String, (i64, bool)>>,
}

impl SendControlRuntime {
    pub(crate) fn new(shutdown: tokio_util::sync::CancellationToken) -> Self {
        Self {
            shutdown,
            ..Self::default()
        }
    }
}

const STUCK_DISPATCH_SECS: i64 = 120;
const FINISH_ATTEMPTS: u32 = 3;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn conflict() -> PebbleError {
    PebbleError::Validation(
        "Message changed or is already sending; refresh and check Sent before trying again".into(),
    )
}
fn invalid_data(_: impl std::fmt::Display) -> PebbleError {
    PebbleError::Internal("Could not read or persist the scheduled message".into())
}
fn seal(state: &AppState, id: &str, mut snapshot: SendSnapshot) -> Result<Vec<u8>> {
    if !matches!(snapshot.editor_mode.as_str(), "rich" | "markdown" | "html")
        || !matches!(
            snapshot.compose_mode.as_str(),
            "new" | "reply" | "reply-all" | "forward"
        )
        || snapshot.to.is_empty()
        || snapshot.attachments.len() > 64
    {
        return Err(PebbleError::Validation("Invalid send snapshot".into()));
    }
    if state.store.get_account(&snapshot.account_id)?.is_none() {
        return Err(PebbleError::Validation(
            "Sender account no longer exists".into(),
        ));
    }
    for address in snapshot.to.iter().chain(&snapshot.cc).chain(&snapshot.bcc) {
        pebble_mail::sender::sender_mailbox(&EmailAddress {
            name: None,
            address: address.clone(),
        })?;
    }
    let paths = validate_staged_attachment_paths(
        &state.attachments_dir,
        &snapshot
            .attachments
            .iter()
            .map(|a| a.path.clone())
            .collect::<Vec<_>>(),
    )?;
    let mut bytes_total = serde_json::to_vec(&snapshot).map_err(invalid_data)?.len();
    if bytes_total > MAX_BYTES {
        return Err(PebbleError::Validation(
            "Scheduled message is too large (25 MiB limit)".into(),
        ));
    }
    let mut attachments = Vec::new();
    for (path, attachment) in paths.iter().zip(&snapshot.attachments) {
        let file = std::fs::File::open(path).map_err(invalid_data)?;
        if !file.metadata().map_err(invalid_data)?.is_file() {
            return Err(PebbleError::Validation(
                "Attachment must be a regular file".into(),
            ));
        }
        let mut bytes = Vec::new();
        file.take((MAX_BYTES - bytes_total + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(invalid_data)?;
        bytes_total += bytes.len();
        if bytes_total > MAX_BYTES {
            return Err(PebbleError::Validation(
                "Scheduled message is too large (25 MiB limit)".into(),
            ));
        }
        attachments.push(SealedAttachment {
            name: attachment.name.clone(),
            data: STANDARD.encode(bytes),
        });
    }
    snapshot.attachments.clear();
    state.crypto.encrypt_for(
        PURPOSE,
        id,
        &serde_json::to_vec(&SealedSend {
            snapshot,
            attachments,
            cleaned_sources: vec![],
        })
        .map_err(invalid_data)?,
    )
}

fn unseal(crypto: &pebble_crypto::CryptoService, job: &ScheduledSend) -> Result<SealedSend> {
    let bytes = crypto.decrypt_for(PURPOSE, &job.id, &job.payload)?;
    let sealed: SealedSend = serde_json::from_slice(&bytes).map_err(invalid_data)?;
    if sealed.snapshot.account_id != job.account_id {
        return Err(PebbleError::Validation(
            "Scheduled sender does not match".into(),
        ));
    }
    Ok(sealed)
}

fn summary(state: &AppState, job: &ScheduledSend) -> Result<SendSummary> {
    let sealed = unseal(&state.crypto, job)?;
    Ok(SendSummary {
        id: job.id.clone(),
        account_id: job.account_id.clone(),
        subject: sealed.snapshot.subject,
        due_at: job.due_at,
        state: job.state.clone(),
        kind: job.kind.clone(),
        revision: job.revision,
    })
}

fn stage_snapshot(root: &Path, mut sealed: SealedSend) -> Result<SendSnapshot> {
    let mut paths = Vec::new();
    let result = (|| {
        for attachment in sealed.attachments {
            let bytes = STANDARD
                .decode(attachment.data)
                .map_err(|_| PebbleError::Validation("Invalid encrypted attachment".into()))?;
            let path = stage_compose_attachment_bytes(root, &attachment.name, &bytes)?;
            paths.push(path.clone());
            sealed.snapshot.attachments.push(SnapshotAttachment {
                name: attachment.name,
                path: path.to_string_lossy().into_owned(),
                size: bytes.len() as u64,
            });
        }
        Ok(sealed.snapshot)
    })();
    if result.is_err() {
        cleanup_paths(root, &paths);
    }
    result
}

fn cleanup_paths(root: &Path, paths: &[std::path::PathBuf]) {
    for path in paths {
        let _ = crate::commands::compose::cleanup_staged_compose_attachment_path(root, path);
    }
}

pub async fn queue_controlled_send(
    state: AppStateRef,
    snapshot: SendSnapshot,
    request_id: String,
    due_at: Option<i64>,
    undo_seconds: Option<u32>,
) -> Result<SendSummary> {
    run_blocking_core(move || {
        let runtime = &state.send_controls;
        let result = queue_snapshot(
            &state,
            runtime,
            snapshot,
            request_id,
            due_at,
            undo_seconds,
            now_timestamp(),
        )?;
        let _ = state.emit(CHANGED, ());
        Ok(result)
    })
    .await
}

fn queue_snapshot(
    state: &AppState,
    runtime: &SendControlRuntime,
    mut snapshot: SendSnapshot,
    request_id: String,
    due_at: Option<i64>,
    undo_seconds: Option<u32>,
    now: i64,
) -> Result<SendSummary> {
    let (kind, due_at) = match (due_at, undo_seconds) {
        (Some(due), None) => ("scheduled", due),
        (None, Some(seconds)) if (1..=60).contains(&seconds) => ("undo", now + i64::from(seconds)),
        _ => {
            return Err(PebbleError::Validation(
                "Choose a schedule or a 1–60 second Undo Send delay".into(),
            ))
        }
    };
    pebble_store::scheduled_sends::validate_future(due_at, now)?;
    if request_id.len() != 36
        || !request_id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || b == b'-')
    {
        return Err(PebbleError::Validation("Invalid send request ID".into()));
    }
    let id = request_id;
    let account_id = snapshot.account_id.clone();
    validate_source_drafts(state, &mut snapshot)?;
    let payload = seal(state, &id, snapshot)?;
    let _gate = lock(&runtime.gate);
    if let Some(existing) = state.store.get_scheduled_send(&id)? {
        // A lost IPC reply must never create another delivery, even if the user edited meanwhile.
        let candidate: SealedSend =
            serde_json::from_slice(&state.crypto.decrypt_for(PURPOSE, &id, &payload)?)
                .map_err(invalid_data)?;
        if unseal(&state.crypto, &existing)? != candidate
            || (kind == "scheduled" && existing.due_at != due_at)
        {
            return Err(conflict());
        }
        return summary(state, &existing);
    }
    let candidate: SealedSend =
        serde_json::from_slice(&state.crypto.decrypt_for(PURPOSE, &id, &payload)?)
            .map_err(invalid_data)?;
    for source in &candidate.snapshot.source_drafts {
        ensure_source_draft_available(state, &source.account_id, &source.id)?;
    }
    let job = ScheduledSend {
        id,
        account_id,
        kind: kind.into(),
        due_at,
        state: "pending".into(),
        payload,
        revision: 0,
    };
    state.store.insert_scheduled_send(&job, now)?;
    summary(state, &job)
}

pub async fn list_controlled_sends(state: AppStateRef) -> Result<Vec<SendSummary>> {
    run_blocking_core(move || {
        state
            .store
            .list_scheduled_sends()?
            .iter()
            .map(|job| summary(&state, job))
            .collect()
    })
    .await
}

pub async fn restore_controlled_send(
    state: AppStateRef,
    id: String,
    revision: i64,
) -> Result<SendSnapshot> {
    run_blocking_core(move || {
        let runtime = &state.send_controls;
        let _gate = lock(&runtime.gate);
        let job = state.store.get_scheduled_send(&id)?.ok_or_else(conflict)?;
        if job.revision != revision {
            return Err(conflict());
        }
        let sealed = unseal(&state.crypto, &job)?;
        if !state
            .store
            .restore_scheduled_send(&id, revision, now_timestamp())?
        {
            return Err(conflict());
        }
        cancel_follow_up_for_send(&state, &id);
        let _ = state.emit(CHANGED, ());
        // The encrypted backup remains in state=draft if staging fails or the app exits.
        let mut snapshot = stage_snapshot(&state.attachments_dir, sealed)?;
        // A restored compose gets its own autosaved identity. The retained backup never owns it.
        snapshot.source_drafts.clear();
        Ok(snapshot)
    })
    .await
}

pub async fn reschedule_controlled_send(
    state: AppStateRef,
    id: String,
    revision: i64,
    due_at: i64,
) -> Result<()> {
    run_blocking_core(move || {
        let runtime = &state.send_controls;
        let _gate = lock(&runtime.gate);
        if !state
            .store
            .reschedule_send(&id, revision, due_at, now_timestamp())?
        {
            return Err(conflict());
        }
        let _ = state.emit(CHANGED, ());
        Ok(())
    })
    .await
}

pub async fn delete_controlled_send(state: AppStateRef, id: String, revision: i64) -> Result<()> {
    let runtime = &state.send_controls;
    let job = run_blocking_core({
        let store = state.store.clone();
        let id = id.clone();
        move || store.get_scheduled_send(&id)?.ok_or_else(conflict)
    })
    .await?;
    if job.revision != revision {
        return Err(conflict());
    }
    if job.state == "sent" {
        cleanup_delivered_sources(&state, runtime, &job, |removed| {
            let _ = state.emit("send-controls-drafts-removed", removed);
            let _ = state.emit(crate::events::MAIL_PENDING_OPS_CHANGED, ());
        })
        .await?;
    }
    run_blocking_core(move || {
        if !state.store.delete_scheduled_send(&id, revision)? {
            return Err(conflict());
        }
        if job.state != "sent" {
            cancel_follow_up_for_send(&state, &id);
        }
        let _ = state.emit(CHANGED, ());
        Ok(())
    })
    .await
}

/// A send that was undone or discarded must not leave a "tell me when they
/// reply" follow-up behind (#107).
fn cancel_follow_up_for_send(state: &AppState, send_id: &str) {
    match state
        .store
        .cancel_thread_watches_by_anchor(&format!("send:{send_id}"), now_timestamp())
    {
        Ok(0) => {}
        Ok(_) => {
            let _ = state.emit(crate::events::AGENT_EVENTS_CHANGED, ());
        }
        Err(e) => tracing::warn!("Failed to cancel the follow-up for send {send_id}: {e}"),
    }
}

async fn deliver(state: AppStateRef, job: &ScheduledSend) -> Result<SendDispatchOutcome> {
    let snapshot = run_blocking_core({
        let state = state.clone();
        let job = job.clone();
        move || stage_snapshot(&state.attachments_dir, unseal(&state.crypto, &job)?)
    })
    .await?;
    let paths: Vec<_> = snapshot
        .attachments
        .iter()
        .map(|attachment| attachment.path.clone())
        .collect();
    let request = SendEmailRequest {
        account_id: snapshot.account_id,
        to: snapshot.to,
        cc: snapshot.cc,
        bcc: snapshot.bcc,
        subject: snapshot.subject,
        body_text: snapshot.body_text,
        body_html: snapshot.body_html,
        in_reply_to: snapshot.in_reply_to,
        attachment_paths: Some(paths.clone()),
    };
    let result = dispatch_send_email(state.clone(), request).await;
    run_blocking_core(move || {
        let paths = paths
            .into_iter()
            .map(std::path::PathBuf::from)
            .collect::<Vec<_>>();
        cleanup_paths(&state.attachments_dir, &paths);
        Ok(())
    })
    .await?;
    result
}

async fn process_job<F, Fut>(
    store: &Arc<Store>,
    runtime: &SendControlRuntime,
    job: &ScheduledSend,
    now: i64,
    send: F,
) -> Result<bool>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<SendDispatchOutcome>>,
{
    if !lock(&runtime.in_flight).insert(job.id.clone()) {
        return Ok(false);
    }
    let claimed = run_blocking_core({
        let store = store.clone();
        let gate = runtime.gate.clone();
        let shutdown = runtime.shutdown.clone();
        let job = job.clone();
        move || {
            let _gate = lock(&gate);
            if shutdown.is_cancelled() {
                return Ok(false);
            }
            store.claim_scheduled_send(&job.id, job.revision, now)
        }
    })
    .await;
    match claimed {
        Ok(true) => {}
        other => {
            lock(&runtime.in_flight).remove(&job.id);
            return other;
        }
    }
    let outcome = send().await;
    if let Err(error) = &outcome {
        tracing::warn!("Scheduled send {} failed and needs review: {error}", job.id);
    }
    let sent = matches!(outcome, Ok(SendDispatchOutcome::Accepted));
    let result = match finish_with_retry(store, &job.id, job.revision + 1, sent).await {
        Ok(true) => Ok(true),
        Ok(false) => {
            tracing::warn!(
                "Scheduled send {} changed state while dispatching; outcome not recorded",
                job.id
            );
            Ok(true)
        }
        Err(error) => {
            tracing::error!(
                "Failed to record outcome (accepted={sent}) for scheduled send {}: {error}",
                job.id
            );
            lock(&runtime.unpersisted).insert(job.id.clone(), (job.revision + 1, sent));
            Err(error)
        }
    };
    lock(&runtime.in_flight).remove(&job.id);
    result
}

async fn finish_with_retry(
    store: &Arc<Store>,
    id: &str,
    revision: i64,
    sent: bool,
) -> Result<bool> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        let result = run_blocking_core({
            let store = store.clone();
            let id = id.to_string();
            move || store.finish_scheduled_send(&id, revision, sent, now_timestamp())
        })
        .await;
        match result {
            Ok(done) => return Ok(done),
            Err(error) if attempt == FINISH_ATTEMPTS => return Err(error),
            Err(error) => {
                tracing::warn!("Retrying outcome write for scheduled send {id}: {error}");
                tokio::time::sleep(Duration::from_millis(100 * u64::from(attempt))).await;
            }
        }
    }
}

/// Persist outcomes that failed to write earlier, then move any other job
/// stuck in `dispatching` to review. Returns true if anything changed.
fn recover_stuck_dispatches(store: &Store, runtime: &SendControlRuntime, now: i64) -> bool {
    let mut changed = false;
    let pending: Vec<_> = lock(&runtime.unpersisted)
        .iter()
        .map(|(id, outcome)| (id.clone(), *outcome))
        .collect();
    for (id, (revision, sent)) in pending {
        match store.finish_scheduled_send(&id, revision, sent, now) {
            Ok(finished) => {
                changed |= finished;
                lock(&runtime.unpersisted).remove(&id);
            }
            Err(e) => tracing::warn!("Still unable to record outcome for scheduled send {id}: {e}"),
        }
    }
    let exclude: Vec<String> = lock(&runtime.in_flight)
        .iter()
        .chain(lock(&runtime.unpersisted).keys())
        .cloned()
        .collect();
    match store.recover_stuck_dispatching_sends(now - STUCK_DISPATCH_SECS, now, &exclude) {
        Ok(recovered) => {
            for id in &recovered {
                tracing::warn!(
                    "Scheduled send {id} was stuck dispatching; moved to review (may already have been sent)"
                );
            }
            changed |= !recovered.is_empty();
        }
        Err(e) => tracing::warn!("Failed to recover stuck scheduled sends: {e}"),
    }
    changed
}

/// One service-owned worker continues deliveries while browser pages are closed.
pub(crate) async fn run_worker(state: AppStateRef) {
    let runtime = &state.send_controls;
    let mut next_cleanup = tokio::time::Instant::now();
    let mut last_due_error: Option<String> = None;
    loop {
        tokio::select! {
            _ = state.runtime.shutdown.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_millis(250)) => {}
        }
        let jobs = match run_blocking_core({
            let store = state.store.clone();
            move || store.due_scheduled_sends(now_timestamp())
        })
        .await
        {
            Ok(jobs) => {
                last_due_error = None;
                jobs
            }
            Err(error) => {
                let message = error.to_string();
                if last_due_error.as_deref() != Some(message.as_str()) {
                    tracing::warn!("Failed to load due scheduled sends: {message}");
                    last_due_error = Some(message);
                }
                continue;
            }
        };
        for job in jobs
            .into_iter()
            .filter(|j| j.state == "pending" && j.due_at <= now_timestamp())
        {
            if state.runtime.shutdown.is_cancelled() {
                return;
            }
            // Claims are durable; transport is invoked once, uncertain results require review.
            if let Err(error) = process_job(&state.store, runtime, &job, now_timestamp(), || {
                deliver(state.clone(), &job)
            })
            .await
            {
                tracing::warn!("Scheduled send transition failed for {}: {error}", job.id);
            }
            let _ = state.emit(CHANGED, ());
            let _ = state.emit(crate::events::MAIL_PENDING_OPS_CHANGED, ());
            next_cleanup = tokio::time::Instant::now();
        }
        if tokio::time::Instant::now() >= next_cleanup {
            next_cleanup = tokio::time::Instant::now() + Duration::from_secs(15);
            match run_blocking_core({
                let state = state.clone();
                move || {
                    Ok(recover_stuck_dispatches(
                        &state.store,
                        &state.send_controls,
                        now_timestamp(),
                    ))
                }
            })
            .await
            {
                Ok(true) => {
                    let _ = state.emit(CHANGED, ());
                }
                Ok(false) => {}
                Err(error) => tracing::warn!("Scheduled send recovery task failed: {error}"),
            }
            if let Ok(jobs) = run_blocking_core({
                let store = state.store.clone();
                move || store.list_scheduled_sends()
            })
            .await
            {
                for job in jobs.into_iter().filter(|j| j.state == "sent") {
                    if let Err(error) =
                        cleanup_delivered_sources(&state, runtime, &job, |removed| {
                            let _ = state.emit("send-controls-drafts-removed", removed);
                            let _ = state.emit(crate::events::MAIL_PENDING_OPS_CHANGED, ());
                        })
                        .await
                    {
                        tracing::warn!("Scheduled draft cleanup failed for {}: {error}", job.id);
                    }
                }
            }
        }
    }
}

pub(crate) async fn dispatch_command(
    state: AppStateRef,
    command: &str,
    args: serde_json::Value,
) -> std::result::Result<serde_json::Value, crate::error::ApiError> {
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
        "queue_controlled_send" => {
            call!(queue_controlled_send, snapshot: SendSnapshot, request_id: String, due_at: Option<i64>, undo_seconds: Option<u32>)
        }
        "list_controlled_sends" => serde_json::to_value(list_controlled_sends(state).await?)
            .map_err(crate::error::ApiError::from_serialize),
        "restore_controlled_send" => call!(restore_controlled_send, id: String, revision: i64),
        "reschedule_controlled_send" => {
            call!(reschedule_controlled_send, id: String, revision: i64, due_at: i64)
        }
        "delete_controlled_send" => call!(delete_controlled_send, id: String, revision: i64),
        _ => Err(crate::error::ApiError::NotFound(format!(
            "unknown command: {command}"
        ))),
    }
}

#[cfg(test)]
mod tests;
