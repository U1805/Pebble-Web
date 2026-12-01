import { afterEach, expect, it, vi } from "vitest";
import i18n from "i18next";
import { waitForStartup, type StartupStage } from "@/lib/startupGate";
import { invokeWeb } from "./invoke";

afterEach(() => { localStorage.clear(); vi.restoreAllMocks(); });

it("polls shared startup stages before login without sending bearer credentials", async () => {
  await i18n.init({ lng: "en", resources: {} });
  localStorage.setItem("pebble_token", "existing-session");
  const stages: StartupStage[] = [{ stage: "starting" }, { stage: "migrating", done: 1, total: 2 }, { stage: "ready" }];
  const fetch = vi.spyOn(globalThis, "fetch").mockImplementation(async () => new Response(JSON.stringify(stages.shift()), { status: 200 }));
  const seen: StartupStage[] = [];
  await waitForStartup(stage => seen.push(stage), cmd => invokeWeb(cmd), 0);
  expect(seen).toEqual([{ stage: "starting" }, { stage: "migrating", done: 1, total: 2 }, { stage: "ready" }]);
  expect(fetch).toHaveBeenCalledTimes(3);
  for (const args of fetch.mock.calls) expect(args).toEqual(["/api/v1/startup", { cache: "no-store" }]);
  expect(localStorage.getItem("pebble_token")).toBe("existing-session");
});

it("keeps connection and service failures on the startup gate", async () => {
  await i18n.init({ lng: "en", resources: {} });
  const fetch = vi.spyOn(globalThis, "fetch").mockRejectedValueOnce(new Error("private endpoint detail"));
  await expect(waitForStartup(() => {}, cmd => invokeWeb(cmd), 0)).rejects.toThrow("Could not reach the service");
  fetch.mockResolvedValueOnce(new Response(JSON.stringify({ stage: "failed", message: "Service startup failed." }), { status: 200 }));
  await expect(waitForStartup(() => {}, cmd => invokeWeb(cmd), 0)).rejects.toThrow("Check the service logs");
});
