//! Per-client snapshots and immutable ranges share one bounded cache.
//! Never retain a batch's routes, credentials or other paths through an entry.
use super::*;
use std::{collections::BTreeMap, sync::Mutex, time::Duration};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use vfsi_cache::{lru::Lru, memory::MemoryPool};

#[derive(Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    File(String),
    Listing(String),
    Range(Arc<Extent>),
}
enum Value {
    File(Arc<Entry>, Option<Arc<Vec<u8>>>),
    Listing(Arc<Vec<Entry>>),
    Bytes(Arc<[u8]>),
    Manifest {
        chunks: Arc<[pb::FileChunk]>,
        encoded: usize,
        count: usize,
    },
}

#[derive(Hash, PartialEq, Eq, PartialOrd, Ord)]
struct Extent {
    id: String,
    compressed: bool,
    size: u64,
    offset: u64,
    len: usize, // zero distinguishes a manifest
}

#[derive(Clone)]
pub(super) struct Cache {
    pub(super) budget: Arc<MemoryPool>,
    lru: Arc<Mutex<Lru<Key, Value>>>,
    last: Arc<Mutex<Option<(String, u64)>>>,
    flights: Arc<Mutex<BTreeMap<Key, Flight>>>,
    limit: usize,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Use {
    Fresh,
    ReadOnlyOpen,
    Attrs,
    UncachedAttrs,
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
        let budget = Arc::new(MemoryPool::new(limit as u64));
        Self {
            limit,
            lru: Arc::new(Mutex::new(Lru::expiring_blocks(&budget, Some(16384), ttl))),
            budget,
            last: Default::default(),
            flights: Default::default(),
        }
    }
    pub fn clear(&mut self) {
        self.lru.lock().unwrap().clear()
    }
    pub fn file(&mut self, path: &str, usage: Use) -> Option<Object> {
        let mut lru = self.lru.lock().unwrap();
        let Value::File(entry, bytes) = lru.get(&Key::File(path.into()))? else {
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
            self.lru.lock().unwrap().insert(
                Key::File(path),
                Value::File(Arc::new(entry), data.map(|v| Arc::new(v.clone()))),
                bytes,
            );
        }
    }
    pub fn listing(&mut self, path: &str) -> Option<Arc<Vec<Entry>>> {
        let mut lru = self.lru.lock().unwrap();
        let Value::Listing(entries) = lru.get(&Key::Listing(path.into()))? else {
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
            self.lru.lock().unwrap().insert(
                Key::Listing(path.into()),
                Value::Listing(entries.clone()),
                bytes,
            );
        }
    }
}

// Simultaneous readers share one fill. A failed or cancelled leader
// releases the async lock so the next waiter may try its own replica.
#[derive(Default)]
struct Flight {
    lock: Arc<AsyncMutex<()>>,
    callers: usize,
}

struct Registration<'a> {
    cache: &'a Cache,
    key: Key,
}
impl Drop for Registration<'_> {
    fn drop(&mut self) {
        let mut flights = self.cache.flights.lock().unwrap();
        let flight = flights.get_mut(&self.key).unwrap();
        flight.callers -= 1;
        if flight.callers == 0 {
            flights.remove(&self.key);
        }
    }
}

pub(super) struct Slot<'a> {
    registration: Registration<'a>,
    overhead: usize,
    admit: bool,
    _guard: OwnedMutexGuard<()>,
}
impl Cache {
    pub(super) async fn acquire(
        &self,
        id: &str,
        chunk: &pb::FileChunk,
        offset: u64,
        len: usize,
    ) -> Option<Slot<'_>> {
        if !chunk.cipher_key.is_empty() || len > 65536 {
            return None;
        }
        let cost = overhead("") + std::mem::size_of::<Extent>() + id.len() + 2 * ARC_HEADER;
        if cost + len > self.limit {
            return None;
        }
        let key = Key::Range(Arc::new(Extent {
            id: id.into(),
            compressed: chunk.is_compressed,
            size: chunk.size,
            offset,
            len,
        }));
        // A forward scan can reuse existing entries without displacing
        // hot random reads. Only the first window of a run is admitted.
        let admit = if len == 0 {
            true
        } else {
            let mut last = self.last.lock().unwrap();
            let sequential = last
                .as_ref()
                .is_some_and(|(prev, end)| prev == id && *end == offset);
            *last = Some((id.to_owned(), offset.saturating_add(len as u64)));
            !sequential
        };
        let flight = {
            let mut active = self.flights.lock().unwrap();
            let flight = active.entry(key.clone()).or_default();
            flight.callers += 1;
            flight.lock.clone()
        };
        let registration = Registration { cache: self, key };
        let guard = flight.lock_owned().await;
        Some(Slot {
            registration,
            overhead: cost,
            admit,
            _guard: guard,
        })
    }
}

impl Slot<'_> {
    pub fn read(&self, dst: &mut [u8]) -> bool {
        let mut cache = self.registration.cache.lru.lock().unwrap();
        let Some(Value::Bytes(data)) = cache.get(&self.registration.key) else {
            return false;
        };
        dst.copy_from_slice(data);
        true
    }
    pub fn store(&self, data: &[u8]) {
        if !self.admit {
            return;
        }
        self.registration.cache.lru.lock().unwrap().insert(
            self.registration.key.clone(),
            Value::Bytes(Arc::from(data)),
            self.overhead + data.len(),
        );
    }
    pub fn manifest(
        &self,
        budget: &mut usize,
        remaining: &mut usize,
    ) -> IoResult<Option<Arc<[pb::FileChunk]>>> {
        let mut cache = self.registration.cache.lru.lock().unwrap();
        let Some(Value::Manifest {
            chunks,
            encoded,
            count,
        }) = cache.get(&self.registration.key)
        else {
            return Ok(None);
        };
        *budget = budget.checked_sub(*encoded).ok_or(ErrorKind::InvalidData)?;
        *remaining = remaining
            .checked_sub(*count)
            .ok_or(ErrorKind::InvalidData)?;
        Ok(Some(chunks.clone()))
    }
    pub fn store_manifest(&self, chunks: &[pb::FileChunk], encoded: usize, count: usize) {
        if chunks
            .iter()
            .any(|c| c.is_chunk_manifest || !c.cipher_key.is_empty())
        {
            return;
        }
        let bytes = self.overhead + encoded + std::mem::size_of_val(chunks);
        if bytes <= self.registration.cache.limit {
            self.registration.cache.lru.lock().unwrap().insert(
                self.registration.key.clone(),
                Value::Manifest {
                    chunks: Arc::from(chunks),
                    encoded,
                    count,
                },
                bytes,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shared_range_fill_is_cancel_safe_and_skips_forward_scans() {
        let cache = Cache::new(4096, Duration::from_secs(1));
        let chunk = pb::FileChunk {
            size: 100,
            ..Default::default()
        };
        Driver::new()
            .unwrap()
            .run(async {
                let acquire = |at| cache.acquire("1,0100000000", &chunk, at, 3);
                let leader = acquire(4).await.unwrap();
                let mut waiter = std::pin::pin!(acquire(4));
                assert!(futures_util::poll!(&mut waiter).is_pending());
                leader.store(b"abc");
                drop(leader);
                let mut data = [0; 3];
                assert!(waiter.await.unwrap().read(&mut data));
                assert_eq!(&data, b"abc");
                acquire(7).await.unwrap().store(b"def");
                assert!(!acquire(7).await.unwrap().read(&mut data));
                let cancel = acquire(40).await.unwrap();
                {
                    let mut pending = std::pin::pin!(acquire(40));
                    assert!(futures_util::poll!(&mut pending).is_pending());
                }
                drop(cancel);
                assert!(cache.flights.lock().unwrap().is_empty());
                assert!(!acquire(40).await.unwrap().read(&mut data));
                assert!(
                    cache
                        .acquire("1,0100000000", &chunk, 8, 65537)
                        .await
                        .is_none()
                );
                assert!(
                    !cache
                        .acquire("2,0100000000", &chunk, 4, 3)
                        .await
                        .unwrap()
                        .read(&mut data)
                );
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn cached_manifests_consume_the_original_expansion_budget() {
        let cache = Cache::new(4096, Duration::from_secs(1));
        let chunk = pb::FileChunk {
            size: 100,
            is_chunk_manifest: true,
            ..Default::default()
        };
        Driver::new()
            .unwrap()
            .run(async {
                let slot = cache.acquire("1,0100000000", &chunk, 0, 0).await.unwrap();
                slot.store_manifest(&[pb::FileChunk::default()], 77, 3);
                let (mut budget, mut count) = (100, 4);
                assert_eq!(slot.manifest(&mut budget, &mut count)?.unwrap().len(), 1);
                assert_eq!((budget, count), (23, 1));
                assert!(slot.manifest(&mut budget, &mut count).is_err());
                Ok(())
            })
            .unwrap();
    }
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
