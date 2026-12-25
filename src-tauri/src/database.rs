//! Two released schemas share versions 1–2, but assign different SQL to 3–6.
//! Select the lineage by its exact v3 checksum. SQLx still validates every row.
use sqlx::{
    migrate::{Migrate, MigrateError, Migration, Migrator},
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
    SqlitePool,
};
use tauri::Manager;
use tauri_plugin_sql::{DbInstances, DbPool};

const URI: &str = "sqlite:douytv.db";

fn resolve(m: tauri_plugin_sql::Migration) -> Migration {
    Migration::new(
        m.version,
        m.description.into(),
        m.kind.into(),
        m.sql.into(),
        false,
    )
}

// Frozen SQL from 4461773. Do not reindent: whitespace affects SQLx checksums.
fn original_branch() -> Vec<Migration> {
    use tauri_plugin_sql::{Migration, MigrationKind};
    vec![
        Migration {
            version: 3,
            description: "music: history + playlists + playlist items",
            sql: "
                CREATE TABLE IF NOT EXISTS music_history (
                    song_id TEXT NOT NULL,
                    source TEXT NOT NULL,
                    name TEXT NOT NULL,
                    artist TEXT,
                    album TEXT,
                    cover TEXT,
                    duration_sec REAL NOT NULL DEFAULT 0,
                    position_sec REAL NOT NULL DEFAULT 0,
                    last_played_at INTEGER NOT NULL,
                    play_count INTEGER NOT NULL DEFAULT 1,
                    PRIMARY KEY (song_id, source)
                );
                CREATE INDEX IF NOT EXISTS idx_music_history_recent
                    ON music_history(last_played_at DESC);

                CREATE TABLE IF NOT EXISTS music_playlists (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    description TEXT,
                    cover TEXT,
                    song_count INTEGER NOT NULL DEFAULT 0,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL
                );

                CREATE TABLE IF NOT EXISTS music_playlist_items (
                    playlist_id TEXT NOT NULL,
                    song_id TEXT NOT NULL,
                    source TEXT NOT NULL,
                    position INTEGER NOT NULL,
                    name TEXT NOT NULL,
                    artist TEXT,
                    album TEXT,
                    cover TEXT,
                    duration_sec REAL NOT NULL DEFAULT 0,
                    added_at INTEGER NOT NULL,
                    PRIMARY KEY (playlist_id, song_id, source)
                );
                CREATE INDEX IF NOT EXISTS idx_music_playlist_items_pos
                    ON music_playlist_items(playlist_id, position ASC);
            ",
            kind: MigrationKind::Up,
        },
        Migration {
            version: 4,
            description: "books: shelf + reading progress",
            sql: "
                CREATE TABLE IF NOT EXISTS book_shelf (
                    source_id TEXT NOT NULL,
                    book_id TEXT NOT NULL,
                    title TEXT NOT NULL,
                    author TEXT,
                    cover TEXT,
                    summary TEXT,
                    acquisition_links TEXT NOT NULL DEFAULT '[]',
                    saved_at INTEGER NOT NULL,
                    PRIMARY KEY (source_id, book_id)
                );
                CREATE INDEX IF NOT EXISTS idx_book_shelf_saved
                    ON book_shelf(saved_at DESC);

                CREATE TABLE IF NOT EXISTS book_progress (
                    source_id TEXT NOT NULL,
                    book_id TEXT NOT NULL,
                    locator_type TEXT NOT NULL,
                    locator_value TEXT NOT NULL,
                    chapter_title TEXT,
                    percent REAL NOT NULL DEFAULT 0,
                    updated_at INTEGER NOT NULL,
                    PRIMARY KEY (source_id, book_id)
                );
            ",
            kind: MigrationKind::Up,
        },
        Migration {
            version: 5,
            description: "manga: shelf + reading history",
            sql: "
                CREATE TABLE IF NOT EXISTS manga_shelf (
                    source_id TEXT NOT NULL,
                    manga_id TEXT NOT NULL,
                    title TEXT NOT NULL,
                    cover TEXT,
                    author TEXT,
                    status TEXT,
                    last_chapter_id TEXT,
                    last_chapter_name TEXT,
                    saved_at INTEGER NOT NULL,
                    PRIMARY KEY (source_id, manga_id)
                );
                CREATE INDEX IF NOT EXISTS idx_manga_shelf_saved
                    ON manga_shelf(saved_at DESC);

                CREATE TABLE IF NOT EXISTS manga_history (
                    source_id TEXT NOT NULL,
                    manga_id TEXT NOT NULL,
                    chapter_id TEXT NOT NULL,
                    chapter_name TEXT,
                    page_index INTEGER NOT NULL DEFAULT 0,
                    page_count INTEGER NOT NULL DEFAULT 0,
                    updated_at INTEGER NOT NULL,
                    PRIMARY KEY (source_id, manga_id, chapter_id)
                );
                CREATE INDEX IF NOT EXISTS idx_manga_history_recent
                    ON manga_history(updated_at DESC);
            ",
            kind: MigrationKind::Up,
        },
        Migration {
            version: 6,
            description: "music: favorites table",
            sql: "
                CREATE TABLE IF NOT EXISTS music_favorites (
                    song_id TEXT NOT NULL,
                    source TEXT NOT NULL,
                    name TEXT NOT NULL,
                    artist TEXT,
                    album TEXT,
                    cover TEXT,
                    duration_sec REAL NOT NULL DEFAULT 0,
                    favorited_at INTEGER NOT NULL,
                    PRIMARY KEY (song_id, source)
                );
                CREATE INDEX IF NOT EXISTS idx_music_favorites_recent
                    ON music_favorites(favorited_at DESC);
            ",
            kind: MigrationKind::Up,
        },
    ]
    .into_iter()
    .map(resolve)
    .collect()
}

fn plan(legacy: bool) -> Migrator {
    let mut steps: Vec<_> = crate::migrations().into_iter().map(resolve).collect();
    if legacy {
        // Versions 7–11 are independent of shelves. Only this lineage needs 12.
        let mut bridge = String::from(
            "ALTER TABLE book_shelf RENAME TO legacy_book_shelf;
             ALTER TABLE manga_shelf RENAME TO legacy_manga_shelf;
             ALTER TABLE manga_history RENAME TO legacy_manga_history;",
        );
        for step in steps.splice(2..6, original_branch()) {
            bridge.push_str(&step.sql);
        }
        bridge.push_str(include_str!("legacy_copy.sql"));
        steps.push(Migration::new(
            12,
            "upgrade original shelves and history".into(),
            sqlx::migrate::MigrationType::ReversibleUp,
            bridge.replace("\r\n", "\n").into(),
            false,
        ));
    }
    steps.push(Migration::new(
        13,
        "preserve locator chapter title".into(),
        sqlx::migrate::MigrationType::ReversibleUp,
        "ALTER TABLE book_history ADD COLUMN locator_chapter_title TEXT;".into(),
        false,
    ));
    Migrator {
        migrations: steps.into(),
        ..Migrator::DEFAULT
    }
}

async fn migrate(pool: &SqlitePool) -> Result<(), MigrateError> {
    // SQLite's SQLx migration lock is a no-op. Hold one write transaction across
    // branch detection, DDL, copy and journal updates, including on retry.
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    tx.ensure_migrations_table().await?;
    let applied = tx.list_applied_migrations().await?;
    let legacy = applied
        .iter()
        .any(|row| row.version == 3 && row.checksum == original_branch()[0].checksum);
    plan(legacy).run_direct(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}

// Publish the pool only after a successful upgrade. All windows and the binary
// cache use the SQL plugin's same DbInstances entry, even after a page refresh.
#[tauri::command]
pub async fn open_database(
    app: tauri::AppHandle,
    db: tauri::State<'_, DbInstances>,
) -> Result<(), String> {
    let mut instances = db.0.write().await;
    if instances.contains_key(URI) {
        return Ok(());
    }
    let dir = app.path().app_config_dir().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let options = SqliteConnectOptions::new()
        .filename(dir.join("douytv.db"))
        .create_if_missing(true);
    let pool = SqlitePoolOptions::new()
        .connect_with(options)
        .await
        .map_err(|e| e.to_string())?;
    migrate(&pool).await.map_err(|e| e.to_string())?;
    instances.insert(URI.to_string(), DbPool::Sqlite(pool));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    async fn memory() -> SqlitePool {
        SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap()
    }
    async fn old() -> SqlitePool {
        let pool = memory().await;
        let mut initial = plan(true);
        initial.migrations.to_mut().truncate(6);
        initial.run(&pool).await.unwrap();
        pool
    }
    async fn count(pool: &SqlitePool, query: &str) -> i64 {
        sqlx::query_scalar(query).fetch_one(pool).await.unwrap()
    }
    #[tokio::test]
    async fn current_and_fresh() {
        let pool = memory().await;
        migrate(&pool).await.unwrap();
        migrate(&pool).await.unwrap();
        assert_eq!(count(&pool, "SELECT count(*) FROM app_storage").await, 0);
        assert_eq!(
            count(
                &pool,
                "SELECT count(*) FROM _sqlx_migrations WHERE version=12"
            )
            .await,
            0
        );
        let pool = memory().await;
        let mut current = plan(false);
        current.migrations.to_mut().truncate(7);
        current.run(&pool).await.unwrap();
        migrate(&pool).await.unwrap();
        assert_eq!(
            count(&pool, "SELECT count(byte_size) FROM app_cache").await,
            0
        );
    }
    #[tokio::test]
    async fn upgrade_preserves_originals_and_latest_progress() {
        let pool = old().await;
        assert!(matches!(
            plan(false).run(&pool).await,
            Err(MigrateError::VersionMismatch(3))
        ));
        sqlx::raw_sql(r#"INSERT INTO book_shelf(source_id,book_id,title,saved_at,acquisition_links) VALUES ('s','b','小说',10,'[{"href":"book.epub"}]');
        INSERT INTO book_progress VALUES ('s','b','epub-cfi','cfi','第一章',32,33);
        INSERT INTO manga_shelf(source_id,manga_id,title,saved_at) VALUES ('s','m','漫画',5);
        INSERT INTO manga_history VALUES ('s','m','2','第二章',7,20,22),('s','m','1',NULL,5,20,11);
        INSERT INTO music_favorites(song_id,source,name,favorited_at) VALUES ('x','s','曲',1);"#).execute(&pool).await.unwrap();
        migrate(&pool).await.unwrap();
        migrate(&pool).await.unwrap();
        assert_eq!(count(&pool,"SELECT count(*) FROM book_shelf WHERE item_key='s:b' AND progress_percent=32 AND acquisition_href='book.epub'").await,1);
        assert_eq!(
            count(
                &pool,
                "SELECT count(*) FROM book_history WHERE title='小说' AND locator_value='cfi'"
            )
            .await,
            1
        );
        assert_eq!(
            count(&pool, "SELECT count(*) FROM legacy_manga_history").await,
            2
        );
        assert_eq!(
            count(
                &pool,
                "SELECT count(*) FROM manga_history WHERE chapter_id='2' AND page_index=7"
            )
            .await,
            1
        );
        assert_eq!(
            count(&pool, "SELECT count(*) FROM music_favorites").await,
            1
        );
        assert_eq!(
            count(&pool, "SELECT count(*) FROM book_blob_cache").await,
            0
        );
    }
    #[tokio::test]
    async fn failed_bridge_rolls_back_and_can_retry() {
        let pool = old().await;
        sqlx::query("CREATE TABLE legacy_manga_shelf (x TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        assert!(migrate(&pool).await.is_err());
        assert_eq!(
            count(&pool, "SELECT max(version) FROM _sqlx_migrations").await,
            6
        );
        assert_eq!(
            count(&pool, "SELECT count(saved_at) FROM book_shelf").await,
            0
        );
        sqlx::query("DROP TABLE legacy_manga_shelf")
            .execute(&pool)
            .await
            .unwrap();
        migrate(&pool).await.unwrap();
    }
    #[tokio::test]
    async fn rejects_unknown_history() {
        let pool = old().await;
        sqlx::query("UPDATE _sqlx_migrations SET checksum=x'01' WHERE version=4")
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            migrate(&pool).await,
            Err(MigrateError::VersionMismatch(4))
        ));
        assert_eq!(
            count(&pool, "SELECT max(version) FROM _sqlx_migrations").await,
            6
        );
    }
}
