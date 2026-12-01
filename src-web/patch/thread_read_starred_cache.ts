import type { Plugin } from "vite";

const INVALIDATE_MESSAGES = '    queryClient.invalidateQueries({ queryKey: ["messages"] });';
const INVALIDATE_STARRED = '    queryClient.invalidateQueries({ queryKey: ["starred-messages"] });';

/** Refresh the Starred view after a scoped thread read action. */
export function threadReadStarredCachePatch(): Plugin {
  return {
    name: "pebble-web-thread-read-starred-cache",
    enforce: "pre",
    transform(source, id) {
      const file = id.split("?", 1)[0].replaceAll("\\", "/");
      if (!file.endsWith("/src/components/ThreadItem.tsx")) return null;
      if (source.split(INVALIDATE_MESSAGES).length !== 2 || source.includes(`\n${INVALIDATE_STARRED}\n`)) {
        throw new Error("Pebble thread read invalidation changed; review the Web compatibility patch");
      }
      return { code: source.replace(INVALIDATE_MESSAGES, `${INVALIDATE_MESSAGES}\n${INVALIDATE_STARRED}`), map: null };
    },
  };
}
