/**
 * NudeTik (nudetik.com) 源脚本 — 纯官方 WP REST API 接口版 (DouyTV / MoonTV 兼容)
 *
 * hooks: getSources / recommend / search / detail / resolvePlayUrl
 *
 * 数据源（全走 WordPress REST v2 JSON 接口，不解析 HTML 列表 DOM）:
 *  - 分类接口: GET /wp-json/wp/v2/categories?per_page=100&orderby=count&order=desc
 *  - 推荐/分类: GET /wp-json/wp/v2/posts?per_page=24&page={N}&_embed=wp:featuredmedia[&categories={termId}]
 *  - 搜索接口: GET /wp-json/wp/v2/posts?per_page=24&page={N}&_embed=wp:featuredmedia&search={keyword}
 *  - 详情接口: GET /wp-json/wp/v2/posts/{id}?_embed=wp:featuredmedia
 *  - 播放解析: 优先从 REST JSON (meta / content.rendered) 提取视频源或第三方 embed ID，
 *              若主题未在 REST 字段暴露视频标签，再按 post.link / embed 端点换取时效签名 mp4/m3u8 直链。
 */
return {
  meta: {
    name: "NudeTik",
    author: "DouyTV",
    version: "0.3.0",
    description: "NudeTik 竖屏短视频聚合 (纯 WP REST API 接口版)",
  },

  _base(ctx) {
    const b = ctx.config && ctx.config.get && ctx.config.get("base");
    return ((typeof b === "string" && b) || "https://nudetik.com").replace(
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

  _headers(ctx, isJson, referer) {
    return {
      "User-Agent": this._ua(ctx),
      "Accept-Language": "zh-CN,zh;q=0.9,en-US;q=0.8,en;q=0.7",
      Referer: referer || this._base(ctx) + "/",
      Accept: isJson
        ? "application/json, text/plain, */*"
        : "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
    };
  },

  /**
   * 统一调用源站 WP REST JSON 接口。
   * 开启 expectJson: true —— 若首次请求被 WEDOS.protection / CF / 雷池等任意人机验证劫持为 HTML，
   * DouyTV 底层通用验证层会自动完成过盾并复用验证会话重放该 JSON 请求。
   */
  async _apiGet(ctx, apiPath, query) {
    const base = this._base(ctx);
    const url = ctx.utils.buildUrl(base + apiPath, query || {});
    const res = await ctx.request.get(url, {
      headers: this._headers(ctx, true, base + "/"),
      timeout: 25000,
      http2: true,
      expectJson: true,
      challengeUrl: base + "/",
    });

    // WordPress REST 翻页超出总页数时返回 HTTP 400 (rest_post_invalid_page_number)
    if (res.status === 400) {
      return { over: true, data: null, headers: res.headers };
    }
    if (!res.ok) {
      throw new Error("NudeTik API HTTP " + res.status + " @ " + apiPath);
    }

    const data = await res.json();
    return { over: false, data, headers: res.headers || {} };
  },

  /* ───────────────────────── 分类接口 ───────────────────────── */

  async getSources(ctx) {
    const sources = [{ id: "latest", name: "最新", group: "浏览" }];
    const CK = "nudetik:api_categories:v1";

    let cats = null;
    try {
      cats = await ctx.cache.get(CK);
    } catch (_) {
      cats = null;
    }

    if (!Array.isArray(cats) || cats.length === 0) {
      const { data } = await this._apiGet(ctx, "/wp-json/wp/v2/categories", {
        per_page: 100,
        orderby: "count",
        order: "desc",
        hide_empty: true,
      });
      cats = [];
      for (const c of Array.isArray(data) ? data : []) {
        if (!c || !c.id || !c.count || c.slug === "uncategorized") continue;
        cats.push({
          id: String(c.id),
          slug: String(c.slug || ""),
          name: this._prettyCat(this._decode(String(c.name || c.slug || c.id))),
          count: Number(c.count) || 0,
        });
      }
      if (cats.length > 0) {
        try {
          await ctx.cache.set(CK, cats, 86400);
        } catch (_) {
          /* ignore */
        }
      }
    }

    const asian = [];
    const other = [];
    for (const c of cats) {
      const bucket =
        this._asianRank(c.slug + " " + c.name) < 99 ? asian : other;
      bucket.push(c);
    }

    for (const c of asian) {
      sources.push({ id: "cat:" + c.id, name: c.name, group: "亚洲" });
    }
    for (const c of other) {
      sources.push({ id: "cat:" + c.id, name: c.name, group: "分类" });
    }
    return sources;
  },

  /* ───────────────────────── 推荐 / 分类 / 搜索接口 ───────────────────────── */

  async recommend(ctx, { page, sourceId }) {
    const p = page || 1;
    const sid = sourceId || "latest";
    const extra = {};
    if (sid.indexOf("cat:") === 0) {
      const catId = sid.slice(4).trim();
      if (/^\d+$/.test(catId)) {
        extra.categories = catId;
      }
    }
    return this._fetchPostsApi(ctx, p, extra);
  },

  async search(ctx, { keyword, page }) {
    const p = page || 1;
    const kw = String(keyword || "").trim();
    if (!kw) return { list: [], page: p, pageCount: p, total: 0 };
    return this._fetchPostsApi(ctx, p, { search: kw });
  },

  async _fetchPostsApi(ctx, page, extraQuery) {
    const PER_PAGE = 24;
    const query = Object.assign(
      {
        per_page: PER_PAGE,
        page,
        _embed: "wp:featuredmedia",
      },
      extraQuery || {}
    );

    const { over, data, headers } = await this._apiGet(
      ctx,
      "/wp-json/wp/v2/posts",
      query
    );
    if (over || !Array.isArray(data)) {
      return { list: [], page, pageCount: page, total: 0 };
    }

    const list = [];
    for (const post of data) {
      const item = this._postToVod(ctx, post);
      if (item) list.push(item);
    }

    const totalPagesRaw =
      headers["x-wp-totalpages"] || headers["X-WP-TotalPages"] || "";
    const totalRaw = headers["x-wp-total"] || headers["X-WP-Total"] || "";
    const parsedPages = parseInt(totalPagesRaw, 10);
    const parsedTotal = parseInt(totalRaw, 10);

    const pageCount =
      Number.isFinite(parsedPages) && parsedPages > 0
        ? parsedPages
        : list.length >= PER_PAGE
        ? page + 1
        : page;
    const total =
      Number.isFinite(parsedTotal) && parsedTotal >= 0
        ? parsedTotal
        : list.length;

    return { list, page, pageCount, total };
  },

  _postToVod(ctx, post) {
    if (!post || !post.id) return null;
    const id = String(post.id);
    const title =
      this._stripTags(this._decode(post.title && post.title.rendered)) ||
      this._slugTitle(post.slug || post.link || id);
    const poster = this._posterFromPost(post) || undefined;
    const year =
      typeof post.date === "string" && post.date.length >= 4
        ? post.date.slice(0, 4)
        : "";
    const desc = this._stripTags(
      this._decode(post.excerpt && post.excerpt.rendered)
    );

    this._postCache = this._postCache || {};
    this._postCache[id] = post;

    return {
      id,
      title,
      poster,
      poster_headers: poster ? { "User-Agent": this._ua(ctx) } : undefined,
      year,
      desc,
    };
  },

  /* ───────────────────────── 详情 & 播放直链解析 ───────────────────────── */

  async detail(ctx, { id, sourceId }) {
    const rawId = String(id || "").trim();
    let post = this._postCache && this._postCache[rawId];

    // 兼容收藏/历史冷启动：若传入数字 ID 则调官方单篇接口 GET /wp-json/wp/v2/posts/{id}
    if (!post && /^\d+$/.test(rawId)) {
      const { data } = await this._apiGet(
        ctx,
        "/wp-json/wp/v2/posts/" + rawId,
        { _embed: "wp:featuredmedia" }
      );
      if (data && typeof data === "object") {
        post = data;
        this._postCache = this._postCache || {};
        this._postCache[rawId] = post;
      }
    }

    // 兼容旧版收藏中可能保存的完整 URL 型 id
    if (!post && /^https?:\/\//i.test(rawId)) {
      const slugMatch = rawId.replace(/\/+$/, "").match(/\/([^/?#]+)$/);
      if (slugMatch) {
        const { data } = await this._apiGet(ctx, "/wp-json/wp/v2/posts", {
          slug: slugMatch[1],
          _embed: "wp:featuredmedia",
        });
        if (Array.isArray(data) && data[0]) {
          post = data[0];
        }
      }
    }

    if (!post) {
      throw new Error("NudeTik: 接口未找到视频记录 id=" + rawId);
    }

    const vod = this._postToVod(ctx, post);
    const playToken = JSON.stringify({
      id: String(post.id),
      link: post.link || "",
      hint: this._extractHintFromPostJson(post),
    });

    return {
      id: String(post.id),
      title: (vod && vod.title) || "NudeTik #" + post.id,
      poster: vod && vod.poster,
      poster_headers: vod && vod.poster_headers,
      year: (vod && vod.year) || "",
      desc: (vod && vod.desc) || "",
      playbacks: [
        {
          sourceId: sourceId || "nudetik",
          sourceName: "NudeTik",
          episodes: [{ playUrl: playToken, needResolve: true, title: "正片" }],
          episodes_titles: ["正片"],
        },
      ],
    };
  },

  /** 从 WP REST Post JSON 对象 (meta / content / guid) 直接扫描可用的直链或第三方 embed 地址。 */
  _extractHintFromPostJson(post) {
    if (!post || typeof post !== "object") return "";
    const candidates = [];
    if (post.content && typeof post.content.rendered === "string") {
      candidates.push(post.content.rendered);
    }
    if (post.meta && typeof post.meta === "object") {
      for (const k of Object.keys(post.meta)) {
        const v = post.meta[k];
        if (typeof v === "string" && v) candidates.push(v);
      }
    }
    const joined = candidates.join("\n");
    if (!joined) return "";

    const direct =
      joined.match(/https?:\/\/[^"'\\\s<>]+\.(?:m3u8|mp4)[^"'\\\s<>]*/i) ||
      joined.match(/https?:\\\/\\\/[^"'\s<>]+\.(?:m3u8|mp4)[^"'\s<>]*/i);
    if (direct) return direct[0].replace(/\\\//g, "/");

    const sv = joined.match(/sendvid\.com\/embed\/([A-Za-z0-9_-]+)/i);
    if (sv) return "https://sendvid.com/embed/" + sv[1];

    const iframe = joined.match(/<iframe[^>]+src=["']([^"']+)["']/i);
    if (iframe && iframe[1]) return iframe[1];

    return "";
  },

  async resolvePlayUrl(ctx, { playUrl }) {
    let postId = "";
    let link = "";
    let hint = "";

    const raw = String(playUrl || "").trim();
    if (raw.indexOf("{") === 0) {
      try {
        const parsed = JSON.parse(raw);
        postId = parsed.id || "";
        link = parsed.link || "";
        hint = parsed.hint || "";
      } catch (_) {
        link = raw;
      }
    } else if (/^\d+$/.test(raw)) {
      postId = raw;
    } else {
      link = raw;
    }

    // 1. 若尚未带 hint，先查一次单篇 REST 接口看 JSON 字段里是否已有媒体源
    if (!hint && postId) {
      let post = this._postCache && this._postCache[postId];
      if (!post) {
        try {
          const { data } = await this._apiGet(
            ctx,
            "/wp-json/wp/v2/posts/" + postId,
            {}
          );
          if (data) post = data;
        } catch (_) {
          /* ignore */
        }
      }
      if (post) {
        link = link || post.link || "";
        hint = this._extractHintFromPostJson(post);
      }
    }

    let resolved = null;
    if (hint) {
      resolved = await this._resolveMediaCandidate(ctx, hint, link);
    }

    // 2. 若 WP REST 的 content.rendered 为空（Bimber 主题把播放器挂在模板层未输出到 REST JSON），
    //    请求对应 permalink 提取第三方托管源 (sendvid / xfree / reelsmunkey) 的时效 token 直链
    if (!resolved && link) {
      const res = await ctx.request.get(link, {
        headers: this._headers(ctx, false, this._base(ctx) + "/"),
        timeout: 25000,
        http2: true,
        challengeUrl: link,
      });
      if (res.ok) {
        const body = await res.text();
        resolved = await this._resolveFromTemplatePayload(ctx, body, link);
      }
    }

    if (!resolved || !resolved.url) {
      throw new Error("NudeTik: 未能解析出视频直链");
    }

    const isHls = /\.m3u8(?:\?|$)/i.test(resolved.url);
    return {
      url: resolved.url,
      type: isHls ? "hls" : "mp4",
      http2: true,
      headers: {
        "User-Agent": this._ua(ctx),
        Referer: resolved.referer || this._base(ctx) + "/",
      },
    };
  },

  async _resolveMediaCandidate(ctx, candidate, refererUrl) {
    let u = this._decode(String(candidate).trim());
    if (u.indexOf("//") === 0) u = "https:" + u;

    if (/\.(?:m3u8|mp4)(?:\?|#|$)/i.test(u)) {
      return { url: u, referer: refererUrl || this._base(ctx) + "/" };
    }
    const sv = u.match(/sendvid\.com\/embed\/([A-Za-z0-9_-]+)/i);
    if (sv) {
      return this._resolveSendvid(ctx, sv[1]);
    }
    if (/^https?:\/\//i.test(u)) {
      return this._sniffEmbed(ctx, u, refererUrl);
    }
    return null;
  },

  async _resolveFromTemplatePayload(ctx, payload, pageUrl) {
    const sv = payload.match(/sendvid\.com\/embed\/([A-Za-z0-9_-]+)/i);
    if (sv) {
      const svRes = await this._resolveSendvid(ctx, sv[1]);
      if (svRes) return svRes;
    }

    // 优先匹配 <source>/<video> 或 og:video 中的直链
    const tagMedia =
      payload.match(
        /<source[^>]+(?:data-)?src=["']([^"']+\.(?:m3u8|mp4)[^"']*)["']/i
      ) ||
      payload.match(
        /<video[^>]+(?:data-)?src=["']([^"']+\.(?:m3u8|mp4)[^"']*)["']/i
      ) ||
      payload.match(
        /property=["']og:video(?::secure_url|:url)?["'][^>]+content=["']([^"']+\.(?:m3u8|mp4)[^"']*)["']/i
      );
    if (tagMedia && tagMedia[1]) {
      let u = this._decode(tagMedia[1]);
      if (u.indexOf("//") === 0) u = "https:" + u;
      return { url: u, referer: pageUrl };
    }

    // 其它第三方 embed iframe
    const iframeRe = /<iframe[^>]+(?:data-lazy-|data-)?src=["']([^"']+)["']/gi;
    let m;
    while ((m = iframeRe.exec(payload)) !== null) {
      let src = this._decode(m[1]);
      if (src.indexOf("//") === 0) src = "https:" + src;
      if (!/^https?:\/\//i.test(src)) continue;
      if (
        /recaptcha|google\.com|googletagmanager|doubleclick|exoclick|juicyads|wedos|altcha/i.test(
          src
        )
      ) {
        continue;
      }
      const sniffed = await this._sniffEmbed(ctx, src, pageUrl);
      if (sniffed) return sniffed;
    }

    const rawDirect =
      payload.match(/https?:\/\/[^"'\\\s<>]+\.(?:m3u8|mp4)[^"'\\\s<>]*/i) ||
      payload.match(/https?:\\\/\\\/[^"'\s<>]+\.(?:m3u8|mp4)[^"'\s<>]*/i);
    if (rawDirect) {
      let u = this._decode(rawDirect[0].replace(/\\\//g, "/"));
      if (u.indexOf("//") === 0) u = "https:" + u;
      return { url: u, referer: pageUrl };
    }
    return null;
  },

  async _resolveSendvid(ctx, id) {
    const embedUrl = "https://sendvid.com/embed/" + encodeURIComponent(id);
    try {
      const res = await ctx.request.get(embedUrl, {
        headers: this._headers(ctx, false, "https://sendvid.com/"),
        timeout: 20000,
        http2: true,
      });
      if (!res.ok) return null;
      const text = await res.text();
      const m =
        text.match(
          /property=["']og:video(?::secure_url|:url)?["']\s+content=["']([^"']+)["']/i
        ) ||
        text.match(
          /content=["']([^"']+)["']\s+property=["']og:video(?::secure_url|:url)?["']/i
        ) ||
        text.match(/var\s+video_source\s*=\s*["']([^"']+)["']/i) ||
        text.match(/<source[^>]*\ssrc=["']([^"']+\.mp4[^"']*)["']/i);
      if (!m || !m[1]) return null;
      let u = this._decode(m[1]);
      if (u.indexOf("//") === 0) u = "https:" + u;
      return { url: u, referer: "https://sendvid.com/" };
    } catch (_) {
      return null;
    }
  },

  async _sniffEmbed(ctx, embedUrl, referer) {
    try {
      const res = await ctx.request.get(embedUrl, {
        headers: this._headers(ctx, false, referer || embedUrl),
        timeout: 20000,
        http2: true,
      });
      if (!res.ok) return null;
      const text = await res.text();
      const m =
        text.match(
          /property=["']og:video(?::secure_url|:url)?["']\s+content=["']([^"']+)["']/i
        ) ||
        text.match(
          /content=["']([^"']+)["']\s+property=["']og:video(?::secure_url|:url)?["']/i
        ) ||
        text.match(/<source[^>]*\ssrc=["']([^"']+\.(?:m3u8|mp4)[^"']*)["']/i) ||
        text.match(/https?:\/\/[^"'\\\s<>]+\.(?:m3u8|mp4)[^"'\\\s<>]*/i);
      if (!m) return null;
      let u = this._decode((m[1] || m[0]).replace(/\\\//g, "/"));
      if (u.indexOf("//") === 0) u = "https:" + u;
      let embedOrigin = embedUrl;
      try {
        embedOrigin = new URL(embedUrl).origin + "/";
      } catch (_) {
        /* ignore */
      }
      return { url: u, referer: embedOrigin };
    } catch (_) {
      return null;
    }
  },

  /* ───────────────────────── 工具函数 ───────────────────────── */

  _posterFromPost(post) {
    if (!post) return "";
    if (post.meta && post.meta.fifu_image_url) {
      return this._decode(String(post.meta.fifu_image_url));
    }
    const media =
      post._embedded &&
      post._embedded["wp:featuredmedia"] &&
      post._embedded["wp:featuredmedia"][0];
    if (media && media.source_url) {
      return this._decode(String(media.source_url));
    }
    if (post.jetpack_featured_media_url) {
      return this._decode(String(post.jetpack_featured_media_url));
    }
    return "";
  },

  _stripTags(s) {
    return String(s || "")
      .replace(/<[^>]+>/g, " ")
      .replace(/\s+/g, " ")
      .trim();
  },

  _slugTitle(slugOrUrl) {
    try {
      const m = String(slugOrUrl)
        .replace(/\/+$/, "")
        .match(/([^/]+)$/);
      return m ? this._prettyCat(decodeURIComponent(m[1])) : "";
    } catch (_) {
      return "";
    }
  },

  _prettyCat(name) {
    return String(name || "")
      .replace(/[-_]+/g, " ")
      .replace(/\s*\d+\s*$/, "")
      .replace(/\b\w/g, (c) => c.toUpperCase())
      .trim();
  },

  _asianRank(text) {
    const s = String(text || "");
    if (
      /chinese|\bchina\b|taiwan|\btw\b|hong\s*kong|中文|中国|中國|台湾|台灣|香港/i.test(
        s
      )
    )
      return 0;
    if (/japan|japanese|jav|tokyo|hentai|日本|里番/i.test(s)) return 1;
    if (/korean|korea|韩国|韓国|한국/i.test(s)) return 2;
    if (
      /asian|asia|thai|desi|filipina|filipino|vietnam|indian|亚洲|亞洲/i.test(s)
    )
      return 3;
    return 99;
  },

  _decode(s) {
    if (!s || typeof s !== "string") return "";
    return s
      .replace(/&#(\d+);/g, (_, n) => String.fromCharCode(parseInt(n, 10)))
      .replace(/&#x([0-9a-f]+);/gi, (_, n) =>
        String.fromCharCode(parseInt(n, 16))
      )
      .replace(/&amp;/g, "&")
      .replace(/&lt;/g, "<")
      .replace(/&gt;/g, ">")
      .replace(/&quot;/g, '"')
      .replace(/&#0?39;|&apos;/g, "'")
      .replace(/&#8217;/g, "’")
      .replace(/&#8230;|&hellip;/g, "…")
      .replace(/&nbsp;/g, " ")
      .trim();
  },
};
