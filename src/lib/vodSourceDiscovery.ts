import { readCache, writeCache } from "@/lib/cache";
import {
  callGetSources,
  callRecommend,
  callSearch,
} from "@/source-script/runtime";
import type {
  ScriptDescriptor,
  ScriptSearchResult,
  ScriptSourceItem,
} from "@/source-script/types";
import type { SearchResult } from "@/hooks/useSearch";

export interface SourceCategoryBundle {
  script: ScriptDescriptor;
  categories: ScriptSourceItem[];
}

export interface SourceVideoResult extends ScriptSearchResult {
  rows: SearchResult[];
}

const SOURCE_CACHE_TTL_MS = 60 * 60 * 1000;
interface StoredBundle {
  scriptKey: string;
  categories: ScriptSourceItem[];
}

function hashString(value: string): string {
  let hash = 0;
  for (let i = 0; i < value.length; i += 1) {
    hash = ((hash << 5) - hash + value.charCodeAt(i)) | 0;
  }
  return hash.toString(36);
}

function scriptSignature(script: ScriptDescriptor): string {
  const type = script.type ?? "script";
  const identity = [
    script.key,
    script.name,
    type,
    script.api ?? "",
    script.detail ?? "",
    script.ua ?? "",
    script.referer ?? "",
    script.updatedAt ?? "",
    script.installedAt ?? "",
    hashString(script.code ?? ""),
  ].join(":");
  return hashString(identity);
}

export function enabledScriptsSignature(scripts: ScriptDescriptor[]): string {
  return scripts
    .filter((script) => script.enabled)
    .map((script) => `${script.key}:${scriptSignature(script)}`)
    .join("|");
}

export function isDuanjuTypeName(typeName: string): boolean {
  const normalized = typeName.toLowerCase();
  return (
    normalized.includes("短剧") ||
    normalized.includes("短视频") ||
    normalized.includes("微短剧")
  );
}

// Pairing and index changes do not change the installed script version.
export function isTelegramIndex(script: ScriptDescriptor): boolean {
  return script.key === "telegram-account" || script.name === "Telegram 我的频道" ||
    Boolean(script.code?.includes("service_token") && script.code?.includes('"/channels"'));
}

export async function getSourceCategories(
  script: ScriptDescriptor
): Promise<ScriptSourceItem[]> {
  if (isTelegramIndex(script)) return callGetSources(script);
  const cacheKey = `sources:${script.key}:${scriptSignature(script)}`;
  const stored = await readCache<ScriptSourceItem[]>("vod", cacheKey);
  if (stored) return stored;

  const list = await callGetSources(script);
  const categories = list.length > 0 ? list : [{ id: "default", name: script.name }];
  void writeCache("vod", cacheKey, categories, SOURCE_CACHE_TTL_MS);
  return categories;
}

export async function getDuanjuSourceBundles(
  scripts: ScriptDescriptor[]
): Promise<SourceCategoryBundle[]> {
  const enabled = scripts.filter((script) => script.enabled);
  if (enabled.length === 0) return [];

  const cacheKey = `duanju:bundles:${enabledScriptsSignature(scripts)}`;
  const stored = await readCache<StoredBundle[]>("vod", cacheKey);
  if (stored) {
    const byKey = new Map(enabled.map((script) => [script.key, script]));
    const bundles = stored
      .map((item) => {
        const script = byKey.get(item.scriptKey);
        return script ? { script, categories: item.categories } : undefined;
      })
      .filter((item): item is SourceCategoryBundle => !!item);
    return bundles;
  }

  const checked = await Promise.allSettled(
    enabled.map(async (script) => {
      const categories = await getSourceCategories(script);
      const duanju = categories.filter((item) => isDuanjuTypeName(item.name));
      return duanju.length > 0 ? { script, categories: duanju } : undefined;
    })
  );

  const bundles = checked
    .map((item) => (item.status === "fulfilled" ? item.value : undefined))
    .filter((item): item is SourceCategoryBundle => !!item);
  void writeCache("vod", cacheKey,
    bundles.map((bundle) => ({
      scriptKey: bundle.script.key,
      categories: bundle.categories,
    })), SOURCE_CACHE_TTL_MS
  );
  return bundles;
}

function toRows(
  script: ScriptDescriptor,
  result: ScriptSearchResult
): SearchResult[] {
  return result.list.map((vod) => ({
    scriptKey: script.key,
    scriptName: script.name,
    vod,
  }));
}

export async function loadSourceCategoryVideos(
  script: ScriptDescriptor,
  categoryId: string,
  page: number
): Promise<SourceVideoResult> {
  const cacheKey = `videos:${script.key}:${scriptSignature(script)}:${categoryId || "default"}:${page}`;
  const stored = isTelegramIndex(script) ? null : await readCache<SourceVideoResult>("vod", cacheKey);
  if (stored) return stored;

  const result = await callRecommend(script, {
    page,
    sourceId: categoryId || undefined,
  });
  const value = {
    ...result,
    rows: toRows(script, result),
  };
  if (!isTelegramIndex(script)) void writeCache("vod", cacheKey, value, SOURCE_CACHE_TTL_MS);
  return value;
}

export async function searchSourceVideos(
  script: ScriptDescriptor,
  keyword: string,
  page: number,
  sourceId?: string
): Promise<SourceVideoResult> {
  const cacheKey = `search:${script.key}:${scriptSignature(script)}:${sourceId ?? ""}:${keyword.trim()}:${page}`;
  const stored = isTelegramIndex(script) ? null : await readCache<SourceVideoResult>("vod", cacheKey);
  if (stored) return stored;

  const result = await callSearch(script, {
    keyword: keyword.trim(),
    sourceId,
    page,
  });
  const value = {
    ...result,
    rows: toRows(script, result),
  };
  if (!isTelegramIndex(script)) void writeCache("vod", cacheKey, value, SOURCE_CACHE_TTL_MS);
  return value;
}

export async function fetchDuanjuRecommendations(
  scripts: ScriptDescriptor[],
  limit = 20
): Promise<SearchResult[]> {
  const cacheKey = `duanju:recommend:${enabledScriptsSignature(scripts)}:${limit}`;
  const stored = await readCache<SearchResult[]>("vod", cacheKey);
  if (stored) return stored.slice(0, limit);

  const bundles = await getDuanjuSourceBundles(scripts);
  for (const bundle of bundles) {
    for (const category of bundle.categories) {
      try {
        const result = await loadSourceCategoryVideos(bundle.script, category.id, 1);
        const rows = result.rows.filter((row) => row.vod.id && row.vod.title);
        if (rows.length > 0) {
          const value = rows.slice(0, limit);
          void writeCache("vod", cacheKey, value, SOURCE_CACHE_TTL_MS);
          return value;
        }
      } catch (e) {
        console.warn(`[duanju] ${bundle.script.key}:${category.id} failed`, e);
      }
    }
  }
  return [];
}
