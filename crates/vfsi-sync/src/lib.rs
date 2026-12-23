//! Synchronous filesystem contracts.
//!
//! Assemble a tree with [`VfsiExt::tree_builder`] and execute the plan with
//! [`api::TreeBuilder::build`]. Select [`api::TreeCreateMode::Fresh`] to
//! create an absent root under an existing parent without staging.
//!
//! Application code uses [`Vfsi`] and [`VfsiExt`]. Backend implementers use
//! [`backend::HandleBackend`] and [`backend::VectorBackend`]; shared defaults
//! live in [`backend::helpers`].
//!
//! # Streaming a tree through an [`FsClient`]
//!
//! Use [`api::TreeBuilder::add_stream`] for short-lived readers and
//! [`api::TreeBuilder::add_writer`] for generated chunks. Both run immediately.
//! The example needs atomic no-replace rename support.
//!
//! ```no_run
//! use vfsi_sync::{api::TreeCreateMode, VfsiExt};
//! fn unpack(fs: &impl VfsiExt, input: impl std::io::Read) -> Result<(), Box<dyn std::error::Error>> {
//!     fs.tree_builder("out")
//!         .with_mode(TreeCreateMode::Atomic)
//!         .add_stream("docs/data.bin", input)
//!         .add_writer("index", |file| writeln!(file, "docs/data.bin"))
//!         .build()?;
//!     Ok(())
//! }
//! ```
//!
//! Use a trusted, stable destination. See [`TreeOptions`] for limits and path safety.

#[doc(hidden)]
pub use vfsi_core::path;
pub use vfsi_core::*;

mod contracts;
pub use contracts::{BackendDirectoryPage, DirPageCursor, DirectoryPage, ReadAllOptions};
mod application_macros;
mod client;
pub use client::{FsClient, FsDir, FsRead, FsReadInto, FsWrite, OpenFile};
/// Native execution contracts for backend implementers and language bindings.
/// Application callers use [`Vfsi`] and [`VfsiExt`].
pub mod backend;

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub mod test_support;

// Preserve backend-facing paths while the canonical portable types live in core.
pub use vfsi_core::api::{
    DEFAULT_DIRECTORY_MAX_ENTRIES, DEFAULT_DIRECTORY_MAX_PATH_BYTES,
    DEFAULT_READ_ALLV_MAX_TOTAL_BYTES, DEFAULT_READ_MAX_BYTES, DEFAULT_READ_STREAM_CHUNK_BYTES,
    DEFAULT_READV_MAX_TOTAL_BYTES, DEFAULT_WALK_MAX_DEPTH, DepthLimit, DirectoryListing,
    ListDirOptions, OpenOptions, ReadIntoResult as FsReadIntoResult, ReadOptions, ResourceLimits,
    StreamChunk, StreamCompletion, StreamOptions, TraversalCompletion, WalkControl, WalkEvent,
    WalkEventKind, WriteOutput as FsWriteResult, walk_events,
};

#[doc(hidden)]
pub mod application;

pub use vfsi_core::api::internal::OwnedReadResult as FsReadResult;
