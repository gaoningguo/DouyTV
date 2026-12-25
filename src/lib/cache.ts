import { getDb, isSqlAvailable } from "./db";

// Namespace limits apply to both SQLite and the browser preview fallback.
const limits = {
  danmaku: [120, 96], vod: [240, 48], category: [64, 12], guess: [32, 8],
  douban: [128, 20], qidian: [48, 8], qidianFeed: [24, 8], qqbook: [48, 16],
  fanqie: [4, 8], manga: [48, 24], script: [500, 32], epg: [1, 24], voices: [1, 2],
} as const;
export type Namespace = keyof typeof limits;
type Row = { value: string; expires_at: number };
const preview = new Map<Namespace, Map<string, Row & { bytes: number }>>();
const utf8 = new TextEncoder();

// Serialize mutations, including cleanup, so a clear cannot race a queued insert.
let writes: Promise<void> = Promise.resolve();
function mutate<T>(fn: () => Promise<T>): Promise<T> {
  const result = writes.then(fn);
  writes = result.then(() => {}, () => {});
  return result;
}

export async function readCache<T>(ns: Namespace, key: string): Promise<T | undefined> {
  try {
    await writes;
    const row = isSqlAvailable()
      ? (await (await getDb()).select<Row[]>(
          "SELECT value, expires_at FROM app_cache WHERE namespace = $1 AND cache_key = $2 AND expires_at > $3",
          [ns, key, Date.now()],
        ))[0]
      : preview.get(ns)?.get(key);
    if (row && row.expires_at > Date.now()) return JSON.parse(row.value) as T;
  } catch (error) {
    console.warn("[cache] read failed", ns, error);
  }
  return undefined;
}

async function prune(ns: Namespace) {
  const [count, mib] = limits[ns];
  const budget = mib * 1024 * 1024;
  const now = Date.now();
  if (!isSqlAvailable()) {
    const items = preview.get(ns);
    if (!items) return;
    let bytes = 0, kept = 0;
    for (const [key, row] of [...items].reverse()) {
      if (row.expires_at <= now || ++kept > count || (bytes += row.bytes) > budget) items.delete(key);
    }
    return;
  }
  const db = await getDb();
  await db.execute("DELETE FROM app_cache WHERE expires_at <= $1", [now]);
  await db.execute(
    `DELETE FROM app_cache WHERE rowid IN (
      SELECT id FROM (
        SELECT rowid AS id, row_number() OVER recent AS pos,
               sum(byte_size) OVER recent AS used
        FROM app_cache WHERE namespace = $1
        WINDOW recent AS (ORDER BY updated_at DESC, rowid DESC)
      ) WHERE pos > $2 OR used > $3
    )`, [ns, count, budget],
  );
}

export async function writeCache(ns: Namespace, key: string, value: unknown, ttlMs: number, legacy = false) {
  try {
    const raw = JSON.stringify(value);
    if (raw === undefined || !Number.isFinite(ttlMs) || ttlMs <= 0) return;
    const bytes = utf8.encode(raw).length + utf8.encode(key).length;
    if (bytes > limits[ns][1] * 1024 * 1024) return;
    const expires = Math.min(Number.MAX_SAFE_INTEGER, Date.now() + Math.floor(ttlMs));
    await mutate(async () => {
      if (isSqlAvailable()) {
        const db = await getDb();
        // REPLACE assigns a fresh rowid, breaking ties within one millisecond.
        await db.execute(
          (legacy ? "INSERT OR IGNORE" : "INSERT OR REPLACE") +
          " INTO app_cache(namespace,cache_key,value,expires_at,updated_at,byte_size) VALUES ($1,$2,$3,$4,$5,$6)",
          [ns, key, raw, expires, legacy ? 0 : Date.now(), bytes],
        );
      } else {
        const items = preview.get(ns) ?? new Map();
        preview.set(ns, items);
        items.delete(key);
        items.set(key, { value: raw, expires_at: expires, bytes });
      }
      await prune(ns);
    });
  } catch (error) {
    if (legacy) throw error;
    console.warn("[cache] write failed", ns, error);
  }
}

export function clearCache(ns?: Namespace, filter: { key?: string; expired?: boolean; title?: string } = {}) {
  return mutate(async () => {
    const now = Date.now();
    if (isSqlAvailable()) {
      const args: (string | number)[] = [];
      const conditions: string[] = [];
      if (ns) conditions.push("namespace = $" + args.push(ns));
      if (filter.key !== undefined) conditions.push("cache_key = $" + args.push(filter.key));
      if (filter.expired) conditions.push("expires_at <= $" + args.push(now));
      if (filter.title !== undefined) conditions.push("CASE WHEN json_valid(cache_key) THEN json_extract(cache_key, '$[0]') END = $" + args.push(filter.title));
      const where = conditions.length ? " WHERE " + conditions.join(" AND ") : "";
      return (await (await getDb()).execute("DELETE FROM app_cache" + where, args)).rowsAffected;
    }
    let removed = 0;
    for (const [name, items] of preview) {
      if (ns && ns !== name) continue;
      for (const [key, row] of items) {
        if (filter.key !== undefined && key !== filter.key) continue;
        if (filter.expired && row.expires_at > now) continue;
        if (filter.title !== undefined && JSON.parse(key)[0] !== filter.title) continue;
        items.delete(key);
        removed++;
      }
    }
    return removed;
  });
}

export async function danmakuStats() {
  await writes;
  const stats = { entries: 0, approxBytes: 0, totalComments: 0 };
  if (isSqlAvailable()) {
    const db = await getDb();
    const rows = await db.select<(typeof stats)[]>(
      `SELECT count(*) AS entries, coalesce(sum(byte_size),0) AS approxBytes,
        coalesce(sum(CASE WHEN json_valid(value) THEN json_array_length(value, '$.comments') END),0) AS totalComments
       FROM app_cache WHERE namespace = 'danmaku' AND expires_at > $1`, [Date.now()],
    );
    return rows[0] ?? stats;
  }
  for (const row of preview.get("danmaku")?.values() ?? []) {
    if (row.expires_at <= Date.now()) continue;
    stats.entries++;
    stats.approxBytes += row.bytes;
    stats.totalComments += JSON.parse(row.value).comments.length;
  }
  return stats;
}
