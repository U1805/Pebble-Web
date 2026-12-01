use super::*;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[tokio::test]
async fn http_and_scheduled_sends_deliver_once_and_preserve_envelope_and_body() {
    let state = TestState::new();
    state.add_account("sender", ProviderType::Pop3);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    crate::commands::encrypted_store::store_account_auth_data(
        &state.crypto,
        &state.store,
        "sender",
        &serde_json::to_vec(&json!({
            "smtp": {
                "host":"127.0.0.1", "port":port, "username":"sender@example.test",
                "password":"fixture-only", "security":"plain", "accept_invalid_certs":false
            },
            "allow_plaintext":true
        }))
        .unwrap(),
    )
    .unwrap();
    let server = tokio::spawn(async move {
        let mut delivered = Vec::new();
        for _ in 0..2 {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            stream
                .get_mut()
                .write_all(b"220 loopback SMTP ready\r\n")
                .await
                .unwrap();
            let mut recipients = Vec::new();
            let mut body = String::new();
            loop {
                let mut line = String::new();
                if stream.read_line(&mut line).await.unwrap() == 0 {
                    break;
                }
                let reply: &[u8] = if line.starts_with("EHLO") {
                    b"250-loopback\r\n250-AUTH PLAIN\r\n250 8BITMIME\r\n"
                } else if line.starts_with("AUTH") {
                    b"235 authenticated\r\n"
                } else if line.starts_with("RCPT TO:") {
                    recipients.push(line.trim().to_string());
                    b"250 recipient accepted\r\n"
                } else if line.starts_with("DATA") {
                    stream
                        .get_mut()
                        .write_all(b"354 send message\r\n")
                        .await
                        .unwrap();
                    loop {
                        let mut line = String::new();
                        assert!(stream.read_line(&mut line).await.unwrap() > 0);
                        if line == ".\r\n" {
                            break;
                        }
                        body.push_str(&line);
                    }
                    b"250 message accepted\r\n"
                } else if line.starts_with("QUIT") {
                    stream
                        .get_mut()
                        .write_all(b"221 closing\r\n")
                        .await
                        .unwrap();
                    break;
                } else {
                    b"250 OK\r\n"
                };
                stream.get_mut().write_all(reply).await.unwrap();
            }
            delivered.push((recipients, body));
        }
        delivered
    });

    let (status, result) = command(
        &state,
        "send_email",
        json!({
            "account_id":"sender", "to":["to@example.test"], "cc":["cc@example.test"],
            "bcc":["hidden@example.test"], "subject":"HTTP send", "body_text":"HTTP body",
            "attachment_paths":null
        }),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    assert!(result.is_null());
    let hits = state.search.search("HTTP", 10).unwrap();
    assert_eq!(hits.len(), 1);
    let sent = state
        .store
        .get_message(&hits[0].message_id)
        .unwrap()
        .unwrap();
    assert_eq!(sent.subject, "HTTP send");
    assert_eq!(
        state.store.get_message_folder_ids(&sent.id).unwrap(),
        vec![
            state
                .store
                .find_folder_by_role("sender", pebble_core::FolderRole::Sent)
                .unwrap()
                .unwrap()
                .id
        ]
    );

    let (status, queued) = command(
        &state,
        "queue_controlled_send",
        json!({
            "request_id":pebble_core::new_id(), "undo_seconds":1,
            "snapshot":{
                "sourceDrafts":[], "accountId":"sender", "to":["to@example.test"],
                "cc":["cc@example.test"], "bcc":["hidden@example.test"],
                "subject":"Scheduled send", "bodyText":"Scheduled body", "bodyHtml":null,
                "inReplyTo":null, "editorMode":"markdown", "composeMode":"new",
                "rawSource":"Scheduled body", "richTextHtml":"", "quotedReplyHtml":"",
                "attachments":[]
            }
        }),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{queued}");
    let worker = tokio::spawn(crate::send_controls::run_worker(state.state.clone()));
    let delivered = tokio::time::timeout(std::time::Duration::from_secs(10), server)
        .await
        .unwrap()
        .unwrap();
    state.runtime.shutdown.cancel();
    tokio::time::timeout(std::time::Duration::from_secs(2), worker)
        .await
        .unwrap()
        .unwrap();

    for ((recipients, body), (subject, text)) in delivered.iter().zip([
        ("HTTP send", "HTTP body"),
        ("Scheduled send", "Scheduled body"),
    ]) {
        assert_eq!(recipients.len(), 3);
        for address in ["to@example.test", "cc@example.test", "hidden@example.test"] {
            assert!(recipients
                .iter()
                .any(|recipient| recipient.contains(address)));
        }
        assert!(body.contains(subject));
        assert!(body.contains(text));
        assert!(!body.contains("Bcc:"));
    }
    assert_eq!(
        state
            .store
            .get_scheduled_send(queued["id"].as_str().unwrap())
            .unwrap()
            .unwrap()
            .state,
        "sent"
    );
    assert_eq!(
        state
            .store
            .pending_mail_ops_summary(None)
            .unwrap()
            .total_active_count,
        0
    );
}
