//! Per-client measurements without file names, addresses, or credentials.
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering::Relaxed},
    mpsc::SyncSender,
};

/// One completed backend read batch. No user code runs on I/O workers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReadEvent {
    /// Number of requested items.
    pub items: usize,
    /// Count of failed inputs.
    pub errors: usize,
    /// Bytes returned across successful items.
    pub bytes: u64,
    /// Elapsed time including lookup and retries.
    pub duration: std::time::Duration,
}

/// Cumulative counters. Fields can advance independently during sampling.
#[derive(Default, Debug, Copy, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Snapshot {
    /// Outbound filer RPCs, including setup.
    pub filer: u64,
    /// HTTP GETs submitted to volume servers.
    pub volume: u64,
    /// Chunk uploads attempted after volume assignment.
    pub upload_attempts: u64,
    /// Plaintext bytes accepted by volumes, including unpublished data.
    pub upload_bytes: u64,
    /// Chunk uploads without a valid receipt.
    pub upload_errors: u64,
    /// Unpublished chunks scheduled for best-effort removal.
    pub discard_attempts: u64,
    /// Removal requests acknowledged by the volume server.
    pub discard_confirmed: u64,
    /// CreateEntry calls submitted, including attribute changes.
    pub publications: u64,
    /// Conditional publications refused because the previous version changed.
    pub publication_conflicts: u64,
    /// Publication responses with uncertain commit status.
    pub publication_unknown: u64,
    /// Successful publications whose resulting object could not be verified.
    pub publication_refresh_errors: u64,
    /// Completed backend batches of range or whole-file reads.
    pub read_batches: u64,
    /// Total number of inputs across completed read batches.
    pub read_items: u64,
    /// Failed read items, including all inputs on a batch-wide failure.
    pub read_errors: u64,
    /// Bytes returned to read callers, including hits and sparse zeros.
    pub read_bytes: u64,
    /// Cumulative read batch latency in microseconds, including metadata.
    pub read_micros: u64,
    /// File contents or attributes supplied by the path cache.
    pub path_hits: u64,
    /// Directory listings supplied by the cache.
    pub listing_hits: u64,
    /// Exact partial windows served from the range cache.
    pub range_hits: u64,
    /// Manifest expansions served from the cache.
    pub manifest_hits: u64,
    /// Additional replica attempts after the first, including manifests.
    pub volume_retries: u64,
    /// Attempts to refresh routes while retaining the original file version.
    pub route_refreshes: u64,
    /// Successful calls through a fallback after a failed filer attempt.
    pub filer_failovers: u64,
    /// Metadata notifications triggering cache invalidation.
    pub invalidations: u64,
    /// Detected interruptions of an established metadata subscription.
    pub watch_gaps: u64,
    /// Bytes charged to live cache generations across clients sharing these
    /// metrics. Includes retained entries until they expire and are removed.
    pub cache_bytes: u64,
    /// Events discarded because the receiver was unavailable or full.
    pub dropped_events: u64,
}

#[derive(Debug, Default)]
pub(crate) struct Counters {
    pub filer: AtomicU64,
    pub volume: AtomicU64,
    pub upload_attempts: AtomicU64,
    pub upload_bytes: AtomicU64,
    pub upload_errors: AtomicU64,
    pub discard_attempts: AtomicU64,
    pub discard_confirmed: AtomicU64,
    pub publications: AtomicU64,
    pub publication_conflicts: AtomicU64,
    pub publication_unknown: AtomicU64,
    pub publication_refresh_errors: AtomicU64,
    pub read_batches: AtomicU64,
    pub read_items: AtomicU64,
    pub read_errors: AtomicU64,
    pub read_bytes: AtomicU64,
    pub read_micros: AtomicU64,
    pub path_hits: AtomicU64,
    pub listing_hits: AtomicU64,
    pub range_hits: AtomicU64,
    pub manifest_hits: AtomicU64,
    pub volume_retries: AtomicU64,
    pub route_refreshes: AtomicU64,
    pub filer_failovers: AtomicU64,
    pub invalidations: AtomicU64,
    pub watch_gaps: AtomicU64,
    pub dropped_events: AtomicU64,

    caches: std::sync::Mutex<Vec<std::sync::Weak<vfsi_cache::memory::MemoryPool>>>,
    events: Option<SyncSender<ReadEvent>>,
}

/// Cloneable counters shared by the connections configured with this instance.
/// Initialization, retries and background subscriptions count. A streaming
/// RPC counts once. Individual counters are sampled independently.
#[derive(Clone, Default, Debug)]
pub struct Metrics(pub(crate) Arc<Counters>);

impl Metrics {
    /// Try to deliver each completed read batch without waiting for a consumer.
    /// A slow or disconnected consumer increments [Snapshot::dropped_events].
    pub fn with_events(events: SyncSender<ReadEvent>) -> Self {
        Self(Arc::new(Counters {
            events: Some(events),
            ..Default::default()
        }))
    }
    // Keep only weak references. Observing failed connections or repeated
    // metadata resubscriptions must not retain old generations.
    pub(crate) fn observe_cache(&self, cache: &super::Cache) {
        let mut caches = self.0.caches.lock().unwrap();
        caches.retain(|cache| cache.strong_count() != 0);
        caches.push(Arc::downgrade(&cache.budget));
    }
    /// Sample all counters without resetting them.
    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            filer: self.0.filer.load(Relaxed),
            volume: self.0.volume.load(Relaxed),
            upload_attempts: self.0.upload_attempts.load(Relaxed),
            upload_bytes: self.0.upload_bytes.load(Relaxed),
            upload_errors: self.0.upload_errors.load(Relaxed),
            discard_attempts: self.0.discard_attempts.load(Relaxed),
            discard_confirmed: self.0.discard_confirmed.load(Relaxed),
            publications: self.0.publications.load(Relaxed),
            publication_conflicts: self.0.publication_conflicts.load(Relaxed),
            publication_unknown: self.0.publication_unknown.load(Relaxed),
            publication_refresh_errors: self.0.publication_refresh_errors.load(Relaxed),
            read_batches: self.0.read_batches.load(Relaxed),
            read_items: self.0.read_items.load(Relaxed),
            read_errors: self.0.read_errors.load(Relaxed),
            read_bytes: self.0.read_bytes.load(Relaxed),
            read_micros: self.0.read_micros.load(Relaxed),
            path_hits: self.0.path_hits.load(Relaxed),
            listing_hits: self.0.listing_hits.load(Relaxed),
            range_hits: self.0.range_hits.load(Relaxed),
            manifest_hits: self.0.manifest_hits.load(Relaxed),
            volume_retries: self.0.volume_retries.load(Relaxed),
            route_refreshes: self.0.route_refreshes.load(Relaxed),
            filer_failovers: self.0.filer_failovers.load(Relaxed),
            invalidations: self.0.invalidations.load(Relaxed),
            watch_gaps: self.0.watch_gaps.load(Relaxed),
            cache_bytes: self
                .0
                .caches
                .lock()
                .unwrap()
                .iter()
                .filter_map(std::sync::Weak::upgrade)
                .map(|pool| pool.stats().retained_bytes)
                .fold(0, u64::saturating_add),
            dropped_events: self.0.dropped_events.load(Relaxed),
        }
    }
    /// Number of outbound filer gRPC calls attempted.
    pub fn filer_calls(&self) -> u64 {
        self.0.filer.load(Relaxed)
    }
    /// Number of HTTP GETs submitted to volume servers, including manifests.
    pub fn volume_gets(&self) -> u64 {
        self.0.volume.load(Relaxed)
    }
    pub(crate) fn filer(&self) {
        self.0.filer.fetch_add(1, Relaxed);
    }
    pub(crate) fn volume(&self) {
        self.0.volume.fetch_add(1, Relaxed);
    }
    pub(crate) fn completed<T>(
        &self,
        started: std::time::Instant,
        items: usize,
        result: &super::EachResult<T>,
        len: impl Fn(&T) -> usize,
    ) {
        let duration = started.elapsed();
        let mut errors = items;
        let mut bytes = 0;
        if let Ok(rows) = result {
            for row in rows.iter().flatten() {
                errors = errors.saturating_sub(1);
                bytes += len(row) as u64;
            }
        }
        self.0.read_items.fetch_add(items as u64, Relaxed);
        self.0.read_bytes.fetch_add(bytes, Relaxed);
        self.0.read_errors.fetch_add(errors as u64, Relaxed);
        self.0
            .read_micros
            .fetch_add(duration.as_micros() as u64, Relaxed);
        self.0.read_batches.fetch_add(1, Relaxed);
        if let Some(events) = &self.0.events
            && events
                .try_send(ReadEvent {
                    items,
                    errors,
                    bytes,
                    duration,
                })
                .is_err()
        {
            self.0.dropped_events.fetch_add(1, Relaxed);
        }
    }
}
pub(crate) fn count(metrics: &Option<Metrics>, field: impl Fn(&Counters) -> &AtomicU64) {
    if let Some(m) = metrics {
        field(&m.0).fetch_add(1, Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn occupancy_tracks_live_cache_generations() {
        let metrics = Metrics::default();
        let mut old = crate::Cache::new(4096, std::time::Duration::from_secs(5));
        metrics.observe_cache(&old);
        old.store_listing("/x", &Arc::new(vec![]));
        let first = metrics.snapshot().cache_bytes;
        assert!(first > 0);
        let mut new = crate::Cache::new(4096, std::time::Duration::from_secs(5));
        metrics.observe_cache(&new);
        new.store_listing("/x", &Arc::new(vec![]));
        assert_eq!(metrics.snapshot().cache_bytes, first * 2);
        drop(old);
        assert_eq!(metrics.snapshot().cache_bytes, first);
        new.clear();
        assert_eq!(metrics.snapshot().cache_bytes, 0);
    }

    #[test]
    fn failure_events_never_wait_for_a_receiver() {
        let (tx, rx) = std::sync::mpsc::sync_channel(0);
        let m = Metrics::with_events(tx);
        let result: crate::EachResult<Vec<u8>> = Err(std::io::ErrorKind::TimedOut.into());
        m.completed(std::time::Instant::now(), 3, &result, Vec::len);
        assert!(rx.try_recv().is_err());
        let s = m.snapshot();
        assert_eq!((s.read_items, s.read_errors, s.dropped_events), (3, 3, 1));
    }
}
