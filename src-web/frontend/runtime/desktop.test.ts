import { describe, expect, it } from "vitest";
import { invokeDesktopOnlyCommand } from "./desktop";

describe("browser close preferences", () => {
  it("accepts native close guard initialization without changing browser behavior", () => {
    expect(invokeDesktopOnlyCommand("set_keep_running_in_background", { enabled: true })).toBeUndefined();
  });

  it("rejects user changes to desktop-only settings", () => {
    expect(() => invokeDesktopOnlyCommand("set_web_keep_running_in_background", { enabled: false }))
      .toThrow("only available in the desktop app");
    expect(() => invokeDesktopOnlyCommand("set_start_hidden_to_tray", { enabled: true }))
      .toThrow("only available in the desktop app");
  });
});
