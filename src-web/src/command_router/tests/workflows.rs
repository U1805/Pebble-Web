use super::*;
use axum::routing::get;

fn authorization(state: &TestState) -> String {
    format!(
        "Bearer {}",
        auth::create_token(&state.config.jwt_secret, 1).unwrap()
    )
}

async fn download(state: &TestState, id: &str, authenticated: bool) -> (StatusCode, Vec<u8>) {
    let app = Router::new()
        .route("/files/{id}", get(crate::file_transfers::download))
        .with_state(state.state.clone());
    let mut request = Request::get(format!("/files/{id}"));
    if authenticated {
        request = request.header("authorization", authorization(state));
    }
    let response = app
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 8 * 1024 * 1024)
        .await
        .unwrap()
        .to_vec();
    (status, body)
}

#[tokio::test]
async fn queued_send_owns_its_draft_and_restores_encrypted_content_after_revision_checks() {
    let state = TestState::new();
    state.add_account("imap", ProviderType::Imap);
    let path = crate::commands::compose::stage_compose_attachment_bytes(
        &state.attachments_dir,
        "report.txt",
        b"private attachment",
    )
    .unwrap();
    let (status, draft) = command(&state, "save_draft", json!({
        "account_id":"imap", "to":["to@example.test"], "cc":[], "bcc":["hidden@example.test"],
        "subject":"Owned draft", "body_text":"private body", "attachment_paths":[path], "editor_mode":"markdown"
    }), true).await;
    assert_eq!(status, StatusCode::OK, "{draft}");
    let id = pebble_core::new_id();
    let snapshot = json!({
        "sourceDrafts":[{"accountId":"imap","id":draft,"remoteId":"untrusted-client-value"}],
        "accountId":"imap", "to":["to@example.test"], "cc":[], "bcc":["hidden@example.test"],
        "subject":"Private scheduled mail", "bodyText":"private body", "bodyHtml":"<p>private body</p>",
        "inReplyTo":"<parent@example.test>", "editorMode":"markdown", "composeMode":"reply-all",
        "rawSource":"**private body**", "richTextHtml":"<p>private body</p>", "quotedReplyHtml":"",
        "attachments":[{"name":"report.txt","path":path,"size":18}]
    });
    let args =
        json!({"snapshot":snapshot,"request_id":id,"due_at":pebble_core::now_timestamp()+7200});
    let (status, queued) = command(&state, "queue_controlled_send", args.clone(), true).await;
    assert_eq!(status, StatusCode::OK, "{queued}");
    assert_eq!(queued["revision"], 0);
    assert_eq!(queued["state"], "pending");
    assert_eq!(
        command(&state, "queue_controlled_send", args.clone(), true)
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(state.store.list_scheduled_sends().unwrap().len(), 1);
    let saved = state.store.get_scheduled_send(&id).unwrap().unwrap();
    assert!(!String::from_utf8_lossy(&saved.payload).contains("private body"));
    let mut edited = args;
    edited["snapshot"]["subject"] = json!("Changed after request");
    assert_eq!(
        command(&state, "queue_controlled_send", edited, true)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        command(&state, "get_draft", json!({"draft_id":draft}), true)
            .await
            .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        command(
            &state,
            "restore_controlled_send",
            json!({"id":id,"revision":7}),
            true
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        command(
            &state,
            "reschedule_controlled_send",
            json!({"id":id,"revision":0,"due_at":pebble_core::now_timestamp()+10800}),
            true
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        command(
            &state,
            "restore_controlled_send",
            json!({"id":id,"revision":0}),
            true
        )
        .await
        .0,
        StatusCode::BAD_REQUEST
    );
    let (status, restored) = command(
        &state,
        "restore_controlled_send",
        json!({"id":id,"revision":1}),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{restored}");
    assert_eq!(restored["sourceDrafts"], json!([]));
    assert_eq!(restored["bcc"], json!(["hidden@example.test"]));
    assert_eq!(restored["rawSource"], "**private body**");
    assert_eq!(
        std::fs::read(restored["attachments"][0]["path"].as_str().unwrap()).unwrap(),
        b"private attachment"
    );
    assert_eq!(
        command(&state, "get_draft", json!({"draft_id":draft}), true)
            .await
            .0,
        StatusCode::OK
    );
    let revision = state
        .store
        .get_scheduled_send(&id)
        .unwrap()
        .unwrap()
        .revision;
    assert_eq!(
        command(
            &state,
            "delete_controlled_send",
            json!({"id":id,"revision":revision}),
            true
        )
        .await
        .0,
        StatusCode::OK
    );
    assert!(state.store.get_scheduled_send(&id).unwrap().is_none());
}

const MIME: &str = "From: Sender <sender@example.test>\r\nTo: to@example.test\r\nSubject: Local archive\r\nDate: Mon, 30 Nov 2026 01:00:00 +0000\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=parts\r\n\r\n--parts\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nOriginal body\r\n--parts\r\nContent-Type: text/plain; name=report.txt\r\nContent-Disposition: attachment; filename=report.txt\r\nContent-Transfer-Encoding: base64\r\n\r\ncGF5bG9hZA==\r\n--parts--\r\n";

#[tokio::test]
async fn browser_archive_upload_import_export_and_attachment_round_trip() {
    let state = TestState::new();
    state.add_account("gmail", ProviderType::Gmail);
    let (status, archive) = command(
        &state,
        "mail_archive_create",
        json!({"account_id":"gmail","name":"Local mail"}),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{archive}");
    let archive_id = archive["id"].as_str().unwrap();
    let (_, folders) = command(
        &state,
        "mail_archive_folders",
        json!({"archive_id":archive_id}),
        true,
    )
    .await;
    let folder_id = folders[0]["id"].as_str().unwrap();
    let body = format!("--upload\r\nContent-Disposition: form-data; name=\"files\"; filename=\"one.eml\"\r\nContent-Type: message/rfc822\r\n\r\n{MIME}\r\n--upload\r\nContent-Disposition: form-data; name=\"files\"; filename=\"duplicate.eml\"\r\nContent-Type: message/rfc822\r\n\r\n{MIME}\r\n--upload--\r\n");
    let app = Router::new()
        .route("/upload", post(crate::commands::mail_archive::upload))
        .with_state(state.state.clone());
    let response = app
        .oneshot(
            Request::post("/upload")
                .header("authorization", authorization(&state))
                .header("content-type", "multipart/form-data; boundary=upload")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let selection: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(selection["files"].as_array().unwrap().len(), 2);
    for (preview, imported, duplicates) in [(true, 1, 1), (false, 1, 1), (false, 0, 2)] {
        let (status, report) = command(&state, "mail_archive_import", json!({"request":{
            "job_id":pebble_core::new_id(),"selection_id":selection["id"],"archive_id":archive_id,"folder_id":folder_id,"preview":preview
        }}), true).await;
        assert_eq!(status, StatusCode::OK, "{report}");
        assert_eq!(report["imported"], imported);
        assert_eq!(report["duplicates"], duplicates);
        assert_eq!(report["failed"], 0);
    }
    let (status, messages) = command(
        &state,
        "mail_archive_messages",
        json!({"archive_id":archive_id,"folder_id":folder_id,"query":"","offset":0}),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{messages}");
    assert_eq!(messages.as_array().unwrap().len(), 1);
    let message_id = messages[0]["id"].as_str().unwrap();
    let (_, detail) = command(
        &state,
        "mail_archive_read",
        json!({"archive_id":archive_id,"message_id":message_id}),
        true,
    )
    .await;
    assert!(detail["metadata"]["body_text"]
        .as_str()
        .unwrap()
        .contains("Original body"));
    assert_eq!(
        detail["metadata"]["attachments"][0]["filename"],
        "report.txt"
    );
    for format in ["eml", "mbox"] {
        let (status, exported) = command(&state, "mail_archive_export", json!({"request":{
            "job_id":pebble_core::new_id(),"source":{"kind":"archive","archive_id":archive_id,"folder_id":null,"message_ids":[message_id,message_id]},"format":format
        }}), true).await;
        assert_eq!(status, StatusCode::OK, "{exported}");
        assert_eq!(exported["report"]["imported"], 1);
        let ticket = exported["download"]["id"].as_str().unwrap();
        if format == "eml" {
            assert_eq!(
                download(&state, ticket, false).await.0,
                StatusCode::UNAUTHORIZED
            );
        }
        let (status, raw) = download(&state, ticket, true).await;
        assert_eq!(status, StatusCode::OK);
        if format == "eml" {
            assert_eq!(raw, MIME.as_bytes());
        } else {
            let mut lines = raw.splitn(2, |byte| *byte == b'\n');
            assert!(lines.next().unwrap().starts_with(b"From "));
            assert_eq!(
                lines.next().unwrap().strip_suffix(b"\n").unwrap(),
                MIME.as_bytes()
            );
        }
    }
    assert_eq!(
        download(&state, "../../etc/passwd", true).await.0,
        StatusCode::NOT_FOUND
    );
    let (status, attachment) = command(
        &state,
        "mail_archive_save_attachment",
        json!({"archive_id":archive_id,"message_id":message_id,"attachment_index":0}),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{attachment}");
    assert_eq!(attachment["filename"], "report.txt");
    assert_eq!(
        download(&state, attachment["download"]["id"].as_str().unwrap(), true)
            .await
            .1,
        b"payload"
    );
    assert_eq!(state.store.count_all_messages().unwrap(), 0);
    assert_eq!(
        state
            .store
            .pending_mail_ops_summary(None)
            .unwrap()
            .total_active_count,
        0
    );
}

#[tokio::test]
async fn preview_and_save_all_share_safe_attachment_sources_and_report_missing_files() {
    use std::io::Cursor;
    let state = TestState::new();
    state.add_account("imap", ProviderType::Imap);
    let mut png = Cursor::new(Vec::new());
    image::DynamicImage::new_rgba8(2, 2)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    let first = crate::commands::compose::stage_compose_attachment_bytes(
        &state.attachments_dir,
        "image.png",
        png.get_ref(),
    )
    .unwrap();
    let second = crate::commands::compose::stage_compose_attachment_bytes(
        &state.attachments_dir,
        "image.png",
        png.get_ref(),
    )
    .unwrap();
    let missing = crate::commands::compose::stage_compose_attachment_bytes(
        &state.attachments_dir,
        "missing.txt",
        b"gone",
    )
    .unwrap();
    let (status, draft) = command(&state, "save_draft", json!({"account_id":"imap","to":["to@example.test"],"cc":[],"bcc":[],"subject":"Attachments","body_text":"Body","attachment_paths":[first,second,missing]}), true).await;
    assert_eq!(status, StatusCode::OK, "{draft}");
    let attachments = state
        .store
        .list_attachments_by_message(draft.as_str().unwrap())
        .unwrap();
    let image = attachments
        .iter()
        .find(|a| a.filename == "image.png")
        .unwrap();
    let (status, preview) = command(
        &state,
        "preview_attachment",
        json!({"attachment_id":image.id}),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["mime_type"], "image/png");
    let missing = attachments
        .iter()
        .find(|a| a.filename == "missing.txt")
        .unwrap();
    std::fs::remove_file(missing.local_path.as_ref().unwrap()).unwrap();
    let mut events = state.ws_broadcast.subscribe();
    let (status, saved) = command(
        &state,
        "save_all_attachments",
        json!({"message_id":draft}),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{saved}");
    let mut completed = 0;
    while let Ok(event) = events.try_recv() {
        let event: Value = serde_json::from_str(&event).unwrap();
        if event["type"] == "attachment:download-progress"
            && event["payload"]["bytes_copied"] == event["payload"]["total_bytes"]
        {
            completed += 1;
        }
    }
    assert_eq!(completed, 2);
    assert_eq!(
        saved["results"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["error"].is_null())
            .count(),
        2
    );
    let (_, bytes) = download(&state, saved["download"]["id"].as_str().unwrap(), true).await;
    let zip = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
    assert_eq!(zip.len(), 2);
    let mut names = zip.file_names().collect::<Vec<_>>();
    names.sort();
    assert_eq!(names, vec!["image (1).png", "image.png"]);
}
