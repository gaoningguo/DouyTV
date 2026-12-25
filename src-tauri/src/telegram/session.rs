//! Keep grammers' v1 telegram.session format, but use the same SQLite library
//! as tauri-plugin-sql. The session stays separate from the application DB.
use std::path::Path;

use grammers_session::{
    storages::MemorySession,
    types::{
        ChannelKind, ChannelState, DcOption, PeerAuth, PeerId, PeerInfo, PeerKind, UpdateState,
        UpdatesState,
    },
    BoxFuture, Session, SessionData,
};
use sqlx::{sqlite::SqliteConnectOptions, Connection, Error, Executor, Row, SqliteConnection};
use tokio::sync::Mutex;

pub(super) struct SqliteSession {
    db: Mutex<SqliteConnection>,
    // grammers needs synchronous access to the current datacenter.
    dc: MemorySession,
}

fn cache_error(e: grammers_session::storages::MemorySessionError) -> Error {
    Error::Protocol(e.to_string())
}

impl SqliteSession {
    pub(super) async fn open(path: impl AsRef<Path>) -> sqlx::Result<Self> {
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
                tx.execute("
                    CREATE TABLE dc_home (dc_id INTEGER PRIMARY KEY NOT NULL);
                    CREATE TABLE dc_option (dc_id INTEGER PRIMARY KEY NOT NULL,
                        ipv4 TEXT NOT NULL, ipv6 TEXT NOT NULL, auth_key BLOB);
                    CREATE TABLE peer_info (peer_id INTEGER PRIMARY KEY NOT NULL, hash INTEGER, subtype INTEGER);
                    CREATE TABLE update_state (pts INTEGER NOT NULL, qts INTEGER NOT NULL,
                        date INTEGER NOT NULL, seq INTEGER NOT NULL);
                    CREATE TABLE channel_state (peer_id INTEGER PRIMARY KEY NOT NULL, pts INTEGER NOT NULL);
                    PRAGMA user_version = 1;
                ").await?;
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
            let key: Option<Vec<u8>> = row.try_get("auth_key")?;
            data.dc_options.insert(
                id,
                DcOption {
                    id,
                    ipv4: row
                        .try_get::<&str, _>("ipv4")?
                        .parse()
                        .map_err(|e| Error::Decode(Box::new(e)))?,
                    ipv6: row
                        .try_get::<&str, _>("ipv6")?
                        .parse()
                        .map_err(|e| Error::Decode(Box::new(e)))?,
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
        })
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
        self.dc.dc_option(id).map_err(cache_error)
    }

    fn set_dc_option(&self, option: &DcOption) -> BoxFuture<'_, sqlx::Result<()>> {
        let option = option.clone();
        Box::pin(async move {
            let mut db = self.db.lock().await;
            sqlx::query("INSERT OR REPLACE INTO dc_option (dc_id, ipv4, ipv6, auth_key) VALUES (?, ?, ?, ?)")
                .bind(option.id).bind(option.ipv4.to_string()).bind(option.ipv6.to_string())
                .bind(option.auth_key.as_ref().map(|k| k.as_slice())).execute(&mut *db).await?;
            self.dc.set_dc_option(&option).await.map_err(cache_error)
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
                        kind.map(|k| match k {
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
            sqlx::query("INSERT INTO update_state SELECT 0,0,0,0 WHERE NOT EXISTS (SELECT 1 FROM update_state)")
                .execute(&mut *tx).await?;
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

    #[tokio::test]
    async fn session_survives_reopen_and_partial_updates() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("telegram.session");
        let db = SqliteSession::open(&path).await?;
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
        db.db.into_inner().close().await?;

        let db = SqliteSession::open(&path).await?;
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
        db.db.into_inner().close().await?;
        Ok(())
    }
}
