#![cfg(kode_bridge_loom)]

// Compile the cache in this test crate with a Loom mutex. The library keeps
// using parking_lot, and leases retain their native Arc/Weak lifetime semantics.
extern crate self as parking_lot;

#[path = "../src/parser_cache.rs"]
pub mod parser_cache;

pub struct Mutex<T>(loom::sync::Mutex<T>);

impl<T> Mutex<T> {
    pub fn new(value: T) -> Self {
        Self(loom::sync::Mutex::new(value))
    }

    pub fn lock(&self) -> loom::sync::MutexGuard<'_, T> {
        self.0.lock().unwrap()
    }
}

#[test]
fn warming_and_competing_returns_keep_the_cache_bounded() {
    let mut model = loom::model::Builder::new();
    model.max_threads = 3;
    model.preemption_bound = Some(2);
    model.check(|| {
        let cache = parser_cache::HttpParserCache::new(1);
        cache.warm_up(1);
        let first = cache.get();
        let second = cache.get();
        assert_eq!(cache.size(), 0);

        let one = loom::thread::spawn(move || drop(first));
        let two = loom::thread::spawn(move || drop(second));
        cache.warm_up(1);
        one.join().unwrap();
        two.join().unwrap();
        assert_eq!(cache.size(), 1);
    });
}
