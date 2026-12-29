//! Re-export of the deterministic capacity-bounded LRU cache from `canban-ui-kit`.
pub use canban_ui_kit::cache::LruCache;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evicts_least_recently_used_and_promotes_accessed_entries() {
        let mut cache = LruCache::<String, i32>::new(3);
        cache.insert("a".into(), 1);
        cache.insert("b".into(), 2);
        cache.insert("c".into(), 3);
        assert_eq!(cache.len(), 3);

        // Touch `"a"` by `&str` without allocating so `"b"` becomes the oldest entry.
        assert_eq!(cache.get("a"), Some(&1));

        cache.insert("d".into(), 4);
        assert_eq!(cache.len(), 3);
        assert_eq!(
            cache.peek("b"),
            None,
            "oldest untouched entry must be evicted"
        );
        assert_eq!(cache.peek("a"), Some(&1));
        assert_eq!(cache.peek("c"), Some(&3));
        assert_eq!(cache.peek("d"), Some(&4));

        // Updating `"c"` refreshes its recency so `"a"` becomes oldest.
        assert_eq!(cache.insert("c".into(), 30), Some(3));
        cache.insert("e".into(), 5);
        assert_eq!(cache.peek("a"), None);
        assert_eq!(cache.peek("c"), Some(&30));
        assert_eq!(cache.peek("d"), Some(&4));
        assert_eq!(cache.peek("e"), Some(&5));
    }

    #[test]
    fn zero_capacity_discards_inserts() {
        let mut cache = LruCache::<String, i32>::new(0);
        assert_eq!(cache.insert("a".into(), 1), None);
        assert!(cache.is_empty());
        assert_eq!(cache.get("a"), None);
    }
}
