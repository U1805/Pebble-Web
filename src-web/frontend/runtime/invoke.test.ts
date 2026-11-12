import { afterEach, expect, it, vi } from "vitest";
import { invokeWeb } from "./invoke";

afterEach(() => {
  localStorage.clear();
  vi.restoreAllMocks();
});

it("initializes profile defaults before login without an authenticated HTTP request", async () => {
  localStorage.clear();
  const fetch = vi.spyOn(globalThis, "fetch").mockRejectedValue(new Error("Unexpected request"));
  expect(await invokeWeb("get_profile_storage_namespace")).toBe("web");
  expect(fetch).not.toHaveBeenCalled();
  expect(localStorage.getItem("pebble:profile:web:pebble-notifications-enabled")).toBe("false");
});
