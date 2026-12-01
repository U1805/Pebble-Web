import { act, cleanup, render, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { afterEach, expect, it, vi } from "vitest";
import SidebarClassic from "../../../src/components/SidebarClassic";
import SidebarGrouped from "../../../src/components/SidebarGrouped";
import { useNotificationOpenNavigation } from "../../../src/app/useNotificationOpenNavigation";
import { useMailStore } from "../../../src/stores/mail.store";
import { useUIStore } from "../../../src/stores/ui.store";

const fixture = vi.hoisted(() => ({
  open: (_event: { payload: { account_id: string; message_id: string } }) => {},
  emptyFolders: false,
  accounts: ["a", "b"].map(id => ({ id, email: `${id}@example.test`, display_name: id, account_label: null, provider_display_name: null, color: "#0ea5e9", provider: "pop3", created_at: 1, updated_at: 1 })),
  folders: ["a", "b"].map(id => ({ id: `inbox-${id}`, account_id: id, remote_id: "INBOX", name: "Inbox", folder_type: "folder", role: "inbox", parent_id: null, color: null, is_system: true, sort_order: 0 })),
}));
vi.mock("@tauri-apps/api/event", () => ({ listen: async (_event: string, handler: typeof fixture.open) => { fixture.open = handler; return () => {}; } }));
vi.mock("../../../src/hooks/useAccountBadges", () => ({ useResolvedAccounts: () => fixture.accounts }));
vi.mock("../../../src/hooks/queries", () => ({ useFoldersForAccountsQuery: (ids: string[]) => ({ data: fixture.emptyFolders ? [] : fixture.folders.filter(f => ids.includes(f.account_id)), isFetched: true }) }));
vi.mock("../../../src/hooks/queries/useFolderUnreadCounts", () => ({ useFolderUnreadCountsForAccounts: () => ({ data: {} }) }));
vi.mock("../../../src/hooks/useSidebarFolderManagement", () => ({ useSidebarFolderManagement: () => ({ handleContextMenu: () => {}, overlay: null, openManager: () => {} }) }));

afterEach(() => {
  cleanup();
  fixture.emptyFolders = false;
});

it.each(["classic", "grouped"] as const)("keeps notification selection when the %s sidebar initializes its folder", async (style) => {
  useMailStore.setState({ activeAccountId: "a", activeFolderId: "inbox-a", selectedMessageId: null, selectedThreadId: null, batchMode: false });
  useUIStore.setState({ activeView: "settings" });
  function Page() {
    useNotificationOpenNavigation();
    return style === "classic" ? <SidebarClassic collapsed={false} /> : <SidebarGrouped collapsed={false} />;
  }
  const client = new QueryClient({ defaultOptions: { queries: { retry: false, gcTime: 0 } } });
  render(<QueryClientProvider client={client}><Page /></QueryClientProvider>);
  await act(async () => fixture.open({ payload: { account_id: "b", message_id: "notification-message" } }));
  await waitFor(() => expect(useMailStore.getState().activeFolderId).toBeTruthy());
  expect(useMailStore.getState().activeAccountId).toBe("b");
  expect(useMailStore.getState().selectedMessageId).toBe("notification-message");
  expect(useUIStore.getState().activeView).toBe("inbox");
  act(() => useMailStore.getState().setActiveFolderId("inbox-a"));
  expect(useMailStore.getState().selectedMessageId).toBeNull();
});

it("settles empty accounts on the combined mailbox without cycling between accounts", async () => {
  fixture.emptyFolders = true;
  useMailStore.setState({ activeAccountId: "a", activeFolderId: null, selectedMessageId: null, selectedThreadId: null, batchMode: false });
  useUIStore.setState({ activeView: "inbox" });
  const client = new QueryClient({ defaultOptions: { queries: { retry: false, gcTime: 0 } } });
  render(<QueryClientProvider client={client}><SidebarClassic collapsed={false} /></QueryClientProvider>);
  await waitFor(() => expect(useMailStore.getState().activeAccountId).toBeNull());
  expect(useMailStore.getState().activeFolderId).toBeNull();
});
