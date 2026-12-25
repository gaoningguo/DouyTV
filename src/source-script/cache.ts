import { clearCache, readCache, writeCache } from "@/lib/cache";
import type { ScriptCache } from "./types";

export function createCache(scriptKey: string): ScriptCache {
  const scoped = (key: string) => JSON.stringify([scriptKey, key]);
  return {
    get<T = unknown>(key: string) {
      return readCache<T>("script", scoped(key));
    },
    set(key: string, value: unknown, ttlSec?: number) {
      return writeCache("script", scoped(key), value, ttlSec && ttlSec > 0 ? ttlSec * 1000 : Number.MAX_SAFE_INTEGER);
    },
    async del(key: string) {
      await clearCache("script", { key: scoped(key) });
    },
  };
}
