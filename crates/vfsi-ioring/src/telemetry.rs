use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
#[derive(Default)]
pub(crate) struct Counters {
    pub(crate) syscall_reads: AtomicU64,
    pub(crate) syscall_writes: AtomicU64,
    pub(crate) short_writes: AtomicU64,
    pub(crate) write_retries: AtomicU64,
    pub(crate) retry_write_bytes: AtomicU64,
    pub(crate) cache_probes: AtomicU64,
    pub(crate) cache_hits: AtomicU64,
    pub(crate) cache_misses: AtomicU64,
    pub(crate) registered_files_used: AtomicU64,
    pub(crate) registered_buffers_used: AtomicU64,
    pub(crate) registration_enters: AtomicU64,
    pub(crate) registration_failures: AtomicU64,
    pub(crate) copied_write_bytes: AtomicU64,
    pub(crate) direct_read_bytes: AtomicU64,
    pub(crate) direct_write_bytes: AtomicU64,
    pub(crate) pipelined_waves: AtomicU64,
    pub(crate) waves: AtomicU64,
    pub(crate) submissions: AtomicU64,
    pub(crate) completions: AtomicU64,
    pub(crate) peak_bytes: AtomicU64,
    pub(crate) enters: AtomicU64,
    pub(crate) scratch_growths: AtomicU64,
    pub(crate) copied_read_bytes: AtomicU64,
    pub(crate) poisoned_executors: AtomicU64,
    pub(crate) retained_buffer_bytes: AtomicU64,
    pub(crate) retained_descriptors: AtomicU64,
}

/// Cumulative execution counters; a snapshot may span an ongoing operation.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    /// Ordinary reads selected by a cache hit (reserved on Windows).
    pub syscall_reads: u64,
    /// Synchronous write calls, including short-write retries.
    pub syscall_writes: u64,
    /// Successful ring write completions smaller than requested.
    pub short_writes: u64,
    /// Synchronous calls to finish short ring writes.
    pub write_retries: u64,
    /// Bytes confirmed by synchronous short-write retries.
    pub retry_write_bytes: u64,
    /// Reserved for nonblocking cache probes (unavailable on Windows).
    pub cache_probes: u64,
    /// Requests satisfied by cache probes.
    pub cache_hits: u64,
    /// Small owned reads routed to the ring with cache probing requested.
    /// This counts fallback decisions, not observed page-cache misses.
    pub cache_misses: u64,
    /// Data SQEs referencing registered files.
    pub registered_files_used: u64,
    /// Data SQEs referencing registered buffers.
    pub registered_buffers_used: u64,
    /// Separate registration submissions.
    pub registration_enters: u64,
    /// Registration operations that failed.
    pub registration_failures: u64,
    /// Bytes staged into registered write buffers.
    pub copied_write_bytes: u64,
    /// Confirmed bytes read directly into caller or owned result buffers by the scoped executor.
    pub direct_read_bytes: u64,
    /// Confirmed ring write bytes without staging, excluding synchronous retries.
    pub direct_write_bytes: u64,
    /// Submissions made before reaping all earlier completions.
    pub pipelined_waves: u64,
    /// Number of batches passed to SubmitIoRing.
    pub waves: u64,
    /// Kernel entries submitted after coalescing contiguous writes.
    pub submissions: u64,
    /// Completion entries dequeued, including per-entry errors.
    pub completions: u64,
    /// Largest planned ring wave in transfer bytes, including direct-owned reads.
    pub peak_bytes: u64,
    /// Calls to SubmitIoRing for data and flush operations, excluding registration.
    pub enters: u64,
    /// Growths of the executor's reusable owned scratch arena.
    pub scratch_growths: u64,
    /// Bytes copied from scratch or registered storage into read destinations.
    pub copied_read_bytes: u64,
    /// Fatal publication/drain failures; poisoned engines never submit again.
    pub poisoned_executors: u64,
    /// Buffer capacity retained after a fatal submission or completion-drain failure.
    pub retained_buffer_bytes: u64,
    /// Descriptor ownership references retained (not necessarily distinct OS fds).
    pub retained_descriptors: u64,
}

/// Shared counters for one executor. Clones observe the same cumulative totals.
#[derive(Clone, Default)]
pub struct Telemetry(pub(crate) Arc<Counters>);

impl Telemetry {
    /// Read cumulative counters without resetting them. Compare two snapshots to measure a batch.
    pub fn snapshot(&self) -> Stats {
        let counters = &self.0;
        Stats {
            syscall_reads: counters.syscall_reads.load(Ordering::Relaxed),
            syscall_writes: counters.syscall_writes.load(Ordering::Relaxed),
            short_writes: counters.short_writes.load(Ordering::Relaxed),
            write_retries: counters.write_retries.load(Ordering::Relaxed),
            retry_write_bytes: counters.retry_write_bytes.load(Ordering::Relaxed),
            cache_probes: counters.cache_probes.load(Ordering::Relaxed),
            cache_hits: counters.cache_hits.load(Ordering::Relaxed),
            cache_misses: counters.cache_misses.load(Ordering::Relaxed),
            registered_files_used: counters.registered_files_used.load(Ordering::Relaxed),
            registered_buffers_used: counters.registered_buffers_used.load(Ordering::Relaxed),
            registration_enters: counters.registration_enters.load(Ordering::Relaxed),
            registration_failures: counters.registration_failures.load(Ordering::Relaxed),
            copied_write_bytes: counters.copied_write_bytes.load(Ordering::Relaxed),
            direct_read_bytes: counters.direct_read_bytes.load(Ordering::Relaxed),
            direct_write_bytes: counters.direct_write_bytes.load(Ordering::Relaxed),
            pipelined_waves: counters.pipelined_waves.load(Ordering::Relaxed),
            waves: counters.waves.load(Ordering::Relaxed),
            submissions: counters.submissions.load(Ordering::Relaxed),
            completions: counters.completions.load(Ordering::Relaxed),
            peak_bytes: counters.peak_bytes.load(Ordering::Relaxed),
            enters: counters.enters.load(Ordering::Relaxed),
            scratch_growths: counters.scratch_growths.load(Ordering::Relaxed),
            copied_read_bytes: counters.copied_read_bytes.load(Ordering::Relaxed),
            poisoned_executors: counters.poisoned_executors.load(Ordering::Relaxed),
            retained_buffer_bytes: counters.retained_buffer_bytes.load(Ordering::Relaxed),
            retained_descriptors: counters.retained_descriptors.load(Ordering::Relaxed),
        }
    }
}
