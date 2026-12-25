import { invoke } from "@tauri-apps/api/core";
import { getDb, isSqlAvailable } from "../db";

// SQLite BLOB in Tauri. IndexedDB only for preview and lazy legacy reads.
//   - "files"    :EPUB/PDF 原始文件,键 = cacheKey(sourceId::bookId::format)
//   - "ttsChunks":TTS 合成音频块,键 = sourceId|bookId|href|chunk|voice|rate|pitch|volume 的 hash
// 每个 store 带 LRU 上限,超限按 lastAccess 淘汰最旧的。

const DB_NAME = "douytv-book-cache";
const DB_VERSION = 1;
const FILE_STORE = "files";
const TTS_STORE = "ttsChunks";

/** 文件缓存上限(条数)。EPUB 单本可能几十 MB,条数保守。 */
const FILE_LIMIT = 40;
/** TTS 音频块上限(条数)。单块 ~1200 字 ≈ 数百 KB。 */
const TTS_LIMIT = 400;

export interface CachedFile {
  key: string;
  sourceId: string;
  bookId: string;
  title: string;
  format: "epub" | "pdf";
  blob: Blob;
  size: number;
  mimeType: string;
  updatedAt: number;
  lastAccess: number;
}

export interface CachedTtsChunk {
  key: string;
  sourceId: string;
  bookId: string;
  blob: Blob;
  mimeType: string;
  updatedAt: number;
  lastAccess: number;
}

let dbPromise: Promise<IDBDatabase | null> | null = null;

function openDb(): Promise<IDBDatabase | null> {
  if (dbPromise) return dbPromise;
  dbPromise = new Promise((resolve) => {
    if (typeof indexedDB === "undefined") {
      resolve(null);
      return;
    }
    const req = indexedDB.open(DB_NAME, DB_VERSION);
    req.onupgradeneeded = () => {
      const db = req.result;
      if (!db.objectStoreNames.contains(FILE_STORE)) {
        const store = db.createObjectStore(FILE_STORE, { keyPath: "key" });
        store.createIndex("lastAccess", "lastAccess");
      }
      if (!db.objectStoreNames.contains(TTS_STORE)) {
        const store = db.createObjectStore(TTS_STORE, { keyPath: "key" });
        store.createIndex("lastAccess", "lastAccess");
      }
    };
    req.onsuccess = () => resolve(req.result);
    req.onerror = () => {
      console.warn("[blobCache] open failed", req.error);
      resolve(null);
    };
  });
  return dbPromise;
}

function tx<T>(
  storeName: string,
  mode: IDBTransactionMode,
  run: (store: IDBObjectStore) => IDBRequest<T>
): Promise<T | null> {
  return openDb().then(
    (db) =>
      new Promise<T | null>((resolve) => {
        if (!db) {
          resolve(null);
          return;
        }
        try {
          const t = db.transaction(storeName, mode);
          const req = run(t.objectStore(storeName));
          let result: T | undefined;
          req.onsuccess = () => { result = req.result; };
          t.oncomplete = () => resolve(result ?? null);
          t.onerror = t.onabort = () => resolve(null);
        } catch (e) {
          console.warn("[blobCache] tx failed", e);
          resolve(null);
        }
      })
  );
}

/** 淘汰超过 limit 的最旧条目(按 lastAccess 升序删)。 */
async function enforceLimit(storeName: string, limit: number): Promise<void> {
  const db = await openDb();
  if (!db) return;
  return new Promise((resolve) => {
    try {
      const t = db.transaction(storeName, "readwrite");
      const store = t.objectStore(storeName);
      const countReq = store.count();
      countReq.onsuccess = () => {
        const excess = countReq.result - limit;
        if (excess <= 0) {
          resolve();
          return;
        }
        let removed = 0;
        const cursorReq = store.index("lastAccess").openCursor();
        cursorReq.onsuccess = () => {
          const cursor = cursorReq.result;
          if (!cursor || removed >= excess) {
            resolve();
            return;
          }
          cursor.delete();
          removed += 1;
          cursor.continue();
        };
        cursorReq.onerror = () => resolve();
      };
      countReq.onerror = () => resolve();
    } catch {
      resolve();
    }
  });
}

type Kind = typeof FILE_STORE | typeof TTS_STORE;
type RecordFor<K extends Kind> = K extends typeof FILE_STORE ? CachedFile : CachedTtsChunk;

// Keep mutations ordered even when a large Blob takes time to materialize.
let mutations = Promise.resolve();
let clearGeneration = 0;
function enqueue(job: () => Promise<void>) {
  const result = mutations.then(job);
  mutations = result.catch(error => console.warn("[blobCache]", error));
  return result;
}

async function persist(kind: Kind, entry: CachedFile | CachedTtsChunk) {
  if (!isSqlAvailable()) {
    await tx(kind, "readwrite", s => s.put(entry));
    await enforceLimit(kind, kind === FILE_STORE ? FILE_LIMIT : TTS_LIMIT);
    return;
  }
  const { blob, ...metadata } = entry;
  const header = new TextEncoder().encode(JSON.stringify({ ...metadata, kind }));
  if (header.length > 65536 || blob.size > (kind === FILE_STORE ? 512 : 128) * 1024 ** 2) return;
  const length = new ArrayBuffer(4);
  new DataView(length).setUint32(0, header.length, true);
  const frame = await new Blob([length, header, blob]).arrayBuffer();
  if (await invoke<boolean>("book_blob_put", frame)) {
    await tx(kind, "readwrite", s => s.delete(entry.key));
  }
}

async function readBlob<K extends Kind>(kind: K, key: string): Promise<RecordFor<K> | null> {
  await mutations;
  const generation = clearGeneration;
  if (isSqlAvailable()) {
    try {
      const frame = await invoke<ArrayBuffer>("book_blob_get", { kind, key });
      if (frame.byteLength >= 4) {
        const n = new DataView(frame).getUint32(0, true);
        const meta = JSON.parse(new TextDecoder().decode(new Uint8Array(frame, 4, n)));
        if (meta.key !== key || meta.kind !== kind) return null;
        const blob = new Blob([new Uint8Array(frame, 4 + n)], { type: meta.mimeType });
        return { ...meta, lastAccess: Date.now(), blob };
      }
    } catch (error) {
      console.warn("[blobCache] read failed", error);
    }
  }
  const old = await tx<RecordFor<K>>(kind, "readonly", s => s.get(key));
  if (old) {
    old.lastAccess = Date.now();
    if (generation === clearGeneration) void enqueue(() => persist(kind, old)).catch(() => {});
  }
  return old ?? null;
}

export const getCachedFile = (key: string) => readBlob(FILE_STORE, key);
export const getCachedTtsChunk = (key: string) => readBlob(TTS_STORE, key);
export const putCachedFile = (file: Omit<CachedFile, "lastAccess">) =>
  enqueue(() => persist(FILE_STORE, { ...file, lastAccess: Date.now() })).catch(() => {});
export const putCachedTtsChunk = (chunk: Omit<CachedTtsChunk, "lastAccess">) =>
  enqueue(() => persist(TTS_STORE, { ...chunk, lastAccess: Date.now() })).catch(() => {});

export async function listCachedFiles(): Promise<CachedFile[]> {
  await mutations;
  const keys = new Set(await tx<IDBValidKey[]>(FILE_STORE, "readonly", s => s.getAllKeys()) ?? []);
  if (isSqlAvailable()) {
    const rows = await (await getDb()).select<{ cache_key: string }[]>(
      "SELECT cache_key FROM book_blob_cache WHERE kind='files' ORDER BY last_access DESC",
    );
    rows.forEach(row => keys.add(row.cache_key));
  }
  const files: CachedFile[] = [];
  for (const key of keys) {
    const file = await getCachedFile(String(key));
    if (file) files.push(file);
  }
  return files;
}

export function deleteCachedFile(key: string) {
  return enqueue(async () => {
    if (isSqlAvailable()) await (await getDb()).execute(
      "DELETE FROM book_blob_cache WHERE kind='files' AND cache_key=$1", [key],
    );
    await tx(FILE_STORE, "readwrite", s => s.delete(key));
  });
}

export function clearCachedFiles(includeSpeech = false) {
  clearGeneration++;
  return enqueue(async () => {
    if (isSqlAvailable()) await (await getDb()).execute(
      includeSpeech ? "DELETE FROM book_blob_cache" : "DELETE FROM book_blob_cache WHERE kind='files'",
    );
    await tx(FILE_STORE, "readwrite", s => s.clear());
    if (includeSpeech) await tx(TTS_STORE, "readwrite", s => s.clear());
  });
}

/** 稳定的 TTS 缓存键(输入相同 → 命中同一块)。 */
export function buildTtsChunkKey(input: {
  sourceId: string;
  bookId: string;
  chapterHref: string;
  text: string;
  voice: string;
  rate: string;
  pitch: string;
  volume: string;
}): string {
  const raw = [
    input.sourceId,
    input.bookId,
    input.chapterHref,
    input.voice,
    input.rate,
    input.pitch,
    input.volume,
    input.text,
  ].join("|");
  // 32-bit hash + 长度,足够避免碰撞
  let h = 0;
  for (let i = 0; i < raw.length; i++) {
    h = ((h << 5) - h + raw.charCodeAt(i)) | 0;
  }
  return `${input.sourceId}:${input.bookId}:${h.toString(36)}:${raw.length}`;
}
