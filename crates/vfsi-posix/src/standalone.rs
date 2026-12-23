use crate::{FsClient, PosixBackend, PosixIo, api::*};
use std::path::{Path, PathBuf};

/// A local client for generic code and operations on retained handles.
pub type Local = FsClient<PosixBackend>;

/// Obtain an independent handle owner without opening a directory.
/// Use the same client for all operations on a given handle.
/// Keep the client in a local variable when using [`VfsiExt::tree_writer`].
/// See the [tree writing example](index.html#write-a-directory-tree).
///
/// ```
/// use vfsi_posix::{local, VfsiExt};
/// let fs = local();
/// let files = fs.vopen(&["Cargo.toml"])?;
/// fs.vclose(files)?;
/// # Ok::<(), vfsi_posix::api::IndexedError>(())
/// ```
pub fn local() -> Local {
    FsClient::new(PosixBackend::process(PosixIo))
}

#[doc(hidden)]
#[deprecated(note = "use vread_each_with instead")]
pub fn vread_with_each(paths: &[impl AsRef<Path>], options: ReadOptions) -> EachResult<Vec<u8>> {
    vread_each_with(paths, options)
}

// Forward whole batches, keeping validation, ordering, and error attribution
// in the portable implementation. No global client lock or cached cwd.
macro_rules! functions {
    ($(#[doc = $summary:literal] $trait:ident::$name:ident($($arg:ident: $ty:ty),*) -> $result:ty;)+) => {$(
        #[doc = $summary]
        #[doc = concat!("\n\nSee [`", stringify!($trait), "::", stringify!($name), "`] for details.")]
        pub fn $name($($arg: $ty),*) -> $result {
            local().$name($($arg),*)
        }
    )+};
}

functions! {
    /// Read multiple complete files as bytes in input order.
    VfsiExt::vread(paths: &[impl AsRef<Path>]) -> VResult<Vec<Vec<u8>>>;
    /// Read whole files and keep each successful file alongside any errors.
    VfsiExt::vread_each(paths: &[impl AsRef<Path>]) -> EachResult<Vec<u8>>;
    /// Read multiple complete files under a shared byte budget.
    VfsiExt::vread_with(paths: &[impl AsRef<Path>], options: ReadOptions) -> VResult<Vec<Vec<u8>>>;
    /// Read whole files with one outcome per path under a shared byte limit.
    VfsiExt::vread_each_with(paths: &[impl AsRef<Path>], options: ReadOptions) -> EachResult<Vec<u8>>;
    /// Read multiple complete files as UTF-8 text in input order.
    VfsiExt::vread_to_strings(paths: &[impl AsRef<Path>]) -> VResult<Vec<String>>;
    /// Read multiple UTF-8 files under a shared byte budget.
    VfsiExt::vread_to_strings_with(paths: &[impl AsRef<Path>], options: ReadOptions) -> VResult<Vec<String>>;
    /// Write several files directly from `(path, contents)` pairs.
    VfsiExt::vwrite(entries: &[(impl AsRef<Path>, impl AsRef<[u8]>)]) -> VResult<()>;
    /// Write whole files and report each open, write, or close failure by input.
    VfsiExt::vwrite_each(entries: &[(impl AsRef<Path>, impl AsRef<[u8]>)]) -> EachResult<()>;
    /// Publish multiple files with a separate atomic rename for each.
    VfsiExt::vreplace(entries: &[(impl AsRef<Path>, impl AsRef<[u8]>)]) -> VResult<()>;
    /// Share permissions, sync, and overwrite settings across file replacements.
    VfsiExt::vreplace_with(entries: &[(impl AsRef<Path>, impl AsRef<[u8]>)], options: ReplaceOptions) -> VResult<()>;
    /// Read standard metadata for multiple paths.
    VfsiExt::vattrs(paths: &[impl AsRef<Path>]) -> VResult<Vec<Attrs>>;
    /// Read standard metadata for multiple paths without following final symlinks.
    VfsiExt::vattrs_nofollow(paths: &[impl AsRef<Path>]) -> VResult<Vec<Attrs>>;
    /// Select metadata fields and symlink handling for multiple targets.
    VfsiExt::vattrs_with(paths: &[impl AsRef<Path>], options: impl Into<AttrsOptions>) -> VResult<Vec<Attrs>>;
    /// Read selected metadata for each path.
    Vfsi::vattrs_each(paths: &[impl AsRef<Path>], options: AttrsOptions) -> EachResult<Attrs>;
    /// Query the filesystem for each path in input order.
    VfsiExt::vfilesystem_stats(paths: &[impl AsRef<Path>]) -> VResult<Vec<FilesystemStats>>;
    /// Query the containing filesystem for each path.
    Vfsi::vfilesystem_stats_each(paths: &[impl AsRef<Path>]) -> EachResult<FilesystemStats>;
    /// Collect one shallow listing per directory in input order.
    VfsiExt::vlist(paths: &[impl AsRef<Path>]) -> VResult<Vec<DirectoryListing>>;
    /// List several directories with selected metadata and shared limits.
    VfsiExt::vlist_with(paths: &[impl AsRef<Path>], options: impl Into<ListDirOptions>) -> VResult<Vec<DirectoryListing>>;
    /// Keep a shallow listing or error for each directory.
    VfsiExt::vlist_each(paths: &[impl AsRef<Path>], options: impl Into<ListDirOptions>) -> EachResult<DirectoryListing>;
    /// Collect several trees recursively, grouping listings by root.
    VfsiExt::vtree(paths: &[impl AsRef<Path>]) -> VResult<Vec<Vec<DirectoryListing>>>;
    /// Collect several trees with selected metadata and shared traversal limits.
    VfsiExt::vtree_with(paths: &[impl AsRef<Path>], options: impl Into<ListDirOptions>) -> VResult<Vec<Vec<DirectoryListing>>>;
    /// Walk a tree depth first, reporting entry and exit events.
    VfsiExt::walk(root: impl AsRef<Path>, options: impl Into<WalkOptions>, visitor: impl FnMut(&WalkEvent) -> IoResult<WalkControl>) -> IoResult<TraversalCompletion>;
    /// Stream multiple files with the default chunk size.
    VfsiExt::vstream(paths: &[impl AsRef<Path>], callback: impl FnMut(usize, StreamChunk<'_>) -> IoResult<ControlFlow<()>>) -> VResult<Vec<StreamCompletion>>;
    /// Stream multiple files with the same maximum chunk size.
    VfsiExt::vstream_with(paths: &[impl AsRef<Path>], options: StreamOptions, callback: impl FnMut(usize, StreamChunk<'_>) -> IoResult<ControlFlow<()>>) -> VResult<Vec<StreamCompletion>>;
    /// Deliver bounded chunks by callback and track progress for each file.
    Vfsi::vstream_each(paths: &[impl AsRef<Path>], options: StreamOptions, callback: impl FnMut(usize, StreamChunk<'_>) -> IoResult<ControlFlow<()>>) -> EachResult<StreamCompletion>;
    /// Create multiple independent directories with default permissions.
    VfsiExt::vmkdir(paths: &[impl AsRef<Path>]) -> VResult<()>;
    /// Create directories with default permissions and retain each outcome.
    VfsiExt::vmkdir_each(paths: &[impl AsRef<Path>]) -> EachResult<()>;
    /// Create independent directories with a separate mode for each.
    VfsiExt::vmkdir_ops(ops: &[CreateDirOp<impl AsRef<Path>>]) -> VResult<()>;
    /// Create independent directories with per-path permissions and outcomes.
    Vfsi::vmkdir_ops_each(ops: &[CreateDirOp<impl AsRef<Path>>]) -> EachResult<()>;
    /// Copy multiple file pairs, following source symlinks.
    VfsiExt::vcopy(pairs: &[(impl AsRef<Path>, impl AsRef<Path>)]) -> VResult<()>;
    /// Copy file pairs with a shared source symlink policy.
    VfsiExt::vcopy_with(pairs: &[(impl AsRef<Path>, impl AsRef<Path>)], options: CopyOptions) -> VResult<()>;
    /// Copy file pairs with a separate outcome for each pair.
    Vfsi::vcopy_each(pairs: &[(impl AsRef<Path>, impl AsRef<Path>)], options: CopyOptions) -> EachResult<()>;
    /// Move multiple entries using the default replacement rules.
    VfsiExt::vrename(pairs: &[(impl AsRef<Path>, impl AsRef<Path>)]) -> VResult<()>;
    /// Choose replacement, no replacement, or exchange for multiple renames.
    VfsiExt::vrename_with(pairs: &[(impl AsRef<Path>, impl AsRef<Path>)], options: RenameMode) -> VResult<()>;
    /// Rename path pairs using one replacement or exchange policy.
    Vfsi::vrename_each(pairs: &[(impl AsRef<Path>, impl AsRef<Path>)], options: RenameMode) -> EachResult<()>;
    /// Remove multiple entries without descending into directories.
    VfsiExt::vremove(paths: &[impl AsRef<Path>]) -> VResult<()>;
    /// Select a shared removal mode and error policy for multiple paths.
    VfsiExt::vremove_with(paths: &[impl AsRef<Path>], options: impl Into<RemoveOptions>) -> VResult<()>;
    /// Remove entries, trees, or directory contents by path.
    Vfsi::vremove_each(paths: &[impl AsRef<Path>], options: impl Into<RemoveOptions>) -> EachResult<()>;
    /// Delete multiple directory trees, including their roots.
    VfsiExt::vremove_tree(paths: &[impl AsRef<Path>]) -> VResult<()>;
    /// Empty multiple directory trees, keeping their roots.
    VfsiExt::vempty_tree(paths: &[impl AsRef<Path>]) -> VResult<()>;
    /// Set multiple files’ modification times to the same client timestamp.
    VfsiExt::vtouch(paths: &[impl AsRef<Path>]) -> VResult<()>;
    /// Shrink or extend multiple files to the same length.
    VfsiExt::vtruncate(paths: &[impl AsRef<Path>], len: u64) -> VResult<()>;
    /// Apply the same permissions to multiple paths.
    VfsiExt::vchmod(paths: &[impl AsRef<Path>], permissions: Permissions) -> VResult<()>;
    /// Set the same owner, group, or both on multiple paths.
    VfsiExt::vchown(paths: &[impl AsRef<Path>], uid: Option<u32>, gid: Option<u32>) -> VResult<()>;
    /// Apply the same metadata changes to several paths.
    VfsiExt::vset_attrs(paths: &[impl AsRef<Path>], changes: SetAttrs) -> VResult<()>;
    /// Apply individual metadata changes to multiple paths.
    VfsiExt::vset_attrs_ops(ops: &[SetAttrsOp<impl AsRef<Path>>]) -> VResult<()>;
    /// Apply selected changes to each path.
    Vfsi::vset_attrs_ops_each(ops: &[SetAttrsOp<impl AsRef<Path>>]) -> EachResult<()>;
    /// Create symbolic links from `(target, link)` pairs.
    VfsiExt::vsymlink(pairs: &[(impl AsRef<Path>, impl AsRef<Path>)]) -> VResult<()>;
    /// Create symbolic links from `(target text, link path)` pairs.
    Vfsi::vsymlink_each(pairs: &[(impl AsRef<Path>, impl AsRef<Path>)]) -> EachResult<()>;
    /// Read symbolic link targets in input order.
    VfsiExt::vread_link(paths: &[impl AsRef<Path>]) -> VResult<Vec<PathBuf>>;
    /// Read the target of each symbolic link without following it.
    Vfsi::vread_link_each(paths: &[impl AsRef<Path>]) -> EachResult<PathBuf>;
    /// Create hard links from `(source, link)` pairs.
    VfsiExt::vhard_link(pairs: &[(impl AsRef<Path>, impl AsRef<Path>)]) -> VResult<()>;
    /// Create hard links from `(existing source, new link path)` pairs.
    Vfsi::vhard_link_each(pairs: &[(impl AsRef<Path>, impl AsRef<Path>)]) -> EachResult<()>;
}

/// Visit directory pages across multiple roots. See [`Vfsi::vwalk_pages_each`].
pub fn vwalk_pages_each<C: Into<ListDirControl>>(
    paths: &[impl AsRef<Path>],
    options: ListDirOptions,
    callback: impl FnMut(usize, DirectoryListing) -> IoResult<C>,
) -> EachResult<TraversalCompletion> {
    local().vwalk_pages_each(paths, options, callback)
}

/// Plan entries relative to a local root. Only [TreeBuilder::build] performs I/O.
pub fn tree_builder<'a>(root: impl AsRef<Path>) -> TreeBuilder<'a, crate::Local> {
    TreeBuilder::from_client(local(), root)
}

/// Build a local tree from a complete manifest. See [VfsiExt::build_tree].
pub fn build_tree<'a>(
    root: impl AsRef<Path>,
    entries: impl IntoIterator<Item = TreeEntry<'a>>,
) -> VResult<()> {
    local().build_tree(root, entries)
}

/// Build a local tree with explicit publication and resource limits.
pub fn build_tree_with<'a>(
    root: impl AsRef<Path>,
    entries: impl IntoIterator<Item = TreeEntry<'a>>,
    options: TreeOptions,
) -> VResult<()> {
    local().build_tree_with(root, entries, options)
}
