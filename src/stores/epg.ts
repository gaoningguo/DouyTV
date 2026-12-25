import { appStorage } from "@/lib/appStorage";
import { clearCache, readCache, writeCache } from "@/lib/cache";
import { create } from "zustand";
import { scriptFetch } from "@/source-script/fetch";
import { parseXmlTv, type EpgProgramme } from "@/lib/epg";

const URL_KEY = "douytv:epg-url";
let generation = 0;
const CACHE_TTL_MS = 6 * 3600 * 1000;

interface EpgStore {
  url: string;
  programmes: Record<string, EpgProgramme[]>;
  loading: boolean;
  error?: string;
  updatedAt?: number;
  hydrated: boolean;
  hydrate: () => void;
  setUrl: (url: string) => void;
  refresh: () => Promise<void>;
  clear: () => void;
}

export const useEpgStore = create<EpgStore>((set, get) => ({
  url: "",
  programmes: {},
  loading: false,
  hydrated: false,
  hydrate: () => {
    if (get().hydrated) return;
    // 先同步读 url（小），缓存 parse 异步化避免主线程阻塞数 MB JSON
    let url = "";
    try {
      url = appStorage.getItem(URL_KEY) || "";
    } catch {}
    set({ url, hydrated: true });

    if (!url) return;
    const id = ++generation;
    void readCache<Pick<EpgStore, "programmes" | "updatedAt">>("epg", url).then((cached) => {
      if (id !== generation) return;
      if (cached?.programmes) set({ programmes: cached.programmes, updatedAt: cached.updatedAt });
      else void get().refresh();
    });
  },
  setUrl: (url) => {
    try {
      if (url) appStorage.setItem(URL_KEY, url);
      else appStorage.removeItem(URL_KEY);
    } catch {}
    if (url !== get().url) {
      ++generation;
      set({ url, programmes: {}, updatedAt: undefined, error: undefined, loading: false });
      void clearCache("epg").catch(console.warn);
    }
    if (url) void get().refresh();
  },
  refresh: async () => {
    const { url } = get();
    if (!url) return;
    const id = ++generation;
    set({ loading: true, error: undefined });
    try {
      const res = await scriptFetch(url, { timeout: 30_000 });
      if (!res.ok) throw new Error(`HTTP ${res.status}`);
      const xml = await res.text();
      if (id !== generation) return;
      const programmes = parseXmlTv(xml);
      const updatedAt = Date.now();
      set({ programmes, updatedAt, loading: false });
      void writeCache("epg", url, { programmes, updatedAt }, CACHE_TTL_MS);
    } catch (e) {
      if (id !== generation) return;
      set({ loading: false, error: (e as Error)?.message ?? String(e) });
    }
  },
  clear: () => {
    try {
      appStorage.removeItem(URL_KEY);
    } catch {}
    ++generation;
    void clearCache("epg").catch(console.warn);
    set({ url: "", programmes: {}, updatedAt: undefined, loading: false, error: undefined });
  },
}));
