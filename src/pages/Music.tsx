import { appStorage } from "@/lib/appStorage";
import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import { useLocation, useNavigate } from "react-router-dom";
import { appAlert, appConfirm } from "@/components/AppDialog";
import {
  IconClose,
  IconSearch,
  IconSettings,
} from "@/components/Icon";
import {
  getMusicBoardsAggregated,
  getBoardSongsRouted,
  getSonglistsAggregated,
  getSonglistTagsAggregated,
  getSonglistDetailRouted,
  getHotSearchAggregated,
  getNeteaseAlbum,
  getNeteaseArtist,
  getNeteaseArtistAlbums,
  getNeteaseArtistDesc,
  getNeteaseArtistAllSongs,
  getNeteaseArtistTopSongs,
  getNeteaseSimiArtists,
  getNeteaseHotSearch,
  getNeteaseDefaultKeyword,
  getNeteaseSearchSuggest,
  getLxTipSearch,
  getLxAlbumSongs,
  getOmniDouyinSongs,
  searchLxArtist,
  getLxArtistDetail,
  getLxArtistSongs,
  getLxArtistAlbums,
  getNeteaseMvUrl,
  getNeteaseBanners,
  getNeteaseHomepageBlocks,
  getNeteaseNewSongRecommend,
  fetchNeteaseLyricByMatch,
  getNeteasePlaylistSongs,
  getNeteaseRadioPrograms,
  getNeteaseSimiSongs,
  isNeteaseAntiBotError,
  parseNeteasePlaylistInput,
  resolveNeteaseArtistId,
  isMusicPreviewError,
  musicSongKey,
  normalizeMusicPlatform,
  resolveMusicSource,
  resolveMusicSourceWithFallback,
  prefetchMusicSource,
  takePrefetchedSource,
  searchMusicSource,
  searchMusicSources,
  waitForUsableMusicAudio,
  type MusicDiscoveryBoard,
  type MusicHotSearchItem,
  type MusicPlatform,
  type MusicPlayMode,
  type MusicQuality,
  type MusicSong,
  type MusicSongListSummary,
  type MusicSongListTag,
  type MusicSourceDescriptor,
  type NeteaseMv,
  type NeteaseBanner,
  type NeteaseHomepageBlock,
} from "@/lib/music";
import { wrapImage, isTauri } from "@/lib/proxy";
import { getCoverColor } from "@/lib/music/coverColor";
import { useMusicDownloadStore } from "@/stores/musicDownload";
import { useMusicStore } from "@/stores/music";
import { type DrawerView, type LibraryTab, type MusicView, type ChartCard } from "./music/types";
import {
  dedupeSearchSongs,
  dedupeSongs,
  deriveView,
  mergeSongCandidates,
  mostCommonArtist,
  musicSearchKey,
  normalizeSongText,
} from "./music/utils";
import { parseLyric } from "./music/lyric/parse";
import {
  applyEqGains,
  ensureAudioGraph,
  resumeAudioGraph,
  setReplayGainEnabled,
  resetReplayGain,
} from "@/lib/music/audioGraph";
import {
  openDesktopLyric,
  closeDesktopLyric,
  isDesktopLyricOpen,
  pushDesktopLyricLine,
  pushDesktopLyricTime,
  pushDesktopLyricStyle,
} from "./music/desktopLyricBridge";
import { EmptyMusicState } from "./music/components/ui";
import { MusicSidebar } from "./music/components/MusicSidebar";
import { PlayerBar } from "./music/components/PlayerBar";
import { MusicDrawer } from "./music/components/MusicDrawer";
import { SourceDialog } from "./music/components/SourceDialog";
import { MvModal } from "./music/components/MvModal";
import { ImportPlaylistDialog } from "./music/components/ImportPlaylistDialog";
import { AddToPlaylistDialog } from "./music/components/AddToPlaylistDialog";
import { DiscoverView } from "./music/views/DiscoverView";
import { ToplistView } from "./music/views/ToplistView";
import { RecommendView } from "./music/views/RecommendView";
import { MvView, RadioView, ArtistsView, PlaylistSquareView, NewAlbumsView } from "./music/views/BrowseViews";
import { LocalView } from "./music/views/shared";
import { SonglistsView } from "./music/views/SonglistsView";
import { SearchView } from "./music/views/SearchView";
import { LibraryView } from "./music/views/LibraryView";
import { SourcesView } from "./music/views/SourcesView";
import { SonglistView } from "./music/views/SonglistView";
import { AlbumView } from "./music/views/AlbumView";
import { ArtistView } from "./music/views/ArtistView";
import { PlayerView } from "./music/views/PlayerView";

// LX 歌手详情是原始记录，按字段尽力取字符串/数字（避免引入 utils 的内部 helper）。
function asMusicString(value: unknown): string | undefined {
  return typeof value === "string" && value ? value : undefined;
}
function asMusicNumber(value: unknown): number | undefined {
  return typeof value === "number" && Number.isFinite(value) ? value : undefined;
}

export default function Music() {
  // 双 deck：两个真实 <audio>，用于真·重叠 crossfade（两首歌同时出声交叉淡变）。
  // deckEls[0/1] 由各自 callback ref 填充；activeDeckRef 指向当前"主"deck。
  // audioRef 是稳定代理对象，.current 始终返回活动 deck —— 使现有 ~40 处
  // audioRef.current 读取零改动（crossfade 关闭时全程只用活动 deck，行为同单元素）。
  const deckEls = useRef<Array<HTMLAudioElement | null>>([null, null]);
  const activeDeckRef = useRef(0);
  const crossfadingRef = useRef(false);
  const audioRef = useRef<{ current: HTMLAudioElement | null }>(
    Object.defineProperty({} as { current: HTMLAudioElement | null }, "current", {
      get() {
        return deckEls.current[activeDeckRef.current];
      },
      set() {
        /* 由 deck callback ref 管理，忽略外部赋值 */
      },
      enumerable: true,
    })
  ).current;
  const muteRestoreRef = useRef(0.8);
  const playRequestRef = useRef(0);
  const lastHistorySaveRef = useRef(0);
  const pendingAutoPlayRef = useRef(false);
  const searchCandidatesRef = useRef<Map<string, MusicSong[]>>(new Map());
  // 「全平台试听则自动下一首」相关：避免整队列都是试听时无限跳转
  const playByQueueOffsetRef = useRef<((offset: number) => Promise<void>) | null>(null);
  const previewSkipChainRef = useRef(0);
  const queueRef = useRef<MusicSong[]>([]);
  // crossfade（真·重叠过渡）：每条 deck 各一个音量淡变 RAF 句柄 + 本曲是否已触发过渡
  // + 最新参数镜像。重叠淡变直接动两个 <audio> 元素的 .volume（天然可叠加出声，
  // 无需 Web Audio 图，裸 CDN 直链也能重叠）。
  const deckFadeRafs = useRef<Array<number | null>>([null, null]);
  const fadeOutStartedRef = useRef(false);
  const crossfadeSecRef = useRef(0);
  const volumeRef = useRef(0.82);
  const currentSongRef = useRef<MusicSong | null>(null);
  // 跨源歌词兜底用的网易源镜像（避免把 extrasSource 塞进 playSong 依赖导致频繁重建）。
  const extrasSourceRef = useRef<MusicSourceDescriptor | null>(null);
  const location = useLocation();
  const navigate = useNavigate();
  const view = deriveView(location.pathname);
  const setView = useCallback(
    (next: MusicView) => {
      navigate(next === "discover" ? "/music" : `/music/${next}`);
    },
    [navigate]
  );
  const songlistParams = useMemo(() => {
    const match = location.pathname.match(
      /^\/music\/songlist\/([^/]+)\/([^/]+)/
    );
    return match
      ? {
          source: decodeURIComponent(match[1]),
          id: decodeURIComponent(match[2]),
        }
      : null;
  }, [location.pathname]);
  const albumParams = useMemo(() => {
    const match = location.pathname.match(/^\/music\/album\/([^/]+)/);
    if (!match) return null;
    const query = new URLSearchParams(location.search);
    const artist = query.get("artist") || "";
    // 真专辑 id（来自歌手页/搜索的真接口）；无 id 的旧入口走文本派生回退。
    const id = query.get("id") || "";
    // LX 源专辑路由：src=源 id、platform=平台、albumId=该平台专辑 id（走 getLxAlbumSongs）。
    const src = query.get("src") || "";
    const platform = query.get("platform") || "";
    return { name: decodeURIComponent(match[1]), artist, id, src, platform };
  }, [location.pathname, location.search]);
  const artistParams = useMemo(() => {
    const match = location.pathname.match(/^\/music\/artist\/([^/]+)/);
    if (!match) return null;
    // 真歌手 id（来自歌手广场/搜索/专辑的真接口）；无 id 的旧入口走搜索派生回退。
    const id = new URLSearchParams(location.search).get("id") || "";
    return { name: decodeURIComponent(match[1]), id };
  }, [location.pathname, location.search]);
  const [libraryTab, setLibraryTab] = useState<LibraryTab>("favorites");
  const [drawer, setDrawer] = useState<DrawerView>(null);
  const [keyword, setKeyword] = useState("");
  const [results, setResults] = useState<MusicSong[]>([]);
  const [page, setPage] = useState(1);
  const [hasMore, setHasMore] = useState(false);
  const [searching, setSearching] = useState(false);
  const [searchPanelOpen, setSearchPanelOpen] = useState(false);
  const [desktopLyricOn, setDesktopLyricOn] = useState(false);
  const [recentSearches, setRecentSearches] = useState<string[]>([]);
  const [recommendedKeywords, setRecommendedKeywords] = useState<string[]>([]);
  // 搜索实时联想（网易 /search/suggest）：输入时防抖拉取，展示在近期搜索之上。
  const [searchSuggestions, setSearchSuggestions] = useState<string[]>([]);
  // 网易默认搜索词（/search/default）：作搜索框 placeholder，回车直接搜它。
  const [defaultKeyword, setDefaultKeyword] = useState("");
  const searchBoxRef = useRef<HTMLDivElement>(null);
  const [discoveryLoading, setDiscoveryLoading] = useState(false);
  const [boardLoading, setBoardLoading] = useState(false);
  const [songlistLoading, setSonglistLoading] = useState(false);
  const [error, setError] = useState("");
  const [audioUrl, setAudioUrl] = useState("");
  const [isPlaying, setIsPlaying] = useState(false);
  const [isBuffering, setIsBuffering] = useState(false);
  const [resolving, setResolving] = useState(false);
  const [currentTime, setCurrentTime] = useState(0);
  const [duration, setDuration] = useState(0);
  const [lyricText, setLyricText] = useState("");
  const [tlyricText, setTlyricText] = useState("");
  const [yrcText, setYrcText] = useState("");
  const [romaText, setRomaText] = useState("");
  const [sourceDialogOpen, setSourceDialogOpen] = useState(false);
  // AB 循环（段落复读）：A/B 为秒数，null 表示未设。两点都设后播放到 B 自动跳回 A。
  const [abLoop, setAbLoop] = useState<{ a: number | null; b: number | null }>({ a: null, b: null });
  const abLoopRef = useRef<{ a: number | null; b: number | null }>({ a: null, b: null });
  const [mvPlay, setMvPlay] = useState<{ url: string; title: string } | null>(null);
  const [neteaseRecommend, setNeteaseRecommend] = useState<MusicSong[]>([]);
  const [importOpen, setImportOpen] = useState(false);
  const [importBusy, setImportBusy] = useState(false);
  const [boards, setBoards] = useState<MusicDiscoveryBoard[]>([]);
  const [selectedBoard, setSelectedBoard] = useState<MusicDiscoveryBoard | null>(null);
  const [boardSongs, setBoardSongs] = useState<MusicSong[]>([]);
  const [chartCards, setChartCards] = useState<ChartCard[]>([]);
  const [hotSearch, setHotSearch] = useState<MusicHotSearchItem[]>([]);
  const [songlists, setSonglists] = useState<MusicSongListSummary[]>([]);
  // 首页轮播图（网易 /banner）：仅网易源出数据，空数组时 DiscoverView 不渲染。
  const [banners, setBanners] = useState<NeteaseBanner[]>([]);
  // 发现页首屏分块（网易移动端 /homepage/block/page）：仅外部网易源出数据，空时不渲染。
  const [homepageBlocks, setHomepageBlocks] = useState<NeteaseHomepageBlock[]>([]);
  const [songTags, setSongTags] = useState<MusicSongListTag[]>([]);
  const [songSorts, setSongSorts] = useState<MusicSongListTag[]>([]);
  const [selectedTag, setSelectedTag] = useState("");
  const [selectedSort, setSelectedSort] = useState("hot");
  const [songlistKeyword, setSonglistKeyword] = useState("");
  const [songlistSearchResults, setSonglistSearchResults] = useState<
    MusicSongListSummary[] | null
  >(null);
  const [songlistSearching, setSonglistSearching] = useState(false);
  const [openedSonglist, setOpenedSonglist] = useState<MusicSongListSummary | null>(null);
  const [songlistDetailSongs, setSonglistDetailSongs] = useState<MusicSong[]>([]);
  const [songlistDetailLoading, setSonglistDetailLoading] = useState(false);
  const [relatedWorks, setRelatedWorks] = useState<MusicSong[]>([]);
  const [relatedArtist, setRelatedArtist] = useState("");
  const [albumSongs, setAlbumSongs] = useState<MusicSong[]>([]);
  const [albumLoading, setAlbumLoading] = useState(false);
  const [albumArtistWorks, setAlbumArtistWorks] = useState<MusicSong[]>([]);
  const [albumArtist, setAlbumArtist] = useState("");
  const [artistSongs, setArtistSongs] = useState<MusicSong[]>([]);
  const [artistAlbums, setArtistAlbums] = useState<
    Array<{
      id?: string;
      name: string;
      cover?: string;
      // LX 专辑卡：携带源 id + 平台，点进去走 getLxAlbumSongs 路由。
      lx?: { src: string; platform: MusicPlatform };
    }>
  >([]);
  const [artistSimilar, setArtistSimilar] = useState<
    Array<{ name: string; cover?: string; count: number; song: MusicSong }>
  >([]);
  const [artistMeta, setArtistMeta] = useState<{
    cover?: string;
    briefDesc?: string;
    musicSize?: number;
    albumSize?: number;
  } | null>(null);
  // 内置/无外部网易源时富接口受 -462 限制，页面降级为派生数据 + 提示。
  const [artistRestricted, setArtistRestricted] = useState(false);
  const [albumRestricted, setAlbumRestricted] = useState(false);
  const [albumMeta, setAlbumMeta] = useState<{
    cover?: string;
    desc?: string;
    publishTime?: number;
  } | null>(null);
  const [artistLoading, setArtistLoading] = useState(false);
  const [addToPlaylistSong, setAddToPlaylistSong] = useState<MusicSong | null>(null);
  const [newPlaylistName, setNewPlaylistName] = useState("");
  const [sleepRemaining, setSleepRemaining] = useState(0);
  const [coverColor, setCoverColor] = useState<{ accent: string; deep: string } | null>(null);

  const hydrate = useMusicStore((state) => state.hydrate);
  const sources = useMusicStore((state) => state.sources);
  const activeSourceId = useMusicStore((state) => state.activeSourceId);
  const setActiveSource = useMusicStore((state) => state.setActiveSource);
  const quality = useMusicStore((state) => state.quality);
  const setQuality = useMusicStore((state) => state.setQuality);
  const playMode = useMusicStore((state) => state.playMode);
  const setPlayMode = useMusicStore((state) => state.setPlayMode);
  const volume = useMusicStore((state) => state.volume);
  const setVolume = useMusicStore((state) => state.setVolume);
  const proxyEnabled = useMusicStore((state) => state.proxyEnabled);
  const setProxyEnabled = useMusicStore((state) => state.setProxyEnabled);
  const showSpectrum = useMusicStore((state) => state.showSpectrum);
  const setShowSpectrum = useMusicStore((state) => state.setShowSpectrum);
  const eqEnabled = useMusicStore((state) => state.eqEnabled);
  const setEqEnabled = useMusicStore((state) => state.setEqEnabled);
  const eqPreset = useMusicStore((state) => state.eqPreset);
  const setEqPreset = useMusicStore((state) => state.setEqPreset);
  const eqGains = useMusicStore((state) => state.eqGains);
  const setEqGain = useMusicStore((state) => state.setEqGain);
  const replayGainEnabled = useMusicStore((state) => state.replayGainEnabled);
  const setReplayGainEnabledStore = useMusicStore((state) => state.setReplayGainEnabled);
  const lyricShowTrans = useMusicStore((state) => state.lyricShowTrans);
  const setLyricShowTrans = useMusicStore((state) => state.setLyricShowTrans);
  const lyricShowRoma = useMusicStore((state) => state.lyricShowRoma);
  const setLyricShowRoma = useMusicStore((state) => state.setLyricShowRoma);
  const lyricFontScale = useMusicStore((state) => state.lyricFontScale);
  const setLyricFontScale = useMusicStore((state) => state.setLyricFontScale);
  const lyricOffsets = useMusicStore((state) => state.lyricOffsets);
  const setLyricOffset = useMusicStore((state) => state.setLyricOffset);
  const desktopLyricStyle = useMusicStore((state) => state.desktopLyricStyle);
  const setDesktopLyricStyle = useMusicStore((state) => state.setDesktopLyricStyle);
  const sleepTimerEndAt = useMusicStore((state) => state.sleepTimerEndAt);
  const setSleepTimerEndAt = useMusicStore((state) => state.setSleepTimerEndAt);
  const sleepAfterCurrent = useMusicStore((state) => state.sleepAfterCurrent);
  const setSleepAfterCurrent = useMusicStore((state) => state.setSleepAfterCurrent);
  const playbackRate = useMusicStore((state) => state.playbackRate);
  const setPlaybackRate = useMusicStore((state) => state.setPlaybackRate);
  const crossfadeSec = useMusicStore((state) => state.crossfadeSec);
  const setCrossfadeSec = useMusicStore((state) => state.setCrossfadeSec);
  const queue = useMusicStore((state) => state.queue);
  const setQueue = useMusicStore((state) => state.setQueue);
  const appendToQueue = useMusicStore((state) => state.appendToQueue);
  const removeFromQueue = useMusicStore((state) => state.removeFromQueue);
  const clearQueue = useMusicStore((state) => state.clearQueue);
  const currentSong = useMusicStore((state) => state.currentSong);
  const setCurrentSong = useMusicStore((state) => state.setCurrentSong);
  const favorites = useMusicStore((state) => state.favorites);
  const history = useMusicStore((state) => state.history);
  const playlists = useMusicStore((state) => state.playlists);
  const installSource = useMusicStore((state) => state.installSource);
  const uninstallSource = useMusicStore((state) => state.uninstallSource);
  const toggleSource = useMusicStore((state) => state.toggleSource);
  const updateSource = useMusicStore((state) => state.updateSource);
  const isFavorite = useMusicStore((state) => state.isFavorite);
  const toggleFavorite = useMusicStore((state) => state.toggleFavorite);
  const noteHistory = useMusicStore((state) => state.noteHistory);
  const clearHistory = useMusicStore((state) => state.clearHistory);
  const createPlaylist = useMusicStore((state) => state.createPlaylist);
  const updatePlaylist = useMusicStore((state) => state.updatePlaylist);
  const deletePlaylist = useMusicStore((state) => state.deletePlaylist);
  const addToPlaylist = useMusicStore((state) => state.addToPlaylist);
  const removeFromPlaylist = useMusicStore((state) => state.removeFromPlaylist);
  const clearPlaylist = useMusicStore((state) => state.clearPlaylist);
  const unblockEnabled = useMusicStore((state) => state.unblockEnabled);
  const unblockSources = useMusicStore((state) => state.unblockSources);
  const hydrateDownloads = useMusicDownloadStore((state) => state.hydrate);
  const enqueueDownload = useMusicDownloadStore((state) => state.enqueue);
  const downloadItems = useMusicDownloadStore((state) => state.items);
  const removeDownload = useMusicDownloadStore((state) => state.remove);
  const clearDownloads = useMusicDownloadStore((state) => state.clearFinished);

  useEffect(() => {
    hydrate();
    hydrateDownloads();
    // Load recent searches from appStorage
    const saved = appStorage.getItem("douytv:music-recent-searches");
    if (saved) {
      try {
        setRecentSearches(JSON.parse(saved));
      } catch {
        // ignore
      }
    }
  }, [hydrate]);

  const saveRecentSearch = useCallback((query: string) => {
    const trimmed = query.trim();
    if (!trimmed) return;
    setRecentSearches((prev) => {
      const updated = [trimmed, ...prev.filter((item) => item !== trimmed)].slice(0, 10);
      appStorage.setItem("douytv:music-recent-searches", JSON.stringify(updated));
      return updated;
    });
  }, []);

  const clearRecentSearches = useCallback(() => {
    setRecentSearches([]);
    appStorage.removeItem("douytv:music-recent-searches");
  }, []);

  useEffect(() => {
    volumeRef.current = volume;
    // 用户手动调音量时取消所有正在进行的淡变，活动 deck 直接落到目标音量。
    for (let i = 0; i < deckFadeRafs.current.length; i += 1) {
      const raf = deckFadeRafs.current[i];
      if (raf !== null) {
        cancelAnimationFrame(raf);
        deckFadeRafs.current[i] = null;
      }
    }
    if (audioRef.current) audioRef.current.volume = volume;
  }, [volume]);

  useEffect(() => {
    crossfadeSecRef.current = crossfadeSec;
  }, [crossfadeSec]);

  useEffect(() => {
    abLoopRef.current = abLoop;
  }, [abLoop]);

  // 音量淡变：在 durationSec 内把指定 deck 元素的 .volume 线性 ramp 到 target。
  // 直接动 <audio>.volume（两 deck 各一份，天然可叠加出声，不依赖 Web Audio 图 / CORS）。
  // 同一 deck 重复调用会取消上一次。deck 省略时取活动 deck。
  const fadeDeckVolume = useCallback(
    (deckIndex: number, target: number, durationSec: number, onDone?: () => void) => {
      const audio = deckEls.current[deckIndex];
      if (!audio) {
        onDone?.();
        return;
      }
      const prev = deckFadeRafs.current[deckIndex];
      if (prev !== null) {
        cancelAnimationFrame(prev);
        deckFadeRafs.current[deckIndex] = null;
      }
      const from = audio.volume;
      const clampedTarget = Math.min(1, Math.max(0, target));
      const ms = Math.max(1, durationSec * 1000);
      if (durationSec <= 0) {
        audio.volume = clampedTarget;
        onDone?.();
        return;
      }
      const start = performance.now();
      const step = (now: number) => {
        const t = Math.min(1, (now - start) / ms);
        const a = deckEls.current[deckIndex];
        if (!a) {
          deckFadeRafs.current[deckIndex] = null;
          onDone?.();
          return;
        }
        a.volume = from + (clampedTarget - from) * t;
        if (t < 1) {
          deckFadeRafs.current[deckIndex] = requestAnimationFrame(step);
        } else {
          deckFadeRafs.current[deckIndex] = null;
          onDone?.();
        }
      };
      deckFadeRafs.current[deckIndex] = requestAnimationFrame(step);
    },
    []
  );

  // 活动 deck 的音量淡变（保留 P1-2 单 deck 淡入语义：新曲从 0 淡入）。
  const fadeVolume = useCallback(
    (target: number, durationSec: number, onDone?: () => void) => {
      fadeDeckVolume(activeDeckRef.current, target, durationSec, onDone);
    },
    [fadeDeckVolume]
  );

  // 倍速(对齐 SPlayer setRate):playbackRate + preservesPitch 保持音高;切歌后也要复用。
  useEffect(() => {
    const audio = audioRef.current;
    if (!audio) return;
    audio.playbackRate = playbackRate;
    audio.preservesPitch = true;
  }, [playbackRate, audioUrl]);

  // 均衡器实时同步：启用时套当前增益，关闭时归零（不拆图，置零等效旁路）。
  useEffect(() => {
    applyEqGains(eqEnabled ? eqGains : eqGains.map(() => 0));
  }, [eqEnabled, eqGains]);

  // 响度均衡（ReplayGain）实时开关。图未建时此调用 no-op，建图时会按当前开关补启。
  useEffect(() => {
    setReplayGainEnabled(replayGainEnabled);
  }, [replayGainEnabled]);

  useEffect(() => {
    const audio = audioRef.current;
    if (!audio || !audioUrl || !pendingAutoPlayRef.current) return;
    let disposed = false;
    const tryPlay = () => {
      if (disposed || !pendingAutoPlayRef.current) return;
      void audio
        .play()
        .then(() => {
          pendingAutoPlayRef.current = false;
          setIsPlaying(true);
        })
        .catch(() => {
          setIsPlaying(false);
        });
    };
    tryPlay();
    audio.addEventListener("canplay", tryPlay);
    audio.addEventListener("canplaythrough", tryPlay);
    return () => {
      disposed = true;
      audio.removeEventListener("canplay", tryPlay);
      audio.removeEventListener("canplaythrough", tryPlay);
    };
  }, [audioUrl, currentSong]);

  const enabledSources = useMemo(
    () => sources.filter((source) => source.enabled),
    [sources]
  );

  // 灰曲解灰上下文：开关 + 启用的解灰源 + 全部启用源（用于挑外部网易 API 优先）。
  const unblockContext = useMemo(
    () => ({
      enabled: unblockEnabled,
      sources: unblockSources,
      allSources: enabledSources,
    }),
    [unblockEnabled, unblockSources, enabledSources]
  );

  const activeSource = useMemo(
    () => sources.find((source) => source.id === activeSourceId),
    [activeSourceId, sources]
  );

  const discoverySource = useMemo(() => {
    if (activeSource?.enabled && activeSource.kind === "lx-server") return activeSource;
    return enabledSources.find((source) => source.kind === "lx-server");
  }, [activeSource, enabledSources]);

  // 发现类页面是聚合的:有发现能力源就出数据。能力源 = LX Server / 网易 /
  // OmniParse(cyrene omni 模式有 /search+/toplists)。洛雪 runtime 只取直链,不算。
  const discoveryCapableSource = useMemo(
    () =>
      discoverySource ??
      enabledSources.find(
        (source) =>
          source.kind === "lx-server" ||
          source.kind === "musicsdk" ||
          source.kind === "netease-api" ||
          (source.kind === "cyrene-aggregate" &&
            source.cyreneMode === "omni" &&
            !!source.baseUrl)
      ),
    [discoverySource, enabledSources]
  );

  // 富页面(评论/相似/推荐)数据源：优先自部署网易源(反爬能力强)，否则内置网易源。
  const extrasSource = useMemo(() => {
    const netease = enabledSources.filter((source) => source.kind === "netease-api");
    return (
      netease.find((source) => source.neteaseMode === "external") ??
      netease[0] ??
      null
    );
  }, [enabledSources]);

  // 给 playSong 用的镜像 ref，避免把 extrasSource 塞进它的依赖导致频繁重建。
  useEffect(() => {
    extrasSourceRef.current = extrasSource;
  }, [extrasSource]);

  // 每日推荐:有网易源用 /personalized/newsong 填充(对齐 SPlayer 推荐;真·私人FM/每日歌曲需登录,匿名不可用)。
  const loadNeteaseRecommend = useCallback(async () => {
    if (!extrasSource) {
      setNeteaseRecommend([]);
      return;
    }
    try {
      setNeteaseRecommend(await getNeteaseNewSongRecommend(extrasSource, 30));
    } catch {
      setNeteaseRecommend([]);
    }
  }, [extrasSource]);

  useEffect(() => {
    if (view === "recommend") void loadNeteaseRecommend();
  }, [view, loadNeteaseRecommend]);

  // 首页轮播图（网易 /banner）：有网易源时取，无源/失败留空（DiscoverView 自行不渲染）。
  useEffect(() => {
    if (!extrasSource) {
      setBanners([]);
      return;
    }
    let cancelled = false;
    (async () => {
      try {
        const list = await getNeteaseBanners(extrasSource);
        if (!cancelled) setBanners(list);
      } catch {
        if (!cancelled) setBanners([]);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [extrasSource]);

  // 发现页首屏分块（网易移动端 /homepage/block/page）：仅外部自部署网易源可用，
  // 内置源受 -462 反爬限制返回空（不渲染）；失败留空。
  useEffect(() => {
    if (!extrasSource) {
      setHomepageBlocks([]);
      return;
    }
    let cancelled = false;
    (async () => {
      try {
        const blocks = await getNeteaseHomepageBlocks(extrasSource);
        if (!cancelled) setHomepageBlocks(blocks);
      } catch {
        if (!cancelled) setHomepageBlocks([]);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [extrasSource]);

  // 「网易热搜」改用真接口（/search/hot/detail，对齐 SPlayer searchHot）填充搜索面板推荐区。
  // 不再自造客户端打分引擎——照参考项目实现；无网易源时留空，由下方 LX 热门搜索兜底。
  useEffect(() => {
    if (!extrasSource) {
      setRecommendedKeywords([]);
      return;
    }
    let cancelled = false;
    (async () => {
      try {
        const words = await getNeteaseHotSearch(extrasSource, 8);
        if (!cancelled) setRecommendedKeywords(words);
      } catch {
        if (!cancelled) setRecommendedKeywords([]);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [extrasSource]);

  useEffect(() => {
    if (!searchPanelOpen) return;
    const closeOutside = (event: PointerEvent) => {
      if (!searchBoxRef.current?.contains(event.target as Node)) setSearchPanelOpen(false);
    };
    document.addEventListener("pointerdown", closeOutside, true);
    return () => document.removeEventListener("pointerdown", closeOutside, true);
  }, [searchPanelOpen]);

  // 搜索实时联想（对齐 SPlayer searchSuggest）：输入时防抖 300ms 调网易 /search/suggest。
  // 仅在搜索面板开启 + 有网易源时拉；空关键词清空。
  useEffect(() => {
    const q = keyword.trim();
    if ((!extrasSource && !discoverySource) || !searchPanelOpen || q.length < 1) {
      setSearchSuggestions([]);
      return;
    }
    let cancelled = false;
    const timer = window.setTimeout(async () => {
      // 网易 /search/suggest + LX tip 搜索合并，去重保序。
      const [neteaseRes, lxRes] = await Promise.allSettled([
        extrasSource ? getNeteaseSearchSuggest(extrasSource, q) : Promise.resolve([]),
        discoverySource ? getLxTipSearch(discoverySource, "wy", q) : Promise.resolve([]),
      ]);
      if (cancelled) return;
      const merged: string[] = [];
      const seen = new Set<string>();
      for (const res of [neteaseRes, lxRes]) {
        if (res.status !== "fulfilled") continue;
        for (const word of res.value) {
          const key = word.trim().toLowerCase();
          if (!key || seen.has(key)) continue;
          seen.add(key);
          merged.push(word);
        }
      }
      setSearchSuggestions(merged.slice(0, 10));
    }, 300);
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [keyword, extrasSource, discoverySource, searchPanelOpen]);

  // 搜索框默认词（网易 /search/default）：作为搜索框 placeholder 占位提示。
  useEffect(() => {
    if (!extrasSource) {
      setDefaultKeyword("");
      return;
    }
    let cancelled = false;
    (async () => {
      try {
        const word = await getNeteaseDefaultKeyword(extrasSource);
        if (!cancelled) setDefaultKeyword(word);
      } catch {
        if (!cancelled) setDefaultKeyword("");
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [extrasSource]);

  const lyricLines = useMemo(
    () => parseLyric({ lyric: lyricText, tlyric: tlyricText, yrc: yrcText, romalrc: romaText }),
    [lyricText, tlyricText, yrcText, romaText]
  );

  const activeLyricIndex = useMemo(() => {
    let index = -1;
    for (let i = 0; i < lyricLines.length; i += 1) {
      if (lyricLines[i].time <= currentTime) index = i;
      else break;
    }
    return index;
  }, [currentTime, lyricLines]);

  const currentCover = currentSong?.cover ? wrapImage(currentSong.cover) : undefined;

  // 封面取色 → 动态主题强调色（失败回退到默认 ember）。
  useEffect(() => {
    let cancelled = false;
    if (!currentCover) {
      setCoverColor(null);
      return;
    }
    void getCoverColor(currentCover).then((color) => {
      if (!cancelled) setCoverColor(color);
    });
    return () => {
      cancelled = true;
    };
  }, [currentCover]);
  const librarySongs = libraryTab === "favorites" ? favorites : history;
  // 每日推荐：LX 无 FM 接口，用收藏 + 历史 + 榜单聚合去重填充，等后端接入再替换。
  const recommendSongs = useMemo(
    () =>
      neteaseRecommend.length > 0
        ? neteaseRecommend
        : dedupeSongs([...favorites, ...history, ...boardSongs]).slice(0, 30),
    [neteaseRecommend, favorites, history, boardSongs]
  );

  const playSong = useCallback(
    async (song: MusicSong, contextSongs: MusicSong[] = [], autoChain = false) => {
      const baseQueue = dedupeSongs(contextSongs.length > 0 ? contextSongs : [song]);
      const searchKey = musicSearchKey(song);
      // 手动播放一首新歌时重置「连续试听跳过」计数；自动续播时保留，用于探底防死循环。
      if (!autoChain) previewSkipChainRef.current = 0;

      const knownCandidates = dedupeSongs([
        song,
        ...(searchCandidatesRef.current.get(searchKey) ?? []),
        ...contextSongs.filter((item) => musicSearchKey(item) === searchKey),
      ]).filter(
        (candidate) =>
          sources.some((source) => source.enabled && source.id === candidate.sourceId)
      );

      const enabled = sources.filter((source) => source.enabled);
      if (knownCandidates.length === 0 && enabled.length === 0) {
        await appAlert("这首歌没有可用的完整播放源", { tone: "warning" });
        return;
      }

      const requestId = ++playRequestRef.current;
      // 若正处于重叠 crossfade 尾段，手动/续播切歌要先停掉空闲 deck 的余音，
      // 并清掉重叠标记，避免旧 deck 继续出声或淡变 RAF 残留。
      crossfadingRef.current = false;
      const idleDeck = activeDeckRef.current === 0 ? 1 : 0;
      const idleRaf = deckFadeRafs.current[idleDeck];
      if (idleRaf !== null) {
        cancelAnimationFrame(idleRaf);
        deckFadeRafs.current[idleDeck] = null;
      }
      const idleEl = deckEls.current[idleDeck];
      if (idleEl) {
        idleEl.pause();
        idleEl.volume = 0;
      }
      pendingAutoPlayRef.current = true;
      setResolving(true);
      setError("");
      let lastError: unknown;
      let sawPreviewOnly = false; // 是否出现过「试听片段」
      let sawRealError = false; // 是否出现过真正的失败（网络/解析）
      const triedKeys = new Set<string>();

      // 尝试播放单个候选；返回 'played' | 'preview' | 'error' | 'stale'
      const tryCandidate = async (
        candidate: MusicSong
      ): Promise<"played" | "preview" | "error" | "stale"> => {
        const source = sources.find(
          (item) => item.enabled && item.id === candidate.sourceId
        );
        if (!source) return "error";
        triedKeys.add(musicSongKey(candidate));
        const queueForCandidate = baseQueue.some(
          (item) => musicSongKey(item) === musicSongKey(candidate)
        )
          ? baseQueue
          : baseQueue.some((item) => musicSearchKey(item) === searchKey)
            ? baseQueue.map((item) =>
                musicSearchKey(item) === searchKey ? candidate : item
              )
            : [candidate, ...baseQueue];

        setCurrentSong(candidate);
        setQueue(queueForCandidate, candidate);
        try {
          // 命中预取则秒播，否则带音质降级解析。
          const play =
            takePrefetchedSource(source.id, candidate.id, quality) ??
            (await resolveMusicSourceWithFallback(source, candidate, quality, {
              proxy: proxyEnabled,
              unblock: unblockContext,
            }));
          if (requestId !== playRequestRef.current) return "stale";
          const audio = audioRef.current;
          if (audio) {
            // crossOrigin 必须在赋 src 前设；只有走本地代理（CORS-clean）才设，
            // 否则裸 CDN 直链会因 CORS 加载失败。
            audio.crossOrigin = /^https?:\/\/127\.0\.0\.1[:/]/.test(play.url)
              ? "anonymous"
              : null;
            audio.autoplay = true;
            audio.src = play.url;
            audio.load();
            const loadedDuration = await waitForUsableMusicAudio(
              audio,
              candidate.durationSec
            );
            if (requestId !== playRequestRef.current) return "stale";
            if (loadedDuration) setDuration(loadedDuration);
          }
          setAudioUrl(play.url);
          setLyricText(play.lyric || "");
          setTlyricText(play.tlyric || "");
          setYrcText(play.yrc || "");
          setRomaText(play.romalrc || "");
          setCurrentTime(0);
          // 跨源歌词兜底：非网易源返回无逐字歌词时，用网易源搜同名歌补逐字+翻译。
          const extras = extrasSourceRef.current;
          if (!play.yrc && extras && candidate.sourceId !== extras.id) {
            const matchReqId = requestId;
            void fetchNeteaseLyricByMatch(extras, candidate.title, candidate.artist)
              .then((fallback) => {
                if (matchReqId !== playRequestRef.current) return;
                if (fallback.yrc) setYrcText(fallback.yrc);
                if (fallback.lyric && !play.lyric) setLyricText(fallback.lyric);
                if (fallback.tlyric && !play.tlyric) setTlyricText(fallback.tlyric);
                if (fallback.romalrc && !play.romalrc) setRomaText(fallback.romalrc);
              })
              .catch(() => undefined);
          }
          noteHistory(candidate, 0, candidate.durationSec ?? 0);
          if (audio) {
            // CORS-clean 音频才接 Web Audio 图（频谱 + 均衡器）。建图后输出永久走图。
            if (audio.crossOrigin === "anonymous") {
              if (ensureAudioGraph(audio)) {
                resumeAudioGraph();
                if (eqEnabled) applyEqGains(eqGains);
                resetReplayGain();
                setReplayGainEnabled(replayGainEnabled);
              }
            }
            // 新曲开始：清掉上一曲的淡出标记；开启过渡时从 0 淡入到目标音量。
            fadeOutStartedRef.current = false;
            const xfade = crossfadeSecRef.current;
            if (xfade > 0) audio.volume = 0;
            await audio
              .play()
              .then(() => {
                pendingAutoPlayRef.current = false;
                setIsPlaying(true);
                if (xfade > 0) fadeVolume(volumeRef.current, xfade);
                else audio.volume = volumeRef.current;
              })
              .catch(() => {
                setIsPlaying(false);
              });
          }
          // 顺序播放时后台预取下一首，命中后切歌秒播。
          if (playMode === "loop") {
            const idx = queueForCandidate.findIndex(
              (item) => musicSongKey(item) === musicSongKey(candidate)
            );
            const next = idx >= 0 ? queueForCandidate[idx + 1] : undefined;
            if (next) {
              const nextSource = sources.find(
                (item) => item.enabled && item.id === next.sourceId
              );
              if (nextSource) {
                void prefetchMusicSource(nextSource, next, quality, { proxy: proxyEnabled, unblock: unblockContext });
              }
            }
          }
          return "played";
        } catch (playError) {
          lastError = playError;
          if (audioRef.current) {
            audioRef.current.pause();
            audioRef.current.removeAttribute("src");
            audioRef.current.load();
          }
          if (requestId !== playRequestRef.current) return "stale";
          return isMusicPreviewError(playError) ? "preview" : "error";
        }
      };

      // 1) 先试已知候选（搜索缓存 / 当前上下文里同一首歌的各平台版本）
      for (const candidate of knownCandidates) {
        const outcome = await tryCandidate(candidate);
        if (outcome === "stale") return;
        if (outcome === "played") {
          previewSkipChainRef.current = 0;
          if (requestId === playRequestRef.current) setResolving(false);
          return;
        }
        if (outcome === "preview") sawPreviewOnly = true;
        else sawRealError = true;
      }

      // 2) 已知候选都不行 —— 跨「源下全部平台」再找同一首歌，挖掘非试听的版本
      try {
        const expanded = await searchMusicSources(enabled, song.title, 1, 20);
        if (requestId !== playRequestRef.current) return;
        const alternates = dedupeSongs(expanded.list).filter(
          (item) =>
            musicSearchKey(item) === searchKey &&
            !triedKeys.has(musicSongKey(item))
        );
        for (const candidate of alternates) {
          const outcome = await tryCandidate(candidate);
          if (outcome === "stale") return;
          if (outcome === "played") {
            previewSkipChainRef.current = 0;
            if (requestId === playRequestRef.current) setResolving(false);
            return;
          }
          if (outcome === "preview") sawPreviewOnly = true;
          else sawRealError = true;
        }
      } catch (expandError) {
        // 扩展搜索失败不致命，按已有结果继续处理
        sawRealError = sawRealError || !sawPreviewOnly;
        if (!lastError) lastError = expandError;
      }

      if (requestId !== playRequestRef.current) return;
      setResolving(false);
      pendingAutoPlayRef.current = false;

      // 3) 收尾：到这里说明该歌在「所有候选平台」都拿不到可播放直链
      //    （试听片段 / 灰曲解灰失败 / 网络错误皆然）。按用户期望：一个平台补不上
      //    换下一个平台（上面 step 1/2 已遍历），全平台都没有 → 自动跳下一首。
      //    用 previewSkipChainRef 做探底保护：整个队列转一圈都不行才停下提示，避免死循环。
      const nextQueue = queueRef.current;
      const onlyPreview = sawPreviewOnly && !sawRealError;
      if (nextQueue.length > 1) {
        previewSkipChainRef.current += 1;
        if (previewSkipChainRef.current <= nextQueue.length) {
          setError(
            onlyPreview
              ? `「${song.title}」各平台均为试听，已自动跳过`
              : `「${song.title}」各平台均无法播放，已自动跳过`
          );
          await playByQueueOffsetRef.current?.(1);
          return;
        }
        // 整个队列都转过一遍仍无可播放的，停下来给个轻提示，不再继续跳。
        previewSkipChainRef.current = 0;
        setError(
          onlyPreview
            ? "队列中的歌曲在当前源下都只有试听片段"
            : "队列中的歌曲都无法获取播放地址"
        );
        return;
      }

      // 4) 队列只有这一首且失败：保留原有提示（试听不弹框，真错误弹框）。
      const message =
        onlyPreview
          ? "当前源下该歌曲只有试听片段"
          : lastError instanceof Error
            ? lastError.message
            : "获取播放地址失败";
      setError(message);
      if (!onlyPreview) {
        await appAlert(message, { title: "播放失败", tone: "warning" });
      }
    },
    [eqEnabled, eqGains, noteHistory, playMode, proxyEnabled, quality, setCurrentSong, setQueue, sources]
  );

  const playByQueueOffset = useCallback(
    async (offset: number, autoChain = false) => {
      if (queue.length === 0) return;
      const currentKey = currentSong ? musicSongKey(currentSong) : "";
      const currentIndex = Math.max(
        0,
        queue.findIndex((song) => musicSongKey(song) === currentKey)
      );
      const nextIndex =
        playMode === "random"
          ? Math.floor(Math.random() * queue.length)
          : (currentIndex + offset + queue.length) % queue.length;
      await playSong(queue[nextIndex], queue, autoChain);
    },
    [currentSong, playMode, playSong, queue]
  );

  // 真·重叠 crossfade：把下一首载入空闲 deck，两 deck 同时出声、音量反向 ramp，
  // 然后把"活动 deck"指针翻到新 deck。返回 false 表示没能起重叠（调用方回退到单 deck 淡出）。
  // 只在曲尾自动续接时调用；手动切歌仍走 playSong（硬切+淡入）。
  const crossfadeToNext = useCallback(async (): Promise<boolean> => {
    if (crossfadingRef.current) return true; // 已在重叠中
    const q = queueRef.current;
    const cur = currentSongRef.current;
    if (q.length < 2 || !cur) return false;
    const curKey = musicSongKey(cur);
    const idx = q.findIndex((s) => musicSongKey(s) === curKey);
    const nextIndex =
      playMode === "random"
        ? Math.floor(Math.random() * q.length)
        : (idx + 1 + q.length) % q.length;
    const next = q[nextIndex];
    if (!next || musicSongKey(next) === curKey) return false;
    const source = sources.find((item) => item.enabled && item.id === next.sourceId);
    if (!source) return false; // 解析不了 → 交给 onEnded 硬切

    const fromDeck = activeDeckRef.current;
    const toDeck = fromDeck === 0 ? 1 : 0;
    const fromEl = deckEls.current[fromDeck];
    const toEl = deckEls.current[toDeck];
    if (!fromEl || !toEl) return false;

    crossfadingRef.current = true;
    const xfade = crossfadeSecRef.current;
    const requestId = ++playRequestRef.current; // 取消任何在途 playSong / 前次 crossfade
    const bail = () => {
      crossfadingRef.current = false;
    };
    try {
      const play =
        takePrefetchedSource(source.id, next.id, quality) ??
        (await resolveMusicSourceWithFallback(source, next, quality, {
          proxy: proxyEnabled,
          unblock: unblockContext,
        }));
      if (requestId !== playRequestRef.current) return bail(), false;

      toEl.crossOrigin = /^https?:\/\/127\.0\.0\.1[:/]/.test(play.url) ? "anonymous" : null;
      toEl.src = play.url;
      toEl.load();
      await waitForUsableMusicAudio(toEl, next.durationSec);
      if (requestId !== playRequestRef.current) return bail(), false;

      // 新 deck 从 0 起播，建图（频谱/EQ 合流后共享，无需 per-deck 处理）。
      toEl.volume = 0;
      toEl.playbackRate = playbackRate;
      toEl.preservesPitch = true;
      if (toEl.crossOrigin === "anonymous" && ensureAudioGraph(toEl)) {
        resumeAudioGraph();
      }
      await toEl.play().catch(() => undefined);
      if (requestId !== playRequestRef.current) {
        toEl.pause();
        return bail(), false;
      }

      // 翻活动 deck —— 此后事件（onTimeUpdate/onEnded）只认新 deck，旧 deck 尾音被守卫忽略。
      activeDeckRef.current = toDeck;
      fadeOutStartedRef.current = false;
      setCurrentSong(next);
      setAudioUrl(play.url);
      setCurrentTime(0);
      setDuration(next.durationSec ?? toEl.duration ?? 0);
      setLyricText(play.lyric || "");
      setTlyricText(play.tlyric || "");
      setYrcText(play.yrc || "");
      setRomaText(play.romalrc || "");
      resetReplayGain();
      noteHistory(next, 0, next.durationSec ?? 0);

      // 反向 ramp：旧 deck → 0（完成后暂停），新 deck → 目标音量。
      fadeDeckVolume(fromDeck, 0, xfade, () => fromEl.pause());
      fadeDeckVolume(toDeck, volumeRef.current, xfade);

      // 跨源歌词兜底（与 playSong 同策略）。
      const extras = extrasSourceRef.current;
      if (!play.yrc && extras && next.sourceId !== extras.id) {
        void fetchNeteaseLyricByMatch(extras, next.title, next.artist)
          .then((fallback) => {
            if (requestId !== playRequestRef.current) return;
            if (fallback.yrc) setYrcText(fallback.yrc);
            if (fallback.lyric && !play.lyric) setLyricText(fallback.lyric);
            if (fallback.tlyric && !play.tlyric) setTlyricText(fallback.tlyric);
            if (fallback.romalrc && !play.romalrc) setRomaText(fallback.romalrc);
          })
          .catch(() => undefined);
      }

      // 预取再下一首。
      const afterIndex = playMode === "random" ? -1 : (nextIndex + 1) % q.length;
      const afterNext = afterIndex >= 0 ? q[afterIndex] : undefined;
      if (afterNext && musicSongKey(afterNext) !== musicSongKey(next)) {
        const afterSource = sources.find((item) => item.enabled && item.id === afterNext.sourceId);
        if (afterSource) {
          void prefetchMusicSource(afterSource, afterNext, quality, {
            proxy: proxyEnabled,
            unblock: unblockContext,
          });
        }
      }
      crossfadingRef.current = false;
      return true;
    } catch {
      return bail(), false;
    }
  }, [
    playMode,
    sources,
    quality,
    proxyEnabled,
    unblockContext,
    playbackRate,
    fadeDeckVolume,
    noteHistory,
    setCurrentSong,
  ]);

  // 打开网易推荐歌单：载入歌曲入队并从首曲播放（内置源受反爬限制时降级提示）。
  const openNeteasePlaylist = useCallback(
    async (summary: MusicSongListSummary) => {
      if (!extrasSource) return;
      try {
        const songs = await getNeteasePlaylistSongs(extrasSource, summary.id, 50);
        if (songs.length === 0) {
          await appAlert(
            "载入歌单需自部署 NeteaseCloudMusicApi 源（内置源受网易反爬限制）",
            { tone: "warning" }
          );
          return;
        }
        setQueue(songs, songs[0]);
        await playSong(songs[0], songs);
      } catch (error) {
        await appAlert(error instanceof Error ? error.message : "载入歌单失败", {
          tone: "warning",
        });
      }
    },
    [extrasSource, playSong, setQueue]
  );

  // 播放 MV(对齐 SPlayer:/mv/url 取地址,视频弹层播放,暂停当前音频)。
  const playMv = useCallback(
    async (mv: NeteaseMv) => {
      if (!extrasSource) return;
      try {
        const url = await getNeteaseMvUrl(extrasSource, mv.id);
        audioRef.current?.pause();
        setMvPlay({ url, title: mv.name });
      } catch (error) {
        await appAlert(error instanceof Error ? error.message : "MV 播放失败", {
          tone: "warning",
        });
      }
    },
    [extrasSource]
  );

  // 打开电台:载入全部节目(对齐 SPlayer radioAllProgram)入队从首集播放。
  const openRadio = useCallback(
    async (radio: MusicSongListSummary) => {
      if (!extrasSource) return;
      try {
        const programs = await getNeteaseRadioPrograms(extrasSource, radio.id, 100);
        if (programs.length === 0) {
          await appAlert(
            "载入电台节目需自部署 NeteaseCloudMusicApi 源（内置源受网易反爬限制）",
            { tone: "warning" }
          );
          return;
        }
        setQueue(programs, programs[0]);
        await playSong(programs[0], programs);
      } catch (error) {
        await appAlert(error instanceof Error ? error.message : "载入电台失败", {
          tone: "warning",
        });
      }
    },
    [extrasSource, playSong, setQueue]
  );

  // 导入网易歌单(对齐 CyreneMusic playlistImportService):解析链接/ID → 拉歌 → 建「我的歌单」。
  const importPlaylist = useCallback(
    async (input: string) => {
      if (!extrasSource) {
        await appAlert("请先在「音乐源」添加网易源", { tone: "warning" });
        return;
      }
      const id = parseNeteasePlaylistInput(input);
      if (!id) {
        await appAlert("无法识别歌单链接或 ID", { tone: "warning" });
        return;
      }
      setImportBusy(true);
      try {
        const songs = await getNeteasePlaylistSongs(extrasSource, id, 500);
        if (songs.length === 0) {
          await appAlert(
            "未取到歌单歌曲（内置源受网易反爬限制，建议自部署 NeteaseCloudMusicApi 源）",
            { tone: "warning" }
          );
          return;
        }
        const playlistId = createPlaylist(`导入歌单 (${songs.length})`);
        songs.forEach((song) => addToPlaylist(playlistId, song));
        setImportOpen(false);
        await appAlert(`已导入 ${songs.length} 首到新歌单`, { title: "导入成功" });
      } catch (error) {
        await appAlert(error instanceof Error ? error.message : "导入失败", { tone: "warning" });
      } finally {
        setImportBusy(false);
      }
    },
    [extrasSource, createPlaylist, addToPlaylist]
  );

  // queue / 自动续播函数用 ref 暴露给 playSong（避免把 queue 塞进它的依赖导致频繁重建）
  useEffect(() => {
    queueRef.current = queue;
  }, [queue]);
  useEffect(() => {
    currentSongRef.current = currentSong;
  }, [currentSong]);
  // 切歌时清掉 AB 循环点（A/B 是按当前曲设的，换曲即失效）。
  const currentSongKey = currentSong ? musicSongKey(currentSong) : "";
  useEffect(() => {
    setAbLoop({ a: null, b: null });
  }, [currentSongKey]);
  useEffect(() => {
    playByQueueOffsetRef.current = (offset: number) => playByQueueOffset(offset, true);
  }, [playByQueueOffset]);

  const togglePlay = useCallback(async () => {
    const audio = audioRef.current;
    if (!audio) return;
    if (!audioUrl && currentSong) {
      await playSong(currentSong, queue.length > 0 ? queue : [currentSong]);
      return;
    }
    if (audio.paused) {
      await audio.play().catch(() => setIsPlaying(false));
    } else {
      audio.pause();
    }
  }, [audioUrl, currentSong, playSong, queue]);

  const changeQuality = useCallback(
    async (nextQuality: MusicQuality) => {
      setQuality(nextQuality);
      const song = currentSong;
      const audio = audioRef.current;
      if (!song || !audio) return;
      const source = sources.find((item) => item.id === song.sourceId);
      if (!source) return;
      const resumeAt = Number.isFinite(audio.currentTime) ? audio.currentTime : currentTime;
      const shouldResume = !audio.paused;
      const requestId = ++playRequestRef.current;
      setResolving(true);
      try {
        const play = await resolveMusicSource(source, song, nextQuality, {
          proxy: proxyEnabled,
          unblock: unblockContext,
        });
        if (requestId !== playRequestRef.current) return;
        setAudioUrl(play.url);
        setLyricText(play.lyric || lyricText);
        setTlyricText(play.tlyric || tlyricText);
        setYrcText(play.yrc || yrcText);
        setRomaText(play.romalrc || romaText);
        audio.pause();
        audio.crossOrigin = /^https?:\/\/127\.0\.0\.1[:/]/.test(play.url)
          ? "anonymous"
          : null;
        audio.src = play.url;
        audio.addEventListener(
          "loadedmetadata",
          () => {
            const maxSeek =
              Number.isFinite(audio.duration) && audio.duration > 0
                ? Math.max(0, audio.duration - 0.25)
                : resumeAt;
            audio.currentTime = Math.max(0, Math.min(resumeAt, maxSeek));
          },
          { once: true }
        );
        audio.load();
        await waitForUsableMusicAudio(audio, song.durationSec);
        if (shouldResume) await audio.play().catch(() => setIsPlaying(false));
      } catch (qualityError) {
        await appAlert(
          qualityError instanceof Error ? qualityError.message : "切换音质失败",
          { title: "切换音质失败", tone: "warning" }
        );
      } finally {
        if (requestId === playRequestRef.current) setResolving(false);
      }
    },
    [
      currentSong,
      currentTime,
      lyricText,
      proxyEnabled,
      romaText,
      setQuality,
      sources,
      tlyricText,
      yrcText,
    ]
  );

  const doSearch = useCallback(
    async (nextPage = 1, nextKeyword = keyword) => {
      const q = nextKeyword.trim();
      if (!q) {
        // Don't change view if keyword is empty, just clear results
        setResults([]);
        setHasMore(false);
        setError("");
        return;
      }
      if (enabledSources.length === 0) {
        setSourceDialogOpen(true);
        await appAlert("请先导入并启用音乐源", {
          title: "音乐源未配置",
          tone: "warning",
        });
        return;
      }
      setSearching(true);
      setError("");
      try {
        // 抖音分享链接/文案：有 Cyrene 聚合源时解析 BGM 直链入结果（OmniParse /douyin）。
        if (/douyin\.com|v\.douyin/i.test(q)) {
          const cyrene = enabledSources.find((s) => s.kind === "cyrene-aggregate");
          if (cyrene) {
            const dySongs = await getOmniDouyinSongs(cyrene, q);
            if (dySongs.length > 0) {
              searchCandidatesRef.current = mergeSongCandidates(new Map(), dySongs);
              setResults(dySongs);
              setPage(1);
              setHasMore(false);
              setView("search");
              setSearchPanelOpen(false);
              setSearching(false);
              return;
            }
          }
        }
        const response =
          activeSourceId === "all" || !activeSource
            ? await searchMusicSources(enabledSources, q, nextPage, 24)
            : await searchMusicSource(activeSource, q, nextPage, 30);
        searchCandidatesRef.current = mergeSongCandidates(
          nextPage === 1 ? new Map() : searchCandidatesRef.current,
          response.list
        );
        setResults((old) =>
          dedupeSearchSongs(
            nextPage === 1 ? response.list : [...old, ...response.list]
          )
        );
        setPage(nextPage);
        setHasMore(response.hasMore);
        setView("search");
        saveRecentSearch(q);
        setSearchPanelOpen(false);
      } catch (searchError) {
        const message =
          searchError instanceof Error ? searchError.message : "搜索失败";
        setError(message);
        await appAlert(message, { title: "搜索失败", tone: "warning" });
      } finally {
        setSearching(false);
      }
    },
    [activeSource, activeSourceId, enabledSources, keyword, saveRecentSearch, setView]
  );

  const loadBoardSongs = useCallback(
    async (board: MusicDiscoveryBoard) => {
      if (enabledSources.length === 0) return;
      setBoardLoading(true);
      try {
        const list = await getBoardSongsRouted(enabledSources, board, 1);
        setSelectedBoard(board);
        setBoardSongs(list);
      } catch (loadError) {
        setBoardSongs([]);
        await appAlert(
          loadError instanceof Error ? loadError.message : "榜单歌曲加载失败",
          { title: "榜单加载失败", tone: "warning" }
        );
      } finally {
        setBoardLoading(false);
      }
    },
    [enabledSources]
  );

  const loadSonglists = useCallback(
    async (
      tagId = selectedTag,
      sortId = selectedSort
    ) => {
      if (enabledSources.length === 0) return;
      setSonglistLoading(true);
      try {
        const list = await getSonglistsAggregated(enabledSources, tagId, sortId, 1);
        setSonglists(list);
      } catch {
        setSonglists([]);
      } finally {
        setSonglistLoading(false);
      }
    },
    [enabledSources, selectedSort, selectedTag]
  );

  const searchSonglists = useCallback(
    async (rawKeyword: string) => {
      const q = rawKeyword.trim();
      if (!q) {
        setSonglistSearchResults(null);
        return;
      }
      if (enabledSources.length === 0) {
        setSonglistSearchResults([]);
        return;
      }
      setSonglistSearching(true);
      try {
        const list = await getSonglistsAggregated(enabledSources, selectedTag, selectedSort, 1);
        const needle = q.toLowerCase();
        const filtered = list.filter((item) => {
          const name = (item.name || "").toLowerCase();
          const author = (item.author || "").toLowerCase();
          return name.includes(needle) || author.includes(needle);
        });
        setSonglistSearchResults(filtered);
      } catch {
        setSonglistSearchResults([]);
      } finally {
        setSonglistSearching(false);
      }
    },
    [enabledSources, selectedSort, selectedTag]
  );

  const loadDiscovery = useCallback(async () => {
    if (enabledSources.length === 0) {
      setBoards([]);
      setBoardSongs([]);
      setChartCards([]);
      setHotSearch([]);
      setSonglists([]);
      return;
    }
    setDiscoveryLoading(true);
    try {
      // 聚合所有启用源:LX 出多平台榜单/歌单/热搜,网易出排行榜/推荐歌单/热搜。
      const [boardsResult, hotResult, tagsResult, songlistsResult] =
        await Promise.allSettled([
          getMusicBoardsAggregated(enabledSources),
          getHotSearchAggregated(enabledSources),
          getSonglistTagsAggregated(enabledSources),
          getSonglistsAggregated(enabledSources, selectedTag, selectedSort, 1),
        ]);

      if (boardsResult.status === "fulfilled") {
        setBoards(boardsResult.value);
        const first = boardsResult.value[0] ?? null;
        setSelectedBoard(first);
        if (first) {
          setBoardSongs(await getBoardSongsRouted(enabledSources, first, 1));
        } else {
          setBoardSongs([]);
        }
        // 预加载前若干榜单的前几首，供「排行榜卡片」网格展示。
        const topBoards = boardsResult.value.slice(0, 6);
        const cardResults = await Promise.allSettled(
          topBoards.map(async (board) => {
            const songs = await getBoardSongsRouted(enabledSources, board, 1);
            return { board, songs: songs.slice(0, 5) } as ChartCard;
          })
        );
        setChartCards(
          cardResults
            .filter(
              (r): r is PromiseFulfilledResult<ChartCard> =>
                r.status === "fulfilled" && r.value.songs.length > 0
            )
            .map((r) => r.value)
        );
      } else {
        setBoards([]);
        setBoardSongs([]);
        setChartCards([]);
      }
      setHotSearch(hotResult.status === "fulfilled" ? hotResult.value : []);
      if (tagsResult.status === "fulfilled") {
        setSongTags(tagsResult.value.hotTags);
        setSongSorts(tagsResult.value.sortList);
      } else {
        setSongTags([]);
        setSongSorts([]);
      }
      setSonglists(
        songlistsResult.status === "fulfilled" ? songlistsResult.value : []
      );
    } finally {
      setDiscoveryLoading(false);
    }
  }, [enabledSources, selectedSort, selectedTag]);

  useEffect(() => {
    void loadDiscovery();
  }, [loadDiscovery]);

  useEffect(() => {
    if (!sleepTimerEndAt) {
      setSleepRemaining(0);
      return;
    }
    const tick = () => {
      const remaining = Math.max(0, Math.ceil((sleepTimerEndAt - Date.now()) / 1000));
      setSleepRemaining(remaining);
      if (remaining <= 0) {
        audioRef.current?.pause();
        setSleepTimerEndAt(null);
      }
    };
    tick();
    const timer = window.setInterval(tick, 1000);
    return () => window.clearInterval(timer);
  }, [setSleepTimerEndAt, sleepTimerEndAt]);

  const openSonglist = useCallback(
    (item: MusicSongListSummary) => {
      setOpenedSonglist(item);
      navigate(
        `/music/songlist/${encodeURIComponent(item.source)}/${encodeURIComponent(item.id)}`,
        { state: { songlist: item } }
      );
    },
    [navigate]
  );

  useEffect(() => {
    if (!songlistParams) return;
    const stateSonglist = (location.state as { songlist?: MusicSongListSummary } | null)
      ?.songlist;
    const summary: MusicSongListSummary =
      stateSonglist && stateSonglist.id === songlistParams.id
        ? stateSonglist
        : openedSonglist && openedSonglist.id === songlistParams.id
          ? openedSonglist
          : { id: songlistParams.id, name: "歌单", source: songlistParams.source };
    if (!openedSonglist || openedSonglist.id !== summary.id) {
      setOpenedSonglist(summary);
    }
    if (enabledSources.length === 0) return;
    let cancelled = false;
    setSonglistDetailSongs([]);
    setRelatedWorks([]);
    setRelatedArtist("");
    setSonglistDetailLoading(true);
    (async () => {
      try {
        // 按 summary.sourceId 路由回原源取详情(聚合后歌单可能来自 LX 或网易)。
        const songs = await getSonglistDetailRouted(enabledSources, summary, 1);
        if (!cancelled) setSonglistDetailSongs(songs);
        // 「更多作品」：取歌单中出现最多的歌手，按歌手名再搜一遍作为相关作品。
        const topArtist = mostCommonArtist(songs);
        if (topArtist && !cancelled) {
          setRelatedArtist(topArtist);
          try {
            const related =
              enabledSources.length === 0
                ? null
                : await searchMusicSources(enabledSources, topArtist, 1, 12);
            if (!cancelled && related) {
              const detailKeys = new Set(songs.map((song) => musicSongKey(song)));
              setRelatedWorks(
                dedupeSearchSongs(related.list).filter(
                  (song) => !detailKeys.has(musicSongKey(song))
                )
              );
            }
          } catch {
            if (!cancelled) setRelatedWorks([]);
          }
        }
      } catch (detailError) {
        if (!cancelled) {
          setSonglistDetailSongs([]);
          await appAlert(
            detailError instanceof Error ? detailError.message : "歌单详情加载失败",
            { title: "歌单详情", tone: "warning" }
          );
        }
      } finally {
        if (!cancelled) setSonglistDetailLoading(false);
      }
    })();
    return () => {
      cancelled = true;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [songlistParams?.source, songlistParams?.id, enabledSources.length]);

  const openAlbum = useCallback(
    (album: string, artist?: string, id?: string, lx?: { src: string; platform: string; albumId: string }) => {
      const name = (album || "").trim();
      if (!name && !id && !lx?.albumId) return;
      const query = new URLSearchParams();
      if (artist) query.set("artist", artist);
      if (id) query.set("id", id);
      // LX 专辑：带源 id + 平台 + 平台专辑 id，album effect 走 getLxAlbumSongs 路由。
      if (lx?.src && lx.platform && lx.albumId) {
        query.set("src", lx.src);
        query.set("platform", lx.platform);
        query.set("id", lx.albumId);
      }
      const qs = query.toString();
      navigate(`/music/album/${encodeURIComponent(name || id || lx?.albumId || "")}${qs ? `?${qs}` : ""}`);
    },
    [navigate]
  );

  useEffect(() => {
    if (!albumParams) return;
    if (enabledSources.length === 0) return;
    let cancelled = false;
    setAlbumSongs([]);
    setAlbumArtistWorks([]);
    setAlbumArtist(albumParams.artist || "");
    setAlbumMeta(null);
    setAlbumRestricted(false);
    setAlbumLoading(true);
    (async () => {
      // LX 专辑路由：来自带 albumId 的 LX 歌曲点专辑名 → getLxAlbumSongs（按源+平台拉曲目）。
      if (albumParams.src && albumParams.platform && albumParams.id) {
        const lxSource = enabledSources.find(
          (s) => s.id === albumParams.src && s.kind === "lx-server"
        );
        if (lxSource) {
          try {
            const platform = normalizeMusicPlatform(albumParams.platform) || "kw";
            const songs = await getLxAlbumSongs(lxSource, platform, albumParams.id);
            if (cancelled) return;
            if (songs.length > 0) {
              setAlbumSongs(songs);
              setAlbumArtist(albumParams.artist || mostCommonArtist(songs));
              setAlbumMeta({ cover: songs[0]?.cover });
              setAlbumLoading(false);
              return;
            }
          } catch {
            if (cancelled) return;
            // LX 专辑取不到 → 落到下方文本派生回退。
          }
        }
      }
      // 有真专辑 id + 网易源 → 真接口 /album?id=（对齐 SPlayer album.ts）。
      if (albumParams.id && extrasSource) {
        try {
          const detail = await getNeteaseAlbum(extrasSource, albumParams.id);
          if (cancelled) return;
          setAlbumSongs(detail.songs);
          setAlbumArtist(detail.album.artist || albumParams.artist || "");
          setAlbumMeta({
            cover: detail.album.cover,
            desc: detail.album.desc,
            publishTime: detail.album.publishTime,
          });
          setAlbumLoading(false);
          return;
        } catch (albumError) {
          if (cancelled) return;
          // 内置源 -462 → 标记降级，继续走派生回退。
          if (isNeteaseAntiBotError(albumError)) setAlbumRestricted(true);
        }
      }
      try {
        // 无 id 或真接口受限：按「专辑名 歌手」搜索，再筛出同专辑曲目（派生回退）。
        const query = albumParams.artist
          ? `${albumParams.name} ${albumParams.artist}`
          : albumParams.name;
        const response = await searchMusicSources(enabledSources, query, 1, 40);
        if (cancelled) return;
        const target = normalizeSongText(albumParams.name);
        const matched = dedupeSearchSongs(response.list).filter(
          (song) => normalizeSongText(song.album) === target
        );
        const albumTracks = matched.length > 0 ? matched : dedupeSearchSongs(response.list);
        setAlbumSongs(albumTracks);
        const topArtist = albumParams.artist || mostCommonArtist(albumTracks);
        if (topArtist && !cancelled) {
          setAlbumArtist(topArtist);
          try {
            const related = await searchMusicSources(enabledSources, topArtist, 1, 16);
            if (cancelled) return;
            const albumKeys = new Set(albumTracks.map((song) => musicSongKey(song)));
            // 同歌手的其它专辑代表作（每张专辑取一首封面图当卡片）。
            const byAlbum = new Map<string, MusicSong>();
            dedupeSearchSongs(related.list).forEach((song) => {
              if (albumKeys.has(musicSongKey(song))) return;
              const key = normalizeSongText(song.album);
              if (!key || key === target) return;
              if (!byAlbum.has(key)) byAlbum.set(key, song);
            });
            setAlbumArtistWorks(Array.from(byAlbum.values()).slice(0, 12));
          } catch {
            if (!cancelled) setAlbumArtistWorks([]);
          }
        }
      } catch (albumError) {
        if (!cancelled) {
          setAlbumSongs([]);
          await appAlert(
            albumError instanceof Error ? albumError.message : "专辑加载失败",
            { title: "专辑", tone: "warning" }
          );
        }
      } finally {
        if (!cancelled) setAlbumLoading(false);
      }
    })();
    return () => {
      cancelled = true;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [albumParams?.name, albumParams?.artist, albumParams?.id, albumParams?.src, albumParams?.platform, extrasSource, enabledSources.length]);

  // 跳真歌手页（带真 id）：来自歌手广场/搜索/专辑详情的真接口数据。
  const openArtistById = useCallback(
    (id: string, name?: string) => {
      if (!id) return;
      navigate(
        `/music/artist/${encodeURIComponent(name || id)}?id=${encodeURIComponent(id)}`
      );
    },
    [navigate]
  );

  const openArtist = useCallback(
    (artist?: string) => {
      const name = (artist || "")
        .split(/[/、,，&]| feat\.? | ft\.? /i)[0]
        .trim();
      if (!name) return;
      // 有网易源时先解析真 id 跳真接口页；解析不到再走派生页。
      if (extrasSource) {
        void resolveNeteaseArtistId(extrasSource, name).then((id) => {
          if (id) openArtistById(id, name);
          else navigate(`/music/artist/${encodeURIComponent(name)}`);
        });
        return;
      }
      navigate(`/music/artist/${encodeURIComponent(name)}`);
    },
    [navigate, extrasSource, openArtistById]
  );

  useEffect(() => {
    if (!artistParams) return;
    if (enabledSources.length === 0) return;
    let cancelled = false;
    setArtistSongs([]);
    setArtistAlbums([]);
    setArtistSimilar([]);
    setArtistMeta(null);
    setArtistRestricted(false);
    setArtistLoading(true);
    (async () => {
      // 有真歌手 id + 网易源 → 真接口（/artists 热门曲 + /artist/album 专辑 + /simi/song 相似）。
      if (artistParams.id && extrasSource) {
        try {
          const [detail, albums] = await Promise.all([
            getNeteaseArtist(extrasSource, artistParams.id),
            getNeteaseArtistAlbums(extrasSource, artistParams.id, 24).catch(() => []),
          ]);
          if (cancelled) return;
          // 热门 50 首先上屏；随后异步补全部作品(/artist/songs 分页)去重合并，
          // 取不到则保留热门(也兜底 /artist/top/song)。
          setArtistSongs(detail.songs.length > 0 ? detail.songs : []);
          void (async () => {
            try {
              let all = await getNeteaseArtistAllSongs(extrasSource, artistParams.id, {
                limit: 100,
              });
              if (all.list.length === 0 && detail.songs.length === 0) {
                const top = await getNeteaseArtistTopSongs(extrasSource, artistParams.id);
                all = { list: top, total: top.length, hasMore: false };
              }
              if (cancelled || all.list.length === 0) return;
              setArtistSongs((prev) => {
                const seen = new Set(prev.map((s) => musicSongKey(s)));
                const merged = [...prev];
                all.list.forEach((s) => {
                  const key = musicSongKey(s);
                  if (!seen.has(key)) {
                    seen.add(key);
                    merged.push(s);
                  }
                });
                return merged;
              });
            } catch {
              /* 全部歌曲取不到不影响热门列表 */
            }
          })();
          setArtistMeta({
            cover: detail.artist.cover,
            briefDesc: detail.artist.briefDesc,
            musicSize: detail.artist.musicSize,
            albumSize: detail.artist.albumSize,
          });
          setArtistAlbums(
            albums.map((album) => ({
              id: album.id,
              name: album.name,
              cover: album.pic,
            }))
          );
          // 完整简介：真接口 /artist/desc（含 briefDesc + 分段），取不到保留 detail 的 briefDesc。
          try {
            const desc = await getNeteaseArtistDesc(extrasSource, artistParams.id);
            if (!cancelled) {
              const full =
                desc.briefDesc ||
                desc.sections.map((s) => s.txt).filter(Boolean).join("\n\n");
              if (full) {
                setArtistMeta((prev) => (prev ? { ...prev, briefDesc: full } : prev));
              }
            }
          } catch {
            /* 简介取不到不影响主体 */
          }
          // 相似歌手：优先真接口 /simi/artist；取不到再从相似歌曲派生（匿名兜底）。
          try {
            const realSimi = await getNeteaseSimiArtists(extrasSource, artistParams.id);
            if (!cancelled && realSimi.length > 0) {
              setArtistSimilar(
                realSimi.slice(0, 8).map((a) => ({
                  name: a.name,
                  cover: a.cover,
                  count: 0,
                  song: {
                    id: a.id,
                    sourceId: extrasSource.id,
                    sourceName: extrasSource.name,
                    title: a.name,
                    artist: a.name,
                    platform: "wy" as const,
                  },
                }))
              );
              setArtistLoading(false);
              return;
            }
            const simi = await getNeteaseSimiSongs(extrasSource, detail.songs[0]?.id || artistParams.id);
            if (!cancelled) {
              const bySimilar = new Map<
                string,
                { name: string; cover?: string; count: number; song: MusicSong }
              >();
              simi.forEach((song) => {
                const primary = (song.artist || "").split(/[/、,，&]/)[0].trim();
                if (!primary || normalizeSongText(primary) === normalizeSongText(detail.artist.name))
                  return;
                const key = normalizeSongText(primary);
                const entry = bySimilar.get(key);
                if (entry) {
                  entry.count += 1;
                  if (!entry.cover && song.cover) entry.cover = song.cover;
                } else {
                  bySimilar.set(key, { name: primary, cover: song.cover, count: 1, song });
                }
              });
              setArtistSimilar(Array.from(bySimilar.values()).slice(0, 8));
            }
          } catch {
            if (!cancelled) setArtistSimilar([]);
          }
          setArtistLoading(false);
          return;
        } catch (artistError) {
          if (cancelled) return;
          if (isNeteaseAntiBotError(artistError)) setArtistRestricted(true);
        }
      }
      // LX 歌手真接口（仅 tx/wy 有歌手维度）：按名解析歌手 id → 详情 + 全部歌曲 + 专辑。
      // 网易源缺席或受限时走这条；拿到歌曲即上屏并提前返回，否则落到下方搜索派生。
      const lxArtistSource = enabledSources.find(
        (s) => s.kind === "lx-server" && s.enabled
      );
      if (lxArtistSource) {
        try {
          const found =
            (await searchLxArtist(lxArtistSource, "wy", artistParams.name))[0] ||
            (await searchLxArtist(lxArtistSource, "tx", artistParams.name))[0];
          if (found) {
            const [detail, songs, albums] = await Promise.all([
              getLxArtistDetail(lxArtistSource, found.platform, found.id).catch(
                () => ({}) as Record<string, unknown>
              ),
              getLxArtistSongs(lxArtistSource, found.platform, found.id).catch(
                () => [] as MusicSong[]
              ),
              getLxArtistAlbums(lxArtistSource, found.platform, found.id).catch(
                () => ({ list: [], total: 0, page: 1 })
              ),
            ]);
            if (cancelled) return;
            if (songs.length > 0) {
              setArtistSongs(songs);
              const cover =
                asMusicString(detail.avatar) ||
                asMusicString(detail.pic) ||
                found.pic ||
                songs[0]?.cover;
              setArtistMeta({
                cover,
                briefDesc: asMusicString(detail.desc) || undefined,
                musicSize: asMusicNumber(detail.musicSize),
                albumSize: asMusicNumber(detail.albumSize),
              });
              setArtistAlbums(
                albums.list.slice(0, 24).map((album) => ({
                  id: album.id,
                  name: album.name,
                  cover: album.pic,
                  // LX 专辑卡携带源+平台，点进去走 getLxAlbumSongs 路由。
                  lx: { src: lxArtistSource.id, platform: found.platform },
                }))
              );
              setArtistLoading(false);
              return;
            }
          }
        } catch {
          /* LX 歌手取不到 → 落到下方搜索派生回退 */
        }
      }
      try {
        // 无 id 或真接口受限：按歌手名搜索，从结果聚合热门歌曲/专辑/合作歌手（派生回退）。
        const response = await searchMusicSources(enabledSources, artistParams.name, 1, 60);
        if (cancelled) return;
        const target = normalizeSongText(artistParams.name);
        const songs = dedupeSearchSongs(response.list);
        const primary = songs.filter((song) =>
          normalizeSongText(song.artist).includes(target)
        );
        const ordered = primary.length > 0 ? primary : songs;
        setArtistSongs(ordered);

        const byAlbum = new Map<string, { name: string; cover?: string }>();
        ordered.forEach((song) => {
          const name = (song.album || "").trim();
          if (!name) return;
          const key = normalizeSongText(name);
          if (!key) return;
          const entry = byAlbum.get(key);
          if (entry) {
            if (!entry.cover && song.cover) entry.cover = song.cover;
          } else {
            byAlbum.set(key, { name, cover: song.cover });
          }
        });
        setArtistAlbums(Array.from(byAlbum.values()).slice(0, 12));

        const bySimilar = new Map<
          string,
          { name: string; cover?: string; count: number; song: MusicSong }
        >();
        songs.forEach((song) => {
          (song.artist || "")
            .split(/[/、,，&]| feat\.? | ft\.? /i)
            .map((part) => part.trim())
            .filter(Boolean)
            .forEach((name) => {
              if (normalizeSongText(name) === target) return;
              const key = normalizeSongText(name);
              if (!key) return;
              const entry = bySimilar.get(key);
              if (entry) {
                entry.count += 1;
                if (!entry.cover && song.cover) entry.cover = song.cover;
              } else {
                bySimilar.set(key, { name, cover: song.cover, count: 1, song });
              }
            });
        });
        setArtistSimilar(
          Array.from(bySimilar.values())
            .sort((a, b) => b.count - a.count)
            .slice(0, 8)
        );
      } catch (artistError) {
        if (!cancelled) {
          setArtistSongs([]);
          await appAlert(
            artistError instanceof Error ? artistError.message : "歌手加载失败",
            { title: "歌手", tone: "warning" }
          );
        }
      } finally {
        if (!cancelled) setArtistLoading(false);
      }
    })();
    return () => {
      cancelled = true;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [artistParams?.name, artistParams?.id, extrasSource, enabledSources.length]);

  const deleteSource = async (source: MusicSourceDescriptor) => {
    const ok = await appConfirm(`删除音乐源「${source.name}」？`, {
      tone: "danger",
      confirmText: "删除",
    });
    if (ok) uninstallSource(source.id);
  };

  const clearAllHistory = async () => {
    const ok = await appConfirm("清空全部音乐播放历史？", {
      tone: "warning",
      confirmText: "清空",
    });
    if (ok) clearHistory();
  };

  const handleAddToPlaylist = (playlistId: string, song: MusicSong) => {
    addToPlaylist(playlistId, song);
    setAddToPlaylistSong(null);
  };

  const handleCreatePlaylistForSong = () => {
    if (!addToPlaylistSong) return;
    const id = createPlaylist(newPlaylistName.trim() || "新建歌单");
    addToPlaylist(id, addToPlaylistSong);
    setNewPlaylistName("");
    setAddToPlaylistSong(null);
  };

  const downloadCurrentSong = () => {
    if (!currentSong || !audioUrl) return;
    // audioUrl 已是代理/直链；带上平台 Referer 头由 Rust 注入防盗链。
    void enqueueDownload(currentSong, audioUrl);
  };

  const handleAudioTime = (time: number, mediaDuration: number) => {
    setCurrentTime(time);
    if (!currentSong) return;
    // AB 循环（段落复读）：两点都设且播放越过 B 点，立即跳回 A。优先于 crossfade。
    const ab = abLoopRef.current;
    if (ab.a !== null && ab.b !== null && ab.b > ab.a && time >= ab.b) {
      const audio = audioRef.current;
      if (audio) audio.currentTime = ab.a;
      setCurrentTime(ab.a);
      return;
    }
    const now = Date.now();
    if (now - lastHistorySaveRef.current > 10_000) {
      lastHistorySaveRef.current = now;
      noteHistory(currentSong, time, mediaDuration || duration || currentSong.durationSec || 0);
    }
    // 真·重叠 crossfade：开启且非单曲循环、队列有下一首时，在曲尾 crossfadeSec 秒触发。
    // 优先 crossfadeToNext()（下一首载入空闲 deck、两 deck 同时出声反向 ramp、翻活动指针）；
    // 起重叠失败（解析不了 / deck 不可用）则回退到单 deck 淡出，由 onEnded 硬切推进。
    const xfade = crossfadeSecRef.current;
    if (
      xfade > 0 &&
      playMode !== "single" &&
      queue.length > 1 &&
      !fadeOutStartedRef.current &&
      !crossfadingRef.current &&
      mediaDuration > xfade * 2 &&
      mediaDuration - time <= xfade
    ) {
      fadeOutStartedRef.current = true;
      const span = Math.max(0.1, mediaDuration - time);
      void crossfadeToNext().then((overlapped) => {
        // 没能起重叠 → 退回单 deck 淡出（旧行为），onEnded 会推进到下一首。
        if (!overlapped) fadeVolume(0, span);
      });
    }
  };

  const handleEnded = async () => {
    // 睡眠定时「播完当前曲」:本曲结束即停,清掉标记。
    if (sleepAfterCurrent) {
      audioRef.current?.pause();
      setIsPlaying(false);
      setSleepAfterCurrent(false);
      return;
    }
    if (playMode === "single" && audioRef.current) {
      audioRef.current.currentTime = 0;
      await audioRef.current.play().catch(() => setIsPlaying(false));
      return;
    }
    await playByQueueOffset(1);
  };

  const playMode_cycle = () => {
    const modes: MusicPlayMode[] = ["loop", "single", "random"];
    const next = modes[(modes.indexOf(playMode) + 1) % modes.length];
    setPlayMode(next);
  };
  // AB 循环三态循环：首点设 A=当前时间 → 再点设 B（须 > A）→ 三点清除。
  const cycleAbLoop = () => {
    const t = audioRef.current?.currentTime ?? currentTime;
    setAbLoop((prev) => {
      if (prev.a === null) return { a: t, b: null };
      if (prev.b === null) {
        // B 必须晚于 A，否则把这次当作重设 A。
        if (t > prev.a + 0.5) return { a: prev.a, b: t };
        return { a: t, b: null };
      }
      return { a: null, b: null };
    });
  };
  const seekTo = (time: number) => {
    const audio = audioRef.current;
    if (audio) {
      audio.currentTime = time;
      // 若 seek 回到尾部淡出区之前，取消活动 deck 的淡出并恢复目标音量。
      if (fadeOutStartedRef.current) {
        fadeOutStartedRef.current = false;
        const deck = activeDeckRef.current;
        const raf = deckFadeRafs.current[deck];
        if (raf !== null) {
          cancelAnimationFrame(raf);
          deckFadeRafs.current[deck] = null;
        }
        audio.volume = volumeRef.current;
      }
    }
    setCurrentTime(time);
  };

  // 当前歌的歌词偏移（秒）：正值=歌词提前，负值=延后。
  const currentLyricOffset = currentSong ? lyricOffsets[musicSongKey(currentSong)] ?? 0 : 0;
  // 歌词专用时间 = 音频时间 + 偏移（onTimeUpdate 只有 ~4Hz，扫光需直读音频元素）。
  const getLyricTime = useCallback(
    () => (audioRef.current?.currentTime ?? currentTime) + currentLyricOffset,
    [currentTime, currentLyricOffset]
  );

  // 启动时同步桌面歌词窗口是否已开（窗口可能上次没关）。
  useEffect(() => {
    void isDesktopLyricOpen().then(setDesktopLyricOn);
  }, []);

  const toggleDesktopLyric = useCallback(async () => {
    if (desktopLyricOn) {
      await closeDesktopLyric();
      setDesktopLyricOn(false);
    } else {
      const ok = await openDesktopLyric();
      setDesktopLyricOn(!!ok);
    }
  }, [desktopLyricOn]);

  // 切行时把整行（含词级时间）推给桌面歌词窗口。
  useEffect(() => {
    if (!desktopLyricOn) return;
    pushDesktopLyricLine(lyricLines[activeLyricIndex], getLyricTime(), isPlaying);
  }, [desktopLyricOn, activeLyricIndex, lyricLines, isPlaying, getLyricTime]);

  // 周期推时间锚点，桌面窗口据此本地插值扫光（避免每帧 IPC）。
  useEffect(() => {
    if (!desktopLyricOn) return;
    pushDesktopLyricTime(getLyricTime(), isPlaying);
    const timer = window.setInterval(() => {
      pushDesktopLyricTime(getLyricTime(), isPlaying);
    }, 1000);
    return () => window.clearInterval(timer);
  }, [desktopLyricOn, isPlaying, getLyricTime]);

  // 桌面歌词样式变化时推给窗口（开启时才推）。
  useEffect(() => {
    if (!desktopLyricOn) return;
    pushDesktopLyricStyle(desktopLyricStyle);
  }, [desktopLyricOn, desktopLyricStyle]);

  // 桌面窗口 ready → 立即补发当前行；桌面窗口控制条命令 → 驱动播放。
  useEffect(() => {
    if (!desktopLyricOn || !isTauri) return;
    let unReady: (() => void) | undefined;
    let unCmd: (() => void) | undefined;
    (async () => {
      const { listen } = await import("@tauri-apps/api/event");
      unReady = await listen("desktop-lyric-ready", () => {
        pushDesktopLyricStyle(desktopLyricStyle);
        pushDesktopLyricLine(lyricLines[activeLyricIndex], getLyricTime(), isPlaying);
        pushDesktopLyricTime(getLyricTime(), isPlaying);
      });
      unCmd = await listen<string>("desktop-lyric-command", (event) => {
        const cmd = event.payload;
        if (cmd === "toggle") void togglePlay();
        else if (cmd === "next") void playByQueueOffset(1);
        else if (cmd === "prev") void playByQueueOffset(-1);
      });
    })();
    return () => {
      unReady?.();
      unCmd?.();
    };
  }, [
    desktopLyricOn,
    activeLyricIndex,
    lyricLines,
    isPlaying,
    getLyricTime,
    togglePlay,
    playByQueueOffset,
    desktopLyricStyle,
  ]);

  // 系统托盘命令（Rust 托盘菜单 / 图标点击经 "tray-command" 事件转来）：驱动播放。
  useEffect(() => {
    if (!isTauri) return;
    let unCmd: (() => void) | undefined;
    (async () => {
      const { listen } = await import("@tauri-apps/api/event");
      unCmd = await listen<string>("tray-command", (event) => {
        const cmd = event.payload;
        if (cmd === "toggle") void togglePlay();
        else if (cmd === "next") void playByQueueOffset(1);
        else if (cmd === "prev") void playByQueueOffset(-1);
      });
    })();
    return () => unCmd?.();
  }, [togglePlay, playByQueueOffset]);

  // 系统媒体集成（MediaSession）：锁屏/系统媒体浮层/媒体键。
  useEffect(() => {
    if (typeof navigator === "undefined" || !("mediaSession" in navigator)) return;
    const ms = navigator.mediaSession;
    if (currentSong) {
      const artwork = currentCover
        ? [
            { src: currentCover, sizes: "512x512", type: "image/jpeg" },
            { src: currentCover, sizes: "256x256", type: "image/jpeg" },
          ]
        : undefined;
      ms.metadata = new MediaMetadata({
        title: currentSong.title || "未知歌曲",
        artist: currentSong.artist || "未知歌手",
        album: currentSong.album || currentSong.sourceName || "",
        artwork,
      });
    } else {
      ms.metadata = null;
    }
    ms.playbackState = isPlaying ? "playing" : currentSong ? "paused" : "none";
  }, [currentSong, currentCover, isPlaying]);

  // MediaSession 动作处理器（媒体键 / 锁屏按钮）。
  useEffect(() => {
    if (typeof navigator === "undefined" || !("mediaSession" in navigator)) return;
    const ms = navigator.mediaSession;
    const set = (action: MediaSessionAction, handler: MediaSessionActionHandler | null) => {
      try {
        ms.setActionHandler(action, handler);
      } catch {
        // 个别浏览器不支持某 action，忽略。
      }
    };
    set("play", () => void togglePlay());
    set("pause", () => void togglePlay());
    set("previoustrack", () => void playByQueueOffset(-1));
    set("nexttrack", () => void playByQueueOffset(1));
    set("seekto", (details) => {
      if (typeof details.seekTime === "number" && audioRef.current) {
        audioRef.current.currentTime = details.seekTime;
        setCurrentTime(details.seekTime);
      }
    });
    return () => {
      for (const action of [
        "play",
        "pause",
        "previoustrack",
        "nexttrack",
        "seekto",
      ] as MediaSessionAction[]) {
        set(action, null);
      }
    };
  }, [togglePlay, playByQueueOffset]);

  // 同步播放进度到 MediaSession（系统浮层进度条）。
  useEffect(() => {
    if (typeof navigator === "undefined" || !("mediaSession" in navigator)) return;
    if (!("setPositionState" in navigator.mediaSession)) return;
    const dur = duration || currentSong?.durationSec || 0;
    if (!dur || !Number.isFinite(dur)) return;
    try {
      navigator.mediaSession.setPositionState({
        duration: dur,
        position: Math.min(currentTime, dur),
        playbackRate: playbackRate || 1,
      });
    } catch {
      // position > duration 等边界情况会抛，忽略。
    }
  }, [currentTime, duration, currentSong, playbackRate]);

  // 应用内键盘快捷键(对齐 SPlayer:空格播放/暂停、方向键快进退/切歌、上下音量、M 静音、L 收藏)。
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      const target = event.target as HTMLElement | null;
      if (
        target &&
        (target.tagName === "INPUT" ||
          target.tagName === "TEXTAREA" ||
          target.tagName === "SELECT" ||
          target.isContentEditable)
      ) {
        return;
      }
      const audio = audioRef.current;
      switch (event.code) {
        case "Space":
          event.preventDefault();
          void togglePlay();
          break;
        case "ArrowRight":
          if (event.ctrlKey || event.metaKey) void playByQueueOffset(1);
          else if (audio) seekTo(Math.min((audio.currentTime || 0) + 5, audio.duration || 0));
          break;
        case "ArrowLeft":
          if (event.ctrlKey || event.metaKey) void playByQueueOffset(-1);
          else if (audio) seekTo(Math.max((audio.currentTime || 0) - 5, 0));
          break;
        case "ArrowUp":
          event.preventDefault();
          setVolume(Math.min(1, (audio?.volume ?? volume) + 0.05));
          break;
        case "ArrowDown":
          event.preventDefault();
          setVolume(Math.max(0, (audio?.volume ?? volume) - 0.05));
          break;
        case "KeyM": {
          const v = audio?.volume ?? volume;
          if (v > 0) {
            muteRestoreRef.current = v;
            setVolume(0);
          } else {
            setVolume(muteRestoreRef.current || 0.8);
          }
          break;
        }
        case "KeyL":
          if (currentSong) toggleFavorite(currentSong);
          break;
        default:
          break;
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [togglePlay, playByQueueOffset, seekTo, setVolume, volume, currentSong, toggleFavorite]);

  const isPlayerRoute = view === "player";

  return (
    <div
      className="music-page relative h-full overflow-hidden bg-ink text-cream"
      style={
        {
          "--music-accent": coverColor ? `rgb(${coverColor.accent})` : "var(--ember)",
          "--music-accent-rgb": coverColor ? coverColor.accent : "255, 107, 53",
          "--music-accent-deep": coverColor ? `rgb(${coverColor.deep})` : "#1a0f0a",
        } as React.CSSProperties
      }
    >
      <div
        aria-hidden
        className="pointer-events-none absolute inset-0 opacity-80"
        style={{
          background:
            "linear-gradient(180deg, rgba(255,107,53,0.08), transparent 32%), linear-gradient(180deg, rgba(13,13,13,0.52), #0D0D0D 58%, #090909)",
        }}
      />

      {/* 始终挂载的双 deck 播放引擎 —— 切换路由（含全屏播放页）不会中断播放。
          两个 <audio> 用于真·重叠 crossfade；事件只认活动 deck，避免淡出中的旧 deck
          误触发 onEnded/onTimeUpdate（src 全程命令式设置，不绑 audioUrl）。 */}
      {[0, 1].map((deck) => (
        <audio
          key={deck}
          ref={(el) => {
            deckEls.current[deck] = el;
          }}
          preload="metadata"
          onLoadedMetadata={(event) => {
            if (deck === activeDeckRef.current) setDuration(event.currentTarget.duration || 0);
          }}
          onDurationChange={(event) => {
            if (deck === activeDeckRef.current) setDuration(event.currentTarget.duration || 0);
          }}
          onTimeUpdate={(event) => {
            if (deck === activeDeckRef.current)
              handleAudioTime(
                event.currentTarget.currentTime || 0,
                event.currentTarget.duration || 0
              );
          }}
          onLoadStart={() => {
            if (deck === activeDeckRef.current) setIsBuffering(true);
          }}
          onWaiting={() => {
            if (deck === activeDeckRef.current) setIsBuffering(true);
          }}
          onStalled={() => {
            if (deck === activeDeckRef.current) setIsBuffering(true);
          }}
          onCanPlay={() => {
            if (deck === activeDeckRef.current) setIsBuffering(false);
          }}
          onCanPlayThrough={() => {
            if (deck === activeDeckRef.current) setIsBuffering(false);
          }}
          onPlaying={() => {
            if (deck === activeDeckRef.current) {
              setIsBuffering(false);
              setIsPlaying(true);
            }
          }}
          onPlay={() => {
            if (deck === activeDeckRef.current) setIsPlaying(true);
          }}
          onPause={() => {
            if (deck === activeDeckRef.current) setIsPlaying(false);
          }}
          onEnded={() => {
            if (deck === activeDeckRef.current) void handleEnded();
          }}
          onError={() => {
            if (deck === activeDeckRef.current) setIsBuffering(false);
          }}
        />
      ))}

      <div className="relative z-10 h-full min-h-0 flex overflow-hidden">
        {!isPlayerRoute && enabledSources.length > 0 && (
          <MusicSidebar
            view={view}
            libraryTab={libraryTab}
            playlists={playlists}
            onView={setView}
            onLibrary={(tab) => {
              setLibraryTab(tab);
              setView("library");
            }}
            onOpenPlaylist={() => {
              setLibraryTab("playlists");
              setView("library");
            }}
            onCreatePlaylist={() => {
              const id = createPlaylist("新建歌单");
              updatePlaylist(id, { name: `歌单 ${playlists.length + 1}` });
              setLibraryTab("playlists");
              setView("library");
            }}
            onOpenSources={() => setSourceDialogOpen(true)}
          />
        )}

        <div className="relative z-10 flex-1 min-w-0 h-full flex flex-col overflow-hidden">
        {!isPlayerRoute && (
          <header className="music-topbar relative z-30 shrink-0 px-4 sm:px-6">
            <div className="h-16 flex items-center gap-3">
              {/* 搜索栏 */}
              <div
                ref={searchBoxRef}
                className="relative min-w-0 flex-1 max-w-md"
                onKeyDown={(event) => {
                  if (event.key === "Escape") setSearchPanelOpen(false);
                }}
              >
                <div className="search-field-shell music-search-field h-10 w-full flex items-center gap-2 px-3">
                  <IconSearch size={16} className="text-cream-faint shrink-0" />
                  <input
                    value={keyword}
                    onChange={(event) => setKeyword(event.target.value)}
                    onFocus={() => setSearchPanelOpen(true)}
                    onClick={() => setSearchPanelOpen(true)}
                    onKeyDown={(event) => {
                      if (event.key === "Enter") {
                        void doSearch(1, keyword);
                      }
                    }}
                    placeholder={defaultKeyword ? `搜索：${defaultKeyword}` : "搜索歌曲、歌手、歌单"}
                    className="search-field-input min-w-0 flex-1 bg-transparent text-sm text-cream placeholder:text-cream-faint"
                  />
                  {keyword && (
                    <button
                      type="button"
                      onClick={() => {
                        setKeyword("");
                        setResults([]);
                        setView("discover");
                      }}
                      className="text-cream-faint hover:text-cream"
                      title="清除"
                    >
                      <IconClose size={14} />
                    </button>
                  )}
                </div>

                {searchPanelOpen && (
                  <div
                    className="absolute inset-x-0 top-full mt-2 max-h-[min(32rem,calc(100dvh-9rem))] overflow-y-auto overscroll-contain rounded-xl shadow-2xl empty:hidden"
                    style={{
                      background: "rgba(22,24,29,0.98)",
                      border: "1px solid var(--cream-line)",
                      backdropFilter: "blur(20px)",
                    }}
                  >
                    {/* 实时联想（网易 /search/suggest，输入时防抖拉取）。优先级最高，置顶。 */}
                    {searchSuggestions.length > 0 && (
                      <div className="p-2 border-b" style={{ borderColor: "var(--cream-line)" }}>
                        {searchSuggestions.map((item, index) => (
                          <button
                            key={index}
                            type="button"
                            onClick={() => {
                              setKeyword(item);
                              setSearchSuggestions([]);
                              void doSearch(1, item);
                            }}
                            className="flex w-full items-center gap-2.5 rounded-lg px-3 py-2 text-left text-sm text-cream-dim transition-colors hover:bg-[rgba(242,232,213,0.07)] hover:text-cream"
                          >
                            <IconSearch size={14} className="shrink-0 text-cream-faint" />
                            <span className="min-w-0 flex-1 truncate">{item}</span>
                          </button>
                        ))}
                      </div>
                    )}

                    {/* Recent Searches */}
                    {recentSearches.length > 0 && (
                      <div className="p-4 border-b" style={{ borderColor: "var(--cream-line)" }}>
                        <div className="flex items-center justify-between mb-3">
                          <h3 className="text-xs font-semibold text-cream-dim">近期搜索</h3>
                          <button
                            type="button"
                            onClick={clearRecentSearches}
                            className="text-xs text-cream-faint hover:text-ember"
                          >
                            清空
                          </button>
                        </div>
                        <div className="flex flex-wrap gap-2">
                          {recentSearches.map((item, index) => (
                            <button
                              key={index}
                              type="button"
                              onClick={() => {
                                setKeyword(item);
                                void doSearch(1, item);
                              }}
                              className="px-3 py-1.5 rounded-full text-xs transition-colors"
                              style={{
                                background: "rgba(242,232,213,0.08)",
                                border: "1px solid var(--cream-line)",
                                color: "var(--cream-dim)",
                              }}
                            >
                              {item}
                            </button>
                          ))}
                        </div>
                      </div>
                    )}

                    {/* 网易热搜榜（真接口 /search/hot/detail；无网易源时下方 LX 热门搜索兜底） */}
                    {recommendedKeywords.length > 0 && (
                      <div className="p-4 border-b" style={{ borderColor: "var(--cream-line)" }}>
                        <h3 className="text-xs font-semibold text-cream-dim mb-3">网易热搜</h3>
                        <div className="flex flex-wrap gap-2">
                          {recommendedKeywords.map((item, index) => (
                            <button
                              key={index}
                              type="button"
                              onClick={() => {
                                setKeyword(item);
                                void doSearch(1, item);
                              }}
                              className="px-3 py-1.5 rounded-full text-xs transition-colors"
                              style={{
                                background: "rgba(255,129,97,0.12)",
                                border: "1px solid rgba(255,129,97,0.3)",
                                color: "var(--ember)",
                              }}
                            >
                              {item}
                            </button>
                          ))}
                        </div>
                      </div>
                    )}

                    {/* Hot Searches */}
                    {hotSearch.length > 0 && (
                      <div className="p-4">
                        <h3 className="text-xs font-semibold text-cream-dim mb-3">热门搜索</h3>
                        <div className="space-y-1">
                          {hotSearch.slice(0, 8).map((item, index) => (
                            <button
                              key={`${item.source}:${item.keyword}`}
                              type="button"
                              onClick={() => {
                                setKeyword(item.keyword);
                                void doSearch(1, item.keyword);
                              }}
                              className="w-full px-3 py-2 rounded-lg text-left text-sm transition-colors hover:bg-cream-pale flex items-center gap-2"
                            >
                              <span
                                className="font-mono text-xs w-5 text-center"
                                style={{ color: index < 3 ? "var(--ember)" : "var(--cream-faint)" }}
                              >
                                {index + 1}
                              </span>
                              <span style={{ color: "var(--cream)" }}>{item.keyword}</span>
                            </button>
                          ))}
                        </div>
                      </div>
                    )}
                  </div>
                )}
              </div>

              <div className="ml-auto flex items-center gap-2 sm:gap-3">
                <button
                  type="button"
                  onClick={() => setDrawer("settings")}
                  className="music-icon-pill"
                  title="设置"
                >
                  <IconSettings size={16} />
                  <span className="hidden sm:inline">设置</span>
                </button>
              </div>
            </div>
          </header>
        )}

        {isPlayerRoute ? (
          <PlayerView
            currentSong={currentSong}
            currentCover={currentCover}
            isPlaying={isPlaying}
            isBuffering={isBuffering}
            resolving={resolving}
            currentTime={currentTime}
            duration={duration || currentSong?.durationSec || 0}
            volume={volume}
            quality={quality}
            playMode={playMode}
            queue={queue}
            lyricLines={lyricLines}
            getAudioTime={getLyricTime}
            lyricShowTrans={lyricShowTrans}
            lyricShowRoma={lyricShowRoma}
            lyricFontScale={lyricFontScale}
            showSpectrum={showSpectrum}
            sleepTimerEndAt={sleepTimerEndAt}
            sleepRemaining={sleepRemaining}
            sleepAfterCurrent={sleepAfterCurrent}
            playbackRate={playbackRate}
            favorite={!!currentSong && isFavorite(currentSong)}
            onBack={() => navigate(-1)}
            onTogglePlay={() => void togglePlay()}
            onPrev={() => void playByQueueOffset(-1)}
            onNext={() => void playByQueueOffset(1)}
            onSeek={seekTo}
            onVolume={setVolume}
            onQuality={(next) => void changeQuality(next)}
            onPlayMode={playMode_cycle}
            onFavorite={() => currentSong && toggleFavorite(currentSong)}
            onDownload={downloadCurrentSong}
            onAddToPlaylist={setAddToPlaylistSong}
            onPlayFromQueue={(song) => void playSong(song, queue)}
            onRemoveQueue={(song) => removeFromQueue(musicSongKey(song))}
            onClearQueue={clearQueue}
            onSpectrum={setShowSpectrum}
            onSleep={(minutes) =>
              setSleepTimerEndAt(minutes > 0 ? Date.now() + minutes * 60 * 1000 : null)
            }
            onSleepAfterCurrent={setSleepAfterCurrent}
            onPlaybackRate={setPlaybackRate}
            desktopLyricOn={desktopLyricOn}
            onDesktopLyric={() => void toggleDesktopLyric()}
            desktopLyricAvailable={isTauri}
            abLoop={abLoop}
            onAbLoop={cycleAbLoop}
            extrasSource={extrasSource}
            lxSource={discoverySource}
            onPlaySong={(song) => void playSong(song, [song])}
            onOpenPlaylist={(summary) => void openNeteasePlaylist(summary)}
          />
        ) : (
          <main className="music-scroll flex-1 min-h-0 overflow-y-auto px-4 sm:px-6 pt-3 pb-5">
            <div className="w-full">
              {error && (
                <div
                  className="mb-4 rounded-lg px-4 py-3 text-sm text-ember"
                  style={{
                    border: "1px solid rgba(255,107,53,0.36)",
                    background: "rgba(255,107,53,0.08)",
                  }}
                >
                  {error}
                </div>
              )}

              {enabledSources.length === 0 ? (
                <EmptyMusicState onOpenSource={() => setSourceDialogOpen(true)} />
              ) : view === "artist" ? (
                <ArtistView
                  name={artistParams?.name || "歌手"}
                  songs={artistSongs}
                  albums={artistAlbums}
                  similar={artistSimilar}
                  loading={artistLoading}
                  meta={artistMeta}
                  restricted={artistRestricted}
                  currentSong={currentSong}
                  isPlaying={isPlaying}
                  isFavorite={isFavorite}
                  onBack={() => navigate(-1)}
                  onPlay={(song) => void playSong(song, artistSongs)}
                  onPlayAll={() =>
                    artistSongs[0] && void playSong(artistSongs[0], artistSongs)
                  }
                  onFavorite={toggleFavorite}
                  onQueue={appendToQueue}
                  onAddToPlaylist={setAddToPlaylistSong}
                  onOpenAlbum={(album, artist, id, lx) =>
                    openAlbum(
                      album,
                      artist,
                      id,
                      lx ? { src: lx.src, platform: lx.platform, albumId: id || "" } : undefined
                    )
                  }
                  onOpenArtist={(artist) => openArtist(artist)}
                />
              ) : view === "album" ? (
                <AlbumView
                  name={albumParams?.name || "专辑"}
                  artist={albumArtist}
                  cover={albumMeta?.cover}
                  songs={albumSongs}
                  loading={albumLoading}
                  restricted={albumRestricted}
                  currentSong={currentSong}
                  isPlaying={isPlaying}
                  isFavorite={isFavorite}
                  onBack={() => navigate(-1)}
                  onPlay={(song) => void playSong(song, albumSongs)}
                  onPlayAll={() =>
                    albumSongs[0] && void playSong(albumSongs[0], albumSongs)
                  }
                  onFavorite={toggleFavorite}
                  onQueue={appendToQueue}
                  onAddToPlaylist={setAddToPlaylistSong}
                  relatedArtist={albumArtist}
                  relatedWorks={albumArtistWorks}
                  onPlayRelated={(song) => openAlbum(song.album || "", song.artist)}
                  onOpenArtist={(artist) => openArtist(artist)}
                />
              ) : view === "songlist" ? (
                <SonglistView
                  item={openedSonglist}
                  songs={songlistDetailSongs}
                  loading={songlistDetailLoading}
                  currentSong={currentSong}
                  isPlaying={isPlaying}
                  isFavorite={isFavorite}
                  onBack={() => navigate(-1)}
                  onPlay={(song) => void playSong(song, songlistDetailSongs)}
                  onPlayAll={() =>
                    songlistDetailSongs[0] &&
                    void playSong(songlistDetailSongs[0], songlistDetailSongs)
                  }
                  onFavorite={toggleFavorite}
                  onQueue={appendToQueue}
                  onAddToPlaylist={setAddToPlaylistSong}
                  relatedArtist={relatedArtist}
                  relatedWorks={relatedWorks}
                  onPlayRelated={(song) => void playSong(song, relatedWorks)}
                />
              ) : view === "songlists" ? (
                <SonglistsView
                  source={discoveryCapableSource}
                  loading={songlistLoading}
                  songlists={songlists}
                  tags={songTags}
                  sorts={songSorts}
                  selectedTag={selectedTag}
                  selectedSort={selectedSort}
                  keyword={songlistKeyword}
                  searchResults={songlistSearchResults}
                  searching={songlistSearching}
                  onKeyword={setSonglistKeyword}
                  onSearch={(q) => void searchSonglists(q)}
                  onTag={(tagId) => {
                    setSelectedTag(tagId);
                    void loadSonglists(tagId, selectedSort);
                  }}
                  onSort={(sortId) => {
                    setSelectedSort(sortId);
                    void loadSonglists(selectedTag, sortId);
                  }}
                  onOpenSonglist={(item) => void openSonglist(item)}
                />
              ) : view === "discover" ? (
                <DiscoverView
                  source={discoveryCapableSource}
                  loading={discoveryLoading}
                  currentSong={currentSong}
                  currentCover={currentCover}
                  isPlaying={isPlaying}
                  resolving={resolving}
                  hotSearch={hotSearch}
                  banners={banners}
                  homepageBlocks={homepageBlocks}
                  boards={boards}
                  selectedBoard={selectedBoard}
                  boardSongs={boardSongs}
                  boardLoading={boardLoading}
                  chartCards={chartCards}
                  favorites={favorites}
                  songlists={songlists}
                  onSearch={(q) => {
                    setKeyword(q);
                    void doSearch(1, q);
                  }}
                  onReload={() => void loadDiscovery()}
                  onBoard={(board) => void loadBoardSongs(board)}
                  onPlay={(song, songs) => void playSong(song, songs)}
                  onQueue={appendToQueue}
                  onFavorite={toggleFavorite}
                  isFavorite={isFavorite}
                  onAddToPlaylist={setAddToPlaylistSong}
                  onOpenSonglist={(item) => void openSonglist(item)}
                  onMore={() => setView("songlists")}
                />
              ) : view === "search" ? (
                <SearchView
                  keyword={keyword}
                  activeSourceId={activeSourceId}
                  sources={sources}
                  searching={searching}
                  results={results}
                  hasMore={hasMore}
                  page={page}
                  currentSong={currentSong}
                  isFavorite={isFavorite}
                  onActiveSource={setActiveSource}
                  onLoadMore={() => void doSearch(page + 1)}
                  onPlay={(song) => void playSong(song, results)}
                  onFavorite={toggleFavorite}
                  onQueue={appendToQueue}
                  onAddToPlaylist={setAddToPlaylistSong}
                  onOpenAlbum={(album, artist) => openAlbum(album, artist)}
                  onOpenAlbumSong={(song) => {
                    // LX 源歌曲带 albumId+platform → 走 getLxAlbumSongs 路由；否则按文本派生。
                    const lx =
                      song.sourceId && song.albumId && song.platform
                        ? { src: song.sourceId, platform: song.platform, albumId: song.albumId }
                        : undefined;
                    openAlbum(song.album || "", song.artist, undefined, lx);
                  }}
                  onOpenArtist={(artist) => openArtist(artist)}
                  onClose={() => {
                    setKeyword("");
                    setResults([]);
                    setView("discover");
                  }}
                  extrasSource={extrasSource}
                  onOpenPlaylist={(summary) => void openNeteasePlaylist(summary)}
                />
              ) : view === "library" ? (
                <LibraryView
                  tab={libraryTab}
                  onTab={setLibraryTab}
                  favorites={favorites}
                  history={history}
                  playlists={playlists}
                  currentSong={currentSong}
                  isPlaying={isPlaying}
                  isFavorite={isFavorite}
                  onPlay={(song, songs) => void playSong(song, songs)}
                  onFavorite={toggleFavorite}
                  onQueue={appendToQueue}
                  onAddToPlaylist={setAddToPlaylistSong}
                  onClearHistory={() => void clearAllHistory()}
                  onCreatePlaylist={() => {
                    const id = createPlaylist("新建歌单");
                    updatePlaylist(id, { name: `歌单 ${playlists.length + 1}` });
                  }}
                  onImportPlaylist={() => setImportOpen(true)}
                  onDeletePlaylist={(id) => void deletePlaylist(id)}
                  onClearPlaylist={(id) => clearPlaylist(id)}
                  onRemoveFromPlaylist={removeFromPlaylist}
                  librarySongs={librarySongs}
                  downloads={downloadItems}
                  onRemoveDownload={removeDownload}
                  onClearDownloads={clearDownloads}
                />
              ) : view === "recommend" ? (
                <RecommendView
                  songs={recommendSongs}
                  loading={discoveryLoading}
                  currentSong={currentSong}
                  isPlaying={isPlaying}
                  isFavorite={isFavorite}
                  onPlayAll={() =>
                    recommendSongs[0] &&
                    void playSong(recommendSongs[0], recommendSongs)
                  }
                  onReload={() => {
                    void loadDiscovery();
                    void loadNeteaseRecommend();
                  }}
                  onPlay={(song, songs) => void playSong(song, songs)}
                  onFavorite={toggleFavorite}
                  onQueue={appendToQueue}
                  onAddToPlaylist={setAddToPlaylistSong}
                />
              ) : view === "toplist" ? (
                <ToplistView
                  boards={boards}
                  chartCards={chartCards}
                  selectedBoard={selectedBoard}
                  boardSongs={boardSongs}
                  boardLoading={boardLoading}
                  currentSong={currentSong}
                  isPlaying={isPlaying}
                  isFavorite={isFavorite}
                  onBoard={(board) => void loadBoardSongs(board)}
                  onPlay={(song, songs) => void playSong(song, songs)}
                  onFavorite={toggleFavorite}
                  onQueue={appendToQueue}
                  onAddToPlaylist={setAddToPlaylistSong}
                />
              ) : view === "artists" ? (
                <ArtistsView source={extrasSource} onOpenArtist={(id) => openArtistById(id)} />
              ) : view === "mv" ? (
                <MvView source={extrasSource} onPlay={(mv) => void playMv(mv)} />
              ) : view === "radio" ? (
                <RadioView source={extrasSource} onOpenRadio={(radio) => void openRadio(radio)} />
              ) : view === "playlist-square" ? (
                <PlaylistSquareView
                  source={extrasSource}
                  onOpenSonglist={(item) => void openSonglist(item)}
                />
              ) : view === "new-albums" ? (
                <NewAlbumsView
                  source={extrasSource}
                  onOpenAlbum={(item) =>
                    openAlbum(item.name, item.author, item.id)
                  }
                />
              ) : view === "local" ? (
                <LocalView
                  currentSong={currentSong}
                  isPlaying={isPlaying}
                  isFavorite={isFavorite}
                  onPlay={(song, songs) => void playSong(song, songs)}
                  onFavorite={toggleFavorite}
                  onQueue={appendToQueue}
                  onAddToPlaylist={setAddToPlaylistSong}
                />
              ) : (
                <SourcesView
                  sources={sources}
                  activeSourceId={activeSourceId}
                  onActive={setActiveSource}
                  onOpen={() => setSourceDialogOpen(true)}
                  onToggle={toggleSource}
                  onDelete={(source) => void deleteSource(source)}
                  onRename={(source, name) => updateSource(source.id, { name })}
                />
              )}
            </div>
          </main>
        )}

        {!isPlayerRoute && (
          <PlayerBar
            currentSong={currentSong}
            audioUrl={audioUrl}
            currentCover={currentCover}
            isPlaying={isPlaying}
            isBuffering={isBuffering}
            resolving={resolving}
            currentTime={currentTime}
            duration={duration || currentSong?.durationSec || 0}
            volume={volume}
            quality={quality}
            playMode={playMode}
            queueCount={queue.length}
            activeLyric={lyricLines[activeLyricIndex]}
            showSpectrum={showSpectrum}
            sleepRemaining={sleepRemaining}
            onTogglePlay={() => void togglePlay()}
            onPrev={() => void playByQueueOffset(-1)}
            onNext={() => void playByQueueOffset(1)}
            onSeek={seekTo}
            onVolume={setVolume}
            onQuality={(next) => void changeQuality(next)}
            onPlayMode={playMode_cycle}
            onFavorite={() => currentSong && toggleFavorite(currentSong)}
            favorite={!!currentSong && isFavorite(currentSong)}
            onDownload={downloadCurrentSong}
            onOpenPlayer={() => setView("player")}
            onOpenQueue={() => setDrawer("queue")}
            onOpenLyrics={() => setDrawer("lyrics")}
            onOpenSettings={() => setDrawer("settings")}
          />
        )}
        </div>
      </div>

      {drawer && (
        <MusicDrawer
          drawer={drawer}
          queue={queue}
          currentSong={currentSong}
          lyricLines={lyricLines}
          getAudioTime={getLyricTime}
          lyricShowTrans={lyricShowTrans}
          lyricShowRoma={lyricShowRoma}
          lyricFontScale={lyricFontScale}
          lyricOffset={currentLyricOffset}
          onLyricShowTrans={setLyricShowTrans}
          onLyricShowRoma={setLyricShowRoma}
          onLyricFontScale={setLyricFontScale}
          onLyricOffset={(delta) =>
            currentSong &&
            setLyricOffset(musicSongKey(currentSong), currentLyricOffset + delta)
          }
          quality={quality}
          proxyEnabled={proxyEnabled}
          showSpectrum={showSpectrum}
          eqEnabled={eqEnabled}
          eqPreset={eqPreset}
          eqGains={eqGains}
          onEqToggle={setEqEnabled}
          onEqPreset={setEqPreset}
          onEqGain={setEqGain}
          desktopLyricOn={desktopLyricOn}
          onDesktopLyric={() => void toggleDesktopLyric()}
          desktopLyricStyle={desktopLyricStyle}
          onDesktopLyricStyle={setDesktopLyricStyle}
          sleepTimerEndAt={sleepTimerEndAt}
          sleepRemaining={sleepRemaining}
          onClose={() => setDrawer(null)}
          onPlay={(song) => void playSong(song, queue)}
          onRemoveQueue={(song) => removeFromQueue(musicSongKey(song))}
          onClearQueue={clearQueue}
          isFavorite={isFavorite}
          onFavorite={toggleFavorite}
          onAddToPlaylist={setAddToPlaylistSong}
          onSeek={seekTo}
          onQuality={(next) => void changeQuality(next)}
          onProxy={setProxyEnabled}
          onSpectrum={setShowSpectrum}
          replayGainEnabled={replayGainEnabled}
          onReplayGain={setReplayGainEnabledStore}
          crossfadeSec={crossfadeSec}
          onCrossfadeSec={setCrossfadeSec}
          onSleep={(minutes) =>
            setSleepTimerEndAt(minutes > 0 ? Date.now() + minutes * 60 * 1000 : null)
          }
        />
      )}

      {sourceDialogOpen && (
        <SourceDialog
          sources={sources}
          onClose={() => setSourceDialogOpen(false)}
          onInstall={(source) => installSource(source)}
          onToggle={toggleSource}
          onDelete={(source) => void deleteSource(source)}
          onRename={(source, name) => updateSource(source.id, { name })}
        />
      )}

      {mvPlay && (
        <MvModal url={mvPlay.url} title={mvPlay.title} onClose={() => setMvPlay(null)} />
      )}

      {importOpen && (
        <ImportPlaylistDialog
          busy={importBusy}
          onClose={() => setImportOpen(false)}
          onImport={(input) => void importPlaylist(input)}
        />
      )}

      {addToPlaylistSong && (
        <AddToPlaylistDialog
          song={addToPlaylistSong}
          playlists={playlists}
          newPlaylistName={newPlaylistName}
          onName={setNewPlaylistName}
          onClose={() => setAddToPlaylistSong(null)}
          onAdd={(playlistId) => handleAddToPlaylist(playlistId, addToPlaylistSong)}
          onCreate={handleCreatePlaylistForSong}
        />
      )}
    </div>
  );
}
