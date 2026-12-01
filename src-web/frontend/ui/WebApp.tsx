import App, { dismissSplash, splashHoldMs } from "@/App";
import { useEffect } from "react";
import AuthGate from "./AuthGate";
import { useWebNotifications } from "./Notifications";
import { initializeWebDesktopPreferences } from "../runtime/desktop-preferences";
import "./web.css";

initializeWebDesktopPreferences();
document.documentElement.dataset.pebblePlatform = "web";

function AuthenticatedApp() {
  useWebNotifications();
  return <App />;
}

export default function WebApp() {
  // The login screen also hands off from the shared splash once it has painted.
  useEffect(() => {
    let timer: ReturnType<typeof setTimeout> | undefined;
    let frame = requestAnimationFrame(() => {
      frame = requestAnimationFrame(() => {
        const start = (window as Window & { __splashStart?: number }).__splashStart;
        timer = setTimeout(() => dismissSplash(), splashHoldMs(Date.now(), start));
      });
    });
    return () => {
      cancelAnimationFrame(frame);
      if (timer) clearTimeout(timer);
    };
  }, []);

  return (
    <AuthGate>
      <AuthenticatedApp />
    </AuthGate>
  );
}
