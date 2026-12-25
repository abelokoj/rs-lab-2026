//! A shared cache of decoded resources with a byte limit.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::hash::{BuildHasher, Hash, RandomState};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// Independent parts of the cache. More parts make it rarer that two threads want the same lock.
const SHARDS: usize = 16;

/// Keeps recently used values, up to a total cost in bytes.
///
/// When the total passes the limit, the least recently used values of the whole cache leave first.
/// Values still in use elsewhere stay alive through their [`Arc`]. All methods take `&self`; share
/// the cache itself in an [`Arc`].
///
/// # Examples
///
/// ```
/// use rupdf_core::Cache;
/// use std::sync::Arc;
///
/// let cache = Cache::new(1024);
/// let value = cache.insert("glyph", Arc::new(vec![0_u8; 100]), 100);
/// assert!(Arc::ptr_eq(&value, &cache.get(&"glyph").expect("just inserted")));
/// ```
pub struct Cache<K, V> {
    shards: [Mutex<Shard<K, V>>; SHARDS],
    hasher: RandomState,
    max_bytes: usize,
    bytes: AtomicUsize,
    /// Counts uses; each entry remembers the count at its last use.
    clock: AtomicU64,
}

struct Shard<K, V> {
    entries: HashMap<K, Entry<V>>,
    /// Keys by last use, oldest first. Always holds exactly the keys of `entries`.
    by_age: BTreeMap<u64, K>,
}

struct Entry<V> {
    value: Arc<V>,
    cost: usize,
    last_use: u64,
}

impl<K, V> Default for Shard<K, V> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            by_age: BTreeMap::new(),
        }
    }
}

impl<K, V> Cache<K, V> {
    /// Creates a cache that holds values costing at most `max_bytes` together; 0 turns it off.
    #[must_use]
    pub fn new(max_bytes: usize) -> Self {
        Self {
            shards: std::array::from_fn(|_| Mutex::default()),
            hasher: RandomState::new(),
            max_bytes,
            bytes: AtomicUsize::new(0),
            clock: AtomicU64::new(0),
        }
    }

    /// Returns the total cost of the values held now.
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.bytes.load(Ordering::Relaxed)
    }

    /// Drops every value.
    pub fn clear(&self) {
        for shard in &self.shards {
            let removed = std::mem::take(&mut *lock(shard));
            for entry in removed.entries.values() {
                self.bytes.fetch_sub(entry.cost, Ordering::Relaxed);
            }
        }
    }

    fn tick(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::Relaxed)
    }
}

impl<K: Hash + Eq + Clone, V> Cache<K, V> {
    /// Returns the value stored under `key` and marks it as recently used.
    #[must_use]
    pub fn get(&self, key: &K) -> Option<Arc<V>> {
        lock(self.shard(key)).touch(key, self.tick())
    }

    /// Stores `value` and returns the value to use from now on.
    ///
    /// If another thread stored one under `key` first, that one is kept and returned, so all
    /// threads share it. `cost` is the memory the value takes, in bytes. A value that costs more
    /// than the whole limit is returned but not kept.
    pub fn insert(&self, key: K, value: Arc<V>, cost: usize) -> Arc<V> {
        // A free value would escape the limit, so everything costs something.
        let cost = cost.max(1);
        {
            let mut shard = lock(self.shard(&key));
            let now = self.tick();
            if let Some(existing) = shard.touch(&key, now) {
                return existing;
            }
            if cost > self.max_bytes {
                return value;
            }
            shard.by_age.insert(now, key.clone());
            let entry = Entry {
                value: Arc::clone(&value),
                cost,
                last_use: now,
            };
            shard.entries.insert(key, entry);
            // Counted under the lock, so nobody can subtract the cost before it was added.
            self.bytes.fetch_add(cost, Ordering::Relaxed);
        }
        while self.bytes() > self.max_bytes && self.evict_oldest() {}
        value
    }

    /// Removes and returns the value stored under `key`.
    pub fn remove(&self, key: &K) -> Option<Arc<V>> {
        let mut shard = lock(self.shard(key));
        let entry = shard.entries.remove(key)?;
        shard.by_age.remove(&entry.last_use);
        self.bytes.fetch_sub(entry.cost, Ordering::Relaxed);
        Some(entry.value)
    }

    /// Drops the least recently used value; `false` when there was none.
    fn evict_oldest(&self) -> bool {
        let oldest = self
            .shards
            .iter()
            .filter_map(|shard| {
                let last_use = *lock(shard).by_age.first_key_value()?.0;
                Some((last_use, shard))
            })
            .min_by_key(|(last_use, _)| *last_use);
        let Some((_, shard)) = oldest else {
            return false;
        };
        // Another thread may have emptied the shard meanwhile; the caller then looks again.
        let removed = {
            let mut shard = lock(shard);
            let removed = shard
                .by_age
                .pop_first()
                .and_then(|(_, key)| shard.entries.remove(&key));
            if let Some(entry) = &removed {
                self.bytes.fetch_sub(entry.cost, Ordering::Relaxed);
            }
            removed
        };
        // Dropping a large value can be slow, so it happens after the lock is released.
        drop(removed);
        true
    }

    fn shard(&self, key: &K) -> &Mutex<Shard<K, V>> {
        let hash = self.hasher.hash_one(key);
        &self.shards[(hash % SHARDS as u64) as usize]
    }
}

impl<K: Hash + Eq + Clone, V> Shard<K, V> {
    fn touch(&mut self, key: &K, now: u64) -> Option<Arc<V>> {
        let entry = self.entries.get_mut(key)?;
        if let Some(key) = self.by_age.remove(&entry.last_use) {
            self.by_age.insert(now, key);
        }
        entry.last_use = now;
        Some(Arc::clone(&entry.value))
    }
}

impl<K, V> fmt::Debug for Cache<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cache")
            .field("bytes", &self.bytes())
            .field("max_bytes", &self.max_bytes)
            .finish_non_exhaustive()
    }
}

fn lock<K, V>(shard: &Mutex<Shard<K, V>>) -> MutexGuard<'_, Shard<K, V>> {
    shard.lock().expect("cache lock poisoned")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_least_recently_used_value_leaves_first() {
        let cache = Cache::new(100);
        cache.insert(1, Arc::new("one"), 40);
        cache.insert(2, Arc::new("two"), 40);
        assert!(cache.get(&1).is_some());
        cache.insert(3, Arc::new("three"), 40);
        assert!(cache.get(&2).is_none());
        assert!(cache.get(&1).is_some() && cache.get(&3).is_some());
        assert_eq!(cache.bytes(), 80);
    }

    #[test]
    fn the_first_value_under_a_key_wins() {
        let cache = Cache::new(100);
        let first = cache.insert("k", Arc::new(1), 10);
        let second = cache.insert("k", Arc::new(2), 10);
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(cache.bytes(), 10);
        assert_eq!(cache.remove(&"k").as_deref(), Some(&1));
        assert_eq!(cache.bytes(), 0);
    }

    #[test]
    fn oversized_values_are_returned_but_not_kept() {
        let cache = Cache::new(100);
        cache.insert("small", Arc::new(1), 50);
        assert_eq!(*cache.insert("big", Arc::new(2), 101), 2);
        assert!(cache.get(&"big").is_none() && cache.get(&"small").is_some());
        cache.clear();
        assert_eq!(cache.bytes(), 0);
        assert!(cache.get(&"small").is_none());
    }

    #[test]
    fn many_threads_stay_within_the_limit() {
        let cache = Cache::new(1000);
        std::thread::scope(|scope| {
            for thread in 0..8_usize {
                let cache = &cache;
                scope.spawn(move || {
                    for step in 0..2000_usize {
                        let key = (step * 7 + thread) % 300;
                        let value = cache
                            .get(&key)
                            .unwrap_or_else(|| cache.insert(key, Arc::new(key), 10 + key % 13));
                        assert_eq!(*value, key);
                    }
                });
            }
        });
        assert!(cache.bytes() <= 1000, "{} bytes", cache.bytes());
        cache.clear();
        assert_eq!(cache.bytes(), 0);
    }
}
