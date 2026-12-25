use crate::{
    Builder, Consistency,
    store::{Sparse, Store},
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{
    Arc, Condvar, Mutex, OnceLock, Weak,
    atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
};
use vfsi_core::api::*;

#[derive(Default, Debug, Clone, Copy)]
pub struct Stats {
    pub validations: u64,
    pub validation_batches: u64,
    pub admissions: u64,
    pub reuses: u64,
    pub hits: u64,
    pub hit_bytes: u64,
    pub local_reads: u64,
    pub local_read_bytes: u64,
    pub fills: u64,
    pub stored_bytes: u64,
    pub source_batches: u64,
    pub source_reads: u64,
    pub source_bytes: u64,
    pub bypasses: u64,
    pub missing_evidence: u64,
    pub busy_store: bool,
    pub pressure: u64,
    /// Sequential fills skipped to preserve resident data.
    pub scan_bypasses: u64,
    pub errors: u64,
    pub evictions: u64,
    pub invalidations: u64,
    pub resets: u64,
    pub revocations: u64,
    pub waits: u64,
    pub disk_bytes: u64,
    /// Allocated backing files, excluding admissions awaiting their first fill.
    pub objects: u64,
    pub metadata_bytes: u64,
    pub peak_metadata_bytes: u64,
    pub inflight_bytes: u64,
}

#[derive(Clone)]
pub struct Engine(pub(crate) Arc<Inner>);
pub(crate) struct Inner {
    pub config: Builder,
    pub store: Arc<Store>,
    pub registry: Mutex<Registry>,
    pub stats: Mutex<Stats>,
    pub clock: AtomicU64,
}
#[derive(Default)]
pub(crate) struct Registry {
    entries: HashMap<FsObjId, Arc<Entry>>,
    writers: HashMap<FsObjId, usize>,
    global: usize,
    revoked: HashSet<FsObjId>,
    disabled: bool,
    barrier: u64,
    serial: u64,
    newest: u64,
}

#[derive(PartialEq, Eq)]
pub(crate) enum Version {
    Immutable,
    Change(u64, Box<[u8]>),
}
pub(crate) struct Entry {
    pub(crate) version: Version,
    pub size: u64,
    // Initialized once by the first complete fill. A creation failure retires
    // this generation so concurrent producers cannot publish different files.
    pub data: OnceLock<Option<Sparse>>,
    pub protected: AtomicBool,
    #[cfg(test)]
    pub write_fault: std::sync::atomic::AtomicI32,
    pub touched: AtomicU64,
    pub blocks: Mutex<Blocks>,
    pub ready: Condvar,
}
#[derive(Default)]
pub(crate) struct Blocks {
    pub run_end: u64,
    pub run_bytes: u64,
    pub valid: BTreeMap<u64, [u64; 8]>,
    pub filling: std::collections::BTreeSet<u64>,
}
#[derive(Clone)]
pub struct Admission {
    pub(crate) id: FsObjId,
    pub(crate) entry: Weak<Entry>,
}
#[derive(Clone, Copy)]
pub struct Ticket {
    barrier: u64,
    serial: u64,
}
pub struct Observation {
    pub id: FsObjId,
    pub size: u64,
    pub change: Option<u64>,
    pub incarnation: Option<Box<[u8]>>,
}
impl Observation {
    pub fn from_attrs(attrs: &Attrs, incarnation: Option<Box<[u8]>>) -> Option<Self> {
        if !attrs.is_file() {
            return None;
        }
        Some(Self {
            id: attrs.fs_obj_id()?,
            size: attrs.len()?,
            change: attrs.change_id(),
            incarnation,
        })
    }
}

impl Entry {
    pub fn sparse(&self) -> Option<&Sparse> {
        self.data.get().and_then(Option::as_ref)
    }
}

impl Registry {
    // Two logical LRU queues. Admission starts on probation. Only a served
    // hit promotes an entry, so opening a batch cannot promote a cold scan.
    fn victim(&self, disk: bool) -> Option<FsObjId> {
        self.entries
            .iter()
            .filter(|(_, e)| {
                Arc::strong_count(e) == 1
                    && (!disk || e.sparse().is_some_and(|f| f.charge.load(Relaxed) != 0))
            })
            .min_by_key(|(_, e)| (e.protected.load(Relaxed), e.touched.load(Relaxed)))
            .map(|(&id, _)| id)
    }

    fn blocked(&self, id: FsObjId) -> bool {
        self.disabled
            || self.global != 0
            || self.writers.contains_key(&id)
            || self.revoked.contains(&id)
    }
    fn current(&self, id: FsObjId, entry: &Arc<Entry>) -> bool {
        !self.blocked(id) && self.entries.get(&id).is_some_and(|e| Arc::ptr_eq(e, entry))
    }
}
impl Engine {
    pub(crate) fn new(config: Builder, store: Arc<Store>) -> Self {
        let stats = Stats {
            busy_store: !store.enabled,
            ..Stats::default()
        };
        Self(Arc::new(Inner {
            config,
            store,
            registry: Mutex::default(),
            stats: Mutex::new(stats),
            clock: 1.into(),
        }))
    }
    pub fn stats(&self) -> Stats {
        let s = &self.0.store;
        if s.pid != std::process::id() {
            return Stats {
                busy_store: true,
                ..Stats::default()
            };
        }
        Stats {
            disk_bytes: s.bytes.load(Relaxed),
            metadata_bytes: s.memory.load(Relaxed),
            objects: s.files.load(Relaxed),
            inflight_bytes: s.inflight.load(Relaxed),
            ..*self.0.stats.lock().unwrap()
        }
    }
    pub(crate) fn count(&self, f: impl FnOnce(&mut Stats)) {
        if self.0.store.pid == std::process::id() {
            f(&mut self.0.stats.lock().unwrap())
        }
    }
    pub fn validation(&self, n: usize) {
        self.count(|s| {
            s.validations += n as u64;
            s.validation_batches += 1
        })
    }
    pub fn begin_open(&self) -> Option<Ticket> {
        if !self.0.store.usable() {
            return None;
        }
        let mut r = self.0.registry.lock().unwrap();
        if r.disabled || r.global != 0 || !r.writers.is_empty() {
            return None;
        }
        r.serial += 1;
        Some(Ticket {
            barrier: r.barrier,
            serial: r.serial,
        })
    }
    pub fn admit(&self, t: Ticket, obs: Option<Observation>) -> Option<Admission> {
        if !self.0.store.usable() {
            return None;
        }
        let Some(obs) = obs else {
            self.count(|s| s.missing_evidence += 1);
            return None;
        };
        let id = obs.id;
        let version = match self.0.config.policy? {
            Consistency::Immutable => Version::Immutable,
            Consistency::CloseToOpen => match (obs.change, obs.incarnation) {
                (Some(v), Some(token)) if !token.is_empty() && token.len() <= 128 => {
                    Version::Change(v, token)
                }
                _ => {
                    self.evict(Some(id));
                    self.count(|s| s.missing_evidence += 1);
                    return None;
                }
            },
        };
        if obs.size > i64::MAX as u64 || self.0.store.is_local(id) {
            return None;
        }
        loop {
            let mut r = self.0.registry.lock().unwrap();
            if r.barrier != t.barrier || r.blocked(id) {
                return None;
            }
            if let Some(e) = r.entries.get(&id)
                && e.size == obs.size
                && e.version == version
            {
                let entry = Arc::downgrade(e);
                r.newest = r.newest.max(t.serial);
                drop(r);
                self.count(|s| {
                    s.reuses += 1;
                    s.admissions += 1
                });
                return Some(Admission { id, entry });
            }
            if t.serial < r.newest {
                return None;
            }
            r.newest = t.serial;
            if let Some(old) = r.entries.remove(&id) {
                drop(r);
                old.ready.notify_all();
                drop(old);
                continue;
            }
            if r.entries.len() >= self.0.config.objects {
                let Some(victim) = r.victim(false) else {
                    drop(r);
                    self.count(|s| s.pressure += 1);
                    return None;
                };
                let removed = r.entries.remove(&victim);
                drop(r);
                drop(removed);
                self.count(|s| s.evictions += 1);
                continue;
            }
            let e = Arc::new(Entry {
                data: OnceLock::new(),
                protected: false.into(),
                #[cfg(test)]
                write_fault: 0.into(),
                version,
                size: obs.size,
                touched: self.0.clock.fetch_add(1, Relaxed).into(),
                blocks: Mutex::default(),
                ready: Condvar::new(),
            });
            let entry = Arc::downgrade(&e);
            r.entries.insert(id, e);
            drop(r);
            self.count(|s| s.admissions += 1);
            return Some(Admission { id, entry });
        }
    }
    pub(crate) fn make_room(&self, bytes: u64) -> bool {
        let store = &self.0.store;
        if bytes > store.limit {
            return false;
        }
        let mut target = store.limit;
        while store.bytes.load(Relaxed) > target.saturating_sub(bytes) {
            let mut r = self.0.registry.lock().unwrap();
            let Some(id) = r.victim(true) else {
                return store.bytes.load(Relaxed) <= store.limit - bytes;
            };
            // The low watermark is optional. Never sacrifice a reused entry
            // solely to build headroom for a future request.
            if r.entries[&id].protected.load(Relaxed)
                && store.bytes.load(Relaxed) <= store.limit - bytes
            {
                break;
            }
            let removed = r.entries.remove(&id);
            drop(r);
            drop(removed);
            self.count(|s| s.evictions += 1);
            target = (store.limit - store.limit / 8).max(bytes);
        }
        true
    }
    pub(crate) fn pin(&self, a: &Admission) -> Option<Arc<Entry>> {
        if !self.0.store.usable() {
            return None;
        }
        let entry = a.entry.upgrade()?;
        if !self.current(a.id, &entry) {
            return None;
        }
        entry
            .touched
            .store(self.0.clock.fetch_add(1, Relaxed), Relaxed);
        Some(entry)
    }
    pub(crate) fn current(&self, id: FsObjId, e: &Arc<Entry>) -> bool {
        self.0.store.usable() && self.0.registry.lock().unwrap().current(id, e)
    }
    pub(crate) fn retire(&self, id: FsObjId, e: &Arc<Entry>) {
        let mut r = self.0.registry.lock().unwrap();
        if r.entries
            .get(&id)
            .is_some_and(|entry| Arc::ptr_eq(entry, e))
        {
            r.entries.remove(&id);
            r.barrier += 1;
        }
        drop(r);
        e.ready.notify_all()
    }
    /// Retire a generation after a reported local writeback failure. A
    /// device-wide failure disables the partition for this session.
    pub fn storage_error(&self, file: Option<&Admission>) {
        if self.0.store.pid != std::process::id() {
            return;
        }
        self.count(|s| s.errors += 1);
        if let Some(a) = file {
            if let Some(e) = a.entry.upgrade() {
                self.retire(a.id, &e);
            }
        } else {
            self.0.registry.lock().unwrap().disabled = true;
            self.evict(None);
        }
    }
    pub fn evict(&self, id: Option<FsObjId>) {
        if self.0.store.pid != std::process::id() {
            return;
        }
        let mut r = self.0.registry.lock().unwrap();
        r.barrier += 1;
        let removed = if let Some(id) = id {
            r.entries.remove(&id).into_iter().collect::<Vec<_>>()
        } else {
            r.entries.drain().map(|(_, e)| e).collect()
        };
        drop(r);
        for e in removed {
            e.ready.notify_all()
        }
    }
    pub fn fence(&self, scope: Option<Vec<FsObjId>>) -> Mutation {
        let active = self.0.store.pid == std::process::id();
        if active {
            let mut r = self.0.registry.lock().unwrap();
            r.barrier += 1;
            if let Some(ids) = &scope {
                for &id in ids {
                    *r.writers.entry(id).or_default() += 1
                }
            } else {
                r.global += 1
            }
        }
        Mutation {
            engine: self.clone(),
            scope,
            active,
        }
    }
    pub fn same_partition(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// Completion of a dispatched mutation. Drop without completion is uncertain.
pub struct Mutation {
    engine: Engine,
    scope: Option<Vec<FsObjId>>,
    active: bool,
}
impl Mutation {
    /// Validate cardinality before trusting a dispatched mutation's outcomes.
    /// Callers owning returned handles must arrange cleanup before discarding them.
    pub fn finish_batch<T>(self, expected: usize, result: EachResult<T>) -> EachResult<T> {
        if result.as_ref().is_ok_and(|rows| rows.len() != expected) {
            self.resolve(true, true);
            return Ok(crate::integration::invalid_outcomes(expected));
        }
        self.finish(&result);
        result
    }

    /// Resolve a batch whose outcome count has already been checked.
    pub fn finish<T>(mut self, result: &EachResult<T>) {
        let Ok(slots) = result else {
            self.complete(false, false);
            return;
        };
        // A failed operation can have effects without byte progress, e.g.
        // COPY may truncate a destination before its first write fails.
        let submitted = slots
            .iter()
            .any(|slot| !matches!(slot, Err(e) if e.state() == FailureState::NotAttempted));
        let uncertain = slots
            .iter()
            .any(|slot| matches!(slot, Err(e) if e.state() == FailureState::Unknown));
        self.complete(submitted, uncertain)
    }
    pub fn resolve(mut self, changed: bool, uncertain: bool) {
        self.complete(changed, uncertain)
    }
    fn complete(&mut self, changed: bool, uncertain: bool) {
        if !self.active {
            return;
        }
        self.active = false;
        let mut r = self.engine.0.registry.lock().unwrap();
        r.barrier += 1;
        let revoke = uncertain || self.engine.0.config.policy == Some(Consistency::Immutable);
        let mut removed = Vec::new();
        if let Some(ids) = &self.scope {
            for id in ids {
                let writers = r.writers.get_mut(id).unwrap();
                *writers -= 1;
                if *writers == 0 {
                    r.writers.remove(id);
                }
                if changed {
                    if let Some(e) = r.entries.remove(id) {
                        removed.push(e)
                    }
                    if revoke
                        && r.revoked.insert(*id)
                        && r.revoked.len() > self.engine.0.config.objects
                    {
                        r.disabled = true;
                        r.revoked.clear();
                    }
                }
            }
        } else {
            r.global -= 1;
            if changed {
                r.disabled |= revoke;
            }
        }
        if r.disabled || (self.scope.is_none() && changed) {
            removed.extend(r.entries.drain().map(|(_, e)| e))
        }
        drop(r);
        for e in removed {
            e.ready.notify_all()
        }
        if changed {
            self.engine.count(|s| {
                if self.scope.is_none() {
                    s.resets += 1
                } else {
                    s.invalidations += 1
                }
                if revoke {
                    s.revocations += 1
                }
            })
        }
    }
}
impl Drop for Mutation {
    fn drop(&mut self) {
        self.complete(true, true)
    }
}
