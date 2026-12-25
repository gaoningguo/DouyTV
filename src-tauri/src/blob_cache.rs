//! Store the raw IPC frame unchanged: little-endian metadata length, JSON, bytes.
use sqlx::SqlitePool;
use tauri::ipc::{InvokeBody, Request, Response};
use tauri_plugin_sql::{DbInstances, DbPool};

async fn pool(db: &DbInstances) -> Result<SqlitePool, String> {
    match db.0.read().await.get("sqlite:douytv.db") {
        Some(DbPool::Sqlite(pool)) => Ok(pool.clone()),
        None => Err("database not loaded".into()),
    }
}

async fn store(
    pool: &SqlitePool,
    kind: &str,
    key: &str,
    payload: &[u8],
    count: i64,
    budget: i64,
) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT OR REPLACE INTO book_blob_cache(kind,cache_key,payload,last_access)
        VALUES(?,?,?,(SELECT coalesce(max(last_access),0)+1 FROM book_blob_cache WHERE kind=?))",
    )
    .bind(kind)
    .bind(key)
    .bind(payload)
    .bind(kind)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "DELETE FROM book_blob_cache WHERE rowid IN (
        SELECT id FROM (SELECT rowid AS id, row_number() OVER recent AS pos,
            sum(length(payload)) OVER recent AS used FROM book_blob_cache WHERE kind=?
            WINDOW recent AS (ORDER BY last_access DESC, rowid DESC)) WHERE pos > ? OR used > ?)",
    )
    .bind(kind)
    .bind(count)
    .bind(budget)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

#[derive(serde::Deserialize)]
struct Header {
    kind: String,
    key: String,
}

fn header(bytes: &[u8]) -> Option<Header> {
    let n = u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?) as usize;
    if n > 65536 {
        return None;
    }
    serde_json::from_slice(bytes.get(4..4 + n)?).ok()
}

#[tauri::command]
pub async fn book_blob_put(
    db: tauri::State<'_, DbInstances>,
    request: Request<'_>,
) -> Result<bool, String> {
    let InvokeBody::Raw(bytes) = request.body() else {
        return Err("expected binary data".into());
    };
    let Header { kind, key } = header(bytes).ok_or("invalid metadata")?;
    let (count, budget) = match kind.as_str() {
        "files" => (40, 512 * 1024 * 1024),
        "ttsChunks" => (400, 128 * 1024 * 1024),
        _ => return Err("invalid kind".into()),
    };
    if bytes.len() as i64 > budget {
        return Ok(false);
    }
    store(&pool(&db).await?, &kind, &key, bytes, count, budget)
        .await
        .map_err(|e| e.to_string())?;
    Ok(true)
}

async fn load(pool: &SqlitePool, kind: &str, key: &str) -> sqlx::Result<Option<Vec<u8>>> {
    sqlx::query_scalar("UPDATE book_blob_cache SET last_access=(SELECT max(last_access)+1 FROM book_blob_cache WHERE kind=?)
        WHERE kind=? AND cache_key=? RETURNING payload")
        .bind(kind).bind(kind).bind(key).fetch_optional(pool).await
}

#[tauri::command]
pub async fn book_blob_get(
    db: tauri::State<'_, DbInstances>,
    kind: String,
    key: String,
) -> Result<Response, String> {
    let bytes = load(&pool(&db).await?, &kind, &key)
        .await
        .map_err(|e| e.to_string())?;
    Ok(Response::new(bytes.unwrap_or_default()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn binary_lru() -> sqlx::Result<()> {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await?;
        sqlx::raw_sql(include_str!("blob_cache.sql"))
            .execute(&pool)
            .await?;
        let data = [0, 255, 128, 1];
        for key in ["a", "b"] {
            store(&pool, "files", key, &data, 2, 8).await?;
        }
        assert_eq!(load(&pool, "files", "a").await?, Some(data.to_vec()));
        store(&pool, "files", "c", &data, 2, 8).await?;
        assert_eq!(load(&pool, "files", "b").await?, None);
        store(&pool, "ttsChunks", "a", &data, 2, 8).await?;
        store(&pool, "files", "d", &[1; 6], 4, 8).await?;
        assert_eq!(load(&pool, "files", "a").await?, None);
        assert_eq!(load(&pool, "ttsChunks", "a").await?, Some(data.to_vec()));
        assert!(header(&[255; 4]).is_none());
        Ok(())
    }
}
