import { writeCache, type Namespace } from "./cache";
import { DANMAKU_TTL } from "./danmaku/cache";

// Match only historical cache keys, never preferences such as danmaku-token.
const prefixes: [string, Namespace, string?][] = [
  ["qidian-cache:", "qidian"], ["qidian-feed-cache:", "qidianFeed"],
  ["qqbook-cache-v2:", "qqbook"], ["douban-cache:", "douban"],
  ["manga-rank-cache:", "manga", "rank:"], ["vod-source-discovery:", "vod"],
  ["vod-home-category:", "category"], ["guess-you-like:", "guess"],
  ["script-cache:", "script"], ["danmaku:", "danmaku"],
];
const exact = new Map<string, [Namespace, string]>([
  ["epg-cache", ["epg", ""]], ["book-tts-voices", ["voices", "list"]],
  ["manga-labels-cache", ["manga", "labels"]], ["manga-catalog-cache", ["manga", "catalog"]],
  ["manga-discover-cache:home", ["manga", "home"]], ["fanqie-discover-cache:home", ["fanqie", "home"]],
  ["danmaku-index", ["danmaku", ""]],
]);

export function cacheRoute(key: string): [Namespace, string] | undefined {
  if (!key.startsWith("douytv:")) return;
  const name = key.slice(7);
  for (const [prefix, ns, replacement = ""] of prefixes) {
    if (name.startsWith(prefix)) return [ns, replacement + name.slice(prefix.length)];
  }
  return exact.get(name);
}

function parse(raw: string) {
  try { return JSON.parse(raw); } catch { return null; }
}

export function legacyImporter(index: string, epgUrl: string) {
  const episodes = new Map<string, string>();
  const rows = parse(index);
  if (Array.isArray(rows)) {
    for (const row of rows) {
      if (typeof row?.title === "string" && Number.isInteger(row.episodeIndex)) {
        episodes.set(row.key, JSON.stringify([row.title, row.episodeIndex]));
      }
    }
  }
  return async (key: string, raw: string) => {
    const route = cacheRoute(key);
    const entry = parse(raw);
    if (!route || !entry || typeof entry !== "object") return;
    const [ns, suffix] = route;
    let id = suffix, value = entry.value, expires = entry.expiresAt;
    switch (ns) {
      case "danmaku":
        id = episodes.get(key) ?? "";
        if (!id || !Array.isArray(entry.comments)) return;
        value = entry;
        expires = Number(entry.savedAt) + DANMAKU_TTL;
        break;
      case "epg":
        if (!epgUrl || !entry.programmes) return;
        id = epgUrl;
        value = entry;
        expires = Number(entry.updatedAt) + 6 * 3600000;
        break;
      case "voices":
        if (!Array.isArray(entry)) return;
        value = entry;
        expires = Date.now() + 86400000;
        break;
      case "script": {
        const sep = suffix.indexOf(":");
        if (sep < 0) return;
        id = JSON.stringify([suffix.slice(0, sep), suffix.slice(sep + 1)]);
        expires ??= Number.MAX_SAFE_INTEGER;
        break;
      }
      case "category": case "guess":
        if (!Array.isArray(entry.items)) return;
        value = entry.items;
        break;
    }
    if (Number.isFinite(expires)) await writeCache(ns, id, value, expires - Date.now(), true);
  };
}
