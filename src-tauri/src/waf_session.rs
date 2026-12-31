//! 通用人机验证 / WAF 会话罐（Cloudflare / 长亭雷池 SafeLine / 宝塔 / 阿里云盾 / 通用验证码）。
//!
//! 保存手工通过 WebView 验证后的完整会话成果：
//!   1. 标准域名/路径作用域 Cookie（区分 `.example.com` 父域共享与 host-only，带过期时间）
//!   2. 验证时 WebView 实际使用的 `User-Agent`（后续脚本请求、dyproxy、stream_proxy、下载均锁定该 UA，
//!      避免 `randomUA()` 或默认 UA 不一致导致 `cf_clearance` / `sl-session` 立即失效）
//!   3. 验证时的代理标记与时间戳（供并发弹窗去重及传输层自动优先走 HTTP/2 浏览器栈）
//!   4. 本地 JSON 持久化（`app_config_dir/waf_sessions.json`），在 Cookie 有效期内重启 App 免重复过盾。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{OnceLock, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use url::Url;

/// 会话级 Cookie（服务端未给 Expires/Max-Age）的默认保留时长：24 小时。
const DEFAULT_SESSION_TTL_SECS: i64 = 24 * 3600;
/// 显式过期时间的上限兜底：7 天（防止异常超长时间戳常驻）。
const MAX_PERSIST_TTL_SECS: i64 = 7 * 24 * 3600;
const STORE_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredCookie {
    pub name: String,
    pub value: String,
    /// 归一化小写域名（不含前导 `.`）。
    pub domain: String,
    /// `true` 仅匹配精确 host；`false` 匹配 `domain` 及 `*.domain`。
    pub host_only: bool,
    /// Cookie Path，默认 `"/"`。
    pub path: String,
    /// Unix 秒级过期时间。
    pub expires_at: i64,
    /// 更新时间（Unix 秒）。
    pub updated_at: i64,
}

#[derive(Debug, Clone)]
pub struct StoredCookieInput {
    pub name: String,
    pub value: String,
    pub raw_domain: String,
    pub path: String,
    pub expires_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifiedHostMeta {
    pub host: String,
    pub verified_ua: String,
    pub verified_proxy: Option<String>,
    /// 该站点是否绑定浏览器 TLS/JA4 指纹（如 WEDOS.protection），需要直接走隐藏同源 WebView 发请求。
    #[serde(default)]
    pub requires_webview: bool,
    /// Unix 毫秒时间戳（用于并发队列判断“等待期间是否已被前一个窗口验证过”）。
    pub verified_at_ms: i64,
    /// Unix 秒级过期时间。
    pub expires_at: i64,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct PersistedStore {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    cookies: Vec<StoredCookie>,
    #[serde(default)]
    hosts: HashMap<String, VerifiedHostMeta>,
}

fn default_version() -> u32 {
    STORE_VERSION
}

#[derive(Debug, Default)]
struct SessionState {
    store: PersistedStore,
    persist_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy)]
pub struct StoreSessionResult {
    pub stored_cookies: usize,
    pub got_definite_clearance: bool,
}

fn state() -> &'static RwLock<SessionState> {
    static STATE: OnceLock<RwLock<SessionState>> = OnceLock::new();
    STATE.get_or_init(|| RwLock::new(SessionState::default()))
}

pub fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 仅在**验证真正通过后**才会下发或刷新的明确通行证 Cookie。
///
/// 注意：不能包含在初始拦截页就会下发的前置会话标识（如 CF 的 `__cf_bm`、
/// 阿里云的 `acw_tc`、加速乐的 `__jsluid_s`、雷池初始挑战页就可能种下的裸 `sl-session`），
/// 否则自动关窗轮询会在用户还没点验证时就误判通过并提前关窗。
pub fn is_definite_pass_cookie(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "cf_clearance"
        // 长亭雷池 SafeLine JWT / challenge 通行凭证
        || lower == "sl-challenge-jwt"
        || lower == "sl_challenge_jwt"
        || lower.starts_with("sl_jwt")
        // 阿里云盾 / 知道创宇加速乐 / 宝塔 WAF
        || lower == "acw_sc__v2"
        || lower == "acw_sc__v3"
        || lower.starts_with("__jsl_clearance")
        || lower == "btwaf"
        || lower.starts_with("btwaf_")
        || lower.starts_with("bt_verify")
        // AWS WAF / DataDome / PerimeterX(HUMAN) / Imperva / DDoS-Guard / Sucuri
        || lower == "aws-waf-token"
        || lower == "datadome"
        || lower == "_px3"
        || lower == "_px2"
        || lower.starts_with("visid_incap_")
        || lower == "__ddg2_"
        || lower.starts_with("sucuri_cloudproxy_uuid")
}

fn normalize_host(raw: &str) -> String {
    raw.trim().trim_start_matches('.').to_ascii_lowercase()
}

fn parse_url_host_and_path(url: &str) -> Option<(String, String)> {
    let parsed = Url::parse(url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    let path = if parsed.path().is_empty() {
        "/".to_string()
    } else {
        parsed.path().to_string()
    };
    Some((host, path))
}

fn extract_host(url_or_host: &str) -> Option<String> {
    if let Ok(u) = Url::parse(url_or_host) {
        if let Some(h) = u.host_str() {
            let norm = normalize_host(h);
            if !norm.is_empty() {
                return Some(norm);
            }
        }
    }
    let norm = normalize_host(url_or_host);
    if norm.is_empty() || norm.contains('/') || norm.contains(' ') {
        None
    } else {
        Some(norm)
    }
}

fn domain_matches(host: &str, cookie_domain: &str, host_only: bool) -> bool {
    if host == cookie_domain {
        return true;
    }
    if host_only {
        return false;
    }
    host.len() > cookie_domain.len()
        && host.ends_with(cookie_domain)
        && host.as_bytes()[host.len() - cookie_domain.len() - 1] == b'.'
}

/// RFC 6265 §5.1.4 Path 匹配。
fn path_matches(req_path: &str, cookie_path: &str) -> bool {
    if cookie_path.is_empty() || cookie_path == "/" {
        return true;
    }
    if req_path == cookie_path {
        return true;
    }
    if req_path.starts_with(cookie_path) {
        if cookie_path.ends_with('/') {
            return true;
        }
        if req_path.as_bytes().get(cookie_path.len()) == Some(&b'/') {
            return true;
        }
    }
    false
}

/// 判断两个 host 是否属于同源或父子域/www 兄弟关系（用于判断 WebView Cookie 是否归属目标站）。
pub fn cookie_domain_relates_to_hosts(raw_domain: &str, target_hosts: &[String]) -> bool {
    let trimmed = normalize_host(raw_domain);
    if trimmed.is_empty() {
        return false;
    }
    for h in target_hosts {
        let host = normalize_host(h);
        if host.is_empty() {
            continue;
        }
        if host == trimmed
            || domain_matches(&host, &trimmed, false)
            || domain_matches(&trimmed, &host, false)
        {
            return true;
        }
    }
    false
}

fn prune_expired(store: &mut PersistedStore, now: i64) {
    store.cookies.retain(|c| c.expires_at > now && !c.name.is_empty() && !c.domain.is_empty());
    store.hosts.retain(|_, meta| meta.expires_at > now && !meta.host.is_empty());
}

fn persist_snapshot_to_disk(path: &PathBuf, store: &PersistedStore) {
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            eprintln!("[waf-session] create_dir_all failed: {e}");
            return;
        }
    }
    let json = match serde_json::to_vec_pretty(store) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("[waf-session] serialize failed: {e}");
            return;
        }
    };
    let tmp = path.with_extension("json.tmp");
    if let Err(e) = std::fs::write(&tmp, &json) {
        eprintln!("[waf-session] write tmp failed: {e}");
        return;
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        // Windows 下部分安全软件占用时 rename 可能失败，回退直接覆盖写
        if let Err(e2) = std::fs::write(path, &json) {
            eprintln!("[waf-session] persist write failed: rename={e}, write={e2}");
        }
        let _ = std::fs::remove_file(&tmp);
    }
}

/// 应用启动时初始化持久化文件路径并加载历史有效验证会话。
pub fn init_persistence(config_dir: PathBuf) {
    let file_path = config_dir.join("waf_sessions.json");
    let now = now_unix_secs();
    let loaded: Option<PersistedStore> = std::fs::read(&file_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<PersistedStore>(&bytes).ok());

    if let Ok(mut guard) = state().write() {
        guard.persist_path = Some(file_path);
        if let Some(mut store) = loaded {
            store.version = STORE_VERSION;
            prune_expired(&mut store, now);
            eprintln!(
                "[waf-session] loaded {} cookies across {} verified hosts from disk",
                store.cookies.len(),
                store.hosts.len()
            );
            guard.store = store;
        }
    }
}

/// 查找匹配指定 host 的有效 `VerifiedHostMeta`（优先精确匹配，其次父域 / `www.` 互转匹配）。
fn find_host_meta<'a>(store: &'a PersistedStore, host: &str, now: i64) -> Option<&'a VerifiedHostMeta> {
    if let Some(exact) = store.hosts.get(host) {
        if exact.expires_at > now {
            return Some(exact);
        }
    }
    let bare = host.strip_prefix("www.").unwrap_or(host);
    let www = format!("www.{bare}");
    for candidate_key in [bare, www.as_str()] {
        if candidate_key != host {
            if let Some(m) = store.hosts.get(candidate_key) {
                if m.expires_at > now {
                    return Some(m);
                }
            }
        }
    }
    // 子域继承父域的验证 UA（例如在 madou.club 验证后访问 dash.madou.club）
    let mut best: Option<&VerifiedHostMeta> = None;
    for (k, meta) in &store.hosts {
        if meta.expires_at <= now {
            continue;
        }
        let k_bare = k.strip_prefix("www.").unwrap_or(k.as_str());
        if domain_matches(host, k_bare, false) {
            if best.map(|b| k.len() > b.host.len()).unwrap_or(true) {
                best = Some(meta);
            }
        }
    }
    best
}

fn collect_cookies_for_host_path(
    store: &PersistedStore,
    host: &str,
    path: &str,
    now: i64,
) -> Vec<(String, String)> {
    // 同名 Cookie 按 (path 更长优先 -> domain 更长优先 -> updated_at 更新优先) 去重
    let mut chosen: HashMap<String, (&StoredCookie, usize, usize, i64)> = HashMap::new();
    for c in &store.cookies {
        if c.expires_at <= now {
            continue;
        }
        if !domain_matches(host, &c.domain, c.host_only) {
            continue;
        }
        if !path_matches(path, &c.path) {
            continue;
        }
        let score = (c.path.len(), c.domain.len(), c.updated_at);
        match chosen.get(&c.name) {
            Some(&(_, p_len, d_len, upd)) if (p_len, d_len, upd) >= score => {}
            _ => {
                chosen.insert(c.name.clone(), (c, score.0, score.1, score.2));
            }
        }
    }
    let mut pairs: Vec<(String, String)> = chosen
        .into_values()
        .map(|(c, _, _, _)| (c.name.clone(), c.value.clone()))
        .collect();
    pairs.sort_by(|a, b| a.0.cmp(&b.0));
    pairs
}

/// 获取指定 host 根路径当前在会话罐中的 Cookie 快照（`name -> value`），供移动端验证前对比增量。
#[cfg(not(desktop))]
pub fn get_cookies_map_for_host(host: &str) -> HashMap<String, String> {
    let norm = normalize_host(host);
    if norm.is_empty() {
        return HashMap::new();
    }
    let now = now_unix_secs();
    let Ok(read) = state().read() else {
        return HashMap::new();
    };
    collect_cookies_for_host_path(&read.store, &norm, "/", now)
        .into_iter()
        .collect()
}

/// 取给定 URL 命中的所有有效验证 Cookie，拼成 `k1=v1; k2=v2`。
pub fn get_cookie_header_for_url(url: &str) -> Option<String> {
    let (host, path) = parse_url_host_and_path(url)?;
    let now = now_unix_secs();
    let read = state().read().ok()?;
    let pairs = collect_cookies_for_host_path(&read.store, &host, &path, now);
    if pairs.is_empty() {
        return None;
    }
    Some(
        pairs
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; "),
    )
}

/// 将会话罐中的验证 Cookie 与请求原有的 `Cookie` 头按字段名合并。
///
/// **覆盖策略**：同名 Cookie 以会话罐中手工验证得到的新值为准覆盖脚本旧值，
/// 脚本自有的非冲突 Cookie 原样保留。
pub fn merge_cookie_header(
    target_url: &str,
    headers: &HashMap<String, String>,
) -> Option<String> {
    let existing_raw = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("cookie"))
        .map(|(_, v)| v.as_str());

    let jar_pairs = parse_url_host_and_path(target_url).and_then(|(host, path)| {
        let now = now_unix_secs();
        let read = state().read().ok()?;
        let pairs = collect_cookies_for_host_path(&read.store, &host, &path, now);
        if pairs.is_empty() {
            None
        } else {
            Some(pairs)
        }
    });

    match (existing_raw, jar_pairs) {
        (None, None) => None,
        (Some(e), None) => {
            let trimmed = e.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        (None, Some(pairs)) => Some(
            pairs
                .into_iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("; "),
        ),
        (Some(existing), Some(pairs)) => {
            let mut order: Vec<String> = Vec::new();
            let mut map: HashMap<String, String> = HashMap::new();
            for part in existing.split(';') {
                let part = part.trim();
                if part.is_empty() {
                    continue;
                }
                if let Some((k, v)) = part.split_once('=') {
                    let key = k.trim().to_string();
                    if !key.is_empty() {
                        if !map.contains_key(&key) {
                            order.push(key.clone());
                        }
                        map.insert(key, v.trim().to_string());
                    }
                }
            }
            for (k, v) in pairs {
                if !map.contains_key(&k) {
                    order.push(k.clone());
                }
                map.insert(k, v);
            }
            if order.is_empty() {
                None
            } else {
                Some(
                    order
                        .into_iter()
                        .filter_map(|k| map.remove(&k).map(|v| format!("{k}={v}")))
                        .collect::<Vec<_>>()
                        .join("; "),
                )
            }
        }
    }
}

/// 若目标 URL 所属站点存在有效的人机验证会话，返回验证时锁定的 `User-Agent`。
pub fn verified_ua_for_url(url: &str) -> Option<String> {
    let (host, _) = parse_url_host_and_path(url)?;
    let now = now_unix_secs();
    let read = state().read().ok()?;
    find_host_meta(&read.store, &host, now).map(|m| m.verified_ua.clone())
}

/// 计算请求最终应发送的 `User-Agent`：已验证站点强制使用 `verified_ua`，否则使用调用方 UA 或 `fallback_ua`。
pub fn effective_ua_for_url(
    url: &str,
    caller_ua: Option<&str>,
    fallback_ua: &str,
) -> String {
    if let Some(v_ua) = verified_ua_for_url(url) {
        if !v_ua.is_empty() {
            return v_ua;
        }
    }
    caller_ua
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_ua)
        .to_string()
}

/// 目标 URL 是否属于已通过人机验证的受保护站点（且仍有有效 Cookie）。
/// 用于让 `script_http` / `dyproxy` 自动升级到 `reqwest` HTTP/2 浏览器请求栈。
pub fn is_verified_waf_host(url: &str) -> bool {
    let Some((host, path)) = parse_url_host_and_path(url) else {
        return false;
    };
    let now = now_unix_secs();
    let Ok(read) = state().read() else {
        return false;
    };
    find_host_meta(&read.store, &host, now).is_some()
        && !collect_cookies_for_host_path(&read.store, &host, &path, now).is_empty()
}

/// 判断目标 URL 对应站点是否在 `since_unix_ms` 之后刚刚完成过验证（供并发弹窗排队复用）。
pub fn host_verified_since(url: &str, since_unix_ms: i64) -> bool {
    let Some((host, path)) = parse_url_host_and_path(url) else {
        return false;
    };
    let now = now_unix_secs();
    let Ok(read) = state().read() else {
        return false;
    };
    let Some(meta) = find_host_meta(&read.store, &host, now) else {
        return false;
    };
    meta.verified_at_ms >= since_unix_ms
        && !collect_cookies_for_host_path(&read.store, &host, &path, now).is_empty()
}

/// 保存从验证窗口收割的完整会话成果（Cookie + 锁定 UA + 代理），并同步落盘。
pub fn store_harvested_session(
    target_hosts: &[String],
    cookies: Vec<StoredCookieInput>,
    verified_ua: &str,
    verified_proxy: Option<&str>,
) -> StoreSessionResult {
    let now = now_unix_secs();
    let now_ms = now_unix_ms();
    let default_exp = now + DEFAULT_SESSION_TTL_SECS;
    let max_exp = now + MAX_PERSIST_TTL_SECS;

    let Ok(mut guard) = state().write() else {
        return StoreSessionResult {
            stored_cookies: 0,
            got_definite_clearance: false,
        };
    };

    prune_expired(&mut guard.store, now);

    let mut stored_cookies = 0usize;
    let mut got_definite_clearance = false;
    let mut max_cookie_exp = default_exp;

    for input in cookies {
        if input.name.is_empty() {
            continue;
        }
        let raw_trimmed = input.raw_domain.trim();
        if raw_trimmed.is_empty() {
            continue;
        }
        let host_only = !raw_trimmed.starts_with('.');
        let domain = normalize_host(raw_trimmed);
        if domain.is_empty() {
            continue;
        }
        let path = if input.path.trim().is_empty() {
            "/".to_string()
        } else {
            input.path.trim().to_string()
        };

        let expires_at = match input.expires_at {
            Some(exp) if exp <= now => {
                // 服务端显式删除该 Cookie
                guard.store.cookies.retain(|c| {
                    !(c.name == input.name && c.domain == domain && c.path == path)
                });
                continue;
            }
            Some(exp) => exp.min(max_exp),
            None => default_exp,
        };

        if expires_at > max_cookie_exp {
            max_cookie_exp = expires_at;
        }
        if is_definite_pass_cookie(&input.name) && !input.value.is_empty() {
            got_definite_clearance = true;
        }

        let entry = StoredCookie {
            name: input.name,
            value: input.value,
            domain,
            host_only,
            path,
            expires_at,
            updated_at: now,
        };

        if let Some(existing) = guard.store.cookies.iter_mut().find(|c| {
            c.name == entry.name
                && c.domain == entry.domain
                && c.host_only == entry.host_only
                && c.path == entry.path
        }) {
            *existing = entry;
        } else {
            guard.store.cookies.push(entry);
        }
        stored_cookies += 1;
    }

    if stored_cookies > 0 {
        let proxy_clean = verified_proxy
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        for raw_host in target_hosts {
            let host = normalize_host(raw_host);
            if host.is_empty() {
                continue;
            }
            let prev_requires_wv = guard
                .store
                .hosts
                .get(&host)
                .map(|m| m.requires_webview)
                .unwrap_or(false);
            guard.store.hosts.insert(
                host.clone(),
                VerifiedHostMeta {
                    host,
                    verified_ua: verified_ua.to_string(),
                    verified_proxy: proxy_clean.clone(),
                    requires_webview: prev_requires_wv,
                    verified_at_ms: now_ms,
                    expires_at: max_cookie_exp,
                },
            );
        }
        if let Some(path) = guard.persist_path.clone() {
            let snapshot = guard.store.clone();
            persist_snapshot_to_disk(&path, &snapshot);
        }
    }

    StoreSessionResult {
        stored_cookies,
        got_definite_clearance,
    }
}

/// 判断目标 URL 是否需要直接走已过盾的同源 WebView 浏览器网络栈（针对 WEDOS.protection / 强 JA4 站点）。
pub fn requires_webview_transport(url: &str) -> bool {
    let Some((host, _)) = parse_url_host_and_path(url) else {
        return false;
    };
    let now = now_unix_secs();
    let Ok(read) = state().read() else {
        return false;
    };
    find_host_meta(&read.store, &host, now)
        .map(|m| m.requires_webview)
        .unwrap_or(false)
}

/// 标记目标站点需要走同源 WebView 传输（当携带 Cookie + 锁定 UA 走 reqwest 仍被 TLS 指纹拦截时触发）。
pub fn mark_requires_webview_transport(url_or_host: &str) {
    let Some(host) = extract_host(url_or_host) else {
        return;
    };
    let bare = host.strip_prefix("www.").unwrap_or(&host).to_string();
    let now = now_unix_secs();
    let Ok(mut guard) = state().write() else {
        return;
    };
    let mut changed = false;
    for (k, meta) in guard.store.hosts.iter_mut() {
        let k_bare = k.strip_prefix("www.").unwrap_or(k.as_str());
        if (k == &host || k_bare == bare || domain_matches(&host, k_bare, false))
            && meta.expires_at > now
            && !meta.requires_webview
        {
            meta.requires_webview = true;
            changed = true;
        }
    }
    if !changed {
        // 即便之前尚未建 meta，也补一条默认 24h 的记录确保后续请求走 WebView
        guard.store.hosts.insert(
            host.clone(),
            VerifiedHostMeta {
                host,
                verified_ua: String::new(),
                verified_proxy: None,
                requires_webview: true,
                verified_at_ms: now_unix_ms(),
                expires_at: now + DEFAULT_SESSION_TTL_SECS,
            },
        );
        changed = true;
    }
    if changed {
        if let Some(path) = guard.persist_path.clone() {
            let snapshot = guard.store.clone();
            persist_snapshot_to_disk(&path, &snapshot);
        }
    }
}

/// 清除指定 URL 或 host 关联的验证会话（用于 `force` 重新验证或验证取消回滚）。
pub fn clear_session_for_url_or_host(url_or_host: &str) {
    let Some(host) = extract_host(url_or_host) else {
        return;
    };
    let bare = host.strip_prefix("www.").unwrap_or(&host).to_string();
    let Ok(mut guard) = state().write() else {
        return;
    };
    let before_cookies = guard.store.cookies.len();
    let before_hosts = guard.store.hosts.len();

    let mut affected_hosts = vec![host.clone(), bare.clone()];
    guard.store.hosts.retain(|k, _| {
        let k_bare = k.strip_prefix("www.").unwrap_or(k.as_str());
        let related = k == &host
            || k_bare == bare
            || domain_matches(&host, k_bare, false)
            || domain_matches(k_bare, &bare, false);
        if related {
            affected_hosts.push(k.clone());
            affected_hosts.push(k_bare.to_string());
        }
        !related
    });
    guard
        .store
        .cookies
        .retain(|c| !cookie_domain_relates_to_hosts(&c.domain, &affected_hosts));

    if (guard.store.cookies.len() != before_cookies || guard.store.hosts.len() != before_hosts)
        && guard.persist_path.is_some()
    {
        if let Some(path) = guard.persist_path.clone() {
            let snapshot = guard.store.clone();
            persist_snapshot_to_disk(&path, &snapshot);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domain_and_cookie_override_work_across_subdomains() {
        let dir = tempfile::tempdir().expect("tempdir");
        init_persistence(dir.path().to_path_buf());
        clear_session_for_url_or_host("example.com");

        let ua = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36";
        let res = store_harvested_session(
            &["www.example.com".to_string()],
            vec![
                StoredCookieInput {
                    name: "sl-session".to_string(),
                    value: "verified_sl_123".to_string(),
                    raw_domain: ".example.com".to_string(),
                    path: "/".to_string(),
                    expires_at: None,
                },
                StoredCookieInput {
                    name: "host_token".to_string(),
                    value: "www_only".to_string(),
                    raw_domain: "www.example.com".to_string(),
                    path: "/".to_string(),
                    expires_at: None,
                },
            ],
            ua,
            Some("http://127.0.0.1:7890"),
        );
        assert_eq!(res.stored_cookies, 2);

        // 父域 `.example.com` Cookie 与锁定 UA 能自动带给子域 api.example.com，但 host-only 不会泄露给子域
        let api_cookie = get_cookie_header_for_url("https://api.example.com/v1/list")
            .expect("subdomain should inherit parent cookie");
        assert_eq!(api_cookie, "sl-session=verified_sl_123");
        assert_eq!(
            verified_ua_for_url("https://api.example.com/v1/list").as_deref(),
            Some(ua)
        );
        assert!(is_verified_waf_host("https://api.example.com/v1/list"));

        // www 精确匹配同时携带两个 Cookie，且覆盖请求头里的过期同名字段
        let mut req_headers = HashMap::new();
        req_headers.insert(
            "Cookie".to_string(),
            "sl-session=stale_old; custom_lang=zh".to_string(),
        );
        let merged = merge_cookie_header("https://www.example.com/vod", &req_headers)
            .expect("merged cookie");
        assert_eq!(
            merged,
            "sl-session=verified_sl_123; custom_lang=zh; host_token=www_only"
        );

        // 不相关后缀域名绝不误匹配
        assert!(get_cookie_header_for_url("https://badexample.com/").is_none());

        // WebView 传输模式标记跨子域继承与持久化
        assert!(!requires_webview_transport("https://api.example.com/v1/list"));
        mark_requires_webview_transport("https://www.example.com/");
        assert!(requires_webview_transport("https://api.example.com/v1/list"));

        // 磁盘持久化验证
        assert!(dir.path().join("waf_sessions.json").exists());

        // 清理后会话移除
        clear_session_for_url_or_host("https://api.example.com/v1/list");
        assert!(get_cookie_header_for_url("https://www.example.com/").is_none());
        assert!(!is_verified_waf_host("https://www.example.com/"));
    }
}
