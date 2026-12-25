import { clearCache, danmakuStats, readCache, writeCache } from "../cache";
import type { DanmakuComment } from "./types";

export const DANMAKU_TTL = 7 * 24 * 60 * 60 * 1000;
interface CacheEntry {
  comments: DanmakuComment[];
  animeId?: number;
  episodeId?: number;
  animeTitle?: string;
  episodeTitle?: string;
}

export async function getDanmakuFromCache(title: string, episodeIndex: number) {
  const row = await readCache<CacheEntry>("danmaku", JSON.stringify([title, episodeIndex]));
  return Array.isArray(row?.comments) ? { comments: row.comments } : null;
}

export async function saveDanmakuToCache(
  title: string, episodeIndex: number, comments: DanmakuComment[],
  meta: Omit<CacheEntry, "comments"> = {},
): Promise<void> {
  if (!title || episodeIndex < 0 || !comments.length) return;
  await writeCache("danmaku", JSON.stringify([title, episodeIndex]), { ...meta, comments }, DANMAKU_TTL);
}

export const clearAllDanmakuCache = () => clearCache("danmaku");
export const clearExpiredDanmakuCache = () => clearCache("danmaku", { expired: true });
export const clearDanmakuCacheByTitle = (title: string) => clearCache("danmaku", { title });
export const getDanmakuCacheStats = danmakuStats;
export type DanmakuCacheStats = Awaited<ReturnType<typeof danmakuStats>>;
