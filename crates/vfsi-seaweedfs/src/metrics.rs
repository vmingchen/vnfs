//! Per-client counters without file names, addresses, or credentials.
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering::Relaxed},
};

#[derive(Default, Debug)]
struct Counters {
    filer: AtomicU64,
    volume: AtomicU64,
}

/// Cloneable counters shared by all connections configured with this instance.
/// Counts include initialization, retries and background subscriptions.
/// A streaming RPC counts once. Individual counters are sampled independently.
#[derive(Clone, Default, Debug)]
pub struct Metrics(Arc<Counters>);

impl Metrics {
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
}
