import { useEffect } from "react";
import { listen, reportWebNotificationState } from "../runtime/events";
import { acknowledgeWebNotification, getWebNotificationsEnabled, showWebNotification } from "../runtime/notifications";
import { WEB_NOTIFICATION_DISABLED_EVENT } from "../runtime/local-events";
import { useUIStore } from "@/stores/ui.store";

interface WebNotificationEventPayload {
  kind?: "new_mail" | "snoozed" | "agent";
  title?: string;
  body?: string;
  account_id?: string | null;
  message_id?: string | null;
  message_keys?: string[];
}

export function useWebNotifications() {
  useEffect(() => {
    const onDisabled = () => {
      if (useUIStore.getState().notificationsEnabled) {
        useUIStore.getState().setNotificationsEnabled(false);
      }
    };
    window.addEventListener(WEB_NOTIFICATION_DISABLED_EVENT, onDisabled);
    const reportState = () => reportWebNotificationState(getWebNotificationsEnabled());
    window.addEventListener("focus", reportState);
    window.addEventListener("blur", reportState);
    document.addEventListener("visibilitychange", reportState);
    reportState();

    const notification = listen<WebNotificationEventPayload>("web:notification", ({ payload }) => {
      if (!getWebNotificationsEnabled() || !payload.title) return;
      if ((payload.kind === "new_mail" || payload.kind === "agent") && document.visibilityState === "visible" && document.hasFocus()) return;
      void showWebNotification(
        payload.title,
        payload.body ?? "",
        payload.message_id
          ? {
              account_id: payload.account_id ?? undefined,
              message_id: payload.message_id,
            }
          : undefined,
      ).then(async (shown) => {
        if (shown && payload.account_id && payload.message_keys?.length) {
          await acknowledgeWebNotification(payload.account_id, payload.message_keys);
        }
      }).catch(() => {});
    });

    return () => {
      window.removeEventListener(WEB_NOTIFICATION_DISABLED_EVENT, onDisabled);
      window.removeEventListener("focus", reportState);
      window.removeEventListener("blur", reportState);
      document.removeEventListener("visibilitychange", reportState);
      notification.then((un) => un()).catch(() => {});
    };
  }, []);
}
