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

#[derive(Debug)]
struct Entry {
    page: CachedPage,
    /// Read or written since the last [`EtagCache::sweep_untouched`].
    touched: bool,
}

/// Thread-safe in-memory cache keyed by full (normalized) request URL. Locks
/// are only held for the duration of a `get`/`put`, never across IO.
///
/// A long-lived poller bounds the cache with [`EtagCache::sweep_untouched`]:
/// entries neither read nor written since the previous sweep are dropped.
#[derive(Default)]
pub struct EtagCache {
    inner: Mutex<HashMap<String, Entry>>,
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

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Entry>> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The cached page for `url`; marks it touched.
    pub fn get(&self, url: &str) -> Option<CachedPage> {
        self.lock().get_mut(url).map(|e| {
            e.touched = true;
            e.page.clone()
        })
    }

    /// Stores (or replaces) the page for `url`; marks it touched.
    pub fn put(&self, url: impl Into<String>, page: CachedPage) {
        self.lock().insert(
            url.into(),
            Entry {
                page,
                touched: true,
            },
        );
    }

    pub fn remove(&self, url: &str) -> Option<CachedPage> {
        self.lock().remove(url).map(|e| e.page)
    }

    /// Drops every entry not read or written since the previous sweep and
    /// clears the touched flag on the survivors. Returns how many were
    /// dropped.
    pub fn sweep_untouched(&self) -> usize {
        let mut map = self.lock();
        let before = map.len();
        map.retain(|_, e| std::mem::replace(&mut e.touched, false));
        before - map.len()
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

    fn page(etag: &str) -> CachedPage {
        CachedPage {
            etag: etag.into(),
            body: Value::Null,
            link_next: None,
        }
    }

    #[test]
    fn sweep_drops_entries_untouched_since_the_last_sweep() {
        let cache = EtagCache::new();
        cache.put("a", page("1"));
        cache.put("b", page("2"));
        cache.put("c", page("3"));
        // Everything was touched by its `put`.
        assert_eq!(cache.sweep_untouched(), 0);
        assert_eq!(cache.len(), 3);
        // Read `a`, rewrite `b`, leave `c` alone.
        assert!(cache.get("a").is_some());
        cache.put("b", page("2b"));
        assert_eq!(cache.sweep_untouched(), 1);
        assert_eq!(cache.get("c"), None);
        assert_eq!(cache.get("b").unwrap().etag, "2b");
        // `a` was not touched since the last sweep (only `b` was just read).
        assert_eq!(cache.sweep_untouched(), 1);
        assert!(cache.get("a").is_none());
        assert_eq!(cache.len(), 1);
        // A miss creates nothing; `b` was last touched before that sweep.
        assert_eq!(cache.get("zzz"), None);
        assert_eq!(cache.sweep_untouched(), 1);
        assert!(cache.is_empty());
    }
}
