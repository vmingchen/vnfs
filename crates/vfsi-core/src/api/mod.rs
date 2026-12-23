//! Portable synchronous vectorized filesystem API.
//!
//! Implement [`Vfsi`] for native vector execution. Every implementation gets
//! [`VfsiExt`] for batches and traversal and [`ScalarExt`] for individual operations.
//! This module has no backend, native RPC, or runtime dependencies.
//!
//! Portable I/O requests borrow application handles. Native requests use backend operands.
//!
//! Value-style options use `with_<property>(value)` to configure a copy and
//! `<property>()` to inspect it. Neither performs I/O. Read-budget overrides
//! remain optional: `None` inherits the client's policy. Resolve inherited
//! limits before interpreting them as effective execution budgets.

pub type Error = std::io::Error;
pub use crate::{
    AttrMask as Attributes, Attrs, Capabilities, CopyOptions, DirEntry, FilesystemStats, FsObjId,
    OpenFlags, OpenOp, Permissions, RemoveOptions, StatusCode, TransportKind, VfType as FileType,
};
pub use crate::{
    EachResult, FailureState, IndexedError, IoProgress, IoResult, OpError, OpResult, VResult,
};
/// Opaque identity of a destination entry, captured by [Vfsi::rename_guard].
/// Use only with the issuing filesystem. A guard identifies the object,
/// not its contents or the history of names referring to it.
#[derive(PartialEq, Eq)]
pub struct RenameGuard {
    identity: Box<[u8]>,
    directory: bool,
}

impl std::fmt::Debug for RenameGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenameGuard")
            .field("directory", &self.directory)
            .finish_non_exhaustive()
    }
}

impl RenameGuard {
    #[doc(hidden)]
    pub fn from_backend(identity: Box<[u8]>, directory: bool) -> Self {
        Self {
            identity,
            directory,
        }
    }

    #[doc(hidden)]
    pub fn identity(&self) -> &[u8] {
        &self.identity
    }

    /// Whether the observed destination was a directory.
    pub fn is_dir(&self) -> bool {
        self.directory
    }
}

/// Per-pair rename semantics requested by [`Vfsi::vrename_each`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RenameMode<'a> {
    /// Replace a destination according to ordinary filesystem rename semantics.
    #[default]
    Replace,
    /// Fail atomically if the destination already exists.
    NoReplace,
    /// Atomically exchange the source and destination names.
    /// Both paths must exist. This is available only on backends that provide
    /// native exchange semantics; it is never emulated as multiple operations.
    Exchange,
    /// Replace only if the destination still names the observed object.
    ReplaceIf(&'a RenameGuard),
    /// Exchange only if the destination still names the observed object.
    ExchangeIf(&'a RenameGuard),
}
pub use std::io::ErrorKind;
pub use std::ops::ControlFlow;
mod io;
pub use io::SyncMode;
mod open;
pub use open::OpenOptions;
mod handles;
pub use handles::{DirHandle, FileHandle};
mod vfsi;
pub use vfsi::Vfsi;
mod extensions;
pub use extensions::tree::{TreeBuildMode, TreeBuilder, TreeEntry, TreeOptions};
pub use extensions::{ScalarExt, VfsiExt};
mod metadata;
pub use metadata::{AttrsOptions, SetAttrs, SetAttrsOp};
mod mkdir;
pub use mkdir::CreateDirOp;
mod read;
pub use read::{ReadOp, ReadOptions, ReadOutput};
mod replace;
pub use replace::ReplaceOptions;
mod write;
pub use write::{WriteOp, WriteOptions};
mod visit;
pub use visit::{ListDirControl, ListDirOptions, WalkOptions};
mod support;
pub use support::{
    DEFAULT_DIRECTORY_MAX_ENTRIES, DEFAULT_DIRECTORY_MAX_PATH_BYTES,
    DEFAULT_READ_ALLV_MAX_TOTAL_BYTES, DEFAULT_READ_MAX_BYTES, DEFAULT_READ_STREAM_CHUNK_BYTES,
    DEFAULT_READV_MAX_TOTAL_BYTES, DEFAULT_WALK_MAX_DEPTH, DepthLimit, DirectoryListing,
    ResourceLimits, StreamChunk, StreamCompletion, StreamOptions, TraversalCompletion,
};
pub use support::{ReadIntoResult, WriteOutput};
mod paging;
pub use paging::{CursorListing, DirectoryCursor, DirectoryPage};
mod listdir;
mod traversal;
#[doc(hidden)]
pub use traversal::walk_events;
pub use traversal::{WalkControl, WalkEvent, WalkEventKind};

// Keep invalid examples in the doctest suite, outside the public API pages.
#[doc(hidden)]
#[doc = include_str!("option_contracts.md")]
mod option_contracts {}

/// Choose which entries to remove. The default is nonrecursive.
///
/// Pass the mode to [`ScalarExt::remove_with`], [`VfsiExt::vremove_with`]
/// or [`Vfsi::vremove_each`]. Use [`RemoveOptions::with_mode`] to also tune error handling.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RemoveMode {
    /// Remove a file, symlink or empty directory without descending into it.
    #[default]
    Entry,
    /// Remove a non-directory entry, including a symlink.
    File,
    /// Remove an empty directory. Reject a final symlink.
    Directory,
    /// Recursively remove a directory. Reject files and symlinks at the root.
    Tree,
    /// Remove a file, symlink or whole directory tree. Symlink targets are left intact.
    EntryOrTree,
    /// Remove descendants while retaining the directory root. Final symlinks
    /// are not followed at admission. Path-based backends can resolve names
    /// again while removing entries.
    Contents,
}

/// Unstable dispatch projections for workspace backend implementations.
#[doc(hidden)]
pub mod internal {
    pub use super::extensions::open_one;
    pub use super::paging::{
        NativeDirectoryCursor, NativeDirectoryPage, native_directory_pages,
        native_directory_pages_with_cursors,
    };
    pub use super::read::{ReadRequest, consume_ops, public_read_results, read_batch};
    pub use super::support::FsReadResult as OwnedReadResult;
}

/// Common imports for backend-independent application code.
pub mod prelude {
    pub use super::{
        AsTarget, Attributes, AttrsOptions, ControlFlow, CopyOptions, CreateDirOp, DirHandle,
        EachResult, FileHandle, IoResult, ListDirControl, ListDirOptions, OpenFlags, OpenOp,
        ReadOp, ReadOptions, ReadOutput, RemoveMode, RemoveOptions, RenameMode, ResourceLimits,
        SetAttrsOp, StreamChunk, StreamOptions, SyncMode, Target, VResult, Vfsi, VfsiExt,
        WalkOptions, WriteOp, WriteOptions,
    };
}

/// Borrowed filesystem operand: a path to resolve or an already-open object.
/// Used by attribute updates, filesystem statistics, and scalar conveniences.
/// Handle targets retain object identity across rename/unlink; path symlink
/// policies do not change that identity. A target never owns or closes a handle.
#[derive(Debug)]
pub enum Target<'a, F> {
    Path(&'a std::path::Path),
    File(&'a F),
}
impl<F> Copy for Target<'_, F> {}
impl<F> Clone for Target<'_, F> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<F> Target<'_, F> {
    pub fn path(path: &impl AsRef<std::path::Path>) -> Target<'_, F> {
        Target::Path(path.as_ref())
    }
    pub fn file(file: &F) -> Target<'_, F> {
        Target::File(file)
    }
}
/// Borrow a target for metadata queries, attribute updates or filesystem statistics.
/// Paths can be passed directly; use [`Target`] for handles or mixed vectors.
/// Conversion performs no I/O. Clients convert each operand once at preflight
/// and retain that target for routing, execution, and error context.
pub trait AsTarget<F> {
    fn as_target(&self) -> Target<'_, F>;
}
impl<F, P: AsRef<std::path::Path>> AsTarget<F> for P {
    fn as_target(&self) -> Target<'_, F> {
        Target::Path(self.as_ref())
    }
}
impl<F> AsTarget<F> for Target<'_, F> {
    fn as_target(&self) -> Target<'_, F> {
        match self {
            Self::Path(path) => Target::Path(path),
            Self::File(file) => Target::File(file),
        }
    }
}

#[cfg(test)]
mod target_tests {
    use super::*;
    #[test]
    fn borrowed_targets_and_handle_operations_do_not_require_cloning_handles() {
        struct NonClone;
        fn copy<T: Copy>(value: T) -> (T, T) {
            (value, value)
        }
        let file = NonClone;
        let (first, second) = copy(Target::file(&file));
        for target in [first, second.as_target()] {
            assert!(matches!(target, Target::File(actual) if std::ptr::eq(actual, &file)));
        }
        let (first, second) = copy(
            SetAttrsOp::file(&file)
                .len(0)
                .with_follow_final_symlink(false),
        );
        for op in [first, second] {
            assert_eq!(op.requested_len(), Some(0));
            assert!(!op.follow_final_symlink());
            assert!(matches!(op.target(), Target::File(actual) if std::ptr::eq(*actual, &file)));
        }
        let path = std::path::Path::new("/file");
        let direct: Target<'_, NonClone> = path.as_target();
        let explicit: Target<'_, NonClone> = Target::path(&path);
        for target in [direct, explicit] {
            assert!(matches!(target, Target::Path(actual) if actual == path));
        }
    }
}
