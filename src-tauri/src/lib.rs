use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tauri::{Emitter, Manager};
use tauri_plugin_sql::{Migration, MigrationKind};
use url::Url;

mod amateurtv_ws;
mod waf_session;
mod fc2_ws;
mod database;
mod blob_cache;
mod hot_cache;
mod mfc_ws;
mod mouflon;
mod music_unblock;
mod netease;
mod sample_aes_proxy;
mod stream_proxy;
mod telegram;
mod ts_mp4;

/// 把会话罐里命中的验证 Cookie 按字段名合并进请求头（新验证的同名字段覆盖旧值）。
fn merge_cookie_header(
    target_url: &str,
    headers: &HashMap<String, String>,
) -> Option<String> {
    waf_session::merge_cookie_header(target_url, headers)
}

/// 根据实际发送的 User-Agent 动态生成匹配的 Chromium Client Hints，避免 UA 与 sec-ch-ua 版本冲突。
fn chrome_client_hints_for_ua(ua: &str) -> Option<(String, &'static str, &'static str)> {
    let idx = ua.find("Chrome/")?;
    let after = &ua[idx + "Chrome/".len()..];
    let major: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    if major.is_empty() {
        return None;
    }
    let sec_ch_ua = if let Some(edg_idx) = ua.find("Edg/") {
        let edg_after = &ua[edg_idx + "Edg/".len()..];
        let edg_major: String = edg_after.chars().take_while(|c| c.is_ascii_digit()).collect();
        let em = if edg_major.is_empty() { &major } else { &edg_major };
        format!(
            "\"Chromium\";v=\"{major}\", \"Microsoft Edge\";v=\"{em}\", \"Not-A.Brand\";v=\"99\""
        )
    } else {
        format!(
            "\"Chromium\";v=\"{major}\", \"Google Chrome\";v=\"{major}\", \"Not-A.Brand\";v=\"99\""
        )
    };
    let mobile = if ua.contains("Mobile") { "?1" } else { "?0" };
    let platform = if ua.contains("Android") {
        "\"Android\""
    } else if ua.contains("Macintosh") || ua.contains("Mac OS X") {
        "\"macOS\""
    } else if ua.contains("Linux") {
        "\"Linux\""
    } else {
        "\"Windows\""
    };
    Some((sec_ch_ua, mobile, platform))
}

fn is_loopback_url(raw_url: &str) -> bool {
    let Ok(parsed) = Url::parse(raw_url) else {
        return false;
    };
    match parsed.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

fn proxy_for_url<'a>(raw_url: &str, proxy: Option<&'a str>) -> Option<&'a str> {
    if is_loopback_url(raw_url) {
        None
    } else {
        proxy
    }
}

/// 按 proxy_url（包括空串 = 直连）缓存复用 ureq Agent。
///
/// **为什么**：dyproxy 协议每条 HLS segment 都会重新调 proxy_fetch。
/// 原实现每次 `AgentBuilder::new().build()` 都创建独立 agent，没有连接池，
/// 每次都要走 DNS + TCP + TLS 握手 —— 一分钟视频 ~30 segments × 200-500ms 握手
/// 累计 6-15s 额外延迟，就是"看一会儿就卡"的主因。
///
/// 复用同一 Agent 后，ureq 内部维护 keep-alive 连接池（默认 100 idle / 1 per host），
/// 后续 segment 在同一 TCP 连接上拿，握手成本一次性。
fn agent_for(proxy: Option<&str>) -> Result<Arc<ureq::Agent>, String> {
    agent_for_opts(proxy, true)
}

fn agent_for_opts(proxy: Option<&str>, follow_redirects: bool) -> Result<Arc<ureq::Agent>, String> {
    static POOL: OnceLock<RwLock<HashMap<(String, bool), Arc<ureq::Agent>>>> = OnceLock::new();
    let pool = POOL.get_or_init(|| RwLock::new(HashMap::new()));

    let proxy_str = proxy.unwrap_or("").trim().to_string();
    let key = (proxy_str.clone(), follow_redirects);

    if let Ok(read) = pool.read() {
        if let Some(a) = read.get(&key) {
            return Ok(a.clone());
        }
    }

    let mut builder = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(30))
        .redirects(if follow_redirects { 10 } else { 0 });
    if !proxy_str.is_empty() {
        match ureq::Proxy::new(&proxy_str) {
            Ok(p) => builder = builder.proxy(p),
            Err(e) => return Err(format!("invalid proxy: {e}")),
        }
    }
    let agent = Arc::new(builder.build());
    if let Ok(mut write) = pool.write() {
        write.insert(key, agent.clone());
    }
    Ok(agent)
}

/// 按 proxy_url 缓存复用 reqwest Client(HTTP/2)。
///
/// **为什么**:Chaturbate / MMCDN LIVE 这类 CDN 用 ALPN 协议判断"同一 token 是否被
/// 两个客户端共用"。浏览器拿 token 后用 HTTP/2 拉 master m3u8,如果我们用 ureq h1
/// 去拉,CDN 看到"不同协议客户端" → 抛 `w3: session_duplicated` 403。
///
/// 所以 dyproxy 对 `mmcdn.com` 域的 m3u8 请求切到 reqwest h2(参 `proxy_fetch_h2`),
/// 其他主机(普通 vod 站、douyu/huya FLV 等)继续走 ureq 保留 keep-alive 性能。
pub(crate) fn h2_client_for(proxy: Option<&str>) -> Result<reqwest::Client, String> {
    h2_client_for_opts(proxy, true)
}

pub(crate) fn h2_client_for_opts(
    proxy: Option<&str>,
    follow_redirects: bool,
) -> Result<reqwest::Client, String> {
    static POOL: OnceLock<RwLock<HashMap<(String, bool), reqwest::Client>>> = OnceLock::new();
    let pool = POOL.get_or_init(|| RwLock::new(HashMap::new()));

    let proxy_str = proxy.unwrap_or("").trim().to_string();
    let key = (proxy_str.clone(), follow_redirects);

    if let Ok(read) = pool.read() {
        if let Some(c) = read.get(&key) {
            return Ok(c.clone());
        }
    }

    let policy = if follow_redirects {
        reqwest::redirect::Policy::limited(10)
    } else {
        reqwest::redirect::Policy::none()
    };
    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(policy);
    if !proxy_str.is_empty() {
        builder = builder
            .proxy(reqwest::Proxy::all(&proxy_str).map_err(|e| format!("invalid proxy: {e}"))?);
    }
    let client = builder.build().map_err(|e| format!("h2 client: {e}"))?;
    if let Ok(mut write) = pool.write() {
        write.insert(key, client.clone());
    }
    Ok(client)
}

#[derive(Debug, Deserialize)]
pub struct HttpRequest {
    pub url: String,
    #[serde(default = "default_method")]
    pub method: String,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    pub body: Option<String>,
    pub timeout_ms: Option<u64>,
    /// 可选系统代理 URL，如 "http://127.0.0.1:7890" 或 "socks5://127.0.0.1:1080"。
    /// None 或空字符串走直连。
    pub proxy_url: Option<String>,
    /// 为 true 时不自动跟随 3xx 跳转，直接返回 301/302 状态码与 Location 响应头。
    #[serde(default)]
    pub no_redirect: bool,
}

fn default_method() -> String {
    "GET".to_string()
}

#[derive(Debug, Serialize)]
pub struct HttpResponse {
    pub url: String,
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body: String,
}

/// 源脚本通过 invoke 调用的 HTTP — 绕 webview CORS。
/// 若目标站点绑定浏览器 TLS/JA4 指纹（如 WEDOS.protection），自动走已过盾的隐藏同源 WebView；
/// 若普通 WAF 已验证站点则切到 HTTP/2 浏览器请求栈并锁定验证 UA + Cookie。
#[tauri::command]
async fn script_http(app: tauri::AppHandle, req: HttpRequest) -> Result<HttpResponse, String> {
    if waf_session::requires_webview_transport(&req.url) {
        return exec_webview_http(&app, req).await;
    }
    if waf_session::is_verified_waf_host(&req.url) {
        return script_http_h2_inner(req).await;
    }

    tauri::async_runtime::spawn_blocking(move || -> Result<HttpResponse, String> {
        let timeout = std::time::Duration::from_millis(req.timeout_ms.unwrap_or(30_000));
        let agent = agent_for_opts(
            proxy_for_url(&req.url, req.proxy_url.as_deref()),
            !req.no_redirect,
        )?;

        let caller_ua = header_value(&req.headers, "User-Agent");
        let effective_ua = waf_session::effective_ua_for_url(&req.url, caller_ua, DEFAULT_UA);
        let merged_cookie = merge_cookie_header(&req.url, &req.headers);

        let mut request = agent.request(&req.method, &req.url).timeout(timeout);
        for (k, v) in &req.headers {
            if k.eq_ignore_ascii_case("cookie") && merged_cookie.is_some() {
                continue;
            }
            if k.eq_ignore_ascii_case("user-agent") {
                continue;
            }
            request = request.set(k, v);
        }
        request = request.set("User-Agent", &effective_ua);
        if let Some(c) = merged_cookie.as_deref() {
            request = request.set("Cookie", c);
        }

        // ureq 把 4xx/5xx 包装成 Err(Error::Status(code, resp)) —— 必须拆回正常响应返回给前端，
        // 否则 403(CF) / 468(雷池) / 503(WAF) 会直接变成 invoke 异常丢失响应头与挑战页 HTML。
        let call_result = match req.body {
            Some(body) if !body.is_empty() => request.send_string(&body),
            _ => request.call(),
        };
        let response = match call_result {
            Ok(resp) => resp,
            Err(ureq::Error::Status(_code, resp)) => resp,
            Err(e) => return Err(format!("{e}")),
        };

        let url = response.get_url().to_string();
        let status = response.status();
        let mut headers = HashMap::new();
        for name in response.headers_names() {
            if let Some(value) = response.header(&name) {
                headers.insert(name, value.to_string());
            }
        }
        let mut body = String::new();
        response
            .into_reader()
            .read_to_string(&mut body)
            .map_err(|e| format!("body read error: {e}"))?;
        Ok(HttpResponse {
            url,
            status,
            headers,
            body,
        })
    })
    .await
    .map_err(|e| format!("{e}"))?
}

async fn script_http_h2_inner(req: HttpRequest) -> Result<HttpResponse, String> {
    let timeout = std::time::Duration::from_millis(req.timeout_ms.unwrap_or(30_000));
    let client = h2_client_for_opts(
        proxy_for_url(&req.url, req.proxy_url.as_deref()),
        !req.no_redirect,
    )?;

    let method = reqwest::Method::from_bytes(req.method.as_bytes())
        .map_err(|e| format!("bad method: {e}"))?;
    let caller_ua = header_value(&req.headers, "User-Agent");
    let effective_ua = waf_session::effective_ua_for_url(&req.url, caller_ua, DEFAULT_UA);
    let merged_cookie = merge_cookie_header(&req.url, &req.headers);

    let mut request = client.request(method, &req.url).timeout(timeout);
    for (k, v) in &req.headers {
        if k.eq_ignore_ascii_case("cookie") && merged_cookie.is_some() {
            continue;
        }
        if k.eq_ignore_ascii_case("user-agent") {
            continue;
        }
        request = request.header(k, v);
    }
    request = request.header("User-Agent", &effective_ua);
    if header_value(&req.headers, "Accept-Language").is_none() {
        request = request.header("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8");
    }
    if header_value(&req.headers, "sec-ch-ua").is_none() {
        if let Some((ch_ua, ch_mobile, ch_platform)) = chrome_client_hints_for_ua(&effective_ua) {
            request = request
                .header("sec-ch-ua", ch_ua)
                .header("sec-ch-ua-mobile", ch_mobile)
                .header("sec-ch-ua-platform", ch_platform);
        }
    }
    if let Some(c) = merged_cookie.as_deref() {
        request = request.header("Cookie", c);
    }
    if let Some(body) = req.body {
        if !body.is_empty() {
            request = request.body(body);
        }
    }
    let response = request.send().await.map_err(|e| format!("{e}"))?;
    let url = response.url().to_string();
    let status = response.status().as_u16();
    let mut headers = HashMap::new();
    for (k, v) in response.headers().iter() {
        if let Ok(vs) = v.to_str() {
            headers.insert(k.as_str().to_string(), vs.to_string());
        }
    }
    let body = response.text().await.map_err(|e| format!("body: {e}"))?;
    Ok(HttpResponse {
        url,
        status,
        headers,
        body,
    })
}

/// HTTP/2-capable fetch —— 给 live.douyin.com / WAF 站点等需要 ALPN h2 + 浏览器头栈的端点用。
/// 若目标站点已被标记为强 TLS/JA4 指纹绑定（`requires_webview`），透明转发到已过盾的隐藏同源 WebView。
#[tauri::command]
async fn script_http_h2(app: tauri::AppHandle, req: HttpRequest) -> Result<HttpResponse, String> {
    if waf_session::requires_webview_transport(&req.url) {
        return exec_webview_http(&app, req).await;
    }
    script_http_h2_inner(req).await
}

/// 显式通过已过盾的隐藏同源 WebView 发起请求（100% 复用 Chromium/WebKit 原生 TLS JA4 指纹、Cookie 与代理出口）。
#[tauri::command]
async fn script_http_webview(
    app: tauri::AppHandle,
    req: HttpRequest,
) -> Result<HttpResponse, String> {
    exec_webview_http(&app, req).await
}

/// 将站点标记为需要 WebView 原生浏览器网络栈传输（当携带验证 Cookie 走 reqwest 仍被 WAF 拦截时由前端触发）。
#[tauri::command]
fn mark_waf_webview_host(url: String) -> Result<(), String> {
    waf_session::mark_requires_webview_transport(&url);
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct HttpBytesResponse {
    pub url: String,
    pub status: u16,
    pub headers: HashMap<String, String>,
    /// 响应体原始字节的 base64 编码。前端按 content-type 里的 charset 用
    /// TextDecoder 解码（GBK/GB18030 等),或当二进制(epub/图片)直接使用。
    pub body_base64: String,
}

async fn script_http_h2_bytes_inner(req: HttpRequest) -> Result<HttpBytesResponse, String> {
    use base64::Engine;
    let timeout = std::time::Duration::from_millis(req.timeout_ms.unwrap_or(30_000));
    let client = h2_client_for(proxy_for_url(&req.url, req.proxy_url.as_deref()))?;

    let method = reqwest::Method::from_bytes(req.method.as_bytes())
        .map_err(|e| format!("bad method: {e}"))?;
    let caller_ua = header_value(&req.headers, "User-Agent");
    let effective_ua = waf_session::effective_ua_for_url(&req.url, caller_ua, DEFAULT_UA);
    let merged_cookie = merge_cookie_header(&req.url, &req.headers);

    let mut request = client.request(method, &req.url).timeout(timeout);
    for (k, v) in &req.headers {
        if k.eq_ignore_ascii_case("cookie") && merged_cookie.is_some() {
            continue;
        }
        if k.eq_ignore_ascii_case("user-agent") {
            continue;
        }
        request = request.header(k, v);
    }
    request = request.header("User-Agent", &effective_ua);
    if header_value(&req.headers, "Accept-Language").is_none() {
        request = request.header("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8");
    }
    if header_value(&req.headers, "sec-ch-ua").is_none() {
        if let Some((ch_ua, ch_mobile, ch_platform)) = chrome_client_hints_for_ua(&effective_ua) {
            request = request
                .header("sec-ch-ua", ch_ua)
                .header("sec-ch-ua-mobile", ch_mobile)
                .header("sec-ch-ua-platform", ch_platform);
        }
    }
    if let Some(c) = merged_cookie.as_deref() {
        request = request.header("Cookie", c);
    }
    if let Some(body) = req.body {
        if !body.is_empty() {
            request = request.body(body);
        }
    }
    let response = request.send().await.map_err(|e| format!("{e}"))?;
    let url = response.url().to_string();
    let status = response.status().as_u16();
    let mut headers = HashMap::new();
    for (k, v) in response.headers().iter() {
        if let Ok(vs) = v.to_str() {
            headers.insert(k.as_str().to_string(), vs.to_string());
        }
    }
    let bytes = response.bytes().await.map_err(|e| format!("body: {e}"))?;
    let capped = if bytes.len() > 32 * 1024 * 1024 {
        &bytes[..32 * 1024 * 1024]
    } else {
        &bytes[..]
    };
    let body_base64 = base64::engine::general_purpose::STANDARD.encode(capped);
    Ok(HttpBytesResponse {
        url,
        status,
        headers,
        body_base64,
    })
}

/// 与 `script_http` 同源,但**不做** UTF-8 lossy 解码 —— 返回原始字节的 base64。
///
/// **为什么需要**:`script_http` 用 `read_to_string` 把 body 当 UTF-8 读,
/// 国内多数 Legado 小说源返回 GBK/GB18030,lossy 解码会把正文糊成乱码;
/// epub 这类二进制更是直接报废。本命令把字节原样带回前端,由前端按
/// content-type charset(TextDecoder 支持 gbk/gb18030)解码,或当二进制用。
#[tauri::command]
async fn script_http_bytes(req: HttpRequest) -> Result<HttpBytesResponse, String> {
    if waf_session::is_verified_waf_host(&req.url) {
        return script_http_h2_bytes_inner(req).await;
    }

    tauri::async_runtime::spawn_blocking(move || -> Result<HttpBytesResponse, String> {
        use base64::Engine;
        let timeout = std::time::Duration::from_millis(req.timeout_ms.unwrap_or(30_000));
        let agent = agent_for(proxy_for_url(&req.url, req.proxy_url.as_deref()))?;

        let caller_ua = header_value(&req.headers, "User-Agent");
        let effective_ua = waf_session::effective_ua_for_url(&req.url, caller_ua, DEFAULT_UA);
        let merged_cookie = merge_cookie_header(&req.url, &req.headers);

        let mut request = agent.request(&req.method, &req.url).timeout(timeout);
        for (k, v) in &req.headers {
            if k.eq_ignore_ascii_case("cookie") && merged_cookie.is_some() {
                continue;
            }
            if k.eq_ignore_ascii_case("user-agent") {
                continue;
            }
            request = request.set(k, v);
        }
        request = request.set("User-Agent", &effective_ua);
        if let Some(c) = merged_cookie.as_deref() {
            request = request.set("Cookie", c);
        }

        let call_result = match req.body {
            Some(body) if !body.is_empty() => request.send_string(&body),
            _ => request.call(),
        };
        let response = match call_result {
            Ok(resp) => resp,
            Err(ureq::Error::Status(_code, resp)) => resp,
            Err(e) => return Err(format!("{e}")),
        };

        let url = response.get_url().to_string();
        let status = response.status();
        let mut headers = HashMap::new();
        for name in response.headers_names() {
            if let Some(value) = response.header(&name) {
                headers.insert(name, value.to_string());
            }
        }
        let mut bytes: Vec<u8> = Vec::new();
        response
            .into_reader()
            .take(32 * 1024 * 1024)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("body read error: {e}"))?;
        let body_base64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        Ok(HttpBytesResponse {
            url,
            status,
            headers,
            body_base64,
        })
    })
    .await
    .map_err(|e| format!("{e}"))?
}

#[derive(Debug, Serialize)]
pub struct LocalVideo {
    pub path: String,
    pub name: String,
    pub size: u64,
    pub modified: u64,
    pub extension: String,
}

const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "m4v", "webm", "mov", "mkv", "avi", "flv", "ts", "wmv", "3gp", "ogv",
];

fn visit(
    dir: &Path,
    out: &mut Vec<LocalVideo>,
    max_depth: u32,
    current_depth: u32,
) -> std::io::Result<()> {
    if current_depth > max_depth {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir)? {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if path.is_dir() {
            if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                if name.starts_with('.') {
                    continue;
                }
            }
            let _ = visit(&path, out, max_depth, current_depth + 1);
        } else if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            let ext_lower = ext.to_lowercase();
            if VIDEO_EXTENSIONS.contains(&ext_lower.as_str()) {
                if let Ok(meta) = entry.metadata() {
                    let name = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .to_string();
                    let modified = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    out.push(LocalVideo {
                        path: path.to_string_lossy().to_string(),
                        name,
                        size: meta.len(),
                        modified,
                        extension: ext_lower,
                    });
                }
            }
        }
    }
    Ok(())
}

#[tauri::command]
fn scan_local_videos(dir: String, max_depth: Option<u32>) -> Result<Vec<LocalVideo>, String> {
    let path = PathBuf::from(&dir);
    if !path.exists() {
        return Err(format!("path does not exist: {dir}"));
    }
    if !path.is_dir() {
        return Err(format!("path is not a directory: {dir}"));
    }
    let mut out = Vec::new();
    visit(&path, &mut out, max_depth.unwrap_or(4), 0).map_err(|e| e.to_string())?;
    out.sort_by(|a, b| b.modified.cmp(&a.modified));
    Ok(out)
}

// ── 本地音乐入库(对齐 CyreneMusic local_music.rs:lofty 读标签)──

const AUDIO_EXTENSIONS: &[&str] = &["mp3", "flac", "wav", "ogg", "m4a", "aac", "wma", "opus"];

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct LocalTrackMeta {
    pub file_path: String,
    pub name: String,
    pub artists: String,
    pub album: String,
    pub duration: f64,
    pub cover_data_url: Option<String>,
    pub lyric: Option<String>,
    /// 文件最后修改时间(Unix 毫秒),用于增量扫描比对。
    pub mtime: i64,
}

/// 轻量文件条目:只含路径 + mtime,不解析标签(用于增量扫描的 diff 阶段)。
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct LocalFileEntry {
    pub file_path: String,
    pub mtime: i64,
}

/// 读取文件最后修改时间(Unix 毫秒),失败返回 0。
fn file_mtime_ms(path: &Path) -> i64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn extract_audio_metadata(path: &Path) -> Option<LocalTrackMeta> {
    use base64::Engine;
    use lofty::prelude::*;
    use lofty::probe::Probe;

    let tagged_file = Probe::open(path).ok()?.read().ok()?;
    let duration = tagged_file.properties().duration().as_secs_f64();
    let tag = tagged_file.primary_tag().or_else(|| tagged_file.first_tag());

    let (title, artists, album, lyric, cover_data_url) = if let Some(tag) = tag {
        let title = tag.title().map(|s| s.to_string()).unwrap_or_default();
        let artist = tag.artist().map(|s| s.to_string()).unwrap_or_default();
        let album = tag.album().map(|s| s.to_string()).unwrap_or_default();
        let lyric = tag.get_string(&ItemKey::Lyrics).map(|s| s.to_string());
        let cover = tag.pictures().first().map(|pic| {
            let mime = match pic.mime_type() {
                Some(lofty::picture::MimeType::Png) => "image/png",
                Some(lofty::picture::MimeType::Bmp) => "image/bmp",
                _ => "image/jpeg",
            };
            let b64 = base64::engine::general_purpose::STANDARD.encode(pic.data());
            format!("data:{};base64,{}", mime, b64)
        });
        (title, artist, album, lyric, cover)
    } else {
        (String::new(), String::new(), String::new(), None, None)
    };

    let name = if title.is_empty() {
        path.file_stem().and_then(|s| s.to_str()).unwrap_or("Unknown").to_string()
    } else {
        title
    };

    Some(LocalTrackMeta {
        file_path: path.to_string_lossy().to_string(),
        name,
        artists: if artists.is_empty() { "未知歌手".to_string() } else { artists },
        album: if album.is_empty() { "未知专辑".to_string() } else { album },
        duration,
        cover_data_url,
        lyric,
        mtime: file_mtime_ms(path),
    })
}

fn visit_audio(dir: &Path, out: &mut Vec<LocalTrackMeta>, max_depth: u32, depth: u32) -> std::io::Result<()> {
    if depth > max_depth {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir)? {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if path.is_dir() {
            if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                if name.starts_with('.') {
                    continue;
                }
            }
            let _ = visit_audio(&path, out, max_depth, depth + 1);
        } else if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            if AUDIO_EXTENSIONS.contains(&ext.to_lowercase().as_str()) {
                if let Some(meta) = extract_audio_metadata(&path) {
                    out.push(meta);
                }
            }
        }
    }
    Ok(())
}

#[tauri::command]
fn scan_music_folder(dir: String, max_depth: Option<u32>) -> Result<Vec<LocalTrackMeta>, String> {
    let path = PathBuf::from(&dir);
    if !path.is_dir() {
        return Err(format!("path is not a directory: {dir}"));
    }
    let mut out = Vec::new();
    visit_audio(&path, &mut out, max_depth.unwrap_or(6), 0).map_err(|e| e.to_string())?;
    Ok(out)
}

/// 只遍历目录收集音频文件路径 + mtime(不读标签),用于增量扫描的快速 diff。
fn visit_audio_files(dir: &Path, out: &mut Vec<LocalFileEntry>, max_depth: u32, depth: u32) -> std::io::Result<()> {
    if depth > max_depth {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir)? {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        if path.is_dir() {
            if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                if name.starts_with('.') {
                    continue;
                }
            }
            let _ = visit_audio_files(&path, out, max_depth, depth + 1);
        } else if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            if AUDIO_EXTENSIONS.contains(&ext.to_lowercase().as_str()) {
                out.push(LocalFileEntry {
                    file_path: path.to_string_lossy().to_string(),
                    mtime: file_mtime_ms(&path),
                });
            }
        }
    }
    Ok(())
}

/// 列出目录下所有音频文件的路径 + mtime(不解析标签,很快)。前端拿来跟缓存 diff。
#[tauri::command]
fn list_music_files(dir: String, max_depth: Option<u32>) -> Result<Vec<LocalFileEntry>, String> {
    let path = PathBuf::from(&dir);
    if !path.is_dir() {
        return Err(format!("path is not a directory: {dir}"));
    }
    let mut out = Vec::new();
    visit_audio_files(&path, &mut out, max_depth.unwrap_or(6), 0).map_err(|e| e.to_string())?;
    Ok(out)
}

/// 解析指定的若干音频文件(增量扫描:只解析新增/变更的文件)。读不出标签的文件跳过。
#[tauri::command]
fn extract_music_metadata(paths: Vec<String>) -> Result<Vec<LocalTrackMeta>, String> {
    let mut out = Vec::with_capacity(paths.len());
    for p in &paths {
        let path = Path::new(p);
        if let Some(meta) = extract_audio_metadata(path) {
            out.push(meta);
        }
    }
    Ok(out)
}

/// 读取同名 .lrc 歌词(对齐 CyreneMusic read_lrc_file)。
#[tauri::command]
fn read_lrc_file(audio_path: String) -> Result<Option<String>, String> {
    let lrc = Path::new(&audio_path).with_extension("lrc");
    if lrc.exists() {
        std::fs::read_to_string(&lrc).map(Some).map_err(|e| e.to_string())
    } else {
        Ok(None)
    }
}

#[derive(Debug, Deserialize)]
pub struct VodDownloadRequest {
    pub task_id: String,
    pub url: String,
    pub stream_type: Option<String>,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    pub title: String,
    pub episode_title: String,
    pub download_dir: Option<String>,
    pub proxy_url: Option<String>,
}

#[derive(Debug, Serialize, Clone)]
pub struct VodDownloadProgress {
    pub task_id: String,
    pub status: String,
    pub progress: f64,
    pub downloaded: u64,
    pub total: Option<u64>,
    pub path: Option<String>,
    pub message: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct VodDownloadResult {
    pub path: String,
    pub bytes: u64,
    pub kind: String,
}

fn emit_vod_download_progress(
    app: &tauri::AppHandle,
    task_id: &str,
    status: &str,
    progress: f64,
    downloaded: u64,
    total: Option<u64>,
    path: Option<&Path>,
    message: Option<String>,
) {
    let payload = VodDownloadProgress {
        task_id: task_id.to_string(),
        status: status.to_string(),
        progress: progress.clamp(0.0, 100.0),
        downloaded,
        total,
        path: path.map(|p| p.to_string_lossy().to_string()),
        message,
    };
    let _ = app.emit("vod-download-progress", payload);
}

fn sanitize_file_component(value: &str, fallback: &str) -> String {
    let mut out = String::new();
    for ch in value.chars() {
        if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
            out.push(' ');
        } else {
            out.push(ch);
        }
        if out.chars().count() >= 80 {
            break;
        }
    }
    let cleaned = out
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_matches(|c| c == '.' || c == ' ')
        .to_string();
    if cleaned.is_empty() {
        fallback.to_string()
    } else {
        cleaned
    }
}

fn unique_path(mut path: PathBuf) -> PathBuf {
    if !path.exists() {
        return path;
    }
    let parent = path.parent().map(Path::to_path_buf).unwrap_or_default();
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("download")
        .to_string();
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_string());
    for i in 2..10_000 {
        let name = match &ext {
            Some(ext) => format!("{stem} ({i}).{ext}"),
            None => format!("{stem} ({i})"),
        };
        path = parent.join(name);
        if !path.exists() {
            return path;
        }
    }
    path
}

fn vod_download_root(app: &tauri::AppHandle, custom_dir: Option<&str>) -> Result<PathBuf, String> {
    let root = if let Some(dir) = custom_dir.map(str::trim).filter(|s| !s.is_empty()) {
        PathBuf::from(dir)
    } else {
        let base = app
            .path()
            .download_dir()
            .or_else(|_| app.path().app_data_dir())
            .map_err(|e| format!("download dir: {e}"))?;
        base.join("DouyTV")
    };
    std::fs::create_dir_all(&root).map_err(|e| format!("create download dir: {e}"))?;
    Ok(root)
}

fn download_pause_set() -> &'static RwLock<HashSet<String>> {
    static PAUSED: OnceLock<RwLock<HashSet<String>>> = OnceLock::new();
    PAUSED.get_or_init(|| RwLock::new(HashSet::new()))
}

fn is_download_paused(task_id: &str) -> bool {
    download_pause_set()
        .read()
        .map(|set| set.contains(task_id))
        .unwrap_or(false)
}

#[tauri::command]
fn vod_set_download_paused(task_id: String, paused: bool) -> Result<(), String> {
    let mut set = download_pause_set()
        .write()
        .map_err(|_| "download pause set poisoned".to_string())?;
    if paused {
        set.insert(task_id);
    } else {
        set.remove(&task_id);
    }
    Ok(())
}

#[tauri::command]
fn open_vod_download_path(path: String, reveal: Option<bool>) -> Result<(), String> {
    let input = PathBuf::from(path);
    let target = if reveal.unwrap_or(false) {
        if input.is_dir() {
            input
        } else {
            input
                .parent()
                .map(Path::to_path_buf)
                .ok_or_else(|| "download path has no parent".to_string())?
        }
    } else {
        input
    };

    if !target.exists() {
        return Err(format!("download path does not exist: {}", target.display()));
    }

    #[cfg(target_os = "windows")]
    let mut command = {
        let mut c = std::process::Command::new("explorer");
        c.arg(&target);
        c
    };

    #[cfg(target_os = "macos")]
    let mut command = {
        let mut c = std::process::Command::new("open");
        c.arg(&target);
        c
    };

    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(&target);
        c
    };

    command
        .spawn()
        .map_err(|e| format!("open download path: {e}"))?;
    Ok(())
}

fn header_value<'a>(headers: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

#[derive(Debug, Deserialize)]
pub struct MusicDownloadRequest {
    pub task_id: String,
    pub url: String,
    #[serde(default)]
    pub headers: HashMap<String, String>,
    pub title: String,
    pub artist: String,
    pub download_dir: Option<String>,
    pub proxy_url: Option<String>,
}

/// 音乐下载根目录：自定义 > 系统音频目录/DouyTV > 下载目录/DouyTV。
fn music_download_root(app: &tauri::AppHandle, custom_dir: Option<&str>) -> Result<PathBuf, String> {
    let root = if let Some(dir) = custom_dir.map(str::trim).filter(|s| !s.is_empty()) {
        PathBuf::from(dir)
    } else {
        let base = app
            .path()
            .audio_dir()
            .or_else(|_| app.path().download_dir())
            .or_else(|_| app.path().app_data_dir())
            .map_err(|e| format!("resolve audio dir: {e}"))?;
        base.join("DouyTV")
    };
    std::fs::create_dir_all(&root).map_err(|e| format!("create music dir: {e}"))?;
    Ok(root)
}

/// 从 URL / content-type 推断音频扩展名，默认 mp3。
fn music_extension(url: &str, content_type: Option<&str>) -> String {
    if let Some(ct) = content_type {
        let ct = ct.to_lowercase();
        if ct.contains("flac") {
            return "flac".to_string();
        }
        if ct.contains("mp4") || ct.contains("m4a") || ct.contains("aac") {
            return "m4a".to_string();
        }
        if ct.contains("wav") {
            return "wav".to_string();
        }
        if ct.contains("ogg") {
            return "ogg".to_string();
        }
        if ct.contains("mpeg") || ct.contains("mp3") {
            return "mp3".to_string();
        }
    }
    match ext_from_url(url).as_deref() {
        Some(e @ ("flac" | "m4a" | "wav" | "ogg" | "aac" | "mp3")) => e.to_string(),
        _ => "mp3".to_string(),
    }
}

/// 下载单首音乐到本地（带 Referer/UA、进度事件、暂停支持）。
#[tauri::command]
async fn music_download(
    app: tauri::AppHandle,
    req: MusicDownloadRequest,
) -> Result<VodDownloadResult, String> {
    let client = match download_client(req.proxy_url.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            emit_vod_download_progress(&app, &req.task_id, "error", 0.0, 0, None, None, Some(e.clone()));
            return Err(e);
        }
    };

    let run = async {
        let root = music_download_root(&app, req.download_dir.as_deref())?;
        let artist = sanitize_file_component(&req.artist, "未知歌手");
        let title = sanitize_file_component(&req.title, "未知歌曲");

        let head_resp = apply_download_headers(client.head(&req.url), &req.url, &req.headers)
            .send()
            .await
            .ok();
        let content_type = head_resp
            .as_ref()
            .and_then(|r| r.headers().get("content-type"))
            .and_then(|v| v.to_str().ok());
        let ext = music_extension(&req.url, content_type);
        let path = unique_path(root.join(format!("{artist} - {title}.{ext}")));

        emit_vod_download_progress(&app, &req.task_id, "downloading", 0.0, 0, None, Some(&path), None);
        let bytes = download_url_to_file(
            &app,
            &req.task_id,
            &client,
            &req.url,
            &req.headers,
            &path,
            0.0,
            100.0,
            0,
        )
        .await?;
        Ok::<VodDownloadResult, String>(VodDownloadResult {
            path: path.to_string_lossy().to_string(),
            bytes,
            kind: "file".to_string(),
        })
    };

    match run.await {
        Ok(result) => {
            emit_vod_download_progress(
                &app,
                &req.task_id,
                "done",
                100.0,
                result.bytes,
                Some(result.bytes),
                Some(Path::new(&result.path)),
                None,
            );
            Ok(result)
        }
        Err(e) => {
            let status = if e == "DOWNLOAD_PAUSED" { "paused" } else { "error" };
            emit_vod_download_progress(&app, &req.task_id, status, 0.0, 0, None, None, Some(e.clone()));
            Err(e)
        }
    }
}


fn download_client(proxy: Option<&str>) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::limited(10));
    if let Some(proxy) = proxy.filter(|s| !s.trim().is_empty()) {
        builder = builder.proxy(reqwest::Proxy::all(proxy).map_err(|e| format!("proxy: {e}"))?);
    }
    builder.build().map_err(|e| format!("download client: {e}"))
}

fn apply_download_headers(
    mut req: reqwest::RequestBuilder,
    url: &str,
    headers: &HashMap<String, String>,
) -> reqwest::RequestBuilder {
    let caller_ua = header_value(headers, "User-Agent");
    let effective_ua = waf_session::effective_ua_for_url(url, caller_ua, DEFAULT_UA);
    let has_referer = header_value(headers, "Referer").is_some();
    let merged_cookie = merge_cookie_header(url, headers);
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("cookie") && merged_cookie.is_some() {
            continue;
        }
        if k.eq_ignore_ascii_case("user-agent") {
            continue;
        }
        req = req.header(k.as_str(), v.as_str());
    }
    req = req.header("User-Agent", effective_ua);
    if !has_referer {
        req = req.header("Referer", "https://movie.douban.com/");
    }
    if let Some(cookie) = merged_cookie {
        req = req.header("Cookie", cookie);
    }
    req
}

fn ext_from_url(url: &str) -> Option<String> {
    Url::parse(url)
        .ok()
        .and_then(|u| {
            Path::new(u.path())
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_lowercase())
        })
        .filter(|e| e.len() <= 8 && e.chars().all(|c| c.is_ascii_alphanumeric()))
}

fn direct_extension(url: &str, stream_type: Option<&str>, content_type: Option<&str>) -> String {
    if let Some(kind) = stream_type {
        match kind {
            "mp4" => return "mp4".to_string(),
            "flv" => return "flv".to_string(),
            "dash" => return "mpd".to_string(),
            _ => {}
        }
    }
    if let Some(ext) = ext_from_url(url) {
        if ext != "m3u8" && ext != "m3u" {
            return ext;
        }
    }
    let ct = content_type.unwrap_or("").to_lowercase();
    if ct.contains("webm") {
        "webm".to_string()
    } else if ct.contains("matroska") {
        "mkv".to_string()
    } else if ct.contains("mpeg") || ct.contains("mp2t") {
        "ts".to_string()
    } else {
        "mp4".to_string()
    }
}

fn looks_like_hls(url: &str, stream_type: Option<&str>) -> bool {
    if stream_type == Some("hls") {
        return true;
    }
    let lower = url.to_lowercase();
    lower.contains(".m3u8") || lower.ends_with(".m3u") || lower.contains(".m3u?")
}

async fn fetch_text_for_download(
    client: &reqwest::Client,
    url: &str,
    headers: &HashMap<String, String>,
) -> Result<String, String> {
    let resp = apply_download_headers(client.get(url), url, headers)
        .send()
        .await
        .map_err(|e| format!("fetch playlist: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("playlist HTTP {}", status.as_u16()));
    }
    resp.text()
        .await
        .map_err(|e| format!("read playlist: {e}"))
}

async fn download_url_to_file(
    app: &tauri::AppHandle,
    task_id: &str,
    client: &reqwest::Client,
    url: &str,
    headers: &HashMap<String, String>,
    path: &Path,
    base_progress: f64,
    progress_span: f64,
    downloaded_base: u64,
) -> Result<u64, String> {
    let resp = apply_download_headers(client.get(url), url, headers)
        .send()
        .await
        .map_err(|e| format!("download request: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("download HTTP {}: {url}", status.as_u16()));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create dir: {e}"))?;
    }
    let total = resp.content_length();
    let mut file = std::fs::File::create(path).map_err(|e| format!("create file: {e}"))?;
    let mut stream = resp.bytes_stream();
    let mut downloaded = 0u64;
    let mut last_emit = Instant::now();
    while let Some(chunk) = stream.next().await {
        if is_download_paused(task_id) {
            return Err("DOWNLOAD_PAUSED".to_string());
        }
        let chunk = chunk.map_err(|e| format!("read stream: {e}"))?;
        file.write_all(&chunk)
            .map_err(|e| format!("write file: {e}"))?;
        downloaded += chunk.len() as u64;
        if last_emit.elapsed() >= Duration::from_millis(250) {
            let inner = total
                .map(|t| if t > 0 { downloaded as f64 / t as f64 } else { 0.0 })
                .unwrap_or(0.0);
            emit_vod_download_progress(
                app,
                task_id,
                "downloading",
                base_progress + progress_span * inner,
                downloaded_base + downloaded,
                total.map(|t| downloaded_base + t),
                Some(path),
                None,
            );
            last_emit = Instant::now();
        }
    }
    file.flush().map_err(|e| format!("flush file: {e}"))?;
    Ok(downloaded)
}

async fn append_url_to_file(
    app: &tauri::AppHandle,
    task_id: &str,
    client: &reqwest::Client,
    url: &str,
    headers: &HashMap<String, String>,
    range: Option<(u64, u64)>,
    file: &mut std::fs::File,
    base_progress: f64,
    progress_span: f64,
    downloaded_base: u64,
    output_path: &Path,
) -> Result<u64, String> {
    let mut req = apply_download_headers(client.get(url), url, headers);
    if let Some((start, end)) = range {
        req = req.header("Range", format!("bytes={start}-{end}"));
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("download request: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("download HTTP {}: {url}", status.as_u16()));
    }
    if range.is_some() && status.as_u16() != 206 {
        return Err(format!(
            "download HTTP {} ignored HLS byte range: {url}",
            status.as_u16()
        ));
    }
    let total = resp.content_length();
    let mut stream = resp.bytes_stream();
    let mut downloaded = 0u64;
    let mut last_emit = Instant::now();
    while let Some(chunk) = stream.next().await {
        if is_download_paused(task_id) {
            return Err("DOWNLOAD_PAUSED".to_string());
        }
        let chunk = chunk.map_err(|e| format!("read stream: {e}"))?;
        file.write_all(&chunk)
            .map_err(|e| format!("append file: {e}"))?;
        downloaded += chunk.len() as u64;
        if last_emit.elapsed() >= Duration::from_millis(250) {
            let inner = total
                .map(|t| if t > 0 { downloaded as f64 / t as f64 } else { 0.0 })
                .unwrap_or(0.0);
            emit_vod_download_progress(
                app,
                task_id,
                "downloading",
                base_progress + progress_span * inner,
                downloaded_base + downloaded,
                None,
                Some(output_path),
                None,
            );
            last_emit = Instant::now();
        }
    }
    Ok(downloaded)
}

async fn download_url_to_mp4_muxer(
    app: &tauri::AppHandle,
    task_id: &str,
    client: &reqwest::Client,
    url: &str,
    headers: &HashMap<String, String>,
    range: Option<(u64, u64)>,
    muxer: &mut ts_mp4::TsMp4Muxer,
    base_progress: f64,
    progress_span: f64,
    downloaded_base: u64,
    output_path: &Path,
) -> Result<u64, String> {
    let mut req = apply_download_headers(client.get(url), url, headers);
    if let Some((start, end)) = range {
        req = req.header("Range", format!("bytes={start}-{end}"));
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("download request: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("download HTTP {}: {url}", status.as_u16()));
    }
    if range.is_some() && status.as_u16() != 206 {
        return Err(format!(
            "download HTTP {} ignored HLS byte range: {url}",
            status.as_u16()
        ));
    }
    let total = resp.content_length();
    let mut stream = resp.bytes_stream();
    let mut buf = Vec::new();
    let mut downloaded = 0u64;
    let mut last_emit = Instant::now();
    while let Some(chunk) = stream.next().await {
        if is_download_paused(task_id) {
            return Err("DOWNLOAD_PAUSED".to_string());
        }
        let chunk = chunk.map_err(|e| format!("read stream: {e}"))?;
        downloaded += chunk.len() as u64;
        buf.extend_from_slice(&chunk);
        if last_emit.elapsed() >= Duration::from_millis(250) {
            let inner = total
                .map(|t| if t > 0 { downloaded as f64 / t as f64 } else { 0.0 })
                .unwrap_or(0.0);
            emit_vod_download_progress(
                app,
                task_id,
                "downloading",
                base_progress + progress_span * inner,
                downloaded_base + downloaded,
                None,
                Some(output_path),
                None,
            );
            last_emit = Instant::now();
        }
    }
    muxer.push_ts(&buf)?;
    Ok(downloaded)
}

fn absolutize_hls_url(base_url: &str, maybe_relative: &str) -> String {
    if maybe_relative.starts_with("http://") || maybe_relative.starts_with("https://") {
        maybe_relative.to_string()
    } else if maybe_relative.starts_with("//") {
        Url::parse(base_url)
            .map(|base| format!("{}:{}", base.scheme(), maybe_relative))
            .unwrap_or_else(|_| maybe_relative.to_string())
    } else {
        Url::parse(base_url)
            .ok()
            .and_then(|base| base.join(maybe_relative).ok())
            .map(|u| u.to_string())
            .unwrap_or_else(|| maybe_relative.to_string())
    }
}

fn extract_attr_uri(line: &str) -> Option<String> {
    extract_hls_attr(line, "URI")
}

fn extract_hls_attr(line: &str, key: &str) -> Option<String> {
    let attrs = line.split_once(':')?.1;
    let bytes = attrs.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i] == b',' || bytes[i].is_ascii_whitespace()) {
            i += 1;
        }
        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' && bytes[i] != b',' {
            i += 1;
        }
        let attr_key = attrs[key_start..i].trim();
        if i >= bytes.len() || bytes[i] != b'=' {
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            continue;
        }
        i += 1;

        let value = if i < bytes.len() && bytes[i] == b'"' {
            i += 1;
            let value_start = i;
            while i < bytes.len() && bytes[i] != b'"' {
                i += 1;
            }
            let out = attrs[value_start..i].to_string();
            if i < bytes.len() {
                i += 1;
            }
            out
        } else {
            let value_start = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            attrs[value_start..i].trim().to_string()
        };

        if attr_key.eq_ignore_ascii_case(key) {
            return Some(value);
        }
    }
    None
}

fn parse_hls_byterange_value(
    value: &str,
    next_offset: &mut Option<u64>,
) -> Result<(u64, u64), String> {
    let value = value.trim().trim_matches('"');
    let (len_text, offset_text) = value
        .split_once('@')
        .map(|(len, offset)| (len.trim(), Some(offset.trim())))
        .unwrap_or_else(|| (value.trim(), None));
    let len = len_text
        .parse::<u64>()
        .map_err(|_| format!("invalid HLS BYTERANGE length: {value}"))?;
    if len == 0 {
        return Err("invalid HLS BYTERANGE length: 0".to_string());
    }
    let start = match offset_text.filter(|s| !s.is_empty()) {
        Some(offset) => offset
            .parse::<u64>()
            .map_err(|_| format!("invalid HLS BYTERANGE offset: {value}"))?,
        None => next_offset.unwrap_or(0),
    };
    let end = start
        .checked_add(len)
        .and_then(|v| v.checked_sub(1))
        .ok_or_else(|| format!("invalid HLS BYTERANGE overflow: {value}"))?;
    let next = end
        .checked_add(1)
        .ok_or_else(|| format!("invalid HLS BYTERANGE overflow: {value}"))?;
    *next_offset = Some(next);
    Ok((start, end))
}

fn parse_bandwidth(line: &str) -> u64 {
    let Some(start) = line.find("BANDWIDTH=") else {
        return 0;
    };
    let rest = &line[start + "BANDWIDTH=".len()..];
    rest.chars()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .parse()
        .unwrap_or(0)
}

fn pick_hls_variant(master: &str, base_url: &str) -> Option<String> {
    let mut pending_bandwidth: Option<u64> = None;
    let mut best: Option<(u64, String)> = None;
    for line in master.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("#EXT-X-STREAM-INF") {
            pending_bandwidth = Some(parse_bandwidth(trimmed));
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(bw) = pending_bandwidth.take() {
            let abs = absolutize_hls_url(base_url, trimmed);
            if best.as_ref().map(|(best_bw, _)| bw > *best_bw).unwrap_or(true) {
                best = Some((bw, abs));
            }
        }
    }
    best.map(|(_, url)| url)
}

async fn download_direct_media(
    app: &tauri::AppHandle,
    req: &VodDownloadRequest,
    client: &reqwest::Client,
) -> Result<VodDownloadResult, String> {
    let root = vod_download_root(app, req.download_dir.as_deref())?;
    let title = sanitize_file_component(&req.title, "视频");
    let episode = sanitize_file_component(&req.episode_title, "正片");
    let folder = root.join(&title);
    std::fs::create_dir_all(&folder).map_err(|e| format!("create title dir: {e}"))?;

    let head_resp = apply_download_headers(client.head(&req.url), &req.url, &req.headers)
        .send()
        .await
        .ok();
    let content_type = head_resp
        .as_ref()
        .and_then(|r| r.headers().get("content-type"))
        .and_then(|v| v.to_str().ok());
    let ext = direct_extension(
        &req.url,
        req.stream_type.as_deref(),
        content_type,
    );
    if ext == "ts" {
        let path = unique_path(folder.join(format!("{episode}.mp4")));
        emit_vod_download_progress(
            app,
            &req.task_id,
            "downloading",
            1.0,
            0,
            None,
            Some(&path),
            Some("下载并封装 MPEG-TS".to_string()),
        );
        let mut muxer = ts_mp4::TsMp4Muxer::create(&path)?;
        let downloaded = download_url_to_mp4_muxer(
            app,
            &req.task_id,
            client,
            &req.url,
            &req.headers,
            None,
            &mut muxer,
            1.0,
            97.0,
            0,
            &path,
        )
        .await?;
        emit_vod_download_progress(
            app,
            &req.task_id,
            "downloading",
            99.0,
            downloaded,
            None,
            Some(&path),
            Some("封装 MP4".to_string()),
        );
        let bytes = muxer.finish().map_err(|e| {
            let _ = std::fs::remove_file(&path);
            e
        })?;
        return Ok(VodDownloadResult {
            path: path.to_string_lossy().to_string(),
            bytes,
            kind: "file".to_string(),
        });
    }
    let path = unique_path(folder.join(format!("{episode}.{ext}")));
    emit_vod_download_progress(
        app,
        &req.task_id,
        "downloading",
        1.0,
        0,
        None,
        Some(&path),
        Some("开始下载".to_string()),
    );
    let bytes = download_url_to_file(
        app,
        &req.task_id,
        client,
        &req.url,
        &req.headers,
        &path,
        1.0,
        98.0,
        0,
    )
    .await?;
    Ok(VodDownloadResult {
        path: path.to_string_lossy().to_string(),
        bytes,
        kind: "file".to_string(),
    })
}

async fn download_hls_media(
    app: &tauri::AppHandle,
    req: &VodDownloadRequest,
    client: &reqwest::Client,
) -> Result<VodDownloadResult, String> {
    let root = vod_download_root(app, req.download_dir.as_deref())?;
    let title = sanitize_file_component(&req.title, "视频");
    let episode = sanitize_file_component(&req.episode_title, "正片");
    let folder = root.join(&title);
    std::fs::create_dir_all(&folder).map_err(|e| format!("create title dir: {e}"))?;

    emit_vod_download_progress(
        app,
        &req.task_id,
        "downloading",
        1.0,
        0,
        None,
        Some(&folder),
        Some("读取 HLS 播放列表".to_string()),
    );

    let master = fetch_text_for_download(client, &req.url, &req.headers).await?;
    let (playlist_url, playlist_text) = if master.contains("#EXT-X-STREAM-INF") {
        let variant = pick_hls_variant(&master, &req.url)
            .ok_or_else(|| "HLS master playlist has no playable variant".to_string())?;
        let text = fetch_text_for_download(client, &variant, &req.headers).await?;
        (variant, text)
    } else {
        (req.url.clone(), master)
    };

    if playlist_text
        .lines()
        .any(|line| line.trim().starts_with("#EXT-X-KEY"))
    {
        return Err("该 HLS 使用加密分片，当前下载器不能合并为完整视频文件。".to_string());
    }

    let resource_count = playlist_text
        .lines()
        .filter(|line| {
            let trimmed = line.trim();
            !trimmed.is_empty() && (!trimmed.starts_with('#') || trimmed.starts_with("#EXT-X-MAP"))
        })
        .count()
        .max(1);

    let has_init_map = playlist_text
        .lines()
        .any(|line| line.trim().starts_with("#EXT-X-MAP"));
    if !has_init_map {
        let final_path = unique_path(folder.join(format!("{episode}.mp4")));
        let mut muxer = ts_mp4::TsMp4Muxer::create(&final_path)?;
        let mut downloaded_total = 0u64;
        let mut done_count = 0usize;
        let mut pending_range: Option<(u64, u64)> = None;
        let mut next_byterange_offset: Option<u64> = None;
        for line in playlist_text.lines() {
            let trimmed = line.trim();
            if let Some(value) = trimmed.strip_prefix("#EXT-X-BYTERANGE:") {
                pending_range =
                    Some(parse_hls_byterange_value(value, &mut next_byterange_offset)?);
                continue;
            }
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let abs = absolutize_hls_url(&playlist_url, trimmed);
            let span = 97.0 / resource_count as f64;
            let range = pending_range.take();
            if range.is_none() {
                next_byterange_offset = None;
            }
            downloaded_total += download_url_to_mp4_muxer(
                app,
                &req.task_id,
                client,
                &abs,
                &req.headers,
                range,
                &mut muxer,
                1.0 + done_count as f64 * span,
                span,
                downloaded_total,
                &final_path,
            )
            .await?;
            done_count += 1;
        }
        emit_vod_download_progress(
            app,
            &req.task_id,
            "downloading",
            99.0,
            downloaded_total,
            None,
            Some(&final_path),
            Some("封装 MP4".to_string()),
        );
        let media_bytes = muxer.finish().map_err(|e| {
            let _ = std::fs::remove_file(&final_path);
            e
        })?;
        return Ok(VodDownloadResult {
            path: final_path.to_string_lossy().to_string(),
            bytes: media_bytes,
            kind: "file".to_string(),
        });
    }

    let final_path = unique_path(folder.join(format!("{episode}.mp4")));
    let output_path = final_path.clone();
    let mut output =
        std::fs::File::create(&output_path).map_err(|e| format!("create output file: {e}"))?;

    let mut downloaded_total = 0u64;
    let mut done_count = 0usize;
    let mut downloaded_maps: HashMap<String, bool> = HashMap::new();
    let mut pending_range: Option<(u64, u64)> = None;
    let mut next_byterange_offset: Option<u64> = None;

    for line in playlist_text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("#EXT-X-MAP") {
            if let Some(uri) = extract_attr_uri(line) {
                let abs = absolutize_hls_url(&playlist_url, &uri);
                let mut map_next_offset = None;
                let map_range = extract_hls_attr(line, "BYTERANGE")
                    .map(|value| parse_hls_byterange_value(&value, &mut map_next_offset))
                    .transpose()?;
                let map_key = match map_range {
                    Some((start, end)) => format!("{abs}#{start}-{end}"),
                    None => abs.clone(),
                };
                if !downloaded_maps.contains_key(&map_key) {
                    let span = 98.0 / resource_count as f64;
                    downloaded_total += append_url_to_file(
                        app,
                        &req.task_id,
                        client,
                        &abs,
                        &req.headers,
                        map_range,
                        &mut output,
                        1.0 + done_count as f64 * span,
                        span,
                        downloaded_total,
                        &output_path,
                    )
                    .await?;
                    done_count += 1;
                    downloaded_maps.insert(map_key, true);
                }
            }
            continue;
        }

        if let Some(value) = trimmed.strip_prefix("#EXT-X-BYTERANGE:") {
            pending_range = Some(parse_hls_byterange_value(value, &mut next_byterange_offset)?);
            continue;
        }

        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        let abs = absolutize_hls_url(&playlist_url, trimmed);
        let span = 98.0 / resource_count as f64;
        let range = pending_range.take();
        if range.is_none() {
            next_byterange_offset = None;
        }
        downloaded_total += append_url_to_file(
            app,
            &req.task_id,
            client,
            &abs,
            &req.headers,
            range,
            &mut output,
            1.0 + done_count as f64 * span,
            span,
            downloaded_total,
            &output_path,
        )
        .await?;
        done_count += 1;
    }

    output.flush().map_err(|e| format!("flush output: {e}"))?;
    drop(output);

    Ok(VodDownloadResult {
        path: final_path.to_string_lossy().to_string(),
        bytes: downloaded_total,
        kind: "file".to_string(),
    })
}

#[tauri::command]
async fn vod_download_media(
    app: tauri::AppHandle,
    req: VodDownloadRequest,
) -> Result<VodDownloadResult, String> {
    let client = match download_client(req.proxy_url.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            emit_vod_download_progress(&app, &req.task_id, "error", 0.0, 0, None, None, Some(e.clone()));
            return Err(e);
        }
    };

    let result = if looks_like_hls(&req.url, req.stream_type.as_deref()) {
        download_hls_media(&app, &req, &client).await
    } else {
        download_direct_media(&app, &req, &client).await
    };

    match result {
        Ok(result) => {
            emit_vod_download_progress(
                &app,
                &req.task_id,
                "done",
                100.0,
                result.bytes,
                Some(result.bytes),
                Some(Path::new(&result.path)),
                Some("下载完成".to_string()),
            );
            Ok(result)
        }
        Err(e) => {
            if e == "DOWNLOAD_PAUSED" {
                emit_vod_download_progress(
                    &app,
                    &req.task_id,
                    "paused",
                    0.0,
                    0,
                    None,
                    None,
                    Some("已暂停".to_string()),
                );
                return Err(e);
            }
            emit_vod_download_progress(
                &app,
                &req.task_id,
                "error",
                0.0,
                0,
                None,
                None,
                Some(e.clone()),
            );
            Err(e)
        }
    }
}

/// 读取操作系统级代理设置（Windows/macOS/Linux 桌面），返回标准化的 URL。
/// 移动端 (Android/iOS) 不暴露此命令 —— OS 上的代理 / VPN 已经在网络栈层透明生效，
/// 不需要应用再次显式配置。
///
/// 返回 URL 前会做一次 TCP 探活（800ms 超时）—— 用户设了系统代理但代理本身没启动
/// (典型场景：Clash / V2Ray 关掉后 Windows 注册表里 ProxyEnable=1 仍残留) 时，
/// 上层 mode="auto" 拾取这个死代理会让所有请求 10061。探活失败就报 None，
/// 让上层退化为直连。
#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[tauri::command]
fn read_system_proxy() -> Result<Option<String>, String> {
    use std::net::{TcpStream, ToSocketAddrs};
    use std::time::Duration;
    use sysproxy::Sysproxy;
    let sp = Sysproxy::get_system_proxy().map_err(|e| e.to_string())?;
    if !sp.enable {
        return Ok(None);
    }
    let host = sp.host.trim();
    if host.is_empty() || sp.port == 0 {
        return Ok(None);
    }
    // 探活：本地代理常驻 127.0.0.1，connect 失败立即 RST；800ms 给非本地一点余量
    let addr_str = format!("{}:{}", host, sp.port);
    let mut reachable = false;
    if let Ok(addrs) = addr_str.to_socket_addrs() {
        for addr in addrs {
            if TcpStream::connect_timeout(&addr, Duration::from_millis(800)).is_ok() {
                reachable = true;
                break;
            }
        }
    }
    if !reachable {
        return Ok(None);
    }
    // sysproxy 在 Windows/macOS 都没区分 scheme，统一假定 http://（绝大多数本地代理 — Clash / V2Ray / Shadowsocks Mixed Port — 都是 http）
    Ok(Some(format!("http://{}:{}", host, sp.port)))
}

#[cfg(any(target_os = "android", target_os = "ios"))]
#[tauri::command]
fn read_system_proxy() -> Result<Option<String>, String> {
    Ok(None)
}

// ===========================================================================
// dyproxy:// — 内嵌代理协议（解决跨域 / 防盗链 / 自定义 UA）
// 移植自 MoonTV 的 /api/proxy/m3u8 + /api/proxy/segment + /api/proxy/key
// 前端把 hls 流的 URL 包装成 dyproxy://proxy/m3u8?url=...&ua=...&referer=...
// 协议 handler:
//   - 用 ureq 拉原始 URL，带上自定义 UA/Referer
//   - 加 CORS 头返回
//   - m3u8 内容自动改写：子 URI / 密钥 URI 替换为 dyproxy:// 链接
// ===========================================================================

pub(crate) const DEFAULT_UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36";
const ADS_KEYWORDS: &[&str] = &[
    "sponsor",
    "/ad/",
    "/ads/",
    "advert",
    "advertisement",
    "/adjump",
    "redtraffic",
];
const PROXY_SEGMENT_MAX_BYTES: u64 = 256 * 1024 * 1024; // 256MB —— 给 FLV live 30~60s 缓冲一次
const PROXY_STREAM_TIMEOUT_SECS: u64 = 600; // 10 分钟 —— 单次 FLV/MPEG-TS live 拉取超时

fn percent_encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

/// dyproxy 上游拉取的统一返回。headers 的 key 全部小写化,方便 case-insensitive 取。
#[derive(Clone)]
pub struct FetchResult {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub bytes: Vec<u8>,
}

/// 短 TTL m3u8 缓存 —— 给 mmcdn.com 这类对"同 token 多客户端"敏感的 CDN 用。
/// hls.js 启动阶段(manifest probe + initial load)、React StrictMode 双调用、VideoFeed
/// 预挂载相邻 player 都会让同一 URL 在毫秒级被请求多次,CDN 第一次 200 后绑定 session
/// 到我们的 (token + client identity),后续相同请求会被当成 "另一个客户端 claim 同 token"
/// 返回 `w3: session_duplicated` 403。
///
/// 1.5 秒窗口足够吸收并发重复;LL-HLS blocking refresh 用不同的 `_HLS_msn` / `_HLS_part`
/// query param,key 不同,不会命中缓存。
///
/// **并发 stampede**:多个 hls.js 请求 race 进来时全部 cache miss,各自打源,只有第一个
/// 200 其余 403。所以再加一层 per-URL in-flight lock(`M3U8_LOCKS`),同 URL 串行化:
/// 后到的请求等第一个跑完,直接复用缓存。
const M3U8_CACHE_TTL: Duration = Duration::from_millis(1500);
static M3U8_CACHE: OnceLock<std::sync::Mutex<HashMap<String, (std::time::Instant, FetchResult)>>> =
    OnceLock::new();
static M3U8_LOCKS: OnceLock<std::sync::Mutex<HashMap<String, Arc<std::sync::Mutex<()>>>>> =
    OnceLock::new();

fn m3u8_cache() -> &'static std::sync::Mutex<HashMap<String, (std::time::Instant, FetchResult)>> {
    M3U8_CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn m3u8_cache_get(key: &str) -> Option<FetchResult> {
    let mut guard = m3u8_cache().lock().ok()?;
    let entry = guard.get(key)?;
    if entry.0.elapsed() < M3U8_CACHE_TTL {
        Some(entry.1.clone())
    } else {
        guard.remove(key);
        None
    }
}

fn m3u8_cache_put(key: String, value: FetchResult) {
    if let Ok(mut guard) = m3u8_cache().lock() {
        guard.retain(|_, (t, _)| t.elapsed() < M3U8_CACHE_TTL);
        guard.insert(key, (std::time::Instant::now(), value));
    }
}

/// 获取 per-URL 的串行化锁。同 URL 的并发请求拿同一个 Arc<Mutex>,排队进入,
/// 第一个跑完入缓存,其他在缓存有效期内直接命中。
fn m3u8_lock_for(key: &str) -> Arc<std::sync::Mutex<()>> {
    let outer = M3U8_LOCKS.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut guard = outer.lock().expect("m3u8 lock map poisoned");
    // 顺手 GC:Arc 只剩自己一份且没被持有的可以扔了
    guard.retain(|_, lock| Arc::strong_count(lock) > 1);
    guard
        .entry(key.to_string())
        .or_insert_with(|| Arc::new(std::sync::Mutex::new(())))
        .clone()
}


fn proxy_fetch(
    target: &str,
    ua: Option<&str>,
    referer: Option<&str>,
    auth: Option<&str>,
    proxy: Option<&str>,
    timeout_secs: Option<u64>,
    send_origin: bool,
    range: Option<&str>,
    head: bool,
) -> Result<FetchResult, String> {
    let agent = agent_for(proxy_for_url(target, proxy))?;
    let mut req = if head {
        agent.head(target)
    } else {
        agent.get(target)
    };
    if let Some(secs) = timeout_secs {
        req = req.timeout(Duration::from_secs(secs));
    }
    let effective_ua = waf_session::effective_ua_for_url(target, ua, DEFAULT_UA);
    req = req.set("User-Agent", &effective_ua);
    // 防盗链：调用方未指定 Referer 时回落到 https://movie.douban.com/。
    // 对齐 MoonTV 的 video-proxy / image-proxy 默认行为 —— Douban 关联的 VOD
    // 站普遍只校验 Referer host 是 douban，给一个合法 Douban Referer 即可放行。
    if let Some(r) = referer {
        if !r.is_empty() {
            req = req.set("Referer", r);
        } else {
            req = req.set("Referer", "https://movie.douban.com/");
        }
    } else {
        req = req.set("Referer", "https://movie.douban.com/");
    }
    if let Some(a) = auth.filter(|s| !s.is_empty()) {
        req = req.set("Authorization", a);
    }
    req = req.set("Accept", "*/*");
    req = req.set("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8");
    if let Some(r) = range {
        req = req.set("Range", r).set("Accept-Encoding", "identity");
    }
    // 让上游分片走 HTTP keep-alive / 启用 gzip 协商(ureq 自动处理)
    req = req.set("Connection", "keep-alive");
    // 若会话罐命中了人机验证 Cookie（直播流/切片也可能在 CF 或雷池后），透传携带
    if let Some(cookie) = waf_session::get_cookie_header_for_url(target) {
        req = req.set("Cookie", &cookie);
    }
    // Origin 头:浏览器对跨域 HLS 请求会自动发,部分 CDN(如 chaturbate 的 mmcdn.com)
    // 严格校验它,缺失就 403。从 Referer 推断 Origin —— Referer 是 URL,
    // Origin 是 `scheme://host[:port]`,直接截断 path 即可。
    // 但【图片(海报/封面)不能带 Origin】—— 浏览器加载 <img> 从不发 Origin,
    // 部分 CDN(如 pin.porn 的截图站)反而对带 Origin 的请求一律 403。故 image 端点关闭它。
    if send_origin {
        if let Some(r) = referer {
            if !r.is_empty() {
                if let Ok(u) = Url::parse(r) {
                    let origin = format!(
                        "{}://{}{}",
                        u.scheme(),
                        u.host_str().unwrap_or(""),
                        u.port().map(|p| format!(":{p}")).unwrap_or_default()
                    );
                    req = req.set("Origin", &origin);
                }
            }
        }
    }
    // ureq 默认把 4xx/5xx 当 Err(Error::Status(code, resp))。我们要转发上游响应给前端
    // (例如 403 防盗链 / 404 资源不存在原样上抛，hls.js 能识别真实状态而非误以为是代理 502)。
    let resp = match req.call() {
        Ok(resp) => resp,
        Err(ureq::Error::Status(code, resp)) => {
            if code >= 400 {
                eprintln!(
                    "[proxy_fetch] upstream {code} for {} (ct={:?}, server={:?})",
                    target,
                    resp.header("content-type"),
                    resp.header("server")
                );
            }
            resp
        }
        Err(e) => return Err(format!("{e}")),
    };

    let status = resp.status();
    let mut headers = HashMap::new();
    for name in resp.headers_names() {
        if let Some(value) = resp.header(&name) {
            headers.insert(name.to_lowercase(), value.to_string());
        }
    }
    let mut bytes = Vec::new();
    if !head {
        let mut reader = resp.into_reader().take(PROXY_SEGMENT_MAX_BYTES);
        reader
            .read_to_end(&mut bytes)
            .map_err(|e| format!("body read error: {e}"))?;
    }
    Ok(FetchResult { status, headers, bytes })
}

// 自定义协议必须读完整段才响应。开放区间按播放器给的偏移分块，
// 显式区间、后缀区间和多区间保持原样。不要把每次拖动都改成首段。
fn stream_range(range: &str) -> String {
    const CHUNK: u64 = 1024 * 1024;
    let start = range
        .strip_prefix("bytes=")
        .and_then(|r| r.strip_suffix('-'))
        .and_then(|s| s.parse::<u64>().ok());
    match start {
        Some(n) => format!("bytes={n}-{}", n.saturating_add(CHUNK - 1)),
        None => range.to_owned(),
    }
}

/// dyproxy 的 HTTP/2 拉取(reqwest)，供点播插件和需要连接复用的 CDN 使用。
///
/// 参数 / 行为对齐 `proxy_fetch`,差异:
/// - 用 reqwest 而非 ureq → ALPN 协商出 h2(若上游支持)
/// - 4xx/5xx 不当 Err,直接返回原响应让前端拿到真实状态
/// - 携带 Chrome client hints(`sec-ch-ua-*` / `sec-fetch-*`)对齐浏览器请求形状
async fn proxy_fetch_h2(
    target: &str,
    ua: Option<&str>,
    referer: Option<&str>,
    auth: Option<&str>,
    proxy: Option<&str>,
    timeout_secs: Option<u64>,
    send_origin: bool,
    range: Option<&str>,
    head: bool,
) -> Result<FetchResult, String> {
    let client = h2_client_for(proxy_for_url(target, proxy))?;
    let mut req = if head {
        client.head(target)
    } else {
        client.get(target)
    };
    if let Some(secs) = timeout_secs {
        req = req.timeout(Duration::from_secs(secs));
    }
    let effective_ua = waf_session::effective_ua_for_url(target, ua, DEFAULT_UA);
    req = req.header("User-Agent", &effective_ua);
    let referer_val = referer.filter(|s| !s.is_empty()).unwrap_or("https://movie.douban.com/");
    req = req.header("Referer", referer_val);
    if let Some(a) = auth.filter(|s| !s.is_empty()) {
        req = req.header("Authorization", a);
    }
    // Origin 头:跨域 HLS/媒体请求浏览器会自动带,部分 CDN(chaturbate mmcdn 等)严格校验。
    // 但图片(<img>)浏览器【从不】发 Origin —— 有些 CDN(如 pin.porn 封面)反而拒带 Origin 的请求(403)。
    // 故 image 路径 send_origin=false,不注入。
    if send_origin {
        if let Ok(u) = Url::parse(referer_val) {
            let origin = format!(
                "{}://{}{}",
                u.scheme(),
                u.host_str().unwrap_or(""),
                u.port().map(|p| format!(":{p}")).unwrap_or_default()
            );
            req = req.header("Origin", &origin);
        }
    }
    req = req.header("Accept", "*/*");
    req = req.header("Accept-Language", "zh-CN,zh;q=0.9,en-US;q=0.8,en;q=0.7");
    if let Some(range) = range {
        req = req.header("Range", range).header("Accept-Encoding", "identity");
    } else {
        req = req.header("Accept-Encoding", "gzip, deflate, br, zstd");
    }
    // Chrome client hints —— 与实际发送的 User-Agent 版本对齐
    if let Some((ch_ua, ch_mobile, ch_platform)) = chrome_client_hints_for_ua(&effective_ua) {
        req = req
            .header("sec-ch-ua", ch_ua)
            .header("sec-ch-ua-mobile", ch_mobile)
            .header("sec-ch-ua-platform", ch_platform);
    }
    req = req.header("sec-fetch-dest", "empty");
    req = req.header("sec-fetch-mode", "cors");
    req = req.header("sec-fetch-site", "cross-site");
    req = req.header("priority", "u=1, i");
    if let Some(cookie) = waf_session::get_cookie_header_for_url(target) {
        req = req.header("Cookie", &cookie);
    }
    let resp = req.send().await.map_err(|e| format!("{e}"))?;
    let status = resp.status().as_u16();
    let version = resp.version();
    if status >= 400 {
        eprintln!(
            "[proxy_fetch_h2] upstream {status} ({version:?}) for {} (ct={:?}, server={:?})",
            target,
            resp.headers().get("content-type").and_then(|v| v.to_str().ok()),
            resp.headers().get("server").and_then(|v| v.to_str().ok())
        );
    } else {
        eprintln!("[proxy_fetch_h2] upstream {status} ({version:?}) for {target}");
    }
    let mut headers = HashMap::new();
    for (k, v) in resp.headers().iter() {
        if let Ok(vs) = v.to_str() {
            headers.insert(k.as_str().to_lowercase(), vs.to_string());
        }
    }
    let bytes = if head {
        Vec::new()
    } else {
        resp.bytes()
            .await
            .map_err(|e| format!("body read error: {e}"))?
            .to_vec()
    };
    Ok(FetchResult { status, headers, bytes })
}

/// 同 src/lib/proxy.ts 的 PROXY_ORIGIN：Windows/Android 走 http://<scheme>.localhost。
fn proxy_origin() -> &'static str {
    if cfg!(any(target_os = "windows", target_os = "android")) {
        "http://dyproxy.localhost"
    } else {
        "dyproxy://localhost"
    }
}

fn build_proxy_url(
    sub_path: &str,
    abs_url: &str,
    ua: Option<&str>,
    referer: Option<&str>,
    filter_ads: bool,
    proxy: Option<&str>,
    bypass_proxy: bool,
    http2: bool,
    cenc_key_hex: Option<&str>,
) -> String {
    let mut s = format!(
        "{}/proxy/{}?url={}",
        proxy_origin(),
        sub_path,
        percent_encode_uri_component(abs_url)
    );
    if let Some(u) = ua {
        if !u.is_empty() {
            s.push_str(&format!("&ua={}", percent_encode_uri_component(u)));
        }
    }
    if let Some(r) = referer {
        if !r.is_empty() {
            s.push_str(&format!("&referer={}", percent_encode_uri_component(r)));
        }
    }
    if !filter_ads {
        s.push_str("&filter_ads=0");
    }
    if http2 {
        s.push_str("&http2=1");
    }
    if bypass_proxy {
        s.push_str("&bypass_proxy=1");
    } else if let Some(p) = proxy {
        if !p.is_empty() {
            s.push_str(&format!("&proxy={}", percent_encode_uri_component(p)));
        }
    }
    if let Some(k) = cenc_key_hex {
        s.push_str(&format!("&cenc_key={}", k));
    }
    s
}

/// iOS CENC 解密:从 m3u8 文本提取 #EXT-X-KEY URI,拉取 key bytes,返回 hex 编码。
/// 失败时返回 None(segment 将不解密,可能花屏但不会崩)。
fn extract_and_fetch_cenc_key(
    m3u8_text: &str,
    base_url: &str,
    ua: Option<&str>,
    referer: Option<&str>,
    proxy: Option<&str>,
) -> Option<String> {
    // 找 #EXT-X-KEY:...URI="..."
    let key_line = m3u8_text.lines().find(|l| l.trim().starts_with("#EXT-X-KEY:"))?;
    let uri_start = key_line.find("URI=\"")?;
    let after = &key_line[uri_start + 5..];
    let uri_end = after.find('"')?;
    let key_uri_raw = &after[..uri_end];

    // 解析为绝对 URL
    let key_url = if key_uri_raw.starts_with("http://") || key_uri_raw.starts_with("https://") {
        key_uri_raw.to_string()
    } else if let Ok(base) = url::Url::parse(base_url) {
        base.join(key_uri_raw).map(|u| u.to_string()).unwrap_or_else(|_| key_uri_raw.to_string())
    } else {
        key_uri_raw.to_string()
    };

    eprintln!("[cenc_decrypt] fetching key from: {}", key_url.split('?').next().unwrap_or(&key_url));

    // 拉 key bytes(同步,在 spawn_blocking 内)
    let key_bytes = match proxy_fetch(&key_url, ua, referer, None, proxy, None, true, None, false) {
        Ok(r) if r.status == 200 && r.bytes.len() >= 16 => r.bytes,
        Ok(r) => {
            eprintln!("[cenc_decrypt] key fetch failed: status={} len={}", r.status, r.bytes.len());
            return None;
        }
        Err(e) => {
            eprintln!("[cenc_decrypt] key fetch error: {e}");
            return None;
        }
    };

    let hex: String = key_bytes[..16].iter().map(|b| format!("{:02x}", b)).collect();
    eprintln!("[cenc_decrypt] got key: {hex}");
    Some(hex)
}

/// iOS CENC segment 解密:解析 fMP4 box 结构,用 sample_aes_proxy 的 CENC AES-CTR 逻辑解密。
/// 失败时返回原始 bytes(花屏好过崩溃)。
fn decrypt_cenc_segment(raw: &[u8], key_hex: &str) -> Vec<u8> {
    use crate::sample_aes_proxy::StreamDecryptor;

    if key_hex.len() != 32 {
        eprintln!("[cenc_decrypt] invalid key_hex len={}", key_hex.len());
        return raw.to_vec();
    }
    let mut key = [0u8; 16];
    for i in 0..16 {
        key[i] = match u8::from_str_radix(&key_hex[i * 2..i * 2 + 2], 16) {
            Ok(b) => b,
            Err(_) => {
                eprintln!("[cenc_decrypt] invalid key_hex");
                return raw.to_vec();
            }
        };
    }

    // 用 StreamDecryptor 处理整个 segment(它内部会解析 ftyp/moov/moof/mdat)
    let mut decryptor = StreamDecryptor::new(key, [0u8; 16]);
    match decryptor.feed(bytes::Bytes::from(raw.to_vec())) {
        Ok(chunks) => {
            let total: usize = chunks.iter().map(|c| c.len()).sum();
            let mut out = Vec::with_capacity(total);
            for c in chunks {
                out.extend_from_slice(&c);
            }
            eprintln!("[cenc_decrypt] segment decrypted: {} → {} bytes", raw.len(), out.len());
            out
        }
        Err(e) => {
            eprintln!("[cenc_decrypt] segment decrypt failed: {e}");
            raw.to_vec()
        }
    }
}

/// 将 m3u8 中所有 URI（KEY / 子 m3u8 / 分片）改写为代理 URL。
///
/// Stripchat 特化:base_url host 落在 doppiocdn.{com,net,org} 时,根据 playlist 内容判断:
///   - master(含 `#EXT-X-MOUFLON:PSCH:v2:` 行)→ 给所有 variant URL 追加
///     `?psch=v2&pkey=…`,否则 CDN 会 302 跳广告 VOD (`cpa/v2/stream.m3u8`)
///   - variant(含 `#EXT-X-MOUFLON:URI:` 行)→ 解扰下一行 `media.mp4` 占位符
///     为真分片 URL,需要 jar 里有匹配 pdkey
fn rewrite_m3u8(
    content: &str,
    base_url: &str,
    ua: Option<&str>,
    referer: Option<&str>,
    filter_ads: bool,
    proxy: Option<&str>,
    bypass_proxy: bool,
    http2: bool,
    cenc_key_hex: Option<&str>,
) -> String {
    let base = match Url::parse(base_url) {
        Ok(u) => u,
        Err(_) => return content.to_string(),
    };

    let abs = |maybe_relative: &str| -> String {
        if maybe_relative.starts_with("http://") || maybe_relative.starts_with("https://") {
            maybe_relative.to_string()
        } else if maybe_relative.starts_with("//") {
            format!("{}:{}", base.scheme(), maybe_relative)
        } else {
            base.join(maybe_relative)
                .map(|u| u.to_string())
                .unwrap_or_else(|_| maybe_relative.to_string())
        }
    };

    // —— Stripchat / Mouflon 上下文检测 ——
    let base_host = base.host_str().unwrap_or("").to_lowercase();
    let is_doppio_host = mouflon::is_doppiocdn_host(&base_host);
    let is_doppio_master =
        is_doppio_host && content.contains("#EXT-X-MOUFLON:PSCH:v2:");
    let is_doppio_variant =
        is_doppio_host && content.contains("#EXT-X-MOUFLON:URI:");

    // —— AmateurTV / a0s.net 上下文备注(已无需特殊处理) ——
    // 历史:服务端返的 master.m3u8 标 `#EXT-X-PLAYLIST-TYPE:VOD` + `#EXT-X-ENDLIST`,
    // 曾经强制改 MEDIA-SEQUENCE 为 unix 秒 + fragment URL 加 `&_t=` 试图无限刷同一 URL。
    // 实际根因不在 m3u8 形态,而在拉流 UA:desktop Chrome UA → 服务端返加密 decoy(花屏 + 伪 VOD);
    // `User-Agent: iPad` → 返标准明文 HLS(参考 dobbelina/plugin.video.cumination/sites/amateurtv.py)。
    // adapter 改 UA 后 m3u8 是正常 LIVE 形态,不需任何 hack。

    // master 模式:从 6 个候选 pkey 里挑一个有 pdkey 的;没有就用第一个让 variant 至少 200 OK
    let variant_pkey_to_inject: Option<String> = if is_doppio_master {
        let pkeys = mouflon::extract_master_pkeys(content);
        let pkey_refs: Vec<&str> = pkeys.iter().map(|s| s.as_str()).collect();
        let picked = mouflon::pick_known_pkey(&pkey_refs);
        if picked.is_none() && !pkeys.is_empty() {
            eprintln!(
                "[mouflon] master {} has {} candidate pkeys, none match jar — \
                 variant will load but segments will return blank (pdkey needed). \
                 Pkeys offered: {:?}",
                base_url, pkeys.len(), pkeys
            );
        }
        picked.or_else(|| pkeys.into_iter().next())
    } else {
        None
    };

    // variant 模式:从当前 URL 查询里拿 pkey → jar 里查 pdkey
    let variant_pdkey: Option<String> = if is_doppio_variant {
        let pkey_q = base
            .query_pairs()
            .find(|(k, _)| k == "pkey")
            .map(|(_, v)| v.into_owned());
        let pdk = pkey_q.as_deref().and_then(mouflon::get_pdkey);
        if pdk.is_none() {
            eprintln!(
                "[mouflon] variant {} has Mouflon-scrambled segments but pdkey for \
                 pkey={:?} is not in jar — segments will play as `media.mp4` blanks",
                base_url, pkey_q
            );
        }
        pdk
    } else {
        None
    };

    let mut out: Vec<String> = Vec::new();
    let mut prev_stream_inf = false;
    // variant 模式下,记录上一行 #EXT-X-MOUFLON:URI 解扰后的 URL,
    // 下一个非 `#` 行(player 占位符 `…/media.mp4`)整行替换为此 URL
    let mut next_decoded_url: Option<String> = None;

    for line in content.lines() {
        let trimmed = line.trim();

        // 跳过 discontinuity（轻量去广告）
        if filter_ads && trimmed.starts_with("#EXT-X-DISCONTINUITY") {
            continue;
        }

        // Stripchat: 当前行是 #EXT-X-MOUFLON:URI:<full_url> —— 解扰段名,
        // 保留原行(hls.js 忽略未知 tag),把解扰后的 URL stash 给下一行用
        if is_doppio_variant && trimmed.starts_with("#EXT-X-MOUFLON:URI:") {
            if let Some(pdkey) = variant_pdkey.as_deref() {
                if let Some(decoded) = decrypt_mouflon_uri_line(trimmed, pdkey) {
                    next_decoded_url = Some(decoded);
                }
            }
            out.push(line.to_string());
            continue;
        }

        // 任何 # 行内含 URI="..." 都需要重写（KEY/MAP/MEDIA/I-FRAME-STREAM-INF/SESSION-DATA…）
        // 否则 hls.js 拿到相对 URI 会相对 dyproxy 自身解析 → /proxy/<relative> 找不到 url param 报 400
        if trimmed.starts_with('#') {
            prev_stream_inf = trimmed.starts_with("#EXT-X-STREAM-INF:");
            // iOS CENC 解密模式:跳过 #EXT-X-KEY 行(segment 由 proxy 端解密后返回明文)
            if cenc_key_hex.is_some() && trimmed.starts_with("#EXT-X-KEY:") {
                continue;
            }
            if let Some(start) = trimmed.find("URI=\"") {
                let after = &trimmed[start + 5..];
                if let Some(end) = after.find('"') {
                    let inner_uri = &after[..end];
                    let abs_uri = abs(inner_uri);
                    let lower = abs_uri.to_lowercase();
                    // 选择 sub_path:
                    //   KEY → /proxy/key (密钥二进制)
                    //   子 m3u8 (含 .m3u8) → /proxy/m3u8 (走文本重写)
                    //   其它 (MAP init segment / 其它二进制) → /proxy/segment
                    let sub_path = if trimmed.starts_with("#EXT-X-KEY:") {
                        "key"
                    } else if lower.contains(".m3u8") {
                        "m3u8"
                    } else {
                        "segment"
                    };
                    let proxy_url = build_proxy_url(
                        sub_path,
                        &abs_uri,
                        ua,
                        referer,
                        filter_ads,
                        proxy,
                        bypass_proxy,
                        http2,
                        if sub_path == "segment" { cenc_key_hex } else { None },
                    );
                    let before = &trimmed[..start + 5];
                    let tail = &after[end..];
                    out.push(format!("{}{}{}", before, proxy_url, tail));
                    continue;
                }
            }
            out.push(line.to_string());
            continue;
        }

        if trimmed.is_empty() {
            out.push(String::new());
            continue;
        }

        // 广告分片过滤：上一行 EXTINF + 当前 URL 含广告关键字
        if filter_ads {
            if let Some(last) = out.last() {
                if last.starts_with("#EXTINF:") {
                    let lower = trimmed.to_lowercase();
                    if ADS_KEYWORDS.iter().any(|k| lower.contains(k)) {
                        out.pop();
                        continue;
                    }
                }
            }
        }

        // Stripchat variant: 用解扰后的 URL 替换 media.mp4 占位符整行(忽略 trimmed 本身)
        let resolved = if let Some(decoded) = next_decoded_url.take() {
            decoded
        } else {
            abs(trimmed)
        };

        let mut abs_url = resolved;
        let is_m3u8 = abs_url.contains(".m3u8") || prev_stream_inf;

        // Stripchat master: 给 variant 子 m3u8 URL 追加 ?psch=v2&pkey=…
        if is_m3u8 {
            if let Some(pk) = variant_pkey_to_inject.as_deref() {
                abs_url = inject_psch_pkey(&abs_url, pk);
            }
        }

        let proxy_path = if is_m3u8 { "m3u8" } else { "segment" };
        out.push(build_proxy_url(
            proxy_path,
            &abs_url,
            ua,
            referer,
            filter_ads,
            proxy,
            bypass_proxy,
            http2,
            if !is_m3u8 { cenc_key_hex } else { None },
        ));
        prev_stream_inf = false;
    }

    out.join("\n")
}

/// 解扰 Mouflon variant 的 `#EXT-X-MOUFLON:URI:<full_url>` 行 → 返回还原后的完整 URL。
///
/// URI 形如(实测 2026-05):
///   `https://media-hls.doppiocdn.com/b-hls-28/172963574/172963574_160p_h264_577_QF99d5pagEk48z/V3FeOgZ_1779551861.mp4`
///                                                                        ^^^^^^^^^^^^^^^^^^^^^^^ 加扰段(可能含 `/`)
///
/// 加密段是 URI 倒数第 2 个 `_` 与倒数第 1 个 `_` 之间的内容(注意:标准 base64 字母表
/// 含 `/`,加密段经常带 `/`,所以**不能**用 `rfind('/')` 切 filename —— 那会把加密段切坏,
/// 一半 segment 静默解扰失败、hls.js 表现为间歇性 buffering)。
///
/// 算法对齐 StreaMonitor `m3u_decoder` 的 v2 分支:
///   `uri.split('_')[-2]` → reversed → b64 → XOR sha256(pdkey) → 替换回原位
fn decrypt_mouflon_uri_line(line: &str, pdkey: &str) -> Option<String> {
    let uri = line.strip_prefix("#EXT-X-MOUFLON:URI:")?.trim();
    let last_underscore = uri.rfind('_')?;
    let before_last = &uri[..last_underscore];
    let second_last_underscore = before_last.rfind('_')?;
    let encrypted = &uri[second_last_underscore + 1..last_underscore];
    if encrypted.is_empty() {
        return None;
    }
    let decrypted = mouflon::decrypt_segment(encrypted, pdkey)?;

    let mut out = String::with_capacity(uri.len() + decrypted.len());
    out.push_str(&uri[..=second_last_underscore]);
    out.push_str(&decrypted);
    out.push_str(&uri[last_underscore..]);
    Some(out)
}

/// 给 stripchat variant 子 m3u8 URL 追加 `?psch=v2&pkey=…` 查询。已经带 query 的情况
/// 用 `&` 连,已经带相同 pkey 的不重复(后端会用最后一个,但避免污染日志)。
fn inject_psch_pkey(url: &str, pkey: &str) -> String {
    // 简单字符串拼接 —— variant URL 在 master 里几乎都是无 query 的裸 URL
    if url.contains("psch=") || url.contains("pkey=") {
        return url.to_string();
    }
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{}{}psch=v2&pkey={}", url, sep, pkey)
}

/// 全局串行锁：多站点并发触发人机验证时依次弹窗，避免同一窗口 label 冲突或直接失败。
fn challenge_window_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

#[cfg(not(desktop))]
fn looks_like_challenge_title(title: &str) -> bool {
    let t = title.trim().to_lowercase();
    if t.is_empty() {
        return false;
    }
    const KEYWORDS: &[&str] = &[
        "just a moment",
        "attention required",
        "checking your browser",
        "verify you are human",
        "human verification",
        "security check",
        "security verification",
        "unusual activity",
        "bot protection",
        "robot check",
        "ddos-guard",
        "wedos",
        "altcha",
        "safeline",
        "雷池",
        "人机验证",
        "安全验证",
        "访问验证",
        "安全检查",
        "浏览器安全检查",
        "异常活动",
        "请完成验证",
        "请进行验证",
        "请稍候",
        "防火墙",
    ];
    KEYWORDS.iter().any(|kw| t.contains(kw))
}

fn looks_like_challenge_url(u: &Url) -> bool {
    let h = u.host_str().unwrap_or("").to_ascii_lowercase();
    let p = u.path().to_ascii_lowercase();
    let q = u.query().unwrap_or("").to_ascii_lowercase();
    h.contains("wedos.")
        || p.contains("/.safeline/")
        || p.contains("/cdn-cgi/challenge-platform/")
        || p.contains("/btwaf")
        || q.contains("wedos")
}

fn extract_cookie_expires_unix(c: &tauri::webview::Cookie<'_>) -> Option<i64> {
    if let Some(max_age) = c.max_age() {
        return Some(waf_session::now_unix_secs() + max_age.whole_seconds());
    }
    c.expires_datetime().map(|dt| dt.unix_timestamp())
}

fn collect_matching_webview_cookies(
    cookies: Vec<tauri::webview::Cookie<'static>>,
    target_hosts: &[String],
    fallback_host: &str,
) -> Vec<waf_session::StoredCookieInput> {
    let mut out = Vec::new();
    for c in cookies {
        let raw_domain = c.domain().unwrap_or("").trim();
        let effective_domain = if raw_domain.is_empty() {
            fallback_host
        } else {
            raw_domain
        };
        if effective_domain.is_empty() {
            continue;
        }
        if raw_domain.is_empty()
            || waf_session::cookie_domain_relates_to_hosts(effective_domain, target_hosts)
        {
            out.push(waf_session::StoredCookieInput {
                name: c.name().to_string(),
                value: c.value().to_string(),
                raw_domain: effective_domain.to_string(),
                path: c.path().unwrap_or("/").to_string(),
                expires_at: extract_cookie_expires_unix(&c),
            });
        }
    }
    out
}

#[cfg(desktop)]
async fn harvest_window_cookies(
    win: &tauri::WebviewWindow,
    parsed_url: &Url,
    initial_host: &str,
) -> (Vec<String>, Vec<waf_session::StoredCookieInput>) {
    let mut target_hosts = vec![initial_host.to_string()];
    let current_url = win.url().ok().unwrap_or_else(|| parsed_url.clone());
    if let Some(cur_host) = current_url.host_str().map(|h| h.to_ascii_lowercase()) {
        if !cur_host.is_empty() && !target_hosts.contains(&cur_host) {
            target_hosts.push(cur_host);
        }
    }

    let win_for_all = win.clone();
    let all_res = tauri::async_runtime::spawn_blocking(move || win_for_all.cookies()).await;
    let mut harvested = match all_res {
        Ok(Ok(cookies)) => {
            // global cookies() 包含全部站点的 cookie，只接纳显式带有匹配 domain 的条目
            let mut filtered = Vec::new();
            for c in cookies {
                let raw_domain = c.domain().unwrap_or("").trim();
                if raw_domain.is_empty() {
                    continue;
                }
                if waf_session::cookie_domain_relates_to_hosts(raw_domain, &target_hosts) {
                    filtered.push(waf_session::StoredCookieInput {
                        name: c.name().to_string(),
                        value: c.value().to_string(),
                        raw_domain: raw_domain.to_string(),
                        path: c.path().unwrap_or("/").to_string(),
                        expires_at: extract_cookie_expires_unix(&c),
                    });
                }
            }
            filtered
        }
        _ => Vec::new(),
    };

    // 兜底：若全局 cookies() 未命中（例如部分平台 host-only cookie 无 domain 字段），用 cookies_for_url 补齐
    if harvested.is_empty() {
        let win_for_url = win.clone();
        let url_clone = current_url.clone();
        let fallback_host = current_url
            .host_str()
            .unwrap_or(initial_host)
            .to_ascii_lowercase();
        if let Ok(Ok(url_cookies)) =
            tauri::async_runtime::spawn_blocking(move || win_for_url.cookies_for_url(url_clone))
                .await
        {
            harvested =
                collect_matching_webview_cookies(url_cookies, &target_hosts, &fallback_host);
        }
    }

    (target_hosts, harvested)
}

#[cfg(desktop)]
fn bare_host_key(host: &str) -> String {
    let norm = host.trim().trim_start_matches('.').to_ascii_lowercase();
    norm.strip_prefix("www.").unwrap_or(&norm).to_string()
}

#[cfg(desktop)]
fn waf_window_label_for_host(host: &str) -> String {
    let bare = bare_host_key(host);
    let mut hash: u32 = 2166136261;
    for b in bare.as_bytes() {
        hash ^= *b as u32;
        hash = hash.wrapping_mul(16777619);
    }
    let sanitized: String = bare
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(24)
        .collect();
    format!("waf-wv-{sanitized}-{hash:08x}")
}

#[cfg(desktop)]
fn hidden_waf_windows() -> &'static std::sync::Mutex<Vec<String>> {
    static LABELS: OnceLock<std::sync::Mutex<Vec<String>>> = OnceLock::new();
    LABELS.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

#[cfg(desktop)]
fn register_hidden_waf_window(app: &tauri::AppHandle, label: &str) {
    const MAX_HIDDEN_WAF_WINDOWS: usize = 4;
    let mut to_evict: Vec<String> = Vec::new();
    if let Ok(mut list) = hidden_waf_windows().lock() {
        list.retain(|x| x != label);
        list.push(label.to_string());
        while list.len() > MAX_HIDDEN_WAF_WINDOWS {
            to_evict.push(list.remove(0));
        }
    }
    for old_label in to_evict {
        if let Some(w) = app.get_webview_window(&old_label) {
            eprintln!("[waf-webview] evicting oldest hidden webview {old_label}");
            let _ = w.destroy();
        }
    }
}

#[cfg(desktop)]
fn destroy_waf_webview_for_url_or_host(app: &tauri::AppHandle, url_or_host: &str) {
    let host = Url::parse(url_or_host)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .unwrap_or_else(|| url_or_host.trim().to_ascii_lowercase());
    if host.is_empty() {
        return;
    }
    let label = waf_window_label_for_host(&host);
    if let Ok(mut list) = hidden_waf_windows().lock() {
        list.retain(|x| x != &label);
    }
    if let Some(w) = app.get_webview_window(&label) {
        let _ = w.destroy();
    }
}

#[cfg(not(desktop))]
fn destroy_waf_webview_for_url_or_host(_app: &tauri::AppHandle, _url_or_host: &str) {}

#[cfg(desktop)]
fn destroy_all_waf_webviews(app: &tauri::AppHandle) {
    let labels: Vec<String> = hidden_waf_windows()
        .lock()
        .map(|mut list| std::mem::take(&mut *list))
        .unwrap_or_default();
    for label in labels {
        if let Some(w) = app.get_webview_window(&label) {
            let _ = w.destroy();
        }
    }
    if let Some(w) = app.get_webview_window("cf-challenge") {
        let _ = w.destroy();
    }
}

#[cfg(desktop)]
fn parse_eval_json<T: serde::de::DeserializeOwned>(raw: &str) -> Option<T> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "null" || trimmed == "undefined" {
        return None;
    }
    if let Ok(direct) = serde_json::from_str::<T>(trimmed) {
        return Some(direct);
    }
    if let Ok(inner_str) = serde_json::from_str::<String>(trimmed) {
        let inner = inner_str.trim();
        if inner.is_empty() || inner == "null" || inner == "undefined" {
            return None;
        }
        return serde_json::from_str::<T>(inner).ok();
    }
    None
}

#[cfg(desktop)]
async fn eval_json_on_webview<T: serde::de::DeserializeOwned>(
    win: &tauri::WebviewWindow,
    js: &str,
    timeout_ms: u64,
) -> Option<T> {
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    let tx_cell = std::sync::Mutex::new(Some(tx));
    if win
        .eval_with_callback(js, move |res| {
            if let Ok(mut guard) = tx_cell.lock() {
                if let Some(sender) = guard.take() {
                    let _ = sender.send(res);
                }
            }
        })
        .is_err()
    {
        return None;
    }
    match tokio::time::timeout(Duration::from_millis(timeout_ms), rx).await {
        Ok(Ok(raw)) => parse_eval_json::<T>(&raw),
        _ => None,
    }
}

#[cfg(desktop)]
#[derive(Debug, Default, Deserialize)]
struct DomChallengeState {
    #[serde(default)]
    ready: bool,
    #[serde(default)]
    challenged: bool,
    #[serde(default)]
    body_len: usize,
    #[serde(default)]
    url: String,
    #[serde(default)]
    ua: String,
}

/// 读取验证窗口内实时渲染的 DOM 状态（覆盖全球/国内全量主流 WAF 组件 + 与厂商无关的结构/行为通用检测）。
#[cfg(desktop)]
async fn eval_dom_challenge_state(win: &tauri::WebviewWindow) -> Option<DomChallengeState> {
    const PROBE_JS: &str = r#"(() => {
      try {
        const rs = document.readyState;
        const ready = rs === "complete" || rs === "interactive";
        const title = String(document.title || "").trim();
        const bodyText = document.body ? String(document.body.innerText || "") : "";
        const sample = bodyText.slice(0, 4000);
        const htmlHead = document.documentElement ? String(document.documentElement.innerHTML || "").slice(0, 15000) : "";

        const hasMediaOrArticle = Boolean(
          document.querySelector("article, video, audio, .g1-collection-item, .vod-list, .module-items, .art_li, .swiper-slide")
        );
        const linkCount = document.querySelectorAll("a[href]").length;
        const imgCount = document.querySelectorAll("img[src]").length;
        const hasRichSiteStructure = hasMediaOrArticle || linkCount >= 12 || imgCount >= 6;

        // 1. 专属于全屏拦截页的组件（正常业务正文不会出现）
        const hasDedicatedWafGate = Boolean(
          document.querySelector(
            "altcha-widget, [data-altcha], awswaf-captcha, #px-captcha, .frc-captcha, #challenge-running, #challenge-stage, #challenge-form, #cf-please-wait, #sl-challenge, [id*='safeline-challenge'], iframe[src*='captcha-delivery.com'], iframe[src*='_Incapsula_Resource']"
          )
        );
        // 2. 通用验证码组件（页脚/评论区也可能嵌，仅当页面无丰富站点内容结构时才判定为整页拦截）
        const hasGenericCaptchaGate =
          !hasRichSiteStructure &&
          Boolean(
            document.querySelector(
              ".cf-turnstile, .g-recaptcha, .h-captcha, .geetest_holder, .geetest_radar_btn, #tcaptcha_transform_dy, .yidun_panel, .dx_captcha, iframe[src*='challenges.cloudflare.com'], iframe[src*='hcaptcha.com'], iframe[src*='recaptcha/api2/anchor'], iframe[src*='safeline'], iframe[src*='tcaptcha.qq.com']"
            )
          );

        // 3. 与厂商无关的多语言通用验证页文本/结构判定（无丰富正文结构时生效）
        const verifyLangRe = /wedos\.protection|wedos\s+global\s+protection|检测到.*异常(?:活动|流量|访问)|请完成.*(?:安全|人机)?验证|unusual (?:activity|traffic) from your|complete the (?:security|human|captcha) verification|just a moment|checking your browser|verifying your browser|attention required!\s*\|\s*cloudflare|ddos-guard|防火墙正在检查|访问验证|人机验证|安全验证|ロボットではありません|セキュリティ確認/i;
        const textChallenged =
          !hasRichSiteStructure &&
          (verifyLangRe.test(title + "\n" + sample) ||
            /^(?:人机验证|安全验证|访问验证|安全检查|浏览器安全检查|请完成安全验证|请进行人机验证|Security Check|Security Verification|Human Verification|Verify you are human|Robot Check|SafeLine|雷池|Attention Required.*)$/i.test(
              title
            ) ||
            /\/\.safeline\/challenge|challenge-platform\/h\/[bg]\/orchestrate|\/_Incapsula_Resource/i.test(htmlHead));

        const childScore = document.body ? document.body.children.length * 20 : 0;
        return JSON.stringify({
          ready,
          challenged: hasDedicatedWafGate || hasGenericCaptchaGate || textChallenged,
          body_len: Math.max(bodyText.trim().length, childScore),
          url: String(location.href || ""),
          ua: String(navigator.userAgent || ""),
        });
      } catch (e) {
        return JSON.stringify({ ready: false, challenged: true, body_len: 0, url: "", ua: "" });
      }
    })()"#;
    eval_json_on_webview::<DomChallengeState>(win, PROBE_JS, 1200).await
}

/// 记录验证窗或后台隐藏 WebView 在 `on_navigation` 时拦截到的直链媒体 / 302 外部跳转地址（避免直接打开 .mp4 产生后台声音或跨墙超时）。
#[cfg(desktop)]
fn intercepted_redirects() -> &'static std::sync::Mutex<HashMap<String, String>> {
    static MAP: OnceLock<std::sync::Mutex<HashMap<String, String>>> = OnceLock::new();
    MAP.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

#[cfg(desktop)]
fn redirect_capture_active_set() -> &'static std::sync::Mutex<HashMap<String, String>> {
    static SET: OnceLock<std::sync::Mutex<HashMap<String, String>>> = OnceLock::new();
    SET.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

#[cfg(desktop)]
fn is_direct_media_redirect_url(u: &Url) -> bool {
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    let path = u.path().to_ascii_lowercase();
    host == "video.twimg.com"
        || path.ends_with(".mp4")
        || path.ends_with(".m3u8")
        || path.ends_with(".flv")
        || path.ends_with(".webm")
        || path.ends_with(".mkv")
        || path.ends_with(".m4v")
}

#[cfg(desktop)]
fn build_webview_navigation_guard(win_label: String) -> impl Fn(&Url) -> bool + Send + 'static {
    move |nav_url: &Url| {
        if !matches!(nav_url.scheme(), "http" | "https") {
            return true;
        }
        // 1. 任何时候若过盾后直接 302 跳向视频媒体文件（如 twivideo /api/video.php -> video.twimg.com/*.mp4），
        //    立即截获该直链并取消 WebView 导航（防止后台自动播放出声或直连被墙媒体域卡死）
        if is_direct_media_redirect_url(nav_url) {
            eprintln!(
                "[waf-webview] intercepted direct media redirect on {win_label}: {}",
                nav_url
            );
            if let Ok(mut map) = intercepted_redirects().lock() {
                map.insert(win_label.clone(), nav_url.to_string());
            }
            return false;
        }

        // 2. 若当前窗口正处于 `no_redirect: true` 跳转捕获模式，且跳向了非初始请求、非挑战路径的目标地址，截获并取消
        if let Ok(active) = redirect_capture_active_set().lock() {
            if let Some(source_url) = active.get(&win_label) {
                let nav_str = nav_url.as_str();
                let is_cf_internal = nav_str.contains("__cf_chl_")
                    || nav_str.contains("/cdn-cgi/")
                    || looks_like_challenge_url(nav_url);
                if nav_str != source_url && !is_cf_internal {
                    eprintln!(
                        "[waf-webview] captured no_redirect target on {win_label}: {nav_str}"
                    );
                    if let Ok(mut map) = intercepted_redirects().lock() {
                        map.insert(win_label.clone(), nav_str.to_string());
                    }
                    return false;
                }
            }
        }
        true
    }
}

#[cfg(desktop)]
fn peek_intercepted_redirect(win_label: &str) -> Option<String> {
    intercepted_redirects()
        .lock()
        .ok()
        .and_then(|m| m.get(win_label).cloned())
}

#[cfg(desktop)]
fn take_intercepted_redirect(win_label: &str) -> Option<String> {
    intercepted_redirects()
        .lock()
        .ok()
        .and_then(|mut m| m.remove(win_label))
}

#[cfg(desktop)]
fn is_forbidden_browser_fetch_header(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "user-agent"
            | "cookie"
            | "cookie2"
            | "host"
            | "connection"
            | "keep-alive"
            | "content-length"
            | "accept-encoding"
            | "origin"
            | "referer"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "dnt"
    ) || lower.starts_with("sec-")
        || lower.starts_with("proxy-")
}

#[cfg(desktop)]
async fn ensure_hidden_waf_webview(
    app: &tauri::AppHandle,
    req_url: &Url,
    host: &str,
    caller_ua: Option<&str>,
) -> Result<Option<tauri::WebviewWindow>, String> {
    let label = waf_window_label_for_host(host);
    if let Some(existing) = app.get_webview_window(&label) {
        register_hidden_waf_window(app, &label);
        return Ok(Some(existing));
    }

    // 应用重启后内存中尚无该隐藏 WebView：在后台静默拉起一个不可见同源窗口复用磁盘浏览器持久化 Cookie
    let _serial_guard = challenge_window_lock().lock().await;
    if let Some(existing) = app.get_webview_window(&label) {
        register_hidden_waf_window(app, &label);
        return Ok(Some(existing));
    }

    let origin_str = format!(
        "{}://{}{}/",
        req_url.scheme(),
        host,
        req_url.port().map(|p| format!(":{p}")).unwrap_or_default()
    );
    let origin_url = Url::parse(&origin_str).map_err(|e| format!("bad origin: {e}"))?;
    let effective_ua = waf_session::effective_ua_for_url(&req_url.to_string(), caller_ua, DEFAULT_UA);

    eprintln!("[waf-webview] spawning background webview {label} on {origin_str}");
    let nav_guard = build_webview_navigation_guard(label.clone());
    let win = tauri::WebviewWindowBuilder::new(
        app,
        &label,
        tauri::WebviewUrl::External(origin_url),
    )
    .title("DouyTV WAF Session")
    .inner_size(760.0, 820.0)
    .visible(false)
    .focused(false)
    .skip_taskbar(true)
    .user_agent(&effective_ua)
    .on_navigation(nav_guard)
    .build()
    .map_err(|e| format!("spawn hidden webview failed: {e}"))?;

    // 等待页面完成首次加载（若磁盘浏览器会话仍有效则直接就绪；若已过期回盾，则销毁隐藏窗交由可见验证窗处理）
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(6) {
        tokio::time::sleep(Duration::from_millis(350)).await;
        if let Some(dom) = eval_dom_challenge_state(&win).await {
            if !dom.ready {
                continue;
            }
            let dom_host = Url::parse(&dom.url)
                .ok()
                .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
                .unwrap_or_default();
            if dom_host.is_empty() {
                continue;
            }
            if dom.challenged {
                eprintln!("[waf-webview] persisted browser session expired on {host}, falling back to interactive challenge");
                let _ = win.destroy();
                return Ok(None);
            }
            if waf_session::cookie_domain_relates_to_hosts(&dom_host, &[host.to_string()])
                && dom.body_len > 0
            {
                register_hidden_waf_window(app, &label);
                return Ok(Some(win));
            }
        }
    }

    let _ = win.destroy();
    Ok(None)
}

#[cfg(desktop)]
fn webview_nav_lock() -> &'static tokio::sync::Mutex<()> {
    static NAV_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    NAV_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

#[cfg(desktop)]
fn body_looks_like_inline_pow_or_challenge(body: &str) -> bool {
    if body.len() > 120_000 {
        return false;
    }
    let lower = body.to_lowercase();
    if lower.contains("<article ")
        || lower.contains("<article>")
        || lower.contains("<video ")
        || lower.contains("<video>")
    {
        return false;
    }
    lower.contains("<altcha-widget")
        || (lower.contains("wedos.protection")
            && (body.contains("检测到您的浏览器存在异常活动")
                || body.contains("请完成下面的安全验证")
                || lower.contains("unusual activity from your browser")
                || lower.contains("complete the security verification")))
        || lower.contains("/.safeline/challenge")
        || lower.contains("id=\"challenge-running\"")
}

/// 当 `window.fetch`（`Sec-Fetch-Mode: cors`）收到非交互式 PoW / 仅限文档导航访问的软挑战时，
/// 直接在**已隐藏的后台 WebView** 中静默执行 `win.navigate(url)` 让浏览器自动跑完 JS PoW 并取回渲染后的 HTML，全程不弹窗。
#[cfg(desktop)]
async fn try_silent_hidden_navigate_html(
    win: &tauri::WebviewWindow,
    target_url: &Url,
    host: &str,
) -> Option<HttpResponse> {
    let _nav_guard = webview_nav_lock().lock().await;
    eprintln!(
        "[waf-webview] fetch hit inline PoW/gate, running silent background navigation for {}",
        target_url
    );
    if win.navigate(target_url.clone()).is_err() {
        return None;
    }

    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(4_500) {
        tokio::time::sleep(Duration::from_millis(300)).await;
        let Some(dom) = eval_dom_challenge_state(win).await else {
            continue;
        };
        if !dom.ready || dom.challenged || dom.body_len < 32 {
            continue;
        }
        let Ok(cur_u) = Url::parse(&dom.url) else {
            continue;
        };
        let Some(cur_host) = cur_u.host_str().map(|h| h.to_ascii_lowercase()) else {
            continue;
        };
        if !waf_session::cookie_domain_relates_to_hosts(&cur_host, &[host.to_string()]) {
            continue;
        }

        const HTML_EXTRACT_JS: &str = r#"JSON.stringify(document.documentElement ? "<!DOCTYPE html>\n" + document.documentElement.outerHTML : "")"#;
        if let Some(outer_html) = eval_json_on_webview::<String>(win, HTML_EXTRACT_JS, 2000).await {
            if !outer_html.is_empty() && !body_looks_like_inline_pow_or_challenge(&outer_html) {
                let mut headers = HashMap::new();
                headers.insert(
                    "content-type".to_string(),
                    "text/html; charset=utf-8".to_string(),
                );
                eprintln!(
                    "[waf-webview] silent background navigation succeeded for {} ({} bytes)",
                    dom.url,
                    outer_html.len()
                );
                return Some(HttpResponse {
                    url: dom.url,
                    status: 200,
                    headers,
                    body: outer_html,
                });
            }
        }
    }
    None
}

#[cfg(desktop)]
async fn exec_webview_http(
    app: &tauri::AppHandle,
    req: HttpRequest,
) -> Result<HttpResponse, String> {
    use std::sync::atomic::{AtomicU64, Ordering};

    let parsed_req_url = Url::parse(&req.url).map_err(|e| format!("bad url: {e}"))?;
    let req_host = parsed_req_url
        .host_str()
        .unwrap_or("")
        .to_ascii_lowercase();
    if req_host.is_empty() {
        return script_http_h2_inner(req).await;
    }

    let caller_ua = header_value(&req.headers, "User-Agent");
    let win_label = waf_window_label_for_host(&req_host);

    // 若刚刚在验证窗口过盾瞬间已经截获了该跳转直链（如 /api/video.php 302 -> video.twimg.com/*.mp4），0ms 直接返回
    if req.no_redirect {
        if let Some(captured) = take_intercepted_redirect(&win_label) {
            let mut headers = HashMap::new();
            headers.insert("location".to_string(), captured);
            return Ok(HttpResponse {
                url: req.url,
                status: 302,
                headers,
                body: String::new(),
            });
        }
    }

    let Some(win) = ensure_hidden_waf_webview(app, &parsed_req_url, &req_host, caller_ua).await?
    else {
        return script_http_h2_inner(req).await;
    };

    // 对齐 www. 与裸域名（若站点在过盾后从 nudetik.com 规范化到了 www.nudetik.com，保持严格同源避免 CORS）
    let mut fetch_url = parsed_req_url.clone();
    let win_origin_opt = win.url().ok();
    if let Some(ref win_url) = win_origin_opt {
        if win_url.scheme() == fetch_url.scheme() {
            if let Some(win_host) = win_url.host_str() {
                let win_host_lower = win_host.to_ascii_lowercase();
                if win_host_lower != req_host && bare_host_key(&win_host_lower) == bare_host_key(&req_host) {
                    let _ = fetch_url.set_host(Some(&win_host_lower));
                }
            }
        }
    }

    // `no_redirect: true` 在 WebView 模式下：浏览器 fetch manual 无法读取 opaque Location，
    // 先尝试轻量 reqwest(携带最新 Cookie + UA)，若站点不校验 JA4 可 50ms 拿回 302 Location；
    // 若 reqwest 被 403/挑战拦截，则通过隐藏 WebView 静默导航并由 `on_navigation` 原生截获 302 目标 URL！
    if req.no_redirect && req.method.eq_ignore_ascii_case("GET") {
        if let Ok(fast_res) = script_http_h2_inner(HttpRequest {
            url: req.url.clone(),
            method: req.method.clone(),
            headers: req.headers.clone(),
            body: None,
            timeout_ms: req.timeout_ms,
            proxy_url: req.proxy_url.clone(),
            no_redirect: true,
        })
        .await
        {
            if (300..400).contains(&fast_res.status) {
                return Ok(fast_res);
            }
        }

        let _nav_guard = webview_nav_lock().lock().await;
        let _ = take_intercepted_redirect(&win_label);
        if let Ok(mut active) = redirect_capture_active_set().lock() {
            active.insert(win_label.clone(), fetch_url.to_string());
        }
        let nav_started = win.navigate(fetch_url.clone()).is_ok();
        let mut captured_loc: Option<String> = None;
        if nav_started {
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(5_000) {
                tokio::time::sleep(Duration::from_millis(45)).await;
                if let Some(loc) = take_intercepted_redirect(&win_label) {
                    captured_loc = Some(loc);
                    break;
                }
                if let Some(dom) = eval_dom_challenge_state(&win).await {
                    if dom.ready && dom.challenged {
                        break;
                    }
                }
            }
        }
        if let Ok(mut active) = redirect_capture_active_set().lock() {
            active.remove(&win_label);
        }
        if let Some(loc) = captured_loc {
            let mut headers = HashMap::new();
            headers.insert("location".to_string(), loc);
            return Ok(HttpResponse {
                url: req.url,
                status: 302,
                headers,
                body: String::new(),
            });
        }
    }

    let mut clean_headers: HashMap<String, String> = HashMap::new();
    for (k, v) in &req.headers {
        if !is_forbidden_browser_fetch_header(k) {
            clean_headers.insert(k.clone(), v.clone());
        }
    }

    let same_origin_referrer = header_value(&req.headers, "Referer").and_then(|r| {
        let ref_u = Url::parse(r).ok()?;
        let win_u = win_origin_opt.as_ref()?;
        if ref_u.scheme() == win_u.scheme() && ref_u.host_str() == win_u.host_str() {
            Some(r.to_string())
        } else {
            None
        }
    });

    static REQ_SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = REQ_SEQ.fetch_add(1, Ordering::Relaxed);
    let job_id = format!("wf_{}_{}", waf_session::now_unix_ms(), seq);
    let timeout_ms = req.timeout_ms.unwrap_or(25_000);

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct WebviewJobCfg {
        id: String,
        url: String,
        method: String,
        headers: HashMap<String, String>,
        referrer: Option<String>,
        body: Option<String>,
        timeout_ms: u64,
    }

    #[derive(Debug, Deserialize)]
    struct WebviewJobResult {
        #[serde(default)]
        done: bool,
        #[serde(default)]
        ok: bool,
        #[serde(default)]
        url: String,
        #[serde(default)]
        status: u16,
        #[serde(default)]
        headers: HashMap<String, String>,
        #[serde(default)]
        body: String,
        #[serde(default)]
        error: String,
    }

    let cfg_json = serde_json::to_string(&WebviewJobCfg {
        id: job_id.clone(),
        url: fetch_url.to_string(),
        method: req.method.clone(),
        headers: clean_headers,
        referrer: same_origin_referrer,
        body: req.body.clone().filter(|s| !s.is_empty()),
        timeout_ms,
    })
    .map_err(|e| format!("serialize webview job: {e}"))?;

    let start_js = format!(
        r#"(() => {{
          const cfg = {cfg_json};
          window.__dy_jobs = window.__dy_jobs || {{}};
          window.__dy_jobs[cfg.id] = {{ done: false }};
          const ctrl = new AbortController();
          const timer = setTimeout(() => ctrl.abort(), cfg.timeoutMs || 25000);
          const opts = {{
            method: cfg.method || "GET",
            headers: cfg.headers || {{}},
            credentials: "include",
            redirect: "follow",
            signal: ctrl.signal,
          }};
          if (cfg.referrer) {{
            try {{ opts.referrer = cfg.referrer; }} catch (_) {{}}
          }}
          if (cfg.body) {{
            opts.body = cfg.body;
          }}
          fetch(cfg.url, opts)
            .then(async (res) => {{
              clearTimeout(timer);
              const headers = {{}};
              res.headers.forEach((v, k) => {{ headers[k] = v; }});
              const body = await res.text();
              window.__dy_jobs[cfg.id] = {{
                done: true,
                ok: true,
                url: res.url || cfg.url,
                status: res.status,
                headers,
                body,
              }};
            }})
            .catch((err) => {{
              clearTimeout(timer);
              window.__dy_jobs[cfg.id] = {{
                done: true,
                ok: false,
                error: String(err && err.message ? err.message : err),
              }};
            }});
        }})();"#
    );

    win.eval(start_js)
        .map_err(|e| format!("webview eval failed: {e}"))?;

    let job_id_json = serde_json::to_string(&job_id).unwrap_or_else(|_| "\"\"".to_string());
    let poll_js = format!(
        r#"(() => {{
          const jobs = window.__dy_jobs;
          const key = {job_id_json};
          if (!jobs || !jobs[key] || !jobs[key].done) return null;
          const r = jobs[key];
          delete jobs[key];
          return JSON.stringify(r);
        }})()"#
    );

    let deadline = Instant::now() + Duration::from_millis(timeout_ms.saturating_add(2_000));
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(45)).await;
        if let Some(res) = eval_json_on_webview::<WebviewJobResult>(&win, &poll_js, 1500).await {
            if !res.done {
                continue;
            }
            if res.ok {
                // 若是 GET 页面请求在 fetch (cors 模式) 下仍拿到了后台自动 PoW 验证页，
                // 先在当前隐藏 WebView 内静默导航跑完 PoW 取回 HTML，避免给用户闪出可见验证窗
                if req.method.eq_ignore_ascii_case("GET")
                    && body_looks_like_inline_pow_or_challenge(&res.body)
                {
                    if let Some(nav_resp) =
                        try_silent_hidden_navigate_html(&win, &fetch_url, &req_host).await
                    {
                        return Ok(nav_resp);
                    }
                }
                eprintln!(
                    "[waf-webview] {} {} -> {} ({} bytes)",
                    req.method,
                    fetch_url,
                    res.status,
                    res.body.len()
                );
                return Ok(HttpResponse {
                    url: if res.url.is_empty() {
                        fetch_url.to_string()
                    } else {
                        res.url
                    },
                    status: res.status,
                    headers: res.headers,
                    body: res.body,
                });
            }
            eprintln!(
                "[waf-webview] fetch failed inside webview ({}), falling back to reqwest h2",
                res.error
            );
            return script_http_h2_inner(req).await;
        }
    }

    Err(format!("webview fetch timeout after {timeout_ms}ms: {}", req.url))
}

#[cfg(not(desktop))]
async fn exec_webview_http(
    _app: &tauri::AppHandle,
    req: HttpRequest,
) -> Result<HttpResponse, String> {
    script_http_h2_inner(req).await
}

/// 打开通用人机验证独立窗口（支持 Cloudflare、WEDOS.protection、长亭雷池 SafeLine、宝塔/阿里云盾及通用人机验证）。
///
/// 流程：
///   1. 串行排队获取验证锁；若排队期间同站点已由并发请求完成验证，直接共享成功结果
///   2. 显式固定 WebView `User-Agent`，打开真实受保护 URL
///   3. 后台通过 `eval_dom_challenge_state` 实时探查页面渲染 DOM，确认挑战组件（如 WEDOS/Altcha/Turnstile/雷池）已消失且目标站页面稳定就绪后自动完成
///   4. 收割同域/父域 Cookie + 真实 `navigator.userAgent` 落盘，并将该窗口**隐藏保留在后台池**（`win.hide()`），
///      供后续对强 TLS/JA4 指纹校验站点（如 WEDOS.protection）通过 `script_http_webview` 原生浏览器栈无缝代发请求
#[cfg(desktop)]
async fn run_human_challenge(
    app: tauri::AppHandle,
    url: String,
    ua: Option<String>,
    proxy_url: Option<String>,
    force: Option<bool>,
) -> Result<bool, String> {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use tauri::webview::PageLoadEvent;
    use tauri::{LogicalPosition, LogicalSize, Manager, WebviewUrl, WebviewWindowBuilder, WindowEvent};
    use tokio::sync::oneshot;

    let parsed_url = Url::parse(&url).map_err(|e| format!("bad url: {e}"))?;
    if !matches!(parsed_url.scheme(), "http" | "https") {
        return Err("unsupported url scheme".into());
    }
    let host = parsed_url.host_str().unwrap_or("").to_ascii_lowercase();
    if host.is_empty() {
        return Err("url has no host".into());
    }

    let invoked_at_ms = waf_session::now_unix_ms();
    let _serial_guard = challenge_window_lock().lock().await;

    // 排队等待期间若同源/父域刚刚完成过验证，直接复用，不重复弹窗也不误删新凭证
    if waf_session::host_verified_since(&url, invoked_at_ms) {
        eprintln!("[waf-challenge] {host} was verified while waiting in queue, reusing session");
        return Ok(true);
    }

    let is_force = force.unwrap_or(false);
    if !is_force && waf_session::is_verified_waf_host(&url) {
        eprintln!("[waf-challenge] active waf session exists for {host}, skipping window");
        return Ok(true);
    }

    if is_force {
        waf_session::clear_session_for_url_or_host(&url);
    }

    let effective_ua = ua
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_UA)
        .to_string();

    let win_label = waf_window_label_for_host(&host);
    eprintln!(
        "[waf-challenge] opening verification window ({win_label}) for {url} (ua={}, proxy={:?}, force={is_force})",
        &effective_ua[..effective_ua.len().min(48)],
        proxy_url
    );

    // 清理该站点可能已有的旧隐藏窗口及残留截获记录，重新建立干净的验证窗口
    let _ = take_intercepted_redirect(&win_label);
    if let Some(old_win) = app.get_webview_window(&win_label) {
        let _ = old_win.destroy();
        tokio::time::sleep(Duration::from_millis(120)).await;
    }

    use std::sync::atomic::{AtomicU32, Ordering as AtomicOrd};
    let load_finished_count = Arc::new(AtomicU32::new(0));
    let load_count_for_cb = load_finished_count.clone();
    let nav_guard = build_webview_navigation_guard(win_label.clone());

    // 初始先以不可见模式创建窗口：若浏览器持久化 Cookie 仍有效或属于 0.5~1.5s 自动完成的后台 JS PoW，
    // 全程静默完成不闪窗；仅当超过 1.8s 仍处于挑战拦截状态（确实需要人工点击/滑块）时才显示窗口。
    let builder = WebviewWindowBuilder::new(
        &app,
        &win_label,
        WebviewUrl::External(parsed_url.clone()),
    )
    .title("人机验证 — 完成页面验证后将自动继续")
    .inner_size(760.0, 820.0)
    .min_inner_size(480.0, 600.0)
    .visible(false)
    .focused(false)
    .skip_taskbar(true)
    .resizable(true)
    .user_agent(&effective_ua)
    .on_navigation(nav_guard)
    .on_page_load(move |_win, payload| {
        if matches!(payload.event(), PageLoadEvent::Finished) {
            load_count_for_cb.fetch_add(1, AtomicOrd::Relaxed);
        }
    });

    let win = builder
        .build()
        .map_err(|e| format!("build verification window failed: {e}"))?;

    if let Ok(Some(monitor)) = win.current_monitor() {
        let size = monitor.size();
        let scale = monitor.scale_factor();
        let logical_w = size.width as f64 / scale;
        let logical_h = size.height as f64 / scale;
        let win_w = 760.0_f64.min(logical_w - 40.0);
        let win_h = 820.0_f64.min(logical_h - 80.0);
        let x = ((logical_w - win_w) / 2.0).max(0.0);
        let y = ((logical_h - win_h) / 2.0).max(0.0);
        let _ = win.set_size(LogicalSize::new(win_w, win_h));
        let _ = win.set_position(LogicalPosition::new(x, y));
    }

    #[derive(Clone, Copy)]
    enum CloseReason {
        UserCloseRequested,
        WindowDestroyed,
    }

    // 仅在交互验证阶段拦截关闭按钮，验证完成后窗口隐藏驻留时不再拦截系统销毁
    let challenge_active = Arc::new(AtomicBool::new(true));
    let challenge_active_for_evt = challenge_active.clone();

    let (tx, mut rx) = oneshot::channel::<CloseReason>();
    let tx_holder: Arc<Mutex<Option<oneshot::Sender<CloseReason>>>> =
        Arc::new(Mutex::new(Some(tx)));
    let tx_clone = tx_holder.clone();
    win.on_window_event(move |event| match event {
        WindowEvent::CloseRequested { api, .. } => {
            if challenge_active_for_evt.load(Ordering::SeqCst) {
                api.prevent_close();
                if let Ok(mut guard) = tx_clone.lock() {
                    if let Some(s) = guard.take() {
                        let _ = s.send(CloseReason::UserCloseRequested);
                    }
                }
            }
        }
        WindowEvent::Destroyed => {
            if let Ok(mut guard) = tx_clone.lock() {
                if let Some(s) = guard.take() {
                    let _ = s.send(CloseReason::WindowDestroyed);
                }
            }
        }
        _ => {}
    });

    let mut auto_detected = false;
    let mut close_reason: Option<CloseReason> = None;
    let mut actual_dom_ua: Option<String> = None;

    let dom_is_verified_target = |dom: &DomChallengeState| -> bool {
        if !dom.ready || dom.challenged || dom.body_len < 32 {
            return false;
        }
        let Ok(u) = Url::parse(&dom.url) else {
            return false;
        };
        if !matches!(u.scheme(), "http" | "https") || looks_like_challenge_url(&u) {
            return false;
        }
        let Some(cur_host) = u.host_str().map(|h| h.to_ascii_lowercase()) else {
            return false;
        };
        waf_session::cookie_domain_relates_to_hosts(&cur_host, std::slice::from_ref(&host))
    };

    let started_at = Instant::now();
    let mut window_shown = false;
    let mut last_logged_summary = String::new();
    loop {
        tokio::select! {
            res = &mut rx => {
                close_reason = res.ok();
                break;
            }
            _ = tokio::time::sleep(Duration::from_millis(600)) => {
                // 若过盾后直接触发了视频直链跳转（如 /api/video.php -> video.twimg.com/*.mp4），已被 on_navigation 截获，立即完成收割
                if let Some(media_loc) = peek_intercepted_redirect(&win_label) {
                    eprintln!(
                        "[waf-challenge] challenge passed and redirected to media URL: {media_loc}"
                    );
                    auto_detected = true;
                    break;
                }

                let load_count = load_finished_count.load(AtomicOrd::Relaxed);

                if let Some(dom1) = eval_dom_challenge_state(&win).await {
                    let summary = format!(
                        "loads={} ready={} challenged={} body_len={} url={}",
                        load_count, dom1.ready, dom1.challenged, dom1.body_len, dom1.url
                    );
                    if summary != last_logged_summary {
                        eprintln!("[waf-challenge] probe: {summary}");
                        last_logged_summary = summary;
                    }
                    if dom_is_verified_target(&dom1) {
                        // 二次采样稳定确认（400ms 后仍在目标域且无任何挑战组件）
                        tokio::time::sleep(Duration::from_millis(400)).await;
                        if let Some(dom2) = eval_dom_challenge_state(&win).await {
                            if dom_is_verified_target(&dom2) {
                                eprintln!(
                                    "[waf-challenge] DOM verified pass on {} (body_len={}, shown={window_shown})",
                                    dom2.url,
                                    dom2.body_len
                                );
                                if !dom2.ua.trim().is_empty() {
                                    actual_dom_ua = Some(dom2.ua);
                                }
                                auto_detected = true;
                                break;
                            }
                        }
                    }
                }

                // 超过 1.8s 仍未静默通过（确实需要人工点击/滑块或慢加载等待），才把验证窗口显示出来
                if !window_shown && started_at.elapsed() >= Duration::from_millis(1_800) {
                    let _ = win.set_skip_taskbar(false);
                    let _ = win.show();
                    let _ = win.unminimize();
                    let _ = win.set_focus();
                    window_shown = true;
                    eprintln!("[waf-challenge] interactive verification required, window shown");
                }
            }
        }
    }

    challenge_active.store(false, Ordering::SeqCst);

    if matches!(close_reason, Some(CloseReason::WindowDestroyed)) && !auto_detected {
        eprintln!("[waf-challenge] window destroyed externally before cookie extraction");
        return Ok(false);
    }

    // 若是用户手动点 × 关窗：检查关闭瞬间页面是否仍停在挑战页（若仍是挑战页说明用户主动取消）
    if matches!(close_reason, Some(CloseReason::UserCloseRequested)) && !auto_detected {
        if let Some(dom) = eval_dom_challenge_state(&win).await {
            if dom.challenged || dom.body_len == 0 {
                eprintln!("[waf-challenge] user closed window while challenge still active (cancelled)");
                let _ = win.destroy();
                return Ok(false);
            }
            if !dom.ua.trim().is_empty() {
                actual_dom_ua = Some(dom.ua);
            }
        }
    }

    let final_ua = actual_dom_ua.unwrap_or(effective_ua);
    let (target_hosts, harvested) = harvest_window_cookies(&win, &parsed_url, &host).await;

    // 关键：隐藏保留该已验证的同源 WebView（而非 destroy），以便对 WEDOS.protection 等绑定浏览器 TLS 指纹的站点直接走 WebView fetch
    let _ = win.hide();
    let _ = win.set_skip_taskbar(true);
    register_hidden_waf_window(&app, &win_label);

    eprintln!(
        "[waf-challenge] harvested {} cookies for hosts {:?}",
        harvested.len(),
        target_hosts
    );
    for c in &harvested {
        eprintln!(
            "[waf-challenge]   cookie: {} (domain={}, path={})",
            c.name, c.raw_domain, c.path
        );
    }

    if !harvested.is_empty() {
        let stored = waf_session::store_harvested_session(
            &target_hosts,
            harvested,
            &final_ua,
            proxy_url.as_deref(),
        );
        eprintln!(
            "[waf-challenge] stored {} cookies (definite_clearance={}), hidden webview retained as {win_label}",
            stored.stored_cookies,
            stored.got_definite_clearance
        );
    } else {
        // 某些纯前端 PoW / sessionStorage 验证可能不种传统可见 Cookie，保留隐藏 WebView 仍可正常同源请求
        waf_session::mark_requires_webview_transport(&url);
        eprintln!(
            "[waf-challenge] 0 cookies extracted, marked {host} to use retained WebView transport ({win_label})"
        );
    }

    Ok(true)
}

#[cfg(not(desktop))]
async fn run_human_challenge(
    app: tauri::AppHandle,
    url: String,
    ua: Option<String>,
    proxy_url: Option<String>,
    force: Option<bool>,
) -> Result<bool, String> {
    #[cfg(target_os = "android")]
    {
        let _ = (
            app,
            url,
            ua,
            proxy_url,
            force,
            challenge_window_lock,
            looks_like_challenge_title,
            looks_like_challenge_url,
            collect_matching_webview_cookies,
        );
        return Ok(false);
    }

    #[cfg(target_os = "ios")]
    {
        use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};

        let parsed_url = Url::parse(&url).map_err(|e| format!("bad url: {e}"))?;
        if !matches!(parsed_url.scheme(), "http" | "https") {
            return Err("unsupported url scheme".into());
        }
        let host = parsed_url.host_str().unwrap_or("").to_ascii_lowercase();
        if host.is_empty() {
            return Err("url has no host".into());
        }

        let invoked_at_ms = waf_session::now_unix_ms();
        let _serial_guard = challenge_window_lock().lock().await;

        if waf_session::host_verified_since(&url, invoked_at_ms) {
            return Ok(true);
        }

        let is_force = force.unwrap_or(false);
        if !is_force && waf_session::is_verified_waf_host(&url) {
            return Ok(true);
        }

        let pre_jar_cookies = waf_session::get_cookies_map_for_host(&host);
        if is_force {
            waf_session::clear_session_for_url_or_host(&url);
        }

        let effective_ua = ua
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_UA)
            .to_string();

        if let Some(stale) = app.get_webview_window("cf-challenge") {
            let _ = stale.destroy();
        }

        let win = WebviewWindowBuilder::new(
            &app,
            "cf-challenge",
            WebviewUrl::External(parsed_url.clone()),
        )
        .title("人机验证")
        .user_agent(&effective_ua)
        .build()
        .map_err(|e| format!("build window failed: {e}"))?;

        let target_hosts = vec![host.clone()];
        let mut last_harvested: Vec<waf_session::StoredCookieInput> = Vec::new();

        for _ in 0..150 {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;

            if app.get_webview_window("cf-challenge").is_none() {
                break;
            }

            let cur_url = win.url().ok().unwrap_or_else(|| parsed_url.clone());
            let title = win.title().unwrap_or_default();
            let win_ref = win.clone();
            let cookies_result = tauri::async_runtime::spawn_blocking(move || win_ref.cookies())
                .await
                .map_err(|e| e.to_string())?;

            if let Ok(cookies) = cookies_result {
                let harvested = collect_matching_webview_cookies(cookies, &target_hosts, &host);
                let got_pass = harvested.iter().any(|c| {
                    waf_session::is_definite_pass_cookie(&c.name)
                        && !c.value.is_empty()
                        && pre_jar_cookies.get(&c.name) != Some(&c.value)
                });
                let page_ok = !looks_like_challenge_url(&cur_url)
                    && !title.trim().is_empty()
                    && !looks_like_challenge_title(&title)
                    && !harvested.is_empty();
                last_harvested = harvested;
                if got_pass || page_ok {
                    break;
                }
            }
        }

        if let Some(w) = app.get_webview_window("cf-challenge") {
            let _ = w.destroy();
        }

        if last_harvested.is_empty() {
            return Ok(false);
        }
        let stored = waf_session::store_harvested_session(
            &target_hosts,
            last_harvested,
            &effective_ua,
            proxy_url.as_deref(),
        );
        return Ok(stored.stored_cookies > 0);
    }

    #[allow(unreachable_code)]
    {
        let _ = (app, url, ua, proxy_url, force);
        Ok(false)
    }
}

#[tauri::command]
async fn open_human_challenge(
    app: tauri::AppHandle,
    url: String,
    ua: Option<String>,
    proxy_url: Option<String>,
    force: Option<bool>,
) -> Result<bool, String> {
    run_human_challenge(app, url, ua, proxy_url, force).await
}

/// 兼容旧版插件直接 invoke("open_cf_challenge") 的命令别名。
#[tauri::command]
async fn open_cf_challenge(
    app: tauri::AppHandle,
    url: String,
    ua: Option<String>,
    proxy_url: Option<String>,
    force: Option<bool>,
) -> Result<bool, String> {
    run_human_challenge(app, url, ua, proxy_url, force).await
}

#[tauri::command]
fn clear_waf_session(app: tauri::AppHandle, url: String) -> Result<(), String> {
    waf_session::clear_session_for_url_or_host(&url);
    destroy_waf_webview_for_url_or_host(&app, &url);
    Ok(())
}

#[tauri::command]
fn get_stream_proxy_port() -> Option<u16> {
    stream_proxy::port()
}

/// 打开/关闭桌面歌词独立窗口：无边框、置顶、透明背景，加载内部路由 /music/desktop-lyric。
/// 主窗口通过 `emit("desktop-lyric", payload)` 把当前歌词/进度推给它。
#[tauri::command]
async fn open_desktop_lyric(app: tauri::AppHandle) -> Result<bool, String> {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = app;
        return Ok(false);
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        use tauri::webview::Color;
        use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};

        if let Some(win) = app.get_webview_window("desktop-lyric") {
            let _ = win.show();
            let _ = win.set_focus();
            return Ok(true);
        }

        let lyric_w = 820.0_f64;
        let lyric_h = 150.0_f64;
        let mut builder = WebviewWindowBuilder::new(
            &app,
            "desktop-lyric",
            WebviewUrl::App("index.html#/music/desktop-lyric".into()),
        )
        .title("桌面歌词")
        .inner_size(lyric_w, lyric_h)
        .min_inner_size(360.0, 80.0)
        .focused(false)
        .decorations(false)
        .transparent(true)
        .background_color(Color(0, 0, 0, 0))
        .always_on_top(true)
        .skip_taskbar(true)
        .resizable(true)
        .shadow(false);

        // 初始位置：屏幕中间偏下（底部留约 1/8 屏高的边距）。
        if let Some(main_win) = app.get_webview_window("main") {
            if let Ok(Some(monitor)) = main_win.current_monitor() {
                let scale = monitor.scale_factor();
                let size = monitor.size().to_logical::<f64>(scale);
                let pos = monitor.position().to_logical::<f64>(scale);
                let x = pos.x + (size.width - lyric_w) / 2.0;
                let y = pos.y + size.height - lyric_h - size.height / 8.0;
                builder = builder.position(x.max(pos.x), y.max(pos.y));
            }
        }

        let win = builder
            .build()
            .map_err(|e| format!("build desktop-lyric window failed: {e}"))?;
        let _ = win.show();
        Ok(true)
    }
}

/// 切换桌面歌词窗口的鼠标穿透（点击穿透到桌面）。锁定时穿透，解锁时可拖动。
#[tauri::command]
fn set_desktop_lyric_passthrough(app: tauri::AppHandle, ignore: bool) -> Result<(), String> {
    use tauri::Manager;
    if let Some(win) = app.get_webview_window("desktop-lyric") {
        win.set_ignore_cursor_events(ignore)
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
fn close_desktop_lyric(app: tauri::AppHandle) -> Result<(), String> {
    use tauri::Manager;
    if let Some(win) = app.get_webview_window("desktop-lyric") {
        let _ = win.destroy();
    }
    Ok(())
}

#[tauri::command]
fn is_desktop_lyric_open(app: tauri::AppHandle) -> bool {
    use tauri::Manager;
    app.get_webview_window("desktop-lyric").is_some()
}

#[tauri::command]
fn push_desktop_lyric(app: tauri::AppHandle, payload: serde_json::Value) -> Result<(), String> {
    use tauri::Manager;
    if let Some(win) = app.get_webview_window("desktop-lyric") {
        win.emit("desktop-lyric", payload).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Stripchat Mouflon 解扰用 `pkey:pdkey` 对。前端持久化在 localStorage,
/// 启动时调一次 `set_mouflon_keys` 把全部条目灌进进程内 jar(进程退出即丢)。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct MouflonKeyPair {
    pkey: String,
    pdkey: String,
}

#[tauri::command]
fn set_mouflon_keys(pairs: Vec<MouflonKeyPair>) -> Result<usize, String> {
    let n = pairs.len();
    let raw_preview: Vec<&str> = pairs.iter().take(3).map(|p| p.pkey.as_str()).collect();
    eprintln!(
        "[mouflon] set_mouflon_keys called: {} pairs, raw first pkeys = {:?}",
        n, raw_preview
    );
    let pairs: Vec<(String, String)> =
        pairs.into_iter().map(|p| (p.pkey, p.pdkey)).collect();
    mouflon::set_keys(pairs);
    let after = mouflon::get_keys();
    let clean_preview: Vec<&str> = after.iter().take(3).map(|(k, _)| k.as_str()).collect();
    eprintln!(
        "[mouflon] jar after set: {} entries, first stored pkeys = {:?}",
        after.len(),
        clean_preview
    );
    Ok(n)
}

#[tauri::command]
fn get_mouflon_keys() -> Vec<MouflonKeyPair> {
    mouflon::get_keys()
        .into_iter()
        .map(|(pkey, pdkey)| MouflonKeyPair { pkey, pdkey })
        .collect()
}

/// FC2 Live 拉流 —— 给 channel_id 拿一条 HLS playlist URL。
///
/// 见 `fc2_ws.rs`：FC2 拉流必须先用 WebSocket 握手（HTTP getControlServer →
/// wss + control_token → 发 get_hls_information → 拿 HLS URL），不能纯 HTTP 完成。
#[tauri::command]
async fn fc2_resolve_hls(
    channel_id: String,
    proxy_url: Option<String>,
) -> Result<String, String> {
    fc2_ws::resolve_hls(channel_id, proxy_url).await
}

/// 一次性 FC2 诊断入口 —— 只在排查 variant 403 时手动从 devtools 调:
///   `await (await import('@tauri-apps/api/core')).invoke('fc2_diagnose',{channelId:'xxxxx',proxyUrl:'http://127.0.0.1:7890'})`
/// 返回多行字符串,包含 WS 拿到的 playlist 列表 / master 状态码 / variant 状态码 /
/// 两次请求是否落在同一 remote_addr。
#[tauri::command]
async fn fc2_diagnose(
    channel_id: String,
    proxy_url: Option<String>,
) -> Result<String, String> {
    fc2_ws::diagnose(channel_id, proxy_url).await
}

/// MyFreeCams 匿名 listing —— 走 WebSocket 连 wchat server,登录后收 20 秒
/// SESSIONSTATE 快照返回。见 `mfc_ws.rs`。
#[tauri::command]
async fn mfc_list_online(
    proxy_url: Option<String>,
) -> Result<Vec<mfc_ws::MfcModel>, String> {
    mfc_ws::list_online(proxy_url).await
}

/// MyFreeCams listing 诊断 —— 跑同样的握手 + 收包流程,返回多行文字报告。
/// 用户在 DevTools 调:
///   `await (await import('@tauri-apps/api/core')).invoke('mfc_diagnose',{proxyUrl:'http://127.0.0.1:7890'})`
#[tauri::command]
async fn mfc_diagnose(proxy_url: Option<String>) -> Result<String, String> {
    mfc_ws::diagnose(proxy_url).await
}

/// 系统托盘（仅桌面端）。菜单项点击 → emit "tray-command"，前端音乐页监听后驱动播放；
/// 左键单击托盘图标切换主窗口显示/隐藏。命令字符串与桌面歌词 "desktop-lyric-command" 一致
/// （toggle/prev/next），前端可复用同一套处理。
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn setup_tray(app: &tauri::AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    use tauri::menu::{MenuBuilder, MenuItemBuilder};
    use tauri::tray::{MouseButton, TrayIconBuilder, TrayIconEvent};
    use tauri::Manager;

    let show = MenuItemBuilder::with_id("tray-show", "显示 / 隐藏窗口").build(app)?;
    let prev = MenuItemBuilder::with_id("tray-prev", "上一首").build(app)?;
    let toggle = MenuItemBuilder::with_id("tray-toggle", "播放 / 暂停").build(app)?;
    let next = MenuItemBuilder::with_id("tray-next", "下一首").build(app)?;
    let quit = MenuItemBuilder::with_id("tray-quit", "退出").build(app)?;
    let menu = MenuBuilder::new(app)
        .item(&show)
        .separator()
        .item(&prev)
        .item(&toggle)
        .item(&next)
        .separator()
        .item(&quit)
        .build()?;

    let toggle_main = |app: &tauri::AppHandle| {
        if let Some(win) = app.get_webview_window("main") {
            if win.is_visible().unwrap_or(true) {
                let _ = win.hide();
            } else {
                let _ = win.show();
                let _ = win.set_focus();
            }
        }
    };

    let mut builder = TrayIconBuilder::with_id("douytv-tray")
        .tooltip("DouyTV")
        .menu(&menu)
        .show_menu_on_left_click(false);
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder
        .on_menu_event(move |app, event| match event.id().as_ref() {
            "tray-show" => {
                if let Some(win) = app.get_webview_window("main") {
                    if win.is_visible().unwrap_or(true) {
                        let _ = win.hide();
                    } else {
                        let _ = win.show();
                        let _ = win.set_focus();
                    }
                }
            }
            "tray-prev" => {
                let _ = app.emit("tray-command", "prev");
            }
            "tray-toggle" => {
                let _ = app.emit("tray-command", "toggle");
            }
            "tray-next" => {
                let _ = app.emit("tray-command", "next");
            }
            "tray-quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(move |tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: tauri::tray::MouseButtonState::Up,
                ..
            } = event
            {
                toggle_main(tray.app_handle());
            }
        })
        .build(app)?;
    Ok(())
}

fn migrations() -> Vec<Migration> {
    vec![
        Migration {
            version: 1,
            description: "create favorites and history tables",
            sql: "
                CREATE TABLE IF NOT EXISTS favorites (
                    item_id TEXT PRIMARY KEY,
                    script_key TEXT NOT NULL,
                    vod_id TEXT NOT NULL,
                    title TEXT NOT NULL,
                    poster TEXT,
                    source_name TEXT,
                    added_at INTEGER NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_favorites_added ON favorites(added_at DESC);

                CREATE TABLE IF NOT EXISTS history (
                    item_id TEXT PRIMARY KEY,
                    script_key TEXT NOT NULL,
                    vod_id TEXT NOT NULL,
                    title TEXT NOT NULL,
                    poster TEXT,
                    source_name TEXT,
                    episode_index INTEGER NOT NULL DEFAULT 0,
                    position REAL NOT NULL DEFAULT 0,
                    duration REAL NOT NULL DEFAULT 0,
                    completed INTEGER NOT NULL DEFAULT 0,
                    updated_at INTEGER NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_history_updated ON history(updated_at DESC);
            ",
            kind: MigrationKind::Up,
        },
        Migration {
            version: 2,
            description: "add episodes_watched JSON column to history",
            sql: "ALTER TABLE history ADD COLUMN episodes_watched TEXT NOT NULL DEFAULT '[]';",
            kind: MigrationKind::Up,
        },
        Migration {
            version: 3,
            description: "create local_tracks table for music library cache",
            sql: "
                CREATE TABLE IF NOT EXISTS local_tracks (
                    file_path TEXT PRIMARY KEY,
                    folder TEXT NOT NULL,
                    name TEXT NOT NULL,
                    artists TEXT NOT NULL,
                    album TEXT NOT NULL,
                    duration REAL NOT NULL DEFAULT 0,
                    cover_data_url TEXT,
                    lyric TEXT,
                    mtime INTEGER NOT NULL DEFAULT 0,
                    scanned_at INTEGER NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_local_tracks_folder ON local_tracks(folder);
            ",
            kind: MigrationKind::Up,
        },
        Migration {
            version: 4,
            description: "create manga shelf and read history tables",
            sql: "
                CREATE TABLE IF NOT EXISTS manga_shelf (
                    item_key TEXT PRIMARY KEY,
                    source_id TEXT NOT NULL,
                    source_name TEXT NOT NULL,
                    manga_id TEXT NOT NULL,
                    title TEXT NOT NULL,
                    cover TEXT,
                    description TEXT,
                    author TEXT,
                    status TEXT,
                    last_chapter_id TEXT,
                    last_chapter_name TEXT,
                    save_time INTEGER NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_manga_shelf_save ON manga_shelf(save_time DESC);

                CREATE TABLE IF NOT EXISTS manga_history (
                    item_key TEXT PRIMARY KEY,
                    source_id TEXT NOT NULL,
                    source_name TEXT NOT NULL,
                    manga_id TEXT NOT NULL,
                    title TEXT NOT NULL,
                    cover TEXT,
                    chapter_id TEXT NOT NULL,
                    chapter_name TEXT NOT NULL,
                    page_index INTEGER NOT NULL DEFAULT 0,
                    page_count INTEGER NOT NULL DEFAULT 0,
                    save_time INTEGER NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_manga_history_save ON manga_history(save_time DESC);
            ",
            kind: MigrationKind::Up,
        },
        Migration {
            version: 5,
            description: "create book shelf and read record tables",
            sql: "
                CREATE TABLE IF NOT EXISTS book_shelf (
                    item_key TEXT PRIMARY KEY,
                    source_id TEXT NOT NULL,
                    source_name TEXT NOT NULL,
                    book_id TEXT NOT NULL,
                    title TEXT NOT NULL,
                    author TEXT,
                    cover TEXT,
                    format TEXT,
                    detail_href TEXT,
                    acquisition_href TEXT,
                    progress_percent REAL NOT NULL DEFAULT 0,
                    last_read_time INTEGER,
                    last_locator_type TEXT,
                    last_locator_value TEXT,
                    last_chapter_title TEXT,
                    save_time INTEGER NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_book_shelf_save ON book_shelf(save_time DESC);

                CREATE TABLE IF NOT EXISTS book_history (
                    item_key TEXT PRIMARY KEY,
                    source_id TEXT NOT NULL,
                    source_name TEXT NOT NULL,
                    book_id TEXT NOT NULL,
                    title TEXT NOT NULL,
                    author TEXT,
                    cover TEXT,
                    format TEXT NOT NULL,
                    detail_href TEXT,
                    acquisition_href TEXT,
                    locator_type TEXT NOT NULL,
                    locator_value TEXT NOT NULL,
                    locator_href TEXT,
                    progress_percent REAL NOT NULL DEFAULT 0,
                    chapter_title TEXT,
                    chapter_href TEXT,
                    save_time INTEGER NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_book_history_save ON book_history(save_time DESC);
            ",
            kind: MigrationKind::Up,
        },
        Migration {
            version: 6,
            description: "add latest-chapter tracking columns to manga_shelf",
            sql: "
                ALTER TABLE manga_shelf ADD COLUMN latest_chapter_id TEXT;
                ALTER TABLE manga_shelf ADD COLUMN latest_chapter_name TEXT;
                ALTER TABLE manga_shelf ADD COLUMN latest_chapter_count INTEGER;
                ALTER TABLE manga_shelf ADD COLUMN unread_chapter_count INTEGER;
            ",
            kind: MigrationKind::Up,
        },
        Migration {
            version: 7,
            description: "store legado subscription sources in sqlite (one row per source)",
            sql: "
                CREATE TABLE IF NOT EXISTS book_subscription_sources (
                    subscription_id TEXT NOT NULL,
                    seq INTEGER NOT NULL,
                    source_json TEXT NOT NULL,
                    PRIMARY KEY (subscription_id, seq)
                );
            ",
            kind: MigrationKind::Up,
        },
        Migration {
            version: 8,
            description: "persist frontend storage in sqlite",
            sql: "CREATE TABLE IF NOT EXISTS app_storage (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
            kind: MigrationKind::Up,
        },
        Migration {
            version: 9,
            description: "add bounded persistent cache table",
            sql: "CREATE TABLE IF NOT EXISTS app_cache (namespace TEXT NOT NULL, cache_key TEXT NOT NULL, value TEXT NOT NULL, expires_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, PRIMARY KEY(namespace, cache_key)); CREATE INDEX IF NOT EXISTS idx_app_cache_expiry ON app_cache(expires_at);",
            kind: MigrationKind::Up,
        },
        Migration {
            version: 10,
            description: "account for cache bytes and index namespace pruning",
            sql: "
                ALTER TABLE app_cache ADD COLUMN byte_size INTEGER NOT NULL DEFAULT 0;
                UPDATE app_cache SET byte_size = length(CAST(value AS BLOB)) + length(CAST(cache_key AS BLOB));
                CREATE INDEX idx_app_cache_recent ON app_cache(namespace, updated_at);
            ",
            kind: MigrationKind::Up,
        },
        Migration {
            version: 11,
            description: "bounded binary book and speech cache",
            sql: include_str!("blob_cache.sql"),
            kind: MigrationKind::Up,
        },
    ]
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .manage(hot_cache::HotCache::default())
        .manage(telegram::TelegramState::default())
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_sql::Builder::default().build())
        .setup(|app| {
            if let Ok(config_dir) = app.path().app_config_dir() {
                waf_session::init_persistence(config_dir);
            }
            #[cfg(desktop)]
            if let Some(main_win) = app.get_webview_window("main") {
                let handle = app.handle().clone();
                main_win.on_window_event(move |event| {
                    if matches!(event, tauri::WindowEvent::Destroyed) {
                        destroy_all_waf_webviews(&handle);
                    }
                });
            }
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            {
                let _ = app.handle().plugin(tauri_plugin_updater::Builder::new().build());
                let _ = app.handle().plugin(tauri_plugin_process::init());
                // 系统托盘：菜单控制播放（命令经 "tray-command" 事件转给前端音乐页处理）。
                if let Err(e) = setup_tray(app.handle()) {
                    eprintln!("[tray] setup failed: {e}");
                }
            }
            // 启动本地流式 HTTP 代理（FLV / MPEG-TS 直播用）
            stream_proxy::start();
            // 自动初始化本机 Telegram 索引 API 服务，等应用代理初始化后再恢复会话
            telegram::auto_start(app.handle().clone());
            Ok(())
        })
        .register_asynchronous_uri_scheme_protocol("dyproxy", |_ctx, request, responder| {
            // IPC 闭包立即返回；ureq 同步等待全部丢到 spawn_blocking。
            // 否则 HLS 高频拉 segment/key 会堵 IPC 主线程 → PostMessage failed / 0x80070578。
            tauri::async_runtime::spawn_blocking(move || {
                let uri = request.uri();
                let path = uri.path().to_string();
                let query = uri.query().unwrap_or("").to_string();
                let params: HashMap<String, String> =
                    url::form_urlencoded::parse(query.as_bytes())
                        .into_owned()
                        .collect();

                let cors = |status: u16, body: Vec<u8>| {
                    tauri::http::Response::builder()
                        .status(status)
                        .header("Access-Control-Allow-Origin", "*")
                        .header("Access-Control-Allow-Methods", "GET, OPTIONS, HEAD")
                        .header("Access-Control-Allow-Headers", "*")
                        .header("Access-Control-Expose-Headers", "Content-Length, Content-Range, Accept-Ranges")
                        .body(body)
                        .unwrap()
                };

                if request.method() == tauri::http::Method::OPTIONS {
                    responder.respond(cors(204, Vec::new()));
                    return;
                }

                let Some(target_url) = params.get("url") else {
                    responder.respond(cors(400, b"missing url param".to_vec()));
                    return;
                };
                let ua = params.get("ua").map(String::as_str);
                let referer = params.get("referer").map(String::as_str);
                let auth = params.get("auth").map(String::as_str).filter(|s| !s.is_empty());
                let is_head = request.method() == tauri::http::Method::HEAD;
                let loopback_target = is_loopback_url(target_url);
                let filter_ads = params
                    .get("filter_ads")
                    .map(|v| !(v == "0" || v == "false"))
                    .unwrap_or(true);
                let bypass_proxy = loopback_target
                    || params
                        .get("bypass_proxy")
                        .map(|v| v == "1" || v == "true")
                        .unwrap_or(false);
                let proxy = if bypass_proxy {
                    None
                } else {
                    params.get("proxy").map(String::as_str)
                };
                let is_m3u8_path = path.ends_with("/m3u8");
                let is_stream_path = path.ends_with("/stream");
                // 图片(海报/封面)是静态资源:给 WebView 下发 Cache-Control,
                // 否则每次滚动进视口都重新打一遍代理 → 明显比浏览器慢(浏览器直接吃 CDN 的缓存头)。
                let is_image_path = path.ends_with("/image");

                // 直播 FLV / MPEG-TS 通常无 EOF，read_to_end 会一直读到上限。
                // 给 /proxy/stream 路径放宽 timeout —— 否则 30s 内 ureq 超时会把流断成 502。
                let timeout_override = if is_stream_path {
                    Some(PROXY_STREAM_TIMEOUT_SECS)
                } else {
                    None
                };

                // 某些成人 cam 站的 CDN 用 CloudFlare TLS/header 指纹做 bot 检测,
                // ureq(rustls + 没 Chrome client hints)会被 403。已知:
                //   - mmcdn.com         (Chaturbate)       —— master m3u8 还有 session_duplicated 风险
                //   - *.livemediahost.com (CamSoda)        —— master/variant/segment 全 403
                //   - *.doppiocdn.{com,net,org} (Stripchat)—— variant/segment 403
                // 对这些主机强制走 reqwest h2 + 全套 Chrome client hints,m3u8 走带 cache 的
                // 串行路径(避开 session_duplicated),segment 走纯 h2 fetch,不缓存。
                //
                // FC2 不需要 Chrome 指纹,但需要 **TCP 连接复用** —— FC2 把 HLS token 绑出口 IP,
                // ureq 每次新 TCP,经过 Clash 多节点代理时上游 IP 会变,master 200 但 variant 全 403。
                // 切到 reqwest h2_client 复用连接池,所有 m3u8/segment 走同一上游节点。
                let target_host = Url::parse(target_url)
                    .ok()
                    .and_then(|u| u.host_str().map(|h| h.to_lowercase()))
                    .unwrap_or_default();
                let host_needs_chrome_fingerprint = target_host.contains("mmcdn.com")
                    || target_host.ends_with(".livemediahost.com")
                    || target_host == "livemediahost.com"
                    || target_host.ends_with(".doppiocdn.com")
                    || target_host == "doppiocdn.com"
                    || target_host.ends_with(".doppiocdn.net")
                    || target_host == "doppiocdn.net"
                    || target_host.ends_with(".doppiocdn.org")
                    || target_host == "doppiocdn.org";
                let host_needs_h2_pool = target_host.ends_with(".live.fc2.com")
                    || target_host == "live.fc2.com"
                    || target_host.ends_with(".a0s.net")
                    || target_host == "a0s.net"
                    // Pornhub CDN(*.phncdn.com)把 HLS 的 h= 签名绑出口 IP:
                    // ureq 每次新 TCP,经 Clash 多节点代理时上游 IP 漂移,token 未过期
                    // 也会被 Cloudflare 直接 410。切 reqwest h2 连接池复用同一上游节点。
                    || target_host.ends_with(".phncdn.com")
                    || target_host == "phncdn.com";
                // a0s.net master.m3u8 每秒拉一次,内容固定但语义是"每次看到都是新一秒",
                // m3u8 cache 1.5s TTL 会让 hls.js 看到旧版本无法刷新 sequence。
                let host_skips_m3u8_cache = target_host.ends_with(".a0s.net")
                    || target_host == "a0s.net";
                // 有些 CDN 对【带 Origin 头】的请求一律 403 —— 浏览器加载 <img> / <video src>
                // 同源播放时本就不发 Origin,它们照这个行为做了严格校验。已知:
                //   - image 端点(pin.porn 封面等):浏览器 <img> 从不发 Origin
                //   - *.twimg.com(X/Twitter 媒体,xhs18 / xiaohuangniao / pektino / xcom 共用)
                // 实测同一条 twimg mp4(经代理,Referer 均为 https://x.com/):
                //   不带 Origin → 200 / 带 Range → 206;【带 Origin → 403】。
                let host_rejects_origin = is_image_path
                    || target_host.ends_with(".twimg.com")
                    || target_host == "twimg.com";
                // 仅显式选择 HTTP/2 的插件启用分段播放，并将选择传给 HLS 子资源；
                // 已通过人机验证的站点自动优先走 HTTP/2 浏览器请求栈以对齐指纹。
                let http2 = params.get("http2").is_some_and(|v| v == "1");
                let want_h2 = http2
                    || host_needs_chrome_fingerprint
                    || host_needs_h2_pool
                    || waf_session::is_verified_waf_host(target_url);

                let use_chunked_range =
                    is_stream_path && (http2 || auth.is_some() || loopback_target);
                let stream_range_hdr = if use_chunked_range {
                    let raw = request.headers().get("range").and_then(|v| v.to_str().ok());
                    if is_head {
                        raw.map(str::to_string)
                    } else {
                        match raw {
                            Some(r) => Some(stream_range(r)),
                            None if auth.is_some() || loopback_target => {
                                Some(stream_range("bytes=0-"))
                            }
                            None => None,
                        }
                    }
                } else {
                    None
                };

                let fetch_result = if want_h2 {
                    if is_m3u8_path {
                        // per-URL 串行化 —— 防 stampede。第一个请求 fetch + 写 cache;
                        // 排队的后到请求拿锁后直接命中 cache,不打 CDN(避开 session_duplicated)。
                        let url_lock = m3u8_lock_for(target_url);
                        let _serial_guard = url_lock.lock().expect("per-url lock poisoned");
                        let from_cache = if host_skips_m3u8_cache {
                            None
                        } else {
                            m3u8_cache_get(target_url)
                        };
                        if let Some(cached) = from_cache {
                            eprintln!(
                                "[dyproxy] cache hit (m3u8, status={}): {target_url}",
                                cached.status
                            );
                            Ok(cached)
                        } else {
                            let result = tauri::async_runtime::block_on(proxy_fetch_h2(
                                target_url,
                                ua,
                                referer,
                                auth,
                                proxy,
                                timeout_override,
                                !host_rejects_origin,
                                None,
                                false,
                            ));
                            if !host_skips_m3u8_cache {
                                if let Ok(ref r) = result {
                                    if r.status == 200 {
                                        if let Ok(s) = std::str::from_utf8(&r.bytes) {
                                            let head: String =
                                                s.lines().take(10).collect::<Vec<_>>().join("\n");
                                            eprintln!(
                                                "[dyproxy] h2 m3u8 200 body head ({} bytes total):\n{head}",
                                                r.bytes.len()
                                            );
                                        }
                                        m3u8_cache_put(target_url.to_string(), r.clone());
                                    }
                                }
                            } else if let Ok(ref r) = result {
                                eprintln!(
                                    "[dyproxy] h2 m3u8 {} (no-cache, a0s.net): {target_url}",
                                    r.status
                                );
                                if r.status == 200 {
                                    if let Ok(s) = std::str::from_utf8(&r.bytes) {
                                        let preview: String = s
                                            .lines()
                                            .take(12)
                                            .collect::<Vec<_>>()
                                            .join("\n  | ");
                                        eprintln!(
                                            "[dyproxy] a0s.net m3u8 ({} bytes) preview:\n  | {}",
                                            r.bytes.len(),
                                            preview
                                        );
                                    }
                                }
                            }
                            result
                        }
                    } else {
                        // segment / key / 其他子资源 —— 直接走 h2,不缓存。
                        tauri::async_runtime::block_on(proxy_fetch_h2(
                            target_url,
                            ua,
                            referer,
                            auth,
                            proxy,
                            timeout_override,
                            !host_rejects_origin,
                            stream_range_hdr.as_deref(),
                            is_head,
                        ))
                    }
                } else {
                    proxy_fetch(
                        target_url,
                        ua,
                        referer,
                        auth,
                        proxy,
                        timeout_override,
                        !host_rejects_origin,
                        stream_range_hdr.as_deref(),
                        is_head,
                    )
                };

                let resp = match fetch_result {
                    Ok(r) => r,
                    Err(e) => {
                        responder.respond(cors(502, format!("upstream error: {e}").into_bytes()));
                        return;
                    }
                };

                let status = resp.status;
                let content_type = resp
                    .headers
                    .get("content-type")
                    .cloned()
                    .unwrap_or_else(|| "application/octet-stream".to_string());
                // 上游可能透传的 Range 相关响应头（用于 mp4 拖动）
                let content_range = resp.headers.get("content-range").cloned();
                let accept_ranges = resp
                    .headers
                    .get("accept-ranges")
                    .cloned()
                    .unwrap_or_else(|| "bytes".to_string());
                let bytes = resp.bytes;

                // 4xx/5xx 时把上游 body 也打出来 —— CDN 通常会给个简短文本说明拒绝原因
                if status >= 400 {
                    let preview = std::str::from_utf8(&bytes)
                        .map(|s| s.chars().take(500).collect::<String>())
                        .unwrap_or_else(|_| format!("<{} bytes binary>", bytes.len()));
                    eprintln!("[dyproxy] upstream {status} body: {preview}");
                }

                // m3u8 判定 3 路（任一成立即走文本重写）：
                //   1) 前端约定路径 /proxy/m3u8
                //   2) 上游 Content-Type 含 mpegurl
                //   3) Body 前几个字节是 "#EXTM3U" magic（兼容上游错配 octet-stream/text-plain 的情况）
                let starts_with_m3u8_magic = bytes.starts_with(b"#EXTM3U");
                let is_m3u8 = is_m3u8_path
                    || content_type.to_lowercase().contains("mpegurl")
                    || starts_with_m3u8_magic;

                if is_m3u8 {
                    let text = match String::from_utf8(bytes) {
                        Ok(t) => t,
                        Err(e) => {
                            responder.respond(cors(500, format!("utf8 error: {e}").into_bytes()));
                            return;
                        }
                    };
                    // iOS CENC 解密模式:从 m3u8 提取 KEY URI → 拉 key bytes → hex 编码
                    // 传给 rewrite_m3u8,后者会 strip #EXT-X-KEY 并在 segment URL 注入 cenc_key
                    let cenc_decrypt = params
                        .get("cenc_decrypt")
                        .map(|v| v == "1" || v == "true")
                        .unwrap_or(false);
                    let cenc_key_hex: Option<String> = if cenc_decrypt {
                        extract_and_fetch_cenc_key(&text, target_url, ua, referer, proxy)
                    } else {
                        None
                    };
                    let rewritten = rewrite_m3u8(
                        &text,
                        target_url,
                        ua,
                        referer,
                        filter_ads,
                        proxy,
                        bypass_proxy,
                        http2,
                        cenc_key_hex.as_deref(),
                    );
                    // a0s.net debug: 打印重写后给 hls.js 的内容
                    if target_url.contains(".a0s.net") {
                        eprintln!(
                            "[dyproxy] a0s.net m3u8 rewritten ({} bytes) for {}:\n{}",
                            rewritten.len(),
                            target_url.split('?').next().unwrap_or(target_url),
                            rewritten
                                .lines()
                                .take(20)
                                .map(|l| format!("  > {l}"))
                                .collect::<Vec<_>>()
                                .join("\n")
                        );
                    }
                    let response = tauri::http::Response::builder()
                        .status(status)
                        .header("Content-Type", "application/vnd.apple.mpegurl")
                        .header("Access-Control-Allow-Origin", "*")
                        .header("Access-Control-Allow-Methods", "GET, OPTIONS")
                        .header("Access-Control-Allow-Headers", "*")
                        .header("Cache-Control", "no-cache")
                        .body(rewritten.into_bytes())
                        .unwrap();
                    responder.respond(response);
                    return;
                }

                // segment / key / mp4 / 图片 / 其他 — 二进制透传
                // iOS CENC 解密:segment URL 带 cenc_key 时,对 fMP4 segment 做 CENC AES-CTR 解密
                let bytes = if let Some(key_hex) = params.get("cenc_key") {
                    decrypt_cenc_segment(&bytes, key_hex)
                } else {
                    bytes
                };
                let mut builder = tauri::http::Response::builder()
                    .status(status)
                    .header("Content-Type", content_type)
                    .header("Access-Control-Allow-Origin", "*")
                    .header("Access-Control-Allow-Methods", "GET, OPTIONS, HEAD")
                    .header("Access-Control-Allow-Headers", "*")
                    .header(
                        "Access-Control-Expose-Headers",
                        "Content-Length, Content-Range, Accept-Ranges",
                    )
                    .header("Accept-Ranges", accept_ranges);
                if let Some(cr) = content_range {
                    builder = builder.header("Content-Range", cr);
                }
                if use_chunked_range && (status == 206 || is_head) {
                    if is_head {
                        if let Some(cl) = resp.headers.get("content-length") {
                            builder = builder.header("Content-Length", cl);
                        }
                    } else {
                        builder = builder.header("Content-Length", bytes.len());
                    }
                }
                // 封面/海报静态资源:让 WebView 缓存一天,滚动回来秒出,不再重打代理。
                if is_image_path && status == 200 {
                    builder = builder.header("Cache-Control", "public, max-age=86400, immutable");
                }
                let response = builder.body(bytes).unwrap();
                responder.respond(response);
            });
        })
        .invoke_handler(tauri::generate_handler![
            database::open_database,
            blob_cache::book_blob_get,
            blob_cache::book_blob_put,
            hot_cache::hot_cache_get,
            hot_cache::hot_cache_put,
            hot_cache::hot_cache_clear,
            script_http,
            script_http_h2,
            script_http_webview,
            script_http_bytes,
            scan_local_videos,
            scan_music_folder,
            list_music_files,
            extract_music_metadata,
            read_lrc_file,
            vod_download_media,
            music_download,
            vod_set_download_paused,
            open_vod_download_path,
            read_system_proxy,
            get_stream_proxy_port,
            open_desktop_lyric,
            close_desktop_lyric,
            is_desktop_lyric_open,
            set_desktop_lyric_passthrough,
            push_desktop_lyric,
            open_human_challenge,
            open_cf_challenge,
            clear_waf_session,
            mark_waf_webview_host,
            set_mouflon_keys,
            get_mouflon_keys,
            fc2_resolve_hls,
            fc2_diagnose,
            mfc_list_online,
            mfc_diagnose,
            music_unblock::music_unblock,
            netease::netease_request,
            telegram::telegram_apply_proxy,
            telegram::telegram_get_status,
            telegram::telegram_save_config,
            telegram::telegram_regenerate_token,
            telegram::telegram_request_code,
            telegram::telegram_sign_in,
            telegram::telegram_check_password,
            telegram::telegram_logout,
            telegram::telegram_list_channels,
            telegram::telegram_sync_now
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 实测样本(2026-05):用户 pdkey `Y64UVwX5RrIWnOLp` 配 pkey `1Dzcc6OjP73LKbtI`,
    /// 从 stripchat live model 172963574 的 160p variant 抓到的两个 segment。
    /// 第二个加密段含 `/`(base64 标准字母表会出现 `/`),旧代码用 `rfind('/')`
    /// 切 filename 会把 `/` 当路径分隔符,导致 parts.len()<4,return None,
    /// segment URL 一直是 `media.mp4` 占位符。
    #[test]
    fn decrypt_uri_line_handles_slash_in_encrypted() {
        let pdkey = "Y64UVwX5RrIWnOLp";

        // 无 `/` 的样本(早期测试用例)
        let line1 = "#EXT-X-MOUFLON:URI:https://media-hls.doppiocdn.com/b-hls-28/172963574/172963574_160p_h264_577_FAKEnoslash_1779551861.mp4";
        // 解扰本身可能 fail(这是 fake 加密),但函数应能识别字段位置不 panic
        let _ = decrypt_mouflon_uri_line(line1, pdkey);

        // 含 `/` 的实测样本 —— curl-verified 解扰后能拉到 HTTP 200
        let line2 = "#EXT-X-MOUFLON:URI:https://media-hls.doppiocdn.com/b-hls-28/172963574/172963574_160p_h264_630_QEs0qvaqXBahszIBSOrSSa_1779551967.mp4";
        let decoded = decrypt_mouflon_uri_line(line2, pdkey).expect("must decrypt");
        // 解扰后的真实 hash 是 "ZjTLff8nJu1YmJhN"(curl 验证可拉到 segment)
        assert_eq!(
            decoded,
            "https://media-hls.doppiocdn.com/b-hls-28/172963574/172963574_160p_h264_630_ZjTLff8nJu1YmJhN_1779551967.mp4"
        );
    }
}
