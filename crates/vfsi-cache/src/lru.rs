//! Recently used file blocks and expiring directory listings.
use crate::memory::MemoryPool;
use std::collections::{BTreeSet, HashMap};
use std::hash::Hash;
use std::time::{Duration, Instant};

struct Entry<T> {
    data: T,
    bytes: usize,
    created: Instant,
    stamp: u128,
}

/// A cache for one open file or one filesystem's directory listings.
/// Reads update eviction order without extending the time to live.
pub struct Lru<K: Clone + Hash + Ord, T> {
    entries: HashMap<K, Entry<T>>,
    order: BTreeSet<(u128, K)>,
    // Hits change LRU order but must never renew a listing's lifetime.
    created: BTreeSet<(Instant, K)>,
    clock: u128,
    capacity: usize,
    ttl: Option<Duration>,
    pool: Option<MemoryPool>,
    retained: u64,
}

impl<K: Clone + Hash + Ord, T> Lru<K, T> {
    /// Limit listings by path count. Expiry is measured from insertion.
    pub fn listings(capacity: Option<usize>, ttl: Option<Duration>) -> Self {
        Self {
            entries: HashMap::new(),
            order: BTreeSet::new(),
            created: BTreeSet::new(),
            clock: 0,
            capacity: capacity.unwrap_or(usize::MAX),
            ttl,
            pool: None,
            retained: 0,
        }
    }
    /// Bound blocks by both per-open count and shared payload bytes.
    pub fn blocks(pool: &MemoryPool, capacity: Option<usize>) -> Self {
        let mut cache = Self::listings(capacity, None);
        cache.pool = Some(pool.clone());
        cache
    }
    /// Bound retained payloads by a shared byte budget and expire them
    /// after a fixed lifetime from insertion. Hits do not extend the lifetime.
    pub fn expiring_blocks(pool: &MemoryPool, capacity: Option<usize>, ttl: Duration) -> Self {
        let mut cache = Self::blocks(pool, capacity);
        cache.ttl = Some(ttl);
        cache
    }
    /// Remove one key and release its memory charge.
    pub fn remove(&mut self, key: &K) -> bool {
        let Some(entry) = self.entries.remove(key) else {
            return false;
        };
        self.order.remove(&(entry.stamp, key.clone()));
        if self.ttl.is_some() {
            self.created.remove(&(entry.created, key.clone()));
        }
        if let Some(pool) = &self.pool {
            self.retained -= entry.bytes as u64;
            pool.release(entry.bytes as u64);
        }
        true
    }
    /// Store a complete value. A zero capacity disables retention.
    pub fn insert(&mut self, key: K, value: T, bytes: usize) {
        self.insert_at(key, value, bytes, Instant::now());
    }
    fn insert_at(&mut self, key: K, value: T, bytes: usize, now: Instant) {
        if self.capacity == 0 || self.ttl == Some(Duration::ZERO) {
            return;
        }
        self.remove(&key);
        self.expire(now);
        // Under shared pressure, recycle this open's least recent blocks
        // when that frees enough space. Keep them for oversized requests.
        if let Some(pool) = &self.pool
            && pool.available().saturating_add(self.retained) < bytes as u64
        {
            pool.record_pressure();
            return;
        }
        while self.entries.len() == self.capacity
            || (!self.entries.is_empty()
                && self
                    .pool
                    .as_ref()
                    .is_some_and(|pool| pool.available() < bytes as u64))
        {
            let oldest = self.order.first().unwrap().1.clone();
            self.remove(&oldest);
        }
        if let Some(pool) = &self.pool {
            if !pool.claim(bytes) {
                return;
            }
            self.retained += bytes as u64;
        }
        self.clock += 1;
        self.order.insert((self.clock, key.clone()));
        if self.ttl.is_some() {
            self.created.insert((now, key.clone()));
        }
        self.entries.insert(
            key,
            Entry {
                data: value,
                bytes,
                created: now,
                stamp: self.clock,
            },
        );
    }
    /// Probe without changing eviction order or hit statistics.
    pub fn contains(&self, key: &K) -> bool {
        self.entries
            .get(key)
            .is_some_and(|e| self.ttl.is_none_or(|ttl| e.created.elapsed() < ttl))
    }
    /// Get a live entry and promote it to most recently used.
    pub fn get(&mut self, key: &K) -> Option<&T> {
        let hit = self.contains(key);
        if let Some(pool) = &self.pool {
            pool.record(hit);
        }
        if !hit {
            self.remove(key);
            return None;
        }
        let entry = self.entries.get_mut(key).unwrap();
        self.order.remove(&(entry.stamp, key.clone()));
        self.clock += 1;
        entry.stamp = self.clock;
        self.order.insert((entry.stamp, key.clone()));
        Some(&entry.data)
    }
    fn expire(&mut self, now: Instant) {
        let Some(ttl) = self.ttl else { return };
        while let Some((created, key)) = self.created.first() {
            if now.duration_since(*created) < ttl {
                break;
            }
            self.remove(&key.clone());
        }
    }
    /// Reclaim expired values and count the remaining entries.
    pub fn live_count(&mut self) -> usize {
        self.expire(Instant::now());
        self.entries.len()
    }
    /// Enumerate live keys and reclaim expired entries.
    pub fn keys(&mut self) -> Vec<K> {
        self.live_count();
        self.entries.keys().cloned().collect()
    }
    /// Drop all retained values.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.created.clear();
        if let Some(pool) = &self.pool {
            pool.release(self.retained);
        }
        self.retained = 0;
    }
}
impl<K: Clone + Hash + Ord, T> Drop for Lru<K, T> {
    fn drop(&mut self) {
        if let Some(pool) = &self.pool {
            pool.release(self.retained);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn uncacheable_zero_ttl_blocks_do_not_charge_the_shared_pool() {
        let pool = MemoryPool::new(8);
        let mut cache = Lru::expiring_blocks(&pool, None, Duration::ZERO);
        cache.insert(1, (), 8);
        assert_eq!(pool.stats().retained_bytes, 0);
        assert!(!cache.contains(&1));
    }

    #[test]
    fn expired_blocks_release_shared_memory() {
        let pool = MemoryPool::new(8);
        let mut cache = Lru::expiring_blocks(&pool, None, Duration::from_secs(1));
        cache.insert_at(1, 1, 8, Instant::now() - Duration::from_secs(2));
        assert_eq!(cache.get(&1), None);
        assert_eq!(pool.stats().retained_bytes, 0);
        cache.insert(2, 2, 8);
        assert_eq!(cache.get(&2), Some(&2));
    }
    #[test]
    fn eviction_promotes_hits_and_releases_charges() {
        let pool = MemoryPool::new(8);
        let mut cache = Lru::blocks(&pool, Some(2));
        cache.insert(1, 1, 4);
        cache.insert(2, 2, 4);
        assert_eq!(cache.get(&1), Some(&1));
        cache.insert(3, 3, 4);
        assert_eq!(cache.get(&2), None);
        assert_eq!(pool.stats().retained_bytes, 8);
        cache.insert(1, 4, 2);
        assert_eq!(pool.stats().retained_bytes, 6);
        drop(cache);
        assert_eq!(pool.stats().retained_bytes, 0);
    }
    #[test]
    fn shared_pressure_recycles_only_reclaimable_space() {
        let pool = MemoryPool::new(8);
        let mut cache = Lru::blocks(&pool, None);
        cache.insert(1, 1, 4);
        cache.insert(2, 2, 4);
        cache.insert(3, 3, 4);
        assert!(!cache.contains(&1));
        cache.insert(4, 4, 9);
        assert!(cache.contains(&2) && cache.contains(&3));
        assert_eq!(pool.stats().retained_bytes, 8);
        assert_eq!(pool.stats().pressure, 1);
    }
    #[test]
    fn expired_recent_hit_does_not_evict_a_live_listing() {
        let ttl = Duration::from_secs(60);
        let mut listings = Lru::listings(Some(2), Some(ttl));
        let now = Instant::now();
        listings.insert_at("old", (), 0, now);
        listings.insert_at("live", (), 0, now + ttl / 2);
        assert!(listings.get(&"old").is_some());
        listings.insert_at("new", (), 0, now + ttl);
        assert!(listings.contains(&"live"));
        assert!(!listings.contains(&"old"));
        assert_eq!(listings.live_count(), 2);
        listings.clear();
        assert!(listings.created.is_empty());
    }
    #[test]
    fn expiry_and_disabled_retention() {
        let mut listings = Lru::listings(None, Some(Duration::ZERO));
        listings.insert("dir", (), 0);
        assert!(listings.keys().is_empty());
        assert!(listings.get(&"dir").is_none());
        let mut disabled = Lru::listings(Some(0), None);
        disabled.insert(1, (), 0);
        assert!(!disabled.contains(&1));
    }
}
