import { cleanup, renderHook, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import type { NotificationLabels } from "@/lib/generated/ipc";
import { useWebNotifications } from "./Notifications";
import { invokeWeb } from "../runtime/invoke";
import { setWebNotificationsEnabled } from "../runtime/notifications";
import { WEB_NOTIFICATION_OPEN_EVENT } from "../runtime/local-events";

const events = vi.hoisted(() => ({ handler: (_event: { payload: unknown }) => {} }));
vi.mock("../runtime/events", () => ({
  reportWebNotificationState: vi.fn(),
  listen: async (_name: string, handler: typeof events.handler) => {
    events.handler = handler;
    return () => {};
  },
}));

afterEach(() => {
  cleanup();
  setWebNotificationsEnabled(false);
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

it("uses localized test labels, suppresses focused new mail and opens background notifications", async () => {
  const shown: BrowserNotification[] = [];
  class BrowserNotification {
    static permission = "granted";
    onclick: (() => void) | null = null;
    close = vi.fn();
    constructor(public title: string, public options: { body: string }) { shown.push(this); }
  }
  vi.stubGlobal("Notification", BrowserNotification);
  const fetch = vi.spyOn(globalThis, "fetch").mockResolvedValue(new Response("null", { status: 200 }));
  const focus = vi.spyOn(window, "focus").mockImplementation(() => {});
  const focused = vi.spyOn(document, "hasFocus").mockReturnValue(true);
  vi.spyOn(document, "visibilityState", "get").mockReturnValue("visible");
  const labels: NotificationLabels = {
    new_mail_title: "新邮件", new_message_fallback: "新消息", new_mail_summary: "{n} 封：{latest}",
    open_action: "打开", snoozed_title: "到期提醒", test_title: "测试通知", test_body: "通知正常。", tray_attention_tooltip: "新邮件",
    draft_proposal: "draft", mcp_pair: "pair", deadline_soon: "Due {time}: {subject}", agent_title: "Pebble", watch_reply: "{from} 回复了 {title}", watch_overdue: "{title} 尚未回复",
    awaiting_one: "{from} 正在等你回复：{subject}", awaiting_many: "{n} 封邮件等待回复",
    briefing_body: "今日：{important} 封重要邮件，{awaiting} 封待回复，{followups} 个跟进", agent_many: "{n} 条助手消息",
  };
  await invokeWeb("set_notification_labels", { labels });
  expect(JSON.parse(fetch.mock.calls[0][1]!.body as string)).toEqual({ labels });
  setWebNotificationsEnabled(true);
  await invokeWeb("show_test_notification");
  expect(shown[0].title).toBe("测试通知");
  expect(shown[0].options.body).toBe("通知正常。");
  renderHook(useWebNotifications);
  const payload = { kind: "new_mail", title: "新邮件", body: "发件人：主题", account_id: "a", message_id: "m", message_keys: ["key:m"] };
  events.handler({ payload });
  expect(shown).toHaveLength(1);
  events.handler({ payload: { ...payload, kind: "agent" } });
  expect(shown).toHaveLength(1);
  focused.mockReturnValue(false);
  events.handler({ payload });
  expect(shown).toHaveLength(2);
  await waitFor(() => expect(fetch).toHaveBeenLastCalledWith("/api/v1/notifications/delivered", expect.objectContaining({
    body: JSON.stringify({ account_id: "a", message_keys: ["key:m"] }),
  })));
  const receipts = fetch.mock.calls.length;
  setWebNotificationsEnabled(false);
  events.handler({ payload });
  expect(shown).toHaveLength(2);
  expect(fetch).toHaveBeenCalledTimes(receipts);
  setWebNotificationsEnabled(true);
  const opened = vi.fn();
  window.addEventListener(WEB_NOTIFICATION_OPEN_EVENT, opened, { once: true });
  shown[1].onclick!();
  expect(focus).toHaveBeenCalledOnce();
  expect(opened.mock.calls[0][0].detail).toEqual({ account_id: "a", message_id: "m" });
  expect(shown[1].close).toHaveBeenCalledOnce();
  focused.mockReturnValue(true);
  events.handler({ payload: { kind: "snoozed", title: "到期提醒", body: "主题" } });
  expect(shown).toHaveLength(3);
});
