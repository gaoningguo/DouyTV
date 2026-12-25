/**
 * 网易云音源适配器，两种传输模式归一到同一 MusicSong/MusicPlayResult：
 *  - builtin  ：前端直连 music.163.com。搜索走 weapi 加密 POST /api/cloudsearch/pc
 *               （明文 /api/search/get 已被反爬退化、忽略关键词），播放链走 weapi POST，
 *               歌词走 GET /api/song/lyric。全平台零部署。
 *  - external ：用户自部署的 NeteaseCloudMusicApi 实例（REST /cloudsearch、
 *               /song/url/v1、/lyric/new）。
 * 经 scriptFetch（Tauri 下 Rust ureq，绕 WebView CORS、走用户代理）。
 * 已 curl 匿名验证：搜索/播放链/歌词均可用，免费曲 320k、版权曲 128k，VIP 曲 url=null（交上层回落解灰）。
 */
import { invoke } from "@tauri-apps/api/core";
import { scriptFetch } from "@/source-script/fetch";
import { weapiEncrypt } from "./neteaseCrypto";
import { getActiveProxyUrl } from "@/stores/proxy";
import type {
  MusicLyricResult,
  MusicPlayResult,
  MusicQuality,
  MusicSearchResult,
  MusicSong,
  MusicSongListSummary,
  MusicSourceDescriptor,
} from "./types";
import { asNumber, asRecord, asString, cleanBaseUrl, unwrapArray } from "./utils";

const NETEASE_BASE = "https://music.163.com";
const DIRECT_HEADERS: Record<string, string> = {
  Referer: "https://music.163.com",
  "User-Agent":
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120 Safari/537.36",
  Cookie: "os=pc; appver=2.9.7",
};

/**
 * 网易反爬哨兵：内置直连匿名访问富接口（artist/album/cloudsearch 多类型）常返回
 * code -462。UI 据此显示「该页面需自部署网易源」降级提示，而非静默空白。
 */
export class NeteaseAntiBotError extends Error {
  code = -462;
  constructor(message = "网易反爬限制：该接口需自部署 NeteaseCloudMusicApi 源") {
    super(message);
    this.name = "NeteaseAntiBotError";
  }
}

export function isNeteaseAntiBotError(error: unknown): error is NeteaseAntiBotError {
  return error instanceof NeteaseAntiBotError;
}

/** 命中 -462 即抛哨兵，让上层走降级提示而非当作空数据。 */
function assertNotAntiBot(record: Record<string, unknown> | null | undefined): void {
  if (asNumber(record?.code) === -462) throw new NeteaseAntiBotError();
}

/** 网易音质等级映射（对应 /song/url/v1 的 level 参数）。 */
function neteaseLevel(quality: MusicQuality): string {
  switch (quality) {
    case "128k":
      return "standard";
    case "192k":
      return "higher";
    case "320k":
      return "exhigh";
    case "flac":
      return "lossless";
    case "flac24bit":
      return "hires";
    default:
      return "exhigh";
  }
}

function isExternal(source: MusicSourceDescriptor): boolean {
  if (source.neteaseMode === "external") return true;
  if (source.neteaseMode === "builtin") return false;
  return !!cleanBaseUrl(source.baseUrl);
}

function headersFor(source: MusicSourceDescriptor): Record<string, string> {
  return { ...DIRECT_HEADERS, ...(source.headers ?? {}) };
}

async function getJson(url: string, headers: Record<string, string>): Promise<unknown> {
  const res = await scriptFetch(url, { headers, timeout: 15000 });
  if (!res.ok) throw new Error((await res.text()) || `请求失败 ${res.status}`);
  return res.json<unknown>();
}

/** weapi 加密 POST（仅 builtin 直连用）。 */
async function weapiPost(endpoint: string, payload: unknown): Promise<unknown> {
  const { params, encSecKey } = await weapiEncrypt(payload);
  const body = `params=${encodeURIComponent(params)}&encSecKey=${encodeURIComponent(encSecKey)}`;
  const res = await scriptFetch(`${NETEASE_BASE}/weapi/${endpoint}`, {
    method: "POST",
    headers: { ...DIRECT_HEADERS, "Content-Type": "application/x-www-form-urlencoded" },
    body,
    timeout: 15000,
  });
  if (!res.ok) throw new Error((await res.text()) || `请求失败 ${res.status}`);
  return res.json<unknown>();
}

const isTauriEnv =
  typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;

/**
 * builtin 富接口走 Rust `netease_request` 命令（全套 weapi/eapi 加密 + 匿名 cookie/UA +
 * 随机中国 IP 注入，原生出网绕反爬）。等价 NeteaseCloudMusicApi 的服务端请求，命中率
 * 远高于前端直连 scriptFetch（后者常被 -462 反爬挡）。
 *
 * @param uri  网易 API path，如 `/api/v1/artist/12345`（weapi 会取 uri[5..] 拼到 /weapi/）。
 * @param data 请求体 JSON 对象。
 * @param crypto 加密方式 weapi(默认)/eapi/api。
 * 非 Tauri 环境（纯浏览器 dev）抛错，调用方自行回退到 weapiPost/直连。
 */
async function neteaseRequest(
  uri: string,
  data: Record<string, unknown> = {},
  crypto: "weapi" | "eapi" | "api" = "weapi"
): Promise<unknown> {
  if (!isTauriEnv) throw new Error("netease_request 需 Tauri 环境");
  const resp = await invoke<{ status: number; body: string }>("netease_request", {
    req: {
      uri,
      data,
      crypto,
      proxy_url: getActiveProxyUrl() ?? null,
    },
  });
  try {
    return JSON.parse(resp.body);
  } catch {
    throw new Error(`netease_request 返回非 JSON（HTTP ${resp.status}）`);
  }
}

/**
 * builtin 富接口统一入口：优先走 Rust `netease_request`（weapi 加密 + 匿名注入绕 -462），
 * Rust 不可用（非 Tauri）或异常时回退到直连 weapiPost（uri 去掉前缀 /api/ 或 /eapi/）。
 * 返回顶层 record（调用方按既有字段解析）。
 */
async function builtinJson(
  uri: string,
  data: Record<string, unknown> = {},
  crypto: "weapi" | "eapi" | "api" = "weapi"
): Promise<Record<string, unknown> | undefined> {
  if (isTauriEnv) {
    try {
      return asRecord(await neteaseRequest(uri, data, crypto));
    } catch {
      /* 回退直连 */
    }
  }
  // 回退：weapi 直连（uri 形如 /api/xxx → /weapi/xxx）。
  const endpoint = uri.startsWith("/api/")
    ? uri.slice(5)
    : uri.startsWith("/")
      ? uri.slice(1)
      : uri;
  return asRecord(await weapiPost(endpoint, data));
}

function pickArtists(item: Record<string, unknown>): string {
  const arr = Array.isArray(item.ar)
    ? item.ar
    : Array.isArray(item.artists)
      ? item.artists
      : [];
  const names = arr
    .map((a) => asString(asRecord(a)?.name))
    .filter((name): name is string => !!name);
  return names.join(" / ");
}

function pickAlbum(item: Record<string, unknown>): Record<string, unknown> | undefined {
  return asRecord(item.al) ?? asRecord(item.album);
}

/** 网易歌曲对象（/api/search/get 与 /cloudsearch 两种字段形态都覆盖）→ MusicSong。 */
export function normalizeNeteaseSong(
  source: MusicSourceDescriptor,
  input: unknown
): MusicSong | null {
  const item = asRecord(input);
  if (!item) return null;
  const id = asString(item.id);
  const title = asString(item.name);
  if (!id || !title) return null;
  const album = pickAlbum(item);
  const durationMs = asNumber(item.dt) ?? asNumber(item.duration);
  return {
    id,
    sourceId: source.id,
    sourceName: source.name,
    title,
    artist: pickArtists(item) || "未知歌手",
    album: asString(album?.name),
    cover: asString(album?.picUrl) || asString(item.picUrl),
    durationSec: durationMs ? Math.round(durationMs / 1000) : undefined,
    platform: "wy",
    songmid: id,
    raw: item,
  };
}

export async function searchNeteaseApi(
  source: MusicSourceDescriptor,
  keyword: string,
  page: number,
  limit: number
): Promise<MusicSearchResult> {
  const offset = (page - 1) * limit;
  // external 走自部署 /cloudsearch；builtin 走 weapi 加密 /api/cloudsearch/pc。
  // 明文老接口 /api/search/get 已被网易反爬退化（忽略关键词返回不相关结果），不再使用。
  const payload = isExternal(source)
    ? await getJson(
        `${cleanBaseUrl(source.baseUrl)}/cloudsearch?keywords=${encodeURIComponent(
          keyword
        )}&type=1&limit=${limit}&offset=${offset}`,
        headersFor(source)
      )
    : await builtinJson("/api/cloudsearch/pc", {
        s: keyword,
        type: 1,
        limit,
        offset,
        total: true,
      });
  const record = asRecord(payload);
  const result = asRecord(record?.result);
  const rawList = Array.isArray(result?.songs) ? result?.songs : unwrapArray(payload);
  const list = (rawList ?? [])
    .map((item) => normalizeNeteaseSong(source, item))
    .filter((item): item is MusicSong => !!item);
  const total = asNumber(result?.songCount) ?? list.length;
  return { list, page, limit, hasMore: offset + list.length < total };
}

function normalizeLyricPayload(payload: unknown): MusicLyricResult {
  const record = asRecord(payload);
  return {
    lyric: asString(asRecord(record?.lrc)?.lyric) || "",
    tlyric: asString(asRecord(record?.tlyric)?.lyric) || undefined,
    yrc: asString(asRecord(record?.yrc)?.lyric) || undefined,
    romalrc: asString(asRecord(record?.romalrc)?.lyric) || undefined,
  };
}

export async function fetchNeteaseLyric(
  source: MusicSourceDescriptor,
  id: string
): Promise<MusicLyricResult> {
  try {
    // builtin 走 weapi 加密 /api/song/lyric/v1（含逐字 yrc）；明文 GET 已被反爬退化（不返歌词）。
    const payload = isExternal(source)
      ? await getJson(
          `${cleanBaseUrl(source.baseUrl)}/lyric/new?id=${encodeURIComponent(id)}`,
          headersFor(source)
        )
      : await builtinJson("/api/song/lyric/v1", {
          id,
          cp: false,
          tv: 0,
          lv: 0,
          rv: 0,
          kv: 0,
          yv: 0,
          ytv: 0,
          yrv: 0,
        });
    const result = normalizeLyricPayload(payload);
    // 逐字/结构化歌词取不到时，回退整轨老歌词（/lyric，lv=1）。
    if (!result.lyric) {
      const plain = await getNeteaseLyricPlain(source, id);
      if (plain) return { ...result, lyric: plain };
    }
    return result;
  } catch {
    return { lyric: "" };
  }
}

/** 归一化歌名/歌手用于跨源匹配（去括号注释/空白/大小写）。 */
function normalizeMatchText(value?: string): string {
  return (value || "")
    .toLowerCase()
    .replace(/[（(\[【].*?[）)\]】]/g, "")
    .replace(/[^\p{L}\p{N}]+/gu, "")
    .trim();
}

/**
 * 跨源歌词兜底：用网易源搜「歌名 歌手」，匹配到同名同歌手的网易歌后取其歌词。
 * 给非网易源（LX/聚合）返回空歌词或纯 LRC 的歌补逐字 + 翻译。匹配不到返回空。
 */
export async function fetchNeteaseLyricByMatch(
  source: MusicSourceDescriptor,
  title: string,
  artist?: string
): Promise<MusicLyricResult> {
  const wantTitle = normalizeMatchText(title);
  if (!wantTitle) return { lyric: "" };
  const wantArtist = normalizeMatchText(artist);
  try {
    const keyword = artist ? `${title} ${artist}` : title;
    const result = await searchNeteaseApi(source, keyword, 1, 10);
    const match =
      result.list.find((item) => {
        const t = normalizeMatchText(item.title);
        const a = normalizeMatchText(item.artist);
        return t === wantTitle && (!wantArtist || a.includes(wantArtist) || wantArtist.includes(a));
      }) || result.list.find((item) => normalizeMatchText(item.title) === wantTitle);
    if (!match) return { lyric: "" };
    return await fetchNeteaseLyric(source, match.id);
  } catch {
    return { lyric: "" };
  }
}

/** 该网易源是否为「外部自部署实例」（具备 /song/url/match 解灰接口）。 */
export function isExternalNetease(source: MusicSourceDescriptor): boolean {
  return source.kind === "netease-api" && isExternal(source);
}

/**
 * 调外部 NeteaseCloudMusicApi(enhanced) 的服务端解灰接口 /song/url/match。
 * 返回直链字符串；不可用返回 undefined。sources 为逗号分隔的 UNM 音源代号。
 */
export async function resolveNeteaseUnblockMatch(
  source: MusicSourceDescriptor,
  neteaseId: string,
  sources?: string[]
): Promise<string | undefined> {
  if (!isExternalNetease(source) || !neteaseId) return undefined;
  const base = cleanBaseUrl(source.baseUrl);
  if (!base) return undefined;
  const sourceParam = sources && sources.length > 0 ? `&source=${sources.join(",")}` : "";
  try {
    const payload = await getJson(
      `${base}/song/url/match?id=${encodeURIComponent(neteaseId)}${sourceParam}`,
      headersFor(source)
    );
    const record = asRecord(payload);
    if (asNumber(record?.code) !== 200) return undefined;
    // data 可能是 url 字符串，或 {url} 对象。
    const data = record?.data;
    const url = typeof data === "string" ? data : asString(asRecord(data)?.url);
    return url || asString(record?.proxyUrl) || undefined;
  } catch {
    return undefined;
  }
}

export async function resolveNeteaseApi(
  source: MusicSourceDescriptor,
  song: MusicSong,
  quality: MusicQuality
): Promise<MusicPlayResult> {
  const level = neteaseLevel(quality);
  const lyric = await fetchNeteaseLyric(source, song.id);

  let payload: unknown;
  if (isExternal(source)) {
    payload = await getJson(
      `${cleanBaseUrl(source.baseUrl)}/song/url/v1?id=${encodeURIComponent(
        song.id
      )}&level=${level}`,
      headersFor(source)
    );
  } else {
    payload = await builtinJson("/api/song/enhance/player/url/v1", {
      ids: `[${song.id}]`,
      level,
      encodeType: "flac",
    }, "eapi");
  }
  const record = asRecord(payload);
  const data = Array.isArray(record?.data) ? asRecord(record?.data[0]) : asRecord(record?.data);
  const url = asString(data?.url);
  if (!url) {
    // v1 没给直链（VIP/灰曲）→ 抛错，交上层解灰兜底（UNM/外部 match/copyright）。
    // 注意：不要在这里拼 /song/url/v1/302 死链兜底，否则会挡住解灰，VIP 曲永远拿不到可播链。
    throw new Error("网易匿名播放链不可用（版权/VIP），可回落其它源");
  }
  const br = asNumber(data?.br);
  return {
    url,
    directUrl: url,
    quality: br && br >= 900000 ? "flac" : br && br >= 320000 ? "320k" : br && br >= 192000 ? "192k" : "128k",
    lyric: lyric.lyric,
    tlyric: lyric.tlyric,
    yrc: lyric.yrc,
    romalrc: lyric.romalrc,
  };
}

// ───────────────────────── 富页面数据（批2）─────────────────────────
// 仅网易源可用；built-in 直连 music.163.com，external 走 NeteaseCloudMusicApi。
// 评论/推荐歌单匿名可用；相似歌曲 built-in 被反爬挡(code -462)→ 降级空列表，external 正常。

export interface NeteaseComment {
  id: string;
  nickname: string;
  avatar?: string;
  content: string;
  liked: number;
  timeText?: string;
  hot: boolean;
  /** 被回复数（楼中楼盖楼数），0 表示无回复。 */
  replyCount: number;
  /** 该评论引用的上一层评论（仅取最近一条，用于盖楼预览）。 */
  repliedContent?: string;
  repliedNickname?: string;
}

export interface NeteaseCommentPage {
  list: NeteaseComment[];
  hasMore: boolean;
  total: number;
}

function normalizeComment(input: unknown, hot: boolean): NeteaseComment | null {
  const item = asRecord(input);
  if (!item) return null;
  const content = asString(item.content);
  if (!content) return null;
  const user = asRecord(item.user);
  // beReplied: 该评论引用的上层评论数组（盖楼）。
  const beReplied = Array.isArray(item.beReplied) ? item.beReplied : [];
  const firstReplied = asRecord(beReplied[0]);
  const repliedUser = asRecord(firstReplied?.user);
  return {
    id: asString(item.commentId) || asString(item.time) || content.slice(0, 12),
    nickname: asString(user?.nickname) || "网易云用户",
    avatar: asString(user?.avatarUrl),
    content,
    liked: asNumber(item.likedCount) ?? 0,
    timeText: asString(item.timeStr) || undefined,
    hot,
    replyCount: asNumber(item.replyCount) ?? 0,
    repliedContent: firstReplied ? asString(firstReplied.content) || undefined : undefined,
    repliedNickname: repliedUser ? asString(repliedUser.nickname) || undefined : undefined,
  };
}

/**
 * 歌曲评论分页。page=1 时含热评（置顶），后续页只取最新。
 * 返回 { list, hasMore, total }，供「加载更多」翻页。
 */
export async function getNeteaseComments(
  source: MusicSourceDescriptor,
  songId: string,
  page = 1,
  limit = 20
): Promise<NeteaseCommentPage> {
  const offset = (page - 1) * limit;
  const record = isExternal(source)
    ? asRecord(
        await getJson(
          `${cleanBaseUrl(source.baseUrl)}/comment/music?id=${encodeURIComponent(
            songId
          )}&limit=${limit}&offset=${offset}`,
          headersFor(source)
        )
      )
    : await builtinJson(
        `/api/v1/resource/comments/R_SO_4_${encodeURIComponent(songId)}`,
        { limit, offset }
      );
  // 仅首页带热评（置顶），翻页时不重复。
  const hot =
    page === 1
      ? (Array.isArray(record?.hotComments) ? record?.hotComments : [])
          .map((item) => normalizeComment(item, true))
          .filter((item): item is NeteaseComment => !!item)
      : [];
  const latest = (Array.isArray(record?.comments) ? record?.comments : [])
    .map((item) => normalizeComment(item, false))
    .filter((item): item is NeteaseComment => !!item);
  const seen = new Set(hot.map((c) => c.id));
  const list = [...hot, ...latest.filter((c) => !seen.has(c.id))];
  const total = asNumber(record?.total) ?? list.length;
  const hasMore =
    typeof record?.more === "boolean" ? (record.more as boolean) : offset + latest.length < total;
  return { list, hasMore, total };
}

/** 相似歌曲。built-in 反爬挡返回空，external 正常。 */
export async function getNeteaseSimiSongs(
  source: MusicSourceDescriptor,
  songId: string
): Promise<MusicSong[]> {
  try {
    const record = isExternal(source)
      ? asRecord(
          await getJson(
            `${cleanBaseUrl(source.baseUrl)}/simi/song?id=${encodeURIComponent(songId)}`,
            headersFor(source)
          )
        )
      : await builtinJson(`/api/v1/discovery/simiSong`, {
          songid: songId,
          limit: 30,
          offset: 0,
        });
    if (asNumber(record?.code) === -462) return []; // 反爬验证，built-in 拿不到
    const rawList = Array.isArray(record?.songs) ? record?.songs : [];
    return (rawList ?? [])
      .map((item) => normalizeNeteaseSong(source, item))
      .filter((item): item is MusicSong => !!item);
  } catch {
    return [];
  }
}

/** 推荐歌单（首页个性化推荐，匿名可用）。 */
export async function getNeteasePersonalized(
  source: MusicSourceDescriptor,
  limit = 12
): Promise<MusicSongListSummary[]> {
  const record = isExternal(source)
    ? asRecord(
        await getJson(
          `${cleanBaseUrl(source.baseUrl)}/personalized?limit=${limit}`,
          headersFor(source)
        )
      )
    : await builtinJson(`/api/personalized/playlist`, { limit });
  const rawList = Array.isArray(record?.result) ? record?.result : [];
  return (rawList ?? [])
    .map((item): MusicSongListSummary | null => {
      const row = asRecord(item);
      const id = asString(row?.id);
      const name = asString(row?.name);
      if (!id || !name) return null;
      return {
        id,
        name,
        source: "wy",
        sourceId: source.id,
        pic: asString(row?.picUrl),
        playCount: asNumber(row?.playCount) ?? undefined,
      };
    })
    .filter((item): item is MusicSongListSummary => !!item);
}

/**
 * 网易排行榜列表（/toplist → 榜单歌单数组）。匿名可用(返回歌单形态,id 即歌单 id)。
 * 复用 MusicDiscoveryBoard 承载;详情走 getNeteasePlaylistSongs(榜单本质是歌单)。
 */
export async function getNeteaseToplists(
  source: MusicSourceDescriptor
): Promise<MusicSongListSummary[]> {
  try {
    const record = isExternal(source)
      ? asRecord(await getJson(`${cleanBaseUrl(source.baseUrl)}/toplist`, headersFor(source)))
      : await builtinJson(`/api/toplist`, {});
    if (asNumber(record?.code) === -462) return [];
    const rawList = Array.isArray(record?.list) ? record?.list : [];
    return ((rawList as unknown[]) ?? [])
      .map((item): MusicSongListSummary | null => {
        const row = asRecord(item);
        const id = asString(row?.id);
        const name = asString(row?.name);
        if (!id || !name) return null;
        return {
          id,
          name,
          source: "wy",
          sourceId: source.id,
          pic: asString(row?.coverImgUrl) || asString(row?.picUrl),
          desc: asString(row?.description) || asString(row?.updateFrequency),
          playCount: asNumber(row?.playCount) ?? undefined,
          total: asNumber(row?.trackCount) ?? undefined,
          updateFrequency: asString(row?.updateFrequency) || undefined,
        };
      })
      .filter((item): item is MusicSongListSummary => !!item);
  } catch {
    return [];
  }
}

/** 解析网易歌单链接/ID(对齐 CyreneMusic playlistImportService.parseNeteaseId)。 */
export function parseNeteasePlaylistInput(input: string): string | null {
  const trimmed = input.trim();
  if (/^\d+$/.test(trimmed)) return trimmed;
  const q = trimmed.match(/[?&]id=(\d+)/);
  if (q) return q[1];
  if (trimmed.includes("music.163.com")) {
    const m = trimmed.match(/playlist\/(\d+)/);
    if (m) return m[1];
  }
  return null;
}

/** 歌单内歌曲（点开推荐歌单时载入）。built-in 用 v6 playlist/detail，external 用 /playlist/track/all。 */
export async function getNeteasePlaylistSongs(
  source: MusicSourceDescriptor,
  playlistId: string,
  limit = 50
): Promise<MusicSong[]> {
  const record = isExternal(source)
    ? asRecord(
        await getJson(
          `${cleanBaseUrl(source.baseUrl)}/playlist/track/all?id=${encodeURIComponent(
            playlistId
          )}&limit=${limit}`,
          headersFor(source)
        )
      )
    : await builtinJson("/api/v6/playlist/detail", { id: playlistId, n: limit });
  // external /playlist/track/all → {songs:[]}；built-in v6 → {playlist:{tracks:[]}}
  const rawList = Array.isArray(record?.songs)
    ? record?.songs
    : Array.isArray(asRecord(record?.playlist)?.tracks)
      ? asRecord(record?.playlist)?.tracks
      : [];
  return ((rawList as unknown[]) ?? [])
    .slice(0, limit)
    .map((item) => normalizeNeteaseSong(source, item))
    .filter((item): item is MusicSong => !!item);
}

/** 歌单搜索（cloudsearch type=1000）。external 可用；built-in 受反爬 -462 限制 → 降级空列表。 */
export async function searchNeteasePlaylists(
  source: MusicSourceDescriptor,
  keyword: string,
  limit = 20
): Promise<MusicSongListSummary[]> {
  try {
    // builtin 走 weapi 加密 /api/cloudsearch/pc（明文 /api/search/get 已被反爬退化）。
    const record = isExternal(source)
      ? asRecord(
          await getJson(
            `${cleanBaseUrl(source.baseUrl)}/cloudsearch?keywords=${encodeURIComponent(
              keyword
            )}&type=1000&limit=${limit}`,
            headersFor(source)
          )
        )
      : await builtinJson("/api/cloudsearch/pc", { s: keyword, type: 1000, limit, total: true });
    if (asNumber(record?.code) === -462) return [];
    const result = asRecord(record?.result);
    const rawList = Array.isArray(result?.playlists) ? result?.playlists : [];
    return (rawList ?? [])
      .map((item): MusicSongListSummary | null => {
        const row = asRecord(item);
        const id = asString(row?.id);
        const name = asString(row?.name);
        if (!id || !name) return null;
        return {
          id,
          name,
          source: "wy",
          pic: asString(row?.coverImgUrl) || asString(row?.picUrl),
          author: asString(asRecord(row?.creator)?.nickname),
          playCount: asNumber(row?.playCount) ?? undefined,
          total: asNumber(row?.trackCount) ?? undefined,
        };
      })
      .filter((item): item is MusicSongListSummary => !!item);
  } catch {
    return [];
  }
}

/** 推荐新歌(/personalized/newsong,匿名可用)→ 可播放歌曲。对齐 SPlayer rec.ts personalized("newsong")。 */
export async function getNeteaseNewSongRecommend(
  source: MusicSourceDescriptor,
  limit = 30
): Promise<MusicSong[]> {
  const record = isExternal(source)
    ? asRecord(
        await getJson(
          `${cleanBaseUrl(source.baseUrl)}/personalized/newsong?limit=${limit}`,
          headersFor(source)
        )
      )
    : await builtinJson("/api/personalized/newsong", { limit });
  if (asNumber(record?.code) === -462) return [];
  const rawList = Array.isArray(record?.result) ? record?.result : [];
  return (rawList ?? [])
    .map((item) => {
      const row = asRecord(item);
      // 每项含完整 song 对象(/personalized/newsong 形态);回退用项自身。
      return normalizeNeteaseSong(source, asRecord(row?.song) ?? row);
    })
    .filter((item): item is MusicSong => !!item);
}

// ── MV / 视频(端点对齐 SPlayer src/api/video.ts、rec.ts)──

export interface NeteaseMv {
  id: string;
  name: string;
  cover?: string;
  artist?: string;
  playCount?: number;
  durationSec?: number;
}

function pickMvArtist(item: Record<string, unknown>): string {
  if (Array.isArray(item.artists)) {
    return item.artists
      .map((a) => asString(asRecord(a)?.name))
      .filter(Boolean)
      .join(" / ");
  }
  return asString(item.artistName) || "";
}

/** MV 列表:个性化推荐(/personalized/mv,内置匿名可列)。 */
export async function getNeteaseMvList(source: MusicSourceDescriptor): Promise<NeteaseMv[]> {
  const record = isExternal(source)
    ? asRecord(
        await getJson(`${cleanBaseUrl(source.baseUrl)}/personalized/mv`, headersFor(source))
      )
    : await builtinJson("/api/personalized/mv", {});
  const rawList = Array.isArray(record?.result) ? record?.result : [];
  return (rawList ?? [])
    .map((item): NeteaseMv | null => {
      const row = asRecord(item);
      const id = asString(row?.id);
      const name = asString(row?.name);
      if (!id || !name) return null;
      const durationMs = asNumber(row?.duration);
      return {
        id,
        name,
        cover: asString(row?.picUrl) || asString(row?.cover),
        artist: row ? pickMvArtist(row) : "",
        playCount: asNumber(row?.playCount) ?? undefined,
        durationSec: durationMs ? Math.round(durationMs / 1000) : undefined,
      };
    })
    .filter((item): item is NeteaseMv => !!item);
}

/** MV 播放地址(/mv/url?id=&r=,对齐 SPlayer videoUrl)。built-in 受反爬限制可能失败。 */
export async function getNeteaseMvUrl(
  source: MusicSourceDescriptor,
  id: string,
  r = 1080
): Promise<string> {
  const record = isExternal(source)
    ? asRecord(
        await getJson(
          `${cleanBaseUrl(source.baseUrl)}/mv/url?id=${encodeURIComponent(id)}&r=${r}`,
          headersFor(source)
        )
      )
    : await builtinJson("/api/mv/url", { id, r });
  const data = asRecord(record?.data);
  const playUrl = asString(data?.url);
  if (!playUrl) throw new Error("MV 地址不可用(内置源受网易反爬限制,建议自部署源)");
  return playUrl;
}

// ── 电台 / 播客(端点对齐 SPlayer src/api/radio.ts;节目按 formatSongsList 取 mainTrackId)──

/** 电台推荐(/dj/recommend)。external 可用;built-in 受限降级。 */
export async function getNeteaseRadioRecommend(
  source: MusicSourceDescriptor
): Promise<MusicSongListSummary[]> {
  try {
    const record = isExternal(source)
      ? asRecord(
          await getJson(`${cleanBaseUrl(source.baseUrl)}/dj/recommend`, headersFor(source))
        )
      : await builtinJson("/api/djradio/recommend", {});
    if (asNumber(record?.code) === -462) return [];
    const rawList = Array.isArray(record?.djRadios)
      ? record?.djRadios
      : Array.isArray(record?.data)
        ? record?.data
        : [];
    return (rawList ?? [])
      .map((item): MusicSongListSummary | null => {
        const row = asRecord(item);
        const id = asString(row?.id);
        const name = asString(row?.name);
        if (!id || !name) return null;
        return {
          id,
          name,
          source: "wy",
          pic: asString(row?.picUrl),
          author: asString(asRecord(row?.dj)?.nickname),
          desc: asString(row?.rcmdtext) || asString(row?.desc),
          total: asNumber(row?.programCount) ?? undefined,
        };
      })
      .filter((item): item is MusicSongListSummary => !!item);
  } catch {
    return [];
  }
}

/** 电台全部节目(/dj/program?rid=) → 可播放歌曲(id 取 mainTrackId/mainSong.id,对齐 SPlayer formatSongsList)。 */
export async function getNeteaseRadioPrograms(
  source: MusicSourceDescriptor,
  rid: string,
  limit = 100
): Promise<MusicSong[]> {
  const record = isExternal(source)
    ? asRecord(
        await getJson(
          `${cleanBaseUrl(source.baseUrl)}/dj/program?rid=${encodeURIComponent(rid)}&limit=${limit}`,
          headersFor(source)
        )
      )
    : await builtinJson("/api/dj/program", { rid, limit, offset: 0, asc: false });
  if (asNumber(record?.code) === -462) return [];
  const programs = Array.isArray(record?.programs) ? record?.programs : [];
  return (programs ?? [])
    .map((item): MusicSong | null => {
      const row = asRecord(item);
      if (!row) return null;
      // 播放 id：mainTrackId / mainSong.id（对齐 SPlayer：radio 类型用 dj.id 取 song/url）。
      const playId =
        asString(row.mainTrackId) || asString(asRecord(row.mainSong)?.id) || asString(row.id);
      const name = asString(row.name);
      if (!playId || !name) return null;
      const durationMs = asNumber(row.duration);
      return {
        id: playId,
        sourceId: source.id,
        sourceName: source.name,
        title: name,
        artist: asString(asRecord(row.dj)?.brand) || asString(asRecord(row.dj)?.nickname) || "播客",
        cover: asString(row.coverUrl) || asString(asRecord(row.mainSong)?.picUrl),
        durationSec: durationMs ? Math.round(durationMs / 1000) : undefined,
        platform: "wy",
        songmid: playId,
        raw: row,
      };
    })
    .filter((item): item is MusicSong => !!item);
}

// ───────────────────────── 歌手 / 专辑真接口（批 R1）─────────────────────────
// 端点对齐 SPlayer src/api/{artist,album,search,rec}.ts + CyreneMusic artistService。
// external 自部署 NCM 完整可用；builtin 直连基本被 -462 反爬挡 → 抛 NeteaseAntiBotError。

/** 歌手广场/搜索用的轻量歌手卡。 */
export interface NeteaseArtist {
  id: string;
  name: string;
  cover?: string;
  alias?: string[];
}

/** 歌手详情聚合（头部资料 + 热门歌曲）。 */
export interface NeteaseArtistDetail {
  artist: {
    id: string;
    name: string;
    cover?: string;
    briefDesc?: string;
    musicSize?: number;
    albumSize?: number;
    mvSize?: number;
  };
  songs: MusicSong[];
}

function normalizeArtistCard(input: unknown): NeteaseArtist | null {
  const row = asRecord(input);
  const id = asString(row?.id);
  const name = asString(row?.name);
  if (!id || !name) return null;
  return {
    id,
    name,
    cover: asString(row?.picUrl) || asString(row?.img1v1Url) || asString(row?.cover),
    alias: Array.isArray(row?.alias)
      ? row?.alias.map((a) => asString(a)).filter((a): a is string => !!a)
      : undefined,
  };
}

/**
 * 歌手详情 + 热门歌曲。external `/artists?id=`（热门50首 + artist 资料），
 * builtin `/api/v1/artist/{id}`（多半 -462）。
 */
export async function getNeteaseArtist(
  source: MusicSourceDescriptor,
  id: string
): Promise<NeteaseArtistDetail> {
  // builtin：走 Rust weapi（绕 -462）；external：自部署 NCM REST；Rust 不可用回退直连。
  let record: Record<string, unknown> | undefined;
  if (isExternal(source)) {
    record = asRecord(
      await getJson(
        `${cleanBaseUrl(source.baseUrl)}/artists?id=${encodeURIComponent(id)}`,
        headersFor(source)
      )
    );
  } else {
    record = await builtinJson(`/api/v1/artist/${encodeURIComponent(id)}`, {});
  }
  assertNotAntiBot(record);
  const artist = asRecord(record?.artist) ?? {};
  const rawSongs = Array.isArray(record?.hotSongs)
    ? record?.hotSongs
    : Array.isArray(record?.songs)
      ? record?.songs
      : [];
  return {
    artist: {
      id: asString(artist.id) || id,
      name: asString(artist.name) || "未知歌手",
      cover: asString(artist.picUrl) || asString(artist.img1v1Url) || asString(artist.cover),
      briefDesc: asString(artist.briefDesc) || undefined,
      musicSize: asNumber(artist.musicSize) ?? undefined,
      albumSize: asNumber(artist.albumSize) ?? undefined,
      mvSize: asNumber(artist.mvSize) ?? undefined,
    },
    songs: ((rawSongs as unknown[]) ?? [])
      .map((item) => normalizeNeteaseSong(source, item))
      .filter((item): item is MusicSong => !!item),
  };
}

/** 歌手专辑（/artist/album?id=）→ 复用 MusicSongListSummary 承载专辑卡。 */
export async function getNeteaseArtistAlbums(
  source: MusicSourceDescriptor,
  id: string,
  limit = 30
): Promise<MusicSongListSummary[]> {
  const record = isExternal(source)
    ? asRecord(
        await getJson(
          `${cleanBaseUrl(source.baseUrl)}/artist/album?id=${encodeURIComponent(id)}&limit=${limit}`,
          headersFor(source)
        )
      )
    : await builtinJson(`/api/artist/albums/${encodeURIComponent(id)}`, { limit });
  assertNotAntiBot(record);
  const rawList = Array.isArray(record?.hotAlbums)
    ? record?.hotAlbums
    : Array.isArray(record?.albums)
      ? record?.albums
      : [];
  return ((rawList as unknown[]) ?? [])
    .map((item): MusicSongListSummary | null => {
      const row = asRecord(item);
      const albumId = asString(row?.id);
      const name = asString(row?.name);
      if (!albumId || !name) return null;
      return {
        id: albumId,
        name,
        source: "wy",
        pic: asString(row?.picUrl) || asString(row?.coverImgUrl) || asString(row?.blurPicUrl),
        author: asString(asRecord(row?.artist)?.name),
        total: asNumber(row?.size) ?? undefined,
        updateFrequency: asString(row?.company) || undefined,
      };
    })
    .filter((item): item is MusicSongListSummary => !!item);
}

/** 歌手分类列表（/artist/list）。type -1全部/1男/2女/3乐队；area -1/7华语/96欧美/8日本/16韩国/0其他。 */
export async function getNeteaseArtistList(
  source: MusicSourceDescriptor,
  options: { type?: number; area?: number; initial?: number | string; limit?: number; offset?: number } = {}
): Promise<NeteaseArtist[]> {
  const { type = -1, area = -1, initial = -1, limit = 60, offset = 0 } = options;
  if (!isExternal(source)) {
    // builtin 直连无匿名 /artist/list（-462），直接抛哨兵交 UI 降级。
    throw new NeteaseAntiBotError();
  }
  const url =
    `${cleanBaseUrl(source.baseUrl)}/artist/list?type=${type}&area=${area}` +
    `&initial=${encodeURIComponent(String(initial))}&limit=${limit}&offset=${offset}`;
  const record = asRecord(await getJson(url, headersFor(source)));
  assertNotAntiBot(record);
  const rawList = Array.isArray(record?.artists) ? record?.artists : [];
  return ((rawList as unknown[]) ?? [])
    .map(normalizeArtistCard)
    .filter((item): item is NeteaseArtist => !!item);
}

/** 热门歌手（/top/artists）。 */
export async function getNeteaseTopArtists(
  source: MusicSourceDescriptor,
  limit = 60
): Promise<NeteaseArtist[]> {
  if (!isExternal(source)) throw new NeteaseAntiBotError();
  const record = asRecord(
    await getJson(`${cleanBaseUrl(source.baseUrl)}/top/artists?limit=${limit}`, headersFor(source))
  );
  assertNotAntiBot(record);
  const rawList = Array.isArray(record?.artists) ? record?.artists : [];
  return ((rawList as unknown[]) ?? [])
    .map(normalizeArtistCard)
    .filter((item): item is NeteaseArtist => !!item);
}

/** 搜索歌手（cloudsearch type=100）。external 可用；builtin -462 → 抛哨兵。 */
export async function searchNeteaseArtists(
  source: MusicSourceDescriptor,
  keyword: string,
  limit = 30
): Promise<NeteaseArtist[]> {
  // builtin 走 weapi 加密 /api/cloudsearch/pc（明文 /api/search/get 已被反爬退化）。
  const record = isExternal(source)
    ? asRecord(
        await getJson(
          `${cleanBaseUrl(source.baseUrl)}/cloudsearch?keywords=${encodeURIComponent(
            keyword
          )}&type=100&limit=${limit}`,
          headersFor(source)
        )
      )
    : await builtinJson("/api/cloudsearch/pc", { s: keyword, type: 100, limit, total: true });
  assertNotAntiBot(record);
  const result = asRecord(record?.result);
  const rawList = Array.isArray(result?.artists) ? result?.artists : [];
  return ((rawList as unknown[]) ?? [])
    .map(normalizeArtistCard)
    .filter((item): item is NeteaseArtist => !!item);
}

/** 专辑详情（/album?id=）→ 专辑资料 + 曲目。 */
export interface NeteaseAlbumDetail {
  album: {
    id: string;
    name: string;
    cover?: string;
    artist?: string;
    desc?: string;
    publishTime?: number;
  };
  songs: MusicSong[];
}

export async function getNeteaseAlbum(
  source: MusicSourceDescriptor,
  id: string
): Promise<NeteaseAlbumDetail> {
  const record = isExternal(source)
    ? asRecord(
        await getJson(`${cleanBaseUrl(source.baseUrl)}/album?id=${encodeURIComponent(id)}`, headersFor(source))
      )
    : await builtinJson(`/api/v1/album/${encodeURIComponent(id)}`, {});
  assertNotAntiBot(record);
  const album = asRecord(record?.album) ?? {};
  const rawSongs = Array.isArray(record?.songs) ? record?.songs : [];
  return {
    album: {
      id: asString(album.id) || id,
      name: asString(album.name) || "未知专辑",
      cover: asString(album.picUrl) || asString(album.coverImgUrl) || asString(album.blurPicUrl),
      artist: asString(asRecord(album.artist)?.name),
      desc: asString(album.description) || asString(album.briefDesc) || undefined,
      publishTime: asNumber(album.publishTime) ?? undefined,
    },
    songs: ((rawSongs as unknown[]) ?? [])
      .map((item) => normalizeNeteaseSong(source, item))
      .filter((item): item is MusicSong => !!item),
  };
}

/** 按歌手名解析真歌手 id（用于派生歌手名 → 真歌手页跳转）。 */
export async function resolveNeteaseArtistId(
  source: MusicSourceDescriptor,
  name: string
): Promise<string | null> {
  if (!name.trim()) return null;
  try {
    const list = await searchNeteaseArtists(source, name, 1);
    return list[0]?.id ?? null;
  } catch {
    return null;
  }
}

/**
 * 热搜榜（对齐 SPlayer search.ts searchHot → /search/hot/detail）。
 * external 走 NCM，builtin 走 /api/search/hot（匿名可用，含 searchWord 列表）。
 * 返回关键词数组，供搜索面板「热门搜索」展示——替代自造推荐打分。
 */
export async function getNeteaseHotSearch(
  source: MusicSourceDescriptor,
  limit = 10
): Promise<string[]> {
  try {
    const url = isExternal(source)
      ? `${cleanBaseUrl(source.baseUrl)}/search/hot/detail`
      : `${NETEASE_BASE}/api/search/hot`;
    const record = asRecord(await getJson(url, headersFor(source)));
    if (asNumber(record?.code) === -462) return [];
    // external /search/hot/detail → {data:[{searchWord}]}；builtin /api/search/hot → {result:{hots:[{first}]}}
    const external = Array.isArray(record?.data) ? record?.data : [];
    const builtin = Array.isArray(asRecord(record?.result)?.hots)
      ? asRecord(record?.result)?.hots
      : [];
    const rows = external.length > 0 ? external : (builtin ?? []);
    return ((rows as unknown[]) ?? [])
      .map((item) => {
        const row = asRecord(item);
        return asString(row?.searchWord) || asString(row?.first) || asString(row?.keyword);
      })
      .filter((word): word is string => !!word)
      .slice(0, limit);
  } catch {
    return [];
  }
}

// ───────────────────────── 发现页/搜索/详情补全接口（批 R2）─────────────────────────
// NCM enhanced 路由：external base + 以下路由；能直连的给 builtin 回退。
// 列表类失败返回空数组/空串；纯登录态接口（recommend/songs、personal_fm、like）本批不实现。

/** 专辑/歌单卡通用归一（多路 fallback 取 id/name/pic/author）。source=wy。 */
function normalizeListCard(
  source: MusicSourceDescriptor,
  input: unknown
): MusicSongListSummary | null {
  const row = asRecord(input);
  const id = asString(row?.id);
  const name = asString(row?.name);
  if (!id || !name) return null;
  return {
    id,
    name,
    source: "wy",
    sourceId: source.id,
    pic:
      asString(row?.picUrl) ||
      asString(row?.coverImgUrl) ||
      asString(row?.cover) ||
      asString(row?.blurPicUrl) ||
      asString(row?.coverUrl),
    author:
      asString(asRecord(row?.artist)?.name) ||
      asString(asRecord(row?.creator)?.nickname) ||
      asString(asRecord(row?.dj)?.nickname),
    desc: asString(row?.description) || asString(row?.rcmdtext) || asString(row?.copywriter) || undefined,
    playCount: asNumber(row?.playCount) ?? undefined,
    total: asNumber(row?.trackCount) ?? asNumber(row?.size) ?? asNumber(row?.programCount) ?? undefined,
  };
}

/** 搜索建议关键词（/search/suggest?type=mobile → result.allMatch[].keyword）。搜索框自动补全。失败空数组。 */
export async function getNeteaseSearchSuggest(
  source: MusicSourceDescriptor,
  keyword: string
): Promise<string[]> {
  if (!keyword.trim()) return [];
  try {
    let record: Record<string, unknown> | undefined;
    if (isExternal(source)) {
      record = asRecord(
        await getJson(
          `${cleanBaseUrl(source.baseUrl)}/search/suggest?keywords=${encodeURIComponent(
            keyword
          )}&type=mobile`,
          headersFor(source)
        )
      );
    } else {
      record = asRecord(await weapiPost("search/suggest/keyword", { s: keyword }));
    }
    if (asNumber(record?.code) === -462) return [];
    const result = asRecord(record?.result);
    const allMatch = Array.isArray(result?.allMatch) ? result?.allMatch : [];
    return ((allMatch as unknown[]) ?? [])
      .map((item) => asString(asRecord(item)?.keyword))
      .filter((word): word is string => !!word);
  } catch {
    return [];
  }
}

/** 搜索框默认关键词（/search/default → data.showKeyword）。失败空串。 */
export async function getNeteaseDefaultKeyword(source: MusicSourceDescriptor): Promise<string> {
  if (!isExternal(source)) return "";
  try {
    const record = asRecord(
      await getJson(`${cleanBaseUrl(source.baseUrl)}/search/default`, headersFor(source))
    );
    const data = asRecord(record?.data);
    return asString(data?.showKeyword) || asString(data?.realkeyword) || "";
  } catch {
    return "";
  }
}

/** 排行榜详情（/toplist/detail → list[]，含 tracks 摘要）→ 歌单卡。失败空。 */
export async function getNeteaseToplistDetail(
  source: MusicSourceDescriptor
): Promise<MusicSongListSummary[]> {
  if (!isExternal(source)) return [];
  try {
    const record = asRecord(
      await getJson(`${cleanBaseUrl(source.baseUrl)}/toplist/detail`, headersFor(source))
    );
    if (asNumber(record?.code) === -462) return [];
    const rawList = Array.isArray(record?.list) ? record?.list : [];
    return ((rawList as unknown[]) ?? [])
      .map((item) => normalizeListCard(source, item))
      .filter((item): item is MusicSongListSummary => !!item);
  } catch {
    return [];
  }
}

/** 歌单广场（/top/playlist?cat=&order=hot → playlists[]）。返回分页信息。 */
export async function getNeteaseTopPlaylists(
  source: MusicSourceDescriptor,
  options: { cat?: string; limit?: number; offset?: number; order?: string } = {}
): Promise<{ list: MusicSongListSummary[]; total: number; hasMore: boolean }> {
  const { cat = "全部", limit = 30, offset = 0, order = "hot" } = options;
  if (!isExternal(source)) return { list: [], total: 0, hasMore: false };
  try {
    const record = asRecord(
      await getJson(
        `${cleanBaseUrl(source.baseUrl)}/top/playlist?cat=${encodeURIComponent(
          cat
        )}&limit=${limit}&offset=${offset}&order=${encodeURIComponent(order)}`,
        headersFor(source)
      )
    );
    if (asNumber(record?.code) === -462) return { list: [], total: 0, hasMore: false };
    const rawList = Array.isArray(record?.playlists) ? record?.playlists : [];
    const list = ((rawList as unknown[]) ?? [])
      .map((item) => normalizeListCard(source, item))
      .filter((item): item is MusicSongListSummary => !!item);
    const total = asNumber(record?.total) ?? list.length;
    const hasMore = record?.more === true || offset + list.length < total;
    return { list, total, hasMore };
  } catch {
    return { list: [], total: 0, hasMore: false };
  }
}

/** 精品歌单（/top/playlist/highquality → playlists[]）。失败空。 */
export async function getNeteaseHighqualityPlaylists(
  source: MusicSourceDescriptor,
  options: { cat?: string; limit?: number } = {}
): Promise<MusicSongListSummary[]> {
  const { cat = "全部", limit = 30 } = options;
  if (!isExternal(source)) return [];
  try {
    const record = asRecord(
      await getJson(
        `${cleanBaseUrl(source.baseUrl)}/top/playlist/highquality?cat=${encodeURIComponent(
          cat
        )}&limit=${limit}`,
        headersFor(source)
      )
    );
    if (asNumber(record?.code) === -462) return [];
    const rawList = Array.isArray(record?.playlists) ? record?.playlists : [];
    return ((rawList as unknown[]) ?? [])
      .map((item) => normalizeListCard(source, item))
      .filter((item): item is MusicSongListSummary => !!item);
  } catch {
    return [];
  }
}

/** 歌单分类标签（/playlist/catlist → sub[].name + categories）。失败空。 */
export async function getNeteasePlaylistCatlist(
  source: MusicSourceDescriptor
): Promise<{ name: string }[]> {
  if (!isExternal(source)) return [];
  try {
    const record = asRecord(
      await getJson(`${cleanBaseUrl(source.baseUrl)}/playlist/catlist`, headersFor(source))
    );
    if (asNumber(record?.code) === -462) return [];
    const sub = Array.isArray(record?.sub) ? record?.sub : [];
    return ((sub as unknown[]) ?? [])
      .map((item) => asString(asRecord(item)?.name))
      .filter((name): name is string => !!name)
      .map((name) => ({ name }));
  } catch {
    return [];
  }
}

/** 热门歌单标签（/playlist/hot → tags[].name）。失败空。 */
export async function getNeteaseHotPlaylistTags(source: MusicSourceDescriptor): Promise<string[]> {
  if (!isExternal(source)) return [];
  try {
    const record = asRecord(
      await getJson(`${cleanBaseUrl(source.baseUrl)}/playlist/hot`, headersFor(source))
    );
    if (asNumber(record?.code) === -462) return [];
    const tags = Array.isArray(record?.tags) ? record?.tags : [];
    return ((tags as unknown[]) ?? [])
      .map((item) => asString(asRecord(item)?.name))
      .filter((name): name is string => !!name);
  } catch {
    return [];
  }
}

/** 新碟上架（/album/new?area=ALL → albums[]）→ 专辑卡。失败空。 */
export async function getNeteaseNewAlbums(
  source: MusicSourceDescriptor,
  options: { area?: string; limit?: number; offset?: number } = {}
): Promise<MusicSongListSummary[]> {
  const { area = "ALL", limit = 30, offset = 0 } = options;
  if (!isExternal(source)) return [];
  try {
    const record = asRecord(
      await getJson(
        `${cleanBaseUrl(source.baseUrl)}/album/new?area=${encodeURIComponent(
          area
        )}&limit=${limit}&offset=${offset}`,
        headersFor(source)
      )
    );
    if (asNumber(record?.code) === -462) return [];
    const rawList = Array.isArray(record?.albums) ? record?.albums : [];
    return ((rawList as unknown[]) ?? [])
      .map((item) => normalizeListCard(source, item))
      .filter((item): item is MusicSongListSummary => !!item);
  } catch {
    return [];
  }
}

/** 最新专辑（/album/newest → albums[]）。失败空。 */
export async function getNeteaseNewestAlbums(
  source: MusicSourceDescriptor
): Promise<MusicSongListSummary[]> {
  if (!isExternal(source)) return [];
  try {
    const record = asRecord(
      await getJson(`${cleanBaseUrl(source.baseUrl)}/album/newest`, headersFor(source))
    );
    if (asNumber(record?.code) === -462) return [];
    const rawList = Array.isArray(record?.albums) ? record?.albums : [];
    return ((rawList as unknown[]) ?? [])
      .map((item) => normalizeListCard(source, item))
      .filter((item): item is MusicSongListSummary => !!item);
  } catch {
    return [];
  }
}

/** 专辑榜（/top/album → monthData[] 或 albums[]）。失败空。 */
export async function getNeteaseTopAlbums(
  source: MusicSourceDescriptor,
  options: { area?: string; type?: string; limit?: number } = {}
): Promise<MusicSongListSummary[]> {
  const { area = "ALL", type = "new", limit = 50 } = options;
  if (!isExternal(source)) return [];
  try {
    const record = asRecord(
      await getJson(
        `${cleanBaseUrl(source.baseUrl)}/top/album?area=${encodeURIComponent(
          area
        )}&type=${encodeURIComponent(type)}&limit=${limit}`,
        headersFor(source)
      )
    );
    if (asNumber(record?.code) === -462) return [];
    const rawList = Array.isArray(record?.monthData)
      ? record?.monthData
      : Array.isArray(record?.albums)
        ? record?.albums
        : [];
    return ((rawList as unknown[]) ?? [])
      .map((item) => normalizeListCard(source, item))
      .filter((item): item is MusicSongListSummary => !!item);
  } catch {
    return [];
  }
}

/** 歌手热门50首（/artist/top/song?id= → songs[]）。失败空。 */
export async function getNeteaseArtistTopSongs(
  source: MusicSourceDescriptor,
  id: string
): Promise<MusicSong[]> {
  if (!isExternal(source)) return [];
  try {
    const record = asRecord(
      await getJson(
        `${cleanBaseUrl(source.baseUrl)}/artist/top/song?id=${encodeURIComponent(id)}`,
        headersFor(source)
      )
    );
    if (asNumber(record?.code) === -462) return [];
    const rawList = Array.isArray(record?.songs) ? record?.songs : [];
    return ((rawList as unknown[]) ?? [])
      .map((item) => normalizeNeteaseSong(source, item))
      .filter((item): item is MusicSong => !!item);
  } catch {
    return [];
  }
}

/** 歌手全部歌曲（/artist/songs?id=&order=hot → songs[]）。返回分页信息。 */
export async function getNeteaseArtistAllSongs(
  source: MusicSourceDescriptor,
  id: string,
  options: { order?: string; limit?: number; offset?: number } = {}
): Promise<{ list: MusicSong[]; total: number; hasMore: boolean }> {
  const { order = "hot", limit = 50, offset = 0 } = options;
  if (!isExternal(source)) return { list: [], total: 0, hasMore: false };
  try {
    const record = asRecord(
      await getJson(
        `${cleanBaseUrl(source.baseUrl)}/artist/songs?id=${encodeURIComponent(
          id
        )}&order=${encodeURIComponent(order)}&limit=${limit}&offset=${offset}`,
        headersFor(source)
      )
    );
    if (asNumber(record?.code) === -462) return { list: [], total: 0, hasMore: false };
    const rawList = Array.isArray(record?.songs) ? record?.songs : [];
    const list = ((rawList as unknown[]) ?? [])
      .map((item) => normalizeNeteaseSong(source, item))
      .filter((item): item is MusicSong => !!item);
    const total = asNumber(record?.total) ?? list.length;
    const hasMore = record?.more === true || offset + list.length < total;
    return { list, total, hasMore };
  } catch {
    return { list: [], total: 0, hasMore: false };
  }
}

/** 相似歌手（/simi/artist?id= → artists[]）。失败空。 */
export async function getNeteaseSimiArtists(
  source: MusicSourceDescriptor,
  id: string
): Promise<NeteaseArtist[]> {
  if (!isExternal(source)) return [];
  try {
    const record = asRecord(
      await getJson(
        `${cleanBaseUrl(source.baseUrl)}/simi/artist?id=${encodeURIComponent(id)}`,
        headersFor(source)
      )
    );
    if (asNumber(record?.code) === -462) return [];
    const rawList = Array.isArray(record?.artists) ? record?.artists : [];
    return ((rawList as unknown[]) ?? [])
      .map(normalizeArtistCard)
      .filter((item): item is NeteaseArtist => !!item);
  } catch {
    return [];
  }
}

/** 歌手简介（/artist/desc?id= → briefDesc + introduction[]）。失败空。 */
export async function getNeteaseArtistDesc(
  source: MusicSourceDescriptor,
  id: string
): Promise<{ briefDesc: string; sections: { ti: string; txt: string }[] }> {
  const empty = { briefDesc: "", sections: [] as { ti: string; txt: string }[] };
  if (!isExternal(source)) return empty;
  try {
    const record = asRecord(
      await getJson(
        `${cleanBaseUrl(source.baseUrl)}/artist/desc?id=${encodeURIComponent(id)}`,
        headersFor(source)
      )
    );
    if (asNumber(record?.code) === -462) return empty;
    const intro = Array.isArray(record?.introduction) ? record?.introduction : [];
    const sections = ((intro as unknown[]) ?? [])
      .map((item) => {
        const row = asRecord(item);
        const ti = asString(row?.ti) || "";
        const txt = asString(row?.txt) || "";
        if (!txt) return null;
        return { ti, txt };
      })
      .filter((s): s is { ti: string; txt: string } => !!s);
    return { briefDesc: asString(record?.briefDesc) || "", sections };
  } catch {
    return empty;
  }
}

/** 批量歌曲详情补全（/song/detail?ids= 逗号拼接 → songs[]）。builtin weapi v3/song/detail。失败空。 */
export async function getNeteaseSongDetail(
  source: MusicSourceDescriptor,
  ids: string[]
): Promise<MusicSong[]> {
  if (!ids.length) return [];
  try {
    let record: Record<string, unknown> | undefined;
    if (isExternal(source)) {
      record = asRecord(
        await getJson(
          `${cleanBaseUrl(source.baseUrl)}/song/detail?ids=${encodeURIComponent(ids.join(","))}`,
          headersFor(source)
        )
      );
    } else {
      record = asRecord(
        await weapiPost("v3/song/detail", {
          // 源码 song_detail.js 的 c 用数字 id（[{"id":123}]）；过滤非数字防 NaN。
          c: JSON.stringify(
            ids
              .map((id) => Number(id))
              .filter((id) => Number.isFinite(id))
              .map((id) => ({ id }))
          ),
        })
      );
    }
    if (asNumber(record?.code) === -462) return [];
    const rawList = Array.isArray(record?.songs) ? record?.songs : [];
    return ((rawList as unknown[]) ?? [])
      .map((item) => normalizeNeteaseSong(source, item))
      .filter((item): item is MusicSong => !!item);
  } catch {
    return [];
  }
}

/** 歌曲百科（/song/wiki/summary?id= → data.blocks[]，尽力解析文案）。失败空 blocks。 */
export async function getNeteaseSongWiki(
  source: MusicSourceDescriptor,
  id: string
): Promise<{ blocks: { title?: string; text: string }[] }> {
  const empty = { blocks: [] as { title?: string; text: string }[] };
  if (!isExternal(source)) return empty;
  try {
    const record = asRecord(
      await getJson(
        `${cleanBaseUrl(source.baseUrl)}/song/wiki/summary?id=${encodeURIComponent(id)}`,
        headersFor(source)
      )
    );
    if (asNumber(record?.code) === -462) return empty;
    const data = asRecord(record?.data);
    const rawBlocks = Array.isArray(data?.blocks) ? data?.blocks : [];
    const blocks: { title?: string; text: string }[] = [];
    for (const blk of (rawBlocks as unknown[]) ?? []) {
      const block = asRecord(blk);
      const title = asString(block?.uiElement && asRecord(block?.uiElement)?.mainTitle)
        ? asString(asRecord(asRecord(block?.uiElement)?.mainTitle)?.title)
        : asString(block?.showTitle);
      const creatives = Array.isArray(block?.creatives) ? block?.creatives : [];
      for (const cr of (creatives as unknown[]) ?? []) {
        const creative = asRecord(cr);
        const resources = Array.isArray(creative?.resources) ? creative?.resources : [];
        for (const rs of (resources as unknown[]) ?? []) {
          const res = asRecord(rs);
          const uiElement = asRecord(res?.uiElement);
          const text =
            asString(asRecord(uiElement?.textLinks)) ||
            asString(asRecord(uiElement?.description)?.description) ||
            asString(asRecord(uiElement?.mainTitle)?.title);
          if (text) blocks.push({ title: title || undefined, text });
        }
      }
    }
    return { blocks };
  } catch {
    return empty;
  }
}

/** 首页轮播图（/banner?type=0 → banners[]：pic/typeTitle/url）。失败空。 */
export interface NeteaseBanner {
  pic: string;
  url?: string;
  typeTitle?: string;
}

export async function getNeteaseBanners(
  source: MusicSourceDescriptor
): Promise<NeteaseBanner[]> {
  try {
    const record = isExternal(source)
      ? asRecord(await getJson(`${cleanBaseUrl(source.baseUrl)}/banner?type=0`, headersFor(source)))
      : await builtinJson("/api/v2/banner/get", { clientType: "pc" });
    if (asNumber(record?.code) === -462) return [];
    const banners = Array.isArray(record?.banners) ? record?.banners : [];
    return ((banners as unknown[]) ?? [])
      .map((item) => {
        const row = asRecord(item);
        const pic = asString(row?.pic) || asString(row?.imageUrl) || asString(row?.picUrl);
        if (!pic) return null;
        return {
          pic,
          url: asString(row?.url) || undefined,
          typeTitle: asString(row?.typeTitle) || undefined,
        };
      })
      .filter((b): b is NonNullable<typeof b> => !!b);
  } catch {
    return [];
  }
}

/** 发现页首屏分块（移动端 /homepage/block/page）。 */
export interface NeteaseHomepageBlock {
  id: string;
  title: string;
  playlists: MusicSongListSummary[];
}

/**
 * 发现页首屏分块（/homepage/block/page，移动端接口，深层嵌套）：
 * data.blocks[] → uiElement.subTitle.title 为块标题；creatives[] → resources[] 里
 * resourceType==="playlist" 的资源解析成歌单卡（id=resourceId、名/封面取 uiElement）。
 * 只保留含歌单的块。built-in 受 -462 反爬限制返回空；失败空。
 */
export async function getNeteaseHomepageBlocks(
  source: MusicSourceDescriptor
): Promise<NeteaseHomepageBlock[]> {
  const record = isExternal(source)
    ? asRecord(
        await getJson(
          `${cleanBaseUrl(source.baseUrl)}/homepage/block/page`,
          headersFor(source)
        ).catch(() => undefined)
      )
    : await builtinJson("/api/homepage/block/page", { refresh: false });
  if (!record || asNumber(record?.code) === -462) return [];
  const data = asRecord(record?.data);
  const blocks = Array.isArray(data?.blocks) ? data?.blocks : [];
  return ((blocks as unknown[]) ?? [])
    .map((item, blockIdx): NeteaseHomepageBlock | null => {
      const block = asRecord(item);
      if (!block) return null;
      const ui = asRecord(block.uiElement);
      const title =
        asString(asRecord(ui?.subTitle)?.title) ||
        asString(asRecord(ui?.mainTitle)?.title) ||
        "";
      const creatives = Array.isArray(block.creatives) ? block.creatives : [];
      const playlists: MusicSongListSummary[] = [];
      const seen = new Set<string>();
      for (const cr of (creatives as unknown[]) ?? []) {
        const creative = asRecord(cr);
        const resources = Array.isArray(creative?.resources) ? creative?.resources : [];
        for (const rs of (resources as unknown[]) ?? []) {
          const res = asRecord(rs);
          if (!res) continue;
          const type = asString(res.resourceType);
          if (type && type !== "playlist") continue;
          const id = asString(res.resourceId) || asString(asRecord(res.resourceExtInfo)?.id);
          if (!id || seen.has(id)) continue;
          const resUi = asRecord(res.uiElement);
          const name =
            asString(asRecord(resUi?.mainTitle)?.title) ||
            asString(asRecord(creative?.uiElement && asRecord(creative.uiElement)?.mainTitle)?.title);
          if (!name) continue;
          seen.add(id);
          playlists.push({
            id,
            name,
            source: "wy",
            sourceId: source.id,
            pic: asString(asRecord(resUi?.image)?.imageUrl) || asString(resUi?.imageUrl),
            playCount: asNumber(asRecord(resUi?.subTitle)?.title) ?? undefined,
          });
        }
      }
      if (playlists.length === 0) return null;
      return { id: asString(block.blockCode) || `block-${blockIdx}`, title: title || "推荐", playlists };
    })
    .filter((b): b is NeteaseHomepageBlock => !!b);
}

/** MV 详情（/mv/detail?mvid= → data）。失败抛错。 */
export async function getNeteaseMvDetail(
  source: MusicSourceDescriptor,
  id: string
): Promise<{
  id: string;
  name: string;
  cover?: string;
  artist?: string;
  desc?: string;
  playCount?: number;
  durationSec?: number;
}> {
  const record = isExternal(source)
    ? asRecord(
        await getJson(
          `${cleanBaseUrl(source.baseUrl)}/mv/detail?mvid=${encodeURIComponent(id)}`,
          headersFor(source)
        )
      )
    : await builtinJson("/api/mv/detail", { mvid: id });
  assertNotAntiBot(record);
  const data = asRecord(record?.data) ?? {};
  const durationMs = asNumber(data.duration);
  return {
    id: asString(data.id) || id,
    name: asString(data.name) || "未知 MV",
    cover: asString(data.cover) || asString(data.coverUrl) || asString(data.picUrl),
    artist: asString(data.artistName) || (data ? pickMvArtist(data) : "") || undefined,
    desc: asString(data.desc) || undefined,
    playCount: asNumber(data.playCount) ?? undefined,
    durationSec: durationMs ? Math.round(durationMs / 1000) : undefined,
  };
}

/** 最新 MV（/mv/first?limit= → data[]）。失败空。 */
export async function getNeteaseFirstMv(
  source: MusicSourceDescriptor,
  options: { limit?: number } = {}
): Promise<NeteaseMv[]> {
  const { limit = 30 } = options;
  if (!isExternal(source)) return [];
  try {
    const record = asRecord(
      await getJson(`${cleanBaseUrl(source.baseUrl)}/mv/first?limit=${limit}`, headersFor(source))
    );
    if (asNumber(record?.code) === -462) return [];
    const rawList = Array.isArray(record?.data) ? record?.data : [];
    return ((rawList as unknown[]) ?? [])
      .map((item): NeteaseMv | null => {
        const row = asRecord(item);
        const id = asString(row?.id);
        const name = asString(row?.name);
        if (!id || !name) return null;
        const durationMs = asNumber(row?.duration);
        return {
          id,
          name,
          cover: asString(row?.picUrl) || asString(row?.cover) || asString(row?.imgurl),
          artist: row ? pickMvArtist(row) : "",
          playCount: asNumber(row?.playCount) ?? undefined,
          durationSec: durationMs ? Math.round(durationMs / 1000) : undefined,
        };
      })
      .filter((item): item is NeteaseMv => !!item);
  } catch {
    return [];
  }
}

/** MV 排行（/top/mv?limit= → data[]）。失败空。 */
export async function getNeteaseTopMv(
  source: MusicSourceDescriptor,
  options: { limit?: number } = {}
): Promise<NeteaseMv[]> {
  const { limit = 30 } = options;
  if (!isExternal(source)) return [];
  try {
    const record = asRecord(
      await getJson(`${cleanBaseUrl(source.baseUrl)}/top/mv?limit=${limit}`, headersFor(source))
    );
    if (asNumber(record?.code) === -462) return [];
    const rawList = Array.isArray(record?.data) ? record?.data : [];
    return ((rawList as unknown[]) ?? [])
      .map((item): NeteaseMv | null => {
        const row = asRecord(item);
        const id = asString(row?.id);
        const name = asString(row?.name);
        if (!id || !name) return null;
        const durationMs = asNumber(row?.duration);
        return {
          id,
          name,
          cover: asString(row?.picUrl) || asString(row?.cover) || asString(row?.imgurl),
          artist: row ? pickMvArtist(row) : "",
          playCount: asNumber(row?.playCount) ?? undefined,
          durationSec: durationMs ? Math.round(durationMs / 1000) : undefined,
        };
      })
      .filter((item): item is NeteaseMv => !!item);
  } catch {
    return [];
  }
}

/** 电台排行（/dj/toplist?type=new → toplist[]）→ 电台卡。失败空。 */
export async function getNeteaseDjToplist(
  source: MusicSourceDescriptor,
  options: { type?: string; limit?: number } = {}
): Promise<MusicSongListSummary[]> {
  const { type = "new", limit = 100 } = options;
  if (!isExternal(source)) return [];
  try {
    const record = asRecord(
      await getJson(
        `${cleanBaseUrl(source.baseUrl)}/dj/toplist?type=${encodeURIComponent(type)}&limit=${limit}`,
        headersFor(source)
      )
    );
    if (asNumber(record?.code) === -462) return [];
    const rawList = Array.isArray(record?.toplist) ? record?.toplist : [];
    return ((rawList as unknown[]) ?? [])
      .map((item) => normalizeListCard(source, item))
      .filter((item): item is MusicSongListSummary => !!item);
  } catch {
    return [];
  }
}

/** 热门电台（/dj/hot?limit= → djRadios[]）。失败空。 */
export async function getNeteaseDjHot(
  source: MusicSourceDescriptor,
  options: { limit?: number } = {}
): Promise<MusicSongListSummary[]> {
  const { limit = 30 } = options;
  if (!isExternal(source)) return [];
  try {
    const record = asRecord(
      await getJson(`${cleanBaseUrl(source.baseUrl)}/dj/hot?limit=${limit}`, headersFor(source))
    );
    if (asNumber(record?.code) === -462) return [];
    const rawList = Array.isArray(record?.djRadios) ? record?.djRadios : [];
    return ((rawList as unknown[]) ?? [])
      .map((item) => normalizeListCard(source, item))
      .filter((item): item is MusicSongListSummary => !!item);
  } catch {
    return [];
  }
}

/** 电台轮播图（/dj/banner → data[].pic）。失败空。 */
export async function getNeteaseDjBanner(
  source: MusicSourceDescriptor
): Promise<{ pic: string; url?: string }[]> {
  if (!isExternal(source)) return [];
  try {
    const record = asRecord(
      await getJson(`${cleanBaseUrl(source.baseUrl)}/dj/banner`, headersFor(source))
    );
    if (asNumber(record?.code) === -462) return [];
    const data = Array.isArray(record?.data) ? record?.data : [];
    return ((data as unknown[]) ?? [])
      .map((item) => {
        const row = asRecord(item);
        const pic = asString(row?.pic) || asString(row?.picUrl) || asString(row?.imageUrl);
        if (!pic) return null;
        return { pic, url: asString(row?.url) || undefined };
      })
      .filter((b): b is NonNullable<typeof b> => !!b);
  } catch {
    return [];
  }
}

/** 推荐电台节目（/personalized/djprogram → result[].program 取所属电台卡）。失败空。 */
export async function getNeteaseDjProgramRecommend(
  source: MusicSourceDescriptor
): Promise<MusicSongListSummary[]> {
  if (!isExternal(source)) return [];
  try {
    const record = asRecord(
      await getJson(`${cleanBaseUrl(source.baseUrl)}/personalized/djprogram`, headersFor(source))
    );
    if (asNumber(record?.code) === -462) return [];
    const rawList = Array.isArray(record?.result) ? record?.result : [];
    return ((rawList as unknown[]) ?? [])
      .map((item) => {
        const row = asRecord(item);
        const program = asRecord(row?.program) ?? row;
        // 取节目所属电台卡（radio 字段），无则退回 program 本身。
        const radio = asRecord(program?.radio) ?? program;
        return normalizeListCard(source, radio);
      })
      .filter((item): item is MusicSongListSummary => !!item);
  } catch {
    return [];
  }
}

/** 整轨非逐字歌词兜底（/lyric?id= → lrc.lyric）。builtin /api/song/lyric。失败空串。 */
export async function getNeteaseLyricPlain(
  source: MusicSourceDescriptor,
  id: string
): Promise<string> {
  try {
    // builtin 走 weapi 加密 /api/song/lyric（明文 GET 已被反爬退化，取不到歌词）。
    const record = isExternal(source)
      ? asRecord(await getJson(`${cleanBaseUrl(source.baseUrl)}/lyric?id=${encodeURIComponent(id)}`, headersFor(source)))
      : await builtinJson("/api/song/lyric", { id, tv: -1, lv: -1, rv: -1, kv: -1, _nmclfl: 1 });
    if (asNumber(record?.code) === -462) return "";
    return asString(asRecord(record?.lrc)?.lyric) || "";
  } catch {
    return "";
  }
}

/** 播放前可用性预检（/check/music?id=&br= → success 字段 / code===200）。失败 false。 */
export async function checkNeteaseMusicAvailable(
  source: MusicSourceDescriptor,
  id: string,
  br = 999000
): Promise<boolean> {
  if (!isExternal(source)) return false;
  try {
    const record = asRecord(
      await getJson(
        `${cleanBaseUrl(source.baseUrl)}/check/music?id=${encodeURIComponent(id)}&br=${br}`,
        headersFor(source)
      )
    );
    return record?.success === true || asNumber(record?.code) === 200;
  } catch {
    return false;
  }
}

/**
 * 302 直挂播放地址（/song/url/v1/302?id=&level=）。直接拼出 URL 字符串返回，
 * 不发请求——该地址服务端 302 重定向到真实音频，可直挂 <audio>。builtin 无此能力返回空串。
 */
export function getNeteaseSongUrl302(
  source: MusicSourceDescriptor,
  id: string,
  level = "exhigh"
): string {
  if (!isExternal(source)) return "";
  const base = cleanBaseUrl(source.baseUrl);
  if (!base) return "";
  return `${base}/song/url/v1/302?id=${encodeURIComponent(id)}&level=${encodeURIComponent(level)}`;
}

/** 灰曲换可播版本（/song/copyright/rcmd?id= → data.url）。失败 undefined。 */
export async function getNeteaseSongCopyrightRcmd(
  source: MusicSourceDescriptor,
  id: string
): Promise<string | undefined> {
  if (!isExternal(source)) return undefined;
  try {
    const record = asRecord(
      await getJson(
        `${cleanBaseUrl(source.baseUrl)}/song/copyright/rcmd?id=${encodeURIComponent(id)}`,
        headersFor(source)
      )
    );
    if (asNumber(record?.code) === -462) return undefined;
    const data = record?.data;
    const url = typeof data === "string" ? data : asString(asRecord(data)?.url);
    return url || asString(record?.url) || undefined;
  } catch {
    return undefined;
  }
}
