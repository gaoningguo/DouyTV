//! Process-local TTL/LRU for rebuildable responses. Never persisted.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_ENTRIES: usize = 512;
struct Entry {
    data: Arc<str>,
    expires: Instant,
    accessed: u64,
}
#[derive(Default)]
struct Cache {
    entries: HashMap<String, Entry>,
    bytes: usize,
    tick: u64,
}
impl Cache {
    fn remove(&mut self, key: &str) {
        if let Some(entry) = self.entries.remove(key) {
            self.bytes -= key.len() + entry.data.len();
        }
    }
    fn get(&mut self, key: &str, now: Instant) -> Option<Arc<str>> {
        let entry = self.entries.get_mut(key)?;
        if entry.expires <= now {
            self.remove(key);
            return None;
        }
        self.tick += 1;
        entry.accessed = self.tick;
        Some(entry.data.clone())
    }
    fn put(&mut self, key: String, data: Arc<str>, ttl_ms: u64, now: Instant) {
        self.remove(&key);
        let size = key.len() + data.len();
        if ttl_ms == 0 || size > MAX_BYTES / 4 {
            return;
        }
        let bytes = &mut self.bytes;
        self.entries.retain(|key, entry| {
            if entry.expires > now {
                return true;
            }
            *bytes -= key.len() + entry.data.len();
            false
        });
        while self.bytes + size > MAX_BYTES || self.entries.len() >= MAX_ENTRIES {
            let Some((oldest, _)) = self.entries.iter().min_by_key(|(_, entry)| entry.accessed)
            else {
                break;
            };
            self.remove(&oldest.clone());
        }
        self.tick += 1;
        self.bytes += size;
        self.entries.insert(
            key,
            Entry {
                data,
                expires: now + Duration::from_millis(ttl_ms.min(86_400_000)),
                accessed: self.tick,
            },
        );
    }
}
#[derive(Default)]
pub struct HotCache(Mutex<Cache>);

#[tauri::command]
pub async fn hot_cache_get(
    state: tauri::State<'_, HotCache>,
    key: String,
) -> Result<Option<String>, String> {
    let value = state
        .0
        .lock()
        .map_err(|e| e.to_string())?
        .get(&key, Instant::now());
    Ok(value.map(|s| s.to_string()))
}
#[tauri::command]
pub async fn hot_cache_put(
    state: tauri::State<'_, HotCache>,
    key: String,
    value: String,
    ttl_ms: u64,
) -> Result<(), String> {
    let data = Arc::from(value);
    state
        .0
        .lock()
        .map_err(|e| e.to_string())?
        .put(key, data, ttl_ms, Instant::now());
    Ok(())
}
#[tauri::command]
pub fn hot_cache_clear(state: tauri::State<'_, HotCache>) {
    if let Ok(mut cache) = state.0.lock() {
        *cache = Cache::default();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn expiry_replacement_and_lru() {
        let mut cache = Cache::default();
        let now = Instant::now();
        cache.put("a".into(), "abc".into(), 100, now);
        cache.put("a".into(), "x".into(), 1, now);
        assert_eq!(cache.bytes, 2);
        assert_eq!(cache.get("a", now + Duration::from_millis(1)), None);
        assert_eq!(cache.bytes, 0);
        for id in 0..MAX_ENTRIES {
            cache.put(id.to_string(), "x".into(), 500, now);
        }
        assert!(cache.get("0", now).is_some());
        cache.put("new".into(), "y".into(), 500, now);
        assert_eq!(cache.get("1", now), None);
        assert!(cache.get("0", now).is_some());
        assert_eq!(cache.entries.len(), MAX_ENTRIES);
    }
    #[test]
    fn byte_bound() {
        let mut cache = Cache::default();
        let data: Arc<str> = "x".repeat(MAX_BYTES / 4 - 1).into();
        for id in 0..6 {
            cache.put(id.to_string(), data.clone(), 100, Instant::now());
        }
        assert_eq!(cache.bytes, MAX_BYTES);
        assert_eq!(cache.entries.len(), 4);
    }
}
