//! Keep grammers' v1 telegram.session format, using the same SQLite library
//! as tauri-plugin-sql, plus optional per-DC local TCP tunnels for HTTP CONNECT
//! and SOCKS5 proxies without adding external proxy crates.
use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex, RwLock};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use grammers_session::{
    storages::MemorySession,
    types::{
        ChannelKind, ChannelState, DcOption, PeerAuth, PeerId, PeerInfo, PeerKind, UpdateState,
        UpdatesState,
    },
    BoxFuture, Session, SessionData,
};
use sqlx::{sqlite::SqliteConnectOptions, Connection, Error, Executor, Row, SqliteConnection};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Mutex};

#[derive(Clone, Debug)]
enum ProxyKind {
    HttpConnect,
    Socks5,
}

#[derive(Clone, Debug)]
pub(super) struct ParsedProxy {
    kind: ProxyKind,
    host: String,
    port: u16,
    auth: Option<(String, String)>,
}

impl ParsedProxy {
    pub(super) fn parse(raw: &str) -> Result<Option<Self>, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let normalized = if trimmed.contains("://") {
            trimmed.to_string()
        } else {
            format!("http://{trimmed}")
        };
        let url = url::Url::parse(&normalized).map_err(|e| format!("代理地址格式无效: {e}"))?;
        let kind = match url.scheme().to_ascii_lowercase().as_str() {
            "http" => ProxyKind::HttpConnect,
            "socks5" | "socks5h" | "socks" => ProxyKind::Socks5,
            other => {
                return Err(format!(
                    "不支持的代理协议 {other}（支持 http:// 或 socks5://）"
                ))
            }
        };
        let host = url
            .host_str()
            .filter(|h| !h.is_empty())
            .ok_or_else(|| "代理地址缺少主机名".to_string())?
            .to_string();
        let port = url
            .port_or_known_default()
            .ok_or_else(|| "代理地址缺少端口号".to_string())?;
        let auth = if !url.username().is_empty() {
            let user = url.username().to_string();
            let pass = url.password().unwrap_or("").to_string();
            Some((user, pass))
        } else {
            None
        };
        Ok(Some(Self {
            kind,
            host,
            port,
            auth,
        }))
    }
}

struct DcTunnel {
    local_port: u16,
    target: Arc<RwLock<SocketAddrV4>>,
    shutdown: watch::Sender<bool>,
}

pub(super) struct SqliteSession {
    db: Mutex<SqliteConnection>,
    // grammers needs synchronous access to the current datacenter.
    // `dc` always stores real Telegram DC addresses, never local tunnel addresses.
    dc: MemorySession,
    proxy: Option<ParsedProxy>,
    tunnels: StdMutex<HashMap<i32, DcTunnel>>,
}

fn cache_error(e: grammers_session::storages::MemorySessionError) -> Error {
    Error::Protocol(e.to_string())
}

impl SqliteSession {
    pub(super) async fn open(
        path: impl AsRef<Path>,
        proxy: Option<ParsedProxy>,
    ) -> sqlx::Result<Self> {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true);
        let mut db = SqliteConnection::connect_with(&options).await?;
        let mut tx = db.begin_with("BEGIN IMMEDIATE").await?;
        let version: i64 = sqlx::query_scalar("PRAGMA user_version")
            .fetch_one(&mut *tx)
            .await?;
        match version {
            0 => {
                tx.execute(
                    "
                    CREATE TABLE dc_home (dc_id INTEGER PRIMARY KEY NOT NULL);
                    CREATE TABLE dc_option (dc_id INTEGER PRIMARY KEY NOT NULL,
                        ipv4 TEXT NOT NULL, ipv6 TEXT NOT NULL, auth_key BLOB);
                    CREATE TABLE peer_info (peer_id INTEGER PRIMARY KEY NOT NULL, hash INTEGER, subtype INTEGER);
                    CREATE TABLE update_state (pts INTEGER NOT NULL, qts INTEGER NOT NULL,
                        date INTEGER NOT NULL, seq INTEGER NOT NULL);
                    CREATE TABLE channel_state (peer_id INTEGER PRIMARY KEY NOT NULL, pts INTEGER NOT NULL);
                    PRAGMA user_version = 1;
                ",
                )
                .await?;
            }
            1 => (),
            _ => {
                return Err(Error::Protocol(format!(
                    "Unsupported Telegram session version {version}"
                )))
            }
        }
        let mut data = SessionData::default();
        if let Some(id) = sqlx::query_scalar("SELECT dc_id FROM dc_home LIMIT 1")
            .fetch_optional(&mut *tx)
            .await?
        {
            data.home_dc = id;
        }
        for row in sqlx::query("SELECT dc_id, ipv4, ipv6, auth_key FROM dc_option")
            .fetch_all(&mut *tx)
            .await?
        {
            let id = row.try_get("dc_id")?;
            let ipv4: SocketAddrV4 = row
                .try_get::<&str, _>("ipv4")?
                .parse()
                .map_err(|e| Error::Decode(Box::new(e)))?;
            // Guard against any accidental loopback address persisted earlier:
            // fall back to SessionData::default()'s built-in Telegram DC IP while keeping auth_key.
            let default_opt = data.dc_options.get(&id).cloned();
            let ipv4 = if ipv4.ip().is_loopback() {
                default_opt.as_ref().map(|d| d.ipv4).unwrap_or(ipv4)
            } else {
                ipv4
            };
            let ipv6 = row
                .try_get::<&str, _>("ipv6")?
                .parse()
                .map_err(|e| Error::Decode(Box::new(e)))?;
            let key: Option<Vec<u8>> = row.try_get("auth_key")?;
            data.dc_options.insert(
                id,
                DcOption {
                    id,
                    ipv4,
                    ipv6,
                    auth_key: key
                        .map(|v| {
                            v.try_into()
                                .map_err(|_| Error::Protocol("Invalid Telegram key length".into()))
                        })
                        .transpose()?,
                },
            );
        }
        tx.commit().await?;
        Ok(Self {
            db: Mutex::new(db),
            dc: MemorySession::from(data),
            proxy,
            tunnels: StdMutex::new(HashMap::new()),
        })
    }

    pub(super) fn shutdown_tunnels(&self) {
        if let Ok(mut guard) = self.tunnels.lock() {
            for (_, tunnel) in guard.drain() {
                let _ = tunnel.shutdown.send(true);
            }
        }
    }

    fn ensure_tunnel(&self, dc_id: i32, real_ipv4: SocketAddrV4, proxy: &ParsedProxy) -> Option<u16> {
        let mut guard = self.tunnels.lock().ok()?;
        if let Some(existing) = guard.get(&dc_id) {
            if let Ok(mut w) = existing.target.write() {
                *w = real_ipv4;
            }
            return Some(existing.local_port);
        }

        let std_listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).ok()?;
        std_listener.set_nonblocking(true).ok()?;
        let local_port = std_listener.local_addr().ok()?.port();
        let target = Arc::new(RwLock::new(real_ipv4));
        let target_for_loop = Arc::clone(&target);
        let proxy_clone = proxy.clone();
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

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
                        let Ok((mut inbound, _)) = accepted else {
                            continue;
                        };
                        let dest = target_for_loop.read().map(|g| *g).unwrap_or(real_ipv4);
                        let p = proxy_clone.clone();
                        tauri::async_runtime::spawn(async move {
                            let _ = inbound.set_nodelay(true);
                            if let Ok(mut outbound) = connect_via_proxy(&p, dest).await {
                                let _ = outbound.set_nodelay(true);
                                let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                            }
                        });
                    }
                }
            }
        });

        guard.insert(
            dc_id,
            DcTunnel {
                local_port,
                target,
                shutdown: shutdown_tx,
            },
        );
        Some(local_port)
    }
}

impl Drop for SqliteSession {
    fn drop(&mut self) {
        self.shutdown_tunnels();
    }
}

async fn connect_via_proxy(proxy: &ParsedProxy, target: SocketAddrV4) -> io::Result<TcpStream> {
    let connect_fut = TcpStream::connect((proxy.host.as_str(), proxy.port));
    let mut stream = tokio::time::timeout(Duration::from_secs(10), connect_fut)
        .await
        .map_err(|_| io::Error::new(ErrorKind::TimedOut, "连接代理服务器超时"))??;

    match proxy.kind {
        ProxyKind::HttpConnect => {
            let mut req = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
            if let Some((ref user, ref pass)) = proxy.auth {
                let cred = BASE64_STANDARD.encode(format!("{user}:{pass}"));
                req.push_str(&format!("Proxy-Authorization: Basic {cred}\r\n"));
            }
            req.push_str("\r\n");
            stream.write_all(req.as_bytes()).await?;
            stream.flush().await?;

            let mut buf = Vec::with_capacity(256);
            let mut byte = [0u8; 1];
            let header_end = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let n = stream.read(&mut byte).await?;
                    if n == 0 {
                        return Err(io::Error::new(
                            ErrorKind::UnexpectedEof,
                            "HTTP CONNECT 代理提前关闭连接",
                        ));
                    }
                    buf.push(byte[0]);
                    if buf.len() >= 4 && &buf[buf.len() - 4..] == b"\r\n\r\n" {
                        return Ok(());
                    }
                    if buf.len() > 8192 {
                        return Err(io::Error::new(
                            ErrorKind::InvalidData,
                            "HTTP CONNECT 响应头过长",
                        ));
                    }
                }
            })
            .await
            .map_err(|_| io::Error::new(ErrorKind::TimedOut, "等待 HTTP CONNECT 响应超时"))?;
            header_end?;

            let status_line = String::from_utf8_lossy(&buf);
            let first_line = status_line.lines().next().unwrap_or("");
            let ok = first_line
                .split_whitespace()
                .nth(1)
                .is_some_and(|code| code == "200");
            if !ok {
                return Err(io::Error::new(
                    ErrorKind::ConnectionRefused,
                    format!("HTTP CONNECT 被拒绝: {first_line}"),
                ));
            }
            Ok(stream)
        }
        ProxyKind::Socks5 => {
            if let Some((ref user, ref pass)) = proxy.auth {
                stream.write_all(&[0x05, 0x02, 0x00, 0x02]).await?;
                let mut method = [0u8; 2];
                stream.read_exact(&mut method).await?;
                if method[0] != 0x05 {
                    return Err(io::Error::new(ErrorKind::InvalidData, "无效的 SOCKS5 响应"));
                }
                match method[1] {
                    0x00 => {}
                    0x02 => {
                        let ub = user.as_bytes();
                        let pb = pass.as_bytes();
                        if ub.len() > 255 || pb.len() > 255 {
                            return Err(io::Error::new(
                                ErrorKind::InvalidInput,
                                "SOCKS5 账号或密码过长",
                            ));
                        }
                        let mut auth_pkt = Vec::with_capacity(3 + ub.len() + pb.len());
                        auth_pkt.push(0x01);
                        auth_pkt.push(ub.len() as u8);
                        auth_pkt.extend_from_slice(ub);
                        auth_pkt.push(pb.len() as u8);
                        auth_pkt.extend_from_slice(pb);
                        stream.write_all(&auth_pkt).await?;
                        let mut auth_res = [0u8; 2];
                        stream.read_exact(&mut auth_res).await?;
                        if auth_res[1] != 0x00 {
                            return Err(io::Error::new(
                                ErrorKind::PermissionDenied,
                                "SOCKS5 认证失败",
                            ));
                        }
                    }
                    _ => {
                        return Err(io::Error::new(
                            ErrorKind::PermissionDenied,
                            "SOCKS5 代理不支持所选认证方式",
                        ))
                    }
                }
            } else {
                stream.write_all(&[0x05, 0x01, 0x00]).await?;
                let mut method = [0u8; 2];
                stream.read_exact(&mut method).await?;
                if method != [0x05, 0x00] {
                    return Err(io::Error::new(
                        ErrorKind::PermissionDenied,
                        "SOCKS5 代理要求认证或协议不匹配",
                    ));
                }
            }

            let ip = target.ip().octets();
            let port = target.port().to_be_bytes();
            let req = [
                0x05, 0x01, 0x00, 0x01, ip[0], ip[1], ip[2], ip[3], port[0], port[1],
            ];
            stream.write_all(&req).await?;
            let mut head = [0u8; 4];
            stream.read_exact(&mut head).await?;
            if head[0] != 0x05 || head[1] != 0x00 {
                return Err(io::Error::new(
                    ErrorKind::ConnectionRefused,
                    format!("SOCKS5 CONNECT 失败 (code={})", head[1]),
                ));
            }
            let drain_len = match head[3] {
                0x01 => 4 + 2,
                0x04 => 16 + 2,
                0x03 => {
                    let mut l = [0u8; 1];
                    stream.read_exact(&mut l).await?;
                    (l[0] as usize) + 2
                }
                _ => {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        "未知的 SOCKS5 地址类型",
                    ))
                }
            };
            let mut discard = vec![0u8; drain_len];
            stream.read_exact(&mut discard).await?;
            Ok(stream)
        }
    }
}

// grammers-session 0.12 stores self/bot flags in bits 0/1 and channel kinds
// in the upper bits. Keep these values independent of the Rust enum layout.
const SELF: i32 = 1;
const BOT: i32 = 2;
const MEGAGROUP: i32 = 4;
const BROADCAST: i32 = 8;
const GIGAGROUP: i32 = 12;
const COMMUNITY: i32 = 16;

impl Session for SqliteSession {
    type Error = Error;

    fn home_dc_id(&self) -> sqlx::Result<i32> {
        self.dc.home_dc_id().map_err(cache_error)
    }

    fn set_home_dc_id(&self, id: i32) -> BoxFuture<'_, sqlx::Result<()>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            let mut tx = db.begin().await?;
            sqlx::query("DELETE FROM dc_home").execute(&mut *tx).await?;
            sqlx::query("INSERT INTO dc_home (dc_id) VALUES (?)")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            self.dc.set_home_dc_id(id).await.map_err(cache_error)
        })
    }

    fn dc_option(&self, id: i32) -> sqlx::Result<Option<DcOption>> {
        let Some(mut opt) = self.dc.dc_option(id).map_err(cache_error)? else {
            return Ok(None);
        };
        if let Some(ref proxy) = self.proxy {
            if !opt.ipv4.ip().is_loopback() && opt.ipv4.port() != 0 {
                if let Some(port) = self.ensure_tunnel(id, opt.ipv4, proxy) {
                    opt.ipv4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
                }
            }
        }
        Ok(Some(opt))
    }

    fn set_dc_option(&self, option: &DcOption) -> BoxFuture<'_, sqlx::Result<()>> {
        let mut to_save = option.clone();
        if to_save.ipv4.ip().is_loopback() {
            if let Ok(Some(real)) = self.dc.dc_option(to_save.id) {
                to_save.ipv4 = real.ipv4;
                to_save.ipv6 = real.ipv6;
            }
        } else if let Ok(guard) = self.tunnels.lock() {
            if let Some(t) = guard.get(&to_save.id) {
                if let Ok(mut w) = t.target.write() {
                    *w = to_save.ipv4;
                }
            }
        }
        Box::pin(async move {
            let mut db = self.db.lock().await;
            sqlx::query(
                "INSERT OR REPLACE INTO dc_option (dc_id, ipv4, ipv6, auth_key) VALUES (?, ?, ?, ?)",
            )
            .bind(to_save.id)
            .bind(to_save.ipv4.to_string())
            .bind(to_save.ipv6.to_string())
            .bind(to_save.auth_key.as_ref().map(|k| k.as_slice()))
            .execute(&mut *db)
            .await?;
            self.dc.set_dc_option(&to_save).await.map_err(cache_error)
        })
    }

    fn peer(&self, peer: PeerId) -> BoxFuture<'_, sqlx::Result<Option<PeerInfo>>> {
        Box::pin(async move {
            let query = match peer.bot_api_dialog_id() {
                Some(id) => {
                    sqlx::query("SELECT peer_id, hash, subtype FROM peer_info WHERE peer_id=?")
                        .bind(id)
                }
                None => sqlx::query(
                    "SELECT peer_id, hash, subtype FROM peer_info WHERE subtype & ? LIMIT 1",
                )
                .bind(SELF),
            };
            let Some(row) = query.fetch_optional(&mut *self.db.lock().await).await? else {
                return Ok(None);
            };
            let auth = row
                .try_get::<Option<i64>, _>("hash")?
                .map(PeerAuth::from_hash);
            let subtype: Option<i32> = row.try_get("subtype")?;
            Ok(Some(match peer.kind() {
                PeerKind::User => PeerInfo::User {
                    id: row.try_get("peer_id")?,
                    auth,
                    bot: subtype.map(|s| s & BOT != 0),
                    is_self: subtype.map(|s| s & SELF != 0),
                },
                PeerKind::Chat => PeerInfo::Chat {
                    id: peer.bare_id_unchecked(),
                },
                PeerKind::Channel => PeerInfo::Channel {
                    id: peer.bare_id_unchecked(),
                    auth,
                    kind: match subtype {
                        Some(MEGAGROUP) => Some(ChannelKind::Megagroup),
                        Some(BROADCAST) => Some(ChannelKind::Broadcast),
                        Some(GIGAGROUP) => Some(ChannelKind::Gigagroup),
                        Some(COMMUNITY) => Some(ChannelKind::Community),
                        _ => None,
                    },
                },
            }))
        })
    }

    fn cache_peer(&self, peer: PeerInfo) -> BoxFuture<'_, sqlx::Result<()>> {
        self.cache_peers(vec![peer])
    }

    fn cache_peers(&self, peers: Vec<PeerInfo>) -> BoxFuture<'_, sqlx::Result<()>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            let mut tx = db.begin().await?;
            for peer in peers {
                // Partial peer updates must not clear previously known flags or hashes.
                let (subtype, mask) = match peer {
                    PeerInfo::User { bot, is_self, .. } => {
                        let bits = i32::from(bot.unwrap_or(false)) * BOT
                            | i32::from(is_self.unwrap_or(false)) * SELF;
                        let mask =
                            i32::from(bot.is_some()) * BOT | i32::from(is_self.is_some()) * SELF;
                        ((mask != 0).then_some(bits), mask)
                    }
                    PeerInfo::Chat { .. } => (None, 0),
                    PeerInfo::Channel { kind, .. } => (
                        kind.map(|k| match { k } {
                            ChannelKind::Megagroup => MEGAGROUP,
                            ChannelKind::Broadcast => BROADCAST,
                            ChannelKind::Gigagroup => GIGAGROUP,
                            ChannelKind::Community => COMMUNITY,
                        }),
                        -1,
                    ),
                };
                sqlx::query(
                    "INSERT INTO peer_info (peer_id, hash, subtype) VALUES (?, ?, ?)
                    ON CONFLICT(peer_id) DO UPDATE SET hash=coalesce(excluded.hash, hash),
                    subtype=CASE WHEN excluded.subtype IS NULL THEN subtype
                        ELSE (coalesce(subtype, 0) & ~?) | excluded.subtype END",
                )
                .bind(peer.id().bot_api_dialog_id_unchecked())
                .bind(peer.auth().map(|a| a.hash()))
                .bind(subtype)
                .bind(mask)
                .execute(&mut *tx)
                .await?;
            }
            tx.commit().await
        })
    }

    fn updates_state(&self) -> BoxFuture<'_, sqlx::Result<UpdatesState>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            let (pts, qts, date, seq) =
                sqlx::query_as("SELECT pts, qts, date, seq FROM update_state LIMIT 1")
                    .fetch_optional(&mut *db)
                    .await?
                    .unwrap_or_default();
            let channels = sqlx::query_as("SELECT peer_id, pts FROM channel_state")
                .fetch_all(&mut *db)
                .await?
                .into_iter()
                .map(|(id, pts)| ChannelState { id, pts })
                .collect();
            Ok(UpdatesState {
                pts,
                qts,
                date,
                seq,
                channels,
            })
        })
    }

    fn set_update_state(&self, update: UpdateState) -> BoxFuture<'_, sqlx::Result<()>> {
        Box::pin(async move {
            let mut db = self.db.lock().await;
            let mut tx = db.begin().await?;
            sqlx::query(
                "INSERT INTO update_state SELECT 0,0,0,0 WHERE NOT EXISTS (SELECT 1 FROM update_state)",
            )
            .execute(&mut *tx)
            .await?;
            let channels = match update {
                UpdateState::All(state) => {
                    sqlx::query("UPDATE update_state SET pts=?, qts=?, date=?, seq=?")
                        .bind(state.pts)
                        .bind(state.qts)
                        .bind(state.date)
                        .bind(state.seq)
                        .execute(&mut *tx)
                        .await?;
                    sqlx::query("DELETE FROM channel_state")
                        .execute(&mut *tx)
                        .await?;
                    state.channels
                }
                UpdateState::Primary { pts, date, seq } => {
                    sqlx::query("UPDATE update_state SET pts=?, date=?, seq=?")
                        .bind(pts)
                        .bind(date)
                        .bind(seq)
                        .execute(&mut *tx)
                        .await?;
                    Vec::new()
                }
                UpdateState::Secondary { qts } => {
                    sqlx::query("UPDATE update_state SET qts=?")
                        .bind(qts)
                        .execute(&mut *tx)
                        .await?;
                    Vec::new()
                }
                UpdateState::Channel { id, pts } => vec![ChannelState { id, pts }],
            };
            for channel in channels {
                sqlx::query("INSERT OR REPLACE INTO channel_state (peer_id, pts) VALUES (?, ?)")
                    .bind(channel.id)
                    .bind(channel.pts)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddrV6;

    #[tokio::test]
    async fn session_survives_reopen_and_partial_updates() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("telegram.session");
        let db = SqliteSession::open(&path, None).await?;
        let mut dc = db.dc_option(1)?.unwrap();
        dc.auth_key = Some([42; 256]);
        db.set_dc_option(&dc).await?;
        db.set_home_dc_id(dc.id).await?;
        let me = PeerInfo::User {
            id: 123,
            auth: None,
            is_self: Some(true),
            bot: Some(false),
        };
        let channel = PeerInfo::Channel {
            id: 234,
            auth: None,
            kind: Some(ChannelKind::Broadcast),
        };
        db.cache_peers(vec![me.clone(), channel.clone()]).await?;
        db.cache_peer(PeerInfo::User {
            id: 123,
            auth: None,
            is_self: None,
            bot: Some(false),
        })
        .await?;
        db.set_update_state(UpdateState::Primary {
            pts: 5,
            date: 6,
            seq: 7,
        })
        .await?;
        db.set_update_state(UpdateState::Secondary { qts: 8 })
            .await?;
        db.set_update_state(UpdateState::Channel { id: 234, pts: 9 })
            .await?;
        drop(db);

        let db = SqliteSession::open(&path, None).await?;
        assert_eq!(db.home_dc_id()?, dc.id);
        assert!(db.dc_option(dc.id)?.unwrap().auth_key == dc.auth_key);
        assert_eq!(db.peer(PeerId::self_user()).await?, Some(me));
        assert_eq!(db.peer(channel.id()).await?, Some(channel));
        assert_eq!(
            db.updates_state().await?,
            UpdatesState {
                pts: 5,
                date: 6,
                seq: 7,
                qts: 8,
                channels: vec![ChannelState { id: 234, pts: 9 }],
            }
        );
        db.set_update_state(UpdateState::All(UpdatesState::default()))
            .await?;
        assert_eq!(db.updates_state().await?, UpdatesState::default());
        drop(db);
        Ok(())
    }

    #[tokio::test]
    async fn http_connect_proxy_tunnels_and_preserves_real_dc_ip(
    ) -> Result<(), Box<dyn std::error::Error>> {
        // Mock target server representing a Telegram DC.
        let dc_listener = TcpListener::bind("127.0.0.1:0").await?;
        let dc_port = dc_listener.local_addr()?.port();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = dc_listener.accept().await {
                let mut buf = [0u8; 4];
                if sock.read_exact(&mut buf).await.is_ok() && &buf == b"PING" {
                    let _ = sock.write_all(b"PONG").await;
                }
            }
        });

        // Mock HTTP CONNECT proxy.
        let proxy_listener = TcpListener::bind("127.0.0.1:0").await?;
        let proxy_port = proxy_listener.local_addr()?.port();
        tokio::spawn(async move {
            if let Ok((mut client, _)) = proxy_listener.accept().await {
                let mut req = Vec::new();
                let mut b = [0u8; 1];
                while client.read(&mut b).await.unwrap_or(0) == 1 {
                    req.push(b[0]);
                    if req.ends_with(b"\r\n\r\n") {
                        break;
                    }
                }
                let text = String::from_utf8_lossy(&req);
                assert!(text.starts_with("CONNECT "));
                client
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await
                    .unwrap();
                let mut upstream = TcpStream::connect(("127.0.0.1", dc_port)).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            }
        });

        // Verify connect_via_proxy directly against HTTP CONNECT.
        let proxy = ParsedProxy::parse(&format!("http://127.0.0.1:{proxy_port}"))?.unwrap();
        let mut tunneled =
            connect_via_proxy(&proxy, SocketAddrV4::new(Ipv4Addr::new(149, 154, 167, 50), 443))
                .await?;
        tunneled.write_all(b"PING").await?;
        let mut reply = [0u8; 4];
        tunneled.read_exact(&mut reply).await?;
        assert_eq!(&reply, b"PONG");

        // Verify SqliteSession returns loopback tunnel port in dc_option() while keeping real IP in SQLite.
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("telegram.session");
        let db = SqliteSession::open(&path, Some(proxy)).await?;
        let real_before = db.dc.dc_option(2)?.unwrap().ipv4;
        assert!(!real_before.ip().is_loopback());

        let mut proxied_dc = db.dc_option(2)?.unwrap();
        assert!(proxied_dc.ipv4.ip().is_loopback());
        proxied_dc.auth_key = Some([7; 256]);
        db.set_dc_option(&proxied_dc).await?;
        db.shutdown_tunnels();
        drop(db);

        let reopened = SqliteSession::open(&path, None).await?;
        let restored = reopened.dc_option(2)?.unwrap();
        assert_eq!(restored.ipv4, real_before);
        assert_eq!(restored.auth_key, Some([7; 256]));
        let _ = SocketAddrV6::new(std::net::Ipv6Addr::LOCALHOST, 0, 0, 0);
        drop(reopened);
        Ok(())
    }
}
