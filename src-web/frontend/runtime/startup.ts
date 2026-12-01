import type { StartupStage } from "@/lib/startupGate";
import i18n from "i18next";
import { API_BASE } from "./http";

/** Boot status is available before login; failures stay on the shared splash. */
export async function getWebStartupStatus(): Promise<StartupStage> {
  try {
    const response = await fetch(`${API_BASE}/startup`, { cache: "no-store" });
    if (!response.ok) throw new Error(`HTTP ${response.status}`);
    const stage = await response.json() as StartupStage;
    return stage.stage === "failed"
      ? { ...stage, message: i18n.t("web.startupFailed", "Service startup failed. Check the service logs and restart.") }
      : stage;
  } catch {
    // waitForStartup treats thrown command errors as an older, ready backend.
    // A failed Web request instead resolves to an explicit failed stage.
    return { stage: "failed", message: i18n.t("web.startupUnavailable", "Could not reach the service. Check that it is running, then reload this page.") };
  }
}
