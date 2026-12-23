//! Linux io_uring execution of independent descriptor reads, writes and fsyncs.
//!
//! Assemble a tree with [`VfsiExt::tree_builder`] and execute the plan with
//! [`api::TreeBuilder::build`]. Select [`api::TreeCreateMode::Fresh`] to
//! create an absent root under an existing parent without staging.
//!
//! [`new()`] returns a client implementing [`Vfsi`] and [`VfsiExt`].
//! Relative paths use the process working directory at lookup time.
//! Absolute paths start at the system root. Use [`Options::build`] to tune batching.
//! The [`api`] module provides portable requests, options, results, and errors.
//!
//! The local backend retains namespace resolution,
//! descriptor ownership, bounded directory paging and ordered dependent I/O.
//! Open/close, path writes, append, overlapping writes, and namespace operations
//! use ordinary syscalls. This is synchronous batching, not an async runtime,
//! direct I/O or zero-copy API. Completion order never changes result order.
//! Opt-in cache-read and syscall-write paths avoid ring overhead for warm
//! buffered I/O. Their counters are separate from actual SQEs and CQEs.
//! Owned read cohorts fitting the configured byte window use their final result
//! allocations directly. Borrowed destinations and larger cohorts retain
//! bounded scratch storage; neither path is kernel zero-copy.
//! Whole-file path reads open queue-sized cohorts once and retain their handles
//! through EOF. The stream budget is shared across siblings to preserve batching.
//!
//! Ring setup failures (including sandbox/seccomp restrictions) are returned;
//! there is no silent fallback to a different backend.
//!
//! # Write a directory tree
//!
//! Use [`VfsiExt::build_tree`] for a batch of [`api::TreeEntry`] values or
//! [`VfsiExt::tree_writer`] to supply entries one at a time.
//! Reuse a client from [`new()`] or [`Options::build`]. A single file is written
//! sequentially. Use a batch for independent files that can be written together.
//!
//! This example streams a reader into a new tree on Linux. The root must be
//! absent and the filesystem must support atomic no-replace rename.
//!
//! ```no_run
//! use std::io::{self, Read};
//! use vfsi_uring::api::{TreeCreateMode, TreeOptions};
//! use vfsi_uring::VfsiExt;
//!
//! fn unpack(mut input: impl Read) -> io::Result<()> {
//!     let fs = vfsi_uring::new()?;
//!     let options = TreeOptions::new().with_mode(TreeCreateMode::Atomic);
//!     let mut tree = fs.tree_writer("unpacked", options)?;
//!     tree.write("version", b"1")?;
//!     let mut file = tree.create_file("docs/data.bin")?;
//!     io::copy(&mut input, &mut file)?;
//!     file.finish()?;
//!     tree.finish()
//! }
//! ```
//!
//! [`api::TreeWriter::add`] accepts a complete entry and closes any file it
//! opens. With [`api::TreeWriter::create_file`], call [`api::TreeFile::finish`]
//! yourself before supplying the next entry. Then call [`api::TreeWriter::finish`]
//! to publish the staged tree. Neither operation requests a storage barrier.
//!
//! [`api::TreeOptions`] defaults to [`api::TreeCreateMode::Merge`], which
//! publishes files individually. On Linux, [`api::TreeCreateMode::Replace`]
//! stages the entire tree and exchanges it with an existing directory.
#![cfg(target_os = "linux")]

pub use vfsi_core::{ScalarExt, Vfsi, VfsiExt, api, native_status, transport_kind};
pub use vfsi_sync::FsClient;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}

mod engine;

use std::{
    num::{NonZeroU32, NonZeroUsize},
    path::Path,
};
use vfsi_core::IoResult;

#[bitfields::bitfield(u8)]
struct Flags {
    cached_reads: bool,
    syscall_writes: bool,
    #[bits(6)]
    _reserved: u8,
}

/// Bounds both in-flight SQEs and the reusable owned scratch arena. No SQPOLL
/// thread is started. A large operation is split into bounded contiguous chunks.
#[derive(Clone, Copy, Debug)]
#[must_use = "configuration and requests have no effect until used"]
pub struct Options {
    pub(crate) queue_depth: NonZeroU32,
    pub(crate) max_batch_bytes: NonZeroUsize,
    pub(crate) flags: Flags,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            queue_depth: NonZeroU32::new(256).unwrap(),
            max_batch_bytes: NonZeroUsize::new(2 * 1024 * 1024).unwrap(),
            flags: Flags::new(),
        }
    }
}

impl Options {
    /// Execute buffered positional writes with ordered syscalls, avoiding
    /// worker scheduling and the kernel-facing scratch copy. Disabled by
    /// default; reads and fsyncs still use the ring unless separately configured.
    pub fn with_syscall_writes(mut self, enabled: bool) -> Self {
        self.flags.set_syscall_writes(enabled);
        self
    }
    /// Require two kernel-page-cache probe hits per cohort of 16 small reads
    /// (<=64 KiB) before selecting ordinary positional reads. A miss switches
    /// the rest of the call to bounded ring batching. A mixed/evicted cohort may
    /// block for at most 14 unprobed reads before checking again. Large reads
    /// always use the ring; partial or zero probe replies never imply EOF.
    /// Disabled by default; unsupported filesystems retain ordinary ring reads
    /// and recover the direct-owned path for subsequent bounded cohorts.
    pub fn with_cached_reads(mut self, enabled: bool) -> Self {
        self.flags.set_cached_reads(enabled);
        self
    }
    /// Maximum submissions in a wave (1..=4096). Oversized values fail at
    /// build time rather than allocating an arbitrarily large kernel ring.
    pub fn with_queue_depth(mut self, depth: NonZeroU32) -> Self {
        self.queue_depth = depth;
        self
    }
    /// Maximum aggregate transfer bytes per wave, also bounding scratch storage.
    /// Caller-facing read allocation limits are separate and default to 16 MiB.
    /// Defaults to 2 MiB to limit copy working sets while preserving many-file
    /// concurrency; tune upward for storage that benefits from larger windows.
    pub fn with_max_batch_bytes(mut self, bytes: NonZeroUsize) -> Self {
        self.max_batch_bytes = bytes;
        self
    }

    /// Create a reusable ring with these settings.
    pub fn build(self) -> IoResult<Client> {
        self.build_with_telemetry().map(|(client, _)| client)
    }

    /// Create a ring and retain counters for submissions, completions,
    /// waves, scratch growth and direct I/O syscalls.
    pub fn build_with_telemetry(self) -> IoResult<(Client, Telemetry)> {
        let (engine, telemetry) = engine::Engine::new(self)?;
        Ok((
            FsClient::new(vfsi_posix::PosixBackend::process(engine)),
            telemetry,
        ))
    }
}

pub use engine::{Stats, Telemetry};

/// Reusable synchronous client owning one ring and its open handles.
pub type Client = FsClient<vfsi_posix::PosixBackend>;

/// Create a ring with default limits. Setup failures are returned directly.
/// Keep the client in a local variable when using [`VfsiExt::tree_writer`].
/// See the [tree writing example](index.html#write-a-directory-tree).
pub fn new() -> IoResult<Client> {
    Options::default().build()
}

#[doc(hidden)]
pub fn rooted_client(root: impl AsRef<Path>, options: Options) -> IoResult<(Client, Telemetry)> {
    let (engine, telemetry) = engine::Engine::new(options).map_err(|e| {
        vfsi_core::internal::errors::with_context(e, "io_uring_setup", root.as_ref())
    })?;
    let backend = vfsi_posix::PosixBackend::new(root.as_ref().to_path_buf(), engine)?;
    Ok((FsClient::new(backend), telemetry))
}
