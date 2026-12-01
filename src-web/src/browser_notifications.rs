use serde_json::json;
use tokio::sync::broadcast;

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationKind {
    NewMail,
    Snoozed,
    Agent,
}

/// Authenticated pages supply the browser equivalents of the desktop gate and focus.
#[derive(Clone, Default)]
pub(crate) struct NotificationPages(
    std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, PageState>>>,
);

#[derive(Clone, Copy, Default, serde::Deserialize)]
pub(crate) struct PageState {
    enabled: bool,
    focused: bool,
}

pub(crate) struct NotificationPage {
    pages: NotificationPages,
    id: String,
}

impl NotificationPages {
    pub(crate) fn register(&self) -> NotificationPage {
        let page = NotificationPage {
            pages: self.clone(),
            id: pebble_core::new_id(),
        };
        page.update(PageState::default());
        page
    }

    pub(crate) fn context(&self) -> (bool, bool) {
        let pages = self.0.lock().expect("notification pages lock poisoned");
        (
            pages.values().any(|p| p.enabled),
            pages.values().any(|p| p.focused),
        )
    }
}

impl NotificationPage {
    pub(crate) fn update(&self, state: PageState) {
        self.pages
            .0
            .lock()
            .expect("notification pages lock poisoned")
            .insert(self.id.clone(), state);
    }
}

impl Drop for NotificationPage {
    fn drop(&mut self) {
        self.pages
            .0
            .lock()
            .expect("notification pages lock poisoned")
            .remove(&self.id);
    }
}

pub const WEB_NOTIFICATION_EVENT: &str = "web:notification";

pub fn emit_browser_notification(
    broadcast: &broadcast::Sender<String>,
    title: &str,
    body: &str,
    account_id: Option<&str>,
    message_id: Option<&str>,
    kind: NotificationKind,
    message_keys: Option<&[String]>,
) {
    let mut event = json!({
        "type": WEB_NOTIFICATION_EVENT,
        "payload": {
            "kind": kind,
            "title": title,
            "body": body,
            "account_id": account_id,
            "message_id": message_id,
        },
    });
    if let Some(keys) = message_keys {
        event["payload"]["message_keys"] = json!(keys);
    }
    let _ = broadcast.send(event.to_string());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_pages_releases_their_notification_gate_and_focus() {
        let pages = NotificationPages::default();
        let background = pages.register();
        background.update(PageState {
            enabled: true,
            focused: false,
        });
        let foreground = pages.register();
        foreground.update(PageState {
            enabled: false,
            focused: true,
        });
        assert_eq!(pages.context(), (true, true));
        drop(foreground);
        assert_eq!(pages.context(), (true, false));
        drop(background);
        assert_eq!(pages.context(), (false, false));
    }
}
