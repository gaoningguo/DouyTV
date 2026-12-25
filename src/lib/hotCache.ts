import { invoke } from "@tauri-apps/api/core";
import { isSqlAvailable } from "./db";

// Only serializable, disposable data. Browser preview has no Rust process.
const preview = new Map<string, { value: string; expires: number }>();
const pending = new Map<string, Promise<void>>();

export async function readHot<T>(key: string): Promise<T | undefined> {
  try {
    await pending.get(key);
    const item = preview.get(key);
    const raw = isSqlAvailable() ? await invoke<string | null>("hot_cache_get", { key })
      : item && item.expires > Date.now() ? item.value : undefined;
    if (raw) return JSON.parse(raw) as T;
  } catch (error) {
    console.warn("[hot-cache] read failed", error);
  }
  return undefined;
}

export function writeHot(key: string, data: unknown, ttlMs: number) {
  const task = (pending.get(key) ?? Promise.resolve()).then(async () => {
    const value = JSON.stringify(data);
    if (value === undefined) return;
    if (isSqlAvailable()) {
      await invoke("hot_cache_put", { key, value, ttlMs });
    } else {
      preview.delete(key);
      if (ttlMs > 0 && value.length < 4 * 1024 * 1024) {
        preview.set(key, { value, expires: Date.now() + ttlMs });
        while (preview.size > 64) preview.delete(preview.keys().next().value!);
      }
    }
  }).catch((error) => console.warn("[hot-cache] write failed", error));
  pending.set(key, task);
  void task.then(() => { if (pending.get(key) === task) pending.delete(key); });
  return task;
}

export async function clearHot() {
  await Promise.all(pending.values());
  preview.clear();
  if (isSqlAvailable()) await invoke("hot_cache_clear");
}
