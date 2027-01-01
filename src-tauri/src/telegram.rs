use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TelegramConfig {
    pub api_id: i32,
    pub phone: String,
    pub port: u16,
    pub service_token: String,
    pub include_private: bool,
    pub include_noforwards: bool,
    pub include_groups: bool,
    /// 每个频道首次/单次最多扫描的视频条数（0 = 不限制）
    pub max_videos_per_channel: u32,
    /// 为空表示聚合全部符合过滤条件的已加入频道；非空则仅聚合白名单中的频道 ID
    pub selected_channel_ids: Vec<i64>,
}

impl Default for TelegramConfig {
    fn default() -> Self {
        Self {
            api_id: 0,
            phone: String::new(),
            port: 8787,
            service_token: String::new(),
            include_private: true,
            include_noforwards: true,
            include_groups: false,
            max_videos_per_channel: 500,
            selected_channel_ids: Vec::new(),
        }
    }
}

#[derive(Clone, Default, Deserialize)]
pub struct TelegramConfigPatch {
    pub port: Option<u16>,
    pub include_private: Option<bool>,
    pub include_noforwards: Option<bool>,
    pub include_groups: Option<bool>,
    pub max_videos_per_channel: Option<u32>,
    pub selected_channel_ids: Option<Vec<i64>>,
}

#[derive(Clone, Serialize)]
pub struct TelegramStatusPayload {
    pub authorized: bool,
    /// "setup" | "code" | "password" | "ready"
    pub step: String,
    pub account_name: Option<String>,
    pub password_hint: Option<String>,
    pub message: String,
    pub service_running: bool,
    pub service_url: String,
    pub service_port: u16,
    pub service_token: String,
    pub active_proxy: Option<String>,
    pub syncing: bool,
    pub sync_progress: String,
    pub indexed_channels: usize,
    pub indexed_videos: usize,
    pub last_sync_at: Option<i64>,
    pub config: TelegramConfig,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct TelegramDialogChannel {
    pub channel_id: i64,
    pub title: String,
    pub username: Option<String>,
    pub is_private: bool,
    pub is_group: bool,
    pub noforwards: bool,
    pub video_count: i64,
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod session;

#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod desktop {
    use super::{
        TelegramConfig, TelegramConfigPatch, TelegramDialogChannel, TelegramStatusPayload,
    };
    use std::collections::{HashMap, HashSet};
    use std::convert::Infallible;
    use std::net::Ipv4Addr;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
    use bytes::Bytes;
    use grammers_client::client::{LoginToken, PasswordToken};
    use grammers_client::media::{Document as TgDocument, Media};
    use grammers_client::peer::Peer;
    use grammers_client::{Client, InvocationError, SenderPool, SignInError};
    use grammers_session::types::{PeerAuth, PeerId, PeerRef};
    use http_body_util::{combinators::BoxBody, BodyExt, Full, StreamBody};
    use futures_util::{stream, StreamExt};
    use hmac::{Hmac, Mac};
    use hyper::body::{Frame, Incoming};
    use hyper::server::conn::http1;
    use hyper::service::service_fn;
    use hyper::{Method, Request, Response, StatusCode};
    use hyper_util::rt::TokioIo;
    use serde::Serialize;
    use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
    use sqlx::{QueryBuilder, Row, Sqlite, SqlitePool};
    use tauri::{AppHandle, Manager, State};
    use tokio::net::TcpListener;
    use tokio::sync::{mpsc, watch, Mutex, RwLock};
    use tokio_stream::wrappers::ReceiverStream;

    use super::session::{ParsedProxy, SqliteSession};

    const PAGE_SIZE: i64 = 24;
    const DOC_CACHE_TTL: Duration = Duration::from_secs(15 * 60);
    const DOC_CACHE_MAX: usize = 128;
    const AUTO_SYNC_INTERVAL: Duration = Duration::from_secs(15 * 60);

    struct TelegramRuntime {
        client: Client,
        session: Arc<SqliteSession>,
        handle: grammers_client::sender::SenderPoolFatHandle,
        _runner: tauri::async_runtime::JoinHandle<()>,
        proxy_used: Option<String>,
        account_name: Option<String>,
    }

    struct HttpServerHandle {
        port: u16,
        shutdown: watch::Sender<bool>,
    }

    #[derive(Clone)]
    struct CachedDoc {
        doc: TgDocument,
        total_size: u64,
        mime_type: String,
        cached_at: Instant,
    }

    pub struct TelegramState {
        init_lock: Mutex<bool>,
        config: RwLock<TelegramConfig>,
        connection_lock: Mutex<()>,
        app_proxy_hint: RwLock<Option<String>>,
        db: RwLock<Option<SqlitePool>>,
        runtime: Mutex<Option<TelegramRuntime>>,
        login_token: Mutex<Option<LoginToken>>,
        password_token: Mutex<Option<PasswordToken>>,
        password_hint: RwLock<Option<String>>,
        server: Mutex<Option<HttpServerHandle>>,
        server_error: RwLock<Option<String>>,
        thumb_slots: tokio::sync::Semaphore,
        doc_cache: Mutex<HashMap<(i64, i32), CachedDoc>>,
        syncing: AtomicBool,
        sync_progress: RwLock<String>,
        last_sync_at: RwLock<Option<i64>>,
        last_message: RwLock<String>,
        bg_loop_started: AtomicBool,
    }

    impl Default for TelegramState {
        fn default() -> Self {
            Self {
                init_lock: Mutex::new(false),
                config: RwLock::new(TelegramConfig::default()),
                connection_lock: Mutex::new(()),
                app_proxy_hint: RwLock::new(None),
                db: RwLock::new(None),
                runtime: Mutex::new(None),
                login_token: Mutex::new(None),
                password_token: Mutex::new(None),
                password_hint: RwLock::new(None),
                server: Mutex::new(None),
                server_error: RwLock::new(None),
                thumb_slots: tokio::sync::Semaphore::new(3),
                doc_cache: Mutex::new(HashMap::new()),
                syncing: AtomicBool::new(false),
                sync_progress: RwLock::new(String::new()),
                last_sync_at: RwLock::new(None),
                last_message: RwLock::new(String::new()),
                bg_loop_started: AtomicBool::new(false),
            }
        }
    }

    fn now_ms() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }

    fn app_data_dir(app: &AppHandle) -> Result<PathBuf, String> {
        let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        Ok(dir)
    }

    fn session_path(data_dir: &Path) -> PathBuf {
        data_dir.join("telegram.session")
    }

    fn config_path(data_dir: &Path) -> PathBuf {
        data_dir.join("telegram-config.json")
    }

    fn index_db_path(data_dir: &Path) -> PathBuf {
        data_dir.join("telegram-videos.sqlite3")
    }

    fn valid_service_token(token: &str) -> bool {
        (32..=128).contains(&token.len())
            && token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    }

    async fn generate_service_token(pool: &SqlitePool) -> Result<String, String> {
        let bytes: Vec<u8> = sqlx::query_scalar("SELECT randomblob(32)")
            .fetch_one(pool)
            .await
            .map_err(|e| format!("生成服务令牌失败: {e}"))?;
        Ok(URL_SAFE_NO_PAD.encode(&bytes))
    }

    async fn open_index_pool(path: &Path) -> Result<SqlitePool, String> {
        let opts = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(10));
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(opts)
            .await
            .map_err(|e| format!("打开 Telegram 索引数据库失败: {e}"))?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS channels (
                channel_id INTEGER PRIMARY KEY NOT NULL,
                title TEXT NOT NULL,
                username TEXT,
                access_hash INTEGER,
                is_group INTEGER NOT NULL DEFAULT 0,
                is_private INTEGER NOT NULL DEFAULT 0,
                noforwards INTEGER NOT NULL DEFAULT 0,
                latest_msg_id INTEGER NOT NULL DEFAULT 0,
                video_count INTEGER NOT NULL DEFAULT 0,
                updated_at INTEGER NOT NULL DEFAULT 0
            )",
        )
        .execute(&pool)
        .await
        .map_err(|e| e.to_string())?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS videos (
                channel_id INTEGER NOT NULL,
                message_id INTEGER NOT NULL,
                channel TEXT NOT NULL,
                title TEXT NOT NULL,
                posted_at TEXT NOT NULL,
                size INTEGER NOT NULL DEFAULT 0,
                mime_type TEXT NOT NULL DEFAULT 'video/mp4',
                duration INTEGER,
                PRIMARY KEY (channel_id, message_id)
            )",
        )
        .execute(&pool)
        .await
        .map_err(|e| e.to_string())?;

        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_videos_recent
             ON videos(posted_at DESC, channel_id DESC, message_id DESC)",
        )
        .execute(&pool)
        .await
        .map_err(|e| e.to_string())?;

        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_videos_channel
             ON videos(channel_id, posted_at DESC, message_id DESC)",
        )
        .execute(&pool)
        .await
        .map_err(|e| e.to_string())?;

        sqlx::query(
            "CREATE TABLE IF NOT EXISTS meta (
                key TEXT PRIMARY KEY NOT NULL,
                value TEXT NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .map_err(|e| e.to_string())?;

        Ok(pool)
    }

    fn save_config_file(data_dir: &Path, cfg: &TelegramConfig) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(cfg).map_err(|e| e.to_string())?;
        std::fs::write(config_path(data_dir), bytes).map_err(|e| e.to_string())
    }

    async fn ensure_initialized(app: &AppHandle) -> Result<(), String> {
        let state = app.state::<TelegramState>();
        let mut init_guard = state.init_lock.lock().await;
        if *init_guard {
            return Ok(());
        }

        let data_dir = app_data_dir(app)?;
        let pool = open_index_pool(&index_db_path(&data_dir)).await?;

        let mut cfg: TelegramConfig = std::fs::read(config_path(&data_dir))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();

        if cfg.port < 1024 {
            cfg.port = 8787;
        }
        if !valid_service_token(&cfg.service_token) {
            cfg.service_token = generate_service_token(&pool).await?;
            let _ = save_config_file(&data_dir, &cfg);
        }

        if let Ok(Some(ts_str)) =
            sqlx::query_scalar::<_, String>("SELECT value FROM meta WHERE key = 'last_sync_at'")
                .fetch_optional(&pool)
                .await
        {
            if let Ok(ts) = ts_str.parse::<i64>() {
                *state.last_sync_at.write().await = Some(ts);
            }
        }

        *state.config.write().await = cfg.clone();
        *state.db.write().await = Some(pool);
        *init_guard = true;
        drop(init_guard);

        let _ = ensure_http_server(app, cfg.port).await;
        ensure_background_sync_loop(app.clone());
        Ok(())
    }

    pub fn auto_start(app: AppHandle) {
        tauri::async_runtime::spawn(async move {
            if let Err(e) = ensure_initialized(&app).await {
                eprintln!("[telegram] auto_start init failed: {e}");
                return;
            }
        });
    }

    pub async fn apply_proxy(app: AppHandle, proxy: Option<String>) -> Result<(), String> {
        ensure_initialized(&app).await?;
        let state = app.state::<TelegramState>();
        let _guard = state.connection_lock.lock().await;
        if let Some(p) = &proxy {
            ParsedProxy::parse(p)?;
        }
        *state.app_proxy_hint.write().await = proxy.clone();
        if state.login_token.lock().await.is_some() || state.password_token.lock().await.is_some() {
            return Ok(());
        }
        if state.runtime.lock().await.as_ref().is_some_and(|rt| rt.proxy_used != proxy) {
            shutdown_runtime(&state).await;
        }
        restore_session(&app).await.map(|_| ())
    }

    async fn try_auto_restore_session(app: &AppHandle) -> Result<bool, String> {
        let state = app.state::<TelegramState>();
        let _guard = state.connection_lock.lock().await;
        restore_session(app).await
    }

    async fn restore_session(app: &AppHandle) -> Result<bool, String> {
        let state = app.state::<TelegramState>();
        {
            let guard = state.runtime.lock().await;
            if guard.is_some() {
                return Ok(true);
            }
        }
        if state.login_token.lock().await.is_some() || state.password_token.lock().await.is_some()
        {
            return Ok(false);
        }
        let cfg = state.config.read().await.clone();
        let data_dir = app_data_dir(app)?;
        let sess_file = session_path(&data_dir);
        if cfg.api_id <= 0 || !sess_file.is_file() {
            return Ok(false);
        }

        let proxy_raw = state.app_proxy_hint.read().await.clone();
        let parsed_proxy = match proxy_raw.as_deref() {
            Some(p) => ParsedProxy::parse(p)?,
            None => None,
        };
        let session = Arc::new(
            SqliteSession::open(&sess_file, parsed_proxy)
                .await
                .map_err(|e| e.to_string())?,
        );
        let SenderPool { runner, handle, .. } = SenderPool::new(Arc::clone(&session), cfg.api_id);
        let client = Client::new(handle.clone());
        let runner_handle = tauri::async_runtime::spawn(runner.run());

        match tokio::time::timeout(Duration::from_secs(15), client.is_authorized()).await {
            Ok(Ok(true)) => {
                let account_name = fetch_account_label(&client).await;
                let rt = TelegramRuntime {
                    client,
                    session,
                    handle,
                    _runner: runner_handle,
                    proxy_used: proxy_raw,
                    account_name,
                };
                *state.runtime.lock().await = Some(rt);
                *state.last_message.write().await = "已自动恢复本机 Telegram 会话".into();
                Ok(true)
            }
            Ok(Ok(false)) => {
                session.shutdown_tunnels();
                handle.quit();
                let _ = runner_handle.await;
                Ok(false)
            }
            Ok(Err(e)) => {
                session.shutdown_tunnels();
                handle.quit();
                let _ = runner_handle.await;
                Err(format!("恢复 Telegram 会话失败: {e}"))
            }
            Err(_) => {
                session.shutdown_tunnels();
                handle.quit();
                let _ = runner_handle.await;
                Err("连接 Telegram 超时，请检查代理设置".into())
            }
        }
    }

    async fn fetch_account_label(client: &Client) -> Option<String> {
        let user = tokio::time::timeout(Duration::from_secs(8), client.get_me())
            .await
            .ok()?
            .ok()?;
        let full = user.full_name();
        match (full.trim().is_empty(), user.username()) {
            (false, Some(u)) => Some(format!("{full} (@{u})")),
            (false, None) => Some(full),
            (true, Some(u)) => Some(format!("@{u}")),
            (true, None) => Some(format!("UID {}", user.id().bare_id_unchecked())),
        }
    }

    async fn shutdown_runtime(state: &TelegramState) {
        if let Some(rt) = state.runtime.lock().await.take() {
            rt.session.shutdown_tunnels();
            rt.handle.quit();
            let _ = rt._runner.await;
        }
    }

    fn ensure_background_sync_loop(app: AppHandle) {
        let state = app.state::<TelegramState>();
        if state
            .bg_loop_started
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::time::sleep(AUTO_SYNC_INTERVAL).await;
                let has_rt = {
                    let st = app.state::<TelegramState>();
                    let has_login = st.login_token.lock().await.is_some()
                        || st.password_token.lock().await.is_some();
                    if has_login {
                        false
                    } else {
                        st.runtime.lock().await.is_some()
                    }
                };
                if has_rt {
                    let _ = run_sync_inner(&app, false).await;
                }
            }
        });
    }

    async fn index_counts(pool: &SqlitePool, selected_ids: &[i64]) -> (usize, usize) {
        let mut qb_ch =
            QueryBuilder::<Sqlite>::new("SELECT COUNT(DISTINCT channel_id) FROM videos");
        let mut qb_vid = QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM videos");
        if !selected_ids.is_empty() {
            for qb in [&mut qb_ch, &mut qb_vid] {
                qb.push(" WHERE channel_id IN (");
                let mut sep = qb.separated(", ");
                for id in selected_ids {
                    sep.push_bind(*id);
                }
                sep.push_unseparated(")");
            }
        }
        let ch: i64 = qb_ch
            .build_query_scalar()
            .fetch_one(pool)
            .await
            .unwrap_or(0);
        let vid: i64 = qb_vid
            .build_query_scalar()
            .fetch_one(pool)
            .await
            .unwrap_or(0);
        (ch.max(0) as usize, vid.max(0) as usize)
    }

    async fn snapshot_status(
        app: &AppHandle,
        override_msg: Option<String>,
    ) -> Result<TelegramStatusPayload, String> {
        ensure_initialized(app).await?;
        let state = app.state::<TelegramState>();
        let cfg = state.config.read().await.clone();
        let has_code = state.login_token.lock().await.is_some();
        let has_pw = state.password_token.lock().await.is_some();
        let (authorized, account_name, active_proxy) = {
            let guard = state.runtime.lock().await;
            if let Some(ref rt) = *guard {
                if !has_code && !has_pw {
                    (true, rt.account_name.clone(), rt.proxy_used.clone())
                } else {
                    (false, None, rt.proxy_used.clone())
                }
            } else {
                (false, None, state.app_proxy_hint.read().await.clone())
            }
        };

        let step = if authorized {
            "ready"
        } else if has_pw {
            "password"
        } else if has_code {
            "code"
        } else {
            "setup"
        }
        .to_string();

        let (service_running, service_port) = {
            let srv = state.server.lock().await;
            match *srv {
                Some(ref s) => (true, s.port),
                None => (false, cfg.port),
            }
        };

        let (indexed_channels, indexed_videos) = {
            let db_guard = state.db.read().await;
            if let Some(ref pool) = *db_guard {
                index_counts(pool, &cfg.selected_channel_ids).await
            } else {
                (0, 0)
            }
        };

        let syncing = state.syncing.load(Ordering::Relaxed);
        let sync_progress = state.sync_progress.read().await.clone();
        let last_sync_at = *state.last_sync_at.read().await;
        let password_hint = state.password_hint.read().await.clone();

        let message = if let Some(m) = override_msg {
            *state.last_message.write().await = m.clone();
            m
        } else if let Some(err) = state.server_error.read().await.clone() {
            err
        } else {
            state.last_message.read().await.clone()
        };

        Ok(TelegramStatusPayload {
            authorized,
            step,
            account_name,
            password_hint,
            message,
            service_running,
            service_url: format!("http://127.0.0.1:{service_port}"),
            service_port,
            service_token: cfg.service_token.clone(),
            active_proxy,
            syncing,
            sync_progress,
            indexed_channels,
            indexed_videos,
            last_sync_at,
            config: cfg,
        })
    }

    /* ───────────────────── Local hyper HTTP API (127.0.0.1:{port}) ───────────────────── */

    type BoxedBody = BoxBody<Bytes, std::io::Error>;

    fn boxed_full(bytes: impl Into<Bytes>) -> BoxedBody {
        Full::new(bytes.into())
            .map_err(|never: Infallible| match never {})
            .boxed()
    }

    fn json_response<T: Serialize>(status: StatusCode, payload: &T) -> Response<BoxedBody> {
        let body = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
        Response::builder()
            .status(status)
            .header("Content-Type", "application/json; charset=utf-8")
            .header("Cache-Control", "private, no-store")
            .body(boxed_full(body))
            .unwrap()
    }

    fn text_response(status: StatusCode, msg: &str) -> Response<BoxedBody> {
        Response::builder()
            .status(status)
            .header("Content-Type", "text/plain; charset=utf-8")
            .header("Cache-Control", "private, no-store")
            .body(boxed_full(msg.as_bytes().to_vec()))
            .unwrap()
    }

    fn ct_eq(a: &[u8], b: &[u8]) -> bool {
        if a.len() != b.len() {
            return false;
        }
        let mut diff = 0u8;
        for (x, y) in a.iter().zip(b.iter()) {
            diff |= x ^ y;
        }
        diff == 0
    }

    #[derive(Serialize)]
    struct ApiChannelRow {
        channel_id: i64,
        channel: String,
    }

    #[derive(Clone, Serialize)]
    struct ApiVideoRow {
        channel_id: i64,
        message_id: i32,
        channel: String,
        title: String,
        posted_at: String,
        thumb_path: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        stream_path: Option<String>,
    }

    #[derive(Serialize)]
    struct ApiVideoList {
        page: i64,
        has_more: bool,
        videos: Vec<ApiVideoRow>,
    }

    async fn query_api_channels(
        pool: &SqlitePool,
        selected_ids: &[i64],
    ) -> Result<Vec<ApiChannelRow>, sqlx::Error> {
        // Selected channels remain visible while their first sync runs.
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT channel_id, MAX(channel) AS channel FROM (SELECT channel_id, channel FROM videos",
        );
        if !selected_ids.is_empty() {
            qb.push(" UNION ALL SELECT channel_id, title AS channel FROM channels");
        }
        qb.push(")");
        if !selected_ids.is_empty() {
            qb.push(" WHERE channel_id IN (");
            let mut sep = qb.separated(", ");
            for id in selected_ids {
                sep.push_bind(*id);
            }
            sep.push_unseparated(")");
        }
        qb.push(" GROUP BY channel_id ORDER BY channel ASC");
        let rows = qb.build().fetch_all(pool).await?;
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                Some(ApiChannelRow {
                    channel_id: r.try_get("channel_id").ok()?,
                    channel: r.try_get("channel").ok()?,
                })
            })
            .collect())
    }

    async fn query_api_videos(
        pool: &SqlitePool,
        keyword: &str,
        page: i64,
        channel_id: Option<i64>,
        selected_ids: &[i64],
    ) -> Result<ApiVideoList, sqlx::Error> {
        let escaped = keyword
            .trim()
            .replace('!', "!!")
            .replace('%', "!%")
            .replace('_', "!_");
        let needle = format!("%{escaped}%");
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT channel_id, message_id, channel, title, posted_at FROM videos WHERE (title LIKE ",
        );
        qb.push_bind(&needle)
            .push(" ESCAPE '!' OR channel LIKE ")
            .push_bind(&needle)
            .push(" ESCAPE '!')");
        if let Some(cid) = channel_id {
            qb.push(" AND channel_id = ").push_bind(cid);
        }
        if !selected_ids.is_empty() {
            qb.push(" AND channel_id IN (");
            let mut sep = qb.separated(", ");
            for id in selected_ids {
                sep.push_bind(*id);
            }
            sep.push_unseparated(")");
        }
        qb.push(" ORDER BY posted_at DESC, channel_id DESC, message_id DESC LIMIT ")
            .push_bind(PAGE_SIZE + 1)
            .push(" OFFSET ")
            .push_bind((page - 1) * PAGE_SIZE);

        let rows = qb.build().fetch_all(pool).await?;
        let has_more = (rows.len() as i64) > PAGE_SIZE;
        let videos = rows
            .into_iter()
            .take(PAGE_SIZE as usize)
            .filter_map(|r| {
                Some(ApiVideoRow {
                    channel_id: r.try_get("channel_id").ok()?,
                    message_id: r.try_get("message_id").ok()?,
                    channel: r.try_get("channel").ok()?,
                    title: r.try_get("title").ok()?,
                    thumb_path: String::new(),
                    stream_path: None,
                    posted_at: r.try_get("posted_at").ok()?,
                })
            })
            .collect();
        Ok(ApiVideoList {
            page,
            has_more,
            videos,
        })
    }

    async fn query_api_detail(
        pool: &SqlitePool,
        channel_id: i64,
        message_id: i32,
        selected_ids: &[i64],
    ) -> Result<Option<ApiVideoRow>, sqlx::Error> {
        if !selected_ids.is_empty() && !selected_ids.contains(&channel_id) {
            return Ok(None);
        }
        let row = sqlx::query(
            "SELECT channel_id, message_id, channel, title, posted_at
             FROM videos WHERE channel_id = ? AND message_id = ?",
        )
        .bind(channel_id)
        .bind(message_id)
        .fetch_optional(pool)
        .await?;
        Ok(row.and_then(|r| {
            Some(ApiVideoRow {
                channel_id: r.try_get("channel_id").ok()?,
                message_id: r.try_get("message_id").ok()?,
                channel: r.try_get("channel").ok()?,
                title: r.try_get("title").ok()?,
                thumb_path: String::new(),
                stream_path: None,
                posted_at: r.try_get("posted_at").ok()?,
            })
        }))
    }

    fn parse_item_key(key: &str) -> Option<(i64, i32)> {
        let (cid_str, mid_str) = key.split_once(':')?;
        if cid_str.is_empty()
            || cid_str.len() > 18
            || cid_str.starts_with('0')
            || !cid_str.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        if mid_str.is_empty()
            || mid_str.len() > 10
            || mid_str.starts_with('0')
            || !mid_str.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let cid = cid_str.parse::<i64>().ok().filter(|&v| v > 0)?;
        let mid = mid_str.parse::<i32>().ok().filter(|&v| v > 0)?;
        Some((cid, mid))
    }

    async fn ensure_http_server(app: &AppHandle, port: u16) -> Result<(), String> {
        let state = app.state::<TelegramState>();
        let mut srv_guard = state.server.lock().await;
        if let Some(ref existing) = *srv_guard {
            if existing.port == port {
                return Ok(());
            }
        }
        if let Some(old) = srv_guard.take() {
            let _ = old.shutdown.send(true);
        }

        let std_listener = match std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
            Ok(l) => l,
            Err(e) => {
                let msg = format!("本机端口 127.0.0.1:{port} 绑定失败: {e}");
                *state.server_error.write().await = Some(msg.clone());
                return Err(msg);
            }
        };
        if let Err(e) = std_listener.set_nonblocking(true) {
            let msg = format!("设置非阻塞监听失败: {e}");
            *state.server_error.write().await = Some(msg.clone());
            return Err(msg);
        }
        let bound_port = std_listener.local_addr().map(|a| a.port()).unwrap_or(port);
        *state.server_error.write().await = None;

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let app_for_loop = app.clone();

        tauri::async_runtime::spawn(async move {
            let Ok(listener) = TcpListener::from_std(std_listener) else {
                return;
            };
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else {
                            continue;
                        };
                        let app_conn = app_for_loop.clone();
                        let io = TokioIo::new(stream);
                        tauri::async_runtime::spawn(async move {
                            let svc = service_fn(move |req| {
                                let h = app_conn.clone();
                                async move {
                                    Ok::<_, Infallible>(handle_http_request(h, req).await)
                                }
                            });
                            let _ = http1::Builder::new()
                                .keep_alive(true)
                                .serve_connection(io, svc)
                                .await;
                        });
                    }
                }
            }
        });

        *srv_guard = Some(HttpServerHandle {
            port: bound_port,
            shutdown: shutdown_tx,
        });
        Ok(())
    }

    // Browser media elements cannot send the API bearer. Scope each ticket to
    // one resource; changing the service token invalidates all tickets.
    fn media_tag(token: &str, path: &str, expires: i64) -> String {
        let mut mac = Hmac::<sha2::Sha256>::new_from_slice(token.as_bytes()).unwrap();
        mac.update(format!("{path}\n{expires}").as_bytes());
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    }

    fn sign_media(row: &mut ApiVideoRow, token: &str, detail: bool) {
        let key = format!("{}:{}", row.channel_id, row.message_id);
        let signed = |kind: &str, hours: i64| {
            let path = format!("/{kind}/{key}");
            let expires = (now_ms() / 3_600_000 + hours) * 3_600_000;
            let tag = media_tag(token, &path, expires);
            format!("{path}?ticket={expires}.{tag}")
        };
        row.thumb_path = signed("thumb", 24 * 7);
        row.stream_path = detail.then(|| signed("stream", 12));
    }

    fn valid_ticket(token: &str, path: &str, query: &str) -> bool {
        if !path.starts_with("/thumb/") && !path.starts_with("/stream/") {
            return false;
        }
        let Some((expires, tag)) = query.strip_prefix("ticket=").and_then(|q| q.split_once('.')) else {
            return false;
        };
        let Ok(expires) = expires.parse::<i64>() else { return false };
        expires > now_ms() && ct_eq(media_tag(token, path, expires).as_bytes(), tag.as_bytes())
    }

    async fn handle_http_request(app: AppHandle, req: Request<Incoming>) -> Response<BoxedBody> {
        let state = app.state::<TelegramState>();
        let cfg = state.config.read().await.clone();
        let expected = format!("Bearer {}", cfg.service_token);
        let auth_hdr = req
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if cfg.service_token.is_empty() || !(ct_eq(auth_hdr.as_bytes(), expected.as_bytes())
            || valid_ticket(&cfg.service_token, req.uri().path(), req.uri().query().unwrap_or(""))) {
            return text_response(StatusCode::UNAUTHORIZED, "Unauthorized");
        }

        let method = req.method().clone();
        if method != Method::GET && method != Method::HEAD {
            return text_response(StatusCode::METHOD_NOT_ALLOWED, "Method Not Allowed");
        }

        let Some(pool) = state.db.read().await.clone() else {
            return text_response(StatusCode::SERVICE_UNAVAILABLE, "Index DB unavailable");
        };

        let path = req.uri().path().to_string();
        if path == "/channels" {
            return match query_api_channels(&pool, &cfg.selected_channel_ids).await {
                Ok(rows) => json_response(StatusCode::OK, &rows),
                Err(_) => text_response(StatusCode::INTERNAL_SERVER_ERROR, "Query failed"),
            };
        }

        if path == "/videos" {
            let params: HashMap<String, String> =
                url::form_urlencoded::parse(req.uri().query().unwrap_or("").as_bytes())
                    .into_owned()
                    .collect();
            let page_str = params.get("page").map(String::as_str).unwrap_or("1");
            let Ok(page) = page_str.parse::<i64>() else {
                return text_response(StatusCode::BAD_REQUEST, "Invalid page");
            };
            if !(1..=1_000_000).contains(&page) {
                return text_response(StatusCode::BAD_REQUEST, "Page out of range");
            }
            let kw = params.get("q").map(String::as_str).unwrap_or("");
            if kw.len() > 256 {
                return text_response(StatusCode::BAD_REQUEST, "Keyword too long");
            }
            let cid = match params.get("channel").map(|s| s.trim()).filter(|s| !s.is_empty()) {
                None => None,
                Some(s) => match s.parse::<i64>() {
                    Ok(v) if v > 0 => Some(v),
                    _ => return text_response(StatusCode::BAD_REQUEST, "Invalid channel"),
                },
            };
            return match query_api_videos(&pool, kw, page, cid, &cfg.selected_channel_ids).await {
                Ok(mut data) => {
                    for row in &mut data.videos { sign_media(row, &cfg.service_token, false); }
                    json_response(StatusCode::OK, &data)
                }
                Err(_) => text_response(StatusCode::INTERNAL_SERVER_ERROR, "Search failed"),
            };
        }

        if let Some(key) = path.strip_prefix("/detail/") {
            let Some((cid, mid)) = parse_item_key(key) else {
                return text_response(StatusCode::NOT_FOUND, "Not Found");
            };
            return match query_api_detail(&pool, cid, mid, &cfg.selected_channel_ids).await {
                Ok(Some(mut row)) => {
                    sign_media(&mut row, &cfg.service_token, true);
                    json_response(StatusCode::OK, &row)
                }
                Ok(None) => text_response(StatusCode::NOT_FOUND, "Not Found"),
                Err(_) => text_response(StatusCode::INTERNAL_SERVER_ERROR, "Detail query failed"),
            };
        }

        if let Some(key) = path.strip_prefix("/stream/").or_else(|| path.strip_prefix("/thumb/")) {
            let Some((cid, mid)) = parse_item_key(key) else {
                return text_response(StatusCode::NOT_FOUND, "Not Found");
            };
            if !cfg.selected_channel_ids.is_empty() && !cfg.selected_channel_ids.contains(&cid) {
                return text_response(StatusCode::NOT_FOUND, "Not Found");
            }
            let range_hdr = if method == Method::HEAD {
                None
            } else {
                req.headers()
                    .get("range")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string)
            };
            return stream_video_http(&app, &pool, cid, mid, range_hdr.as_deref(), method == Method::HEAD, path.starts_with("/thumb/")).await;
        }

        text_response(StatusCode::NOT_FOUND, "Not Found")
    }

    async fn resolve_peer_ref_for_channel(
        client: &Client,
        pool: &SqlitePool,
        channel_id: i64,
    ) -> Result<PeerRef, String> {
        let row = sqlx::query("SELECT access_hash FROM channels WHERE channel_id = ?")
            .bind(channel_id)
            .fetch_optional(pool)
            .await
            .map_err(|e| e.to_string())?;
        if let Some(r) = row {
            if let Ok(Some(hash)) = r.try_get::<Option<i64>, _>("access_hash") {
                return Ok(PeerRef {
                    id: PeerId::channel_unchecked(channel_id),
                    auth: PeerAuth::from_hash(hash),
                });
            }
        }
        // Fallback: refresh dialogs once to populate access_hash in SQLite.
        let mut dialogs = client.iter_dialogs();
        while let Some(dialog) = dialogs.next().await.map_err(|e| e.to_string())? {
            if let Some(info) = extract_dialog_channel(dialog.peer()) {
                let _ = upsert_channel_meta(pool, &info).await;
                if info.channel_id == channel_id {
                    if let Some(hash) = info.access_hash {
                        return Ok(PeerRef {
                            id: PeerId::channel_unchecked(channel_id),
                            auth: PeerAuth::from_hash(hash),
                        });
                    }
                }
            }
        }
        Err("未在当前账号对话列表中找到该频道".into())
    }

    async fn fetch_fresh_video_doc(
        client: &Client,
        pool: &SqlitePool,
        channel_id: i64,
        message_id: i32,
    ) -> Result<CachedDoc, (StatusCode, &'static str)> {
        let peer_ref = resolve_peer_ref_for_channel(client, pool, channel_id)
            .await
            .map_err(|_| (StatusCode::FORBIDDEN, "Channel inaccessible"))?;
        let messages = client
            .get_messages_by_id(peer_ref, &[message_id])
            .await
            .map_err(|_| (StatusCode::BAD_GATEWAY, "Telegram message fetch failed"))?;
        let Some(Some(msg)) = messages.into_iter().next() else {
            return Err((StatusCode::NOT_FOUND, "Message missing"));
        };
        let Some((doc, size, mime)) = extract_video_document(&msg) else {
            return Err((StatusCode::NOT_FOUND, "Not a video document"));
        };
        Ok(CachedDoc {
            doc,
            total_size: size,
            mime_type: mime,
            cached_at: Instant::now(),
        })
    }

    async fn get_cached_or_fetch_doc(
        state: &TelegramState,
        client: &Client,
        pool: &SqlitePool,
        channel_id: i64,
        message_id: i32,
        force_refresh: bool,
    ) -> Result<CachedDoc, (StatusCode, &'static str)> {
        if !force_refresh {
            let guard = state.doc_cache.lock().await;
            if let Some(entry) = guard.get(&(channel_id, message_id)) {
                if entry.cached_at.elapsed() < DOC_CACHE_TTL {
                    return Ok(entry.clone());
                }
            }
        }
        let fresh = fetch_fresh_video_doc(client, pool, channel_id, message_id).await?;
        let mut guard = state.doc_cache.lock().await;
        if guard.len() >= DOC_CACHE_MAX {
            guard.retain(|_, v| v.cached_at.elapsed() < DOC_CACHE_TTL);
            if guard.len() >= DOC_CACHE_MAX {
                guard.clear();
            }
        }
        guard.insert((channel_id, message_id), fresh.clone());
        Ok(fresh)
    }

    fn is_file_reference_error(err: &InvocationError) -> bool {
        matches!(err, InvocationError::Rpc(rpc) if rpc.name.starts_with("FILE_REFERENCE_"))
    }

    async fn stream_video_http(
        app: &AppHandle,
        pool: &SqlitePool,
        channel_id: i64,
        message_id: i32,
        range_header: Option<&str>,
        head_only: bool,
        thumbnail: bool,
    ) -> Response<BoxedBody> {
        let exists: Option<i32> =
            sqlx::query_scalar("SELECT 1 FROM videos WHERE channel_id = ? AND message_id = ?")
                .bind(channel_id)
                .bind(message_id)
                .fetch_optional(pool)
                .await
                .ok()
                .flatten();
        if exists.is_none() {
            return text_response(StatusCode::NOT_FOUND, "Video not indexed");
        }

        let state = app.state::<TelegramState>();
        let client = {
            let guard = state.runtime.lock().await;
            guard.as_ref().map(|rt| rt.client.clone())
        };
        let client = match client {
            Some(c) => c,
            None => {
                if try_auto_restore_session(app).await.unwrap_or(false) {
                    let guard = state.runtime.lock().await;
                    match guard.as_ref() {
                        Some(rt) => rt.client.clone(),
                        None => {
                            return text_response(
                                StatusCode::SERVICE_UNAVAILABLE,
                                "Telegram disconnected",
                            )
                        }
                    }
                } else {
                    return text_response(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "Telegram session not connected",
                    );
                }
            }
        };

        let _permit = if thumbnail {
            Some(state.thumb_slots.acquire().await.unwrap())
        } else {
            None
        };
        let cached = match get_cached_or_fetch_doc(
            &state, &client, pool, channel_id, message_id, false,
        )
        .await
        {
            Ok(c) => c,
            Err((code, msg)) => return text_response(code, msg),
        };

        if thumbnail {
            let mut thumbs = cached.doc.thumbs();
            thumbs.sort_by_key(|t| std::cmp::Reverse(t.size()));
            for thumb in thumbs {
                if thumb.size() == 0 || thumb.size() > 512 * 1024 { continue; }
                let mut download = client.iter_download(&thumb).chunk_size(512 * 1024);
                let Ok(Ok(Some(bytes))) = tokio::time::timeout(Duration::from_secs(5), download.next()).await else {
                    continue;
                };
                let mime = if bytes.starts_with(&[0xff, 0xd8]) {
                    "image/jpeg"
                } else if bytes.get(8..12) == Some(b"WEBP") {
                    "image/webp"
                } else {
                    continue;
                };
                return Response::builder()
                    .header("Access-Control-Allow-Origin", "*")
                    .header("Content-Type", mime)
                    .header("Cache-Control", "private, max-age=3600")
                    .header("Content-Length", bytes.len())
                    .body(boxed_full(if head_only { Vec::new() } else { bytes })).unwrap();
            }
            return text_response(StatusCode::NOT_FOUND, "No thumbnail");
        }

        let total = cached.total_size;
        if total == 0 {
            return text_response(StatusCode::BAD_GATEWAY, "Empty video size");
        }

        let (start, end, partial) = match range_header {
            None => (0u64, total, false),
            Some(r) => match super::parse_byte_range(r, total) {
                Some((a, b)) => (a, b, true),
                None => {
                    return Response::builder()
                        .status(StatusCode::RANGE_NOT_SATISFIABLE)
                        .header("Content-Range", format!("bytes */{total}"))
                        .header("Cache-Control", "private, no-store")
                        .body(boxed_full(Vec::new()))
                        .unwrap();
                }
            },
        };

        let content_len = end - start;
        let mut builder = Response::builder()
            .status(if partial {
                StatusCode::PARTIAL_CONTENT
            } else {
                StatusCode::OK
            })
            .header("Access-Control-Allow-Origin", "*")
            .header("Content-Type", cached.mime_type.as_str())
            .header("Accept-Ranges", "bytes")
            .header("Content-Length", content_len.to_string())
            .header("Cache-Control", "private, no-store");
        if partial {
            builder = builder.header("Content-Range", format!("bytes {start}-{}/{total}", end - 1));
        }

        if head_only {
            return builder.body(boxed_full(Vec::new())).unwrap();
        }

        // Small ranges (e.g. MP4 moov tail probe) use 128 KiB chunks for fast response;
        // normal 1 MiB+ streaming slices use 512 KiB chunks (both strictly align to 1 MiB MTProto stripes).
        let chunk_size: u64 = if content_len >= 512 * 1024 {
            512 * 1024
        } else {
            128 * 1024
        };
        let aligned = (start / chunk_size) * chunk_size;
        let skip = (aligned / chunk_size) as i32;

        // Pull the first chunk before committing 200/206 headers so an expired file_reference
        // can be transparently refreshed once and real upstream failures return 502 cleanly.
        let mut doc = cached.doc;
        let mut dl = client
            .iter_download(&doc)
            .chunk_size(chunk_size as i32)
            .skip_chunks(skip);

        let first_chunk = match dl.next().await {
            Ok(c) => c,
            Err(err) if is_file_reference_error(&err) => {
                let refreshed = match get_cached_or_fetch_doc(
                    &state, &client, pool, channel_id, message_id, true,
                )
                .await
                {
                    Ok(c) => c,
                    Err((code, msg)) => return text_response(code, msg),
                };
                doc = refreshed.doc;
                dl = client
                    .iter_download(&doc)
                    .chunk_size(chunk_size as i32)
                    .skip_chunks(skip);
                match dl.next().await {
                    Ok(c) => c,
                    Err(_) => {
                        return text_response(StatusCode::BAD_GATEWAY, "Telegram download failed")
                    }
                }
            }
            Err(_) => return text_response(StatusCode::BAD_GATEWAY, "Telegram download failed"),
        };

        let Some(first_bytes) = first_chunk else {
            return text_response(StatusCode::BAD_GATEWAY, "Telegram returned empty stream");
        };

        let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(8);
        tauri::async_runtime::spawn(async move {
            // Ordered, bounded read-ahead. No file cache; seeking drops pending reads.
            let mut pending = stream::iter((aligned + chunk_size..end).step_by(chunk_size as usize))
                .map(|offset| {
                    let mut read = client.iter_download(&doc)
                        .chunk_size(chunk_size as i32)
                        .skip_chunks((offset / chunk_size) as i32);
                    async move { read.next().await }
                }).buffered(4);
            let mut pos = aligned;
            let mut current = Some(first_bytes);
            while pos < end {
                let bytes = match current.take() {
                    Some(b) => b,
                    None => match tokio::select! {
                        _ = tx.closed() => return,
                        result = pending.next() => result,
                    } {
                        Some(Ok(Some(b))) => b,
                        Some(Err(e)) => {
                            let _ = tx.send(Err(std::io::Error::other(e.to_string()))).await;
                            return;
                        }
                        _ => break,
                    },
                };
                if (bytes.len() as u64) < chunk_size.min(end - pos) { break; }
                let next_pos = pos + bytes.len() as u64;
                let slice_start = start.saturating_sub(pos).min(bytes.len() as u64) as usize;
                let slice_end = end.saturating_sub(pos).min(bytes.len() as u64) as usize;
                if slice_end > slice_start {
                    let frame = Frame::data(Bytes::from(bytes).slice(slice_start..slice_end));
                    if tx.send(Ok(frame)).await.is_err() {
                        // Downstream player closed connection (e.g. user swiped to next video).
                        return;
                    }
                }
                pos = next_pos;
            }
            if pos < end {
                let _ = tx
                    .send(Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "Telegram video stream truncated",
                    )))
                    .await;
            }
        });

        let stream_body = BodyExt::boxed(StreamBody::new(ReceiverStream::new(rx)));
        builder.body(stream_body).unwrap()
    }

    /* ───────────────────── Channel Discovery & Video Indexing ───────────────────── */

    struct DiscoveredChannel {
        channel_id: i64,
        title: String,
        username: Option<String>,
        access_hash: Option<i64>,
        is_group: bool,
        is_private: bool,
        noforwards: bool,
    }

    fn extract_dialog_channel(peer: &Peer) -> Option<DiscoveredChannel> {
        match peer {
            Peer::Channel(ch) => {
                if ch.raw.left {
                    return None;
                }
                let username = ch
                    .username()
                    .map(str::to_string)
                    .or_else(|| ch.usernames().first().map(|s| (*s).to_string()));
                let is_private = username.is_none();
                Some(DiscoveredChannel {
                    channel_id: ch.raw.id,
                    title: ch.title().to_string(),
                    username,
                    access_hash: ch.raw.access_hash,
                    is_group: false,
                    is_private,
                    noforwards: ch.raw.noforwards,
                })
            }
            Peer::Group(grp) => {
                let grammers_client::tl::enums::Chat::Channel(ref ch) = grp.raw else {
                    return None;
                };
                if ch.left {
                    return None;
                }
                let username = grp
                    .username()
                    .map(str::to_string)
                    .or_else(|| grp.usernames().first().map(|s| (*s).to_string()));
                let is_private = username.is_none();
                Some(DiscoveredChannel {
                    channel_id: ch.id,
                    title: ch.title.clone(),
                    username,
                    access_hash: ch.access_hash,
                    is_group: true,
                    is_private,
                    noforwards: ch.noforwards,
                })
            }
            _ => None,
        }
    }

    async fn upsert_channel_meta(
        pool: &SqlitePool,
        ch: &DiscoveredChannel,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO channels (channel_id, title, username, access_hash, is_group, is_private, noforwards, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(channel_id) DO UPDATE SET
                title = excluded.title,
                username = excluded.username,
                access_hash = COALESCE(excluded.access_hash, channels.access_hash),
                is_group = excluded.is_group,
                is_private = excluded.is_private,
                noforwards = excluded.noforwards,
                updated_at = excluded.updated_at",
        )
        .bind(ch.channel_id)
        .bind(&ch.title)
        .bind(&ch.username)
        .bind(ch.access_hash)
        .bind(i32::from(ch.is_group))
        .bind(i32::from(ch.is_private))
        .bind(i32::from(ch.noforwards))
        .bind(now_ms())
        .execute(pool)
        .await?;
        Ok(())
    }

    fn extract_video_document(
        msg: &grammers_client::message::Message,
    ) -> Option<(TgDocument, u64, String)> {
        if let grammers_client::tl::enums::Message::Message(ref raw_msg) = msg.raw {
            if raw_msg.ttl_period.is_some() {
                return None;
            }
            if let Some(grammers_client::tl::enums::MessageMedia::Document(ref md)) = raw_msg.media
            {
                if md.ttl_seconds.is_some() {
                    return None;
                }
            }
        }
        let Some(Media::Document(doc)) = msg.media() else {
            return None;
        };
        let Some(raw_doc) = doc.raw.document.as_ref() else {
            return None;
        };
        let grammers_client::tl::enums::Document::Document(raw) = raw_doc else {
            return None;
        };
        let mut is_video = raw.mime_type.starts_with("video/");
        let mut is_round = false;
        for attr in &raw.attributes {
            if let grammers_client::tl::enums::DocumentAttribute::Video(v) = attr {
                is_video = true;
                if v.round_message {
                    is_round = true;
                }
            }
        }
        if !is_video || is_round || raw.size <= 0 {
            return None;
        }
        let size = raw.size as u64;
        let mime = raw.mime_type.clone();
        Some((doc, size, mime))
    }

    fn message_is_noforwards(msg: &grammers_client::message::Message) -> bool {
        match msg.raw {
            grammers_client::tl::enums::Message::Message(ref m) => m.noforwards,
            _ => false,
        }
    }

    fn extract_video_duration(doc: &TgDocument) -> Option<i64> {
        let raw_doc = doc.raw.document.as_ref()?;
        let grammers_client::tl::enums::Document::Document(raw) = raw_doc else {
            return None;
        };
        for attr in &raw.attributes {
            if let grammers_client::tl::enums::DocumentAttribute::Video(v) = attr {
                return Some(v.duration.round() as i64);
            }
        }
        None
    }

    type VideoRow = (i64, i32, String, String, String, i64, String, Option<i64>);

    fn index_row(msg: &grammers_client::message::Message, ch: &DiscoveredChannel, include_noforwards: bool) -> Option<VideoRow> {
        if !include_noforwards && message_is_noforwards(msg) {
            return None;
        }
        let Some((doc, size, mime)) = extract_video_document(msg) else {
            return None;
        };

        let collapsed = msg
            .text()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let title = if collapsed.is_empty() {
            format!("{} #{}", ch.title, msg.id())
        } else {
            collapsed.chars().take(180).collect()
        };
        let posted_at = msg.date().to_string();
        let duration = extract_video_duration(&doc);

        Some((
            ch.channel_id,
            msg.id(),
            ch.title.clone(),
            title,
            posted_at,
            size as i64,
            mime,
            duration,
        ))
    }

    async fn write_rows(tx: &mut sqlx::Transaction<'_, Sqlite>, batch: &[VideoRow]) -> Result<(), sqlx::Error> {
        for (cid, mid, cname, title, posted, size, mime, dur) in batch {
            sqlx::query(
                "INSERT OR REPLACE INTO videos
                 (channel_id, message_id, channel, title, posted_at, size, mime_type, duration)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(cid)
            .bind(mid)
            .bind(cname)
            .bind(title)
            .bind(posted)
            .bind(size)
            .bind(mime)
            .bind(dur)
            .execute(&mut **tx).await?;
        }
        Ok(())
    }

    // A previous limited search only proves that the newest ID was seen. It
    // says nothing about holes or the oldest accessible message in history.
    #[derive(Default, serde::Deserialize, Serialize)]
    struct HistoryCursor {
        newest: i32,
        before: i32, // exclusive; zero with a nonzero newest means complete
    }

    impl HistoryCursor {
        fn checkpoint(&mut self, head: bool, newest: i32, previous: i32, done: bool) {
            // A failed refresh must replay new messages until it meets the old head.
            if !head || done { self.newest = newest; }
            if !head { self.before = if done { 0 } else { previous }; }
        }
    }

    async fn save_history_batch(pool: &SqlitePool, key: &str, cursor: &HistoryCursor, rows: &[VideoRow]) -> sqlx::Result<()> {
        let mut tx = pool.begin().await?;
        write_rows(&mut tx, rows).await?;
        sqlx::query("INSERT OR REPLACE INTO meta(key,value) VALUES (?,?)")
            .bind(key).bind(serde_json::to_string(cursor).map_err(|e| sqlx::Error::Encode(Box::new(e)))?)
            .execute(&mut *tx).await?;
        tx.commit().await
    }

    async fn sync_unlimited(
        state: &TelegramState, client: &Client, pool: &SqlitePool, ch: &DiscoveredChannel,
        peer: PeerRef, include_noforwards: bool, progress: &str,
    ) -> Result<usize, String> {
        let key = format!("history:{}:{}", ch.channel_id, include_noforwards);
        let mut cursor: HistoryCursor = sqlx::query_scalar::<_, String>("SELECT value FROM meta WHERE key = ?")
            .bind(&key).fetch_optional(pool).await.map_err(|e| e.to_string())?
            .and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default();
        let mut count = 0usize;
        let mut scanned = 0usize;
        // First close the gap above the high water mark, then resume the tail.
        for head in [true, false] {
            if head && cursor.newest == 0 { continue; }
            if !head && cursor.newest != 0 && cursor.before == 0 { break; }
            let mut history = client.iter_messages(peer).offset_id(if head { 0 } else { cursor.before });
            let mut newest = cursor.newest;
            let mut previous = if head { 0 } else { cursor.before };
            let mut done = false;
            while !done {
                let mut rows = Vec::new();
                for _ in 0..200 {
                    let msg = loop {
                        match history.next().await {
                            Ok(m) => break m,
                            Err(InvocationError::Rpc(rpc)) if rpc.code == 420 => {
                                let wait = rpc.value.unwrap_or(5).max(1) as u64;
                                *state.sync_progress.write().await = format!("{progress} · Telegram 限流，等待 {wait} 秒");
                                tokio::time::sleep(Duration::from_secs(wait)).await;
                            }
                            Err(e) => return Err(e.to_string()),
                        }
                    };
                    let Some(msg) = msg else { done = true; break; };
                    let id = msg.id();
                    if head && id <= cursor.newest { done = true; break; }
                    if id <= 0 || (previous > 0 && id >= previous) {
                        return Err("历史消息游标未前进".into());
                    }
                    previous = id;
                    newest = newest.max(id);
                    scanned += 1;
                    if let Some(row) = index_row(&msg, ch, include_noforwards) { rows.push(row); }
                }
                cursor.checkpoint(head, newest, previous, done);
                save_history_batch(pool, &key, &cursor, &rows).await.map_err(|e| e.to_string())?;
                count += rows.len();
                *state.sync_progress.write().await = format!("{progress} · 已读 {scanned} 条消息 / {count} 个视频");
            }
        }
        sqlx::query("UPDATE channels SET latest_msg_id = ?, video_count = (SELECT COUNT(*) FROM videos WHERE channel_id = ?) WHERE channel_id = ?")
            .bind(cursor.newest).bind(ch.channel_id).bind(ch.channel_id)
            .execute(pool).await.map_err(|e| e.to_string())?;
        Ok(count)
    }

    async fn run_sync_inner(app: &AppHandle, full_rebuild: bool) -> Result<String, String> {
        ensure_initialized(app).await?;
        let state = app.state::<TelegramState>();
        if state
            .syncing
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Ok("已有同步任务正在进行中".into());
        }

        struct SyncGuard<'a> {
            flag: &'a AtomicBool,
        }
        impl Drop for SyncGuard<'_> {
            fn drop(&mut self) {
                self.flag.store(false, Ordering::SeqCst);
            }
        }
        let _guard = SyncGuard {
            flag: &state.syncing,
        };

        let result = async {
            let client = {
                let g = state.runtime.lock().await;
                g.as_ref().map(|rt| rt.client.clone())
            };
            let client = match client {
                Some(c) => c,
                None => {
                    if try_auto_restore_session(app).await? {
                        state
                            .runtime
                            .lock()
                            .await
                            .as_ref()
                            .map(|rt| rt.client.clone())
                            .ok_or_else(|| "请先登录 Telegram 账号".to_string())?
                    } else {
                        return Err("请先登录 Telegram 账号".into());
                    }
                }
            };

            let pool = state
                .db
                .read()
                .await
                .clone()
                .ok_or_else(|| "索引数据库未就绪".to_string())?;
            let cfg = state.config.read().await.clone();
            let whitelist: HashSet<i64> = cfg.selected_channel_ids.iter().copied().collect();

            *state.sync_progress.write().await = "正在获取已加入频道列表…".into();

            let mut dialogs = client.iter_dialogs();
            let mut targets: Vec<(DiscoveredChannel, PeerRef)> = Vec::new();
            let mut seen_ids = HashSet::new();

            while let Some(dialog) = dialogs.next().await.map_err(|e| format!("读取对话列表失败: {e}"))?
            {
                let Some(info) = extract_dialog_channel(dialog.peer()) else {
                    continue;
                };
                if !seen_ids.insert(info.channel_id) {
                    continue;
                }
                let _ = upsert_channel_meta(&pool, &info).await;

                if info.is_group && !cfg.include_groups {
                    continue;
                }
                if info.is_private && !cfg.include_private {
                    continue;
                }
                if info.noforwards && !cfg.include_noforwards {
                    continue;
                }
                if !whitelist.is_empty() && !whitelist.contains(&info.channel_id) {
                    continue;
                }
                let Some(hash) = info.access_hash else {
                    continue;
                };
                let peer_ref = PeerRef {
                    id: PeerId::channel_unchecked(info.channel_id),
                    auth: PeerAuth::from_hash(hash),
                };
                targets.push((info, peer_ref));
            }

            if full_rebuild {
                sqlx::query("DELETE FROM meta WHERE key LIKE 'history:%'")
                    .execute(&pool).await.map_err(|e| e.to_string())?;
                sqlx::query("UPDATE channels SET latest_msg_id = 0, video_count = 0")
                    .execute(&pool)
                    .await
                    .map_err(|e| e.to_string())?;
                sqlx::query("DELETE FROM videos")
                    .execute(&pool)
                    .await
                    .map_err(|e| e.to_string())?;
            }

            let total_targets = targets.len();
            let mut added_or_updated = 0usize;
            let mut failures = Vec::new();

            for (idx, (ch, peer_ref)) in targets.iter().enumerate() {
                *state.sync_progress.write().await = format!(
                    "正在同步 ({}/{total_targets}) {}",
                    idx + 1,
                    ch.title
                );

                if cfg.max_videos_per_channel == 0 {
                    let progress = format!("({}/{total_targets}) {}", idx + 1, ch.title);
                    match sync_unlimited(&state, &client, &pool, ch, *peer_ref, cfg.include_noforwards, &progress).await {
                        Ok(n) => added_or_updated += n,
                        Err(e) => failures.push(format!("{}: {e}", ch.title)),
                    }
                    continue;
                }

                let old_cursor: i32 = if full_rebuild {
                    0
                } else {
                    sqlx::query_scalar::<_, i64>(
                        "SELECT latest_msg_id FROM channels WHERE channel_id = ?",
                    )
                    .bind(ch.channel_id)
                    .fetch_optional(&pool)
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or(0) as i32
                };

                let mut new_cursor = old_cursor;
                let mut scanned_in_ch = 0u32;
                let mut batch = Vec::new();

                let mut search = client
                    .search_messages(*peer_ref)
                    .filter(grammers_client::tl::enums::MessagesFilter::InputMessagesFilterVideo);

                loop {
                    let next_msg = match search.next().await {
                        Ok(m) => m,
                        Err(InvocationError::Rpc(rpc)) if rpc.code == 420 => {
                            let wait_secs = rpc.value.unwrap_or(5).clamp(1, 60) as u64;
                            *state.sync_progress.write().await = format!(
                                "触发 Telegram 限流，等待 {wait_secs}s 后继续 ({})",
                                ch.title
                            );
                            tokio::time::sleep(Duration::from_secs(wait_secs)).await;
                            continue;
                        }
                        Err(e) => {
                            failures.push(format!("{}: {e}", ch.title));
                            new_cursor = old_cursor;
                            break;
                        }
                    };
                    let Some(msg) = next_msg else {
                        break;
                    };

                    if !full_rebuild && old_cursor > 0 && msg.id() <= old_cursor {
                        break;
                    }
                    if msg.id() > new_cursor {
                        new_cursor = msg.id();
                    }
                    let Some(row) = index_row(&msg, ch, cfg.include_noforwards) else { continue; };
                    batch.push(row);
                    scanned_in_ch += 1;
                    if cfg.max_videos_per_channel > 0 && scanned_in_ch >= cfg.max_videos_per_channel
                    {
                        break;
                    }
                }

                if !batch.is_empty() {
                    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
                    write_rows(&mut tx, &batch).await.map_err(|e| e.to_string())?;
                    tx.commit().await.map_err(|e| e.to_string())?;
                    added_or_updated += batch.len();
                }

                let ch_total: i64 =
                    sqlx::query_scalar("SELECT COUNT(*) FROM videos WHERE channel_id = ?")
                        .bind(ch.channel_id)
                        .fetch_one(&pool)
                        .await
                        .unwrap_or(0);
                let _ = sqlx::query(
                    "UPDATE channels SET latest_msg_id = ?, video_count = ?, title = ? WHERE channel_id = ?",
                )
                .bind(i64::from(new_cursor))
                .bind(ch_total)
                .bind(&ch.title)
                .bind(ch.channel_id)
                .execute(&pool)
                .await;
            }

            if !failures.is_empty() {
                return Err(format!("{} 个频道未完成，已保留进度；下次同步将重试。{}", failures.len(), failures[0]));
            }
            let ts = now_ms();
            let _ = sqlx::query(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('last_sync_at', ?)",
            )
            .bind(ts.to_string())
            .execute(&pool)
            .await;
            *state.last_sync_at.write().await = Some(ts);

            let (ch_count, vid_count) = index_counts(&pool, &cfg.selected_channel_ids).await;
            Ok(format!(
                "同步完成：扫描 {total_targets} 个频道，本次新增/更新 {added_or_updated} 条，当前共 {ch_count} 个频道 / {vid_count} 条视频"
            ))
        }
        .await;

        *state.sync_progress.write().await = String::new();
        result
    }

    /* ───────────────────── Tauri Commands ───────────────────── */

    pub async fn telegram_get_status(app: AppHandle) -> Result<TelegramStatusPayload, String> {
        ensure_initialized(&app).await?;
        let _ = try_auto_restore_session(&app).await;
        snapshot_status(&app, None).await
    }

    pub async fn telegram_save_config(
        state: State<'_, TelegramState>,
        app: AppHandle,
        patch: TelegramConfigPatch,
    ) -> Result<TelegramStatusPayload, String> {
        ensure_initialized(&app).await?;
        let (new_cfg, port_changed) = {
            let mut cfg = state.config.write().await;
            let old_port = cfg.port;
            if let Some(port) = patch.port {
                if !(1024..=65535).contains(&port) {
                    return Err("服务端口需在 1024..65535 之间".into());
                }
                cfg.port = port;
            }
            if let Some(v) = patch.include_private {
                cfg.include_private = v;
            }
            if let Some(v) = patch.include_noforwards {
                cfg.include_noforwards = v;
            }
            if let Some(v) = patch.include_groups {
                cfg.include_groups = v;
            }
            if let Some(v) = patch.max_videos_per_channel {
                cfg.max_videos_per_channel = v;
            }
            if let Some(mut ids) = patch.selected_channel_ids {
                ids.retain(|&id| id > 0);
                ids.sort_unstable();
                ids.dedup();
                cfg.selected_channel_ids = ids;
            }

            let port_changed = cfg.port != old_port;
            (cfg.clone(), port_changed)
        };

        let data_dir = app_data_dir(&app)?;
        save_config_file(&data_dir, &new_cfg)?;

        if port_changed {
            ensure_http_server(&app, new_cfg.port).await?;
        }
        snapshot_status(&app, Some("设置已保存".into())).await
    }

    pub async fn telegram_regenerate_token(
        state: State<'_, TelegramState>,
        app: AppHandle,
    ) -> Result<TelegramStatusPayload, String> {
        ensure_initialized(&app).await?;
        let pool = state
            .db
            .read()
            .await
            .clone()
            .ok_or_else(|| "数据库未就绪".to_string())?;
        let token = generate_service_token(&pool).await?;
        let new_cfg = {
            let mut cfg = state.config.write().await;
            cfg.service_token = token;
            cfg.clone()
        };
        let data_dir = app_data_dir(&app)?;
        save_config_file(&data_dir, &new_cfg)?;
        snapshot_status(
            &app,
            Some("已重新生成服务令牌，请同步更新脚本配置".into()),
        )
        .await
    }

    pub async fn telegram_request_code(
        state: State<'_, TelegramState>,
        app: AppHandle,
        api_id: i32,
        api_hash: String,
        phone: String,
        app_proxy_url: Option<String>,
    ) -> Result<TelegramStatusPayload, String> {
        ensure_initialized(&app).await?;
        let _connection = state.connection_lock.lock().await;
        if api_id <= 0 {
            return Err("请填写有效的数字 API ID".into());
        }
        if let Some(p) = app_proxy_url {
            *state.app_proxy_hint.write().await = (!p.trim().is_empty()).then(|| p.trim().into());
        }

        let data_dir = app_data_dir(&app)?;
        {
            let mut c = state.config.write().await;
            c.api_id = api_id;
            if !phone.trim().is_empty() {
                c.phone = phone.trim().to_string();
            }
            save_config_file(&data_dir, &c)?;
        }

        shutdown_runtime(&state).await;
        *state.login_token.lock().await = None;
        *state.password_token.lock().await = None;
        *state.password_hint.write().await = None;

        let proxy_raw = state.app_proxy_hint.read().await.clone();
        let parsed_proxy = match proxy_raw.as_deref() {
            Some(p) => ParsedProxy::parse(p)?,
            None => None,
        };

        let session = Arc::new(
            SqliteSession::open(session_path(&data_dir), parsed_proxy)
                .await
                .map_err(|e| e.to_string())?,
        );
        let SenderPool { runner, handle, .. } = SenderPool::new(Arc::clone(&session), api_id);
        let client = Client::new(handle.clone());
        let runner_handle = tauri::async_runtime::spawn(runner.run());

        let authorized = tokio::time::timeout(Duration::from_secs(15), client.is_authorized())
            .await
            .map_err(|_| {
                session.shutdown_tunnels();
                handle.quit();
                "连接 Telegram 服务器超时，请确认代理已开启且地址正确".to_string()
            })?
            .map_err(|e| {
                session.shutdown_tunnels();
                handle.quit();
                format!("连接 Telegram 失败: {e}")
            })?;

        if authorized {
            let account_name = fetch_account_label(&client).await;
            *state.runtime.lock().await = Some(TelegramRuntime {
                client,
                session,
                handle,
                _runner: runner_handle,
                proxy_used: proxy_raw,
                account_name,
            });
            return snapshot_status(&app, Some("已恢复本机 Telegram 会话".into())).await;
        }

        if api_hash.trim().is_empty() || phone.trim().is_empty() {
            session.shutdown_tunnels();
            handle.quit();
            let _ = runner_handle.await;
            return Err("当前尚无已授权会话，请填写 API Hash 和国际格式手机号（如 +8613800000000）".into());
        }

        let token = tokio::time::timeout(
            Duration::from_secs(20),
            client.request_login_code(phone.trim(), api_hash.trim()),
        )
        .await
        .map_err(|_| {
            session.shutdown_tunnels();
            handle.quit();
            "请求验证码超时，请检查代理连接".to_string()
        })?
        .map_err(|e| {
            session.shutdown_tunnels();
            handle.quit();
            format!("请求验证码失败: {e}")
        })?;

        *state.login_token.lock().await = Some(token);
        *state.runtime.lock().await = Some(TelegramRuntime {
            client,
            session,
            handle,
            _runner: runner_handle,
            proxy_used: proxy_raw,
            account_name: None,
        });

        snapshot_status(
            &app,
            Some("验证码已发送至你的 Telegram 客户端，请输入验证码".into()),
        )
        .await
    }

    pub async fn telegram_sign_in(
        state: State<'_, TelegramState>,
        app: AppHandle,
        code: String,
    ) -> Result<TelegramStatusPayload, String> {
        ensure_initialized(&app).await?;
        if code.trim().is_empty() {
            return Err("请输入验证码".into());
        }
        let client = state
            .runtime
            .lock()
            .await
            .as_ref()
            .map(|rt| rt.client.clone())
            .ok_or_else(|| "请先请求验证码".to_string())?;

        let sign_res = {
            let token_guard = state.login_token.lock().await;
            let token = token_guard
                .as_ref()
                .ok_or_else(|| "验证码会话已过期，请重新发送验证码".to_string())?;
            client.sign_in(token, code.trim()).await
        };

        match sign_res {
            Ok(_) => {
                *state.login_token.lock().await = None;
                let account_name = fetch_account_label(&client).await;
                if let Some(ref mut rt) = *state.runtime.lock().await {
                    rt.account_name = account_name;
                }
                let app_bg = app.clone();
                tauri::async_runtime::spawn(async move {
                    let _ = run_sync_inner(&app_bg, false).await;
                });
                snapshot_status(
                    &app,
                    Some("Telegram 登录成功，正在后台同步已加入频道视频…".into()),
                )
                .await
            }
            Err(SignInError::PasswordRequired(pw_token)) => {
                *state.login_token.lock().await = None;
                let hint = pw_token.hint().map(str::to_string);
                *state.password_hint.write().await = hint;
                *state.password_token.lock().await = Some(pw_token);
                snapshot_status(&app, Some("此账号启用了两步验证，请输入 Telegram 云密码".into()))
                    .await
            }
            Err(SignInError::InvalidCode) => Err("验证码不正确，请重新核对输入".into()),
            Err(err) => Err(format!("登录失败: {err}")),
        }
    }

    pub async fn telegram_check_password(
        state: State<'_, TelegramState>,
        app: AppHandle,
        password: String,
    ) -> Result<TelegramStatusPayload, String> {
        ensure_initialized(&app).await?;
        if password.is_empty() {
            return Err("请输入两步验证密码".into());
        }
        let client = state
            .runtime
            .lock()
            .await
            .as_ref()
            .map(|rt| rt.client.clone())
            .ok_or_else(|| "请先完成验证码验证".to_string())?;
        let token = state
            .password_token
            .lock()
            .await
            .take()
            .ok_or_else(|| "当前没有待验证的两步验证会话".to_string())?;

        match client.check_password(token, &password).await {
            Ok(_) => {
                *state.password_hint.write().await = None;
                let account_name = fetch_account_label(&client).await;
                if let Some(ref mut rt) = *state.runtime.lock().await {
                    rt.account_name = account_name;
                }
                let app_bg = app.clone();
                tauri::async_runtime::spawn(async move {
                    let _ = run_sync_inner(&app_bg, false).await;
                });
                snapshot_status(
                    &app,
                    Some("Telegram 登录成功，正在后台同步已加入频道视频…".into()),
                )
                .await
            }
            Err(SignInError::InvalidPassword(next_token)) => {
                *state.password_hint.write().await = next_token.hint().map(str::to_string);
                *state.password_token.lock().await = Some(next_token);
                Err("两步验证密码不正确，请重新输入".into())
            }
            Err(err) => Err(format!("两步验证失败: {err}")),
        }
    }

    pub async fn telegram_logout(
        state: State<'_, TelegramState>,
        app: AppHandle,
    ) -> Result<TelegramStatusPayload, String> {
        ensure_initialized(&app).await?;
        let _connection = state.connection_lock.lock().await;
        shutdown_runtime(&state).await;
        *state.login_token.lock().await = None;
        *state.password_token.lock().await = None;
        *state.password_hint.write().await = None;
        state.doc_cache.lock().await.clear();

        let data_dir = app_data_dir(&app)?;
        let path = session_path(&data_dir);
        if path.exists() {
            let _ = std::fs::remove_file(path);
        }
        snapshot_status(&app, Some("已退出登录并清除本机 Telegram 会话".into())).await
    }

    pub async fn telegram_list_channels(
        state: State<'_, TelegramState>,
        app: AppHandle,
    ) -> Result<Vec<TelegramDialogChannel>, String> {
        ensure_initialized(&app).await?;
        let client = {
            let g = state.runtime.lock().await;
            g.as_ref().map(|rt| rt.client.clone())
        };
        let client = match client {
            Some(c) => c,
            None => {
                if try_auto_restore_session(&app).await? {
                    state
                        .runtime
                        .lock()
                        .await
                        .as_ref()
                        .map(|rt| rt.client.clone())
                        .ok_or_else(|| "请先登录 Telegram".to_string())?
                } else {
                    return Err("请先登录 Telegram".into());
                }
            }
        };
        let pool = state
            .db
            .read()
            .await
            .clone()
            .ok_or_else(|| "索引数据库未就绪".to_string())?;

        let counts: HashMap<i64, i64> =
            sqlx::query("SELECT channel_id, COUNT(*) AS cnt FROM videos GROUP BY channel_id")
                .fetch_all(&pool)
                .await
                .unwrap_or_default()
                .into_iter()
                .filter_map(|r| Some((r.try_get("channel_id").ok()?, r.try_get("cnt").ok()?)))
                .collect();

        let mut dialogs = client.iter_dialogs();
        let mut seen = HashSet::new();
        let mut list = Vec::new();
        while let Some(dialog) = dialogs.next().await.map_err(|e| e.to_string())? {
            let Some(info) = extract_dialog_channel(dialog.peer()) else {
                continue;
            };
            if !seen.insert(info.channel_id) {
                continue;
            }
            let _ = upsert_channel_meta(&pool, &info).await;
            list.push(TelegramDialogChannel {
                channel_id: info.channel_id,
                title: info.title,
                username: info.username,
                is_private: info.is_private,
                is_group: info.is_group,
                noforwards: info.noforwards,
                video_count: counts.get(&info.channel_id).copied().unwrap_or(0),
            });
        }
        list.sort_by(|a, b| a.is_group.cmp(&b.is_group).then_with(|| a.title.cmp(&b.title)));
        Ok(list)
    }

    pub async fn telegram_sync_now(
        app: AppHandle,
        full: bool,
    ) -> Result<TelegramStatusPayload, String> {
        let msg = run_sync_inner(&app, full).await?;
        snapshot_status(&app, Some(msg)).await
    }

    /* ───────────────────── Tests ───────────────────── */

    #[cfg(test)]
    mod api_tests {
        use super::*;

        #[tokio::test]
        async fn unlimited_backfill_survives_restart_and_head_refresh() -> Result<(), Box<dyn std::error::Error>> {
            let dir = tempfile::tempdir()?;
            let db = dir.path().join("history.db");
            let pool = open_index_pool(&db).await?;
            let key = "history:123:true";
            let row = |id| (123, id, "demo".into(), format!("clip {id}"), "2026-12-31".into(), 10, "video/mp4".into(), None);
            let mut cursor = HistoryCursor::default();
            // Simulate an old 500-item cap, then replay the first 200 rows.
            let mut tx = pool.begin().await?;
            write_rows(&mut tx, &(29501..=30000).map(row).collect::<Vec<_>>()).await?;
            tx.commit().await?;
            cursor.checkpoint(false, 30000, 29801, false);
            save_history_batch(&pool,key,&cursor,&(29801..=30000).map(row).collect::<Vec<_>>()).await?;
            pool.close().await;
            let pool = open_index_pool(&db).await?;
            let stored:String = sqlx::query_scalar("SELECT value FROM meta WHERE key=?").bind(key).fetch_one(&pool).await?;
            let mut cursor:HistoryCursor = serde_json::from_str(&stored)?;
            cursor.checkpoint(true, 30001, 30001, false);
            assert_eq!(cursor.newest,30000);
            cursor.checkpoint(true, 30001, 30001, true);
            assert_eq!(cursor.before,29801);
            save_history_batch(&pool,key,&cursor,&[row(30001)]).await?;
            while cursor.before != 0 {
                let start = (cursor.before - 200).max(1);
                let rows:Vec<_> = (start..cursor.before).map(row).collect();
                cursor.checkpoint(false,cursor.newest,start,start == 1);
                save_history_batch(&pool,key,&cursor,&rows).await?;
            }
            assert_eq!(index_counts(&pool,&[123]).await,(1,30001));
            pool.close().await;
            Ok(())
        }

        #[test]
        fn media_tickets_are_scoped_and_expire() {
            let path = "/thumb/1001:11";
            let query = |t| format!("ticket={t}.{}", media_tag("secret", path, t));
            let valid = query(now_ms() + 60_000);
            assert!(valid_ticket("secret", path, &valid));
            assert!(!valid_ticket("secret", "/stream/1001:11", &valid));
            assert!(!valid_ticket("secret", "/thumb/1001:12", &valid));
            assert!(!valid_ticket("secret", "/channels", &valid));
            assert!(!valid_ticket("rotated", path, &valid));
            assert!(!valid_ticket("secret", path, &query(now_ms() - 1)));
        }

        #[tokio::test]
        async fn local_index_queries_match_telegram_account_js_contract(
        ) -> Result<(), Box<dyn std::error::Error>> {
            let dir = tempfile::tempdir()?;
            let pool = open_index_pool(&dir.path().join("videos.sqlite3")).await?;
            let token = generate_service_token(&pool).await?;
            assert!(valid_service_token(&token));

            sqlx::query(
                "INSERT INTO videos (channel_id, message_id, channel, title, posted_at, size, mime_type)
                 VALUES
                 (1001, 10, 'Alpha 频道', '第一条测试视频', '2026-12-30T10:00:00Z', 1048576, 'video/mp4'),
                 (1001, 11, 'Alpha 频道', '第二条高清合集', '2026-12-31T12:00:00Z', 2097152, 'video/mp4'),
                 (2002, 5,  'Beta 私有频道', '私享花絮片段', '2026-12-31T15:00:00Z', 4194304, 'video/mp4')",
            )
            .execute(&pool)
            .await?;

            // /channels without whitelist returns both channels
            let chs = query_api_channels(&pool, &[]).await?;
            assert_eq!(chs.len(), 2);
            assert_eq!(chs[0].channel_id, 1001);
            assert_eq!(chs[1].channel_id, 2002);

            // /channels with whitelist filters strictly
            let filtered_chs = query_api_channels(&pool, &[2002]).await?;
            assert_eq!(filtered_chs.len(), 1);
            assert_eq!(filtered_chs[0].channel_id, 2002);

            sqlx::query("INSERT INTO channels(channel_id, title) VALUES (3003, '待同步')")
                .execute(&pool).await?;
            assert_eq!(query_api_channels(&pool, &[3003]).await?[0].channel, "待同步");
            assert_eq!(query_api_channels(&pool, &[]).await?.len(), 2);

            // /videos pagination & keyword search
            let all_vids = query_api_videos(&pool, "", 1, None, &[]).await?;
            assert_eq!(all_vids.videos.len(), 3);
            assert!(!all_vids.has_more);
            assert_eq!(all_vids.videos[0].channel_id, 2002);
            assert_eq!(&all_vids.videos[0].posted_at[..10], "2026-12-31");

            let kw_vids = query_api_videos(&pool, "高清", 1, Some(1001), &[]).await?;
            assert_eq!(kw_vids.videos.len(), 1);
            assert_eq!(kw_vids.videos[0].message_id, 11);

            // /detail/{channel_id}:{message_id}
            assert_eq!(parse_item_key("1001:11"), Some((1001, 11)));
            assert_eq!(parse_item_key("01001:11"), None);
            assert_eq!(parse_item_key("abc:11"), None);

            let detail = query_api_detail(&pool, 1001, 11, &[]).await?.unwrap();
            assert_eq!(detail.title, "第二条高清合集");
            assert!(query_api_detail(&pool, 1001, 11, &[2002]).await?.is_none());

            pool.close().await;
            Ok(())
        }
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub use desktop::{auto_start, TelegramState};

#[cfg(any(target_os = "android", target_os = "ios"))]
#[derive(Default)]
pub struct TelegramState;

#[cfg(any(target_os = "android", target_os = "ios"))]
pub fn auto_start(_app: tauri::AppHandle) {}

#[tauri::command]
pub async fn telegram_apply_proxy(app: tauri::AppHandle, proxy: Option<String>) -> Result<(), String> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    return desktop::apply_proxy(app, proxy).await;
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = (app, proxy);
        Ok(())
    }
}

#[tauri::command]
pub async fn telegram_get_status(app: tauri::AppHandle) -> Result<TelegramStatusPayload, String> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        desktop::telegram_get_status(app).await
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = app;
        Err("移动端不支持内置本机 Telegram 服务，请在脚本配置中连接桌面端或私有 HTTPS 服务".into())
    }
}

#[tauri::command]
pub async fn telegram_save_config(
    state: tauri::State<'_, TelegramState>,
    app: tauri::AppHandle,
    patch: TelegramConfigPatch,
) -> Result<TelegramStatusPayload, String> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        desktop::telegram_save_config(state, app, patch).await
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = (state, app, patch);
        Err("移动端不支持内置本机 Telegram 服务".into())
    }
}

#[tauri::command]
pub async fn telegram_regenerate_token(
    state: tauri::State<'_, TelegramState>,
    app: tauri::AppHandle,
) -> Result<TelegramStatusPayload, String> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        desktop::telegram_regenerate_token(state, app).await
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = (state, app);
        Err("移动端不支持内置本机 Telegram 服务".into())
    }
}

#[tauri::command]
pub async fn telegram_request_code(
    state: tauri::State<'_, TelegramState>,
    app: tauri::AppHandle,
    api_id: i32,
    api_hash: String,
    phone: String,
    app_proxy_url: Option<String>,
) -> Result<TelegramStatusPayload, String> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        desktop::telegram_request_code(state, app, api_id, api_hash, phone, app_proxy_url).await
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = (state, app, api_id, api_hash, phone, app_proxy_url);
        Err("移动端不支持内置本机 Telegram 服务".into())
    }
}

#[tauri::command]
pub async fn telegram_sign_in(
    state: tauri::State<'_, TelegramState>,
    app: tauri::AppHandle,
    code: String,
) -> Result<TelegramStatusPayload, String> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        desktop::telegram_sign_in(state, app, code).await
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = (state, app, code);
        Err("移动端不支持内置本机 Telegram 服务".into())
    }
}

#[tauri::command]
pub async fn telegram_check_password(
    state: tauri::State<'_, TelegramState>,
    app: tauri::AppHandle,
    password: String,
) -> Result<TelegramStatusPayload, String> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        desktop::telegram_check_password(state, app, password).await
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = (state, app, password);
        Err("移动端不支持内置本机 Telegram 服务".into())
    }
}

#[tauri::command]
pub async fn telegram_logout(
    state: tauri::State<'_, TelegramState>,
    app: tauri::AppHandle,
) -> Result<TelegramStatusPayload, String> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        desktop::telegram_logout(state, app).await
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = (state, app);
        Err("移动端不支持内置本机 Telegram 服务".into())
    }
}

#[tauri::command]
pub async fn telegram_list_channels(
    state: tauri::State<'_, TelegramState>,
    app: tauri::AppHandle,
) -> Result<Vec<TelegramDialogChannel>, String> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        desktop::telegram_list_channels(state, app).await
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = (state, app);
        Err("移动端不支持内置本机 Telegram 服务".into())
    }
}

#[tauri::command]
pub async fn telegram_sync_now(
    app: tauri::AppHandle,
    full: bool,
) -> Result<TelegramStatusPayload, String> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        desktop::telegram_sync_now(app, full).await
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = (app, full);
        Err("移动端不支持内置本机 Telegram 服务".into())
    }
}

pub(crate) fn parse_byte_range(value: &str, size: u64) -> Option<(u64, u64)> {
    let range = value.strip_prefix("bytes=")?;
    if range.contains(',') {
        return None;
    }
    let (l, r) = range.split_once('-')?;
    if l.is_empty() {
        let suffix = r.parse::<u64>().ok()?.min(size);
        if suffix == 0 {
            return None;
        }
        return Some((size - suffix, size));
    }
    let start = l.parse::<u64>().ok()?;
    let end = if r.is_empty() {
        size
    } else {
        r.parse::<u64>().ok()?.saturating_add(1).min(size)
    };
    (start < end && start < size).then_some((start, end))
}

#[cfg(test)]
mod tests {
    use super::parse_byte_range;

    #[test]
    fn parses_closed_open_and_suffix_ranges() {
        assert_eq!(parse_byte_range("bytes=10-19", 100), Some((10, 20)));
        assert_eq!(parse_byte_range("bytes=90-", 100), Some((90, 100)));
        assert_eq!(parse_byte_range("bytes=-8", 100), Some((92, 100)));
    }

    #[test]
    fn rejects_malformed_and_out_of_bounds_ranges() {
        assert_eq!(parse_byte_range("bytes=100-", 100), None);
        assert_eq!(parse_byte_range("bytes=9-2", 100), None);
        assert_eq!(parse_byte_range("bytes=0-1,4-5", 100), None);
        assert_eq!(parse_byte_range("items=0-1", 100), None);
        assert_eq!(parse_byte_range("bytes=-0", 100), None);
    }
}
