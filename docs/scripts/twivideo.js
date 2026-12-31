/**
 * TWIVIDEO (twivideo.net) 源脚本 (DouyTV / MoonTV 兼容 source-script)
 *
 * hooks: getSources / recommend / search / detail / resolvePlayUrl
 *
 * 接口架构（基于源站真实后端接口，无需抓取整页 HTML）:
 *  1. 鉴权令牌接口:
 *       POST /templates/ajax_view_token.php
 *       → { ok: true, token: "<jwt>", view_token: "<jwt>" }
 *  2. 榜单与实时流接口:
 *       POST /templates/view_lists.php
 *       form: offset, limit, tag="null", type, order, le, ty, offset_int, view_token
 *       支持全站 7 个官方频道:
 *         - 24小时榜: type=ranking,     order=24,        ty=p6, le=1000
 *         - 3日榜:    type=ranking,     order=72,        ty=p6, le=1000
 *         - 周榜:     type=ranking,     order=168,       ty=p6, le=1000
 *         - 实时最新: type=0,           order=post_date, ty=p4, le=1000
 *         - 急上升:   type=trending,    order=r_count,   ty=p7, le=1015
 *         - 高评价:   type=likeranking, order=24,        ty=p8, le=1000
 *         - 热门话题: type=1,           order=post_date, ty=p5, le=1000
 *  3. 视频直链解析接口:
 *       GET /api/video.php?id=<id> (noRedirect: true)
 *       - 该接口受 Cloudflare Managed Challenge 保护；首次点击视频时由 DouyTV 通用验证层自动过盾，
 *         拦截 302 Location 直接拿到 https://video.twimg.com/.../*.mp4 直链（不预下视频字节、无后台声音），
 *         后续点击自动携带凭证秒取 302 Location。
 *  4. 出口路由自适应（同 pektino 架构）:
 *       - twivideo.net 本体国内可直连，且部分海外机房代理 IP 会被 CF 静态封禁；
 *         而封面 pbs.twimg.com 与视频流 video.twimg.com 必须经 DouyTV 的 dyproxy 走全局代理（且 Referer 用 https://x.com/）。
 *       - 因此站内接口优先尝试直连（proxyOverride: null），若当前网络直连不通再自动回退全局代理并记忆可用模式。
 */
return {
  meta: {
    name: "TWIVIDEO",
    author: "DouyTV",
    version: "0.1.0",
    description: "TWIVIDEO X(Twitter)视频保存排行榜与实时流",
  },

  _base(ctx) {
    const b = ctx.config && ctx.config.get && ctx.config.get("base");
    return ((typeof b === "string" && b) || "https://twivideo.net").replace(
      /\/+$/,
      ""
    );
  },

  _ua(ctx) {
    const u = ctx.config && ctx.config.get && ctx.config.get("ua");
    if (typeof u === "string" && u) return u;
    return (
      "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 " +
      "(KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36"
    );
  },

  _channels() {
    return {
      ranking_24: {
        name: "24小时榜",
        group: "排行榜",
        type: "ranking",
        order: "24",
        ty: "p6",
        le: 1000,
        refererPath: "/?ranking",
      },
      ranking_72: {
        name: "3日榜",
        group: "排行榜",
        type: "ranking",
        order: "72",
        ty: "p6",
        le: 1000,
        refererPath: "/?ranking&sort=3days",
      },
      ranking_168: {
        name: "周榜",
        group: "排行榜",
        type: "ranking",
        order: "168",
        ty: "p6",
        le: 1000,
        refererPath: "/?ranking&sort=week",
      },
      realtime: {
        name: "实时最新",
        group: "发现",
        type: "0",
        order: "post_date",
        ty: "p4",
        le: 1000,
        refererPath: "/?realtime",
      },
      trending: {
        name: "急上升",
        group: "发现",
        type: "trending",
        order: "r_count",
        ty: "p7",
        le: 1015,
        refererPath: "/?trending",
      },
      like: {
        name: "高评价",
        group: "发现",
        type: "likeranking",
        order: "24",
        ty: "p8",
        le: 1000,
        refererPath: "/?like",
      },
      archives: {
        name: "热门话题",
        group: "发现",
        type: "1",
        order: "post_date",
        ty: "p5",
        le: 1000,
        refererPath: "/?archives",
      },
    };
  },

  /**
   * 站内请求出口自适应：优先直连 (proxyOverride: null)，避免海外机房代理 IP 被 CF 静态封锁；
   * 若直连网络异常或被拒则自动回退全局代理 (proxyOverride: undefined)，成功后记忆当前出口模式。
   */
  async _siteFetch(ctx, url, init) {
    const modes =
      this._proxyMode === "proxy"
        ? [undefined, null]
        : this._proxyMode === "direct"
        ? [null, undefined]
        : [null, undefined];

    let lastErr = null;
    let lastRes = null;
    for (let i = 0; i < modes.length; i++) {
      const proxyOverride = modes[i];
      try {
        const res = await ctx.fetch(
          url,
          Object.assign({}, init, {
            http2: true,
            proxyOverride,
          })
        );
        lastRes = res;
        // 若该出口命中 Cloudflare 纯静态 IP 封禁页 ("Sorry, you have been blocked")，尝试切换另一出口
        if (res.status === 403) {
          const text = await res.text();
          if (/sorry,\s*you\s*have\s*been\s*blocked/i.test(text)) {
            continue;
          }
        }
        this._proxyMode = proxyOverride === null ? "direct" : "proxy";
        return res;
      } catch (e) {
        lastErr = e;
      }
    }
    if (lastRes) return lastRes;
    throw lastErr || new Error("TWIVIDEO 网络请求失败: " + url);
  },

  /** 获取并短期缓存 ajax_view_token.php 签发的 view_token。 */
  async _getViewToken(ctx, forceRefresh) {
    const now = Date.now();
    if (
      !forceRefresh &&
      this._viewToken &&
      this._viewTokenAt &&
      now - this._viewTokenAt < 4 * 60 * 1000
    ) {
      return this._viewToken;
    }

    const base = this._base(ctx);
    const res = await this._siteFetch(
      ctx,
      base + "/templates/ajax_view_token.php",
      {
        method: "POST",
        timeout: 15000,
        expectJson: true,
        challengeUrl: base + "/?ranking",
        headers: {
          "User-Agent": this._ua(ctx),
          Accept: "application/json, text/javascript, */*; q=0.01",
          "Accept-Language": "ja,zh-CN;q=0.9,zh;q=0.8,en;q=0.7",
          "X-Requested-With": "XMLHttpRequest",
          Origin: base,
          Referer: base + "/?ranking",
        },
      }
    );

    if (!res.ok) {
      throw new Error("TWIVIDEO token HTTP " + res.status);
    }
    const json = await res.json();
    const token = (json && (json.view_token || json.token)) || "";
    if (token) {
      this._viewToken = token;
      this._viewTokenAt = now;
    }
    return token;
  },

  /* ───────────────────────── 频道分类 ───────────────────────── */

  async getSources() {
    const ch = this._channels();
    const out = [];
    for (const id of Object.keys(ch)) {
      out.push({
        id,
        name: ch[id].name,
        group: ch[id].group,
      });
    }
    return out;
  },

  /* ───────────────────────── 列表与搜索 ───────────────────────── */

  async recommend(ctx, { page, sourceId }) {
    const p = Math.max(1, page || 1);
    const channels = this._channels();
    const cfg = channels[sourceId] || channels.ranking_24;
    return this._fetchList(ctx, cfg, p);
  },

  async _fetchList(ctx, cfg, page) {
    const LIMIT = 45;
    const offset = (page - 1) * LIMIT;
    if (offset >= cfg.le) {
      return { list: [], page, pageCount: page, total: 0 };
    }

    let items = await this._callViewLists(ctx, cfg, offset, LIMIT, false);
    // 若首页因缓存 token 过期返回空，强制刷新一次 view_token 重试
    if (items.length === 0 && page === 1) {
      items = await this._callViewLists(ctx, cfg, offset, LIMIT, true);
    }

    const hasMore = items.length >= 20 && offset + items.length < cfg.le;
    return {
      list: items,
      page,
      pageCount: hasMore ? page + 1 : page,
      total: items.length,
    };
  },

  async _callViewLists(ctx, cfg, offset, limit, refreshToken) {
    const base = this._base(ctx);
    const viewToken = await this._getViewToken(ctx, refreshToken);

    const form = new URLSearchParams();
    form.set("offset", String(offset));
    form.set("limit", String(limit));
    form.set("tag", "null");
    form.set("type", String(cfg.type));
    form.set("order", String(cfg.order));
    form.set("le", String(cfg.le));
    form.set("ty", String(cfg.ty));
    form.set("offset_int", String(offset));
    if (cfg.type === "trending") {
      form.set("offset_count", String(offset));
    }
    form.set("view_token", viewToken);

    const res = await this._siteFetch(ctx, base + "/templates/view_lists.php", {
      method: "POST",
      timeout: 20000,
      body: form.toString(),
      challengeUrl: base + cfg.refererPath,
      headers: {
        "User-Agent": this._ua(ctx),
        Accept: "text/html, */*; q=0.01",
        "Accept-Language": "ja,zh-CN;q=0.9,zh;q=0.8,en;q=0.7",
        "Content-Type": "application/x-www-form-urlencoded; charset=UTF-8",
        "X-Requested-With": "XMLHttpRequest",
        Origin: base,
        Referer: base + cfg.refererPath,
      },
    });

    if (!res.ok) {
      throw new Error("TWIVIDEO list HTTP " + res.status);
    }
    const snippet = await res.text();
    return this._parseListItems(ctx, snippet, cfg.name);
  },

  _parseListItems(ctx, snippet, channelName) {
    const list = [];
    if (!snippet) return list;

    const seen = {};
    let $ = null;
    try {
      $ = ctx.html.load(snippet);
    } catch (_) {
      $ = null;
    }

    const self = this;
    if ($) {
      $(".art_li").each(function () {
        const el = $(this);
        if (el.hasClass("item_add") || el.hasClass("tvd-list-ad")) return;

        const linkEl = el.find("a.item_link, a[href*='/api/video.php']").first();
        const href = linkEl.attr("href") || "";
        const idMatch = href.match(/[?&]id=(\d+)/);
        const id =
          (linkEl.attr("data-id") || (idMatch && idMatch[1]) || "").trim();
        if (!id || seen[id]) return;
        seen[id] = true;

        const imgEl = el.find("img").first();
        let poster = (
          imgEl.attr("data-src") ||
          imgEl.attr("src") ||
          ""
        ).trim();
        if (poster.indexOf("//") === 0) poster = "https:" + poster;

        const rank = (el.find(".item_ranking").first().text() || "").trim();
        const rawBlock = $.html(el) || "";
        const dlMatch = rawBlock.match(/class=["']item_count["'][^>]*>([^<]+)</i);
        const dlText = dlMatch ? dlMatch[1].trim() : "";

        const remarksParts = [];
        if (rank) remarksParts.push(rank);
        if (dlText) remarksParts.push(dlText);
        const vod_remarks = remarksParts.join(" · ") || undefined;

        const altTitle = (imgEl.attr("alt") || "").trim();
        const title =
          altTitle ||
          (rank
            ? channelName + " " + rank + " (#" + id + ")"
            : "TWIVIDEO #" + id);

        const item = {
          id,
          title,
          poster: poster || undefined,
          type_name: channelName,
          vod_remarks,
        };
        self._itemCache = self._itemCache || {};
        self._itemCache[id] = item;
        list.push(item);
      });
    }

    return list;
  },

  async search(ctx, { keyword, page }) {
    const p = Math.max(1, page || 1);
    const kw = String(keyword || "").trim();
    if (!kw) return { list: [], page: p, pageCount: p, total: 0 };

    // 若用户输入纯数字 ID，直接构造对应视频条目
    const idOnly = kw.replace(/^#/, "");
    if (/^\d{4,}$/.test(idOnly)) {
      const cached = this._itemCache && this._itemCache[idOnly];
      return {
        list: [
          cached || {
            id: idOnly,
            title: "TWIVIDEO #" + idOnly,
          },
        ],
        page: 1,
        pageCount: 1,
        total: 1,
      };
    }

    // 源站无服务端关键词搜索接口：聚合 24h 榜与实时流前 100 条做本地过滤
    if (p > 1) return { list: [], page: p, pageCount: 1, total: 0 };
    const channels = this._channels();
    const [r1, r2] = await Promise.all([
      this._callViewLists(ctx, channels.ranking_24, 0, 50, false).catch(
        () => []
      ),
      this._callViewLists(ctx, channels.realtime, 0, 50, false).catch(() => []),
    ]);

    const lower = kw.toLowerCase();
    const merged = [];
    const seen = {};
    for (const it of r1.concat(r2)) {
      if (!it || seen[it.id]) continue;
      seen[it.id] = true;
      const hay = (
        it.id +
        " " +
        (it.title || "") +
        " " +
        (it.vod_remarks || "") +
        " " +
        (it.type_name || "")
      ).toLowerCase();
      if (hay.indexOf(lower) !== -1) {
        merged.push(it);
      }
    }
    return {
      list: merged,
      page: 1,
      pageCount: 1,
      total: merged.length,
    };
  },

  /* ───────────────────────── 详情 & 播放直链解析 ───────────────────────── */

  async detail(_ctx, { id, sourceId }) {
    const vid = String(id || "").trim();
    const cached = (this._itemCache && this._itemCache[vid]) || null;

    return {
      id: vid,
      title: (cached && cached.title) || "TWIVIDEO #" + vid,
      poster: cached && cached.poster,
      type_name: cached && cached.type_name,
      vod_remarks: cached && cached.vod_remarks,
      year: "",
      desc: "",
      playbacks: [
        {
          sourceId: sourceId || "twivideo",
          sourceName: "TWIVIDEO",
          episodes: [{ playUrl: vid, needResolve: true, title: "原片" }],
          episodes_titles: ["原片"],
        },
      ],
    };
  },

  /**
   * 通过 /api/video.php?id=<id> (noRedirect: true) 实时换取 video.twimg.com 的 mp4 直链。
   *  - 首次访问该端点若遇到 Cloudflare Turnstile，底层自动弹窗完成一次人工验证并拦截 302 跳转地址；
   *  - 后续点击自动携带验证凭证在数毫秒内取回 Location 头中的 twimg mp4 直链；
   *  - 返回给播放器时 Referer 必须设为 https://x.com/（video.twimg.com 拒绝第三方站 Referer）。
   */
  async resolvePlayUrl(ctx, { playUrl }) {
    const raw = String(playUrl || "").trim();
    if (/^https?:\/\/video\.twimg\.com\//i.test(raw)) {
      return this._makeTwimgStream(ctx, raw);
    }

    const idMatch = raw.match(/(\d+)/);
    if (!idMatch) {
      throw new Error("TWIVIDEO: 无效的视频 ID: " + raw);
    }
    const vid = idMatch[1];
    const base = this._base(ctx);
    const apiUrl = base + "/api/video.php?id=" + encodeURIComponent(vid);

    const res = await this._siteFetch(ctx, apiUrl, {
      method: "GET",
      timeout: 25000,
      noRedirect: true,
      challengeUrl: apiUrl,
      headers: {
        "User-Agent": this._ua(ctx),
        Accept:
          "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        "Accept-Language": "ja,zh-CN;q=0.9,zh;q=0.8,en;q=0.7",
        Referer: base + "/?ranking",
      },
    });

    // 1. 标准 301 / 302 / 303 / 307 / 308 Location 跳转直链
    const loc =
      (res.headers && (res.headers["location"] || res.headers["Location"])) ||
      "";
    if (loc) {
      const abs = /^https?:\/\//i.test(loc)
        ? loc
        : new URL(loc, apiUrl).toString();
      return this._makeTwimgStream(ctx, abs);
    }

    // 2. 若返回 HTML / JSON 包装响应（meta refresh / location.href / video tag）
    const body = await res.text();
    const mediaMatch =
      body.match(/https?:\/\/video\.twimg\.com\/[^"'\\\s<>]+/i) ||
      body.match(/https?:\/\/[^"'\\\s<>]+\.(?:mp4|m3u8)[^"'\\\s<>]*/i) ||
      body.match(/url=(https?:\/\/[^"'\s>]+)/i);
    if (mediaMatch) {
      const target = (mediaMatch[1] || mediaMatch[0]).replace(/\\\//g, "/");
      return this._makeTwimgStream(ctx, target);
    }

    throw new Error(
      "TWIVIDEO: 未能从 /api/video.php 解析直链 (HTTP " + res.status + ")"
    );
  },

  _makeTwimgStream(ctx, url) {
    const cleanUrl = String(url || "").trim();
    const isHls = /\.m3u8(?:\?|$)/i.test(cleanUrl);
    return {
      url: cleanUrl,
      type: isHls ? "hls" : "mp4",
      http2: true,
      headers: {
        "User-Agent": this._ua(ctx),
        Referer: "https://x.com/",
      },
    };
  },
};
