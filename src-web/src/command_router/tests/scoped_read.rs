use super::*;

async fn fixture(provider: ProviderType) -> TestState {
    let state = TestState::new();
    state.add_account("a", provider);
    state.add_account("b", ProviderType::Pop3);
    state.store.with_write_async(|conn| {
        conn.execute_batch(
            "INSERT INTO folders (id,account_id,remote_id,name,folder_type) VALUES
             ('a-local','a','__local_outbox__','Local','folder'),
             ('a-selected','a','INBOX','Inbox','folder'),
             ('a-other','a','Other','Other','folder'),
             ('b-selected','b','INBOX','Inbox','folder');
             INSERT INTO messages (id,account_id,remote_id,thread_id,date,created_at,updated_at,is_deleted) VALUES
             ('selected','a','7','shared',0,0,0,0),
             ('dual','a','8','shared',0,0,0,0),
             ('other-folder','a','9','shared',0,0,0,0),
             ('other-account','b','10','shared',0,0,0,0),
             ('deleted','a','11','shared',0,0,0,1),
             ('standalone','a','12',NULL,0,0,0,0);
             INSERT INTO message_folders (message_id,folder_id) VALUES
             ('selected','a-selected'),('dual','a-selected'),('dual','a-other'),
             ('other-folder','a-other'),('other-account','b-selected'),
             ('deleted','a-selected'),('standalone','a-selected');"
        )?;
        Ok(())
    }).await.unwrap();
    state
}

async fn mark(state: &TestState, thread: &str, folders: Value) -> Value {
    let (status, result) = command(
        state,
        "update_thread_read_flags_in_folders",
        json!({
            "thread_id":thread,"folder_ids":folders,"is_read":true
        }),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{result}");
    result
}

#[tokio::test]
async fn scoped_read_keeps_other_folders_accounts_and_deleted_messages_unchanged() {
    let state = fixture(ProviderType::Pop3).await;
    assert_eq!(
        mark(
            &state,
            "shared",
            json!(["a-selected", "a-selected", "missing"])
        )
        .await,
        json!({"updated":2,"queued":0,"failed":0})
    );
    for id in ["selected", "dual"] {
        assert!(state.store.get_message(id).unwrap().unwrap().is_read);
    }
    for id in ["other-folder", "other-account", "deleted", "standalone"] {
        assert!(
            !state.store.get_message(id).unwrap().unwrap().is_read,
            "{id}"
        );
    }
    assert_eq!(
        state
            .store
            .pending_mail_ops_summary(None)
            .unwrap()
            .total_active_count,
        0
    );
    assert_eq!(
        mark(&state, "shared", json!(["b-selected"])).await,
        json!({"updated":1,"queued":0,"failed":0})
    );
    assert!(
        !state
            .store
            .get_message("other-folder")
            .unwrap()
            .unwrap()
            .is_read
    );
}

#[tokio::test]
async fn scoped_read_chunks_large_threads_and_supports_standalone_and_empty_scopes() {
    let state = fixture(ProviderType::Pop3).await;
    state.store.with_write_async(|conn| {
        let tx=conn.unchecked_transaction()?;
        for i in 0..1001 {
            let id=format!("large-{i}");
            tx.execute("INSERT INTO messages (id,account_id,remote_id,thread_id,date,created_at,updated_at)
                VALUES (?1,'a',?1,'large',0,0,0)",[&id])?;
            tx.execute("INSERT INTO message_folders (message_id,folder_id) VALUES (?1,'a-selected')",[&id])?;
        }
        tx.commit()?;
        Ok(())
    }).await.unwrap();
    assert_eq!(
        mark(&state, "large", json!(vec!["a-selected"; 501])).await,
        json!({"updated":1001,"queued":0,"failed":0})
    );
    let ids: Vec<String> = (0..1001).map(|i| format!("large-{i}")).collect();
    assert!(state
        .store
        .get_messages_batch(&ids)
        .unwrap()
        .iter()
        .all(|m| m.is_read));
    assert_eq!(
        mark(&state, "standalone", json!(["a-selected"])).await,
        json!({"updated":1,"queued":0,"failed":0})
    );
    for (thread, folders) in [
        ("shared", json!([])),
        ("missing-thread", json!(["a-selected"])),
    ] {
        assert_eq!(
            mark(&state, thread, folders).await,
            json!({"updated":0,"queued":0,"failed":0})
        );
    }
}

#[tokio::test]
async fn detailed_counts_deduplicate_requests_and_legacy_batch_still_returns_a_number() {
    let state = fixture(ProviderType::Pop3).await;
    let ids = vec!["selected".into(), "selected".into(), "missing".into()];
    let result =
        crate::commands::batch::batch_mark_read_detailed(state.state.clone(), ids.clone(), true)
            .await
            .unwrap();
    assert_eq!(
        serde_json::to_value(result).unwrap(),
        json!({"updated":1,"queued":0,"failed":1})
    );
    let (status, result) = command(
        &state,
        "batch_mark_read",
        json!({"message_ids":ids,"is_read":false}),
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(result, json!(1));
    assert!(
        !state
            .store
            .get_message("selected")
            .unwrap()
            .unwrap()
            .is_read
    );
}

fn configure_imap(state: &TestState, port: u16) {
    crate::commands::encrypted_store::store_account_auth_data(
        &state.crypto,
        &state.store,
        "a",
        &serde_json::to_vec(
            &json!({"host":"127.0.0.1","port":port,"username":"test","password":"fixture",
            "security":"plain","accept_invalid_certs":false,"allow_plaintext":true}),
        )
        .unwrap(),
    )
    .unwrap();
}

#[tokio::test]
async fn offline_read_reports_immediate_updates_and_pending_retries_as_overlapping_counts() {
    let state = fixture(ProviderType::Imap).await;
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    configure_imap(&state, port);
    assert_eq!(
        mark(&state, "shared", json!(["a-selected"])).await,
        json!({"updated":2,"queued":2,"failed":0})
    );
    assert!(
        state
            .store
            .get_message("selected")
            .unwrap()
            .unwrap()
            .is_read
    );
    assert!(state.store.get_message("dual").unwrap().unwrap().is_read);
    assert!(
        !state
            .store
            .get_message("other-folder")
            .unwrap()
            .unwrap()
            .is_read
    );
    let pending = state.store.list_pending_mail_ops("a").unwrap();
    assert_eq!(pending.len(), 2);
    assert!(pending.iter().all(|p| p.op_type == "update_flags"));
}

// A loopback protocol fixture exercises provider success and a rejected SELECT.
fn imap_fixture(state: &TestState) -> std::thread::JoinHandle<Vec<String>> {
    use std::io::{BufRead, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    configure_imap(state, listener.local_addr().unwrap().port());
    listener.set_nonblocking(true).unwrap();
    std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(10))
                }
                Err(error) => panic!("IMAP fixture accept failed: {error}"),
            }
        };
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        stream
            .write_all(b"* OK IMAP4rev1 fixture ready\r\n")
            .unwrap();
        let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
        let mut requests = Vec::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            let (tag, command) = line.trim().split_once(' ').unwrap();
            if !command.starts_with("LOGIN") {
                requests.push(command.to_owned());
            }
            let rejecting = command == "SELECT \"Rejected\"";
            let data = if command.starts_with("SELECT") && !rejecting {
                "* 4 EXISTS\r\n* OK [UIDVALIDITY 1] stable\r\n"
            } else if command.starts_with("LOGOUT") {
                "* BYE logout\r\n"
            } else {
                ""
            };
            let status = if rejecting { "NO" } else { "OK" };
            stream
                .write_all(format!("{data}{tag} {status} fixture\r\n").as_bytes())
                .unwrap();
            if command.starts_with("LOGOUT") {
                break;
            }
        }
        requests
    })
}

#[tokio::test]
async fn connected_imap_uses_remote_membership_and_separates_local_success_from_queued_failures() {
    let state = fixture(ProviderType::Imap).await;
    state.store.with_write_async(|conn| {
        conn.execute_batch("INSERT INTO messages (id,account_id,remote_id,thread_id,date,created_at,updated_at) VALUES
            ('local-copy','a','local-not-a-uid','shared',0,0,0),('bad-uid','a','not-a-uid','shared',0,0,0);
            INSERT INTO message_folders (message_id,folder_id) VALUES
            ('local-copy','a-local'),('bad-uid','a-selected'),('selected','a-local');
            DELETE FROM message_folders WHERE message_id='dual' AND folder_id='a-other';
            INSERT INTO folders (id,account_id,remote_id,name,folder_type) VALUES ('a-rejected','a','Rejected','Rejected','folder');
            UPDATE message_folders SET folder_id='a-rejected' WHERE message_id='dual';")?;
        Ok(())
    }).await.unwrap();
    let server = imap_fixture(&state);
    let result = mark(
        &state,
        "shared",
        json!(["a-selected", "a-local", "a-rejected"]),
    )
    .await;
    let requests = server.join().unwrap();
    assert_eq!(
        result,
        json!({"updated":2,"queued":2,"failed":0}),
        "{requests:?}"
    );
    for id in ["selected", "local-copy"] {
        assert!(state.store.get_message(id).unwrap().unwrap().is_read);
    }
    for id in ["dual", "bad-uid", "other-folder", "other-account"] {
        assert!(
            !state.store.get_message(id).unwrap().unwrap().is_read,
            "{id}"
        );
    }
    let stores: Vec<_> = requests
        .iter()
        .filter(|r| r.starts_with("UID STORE"))
        .collect();
    assert_eq!(stores.len(), 1, "{requests:?}");
    assert!(stores.iter().any(|r| r.starts_with("UID STORE 7 ")));
    assert!(requests.iter().any(|r| r == "SELECT \"Rejected\""));
    assert!(requests
        .iter()
        .filter(|r| r.starts_with("SELECT"))
        .all(|r| r.contains("INBOX") || r.contains("Rejected")));
    let pending = state.store.list_pending_mail_ops("a").unwrap();
    assert_eq!(pending.len(), 2);
    assert!(pending
        .iter()
        .all(|p| ["dual", "bad-uid"].contains(&p.message_id.as_str())));
}
