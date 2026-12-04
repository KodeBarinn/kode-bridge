use bytes::Bytes;
use kode_bridge::parser_cache::{CacheKey, CachedResponse, ResponseCache};
use std::time::{Duration, Instant};

fn response(body: &'static str, cached_at: Instant) -> CachedResponse {
    CachedResponse {
        status_code: 200,
        headers: Vec::new(),
        body: Bytes::from_static(body.as_bytes()),
        cached_at,
        expires_at: None,
    }
}

#[test]
fn zero_capacity_keeps_the_cache_empty() {
    let cache = ResponseCache::new(0, Duration::from_secs(1));
    let key = CacheKey::new("GET", "/a", &[]);
    cache.put(key.clone(), response("a", Instant::now()));
    assert!(cache.get(&key).is_none());
    assert_eq!(cache.stats().entries, 0);
}

#[test]
fn replacing_an_entry_at_capacity_preserves_the_other_entries() {
    let cache = ResponseCache::new(2, Duration::from_secs(1));
    let first = CacheKey::new("GET", "/first", &[]);
    let second = CacheKey::new("GET", "/second", &[]);
    let now = Instant::now();
    cache.put(first.clone(), response("first", now));
    cache.put(second.clone(), response("old", now + Duration::from_secs(1)));
    cache.put(second.clone(), response("new", now + Duration::from_secs(2)));

    assert_eq!(cache.get(&first).map(|r| r.body), Some(Bytes::from_static(b"first")));
    assert_eq!(cache.get(&second).map(|r| r.body), Some(Bytes::from_static(b"new")));
}

#[test]
fn bounded_histories_match_oldest_write_eviction() {
    let keys = ["/a", "/b", "/c"].map(|path| CacheKey::new("GET", path, &[]));
    let actions = 2 * keys.len(); // One read and one write for each key.
    let start = Instant::now();
    for capacity in 0..=keys.len() {
        for history in 0..actions.pow(4) {
            let cache = ResponseCache::new(capacity, Duration::from_secs(1));
            // Oldest write first. Reads preserve order and replacing a key moves it to the end.
            let mut model: Vec<(usize, Bytes)> = Vec::new();
            let mut remaining = history;
            for step in 0..4 {
                let action = remaining % actions;
                remaining /= actions;
                let key = action % keys.len();
                if action < keys.len() {
                    let entry = response(
                        ["one", "two", "three", "four"][step],
                        start + Duration::from_secs(step as u64),
                    );
                    model.retain(|(id, _)| *id != key);
                    model.push((key, entry.body.clone()));
                    if model.len() > capacity {
                        model.remove(0);
                    }
                    cache.put(keys[key].clone(), entry);
                } else {
                    let expected = model
                        .iter()
                        .find(|(id, _)| *id == key)
                        .map(|(_, body)| body.clone());
                    assert_eq!(cache.get(&keys[key]).map(|r| r.body), expected);
                }

                assert_eq!(
                    cache.stats().entries,
                    model.len(),
                    "capacity {capacity}, history {history}, step {step}"
                );
                for (id, key) in keys.iter().enumerate() {
                    let expected = model
                        .iter()
                        .find(|(index, _)| *index == id)
                        .map(|(_, body)| body.clone());
                    assert_eq!(
                        cache.get(key).map(|r| r.body),
                        expected,
                        "capacity {capacity}, history {history}, step {step}, key {id}"
                    );
                }
            }
        }
    }
}
