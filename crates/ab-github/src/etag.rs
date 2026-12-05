//! In-memory ETag cache for conditional polling.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde_json::Value;

/// One cached page: its validator, decoded body and next-page link.
#[derive(Clone, Debug, PartialEq)]
pub struct CachedPage {
    pub etag: String,
    pub body: Value,
    pub link_next: Option<String>,
}

/// Thread-safe in-memory cache keyed by full (normalized) request URL. Locks
/// are only held for the duration of a `get`/`put`, never across IO.
#[derive(Default)]
pub struct EtagCache {
    inner: Mutex<HashMap<String, CachedPage>>,
}

impl fmt::Debug for EtagCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EtagCache")
            .field("len", &self.len())
            .finish()
    }
}

impl EtagCache {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, CachedPage>> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn get(&self, url: &str) -> Option<CachedPage> {
        self.lock().get(url).cloned()
    }

    pub fn put(&self, url: impl Into<String>, page: CachedPage) {
        self.lock().insert(url.into(), page);
    }

    pub fn remove(&self, url: &str) -> Option<CachedPage> {
        self.lock().remove(url)
    }

    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    pub fn clear(&self) {
        self.lock().clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let cache = EtagCache::new();
        assert!(cache.is_empty());
        let page = CachedPage {
            etag: "W/\"abc\"".into(),
            body: serde_json::json!([1, 2]),
            link_next: Some("https://api.github.com/x?page=2".into()),
        };
        cache.put("https://api.github.com/x", page.clone());
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.get("https://api.github.com/x"), Some(page.clone()));
        assert_eq!(cache.get("https://api.github.com/y"), None);
        assert_eq!(cache.remove("https://api.github.com/x"), Some(page));
        cache.put(
            "a",
            CachedPage {
                etag: "e".into(),
                body: Value::Null,
                link_next: None,
            },
        );
        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(format!("{cache:?}"), "EtagCache { len: 0 }");
    }
}
