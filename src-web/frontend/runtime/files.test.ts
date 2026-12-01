import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { chooseArchiveFilesWeb, exportArchiveWeb, saveAllAttachmentsWeb } from "./files";
import { setWebToken } from "./session";

const report = { processed: 2, imported: 1, duplicates: 0, failed: 1, cancelled: false, errors: ["One mail failed"] };
const json = (value: unknown) => new Response(JSON.stringify(value), { headers: { "Content-Type": "application/json" } });

beforeEach(() => {
  vi.useFakeTimers();
  setWebToken("browser-session");
  vi.stubGlobal("fetch", vi.fn());
  vi.stubGlobal("URL", { createObjectURL: vi.fn(() => "blob:prepared-download"), revokeObjectURL: vi.fn() });
  vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(() => {});
});
afterEach(() => {
  vi.runAllTimers();
  vi.useRealTimers();
  document.body.replaceChildren();
  localStorage.clear();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

describe("browser file workflows", () => {
  it("downloads a Save All package and preserves per-attachment failures", async () => {
    const results = [
      { attachment_id: "one", filename: "report.txt", saved_path: "report.txt", error: null },
      { attachment_id: "two", filename: "missing.txt", saved_path: null, error: "File missing" },
    ];
    vi.mocked(fetch).mockResolvedValueOnce(json({ results, download: { id: "ticket", filename: "attachments.zip" } }))
      .mockResolvedValueOnce(new Response("zip bytes"));
    expect(await saveAllAttachmentsWeb({ messageId: "message" })).toEqual(results);
    expect(JSON.parse(vi.mocked(fetch).mock.calls[0][1]?.body as string)).toEqual({ message_id: "message" });
    expect(vi.mocked(fetch).mock.calls[1]).toEqual(["/api/v1/files/ticket", { headers: { Authorization: "Bearer browser-session" } }]);
    expect(HTMLAnchorElement.prototype.click).toHaveBeenCalledOnce();
    expect(document.querySelector("a")).toBeNull();
  });

  it("surfaces a failed authenticated download and expires its Web session", async () => {
    vi.mocked(fetch).mockResolvedValueOnce(json({ report, download: { id: "expired", filename: "mail.mbox" } }))
      .mockResolvedValueOnce(new Response(JSON.stringify({ error: { message: "Session expired" } }), { status: 401 }));
    await expect(exportArchiveWeb({ request: {} })).rejects.toThrow("Session expired");
    expect(localStorage.getItem("pebble_token")).toBeNull();
    expect(HTMLAnchorElement.prototype.click).not.toHaveBeenCalled();
  });

  it("uploads selected EML and mbox bytes with browser authentication", async () => {
    const selection = { id: "selection", files: [{ name: "mail.eml", bytes: 7 }] };
    vi.spyOn(HTMLInputElement.prototype, "click").mockImplementation(function (this: HTMLInputElement) {
      Object.defineProperty(this, "files", { value: [new File(["message"], "mail.eml")] });
      this.dispatchEvent(new Event("change"));
    });
    vi.mocked(fetch).mockResolvedValueOnce(json(selection));
    expect(await chooseArchiveFilesWeb()).toEqual(selection);
    const [url, init] = vi.mocked(fetch).mock.calls[0];
    expect(url).toBe("/api/v1/mail-archive/upload");
    expect(init?.headers).toEqual({ Authorization: "Bearer browser-session" });
    expect((init?.body as FormData).getAll("files")).toHaveLength(1);
    expect(document.querySelector("input")).toBeNull();
  });
});
