import {
  WEB_NOTIFICATION_DISABLED_EVENT,
  WEB_NOTIFICATION_OPEN_EVENT,
} from "./local-events";

import type { NotificationLabels } from "@/lib/generated/ipc";
import { API_BASE, authHeaders, webHttpError } from "./http";
import { reportWebNotificationState } from "./events";

const NOTIFICATIONS_ENABLED_KEY = "pebble-notifications-enabled";
let webNotificationsEnabled = false;
const defaultTestLabels = { test_title: "Pebble - Test notification", test_body: "Desktop notifications are working." };
let testLabels = defaultTestLabels;

export function setWebTestNotificationLabels(labels: NotificationLabels): void {
  testLabels = {
    test_title: labels.test_title.trim() ? labels.test_title : defaultTestLabels.test_title,
    test_body: labels.test_body.trim() ? labels.test_body : defaultTestLabels.test_body,
  };
}
let notificationPermissionRequest: Promise<boolean> | null = null;

export interface WebNotificationTarget {
  account_id?: string;
  message_id?: string;
}

export function initializeWebNotificationPreference(namespace: string): void {
  if (typeof localStorage === "undefined") return;
  const normalized = namespace.trim();
  if (!normalized) return;
  const scopedKey = `pebble:profile:${normalized}:${NOTIFICATIONS_ENABLED_KEY}`;
  try {
    if (localStorage.getItem(scopedKey) === null && localStorage.getItem(NOTIFICATIONS_ENABLED_KEY) === null) {
      localStorage.setItem(scopedKey, "false");
    }
  } catch {
    // Shared profile storage will keep its normal fallback behavior.
  }
}

export function getWebNotificationsEnabled(): boolean {
  return webNotificationsEnabled;
}

export function setWebNotificationsEnabled(enabled: boolean): void {
  webNotificationsEnabled = enabled;
  reportWebNotificationState(enabled);
}

export function disableWebNotifications(): void {
  webNotificationsEnabled = false;
  reportWebNotificationState(false);
  if (typeof window !== "undefined") {
    window.dispatchEvent(new Event(WEB_NOTIFICATION_DISABLED_EVENT));
  }
}

export async function requestWebNotificationPermission(): Promise<boolean> {
  if (typeof Notification === "undefined") return false;
  if (Notification.permission === "granted") return true;
  if (Notification.permission === "denied") return false;
  if (notificationPermissionRequest) return notificationPermissionRequest;

  notificationPermissionRequest = (async () => {
    try {
      return (await Notification.requestPermission()) === "granted";
    } catch {
      return false;
    }
  })();

  try {
    return await notificationPermissionRequest;
  } finally {
    notificationPermissionRequest = null;
  }
}

function createWebNotification(
  title: string,
  body: string,
  target?: WebNotificationTarget,
): void {
  if (typeof Notification === "undefined" || Notification.permission !== "granted") {
    throw new Error("Browser notification permission is not granted");
  }
  const notification = new Notification(title, { body });
  notification.onclick = () => {
    window.focus();
    if (target?.message_id) window.dispatchEvent(new CustomEvent(WEB_NOTIFICATION_OPEN_EVENT, { detail: target }));
    notification.close();
  };
}

export async function showWebNotification(
  title: string,
  body: string,
  target?: WebNotificationTarget,
): Promise<boolean> {
  try {
    createWebNotification(title, body, target);
    return true;
  } catch {
    if (typeof Notification === "undefined" || Notification.permission !== "granted") {
      disableWebNotifications();
    }
    // User notifications must not make mail processing fail.
    return false;
  }
}

/** Receipt follows successful browser creation, including every message in a summary. */
export async function acknowledgeWebNotification(accountId: string, messageKeys: string[]): Promise<void> {
  const response = await fetch(`${API_BASE}/notifications/delivered`, {
    method: "POST",
    headers: authHeaders(),
    body: JSON.stringify({ account_id: accountId, message_keys: messageKeys }),
  });
  if (!response.ok) throw await webHttpError(response);
}

export async function showWebTestNotification(): Promise<void> {
  createWebNotification(testLabels.test_title, testLabels.test_body);
}
