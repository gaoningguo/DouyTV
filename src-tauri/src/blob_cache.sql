CREATE TABLE IF NOT EXISTS book_blob_cache (
  kind TEXT NOT NULL,
  cache_key TEXT NOT NULL,
  payload BLOB NOT NULL,
  last_access INTEGER NOT NULL,
  PRIMARY KEY(kind, cache_key)
);
CREATE INDEX IF NOT EXISTS idx_blob_access ON book_blob_cache(kind, last_access);
