import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider, useQuery } from "@tanstack/react-query";
import { afterEach, expect, it, vi } from "vitest";
import ThreadItem from "../../../src/components/ThreadItem";

const mocks = vi.hoisted(() => ({ update: vi.fn() }));
vi.mock("../../../src/lib/api", () => ({ updateThreadReadFlagsInFolders: mocks.update }));
vi.mock("react-i18next", () => ({
  initReactI18next: { type: "3rdParty", init: () => {} },
  useTranslation: () => ({
    i18n: { language: "en" },
    t: (key: string, fallback?: unknown) => typeof fallback === "string" ? fallback : key,
  }),
}));
afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

it("refreshes a warm Starred query after marking a scoped thread read", async () => {
  let serverRead = false;
  mocks.update.mockImplementation(async () => {
    serverRead = true;
    return { updated: 1, queued: 0, failed: 0 };
  });
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: 60_000, gcTime: 0 } },
  });
  function CachedStarredRow() {
    const { data } = useQuery({
      queryKey: ["starred-messages", "account"],
      queryFn: async () => serverRead,
    });
    return <output data-testid="starred-read-state">{data ? "read" : "unread"}</output>;
  }
  render(
    <QueryClientProvider client={client}>
      <ThreadItem
        thread={{
          thread_id: "thread",
          account_id: "account",
          subject: "Scoped thread",
          snippet: "Body",
          last_date: 1,
          message_count: 1,
          unread_count: 1,
          is_starred: true,
          participants: [],
          has_attachments: false,
        }}
        folderIds={["folder"]}
        isSelected={false}
        onClick={vi.fn()}
      />
      <CachedStarredRow />
    </QueryClientProvider>,
  );
  await waitFor(() => expect(client.getQueryData(["starred-messages", "account"])).toBe(false));
  fireEvent.contextMenu(screen.getByRole("option"), { clientX: 100, clientY: 100 });
  fireEvent.click(screen.getByRole("menuitem", { name: "Mark thread as read" }));
  await waitFor(() => expect(screen.getByTestId("starred-read-state").textContent).toBe("read"));
  expect(mocks.update).toHaveBeenCalledWith("thread", ["folder"], true);
});
