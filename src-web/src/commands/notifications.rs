use crate::{error::ApiError, state::AppStateRef};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct NotificationLabels {
    /// Title of a new-mail notification.
    pub new_mail_title: String,
    /// Body used when a message has neither sender nor subject.
    pub new_message_fallback: String,
    /// Summary body for a burst of mail; `{n}` = count, `{latest}` = newest message.
    pub new_mail_summary: String,
    /// Label of the "open" action button.
    pub open_action: String,
    /// Title of a snooze-reminder notification.
    pub snoozed_title: String,
    pub test_title: String,
    pub test_body: String,
    /// Tray tooltip while unread new mail is waiting.
    pub tray_attention_tooltip: String,
    /// Title of the agent's own notifications (follow-ups, nudges, briefing).
    pub agent_title: String,
    /// A followed thread got a reply; `{from}`, `{title}`.
    pub watch_reply: String,
    /// A follow-up passed its deadline without a reply; `{title}`.
    pub watch_overdue: String,
    /// One message is waiting for the user's reply; `{from}`, `{subject}`.
    pub awaiting_one: String,
    /// Several are; `{n}`.
    pub awaiting_many: String,
    /// Daily briefing body; `{important}`, `{awaiting}`, `{followups}`.
    pub briefing_body: String,
    /// Several assistant messages in one notification; `{n}`.
    pub agent_many: String,
    /// A deadline from a mail is coming up; `{subject}`, `{time}`.
    pub deadline_soon: String,
    /// An MCP client proposed a draft; `{client}`, `{subject}`.
    pub draft_proposal: String,
    /// An app asks to connect over MCP; `{client}`.
    pub mcp_pair: String,
}

impl Default for NotificationLabels {
    fn default() -> Self {
        Self {
            new_mail_title: "Pebble - New mail".to_string(),
            new_message_fallback: "New message".to_string(),
            new_mail_summary: "{n} new messages — latest: {latest}".to_string(),
            open_action: "Open".to_string(),
            snoozed_title: "Pebble - Snoozed message".to_string(),
            test_title: "Pebble - Test notification".to_string(),
            test_body: "Desktop notifications are working.".to_string(),
            tray_attention_tooltip: "Pebble - New mail".to_string(),
            agent_title: "Pebble".to_string(),
            watch_reply: "{from} replied: {title}".to_string(),
            watch_overdue: "Still no reply: {title}".to_string(),
            awaiting_one: "{from} is waiting for your reply: {subject}".to_string(),
            awaiting_many: "{n} messages are waiting for your reply".to_string(),
            briefing_body: "Today: {important} important, {awaiting} waiting for your reply, {followups} follow-ups".to_string(),
            agent_many: "{n} new messages from Pebble".to_string(),
            deadline_soon: "Due {time}: {subject}".to_string(),
            draft_proposal: "{client} proposed a draft: {subject}".to_string(),
            mcp_pair: "{client} asks to use your mail. Answer in Pebble.".to_string(),
        }
    }
}

/// Replace `{name}` placeholders in a label template.
pub fn fill(template: &str, values: &[(&str, &str)]) -> String {
    let mut out = template.to_string();
    for (name, value) in values {
        out = out.replace(&format!("{{{name}}}"), value);
    }
    out
}

impl NotificationLabels {
    /// Fill the burst-summary template.
    pub fn summary(&self, count: usize, latest: &str) -> String {
        self.new_mail_summary
            .replace("{n}", &count.to_string())
            .replace("{latest}", latest)
    }

    /// Replace blank fields with the English defaults so a partial update can
    /// never produce an empty notification title.
    pub(crate) fn or_defaults(mut self) -> Self {
        let defaults = Self::default();
        let fields = [
            (&mut self.new_mail_title, defaults.new_mail_title),
            (
                &mut self.new_message_fallback,
                defaults.new_message_fallback,
            ),
            (&mut self.new_mail_summary, defaults.new_mail_summary),
            (&mut self.open_action, defaults.open_action),
            (&mut self.snoozed_title, defaults.snoozed_title),
            (&mut self.test_title, defaults.test_title),
            (&mut self.test_body, defaults.test_body),
            (
                &mut self.tray_attention_tooltip,
                defaults.tray_attention_tooltip,
            ),
            (&mut self.agent_title, defaults.agent_title),
            (&mut self.watch_reply, defaults.watch_reply),
            (&mut self.watch_overdue, defaults.watch_overdue),
            (&mut self.awaiting_one, defaults.awaiting_one),
            (&mut self.awaiting_many, defaults.awaiting_many),
            (&mut self.briefing_body, defaults.briefing_body),
            (&mut self.agent_many, defaults.agent_many),
            (&mut self.deadline_soon, defaults.deadline_soon),
            (&mut self.draft_proposal, defaults.draft_proposal),
            (&mut self.mcp_pair, defaults.mcp_pair),
        ];
        for (field, default) in fields {
            if field.trim().is_empty() {
                *field = default;
            }
        }
        self
    }
}

/// Notification labels belong to a service instance, shared with its workers.
#[derive(Clone, Default)]
pub(crate) struct NotificationState(std::sync::Arc<std::sync::RwLock<NotificationLabels>>);

impl NotificationState {
    pub(crate) fn labels(&self) -> NotificationLabels {
        self.0
            .read()
            .expect("notification labels lock poisoned")
            .clone()
    }
    fn set_labels(&self, labels: NotificationLabels) {
        *self.0.write().expect("notification labels lock poisoned") = labels.or_defaults();
    }
}

/// Update mail notification labels for this service instance. Browser test
/// notifications retain the same labels in the calling page's runtime.
pub async fn set_notification_labels(state: AppStateRef, args: Value) -> Result<Value, ApiError> {
    #[derive(Deserialize)]
    struct Args {
        labels: NotificationLabels,
    }
    let args: Args = serde_json::from_value(args)
        .map_err(|e| ApiError::BadRequest(format!("invalid set_notification_labels args: {e}")))?;
    state.notification_labels.set_labels(args.labels);
    Ok(Value::Null)
}
