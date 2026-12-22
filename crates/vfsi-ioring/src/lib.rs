#![cfg(windows)]
#![doc = include_str!("../README.md")]
#![doc = r#"
## API reference

- [new] and [Options] create a [Client]. [Telemetry] reports [Stats].
- [rooted_client] anchors path lookup to a directory.
- [VfsiExt] provides batch helpers, [ScalarExt] provides single-file methods and [Vfsi] exposes per-input operations.
- [RegisteredPool] owns reusable pages. [RingIo] implements [DescriptorIo] for open files.
"#]

mod engine;
mod optional;
mod telemetry;
pub use engine::{RegisteredPool, RingIo};
use std::{
    io,
    num::{NonZeroU32, NonZeroUsize},
    path::Path,
};
pub use telemetry::{Stats, Telemetry};
use vfsi_windows::WindowsBackend;
// Expose the request types and trait needed by Options::build_executor.
pub use vfsi_windows::{DescriptorIo, Read, ReadInto, Write};
pub use vfsi_windows::{FsClient, ScalarExt, Vfsi, VfsiExt, api, native_status, transport_kind};

/// Reusable synchronous client. Construct with [new], [rooted_client] or [Options::build].
pub type Client = FsClient<WindowsBackend<RingIo>>;
/// The client type returned by [local].
pub type Local = Client;

/// Limits and execution policies for a reusable ring.
#[derive(Clone, Copy, Debug)]
#[must_use]
pub struct Options {
    depth: NonZeroU32,
    bytes: NonZeroUsize,
    syscall_writes: bool,
    cached_reads: bool,
    register_files: bool,
    register_buffers: bool,
    pool_addresses: bool,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            depth: NonZeroU32::new(256).unwrap(),
            bytes: NonZeroUsize::new(2 * 1024 * 1024).unwrap(),
            syscall_writes: false,
            cached_reads: false,
            register_files: false,
            register_buffers: false,
            pool_addresses: false,
        }
    }
}
impl Options {
    /// Submit pool pages by address instead of registered buffer index.
    /// The allocation remains registered and no staging copy is made.
    /// Applies only to [Self::build_pool]. Disabled by default.
    pub fn with_pool_addresses(mut self, enabled: bool) -> Self {
        self.pool_addresses = enabled;
        self
    }
    /// Reuse a registered handle table for repeated single-wave 4 KiB batches.
    pub fn with_registered_files(mut self, enabled: bool) -> Self {
        self.register_files = enabled;
        self
    }
    /// Stage single-wave 4 KiB transfers through a persistent registered arena.
    /// This adds one copy per transfer. Benchmark before enabling.
    pub fn with_registered_buffers(mut self, enabled: bool) -> Self {
        self.register_buffers = enabled;
        self
    }
    /// Bypass the ring for positional writes while retaining ring reads and flushes.
    pub fn with_syscall_writes(mut self, enabled: bool) -> Self {
        self.syscall_writes = enabled;
        self
    }
    /// Request cache probes where supported. Windows has no NOWAIT read
    /// probe, so these requests stay on the buffered ring path.
    pub fn with_cached_reads(mut self, enabled: bool) -> Self {
        self.cached_reads = enabled;
        self
    }
    /// Logical requests per wave. Build rejects depths above 4096.
    pub fn with_queue_depth(mut self, depth: NonZeroU32) -> Self {
        self.depth = depth;
        self
    }
    /// Aggregate transfer bytes per wave, including split operations.
    pub fn with_max_batch_bytes(mut self, bytes: NonZeroUsize) -> Self {
        self.bytes = bytes;
        self
    }
    /// Construct the low-level descriptor executor and its counters.
    ///
    /// Import [DescriptorIo] to submit [ReadInto], [Read] and [Write] requests
    /// with open files. Use [Self::build] for path resolution and handle management.
    pub fn build_executor(self) -> io::Result<(RingIo, Telemetry)> {
        RingIo::build(self)
    }
    /// Register a reusable pool of 4 KiB pages for direct application access.
    /// Registration is mandatory here, independently of the staging option.
    /// Returns an error for a byte limit below 4096, synchronous write mode
    /// or an unavailable registration. See [RegisteredPool] for page lifetimes.
    pub fn build_pool(self) -> io::Result<(RegisteredPool, Telemetry)> {
        RegisteredPool::new(self)
    }
    /// Construct a reusable client for process paths.
    pub fn build(self) -> io::Result<Client> {
        self.build_with_telemetry().map(|p| p.0)
    }
    /// Construct a client and a shared view of its cumulative counters.
    pub fn build_with_telemetry(self) -> io::Result<(Client, Telemetry)> {
        let (io, counters) = RingIo::build(self)?;
        Ok((FsClient::new(WindowsBackend::process(io)), counters))
    }
}
/// Open a client with the default queue and byte limits.
pub fn new() -> io::Result<Client> {
    Options::default().build()
}
/// Alias for [new].
pub fn local() -> io::Result<Local> {
    new()
}
/// Anchor a client to an existing directory and return its [Telemetry].
/// Both `/file` and `file` initially select a child of this directory.
/// Construction fails if the root cannot be opened or the ring is unavailable.
pub fn rooted_client(root: impl AsRef<Path>, options: Options) -> io::Result<(Client, Telemetry)> {
    let (io, counters) = RingIo::build(options)
        .map_err(|e| vfsi_core::internal::errors::with_context(e, "CreateIoRing", root.as_ref()))?;
    Ok((FsClient::new(WindowsBackend::new(root, io)?), counters))
}

#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod support;
