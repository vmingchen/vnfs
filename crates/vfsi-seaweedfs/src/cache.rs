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
    File(Box<Entry>, Option<Arc<Vec<u8>>>),
    Listing(Vec<Entry>),
}

pub(super) struct Cache {
    lru: Lru<Key, Value>,
    limit: usize,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Use {
    Fresh,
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
        is_directory: e.is_directory,
        attributes,
        ..Default::default()
    }
}
fn charge(e: &Entry) -> usize {
    std::mem::size_of::<Entry>() + prost::Message::encoded_len(e)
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
            entry: entry.as_ref().clone(),
            routes: Default::default(),
            cached: bytes.clone(),
        })
    }
    pub fn store(&mut self, path: String, e: &Entry, data: Option<&Vec<u8>>) {
        let entry = project(e);
        let bytes = charge(&entry) + 2 * path.len() + data.map_or(0, Vec::len);
        if bytes <= self.limit {
            self.lru.insert(
                Key::File(path),
                Value::File(Box::new(entry), data.map(|v| Arc::new(v.clone()))),
                bytes,
            );
        }
    }
    pub fn listing(&mut self, path: &str) -> Option<Vec<Entry>> {
        let Value::Listing(entries) = self.lru.get(&Key::Listing(path.into()))? else {
            return None;
        };
        // Never mix cached and live pages in one traversal.
        Some(entries.clone())
    }
    pub fn store_listing(&mut self, path: &str, entries: &[Entry]) {
        let rows = entries.to_vec();
        let bytes = 2 * path.len() + rows.iter().map(charge).sum::<usize>();
        self.lru
            .insert(Key::Listing(path.into()), Value::Listing(rows), bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn budget_and_expiry() {
        let e = Entry {
            attributes: Some(Default::default()),
            ..Default::default()
        };
        let data = vec![1; 1024];
        let mut cache = Cache::new(charge(&e) + 1024 + 2, Duration::from_secs(60));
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
