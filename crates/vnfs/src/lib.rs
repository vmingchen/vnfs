#![cfg_attr(feature = "nfs", doc = include_str!("overview.md"))]
#![cfg_attr(
    not(feature = "nfs"),
    doc = "Backend-independent filesystem traits and helpers. Enable the `nfs` feature (enabled by default) for the direct NFS client and canonical examples. See [`files`], [`directory`], [`error`], and [`helpers`]."
)]

/// Connect to an NFS server and configure how the client sends requests.
///
/// Use [`Nfs::connect`](nfs::Nfs::connect) for the server's default root or
/// [`Nfs::builder`](nfs::Nfs::builder) to select an export and set options.
/// On Linux, [`Nfs::from_mount`](nfs::Nfs::from_mount) can reuse the settings
/// of an existing mount.
///
/// - [Read, write, and seek](#the-standard-io-adapter) using standard Rust traits.
/// - [Handle partial failures](#vectors-are-not-transactions) and inspect per-file results.
/// - [Choose authentication](#optional-kerberos-authentication) for your server.
/// - [Stream large files](#large-files-and-parallelism) or [visit directory pages](#directory-callbacks).
///
#[cfg(feature = "nfs")]
#[doc = include_str!("guides/standard_io.md")]
#[doc = include_str!("guides/failure_recovery.md")]
#[doc = include_str!("guides/authentication.md")]
#[doc = include_str!("guides/operations.md")]
pub mod nfs {
    pub use crate::facade::{Nfs, NfsDir, NfsFile};
    pub use crate::native_nfs::{NfsBuilder, NfsClientPool, NfsVersion};
    #[cfg(feature = "rpcsec-gss")]
    pub use vfsi_nfs::RpcsecGssProtection;
    pub use vfsi_nfs::telemetry::{Snapshot as TelemetrySnapshot, Telemetry};
    pub use vfsi_nfs::{
        NfsAuth, NfsEvent, NfsObserver, NfsReadPool, NfsReadPoolOptions, NfsRecoveryPolicy,
    };

    /// Linux mount discovery and local-to-remote path mapping for direct NFS access.
    #[cfg(target_os = "linux")]
    pub mod mount;
}

/// Read directly from a SeaweedFS filer and its volume servers on Linux.
///
/// Enable the experimental `seaweedfs` feature. Use the filer's gRPC port.
/// The low-level builder defaults to writable access, so select read-only
/// explicitly. Use [Tls](seaweedfs::Tls) and a scoped identity outside a trusted test cluster.
///
/// ```no_run
/// use vnfs::{VfsiExt, seaweedfs::SeaweedFs};
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let fs = SeaweedFs::builder("127.0.0.1:18888")
///     .read_only().root("/reports").connect()?;
/// let files = fs.vread(&["index", "summary"])?;
/// # Ok(()) }
/// ```
#[cfg(all(feature = "seaweedfs", target_os = "linux"))]
pub mod seaweedfs {
    pub use vfsi_seaweedfs::{
        Builder, Client, Metrics, ReadEvent, ReadPolicy, SeaweedFs, Snapshot, Tls,
    };
}

/// Access Linux paths through the kernel or route supported NFS mounts directly.
///
/// [`mounted::Auto`] selects a route for each operation. Pin one backend
/// with [mounted::MountSession], or use
/// [`crate::posix::Posix`] to keep all I/O on the kernel path. Direct NFS
/// clients do not share the kernel's caches.
#[cfg(all(feature = "auto", target_os = "linux"))]
pub mod mounted {
    mod session;
    pub use crate::auto::{Auto, AutoDir, AutoFile, AutoRoute};
    pub use session::{Backend, MountClient, MountSession};
}

/// Access local files and mounted filesystems through the operating system.
///
/// Use `Posix::new` to choose the directory that paths resolve against.
#[cfg(all(feature = "posix", unix))]
pub mod posix {
    pub use crate::facade::{Posix, PosixDir, PosixFile};
}

/// Read, write, and stream files on any supported filesystem.
///
/// Use [`VfsiExt`] for [whole files](crate::VfsiExt::vread) or
/// [ranges on open handles](crate::VfsiExt::vread_ops). Use [`Vfsi`] for
/// [individual read results](crate::Vfsi::vread_ops_each) or to
/// [stream several files](crate::Vfsi::vstream_each).
///
/// [`ScalarExt::replace`] publishes a complete file with one atomic rename.
/// Use [`files::ReplaceOptions`] to request a file sync before publication,
/// set creation permissions or require an absent destination.
///
/// [`VfsiExt::vprefetch`] keeps metadata for skipped files and reads small files that fit.
/// [`files::ReadOptions`] limits the total bytes in a read batch.
/// [`files::StreamOptions`] limits the size of each chunk instead.
#[cfg_attr(
    feature = "nfs",
    doc = "\n\n## Runnable examples\n\n### Bulk files\n\nBatch complete small files while preserving input order.\n"
)]
#[cfg_attr(feature = "nfs", doc = concat!("\n```no_run\n", include_str!("../examples/bulk_files.rs"), "\n```\n"))]
#[cfg_attr(
    feature = "nfs",
    doc = "\n### Open handles\n\nRead ranges into caller-owned buffers and close handles explicitly.\n"
)]
#[cfg_attr(feature = "nfs", doc = concat!("\n```no_run\n", include_str!("../examples/open_handles.rs"), "\n```\n"))]
#[cfg_attr(
    feature = "nfs",
    doc = "\n### Bounded streaming\n\nProcess a large file without collecting it in memory.\n"
)]
#[cfg_attr(feature = "nfs", doc = concat!("\n```no_run\n", include_str!("../examples/stream_file.rs"), "\n```\n"))]
pub mod files {
    pub use vfsi_core::api::{
        OpenOptions, PrefetchOptions, PrefetchedFile, ReadOp, ReadOptions, ReadOutput,
        ReplaceOptions, ResourceLimits, StagedCopy, StreamChunk, StreamCompletion, StreamOptions,
        SyncMode, WriteOp, WriteOptions, WriteOutput,
    };
    pub use vfsi_core::{
        AsTarget, Capabilities, CopyOptions, FilesystemStats, FsObjHandle, OpenFlags, OpenOp,
        OpenedFile, ScalarExt, Target, Vfsi, VfsiExt,
    };
}

/// List directories, select metadata, and read or create trees.
///
/// Use [`ScalarExt::list`] or [`VfsiExt::vlist`] for immediate children.
/// Use [`VfsiExt::tree`] or [`VfsiExt::vtree`] to collect recursive listings.
/// For large trees, [`VfsiExt::walk`] visits entries and [`VfsiExt::walk_pages`]
/// delivers pages from one or more roots.
///
/// Pass an [`Attributes`] mask to [`ScalarExt::list_with`]
/// or [`VfsiExt::tree_with`] to request metadata with each entry.
/// Use [`directory::ListDirOptions`] to also set limits or require fields.
///
/// Write a tree with [`VfsiExt::build_tree`] or [`VfsiExt::tree_builder`].
/// [`directory::TreeOptions`] selects the [`directory::TreeBuildMode`] and limits.
#[doc = include_str!("guides/create_tree.md")]
#[cfg_attr(
    feature = "nfs",
    doc = "\n\n## Runnable example\n\nBatch directory metadata or visit a tree incrementally.\n"
)]
#[cfg_attr(feature = "nfs", doc = concat!("\n```no_run\n", include_str!("../examples/directories.rs"), "\n```\n"))]
pub mod directory {
    pub use std::ops::ControlFlow;
    pub use vfsi_core::api::{
        AttrsOptions, CreateDirOp, CursorListing, DepthLimit, DirectoryCursor, DirectoryListing,
        DirectoryPage, ListDirControl, ListDirOptions, OpenedDir, RemoveMode, RemoveOptions,
        RenameGuard, RenameMode, SetAttrs, SetAttrsOp, TraversalCompletion, TreeBuildMode,
        TreeBuilder, TreeEntry, TreeImport, TreeImportOptions, TreeOptions, WalkBudget,
        WalkControl, WalkEvent, WalkEventKind, WalkFailure, WalkIssue, WalkOptions,
    };
    pub use vfsi_core::{
        AttrMask as Attributes, Attrs, DirEntry, FsObjHandle, FsObjId, Permissions,
        VfType as FileType,
    };
}

/// Find out what failed and which inputs were affected.
///
/// - Single-file calls usually return [`IoResult`]. Check the error’s `kind()`
///   for a portable error category.
/// - Batch helpers such as [`VfsiExt::vread`] return [`VResult`].
///   On failure, [`error::IndexedError`] identifies the input when known.
/// - Vector methods such as [`Vfsi::vread_ops_each`] return an [`EachResult`].
///   Check the outer result first, then inspect each [`error::OpError`]
///   for the cause, failure state, and any confirmed I/O progress.
///
/// An input index does not tell you how many operations completed.
/// Before retrying a write, check whether the server might have applied it.
/// Use [`error::native_status`] for protocol details and
/// [`error::transport_kind`] to classify connection errors.
pub mod error {
    pub use crate::{IoError, IoResult};
    pub use vfsi_core::api::ErrorKind;
    pub use vfsi_core::{
        EachResult, FailureState, IndexedError, IoProgress, OpError, OpResult, StatusCode,
        TransportKind, VResult, native_status, transport_kind,
    };
}

pub use vfsi_core::{EachResult, IoError, IoResult, OpResult, VResult};

#[cfg(any(
    feature = "nfs",
    all(feature = "posix", unix),
    all(any(feature = "auto", feature = "uring"), target_os = "linux")
))]
mod application;
// The root keeps only the core application traits, errors, and result alias.
// Other public types have one canonical path under files, directory, error,
// or a backend-specific namespace. Crate-private aliases keep implementation
// modules concise without expanding the external API.
#[cfg(any(
    feature = "nfs",
    all(feature = "posix", unix),
    all(any(feature = "auto", feature = "uring"), target_os = "linux")
))]
pub(crate) use vfsi_core::{
    Capabilities, FilesystemStats, OpenedDir, OpenedFile, Target,
    api::{DirectoryListing, ReadOutput, ResourceLimits, SyncMode, WriteOutput},
};
pub use vfsi_core::{FsObjHandle, ScalarExt, Vfsi, VfsiExt};
#[cfg(any(
    feature = "nfs",
    all(feature = "posix", unix),
    all(any(feature = "auto", feature = "uring"), target_os = "linux")
))]
mod read;
#[cfg(all(feature = "auto", target_os = "linux"))]
pub(crate) use read::ReadRequest;
#[cfg(all(feature = "auto", target_os = "linux"))]
pub(crate) use vfsi_core::api::internal::OwnedReadResult;
pub(crate) use vfsi_core::api::{
    AttrsOptions, ListDirOptions, ReadOp, ReadOptions, RenameMode, WriteOp, WriteOptions,
};

// Keep negative API-contract doctests without presenting unsupported calls
// as introductory documentation on the Nfs constructor.
#[cfg(feature = "nfs")]
#[doc(hidden)]
#[doc = include_str!("api_boundary.md")]
mod api_contract {}

// Compile the published README examples without duplicating them in rustdoc.
#[cfg(feature = "nfs")]
#[doc(hidden)]
#[doc = include_str!("../README.md")]
mod readme_examples {}

#[cfg(any(
    feature = "nfs",
    all(feature = "posix", unix),
    all(any(feature = "auto", feature = "uring"), target_os = "linux")
))]
mod facade;
pub mod helpers;
#[cfg(feature = "nfs")]
pub(crate) use facade::{Nfs, NfsDir, NfsFile};
#[cfg(all(feature = "posix", unix))]
pub(crate) use facade::{Posix, PosixDir, PosixFile};

/// Batched local descriptor I/O through Linux io_uring (opt-in `uring` feature).
#[cfg(all(feature = "uring", target_os = "linux"))]
#[doc = include_str!("guides/uring.md")]
pub mod uring {
    pub use crate::facade::{Uring, UringDir, UringFile};
    pub use vfsi_uring::{Options, Stats, Telemetry};
}
#[cfg(all(feature = "uring", target_os = "linux"))]
pub(crate) use uring::Uring;

/// Aggregate NFS transport counters for optional application diagnostics.
/// These counters are process-wide, not per client, and may include other
/// concurrent NFS clients in the same process.
#[cfg(feature = "nfs")]
pub mod diagnostics {
    /// Whether a command should emit optional timing and fallback diagnostics.
    /// Only the exact setting `VNFS_PROFILE=1` enables profiling.
    pub fn profiling() -> bool {
        std::env::var_os("VNFS_PROFILE").as_deref() == Some(std::ffi::OsStr::new("1"))
    }

    /// With `VNFS_STATS=1`, drain the process-wide counters and report them
    /// to stderr. Coordinate calls as for [take_and_reset]. Reporting is
    /// best-effort so it can also be used when dropping a command session.
    pub fn print_stats() {
        use std::io::Write;
        if std::env::var_os("VNFS_STATS").as_deref() == Some(std::ffi::OsStr::new("1")) {
            let _ = write!(std::io::stderr().lock(), "{}", take_and_reset());
        }
    }

    /// Snapshot of process-wide NFS compound and RPC activity.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct Snapshot {
        /// Compounds whose RPC call returned successfully; lost replies and
        /// other transport failures are not included.
        pub compounds: u64,
        pub operations: u64,
        /// None unless VNFS_STATS=1 was set before the first compound.
        /// Counts encoded NFS requests, not full transport records.
        pub compound_bytes: Option<u64>,
        pub max_operations: u64,
        pub rpc_calls: u64,
        pub rpc_micros: u64,
    }

    /// Stable human-readable counters for optional command diagnostics.
    /// Empty snapshots render nothing; successful compounds and RPC attempts
    /// remain separate measurements.
    impl std::fmt::Display for Snapshot {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            if self.compounds > 0 {
                let bytes = self
                    .compound_bytes
                    .map_or_else(|| "unknown".into(), |n| n.to_string());
                let average = self.compound_bytes.map_or_else(
                    || "unknown".into(),
                    |n| format!("{:.0}", n as f64 / self.compounds as f64),
                );
                writeln!(
                    f,
                    "[vnfs] compounds={} avg_ops={:.2} max_ops={} avg_bytes={} total_bytes={}",
                    self.compounds,
                    self.operations as f64 / self.compounds as f64,
                    self.max_operations,
                    average,
                    bytes
                )?;
            }
            if self.rpc_calls > 0 {
                writeln!(
                    f,
                    "[vnfs] rpc_calls={} avg_rpc_ms={:.2} total_rpc_ms={:.1}",
                    self.rpc_calls,
                    self.rpc_micros as f64 / self.rpc_calls as f64 / 1000.0,
                    self.rpc_micros as f64 / 1000.0
                )?;
            }
            Ok(())
        }
    }

    /// Drain process-wide counters. Consumers must coordinate: another call
    /// drains the same counters. Fields are sampled independently, so
    /// concurrent activity can straddle measurement windows.
    pub fn take_and_reset() -> Snapshot {
        let (compounds, operations, compound_bytes, max_operations) =
            vfsi_nfs::compound::compound_stats();
        let (rpc_calls, rpc_micros) = vfsi_nfs::compound::rpc_stats();
        Snapshot {
            compounds,
            operations,
            compound_bytes: vfsi_nfs::compound::compound_byte_stats_enabled()
                .then_some(compound_bytes),
            max_operations,
            rpc_calls,
            rpc_micros,
        }
    }
}

/// Linux-mounted path routing with conservative automatic direct NFSv4 selection.
#[cfg(all(feature = "auto", target_os = "linux"))]
mod auto;
#[cfg(all(feature = "auto", target_os = "linux"))]
pub(crate) use auto::{Auto, AutoDir, AutoFile};

/// Import vector calls, traversal, and common results with `use vnfs::prelude::*;`.
///
/// Add `use vnfs::ScalarExt;` for individual operations such as [`ScalarExt::read`].
/// Recursive helpers such as [`VfsiExt::tree`] already batch work from one root.
///
/// ```compile_fail,E0599
/// use vnfs::prelude::*;
/// fn missing_import(fs: &impl Vfsi) {
///     let _ = fs.read("config.toml");
/// }
/// ```
///
/// Import request types from [`files`] or [`directory`] and choose a client
/// such as `vnfs::nfs::Nfs` separately.
pub mod prelude {
    pub use crate::{EachResult, IoError, IoResult, VResult, Vfsi, VfsiExt};
}

// Internal compatibility imports for implementation modules only. These are
// deliberately crate-private; external callers use the grouped namespaces.
#[cfg(all(test, feature = "auto", target_os = "linux"))]
pub(crate) use std::io::ErrorKind;
pub(crate) use std::ops::ControlFlow;
pub(crate) use vfsi_core::AttrMask as Attributes;
#[cfg(all(feature = "auto", target_os = "linux"))]
pub(crate) use vfsi_core::DirEntry;
pub(crate) use vfsi_core::VfType as FileType;
pub(crate) use vfsi_core::api::{
    CreateDirOp, DepthLimit, RemoveMode, RemoveOptions, SetAttrsOp, StreamCompletion,
    StreamOptions, TraversalCompletion,
};
pub(crate) use vfsi_core::{Attrs, OpenFlags, OpenOp, TransportKind};
#[cfg(all(feature = "auto", target_os = "linux"))]
pub(crate) use vfsi_sync::ReadAllOptions;
#[cfg(feature = "nfs")]
mod native_nfs;
#[cfg(all(feature = "auto", target_os = "linux"))]
pub(crate) use native_nfs::NfsVersion;

#[cfg(all(feature = "auto", target_os = "linux"))]
pub(crate) use vfsi_core::api::ReadIntoResult;

#[cfg(test)]
use vfsi_sync::test_support::test_native_code;
