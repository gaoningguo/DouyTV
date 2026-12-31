import { invoke } from "@tauri-apps/api/core";
import type {
  ScriptFetchInit,
  ScriptFetchResponse,
  ScriptVerifyOptions,
} from "./types";
import { getActiveProxyUrl } from "@/stores/proxy";
import {
  isPoolActive,
  getCurrentPoolProxy,
  rotatePoolProxy,
} from "@/stores/proxyPool";

const isTauri =
  typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;

interface RustHttpResponse {
  url: string;
  status: number;
  headers: Record<string, string>;
  body: string;
}

type ChallengeKind = "cloudflare" | "safeline" | "wedos" | "waf";

function appendQuery(
  url: string,
  query?: Record<string, string | number | boolean | undefined | null>
): string {
  if (!query) return url;
  const sp = new URLSearchParams();
  for (const [k, v] of Object.entries(query)) {
    if (v === undefined || v === null) continue;
    sp.append(k, String(v));
  }
  const qs = sp.toString();
  if (!qs) return url;
  return url + (url.includes("?") ? "&" : "?") + qs;
}

function buildBody(init: ScriptFetchInit): {
  bodyStr: string | null;
  headers: Record<string, string>;
} {
  const headers = { ...(init.headers ?? {}) };
  let bodyStr: string | null = null;
  if (init.json !== undefined) {
    bodyStr = JSON.stringify(init.json);
    if (!headers["Content-Type"] && !headers["content-type"]) {
      headers["Content-Type"] = "application/json";
    }
  } else if (typeof init.body === "string") {
    bodyStr = init.body;
  } else if (init.body instanceof Uint8Array) {
    bodyStr = new TextDecoder().decode(init.body);
  }
  return { bodyStr, headers };
}

function makeResponse(
  url: string,
  status: number,
  headers: Record<string, string>,
  body: string
): ScriptFetchResponse {
  return {
    url,
    status,
    headers,
    ok: status >= 200 && status < 300,
    text: async () => body,
    json: async <T = unknown>() => JSON.parse(body) as T,
    bytes: async () => new TextEncoder().encode(body),
  };
}

/* ───────────────── 通用人机验证（CF / 雷池 SafeLine / 通用 WAF） ───────────────── */
//
// 统一拦截检测 → 弹出独立 WebView 窗口手工过验证 → Rust 会话罐持久化 Cookie + 锁定验证 UA
// → 自动切 HTTP/2 重试原请求一次。
//
// 关键不变量:
//   - 同一时间同 host 只跑一个 open_human_challenge，并发请求共享同一个 Promise
//   - 单次 scriptFetch 最多自动重试一次，绝不死循环
//   - 若用户直接关闭弹窗取消（重试仍被盾拦截），回滚未完成验证的脏 Cookie 并进入 15s 冷却期，
//     防止瀑布流 / 聚合搜索并发请求连续弹窗轰炸
//   - 一旦某站点通过人机验证，后续请求跳过代理池随机换 IP，保持出口与验证时一致

const challengeInFlight = new Map<string, Promise<boolean>>();
const challengeCooldownUntil = new Map<string, number>();
const verifiedHosts = new Set<string>();

const CHALLENGE_CANCEL_COOLDOWN_MS = 45_000;

function headerLookup(
  headers: Record<string, string>,
  name: string
): string | undefined {
  const target = name.toLowerCase();
  for (const [k, v] of Object.entries(headers)) {
    if (k.toLowerCase() === target) return v;
  }
  return undefined;
}

function isHtmlResponse(res: RustHttpResponse): boolean {
  const ct = (headerLookup(res.headers, "content-type") ?? "").toLowerCase();
  if (ct.includes("text/html") || ct.includes("application/xhtml")) return true;
  return /^\s*<(?:!doctype\s+html|html|head|meta|script)\b/i.test(res.body);
}

function extractHtmlTitle(body: string): string {
  const headSlice = body.length > 24_000 ? body.slice(0, 24_000) : body;
  const m = headSlice.match(/<title[^>]*>([\s\S]*?)<\/title>/i);
  return m ? m[1].replace(/\s+/g, " ").trim() : "";
}

/**
 * 判断 HTML 是否已经包含正常业务网页的正文结构（视频卡片、正文 `<article>`、`<video>` 或大量站内链接）。
 * 正常 200 业务页即使运行在 Cloudflare / WEDOS / 雷池反向代理后（带 `Server: wedos` 等响应头，
 * 或正文含 "powered"、"TikTok Challenge"、页脚 reCAPTCHA 徽章），也绝不能被误判为拦截页。
 */
function looksLikeRealContentHtml(body: string): boolean {
  if (
    /<article[\s>]|<video[\s>]|class=["'][^"']*(?:g1-collection-item|vod-list|module-items|swiper-slide|art_li|video-item|post-item)\b/i.test(
      body
    )
  ) {
    return true;
  }
  const links = body.match(/<a\s+[^>]*href=/gi);
  if (links && links.length >= 12) return true;
  const imgs = body.match(/<img\s+[^>]*src=/gi);
  return Boolean(imgs && imgs.length >= 6);
}

function isStaticServerErrorOrHardBan(status: number, body: string, title: string): boolean {
  // 纯静态 404/500/502/504 网关错误页，或明确无验证码组件的 Cloudflare 静态 IP 封禁页 ("Sorry, you have been blocked")
  if (status === 404 || status === 500 || status === 502 || status === 504) {
    return true;
  }
  if (
    /sorry,\s*you\s*have\s*been\s*blocked/i.test(body) &&
    !/cf-turnstile|window\._cf_chl_opt|challenge-platform\/h\//i.test(body)
  ) {
    return true;
  }
  if (
    /^(?:403\s+forbidden|404\s+not\s+found|502\s+bad\s+gateway|503\s+service\s+temporarily\s+unavailable|access\s+denied)$/i.test(
      title
    ) &&
    !/<(?:script|form|iframe|canvas)\b/i.test(body)
  ) {
    return true;
  }
  return false;
}

/**
 * 通用人机验证 / WAF 挑战页检测引擎（协议层 + 结构/行为层 + 全量主流厂商特征三合一）。
 *
 * 设计目标：新接入任何网站，不论其使用 Cloudflare、雷池 SafeLine、WEDOS/Altcha、AWS WAF、DataDome、
 * PerimeterX(HUMAN)、Imperva、Akamai、Kasada、DDoS-Guard、Sucuri、阿里云盾、腾讯云天御、加速乐、
 * 宝塔、安全狗、极验、网易易盾、顶象，还是**未知自研验证码 / 动态 JS PoW 盾**，均无需改代码即可自动识别。
 */
function detectHumanChallenge(
  res: RustHttpResponse,
  init: ScriptFetchInit
): ChallengeKind | null {
  if (init.skipChallenge) return null;
  // 3xx 未跟随重定向响应（noRedirect: true）本身不是挑战页
  if (res.status >= 300 && res.status < 400) return null;

  const status = res.status;
  const body = res.body ?? "";

  // ── 第 1 层：通用标准 WAF 挑战响应头 & 专属挑战状态码 ──
  const cfMit = (headerLookup(res.headers, "cf-mitigated") ?? "").toLowerCase();
  if (cfMit === "challenge") return "cloudflare";
  if (status === 468) return "safeline";
  const amznWaf = (
    headerLookup(res.headers, "x-amzn-waf-action") ?? ""
  ).toLowerCase();
  if (amznWaf === "challenge" || amznWaf === "captcha") return "waf";
  const ddHeader = (
    headerLookup(res.headers, "x-datadome") ?? ""
  ).toLowerCase();
  if (ddHeader === "protected" || Boolean(headerLookup(res.headers, "x-datadome-cid"))) {
    if (status === 403 || status === 429) return "waf";
  }

  const html = isHtmlResponse(res);
  if (!html) return null;

  const title = extractHtmlTitle(body);
  if (isStaticServerErrorOrHardBan(status, body, title)) {
    return null;
  }

  // 关键守卫：对于 HTTP 2xx 且非强制预期 JSON 的页面请求，只要已包含真实业务正文结构，一律视为正常网页放行
  if (status >= 200 && status < 300 && !init.expectJson) {
    if (body.length > 100_000 || looksLikeRealContentHtml(body)) {
      return null;
    }
  }

  const server = (headerLookup(res.headers, "server") ?? "").toLowerCase();
  const hasActiveVerifyDom =
    /<(?:script|form|iframe|canvas)\b|meta[^>]+http-equiv=["']?refresh/i.test(
      body
    );

  // ── 第 2 层：协议劫持检测（脚本明确请求 JSON 接口 expectJson: true，却被任意未知 WAF 替换成了带交互/脚本的 HTML 页） ──
  if (
    init.expectJson &&
    body.length < 180_000 &&
    hasActiveVerifyDom &&
    !looksLikeRealContentHtml(body)
  ) {
    return "waf";
  }

  // ── 第 3 层：国内外主流 WAF / 验证码组件精确指纹（快速通道） ──
  if (body.length < 180_000 && !looksLikeRealContentHtml(body)) {
    // 长亭雷池 SafeLine
    if (
      /\/\.safeline\/(?:challenge|captcha)|id=["']sl-challenge["']|safeline-challenge/i.test(
        body
      ) ||
      (/(?:safeline|chaitin|雷池)/i.test(body) &&
        /(?:人机验证|安全验证|滑动验证|点击验证|请完成验证|verifying your browser)/i.test(
          title + "\n" + body.slice(0, 8_000)
        ))
    ) {
      return "safeline";
    }

    // WEDOS Global Protection / Altcha PoW
    if (
      /<altcha-widget|\bdata-altcha\b/i.test(body) ||
      ((server.includes("wedos") ||
        /wedos\.protection|wedos\s+global\s+protection|wedos[-_]protection/i.test(
          body
        )) &&
        (/检测到您的浏览器存在异常活动|请完成下面的安全验证|unusual activity from your browser|complete the security verification/i.test(
          body
        ) ||
          /^(?:wedos\.protection|wedos\s+global\s+protection|security\s+verification|安全验证|人机验证)/i.test(
            title
          )))
    ) {
      return "wedos";
    }

    // Cloudflare Managed / Turnstile / JS Challenge
    const hasCfHeader =
      server.includes("cloudflare") ||
      Boolean(headerLookup(res.headers, "cf-ray"));
    if (
      (status === 403 || status === 429 || status === 503) &&
      hasCfHeader &&
      /window\._cf_chl_opt|\/cdn-cgi\/challenge-platform\/h\/|cf-chl-bypass|__cf_chl_|cf-turnstile|challenges\.cloudflare\.com\/turnstile|just a moment|enable javascript and cookies/i.test(
        body
      )
    ) {
      return "cloudflare";
    }

    // 全球及国内主流 WAF / 验证码组件集：
    // AWS WAF / DataDome / PerimeterX(HUMAN) / Imperva(Incapsula) / Akamai / Kasada / Sucuri / DDoS-Guard /
    // FriendlyCaptcha / mCaptcha / hCaptcha / reCAPTCHA / 极验 Geetest / 腾讯云天御 TCaptcha / 阿里云盾 /
    // 加速乐 / 宝塔 BTWAF / 安全狗 / 网易易盾 / 顶象
    if (
      /awsWafCookieDomainList|AwsWafIntegration|<awswaf-captcha|captcha-delivery\.com|datadome\.co\/captcha|_pxCaptcha|id=["']px-captcha["']|\/_Incapsula_Resource|kpsdk|sucuri_cloudproxy_js|check\.ddos-guard\.net|frc-captcha|mcaptcha|challenges\.cloudflare\.com\/turnstile|class=["'][^"']*cf-turnstile|js\.hcaptcha\.com\/1\/api\.js|class=["'][^"']*h-captcha|class=["'][^"']*g-recaptcha|static\.geetest\.com|initGeetest4?|tcaptcha\.qq\.com|TCaptcha\.js|\/btwaf[-_/]|btwaf_|bt_verify|防火墙正在检查您的访问|acw_sc__v2|aliyunwaf|__jsl_clearance|safedog|NECaptcha|yidun_panel|dx-captcha/i.test(
        body
      )
    ) {
      return "waf";
    }
  }

  // ── 第 4 层：与厂商无关的结构化 + 行为化通用检测（覆盖未知 / 自研 / 新型人机验证） ──
  const verifyLangRe =
    /人机验证|安全验证|访问验证|安全检查|安全校验|浏览器.*(?:检查|验证)|异常(?:活动|流量|访问)|请完成.*(?:验证|校验)|滑动.*验证|点击.*验证|点选.*验证|我是人类|访问受限|防火墙|just a moment|checking your browser|verifying your browser|verify (?:you are|that you are|human)|human verification|security (?:check|verification)|bot (?:check|protection|verification)|robot check|unusual (?:activity|traffic)|complete the (?:security|verification|captcha)|confirm you are (?:human|not a robot)|please wait while we|認証|ロボットではありません|セキュリティ確認|보안\s*확인/i;

  // 4a. 拦截状态码 (401 / 403 / 429 / 503 / 511) + 非正文短页 + 活跃脚本/表单 + 多语言验证语义
  if (
    (status === 401 ||
      status === 403 ||
      status === 429 ||
      status === 503 ||
      status === 511) &&
    body.length < 130_000 &&
    !looksLikeRealContentHtml(body) &&
    hasActiveVerifyDom &&
    verifyLangRe.test(title + "\n" + body.slice(0, 16_000))
  ) {
    return "waf";
  }

  // 4b. HTTP 200 通用软拦截（302 跳未知验证页 / 自研验证码页 / 纯前端算力 PoW + 种 Cookie 自动刷新盾）
  if (status === 200) {
    const imgCount = (body.match(/<img\s+[^>]*src=/gi) || []).length;
    const linkCount = (body.match(/<a\s+[^>]*href=/gi) || []).length;

    // 行为特征 1：纯 JS 算力/动态令牌盾（无正文、极少链接图片，脚本计算 Cookie / WebCrypto / Worker 后自动 reload/submit）
    if (
      body.length < 36_000 &&
      linkCount <= 4 &&
      imgCount <= 2 &&
      /<script\b/i.test(body) &&
      /(?:document\.cookie\s*=|crypto\.subtle|WebAssembly|new\s+Worker\b)/i.test(
        body
      ) &&
      /(?:location\.(?:reload|replace|assign)\s*\(|location\.href\s*=|\.submit\s*\(|http-equiv=["']?refresh)/i.test(
        body
      )
    ) {
      return "waf";
    }

    // 行为特征 2：200 交互式验证页（无正文、极少链接图片，标题或首屏具备明确人机验证提示且带表单/按钮/画布/内嵌框/组件）
    if (
      body.length < 80_000 &&
      linkCount <= 6 &&
      imgCount <= 3 &&
      /<(?:form|iframe|canvas|button|input)\b|-[a-z]*(?:captcha|widget|challenge)\b/i.test(
        body
      ) &&
      (verifyLangRe.test(title) ||
        (/检测到.*异常|完成.*验证|unusual (?:activity|traffic)|complete the .*verification|verify you are human|ロボットではありません/i.test(
          body.slice(0, 12_000)
        ) &&
          verifyLangRe.test(body.slice(0, 12_000))))
    ) {
      return "waf";
    }
  }

  return null;
}

function originOf(url: string): string | null {
  try {
    return new URL(url).origin + "/";
  } catch {
    return null;
  }
}

function hostOf(url: string): string | null {
  try {
    return new URL(url).hostname.toLowerCase();
  } catch {
    return null;
  }
}

function sameOrParentHost(a: string, b: string): boolean {
  return a === b || a.endsWith(`.${b}`) || b.endsWith(`.${a}`);
}

/**
 * 选择弹窗打开的验证 URL：
 *   - 显式指定了 `init.challengeUrl` 时优先使用
 *   - `GET` 请求直接打开原始请求 `requestUrl`（而非 302 跳转后的 `responseUrl`，
 *     避免像 WEDOS.protection 这类 302 跳外部/一次性验证令牌地址在独立 WebView 会话里失效或记错域名）
 *   - `POST` 等非 GET 请求优先打开同站 `Referer`，无 `Referer` 再回退到 `requestUrl` 的 `origin`
 */
function resolveChallengeTargetUrl(
  requestUrl: string,
  responseUrl: string,
  method: string,
  headers: Record<string, string>,
  init: ScriptFetchInit
): string | null {
  if (init.challengeUrl) {
    try {
      return new URL(init.challengeUrl, requestUrl).toString();
    } catch {
      // ignore invalid challengeUrl
    }
  }
  const primaryUrl = requestUrl || responseUrl;
  if (method.toUpperCase() === "GET") {
    try {
      const u = new URL(primaryUrl);
      if (u.protocol === "http:" || u.protocol === "https:") {
        return u.toString();
      }
    } catch {
      return null;
    }
  }
  const referer = headerLookup(headers, "Referer");
  if (referer) {
    const reqHost = hostOf(primaryUrl);
    const refHost = hostOf(referer);
    if (reqHost && refHost && sameOrParentHost(reqHost, refHost)) {
      return referer;
    }
  }
  return originOf(primaryUrl);
}

function isHostInCooldown(host: string): boolean {
  const until = challengeCooldownUntil.get(host);
  if (!until) return false;
  if (Date.now() < until) return true;
  challengeCooldownUntil.delete(host);
  return false;
}

async function openHumanChallengeDedup(
  targetUrl: string,
  ua: string | undefined,
  proxyUrl: string | undefined,
  force = true
): Promise<boolean> {
  const host = hostOf(targetUrl);
  if (!host) return false;
  const existing = challengeInFlight.get(host);
  if (existing) return existing;

  console.info(
    "[waf-challenge] opening verification window for",
    targetUrl,
    "(ua:",
    ua ? ua.slice(0, 40) + "..." : "<default>",
    ", proxy:",
    proxyUrl || "<none>",
    ")"
  );

  const p = invoke<boolean>("open_human_challenge", {
    url: targetUrl,
    ua: ua && ua.length > 0 ? ua : null,
    proxyUrl: proxyUrl && proxyUrl.length > 0 ? proxyUrl : null,
    force,
  })
    .then((ok) => {
      console.info(
        "[waf-challenge] window closed, session harvested:",
        ok
      );
      return ok;
    })
    .catch((e) => {
      console.error("[waf-challenge] invoke open_human_challenge failed:", e);
      return false;
    })
    .finally(() => {
      challengeInFlight.delete(host);
    });

  challengeInFlight.set(host, p);
  return p;
}

/**
 * 供脚本 `ctx.verifyChallenge(url)` 或外部主动调用的人机验证入口。
 */
export async function verifyHumanChallenge(
  url: string,
  opts: ScriptVerifyOptions = {}
): Promise<boolean> {
  if (!isTauri) return false;
  const host = hostOf(url);
  if (host && isHostInCooldown(host)) {
    console.info(
      "[waf-challenge] skipping verifyHumanChallenge during cancel cooldown for",
      host
    );
    return false;
  }
  const proxyUrl =
    opts.proxyOverride === null
      ? undefined
      : (opts.proxyOverride ?? getActiveProxyUrl());
  const ok = await openHumanChallengeDedup(
    url,
    opts.ua,
    proxyUrl,
    opts.force ?? true
  );
  if (ok && host) {
    verifiedHosts.add(host);
  } else if (host) {
    challengeCooldownUntil.set(host, Date.now() + CHALLENGE_CANCEL_COOLDOWN_MS);
  }
  return ok;
}

/* ───────────────────────────────────────────────────────────────── */

function isLoopbackHost(host: string | null | undefined): boolean {
  if (!host) return false;
  const h = host.toLowerCase();
  return h === "localhost" || h === "127.0.0.1" || h === "::1" || h === "[::1]";
}

function resolveEffectiveProxy(
  url: string,
  init: ScriptFetchInit,
  poolProxyOverride?: string
): string | null {
  if (isLoopbackHost(hostOf(url))) {
    return null;
  }
  if (init.proxyOverride === null) {
    return null;
  }
  if (init.proxyOverride != null) {
    return init.proxyOverride;
  }
  if (poolProxyOverride) {
    return poolProxyOverride;
  }
  return getActiveProxyUrl() ?? null;
}

async function tauriFetchRaw(
  url: string,
  init: ScriptFetchInit,
  poolProxyOverride?: string,
  commandOverride?: "script_http" | "script_http_h2" | "script_http_webview"
): Promise<RustHttpResponse> {
  const finalUrl = appendQuery(url, init.query);
  const { bodyStr, headers } = buildBody(init);
  const method = init.method ?? (bodyStr !== null ? "POST" : "GET");
  const proxyUrl = resolveEffectiveProxy(finalUrl, init, poolProxyOverride);
  const cmd =
    commandOverride ?? (init.http2 ? "script_http_h2" : "script_http");

  return invoke<RustHttpResponse>(cmd, {
    req: {
      url: finalUrl,
      method,
      headers,
      body: bodyStr,
      timeout_ms: init.timeout ?? null,
      proxy_url: proxyUrl,
      no_redirect: init.noRedirect === true || init.redirect === "manual",
    },
  });
}

/** 响应是否应触发代理池轮换重试(纯限速 / 网关异常，不含人机验证挑战页)。 */
function shouldRotateOnStatus(status: number): boolean {
  return status === 429 || status === 403 || (status >= 500 && status < 600);
}

/**
 * 收尾:处理通用人机验证(检测 → 弹窗手工过验 → 携带会话成果重试原请求一次),再归一成 ScriptFetchResponse。
 */
async function finishTauriResponse(
  url: string,
  init: ScriptFetchInit,
  res: RustHttpResponse
): Promise<ScriptFetchResponse> {
  const challengeKind = isLoopbackHost(hostOf(url))
    ? null
    : detectHumanChallenge(res, init);
  if (challengeKind) {
    const finalReqUrl = appendQuery(url, init.query);
    const { bodyStr, headers } = buildBody(init);
    const method = init.method ?? (bodyStr !== null ? "POST" : "GET");
    const challengeTarget = resolveChallengeTargetUrl(
      finalReqUrl,
      res.url,
      method,
      headers,
      init
    );
    const host = hostOf(challengeTarget ?? finalReqUrl);

    if (challengeTarget && host && !isHostInCooldown(host)) {
      console.info(
        `[waf-challenge] detected ${challengeKind} challenge on`,
        finalReqUrl,
        "(status:",
        res.status,
        ") -> opening",
        challengeTarget
      );
      const ua = headerLookup(headers, "User-Agent");
      const proxyUrl =
        init.proxyOverride === null
          ? undefined
          : (init.proxyOverride ?? getActiveProxyUrl());

      const harvested = await openHumanChallengeDedup(
        challengeTarget,
        ua,
        proxyUrl,
        true
      );
      if (harvested) {
        let retryRes: RustHttpResponse;
        if (challengeKind === "wedos") {
          // WEDOS.protection 绑定浏览器 TLS/JA4 指纹与会话栈，直接升级到已过盾的隐藏同源 WebView 传输
          console.info(
            "[waf-challenge] WEDOS challenge passed, switching host to retained WebView transport:",
            host
          );
          await invoke("mark_waf_webview_host", { url: challengeTarget }).catch(
            () => {}
          );
          retryRes = await tauriFetchRaw(
            url,
            init,
            undefined,
            "script_http_webview"
          );
        } else {
          console.info(
            "[waf-challenge] retrying original request via HTTP/2 with verified session"
          );
          retryRes = await tauriFetchRaw(url, { ...init, http2: true });
          // 若携带新 Cookie + 锁定 UA 走 reqwest 仍被拦截（说明站点开启了强 TLS/JA4 指纹校验或代理出口差异），
          // 自动无缝升级到保留在后台的同源 WebView 浏览器网络栈再试一次，无需二次弹窗
          if (detectHumanChallenge(retryRes, init)) {
            console.info(
              "[waf-challenge] reqwest retry still challenged (TLS/JA4 bound), escalating to retained WebView transport for",
              host
            );
            await invoke("mark_waf_webview_host", {
              url: challengeTarget,
            }).catch(() => {});
            retryRes = await tauriFetchRaw(
              url,
              init,
              undefined,
              "script_http_webview"
            );
          }
        }

        if (detectHumanChallenge(retryRes, init)) {
          console.warn(
            "[waf-challenge] WebView retry still challenged, rolling back session and entering cooldown for",
            host
          );
          verifiedHosts.delete(host);
          challengeCooldownUntil.set(
            host,
            Date.now() + CHALLENGE_CANCEL_COOLDOWN_MS
          );
          invoke("clear_waf_session", { url: challengeTarget }).catch(() => {});
        } else {
          verifiedHosts.add(host);
          challengeCooldownUntil.delete(host);
        }
        res = retryRes;
      } else {
        challengeCooldownUntil.set(
          host,
          Date.now() + CHALLENGE_CANCEL_COOLDOWN_MS
        );
      }
    }
  }

  const lowered: Record<string, string> = {};
  for (const [k, v] of Object.entries(res.headers)) lowered[k.toLowerCase()] = v;
  return makeResponse(res.url, res.status, lowered, res.body);
}

async function tauriFetch(
  url: string,
  init: ScriptFetchInit
): Promise<ScriptFetchResponse> {
  const host = hostOf(url);
  // 已通过人机验证的站点或本机回环服务不参与代理池随机换 IP。
  const usePool =
    !isLoopbackHost(host) &&
    isPoolActive() &&
    init.proxyOverride === undefined &&
    !(host && verifiedHosts.has(host));

  if (usePool) {
    const current = getCurrentPoolProxy();
    try {
      const r = await tauriFetchRaw(url, init, current);
      // 先判断是否为人机验证挑战页：若是人机验证，直接走弹窗过盾（基于固定/全局代理），不要盲目切池代理
      if (!detectHumanChallenge(r, init) && shouldRotateOnStatus(r.status)) {
        const fresh = await rotatePoolProxy();
        if (fresh && fresh !== current) {
          try {
            const r2 = await tauriFetchRaw(url, init, fresh);
            return await finishTauriResponse(url, init, r2);
          } catch {
            // 新代理网络异常 → 返回首次结果(下次请求会再换)。
          }
        }
      }
      return await finishTauriResponse(url, init, r);
    } catch (e) {
      if (current) {
        const fresh = await rotatePoolProxy();
        if (fresh && fresh !== current) {
          const r2 = await tauriFetchRaw(url, init, fresh);
          return await finishTauriResponse(url, init, r2);
        }
      }
      throw e;
    }
  }

  const res = await tauriFetchRaw(url, init);
  return finishTauriResponse(url, init, res);
}

async function browserFetch(
  url: string,
  init: ScriptFetchInit
): Promise<ScriptFetchResponse> {
  const finalUrl = appendQuery(url, init.query);
  const { bodyStr, headers } = buildBody(init);
  const method = init.method ?? (bodyStr !== null ? "POST" : "GET");

  const signal = init.timeout ? AbortSignal.timeout(init.timeout) : undefined;
  const res = await fetch(finalUrl, {
    method,
    headers,
    body: bodyStr ?? undefined,
    signal,
  });

  const responseHeaders: Record<string, string> = {};
  res.headers.forEach((v, k) => {
    responseHeaders[k.toLowerCase()] = v;
  });
  const body = await res.text();
  return makeResponse(res.url || finalUrl, res.status, responseHeaders, body);
}

/**
 * 脚本中调用的 fetch 入口。
 * - 在 Tauri 环境走自定义 `script_http` / `script_http_h2` invoke 命令（绕 CORS），
 *   并自动处理 Cloudflare / 雷池 SafeLine / 通用人机验证（弹窗手工验证 → 携带成果重试）
 * - 在浏览器 dev 环境用原生 fetch（受 CORS 限制，仅供开发期验证）
 */
export async function scriptFetch(
  url: string,
  init: ScriptFetchInit = {}
): Promise<ScriptFetchResponse> {
  return isTauri ? tauriFetch(url, init) : browserFetch(url, init);
}
