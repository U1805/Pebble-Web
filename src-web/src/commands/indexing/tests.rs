use super::*;
use crate::test_support::TestState;
use pebble_core::ProviderType;

#[tokio::test]
async fn flush_coalesces_browser_events_and_notifications_and_commits_reconciliation() {
    let state = TestState::new();
    state.add_account("a", ProviderType::Pop3);
    state
        .store
        .set_notify_prefs_json("", r#"{"mode":"all"}"#, 1)
        .unwrap();
    let labels = super::super::notifications::NotificationLabels {
        new_mail_title: "新邮件".into(),
        snoozed_title: "到期提醒".into(),
        new_mail_summary: "{n} 封新邮件，最新：{latest}".into(),
        ..Default::default()
    };
    super::super::notifications::set_notification_labels(
        state.state.clone(),
        json!({"labels":labels}),
    )
    .await
    .unwrap();
    for (id, role) in [("inbox", Some("inbox")), ("label", None)] {
        let folder = serde_json::from_value(json!({
            "id":id,"account_id":"a","remote_id":id,"name":id,"folder_type":"folder",
            "role":role,"parent_id":null,"color":null,"is_system":false,"sort_order":0
        }))
        .unwrap();
        state.store.insert_folder(&folder).unwrap();
    }
    let (tx, mut rx) = mpsc::unbounded_channel();
    for i in 0..5 {
        let id = format!("m{i}");
        let message = serde_json::from_value(json!({
            "id":id,"account_id":"a","remote_id":id,"message_id_header":null,
            "in_reply_to":null,"references_header":null,"thread_id":null,"subject":id,
            "snippet":"body","from_address":"sender@example.test","from_name":"Sender",
            "to_list":[],"cc_list":[],"bcc_list":[],"body_text":"body","body_html_raw":"",
            "has_attachments":false,"is_read":false,"is_starred":false,"is_draft":false,
            "date":i,"remote_version":null,"is_deleted":false,"deleted_at":null,"created_at":1,"updated_at":1
        })).unwrap();
        let folders = if i % 2 == 0 {
            vec!["inbox".into(), "label".into()]
        } else {
            vec!["inbox".into()]
        };
        state.store.insert_message(&message, &folders).unwrap();
        tx.send(pebble_mail::StoredMessage {
            message,
            folder_ids: folders,
            notify: true,
            reconciliation: i == 4,
            signals: Default::default(),
        })
        .unwrap();
    }
    state
        .store
        .add_search_pending(&["m4".into()], "index")
        .unwrap();
    drop(tx);
    let mut events = state.ws_broadcast.subscribe();
    index_new_messages(
        &state.search,
        &state.store,
        &mut rx,
        state.ws_broadcast.clone(),
        &state.notification_labels,
        &state.model_triage.sender(),
    )
    .await;
    assert_eq!(state.search.doc_count(), 5);
    assert!(state.store.list_search_pending().unwrap().is_empty());
    let mut received = Vec::new();
    while let Ok(event) = events.try_recv() {
        received.push(serde_json::from_str::<serde_json::Value>(&event).unwrap());
    }
    let mail: Vec<_> = received
        .iter()
        .filter(|event| event["type"] == events::MAIL_NEW)
        .collect();
    assert_eq!(mail.len(), 1);
    assert_eq!(mail[0]["payload"]["message_id"], "m3");
    assert_eq!(mail[0]["payload"]["folder_ids"], json!(["inbox", "label"]));
    let notifications: Vec<_> = received
        .iter()
        .filter(|event| event["type"] == "web:notification")
        .collect();
    assert_eq!(notifications.len(), 1);
    assert_eq!(notifications[0]["payload"]["title"], "新邮件");
    assert_eq!(notifications[0]["payload"]["kind"], "new_mail");
    assert!(notifications[0].to_string().contains("4 封新邮件"));
    assert!(!notifications[0].to_string().contains("m4"));
    assert_eq!(
        notifications[0]["payload"]["message_keys"]
            .as_array()
            .unwrap()
            .len(),
        4
    );
    assert!(received
        .iter()
        .any(|event| event["type"] == events::NOTIFY_CHANGED));
    state
        .store
        .snooze_message(&pebble_core::SnoozedMessage {
            message_id: "m0".into(),
            snoozed_at: 0,
            unsnoozed_at: 1,
            return_to: "inbox".into(),
        })
        .unwrap();
    crate::snooze_watcher::process_due_snoozes(
        state.store.clone(),
        state.ws_broadcast.clone(),
        &state.notification_labels,
    )
    .await;
    let unsnoozed: serde_json::Value = serde_json::from_str(&events.recv().await.unwrap()).unwrap();
    assert_eq!(unsnoozed["type"], events::MAIL_UNSNOOZED);
    assert_eq!(unsnoozed["payload"]["message_id"], "m0");
    let reminder: serde_json::Value = serde_json::from_str(&events.recv().await.unwrap()).unwrap();
    assert_eq!(reminder["payload"]["kind"], "snoozed");
    assert_eq!(reminder["payload"]["title"], "到期提醒");
    assert!(state.store.get_snoozed_message("m0").unwrap().is_none());
}
