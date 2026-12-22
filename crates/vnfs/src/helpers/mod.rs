//! Create directory trees, copy or move files, and summarize directory contents.
//!
//! Use [`TreeBuilder`] for a new root with in-memory files. For readers, copies
//! or incremental writes, see [tree creation](../directory/index.html#creating-a-tree).
//! Use [`copy_items`] or [`move_items`]
//! to transfer existing paths, and [`tree_stats`] to count files and bytes.
//! These helpers batch independent operations where possible. An error can
//! leave completed changes in place.

#![cfg_attr(feature = "nfs", doc = include_str!("README.md"))]

mod tree;
pub use tree::{Tree, TreeBuilder};

mod transfer;
pub use transfer::{
    CopyLayout, Existing, TransferOptions, TransferProgress, TransferSummary, UnsupportedEntry,
    copy_items, copy_items_with_progress, copy_tree, copy_tree_with_progress, move_items,
    move_items_with_progress,
};
mod stats;
pub use stats::{TreeStats, tree_stats};
mod data;
pub use data::{WriterCopyOptions, copy_to_writer, copy_to_writers};

mod path;
pub use path::{MappedPaths, OperandPaths, PathMapper, ResolvePath};
