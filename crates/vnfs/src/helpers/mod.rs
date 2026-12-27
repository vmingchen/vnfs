//! Create directory trees, copy or move files, and summarize directory contents.
//!
//! For planned or streamed trees, see [Build a directory tree](../directory/index.html#build-a-directory-tree).
//! Use [`copy_items`] or [`move_items`]
//! to transfer existing paths, and [`tree_stats`] to count files and bytes.
//! These helpers batch independent operations where possible. An error can
//! leave completed changes in place.

#![cfg_attr(feature = "nfs", doc = include_str!("README.md"))]

#[cfg(all(test, feature = "test-faults", feature = "auto", target_os = "linux"))]
mod tree;

mod transfer;
pub use transfer::{
    CopyLayout, Existing, TransferOptions, TransferProgress, TransferSummary, UnsupportedEntry,
    copy_files_between, copy_items, copy_items_with_progress, copy_tree, copy_tree_with_progress,
    move_items, move_items_with_progress,
};
mod fold;
pub use fold::{DirectoryFold, EntryPosition};
mod stats;
pub use stats::{TreeStats, tree_stats};
mod data;
pub use data::{WriterCopyOptions, copy_to_writer, copy_to_writers, copy_with_writers};

mod path;
pub use path::{MappedPaths, OperandPaths, PathMapper, ResolvePath};

#[cfg(unix)]
mod metadata;
#[cfg(unix)]
pub use metadata::Metadata;
