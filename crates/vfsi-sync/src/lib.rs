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
//! Use [`VfsiExt::tree_writer`] for a sequence of files or a large input stream. It keeps
//! entry names for duplicate detection and writes each chunk directly to the
//! open file. Call [`TreeFile::finish`] to catch close errors and
//! [`TreeWriter::finish`] to publish the staged tree. This example needs
//! [`Capabilities::RENAME_NOREPLACE`].
//!
//! ```rust
//! use std::io::{self, Read};
//! use vfsi_sync::{TreeCreateMode, TreeEntry, TreeOptions, VfsiExt};
//!
//! fn unpack(fs: &impl VfsiExt, mut input: impl Read) -> io::Result<()> {
//!     let options = TreeOptions::new()
//!         .with_mode(TreeCreateMode::Atomic)
//!         .with_max_bytes(64 * 1024 * 1024);
//!     let mut tree = fs.tree_writer("out", options)?;
//!     tree.mkdir("empty")?;
//!     tree.add(TreeEntry::file("docs/title", b"Report"))?;
//!     tree.add(TreeEntry::reader("docs/extra", io::empty()))?;
//!     let mut file = tree.create_file("docs/data.bin")?;
//!     io::copy(&mut input, &mut file)?;
//!     file.finish()?;
//!     tree.finish()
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
