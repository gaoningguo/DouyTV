import { getDb, isSqlAvailable } from "./db";
import { cacheRoute, legacyImporter } from "./legacyCache";
import { clearCache } from "./cache";

const values = new Map<string, string>();
const dirty = new Set<string>();
let pending: Promise<void> | undefined;

export function isAppSetting(key: string) {
  return key.startsWith("douytv:") && !cacheRoute(key);
}

// Coalesce successive updates to the same setting. A failed batch stays dirty
// until the next write or explicit flush. No WebView fallback in Tauri.
async function drain() {
  const db = await getDb();
  while (dirty.size) {
    const keys = [...dirty];
    const rows = keys.filter(k => values.has(k)).map(k => [k, values.get(k)]);
    const deleted = keys.filter(k => !values.has(k));
    dirty.clear();
    try {
      if (rows.length) await db.execute(
        "INSERT OR REPLACE INTO app_storage(key,value) SELECT json_extract(value, '$[0]'), json_extract(value, '$[1]') FROM json_each($1)",
        [JSON.stringify(rows)],
      );
      if (deleted.length) await db.execute(
        "DELETE FROM app_storage WHERE key IN (SELECT value FROM json_each($1))", [JSON.stringify(deleted)],
      );
    } catch (error) {
      keys.forEach(k => dirty.add(k));
      throw error;
    }
  }
}

export async function flushAppStorage() {
  while (dirty.size || pending) {
    pending ??= drain().finally(() => { pending = undefined; });
    await pending;
  }
}

function changed(key: string) {
  dirty.add(key);
  if (!pending) void flushAppStorage().catch(error => console.error("[storage] SQLite write failed", error));
}

/** Synchronous settings facade. Large, disposable values belong in cache.ts. */
export const appStorage = {
  keys(): string[] {
    return isSqlAvailable() ? [...values.keys()] : Object.keys(window.localStorage).filter(isAppSetting);
  },
  getItem(key: string) {
    return isSqlAvailable() ? values.get(key) ?? null : window.localStorage.getItem(key);
  },
  setItem(key: string, value: string) {
    if (!isAppSetting(key)) throw new Error("Invalid application setting key");
    if (!isSqlAvailable()) return window.localStorage.setItem(key, value);
    values.set(key, String(value));
    changed(key);
  },
  removeItem(key: string) {
    if (!isAppSetting(key)) return;
    if (!isSqlAvailable()) return window.localStorage.removeItem(key);
    values.delete(key);
    changed(key);
  },
};

export async function initializeAppStorage() {
  if (!isSqlAvailable()) return;
  const db = await getDb();
  const native = window.localStorage;
  const nativeKeys = Object.keys(native).filter(k => k.startsWith("douytv:"));
  for (const key of nativeKeys.filter(isAppSetting)) {
    const value = native.getItem(key);
    if (value === null) continue;
    await db.execute("INSERT OR IGNORE INTO app_storage(key,value) VALUES ($1,$2)", [key, value]);
    if (native.getItem(key) === value) native.removeItem(key);
  }

  // v8 may contain large cache envelopes. Read those one at a time before
  // hydrating the settings map, keeping the title index until the very end.
  await clearCache(undefined, { expired: true });
  const keys = await db.select<{ key: string }[]>("SELECT key FROM app_storage WHERE key GLOB 'douytv:*'");
  const old = new Set(keys.map(row => row.key).filter(k => cacheRoute(k)));
  const lookup = async (key: string) => (await db.select<{ value: string }[]>(
    "SELECT value FROM app_storage WHERE key = $1", [key],
  ))[0]?.value;
  const index = "douytv:danmaku-index";
  const incoming = nativeKeys.filter(k => cacheRoute(k));
  if (old.size || incoming.length) {
    const migrate = legacyImporter(await lookup(index) ?? native.getItem(index) ?? "[]", await lookup("douytv:epg-url") ?? "");
    const all = new Set([...old, ...incoming]);
    if (all.delete(index)) all.add(index);
    for (const key of all) {
      const raw = native.getItem(key);
      const previous = old.has(key) ? await lookup(key) : undefined;
      if (key !== index) await migrate(key, previous ?? raw ?? "");
      if (previous !== undefined) await db.execute("DELETE FROM app_storage WHERE key = $1 AND value = $2", [key, previous]);
      if (raw !== null && native.getItem(key) === raw) native.removeItem(key);
    }
  }
  const rows = await db.select<{ key: string; value: string }[]>("SELECT key,value FROM app_storage WHERE key GLOB 'douytv:*'");
  values.clear();
  for (const row of rows) if (isAppSetting(row.key)) values.set(row.key, row.value);
}
