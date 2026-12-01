import type { Plugin } from "vite";

const initializers: Record<string, string> = {
  "/src/components/SidebarGrouped.tsx": "    if (preferred) setActiveFolderId(preferred.id);",
  "/src/components/SidebarClassic.tsx": "      setActiveFolderId((inbox ?? displayedFolders[0]).id);",
};

/** Folder initialization keeps the message just opened by notification navigation. */
export function notificationOpenSelectionPatch(): Plugin {
  return {
    name: "pebble-web-notification-open-selection",
    enforce: "pre",
    transform(source, id) {
      const file = id.split("?", 1)[0].replaceAll("\\", "/");
      const entry = Object.entries(initializers).find(([suffix]) => file.endsWith(suffix));
      if (!entry) return null;
      const [, statement] = entry;
      if (source.split(statement).length !== 2) {
        throw new Error("Pebble automatic folder selection changed; review the Web compatibility patch");
      }
      const indent = statement.match(/^ */)![0];
      const code = source.replace(statement, [
        `${indent}const notificationMessage = useMailStore.getState().selectedMessageId;`,
        statement,
        `${indent}if (notificationMessage) useMailStore.getState().setSelectedMessage(notificationMessage);`,
      ].join("\n"));
      return { code, map: null };
    },
  };
}
