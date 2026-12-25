import { readHot, writeHot } from "@/lib/hotCache";
/**
 * 播放预解析缓存 —— 让「下一集 / 下一条」切换丝滑。
 *
 * 本项目是「单 ArtPlayer 实例 + art.switch」架构，做不到零缓冲无缝（那需要第二个
 * 隐藏播放器预热 HLS 缓冲）。这里做性价比最高的一层：把切换前最耗时的
 * `callResolvePlayUrl`（有的源要再请求一次拿真实地址）和 `callDetail` 结果提前算好、
 * 带 TTL 缓存。切集/切片时 usePlayback / useDetail 直接命中缓存，跳过「RESOLVING」等待。
 *
 * TTL：解析出的地址常带时效 token，故 TTL 取短（5min）；detail 变动少，取 10min。
 * 命中过期或没命中都会退回正常解析，最坏情况 = 现状，不会更差。
 */
import { callDetail, callResolvePlayUrl } from "@/source-script/runtime";
import type {
  ScriptDescriptor,
  ScriptDetailResult,
  ScriptResolveResult,
} from "@/source-script/types";

const RESOLVE_TTL = 5 * 60 * 1000;
const DETAIL_TTL = 10 * 60 * 1000;

// Keep promises and a small synchronous peek window in JS. The shared Rust
// cache owns settled responses; copying a hit must not extend a signed URL's TTL.
type Resolved = { value: ScriptResolveResult; expires: number };
const recent = new Map<string, Resolved>();
const resolving = new Map<string, Promise<ScriptResolveResult>>();
const details = new Map<string, Promise<ScriptDetailResult>>();

interface ResolveArgs {
  playUrl: string;
  sourceId?: string;
  episodeIndex?: number;
}

function resolveKey(desc: ScriptDescriptor, a: ResolveArgs): string {
  return "resolved:" + JSON.stringify([desc.key, desc.updatedAt, desc.installedAt, a.sourceId, a.playUrl]);
}

/** 同步窥探已缓存的解析结果（仅返回已 settle 的值）—— usePlayback 用它避免 RESOLVING 闪烁。 */
export function peekResolved(
  desc: ScriptDescriptor,
  a: ResolveArgs
): ScriptResolveResult | undefined {
  const e = recent.get(resolveKey(desc, a));
  return e && e.expires > Date.now() ? e.value : undefined;
}

/** 拿解析结果：命中新鲜缓存（含 in-flight 去重）直接复用，否则解析并写缓存。 */
export function getResolved(
  desc: ScriptDescriptor,
  a: ResolveArgs
): Promise<ScriptResolveResult> {
  const key = resolveKey(desc, a);
  const hit = peekResolved(desc, a);
  if (hit) return Promise.resolve(hit);
  const pending = resolving.get(key);
  if (pending) return pending;
  const task = (async () => {
    let entry = await readHot<Resolved>(key);
    if (!entry || entry.expires <= Date.now()) {
      const value = await callResolvePlayUrl(desc, a);
      entry = { value, expires: Date.now() + RESOLVE_TTL };
      void writeHot(key, entry, RESOLVE_TTL);
    }
    recent.delete(key);
    recent.set(key, entry);
    if (recent.size > 16) recent.delete(recent.keys().next().value!);
    return entry.value;
  })().finally(() => resolving.delete(key));
  resolving.set(key, task);
  return task;
}

/** 预取解析（fire-and-forget）。反复调用因去重而廉价。 */
export function prefetchResolved(desc: ScriptDescriptor, a: ResolveArgs): void {
  void getResolved(desc, a).catch(() => {});
}

/** 拿 detail：命中新鲜缓存直接复用，否则请求并写缓存。 */
export function getDetailCached(
  desc: ScriptDescriptor,
  vodId: string
): Promise<ScriptDetailResult> {
  const key = "detail:" + JSON.stringify([desc.key, desc.updatedAt, desc.installedAt, vodId]);
  const pending = details.get(key);
  if (pending) return pending;
  const task = (async () => {
    const cached = await readHot<ScriptDetailResult>(key);
    if (cached) return cached;
    const value = await callDetail(desc, { id: vodId });
    void writeHot(key, value, DETAIL_TTL);
    return value;
  })().finally(() => details.delete(key));
  details.set(key, task);
  return task;
}

function firstPlayableEpisodeArgs(
  detail: ScriptDetailResult
): ResolveArgs | undefined {
  const pb = detail.playbacks.find((p) => p.episodes.length > 0);
  if (!pb) return undefined;
  const ep = pb.episodes[0];
  const playUrl = typeof ep === "string" ? ep : ep.playUrl;
  const needResolve = typeof ep === "string" ? true : ep.needResolve !== false;
  if (!needResolve) return undefined;
  return { playUrl, sourceId: pb.sourceId, episodeIndex: 0 };
}

/** 预取同一 playback 里指定集的解析地址。 */
export function prefetchEpisode(
  desc: ScriptDescriptor,
  playback: ScriptDetailResult["playbacks"][number],
  epIdx: number
): void {
  const ep = playback.episodes[epIdx];
  if (ep === undefined) return;
  const playUrl = typeof ep === "string" ? ep : ep.playUrl;
  const needResolve = typeof ep === "string" ? true : ep.needResolve !== false;
  if (!needResolve) return;
  prefetchResolved(desc, {
    playUrl,
    sourceId: playback.sourceId,
    episodeIndex: epIdx,
  });
}

/** 预取「下一条视频」：先取它的 detail，再预取首集解析地址。 */
export function prefetchItem(desc: ScriptDescriptor, vodId: string): void {
  void getDetailCached(desc, vodId)
    .then((detail) => {
      const args = firstPlayableEpisodeArgs(detail);
      if (args) prefetchResolved(desc, args);
    })
    .catch(() => {});
}
