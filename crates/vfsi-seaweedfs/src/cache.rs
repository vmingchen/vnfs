//! Per-client snapshots. Keep only projected metadata and complete file bytes.
//! Never retain a batch's routes, credentials or other paths through an entry.
use super::*;
use std::time::Duration;
use vfsi_cache::{lru::Lru, memory::MemoryPool};

#[derive(Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    File(String),
    Listing(String),
}
enum Value {
    File(Arc<Entry>, Option<Arc<Vec<u8>>>),
    Listing(Arc<Vec<Entry>>),
}

pub(super) struct Cache {
    lru: Lru<Key, Value>,
    limit: usize,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Use {
    Fresh,
    ReadOnlyOpen,
    Attrs,
    Read,
}

// Only fields used by attributes(). In particular, do not keep inline data.
pub(super) fn project(e: &Entry) -> Entry {
    let mut attributes = e.attributes.clone();
    if let Some(a) = &mut attributes {
        a.file_size = size(e);
    }
    Entry {
        name: e.name.clone(),
        hard_link_counter: e.hard_link_counter,
        is_directory: e.is_directory,
        attributes,
        ..Default::default()
    }
}
fn charge(e: &Entry) -> usize {
    std::mem::size_of::<Entry>() + prost::Message::encoded_len(e)
}
// The LRU keeps the key in the value map, the eviction order and the
// expiry index. Charge fixed storage even for empty directory listings.
const ARC_HEADER: usize = 2 * std::mem::size_of::<usize>();
const SHARED_VEC_STORAGE: usize = ARC_HEADER + std::mem::size_of::<Vec<Entry>>();
fn overhead(path: &str) -> usize {
    std::mem::size_of::<Value>() + 3 * (std::mem::size_of::<Key>() + path.len())
}
impl Cache {
    pub fn new(limit: usize, ttl: Duration) -> Self {
        Self {
            limit,
            lru: Lru::expiring_blocks(&MemoryPool::new(limit as u64), Some(16384), ttl),
        }
    }
    pub fn clear(&mut self) {
        self.lru.clear()
    }
    pub fn file(&mut self, path: &str, usage: Use) -> Option<Object> {
        let Value::File(entry, bytes) = self.lru.get(&Key::File(path.into()))? else {
            return None;
        };
        if usage == Use::Read && bytes.is_none() {
            return None;
        }
        Some(Object {
            refresh_path: None,
            entry: entry.clone(),
            routes: Default::default(),
            cached: bytes.clone(),
        })
    }
    pub fn store(&mut self, path: String, e: &Entry, data: Option<&Vec<u8>>) {
        if metadata(e).is_err() {
            return;
        }
        let entry = project(e);
        let bytes = charge(&entry)
            + ARC_HEADER
            + overhead(&path)
            + data.map_or(0, |v| v.len() + SHARED_VEC_STORAGE);
        if bytes <= self.limit {
            self.lru.insert(
                Key::File(path),
                Value::File(Arc::new(entry), data.map(|v| Arc::new(v.clone()))),
                bytes,
            );
        }
    }
    pub fn listing(&mut self, path: &str) -> Option<Arc<Vec<Entry>>> {
        let Value::Listing(entries) = self.lru.get(&Key::Listing(path.into()))? else {
            return None;
        };
        // Never mix cached and live pages in one traversal.
        Some(entries.clone())
    }
    pub fn store_listing(&mut self, path: &str, entries: &Arc<Vec<Entry>>) {
        if entries.iter().any(|e| metadata(e).is_err()) {
            return;
        }
        let unused = (entries.capacity() - entries.len()) * std::mem::size_of::<Entry>();
        let bytes = overhead(path)
            + SHARED_VEC_STORAGE
            + unused
            + entries.iter().map(charge).sum::<usize>();
        if bytes <= self.limit {
            self.lru.insert(
                Key::Listing(path.into()),
                Value::Listing(entries.clone()),
                bytes,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn malformed_rows_never_enter_cache() {
        let mut cache = Cache::new(1 << 20, Duration::from_secs(60));
        let good = Entry {
            attributes: Some(Default::default()),
            ..Default::default()
        };
        for row in [
            Entry {
                hard_link_counter: -1,
                ..good.clone()
            },
            Entry {
                attributes: Some(FuseAttributes {
                    symlink_target: "a\0b".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            Entry {
                attributes: Some(FuseAttributes {
                    atime_ns: 1_000_000_000,
                    ..Default::default()
                }),
                ..Default::default()
            },
        ] {
            cache.store("/a".into(), &row, None);
            cache.store_listing("/", &Arc::new(vec![good.clone(), row]));
            assert!(cache.file("/a", Use::Attrs).is_none());
            assert!(cache.listing("/").is_none());
        }
    }
    #[test]
    fn budget_and_expiry() {
        let e = Entry {
            attributes: Some(Default::default()),
            ..Default::default()
        };
        let data = vec![1; 1024];
        let mut cache = Cache::new(
            charge(&e) + 1024 + ARC_HEADER + SHARED_VEC_STORAGE + overhead("a"),
            Duration::from_secs(60),
        );
        cache.store("a".into(), &e, Some(&data));
        assert!(cache.file("a", Use::Read).is_some());
        cache.store("b".into(), &e, Some(&data));
        assert!(cache.file("a", Use::Read).is_none());
        assert!(cache.file("b", Use::Read).is_some());
        cache.store("big".into(), &e, Some(&vec![0; 4096]));
        assert!(cache.file("big", Use::Read).is_none());
        let mut cache = Cache::new(65536, Duration::ZERO);
        cache.store("b".into(), &e, Some(&data));
        assert!(cache.file("b", Use::Read).is_none());
    }

    #[test]
    fn empty_listings_consume_budget() {
        let mut cache = Cache::new(SHARED_VEC_STORAGE + overhead("/a"), Duration::from_secs(60));
        cache.store_listing("/a", &Arc::default());
        assert!(cache.listing("/a").is_some());
        cache.store_listing("/larger", &Arc::default());
        assert!(cache.listing("/larger").is_none());
        cache.store_listing("/b", &Arc::default());
        assert!(cache.listing("/a").is_none());
        assert!(cache.listing("/b").is_some());
    }
    #[test]
    fn attrs_never_supply_data() {
        let mut cache = Cache::new(65536, Duration::from_secs(60));
        let entry = Entry {
            content: vec![7; 5],
            attributes: Some(Default::default()),
            ..Default::default()
        };
        cache.store("/file".into(), &entry, None);
        assert!(cache.file("/file", Use::Read).is_none());
        let hit = cache.file("/file", Use::Attrs).unwrap();
        assert!(hit.entry.content.is_empty());
        assert_eq!(size(&hit.entry), 5);
    }
}
