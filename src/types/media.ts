import type { ScriptEpisode } from "@/source-script/types";

export type MediaKind = "video" | "live";

export interface MediaItem {
  id: string;
  kind: MediaKind;
  title: string;
  poster?: string;
  /** 封面防盗链请求头（UA / Referer）。有则封面走 wrapImage 代理带上,绕 CDN 403。 */
  posterHeaders?: Record<string, string>;
  url?: string;
  streamType?: "auto" | "mp4" | "hls" | "dash" | "flv" | "chunked-mp4" | "sample-aes-mp4" | "agora-rtc";
  headers?: Record<string, string>;
  /** 点播插件为当前播放地址选择的 dyproxy 传输方式。 */
  http2?: boolean;
  duration?: number;
  sourceId?: string;
  sourceName?: string;
  /** NetLive 平台 id。直播推荐流透传给播放器，用于按平台应用代理策略。 */
  netlivePlatform?: string;
  /** NetLive 房间 id。直播推荐流按需 resolve 实际播放地址。 */
  netliveRoomId?: string;
  author?: string;
  description?: string;
  year?: string;
  remarks?: string;
  /** 类型标签（用于推荐 type_match） */
  typeName?: string;

  /**
   * Agora WebRTC 凭证 —— `streamType==="agora-rtc"` 时必填,透传自 NetLiveStream。
   * ArtPlayerHost 走 customType.agorartc 时读取并懒加载 agora-rtc-sdk-ng 加入频道。
   * `refresh` 让每次 attach 都拿全新 (token, uid),避免 UID_CONFLICT。
   */
  agora?: {
    appId: string;
    channelId: string;
    token: string;
    uid: number;
    refresh?: () => Promise<{ channelId: string; token: string; uid: number }>;
  };

  // —— 合集 / 选集相关（仅 video kind 在 VideoFeed 内使用） ——
  /** 该合集的所有集（来自 detail.playbacks[0].episodes） */
  episodes?: ScriptEpisode[];
  /** 集标题列表，缺省时回落到 "第N集" */
  episodesTitles?: string[];
  /** 当前正在播放的集索引，默认 0 */
  currentEpisodeIndex?: number;
  /** 用于回查 detail / 重 resolve */
  scriptKey?: string;
  vodId?: string;
}

export interface PlayProgress {
  itemId: string;
  position: number;
  duration: number;
  updatedAt: number;
}
