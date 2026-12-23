//! Protocol-neutral vectorized filesystem contracts for the VFSI workspace.
//!
//! Assemble a tree with [`VfsiExt::tree_builder`] and execute the plan with
//! [`api::TreeBuilder::build`]. Select [`api::TreeCreateMode::Fresh`] to
//! create an absent root under an existing parent without staging.
//!
//! [`Vfsi`] provides native vector execution. [`VfsiExt`] adds batch helpers
//! and traversal. Use [`VfsiExt::build_tree`] to batch [`TreeEntry`] values or
//! [`VfsiExt::tree_writer`] to stream a tree. [`TreeCreateMode`] controls publication.
//! Import [`ScalarExt`] explicitly for single-file operations.
//! Portable requests, results, options, and imports live in [`api`].
//! No filesystem backend, RPC library, or async runtime is required.
//! The `vnfs` crate supplies NFS clients and re-exports these same contracts.
//!
//! ```no_run
//! use vfsi_core::{Vfsi, VfsiExt};
//! fn load_parts(fs: &impl Vfsi) -> vfsi_core::VResult<Vec<Vec<u8>>> {
//!     fs.vread(&["/file-1", "/file-2"])
//! }
//! ```
//!
//! The other root types support backend implementation; application read/write
//! operations should be imported from [`api`] for the portable specializations.
//! [`api::WriteOp`] and the native [`WriteOp`] share one operation definition;
//! their offset types preserve positional versus cursor/append semantics.

#[macro_use]
mod flags;
mod error;
mod outcome;
/// An I/O result for scalar calls and rejection before vector dispatch.
pub type IoResult<T> = std::io::Result<T>;

/// A batch that returns all values on success or one [`IndexedError`] on failure.
/// Other operations may have succeeded. Use [`EachResult`] for per-input outcomes.
pub type VResult<T> = std::result::Result<T, IndexedError>;

pub use outcome::{EachResult, FailureState, IoProgress, OpError, OpResult};
#[doc(hidden)]
pub mod internal;
pub mod path;
mod types;
mod write;
pub use write::WriteOp;

pub use error::{
    IndexedError, RpcError, RpcResult, STATUS_TRANSPORT, TransportKind, native_status,
    transport_kind,
};
pub use types::*;

/// Portable application contracts, operations, options, and extension workflows.
pub mod api;
pub use api::{
    AsTarget, CreateDirOp, DirHandle, FileHandle, ScalarExt, SetAttrs, SetAttrsOp, Target,
    TreeBuilder, TreeCreateMode, TreeEntry, TreeFile, TreeOptions, TreeWriter, Vfsi, VfsiExt,
};
