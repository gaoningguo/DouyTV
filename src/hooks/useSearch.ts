import { appStorage } from "@/lib/appStorage";
import { readHot, writeHot } from "@/lib/hotCache";
import { enabledScriptsSignature } from "@/lib/vodSourceDiscovery";
import { useCallback, useRef, useState } from "react";
import { useScriptStore } from "@/stores/scripts";
import { callSearch } from "@/source-script/runtime";
import type { ScriptVodItem } from "@/source-script/types";

export interface SearchResult {
  scriptKey: string;
  scriptName: string;
  vod: ScriptVodItem;
}

const HISTORY_KEY = "douytv:search-history";
const HISTORY_LIMIT = 12;
const CACHE_PREFIX = "douytv:search-cache:";

function loadHistory(): string[] {
  try {
    const raw = appStorage.getItem(HISTORY_KEY);
    if (!raw) return [];
    const parsed = JSON.parse(raw);
    return Array.isArray(parsed) ? parsed.slice(0, HISTORY_LIMIT) : [];
  } catch {
    return [];
  }
}

function saveHistory(history: string[]) {
  try {
    appStorage.setItem(HISTORY_KEY, JSON.stringify(history.slice(0, HISTORY_LIMIT)));
  } catch {}
}

export function useSearch() {
  const generation = useRef(0);
  const [results, setResults] = useState<SearchResult[]>([]);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | undefined>(undefined);
  const [page, setPage] = useState(1);
  const [keyword, setKeyword] = useState("");
  const [history, setHistory] = useState<string[]>(() => loadHistory());
  const [totalScripts, setTotalScripts] = useState(0);
  const [completedScripts, setCompletedScripts] = useState(0);
  const [fromCache, setFromCache] = useState(false);

  /**
   * 搜索 —— 流式追加：每个 script 返回就立即 setResults，让用户秒看到结果。
   * 之前用 Promise.all 等齐，慢源会拖整体几秒。
   *
   * @param force 强制忽略热缓存
   */
  const search = useCallback(
    async (kw: string, p: number = 1, opts?: { force?: boolean }) => {
      const id = ++generation.current;
      setKeyword(kw);
      setPage(p);
      setError(undefined);
      if (!kw.trim()) {
        setResults([]);
        setTotalScripts(0);
        setCompletedScripts(0);
        setFromCache(false);
        setLoading(false);
        return;
      }

      setFromCache(false);
      if (p === 1) {
        setHistory((prev) => {
          const next = [kw, ...prev.filter((x) => x !== kw)].slice(0, HISTORY_LIMIT);
          saveHistory(next);
          return next;
        });
      }
      const enabled = useScriptStore.getState().scripts.filter((s) => s.enabled);
      setTotalScripts(enabled.length);
      setCompletedScripts(0);
      if (enabled.length === 0) {
        setLoading(false);
        setResults([]);
        return;
      }
      setLoading(true);
      const cacheKey = CACHE_PREFIX + JSON.stringify([enabledScriptsSignature(enabled), kw]);
      if (p === 1 && !opts?.force) {
        const cached = await readHot<SearchResult[]>(cacheKey);
        if (generation.current !== id) return;
        if (cached?.length) {
          setResults(cached);
          setFromCache(true);
          setCompletedScripts(enabled.length);
          setLoading(false);
          return;
        }
      }
      const accumulated: SearchResult[] = [];
      if (p === 1) setResults([]);
      await Promise.all(
        enabled.map(async (script) => {
          try {
            const r = await callSearch(script, { keyword: kw, page: p });
            if (id !== generation.current) return;
            const newRows = r.list.map((vod) => ({
              scriptKey: script.key,
              scriptName: script.name,
              vod,
            }));
            accumulated.push(...newRows);
            // 立即追加，让用户秒看到这批；其它源继续跑
            setResults((prev) => [...prev, ...newRows]);
          } catch (e) {
            console.warn(`[useSearch] ${script.key} failed`, e);
          } finally {
            if (id === generation.current) setCompletedScripts((c) => c + 1);
          }
        })
      );
      if (id !== generation.current) return;
      setLoading(false);
      if (p === 1) void writeHot(cacheKey, accumulated, 15 * 60 * 1000);
    },
    []
  );

  const removeHistory = useCallback((kw: string) => {
    setHistory((prev) => {
      const next = prev.filter((x) => x !== kw);
      saveHistory(next);
      return next;
    });
  }, []);

  const clearHistory = useCallback(() => {
    setHistory([]);
    saveHistory([]);
  }, []);

  return {
    results,
    loading,
    error,
    page,
    keyword,
    search,
    history,
    removeHistory,
    clearHistory,
    totalScripts,
    completedScripts,
    fromCache,
  };
}
