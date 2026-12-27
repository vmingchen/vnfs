use crate::api::{
    AsTarget, Attrs, CopyOptions, CreateDirOp, DirectoryListing, IoError, IoResult, OpenOp,
    OpenOptions, SetAttrs, SetAttrsOp, VResult,
};
use std::path::Path;

use super::{OpenedFile, Vfsi};
mod listings;
mod metadata;
mod reads;
mod streaming;
mod traversal;
pub(super) mod tree;
mod writes;

fn open_each<F: Vfsi + ?Sized>(fs: &F, requests: &[OpenOp<'_>]) -> crate::EachResult<F::File> {
    Ok(checked_open_slots(
        fs,
        fs.vopen_ops_each(requests)?,
        requests.len(),
    ))
}

fn checked_open_slots<F: Vfsi + ?Sized>(
    fs: &F,
    results: Vec<crate::OpResult<F::File>>,
    expected: usize,
) -> Vec<crate::OpResult<F::File>> {
    if results.len() != expected {
        // Missing or excess replies make the mapping ambiguous. No handles can be transferred.
        let mut files: Vec<_> = results.into_iter().flatten().collect();
        if !files.is_empty() {
            let _ = fs.vclose_each(&mut files);
        }
        return (0..expected)
            .map(|_| {
                Err(crate::OpError::unknown(
                    crate::internal::errors::invalid_reply("invalid open outcome count"),
                    None,
                ))
            })
            .collect();
    }
    results
}

fn collect_open_files<F: Vfsi + ?Sized>(
    fs: &F,
    results: crate::EachResult<F::File>,
    expected: usize,
) -> VResult<Vec<F::File>> {
    let outcomes = results.map_err(crate::IndexedError::unattributed)?;
    let bad_count = outcomes.len() != expected;
    if !bad_count && outcomes.iter().all(|result| result.is_ok()) {
        return Ok(outcomes
            .into_iter()
            .map(|result| result.expect("checked successful open"))
            .collect());
    }
    let mut files = Vec::new();
    let mut first = None;
    for (index, outcome) in outcomes.into_iter().enumerate() {
        match outcome {
            Ok(file) => files.push(file),
            Err(error) if first.is_none() => {
                first = Some(crate::IndexedError::at(index, error.into_cause()))
            }
            Err(_) => {}
        }
    }
    let primary = if bad_count {
        crate::IndexedError::unattributed(crate::internal::errors::invalid_reply(
            "invalid vector outcome count",
        ))
    } else {
        first.expect("failed open outcome")
    };
    if !files.is_empty() {
        let _ = fs.vclose_each(&mut files);
    }
    Err(primary)
}

use listings::{ShallowListings, collect_shallow, complete_listing, shallow_pages};
use metadata::{attrs_query, update_targets};
use writes::collect_write_results;
pub(super) use writes::write_open_files;

// Keep one temporary descriptor inline without splitting larger requests.
pub(super) enum Scratch<T> {
    One([T; 1]),
    Many(Vec<T>),
}

impl<T> Scratch<T> {
    pub(super) fn new(len: usize, mut make: impl FnMut(usize) -> T) -> Self {
        match len {
            1 => Self::One([make(0)]),
            _ => Self::Many((0..len).map(make).collect()),
        }
    }

    pub(super) fn as_slice(&self) -> &[T] {
        match self {
            Self::One(one) => one,
            Self::Many(many) => many,
        }
    }
}

impl<T> AsMut<[T]> for Scratch<T> {
    fn as_mut(&mut self) -> &mut [T] {
        match self {
            Self::One(one) => one,
            Self::Many(many) => many,
        }
    }
}

/// Submit batches or traverse a tree from one root on any [`Vfsi`] client.
///
/// Start with [`Self::vread`] for whole files, [`Self::vread_each`] to keep
/// successful siblings, or [`Self::vread_ops`] to mix paths and ranges.
/// Use [`Self::tree`] to collect descendants or [`Self::walk`] to visit them.
/// To write a tree, use [`Self::build_tree`] for a manifest or [`Self::tree_builder`]
/// to assemble a plan. Use [`crate::TreeBuilder::add_stream`] for short-lived streams.
/// Import [`ScalarExt`] explicitly for individual calls such as [`ScalarExt::read`].
///
/// | Form | Meaning |
/// | --- | --- |
/// | `v…` | Submit several inputs together. A batch may span multiple RPCs. |
/// | `_ops` | Supply operation descriptors instead of simple operands. |
/// | `_with` | Choose shared options. |
/// | `_each` | Keep one outcome per input in input order. |
/// | `_each_with` | Keep per-input outcomes and choose shared options. |
///
/// [`VResult`] selects one error. Other operations may already have succeeded.
/// [`crate::EachResult`] retains per-input failures unless the request itself fails.
///
/// # Methods by task
///
/// - [Create a tree](#create-a-tree) · [Read](#read-file-contents) · [Write](#write-and-replace-files) · [File attributes](#file-attributes)
/// - [Traverse](#list-and-traverse-directories) · [Open and close](#open-and-close-files) · [Stream](#stream-file-contents)
/// - [Create directories](#create-directories) · [Copy and rename](#copy-and-rename) · [Remove](#remove-files-and-directories)
/// - [Modify metadata](#modify-metadata) · [Links](#work-with-links) · [I/O and sync](#use-handles-and-synchronize-data)
/// - [Filesystem information](#filesystem-information)
///
/// ## Create a tree
///
/// Pass an iterator of [`TreeEntry`](crate::TreeEntry) values or add one entry
/// at a time. Missing parents below the root are inferred. The default
/// [`MergeStrict`](crate::TreeBuildMode::MergeStrict) policy publishes completed
/// writes and copies without overwriting existing files, using hard links on
/// direct NFS. Use [`Fresh`](crate::TreeBuildMode::Fresh)
/// for a new root under an existing parent on direct NFS. To merge into an
/// existing directory, [`MergeReplace`](crate::TreeBuildMode::MergeReplace)
/// atomically replaces regular files, [`MergeSkip`](crate::TreeBuildMode::MergeSkip)
/// skips them and [`MergeOverwrite`](crate::TreeBuildMode::MergeOverwrite)
/// updates them in place. These policies also apply to copies.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`build_tree`](Self::build_tree) | Create files and directories below a trusted root, including missing parents. |
/// | [`build_tree_each`](Self::build_tree_each) | Like [build_tree](Self::build_tree), with one result per original entry. |
/// | [`build_tree_with`](Self::build_tree_with) | Create a tree with explicit destination policy and limits. |
/// | [`build_tree_each_with`](Self::build_tree_each_with) | Apply tree options and retain results in input order. |
/// | [`tree_builder`](Self::tree_builder) | Plan a tree with optional immediate streams and a single [build](crate::TreeBuilder::build) call. |
///
/// ## Read file contents
///
/// Choose bytes, UTF-8 text, or a mix of files and ranges.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`vread`](Self::vread) | Read multiple complete files as bytes in input order. |
/// | [`vread_each`](Self::vread_each) | Read whole files and keep each successful file alongside any errors. |
/// | [`vread_each_with`](Self::vread_each_with) | Read whole files with one outcome per path under a shared byte limit. |
/// | [`vprefetch`](Self::vprefetch) | Fetch metadata for every path and contents for regular files that fit. |
/// | [`vprefetch_entries`](Self::vprefetch_entries) | Prefetch from directory entries without querying metadata again. |
/// | [`vread_with`](Self::vread_with) | Read multiple complete files under a shared byte budget. |
/// | [`vread_to_strings`](Self::vread_to_strings) | Read multiple complete files as UTF-8 text in input order. |
/// | [`vread_to_strings_with`](Self::vread_to_strings_with) | Read multiple UTF-8 files under a shared byte budget. |
/// | [`vread_ops`](Self::vread_ops) | Mix whole files, byte ranges, and reads into caller-provided buffers. |
///
/// ## Write and replace files
///
/// Use `write` for direct updates and `replace` for atomic publication.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`vwrite`](Self::vwrite) | Write several files directly from `(path, contents)` pairs. |
/// | [`vwrite_each`](Self::vwrite_each) | Write whole files and report each open, write, or close failure by input. |
/// | [`vwrite_ops`](Self::vwrite_ops) | Write byte ranges to open files and return results in request order. |
/// | [`vreplace`](Self::vreplace) | Publish multiple files with a separate atomic rename for each. |
/// | [`vreplace_with`](Self::vreplace_with) | Share permissions, sync, and overwrite settings across file replacements. |
///
/// ## File attributes
///
/// Use `attrs` for the target of a symlink and `attrs_nofollow` for the link itself.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`vattrs_nofollow`](Self::vattrs_nofollow) | Read standard metadata for multiple paths without following final symlinks. |
/// | [`vattrs`](Self::vattrs) | Read standard metadata for multiple paths, opened files, or object handles. |
/// | [`vattrs_with`](Self::vattrs_with) | Select metadata fields and symlink handling for multiple targets. |
///
/// ## List and traverse directories
///
/// `list` helpers always return immediate children. `tree` helpers and `walk_ordered`
/// always recurse within configured limits. Other walks honor the recursion flag.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`vlist`](Self::vlist) | Collect one shallow listing per directory in input order. |
/// | [`vlist_with`](Self::vlist_with) | List several directories with selected metadata and shared limits. |
/// | [`vlist_each`](Self::vlist_each) | Keep a shallow listing or error for each directory. |
/// | [`list_from_cursor`](Self::list_from_cursor) | List immediate children from a fresh lookup or an existing cursor. |
/// | [`tree`](Self::tree) | Collect one tree recursively, returning a listing for each directory. |
/// | [`tree_with`](Self::tree_with) | Collect one tree with selected metadata and custom traversal limits. |
/// | [`vtree`](Self::vtree) | Collect several trees recursively, grouping listings by root. |
/// | [`vtree_with`](Self::vtree_with) | Collect several trees with selected metadata and shared traversal limits. |
/// | [`walk`](Self::walk) | Visit entries or traversal events under one root, optionally recursively. |
/// | [`walk_by`](Self::walk_by) | Walk depth first with a custom sibling order. |
/// | [`walk_results`](Self::walk_results) | Handle entries and recoverable errors in a single callback. |
/// | [`walk_with_errors`](Self::walk_with_errors) | Decide which directory listing errors to skip during a walk. |
/// | [`walk_entries`](Self::walk_entries) | Visit one entry at a time across multiple roots. |
/// | [`walk_pages`](Self::walk_pages) | Visit one page of entries at a time across multiple roots. |
/// | [`walk_ordered`](Self::walk_ordered) | Walk one tree depth-first with custom sorting and descent rules. |
/// | [`walk_ordered_recoverable`](Self::walk_ordered_recoverable) | Recover undelivered subtree roots after an ordered walk fails. |
///
/// ## Open and close files
///
/// Use `open` to read an existing file and `create` to write a new file exclusively.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`vobject_handles`](Self::vobject_handles) | Capture opaque references to files or directories without keeping an I/O stream open. |
/// | [`vopen_handles_each`](Self::vopen_handles_each) | Reopen regular files for reading, retaining independent outcomes. |
/// | [`vopen_handles`](Self::vopen_handles) | Reopen regular files for reading without resolving their original names. |
/// | [`vopen_handles_with`](Self::vopen_handles_with) | Acquire new open instances with the requested read, write or append access. |
/// | [`vopen`](Self::vopen) | Open existing files for reading and return handles in input order. |
/// | [`vopen_each`](Self::vopen_each) | Open files for reading and keep each successful handle even on partial failure. |
/// | [`vopen_each_with`](Self::vopen_each_with) | Open files with common options and return one outcome per input. |
/// | [`vopen_with`](Self::vopen_with) | Open several files with the same flags and creation permissions. |
/// | [`vopen_ops`](Self::vopen_ops) | Open files with individual flags and permissions for each request. |
/// | [`vcreate`](Self::vcreate) | Create new files for writing and fail on existing names. |
/// | [`vclose`](Self::vclose) | Close multiple files, borrowing or consuming their handles. |
///
/// ## Stream file contents
///
/// Process large files in bounded chunks without buffering entire files.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`vstream`](Self::vstream) | Stream multiple files with the client’s default chunk size. |
/// | [`vstream_with`](Self::vstream_with) | Stream multiple files with the same maximum chunk size. |
///
/// ## Create directories
///
/// Use `create_dir_all` for missing parents and `vmkdir` for independent paths.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`vmkdir`](Self::vmkdir) | Create multiple independent directories with default permissions. |
/// | [`vmkdir_each`](Self::vmkdir_each) | Create directories with default permissions and retain each outcome. |
/// | [`vmkdir_ops`](Self::vmkdir_ops) | Create independent directories with a separate mode for each. |
/// | [`create_dir_all`](Self::create_dir_all) | Create a directory and any missing parents. |
///
/// ## Copy and rename
///
/// Copy file contents or move existing entries to new names.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`vcopy`](Self::vcopy) | Copy multiple file pairs, following source symlinks. |
/// | [`vcopy_with`](Self::vcopy_with) | Copy file pairs with a shared source symlink policy. |
/// | [`vstage_copy`](Self::vstage_copy) | Copy regular files to exclusive temporary siblings for later publication. |
/// | [`vrename`](Self::vrename) | Move multiple entries using the default replacement rules. |
/// | [`vrename_with`](Self::vrename_with) | Set replacement, exchange or destination checks for multiple renames. |
///
/// ## Remove files and directories
///
/// Choose between removing an entry, a whole tree, or just its contents.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`vremove`](Self::vremove) | Remove multiple entries without descending into directories. |
/// | [`vremove_with`](Self::vremove_with) | Select a shared removal mode and error policy for multiple paths. |
/// | [`remove_tree`](Self::remove_tree) | Recursively delete a directory and its descendants. |
/// | [`remove_tree_with`](Self::remove_tree_with) | Delete a directory tree with custom batching, retries, or error handling. |
/// | [`vremove_tree`](Self::vremove_tree) | Delete multiple directory trees, including their roots. |
/// | [`ensure_empty_tree`](Self::ensure_empty_tree) | Create a missing directory or recursively empty an existing one. |
/// | [`empty_tree`](Self::empty_tree) | Delete all descendants while keeping the root directory. |
/// | [`empty_tree_with`](Self::empty_tree_with) | Empty a directory with custom batching, retries, or error handling. |
/// | [`vempty_tree`](Self::vempty_tree) | Empty multiple directory trees, keeping their roots. |
///
/// ## Modify metadata
///
/// Use [`vset_attrs`](Self::vset_attrs) to apply the same changes to paths, open files, or both.
/// Use [`vset_attrs_ops`](Self::vset_attrs_ops) for different changes per target.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`vtouch`](Self::vtouch) | Set multiple files’ modification times to the same client timestamp. |
/// | [`vtruncate`](Self::vtruncate) | Shrink or extend multiple files to the same length. |
/// | [`vchmod`](Self::vchmod) | Apply the same permissions to multiple paths, opened files, or object handles. |
/// | [`vchown`](Self::vchown) | Set the same owner, group, or both on multiple paths, opened files, or object handles. |
/// | [`vset_attrs`](Self::vset_attrs) | Apply the same metadata changes to several paths, opened files, or object handles. |
/// | [`vset_attrs_ops`](Self::vset_attrs_ops) | Apply individual metadata changes to multiple paths or handles. |
///
/// ## Work with links
///
/// Create hard or symbolic links, or read the target stored in a symlink.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`vsymlink`](Self::vsymlink) | Create symbolic links from `(target, link)` pairs. |
/// | [`vread_link`](Self::vread_link) | Read symbolic link targets in input order. |
/// | [`vhard_link`](Self::vhard_link) | Create hard links from `(source, link)` pairs. |
///
/// ## Use handles and synchronize data
///
/// Borrow a standard I/O adapter or request durability for open files.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`std_io`](Self::std_io) | Borrow an open file for standard Rust I/O with an independent cursor. |
/// | [`vfsync`](Self::vfsync) | Synchronize multiple open files with the same sync mode. |
///
/// ## Filesystem information
///
/// Use these methods for capacity, free space, and limits of the containing filesystem.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`vfilesystem_stats`](Self::vfilesystem_stats) | Query the filesystem for each path, opened file, or object handle in input order. |
///
/// # Batches and operation descriptors
///
/// Use `_ops` for individual operation descriptors and `_ops_each` to keep each outcome.
///
/// | Task | Method | Descriptor |
/// | --- | --- | --- |
/// | Read ranges or whole files | [`Self::vread_ops`] | [`ReadOp`](crate::api::ReadOp) |
/// | Write at offsets | [`Self::vwrite_ops`] | [`WriteOp`](crate::api::WriteOp) |
/// | Open files with different flags | [`Self::vopen_ops`] | [`OpenOp`] |
/// | Create directories with different permissions | [`Self::vmkdir_ops`] | [`CreateDirOp`] |
/// | Update metadata | [`Self::vset_attrs_ops`] | [`SetAttrsOp`] |
///
/// A path slice has one element type. In a batch of pairs, the source and
/// destination types can differ. For an empty batch, specify the element
/// type explicitly, as in `let paths: &[&str] = &[];`.
///
/// ```no_run
/// use vfsi_core::{VResult, Vfsi, VfsiExt};
/// use std::path::Path;
///
/// fn rename(fs: &impl Vfsi) -> VResult<()> {
///     fs.vrename(&[("draft", Path::new("final"))])
/// }
/// ```
///
/// # Removal modes
///
/// Pass a [`RemoveMode`](crate::api::RemoveMode) to [`ScalarExt::remove_with`]
/// or [`Self::vremove_with`]. Use [`RemoveOptions`](crate::RemoveOptions)
/// to also control retries, batch size, or continuation within a root.
///
/// | One path | Several paths | Mode |
/// | --- | --- | --- |
/// | [`remove`](ScalarExt::remove) | [`vremove`](Self::vremove) | `Entry` accepts files, symlinks and empty directories |
/// | [`remove_file`](ScalarExt::remove_file) | [`vremove_with`](Self::vremove_with) | `File` rejects directories |
/// | [`remove_dir`](ScalarExt::remove_dir) | [`vremove_with`](Self::vremove_with) | `Directory` requires an empty directory |
/// | [`remove_with`](ScalarExt::remove_with) | [`vremove_with`](Self::vremove_with) | `EntryOrTree` accepts files, symlinks and directory trees |
/// | [`remove_tree`](Self::remove_tree) | [`vremove_tree`](Self::vremove_tree) | `Tree` removes each directory and its descendants |
/// | [`empty_tree`](Self::empty_tree) | [`vempty_tree`](Self::vempty_tree) | `Contents` keeps each directory root |
///
/// POSIX enforces `File` and `Directory` at deletion. NFS checks the type before
/// removing the name, so a concurrent rename can change what gets removed.
/// Use [`Vfsi::vremove_each`] for per-path outcomes or [`Vfsi::vempty_open_dirs_each`] for open directories.
pub trait VfsiExt: Vfsi {
    /// Create files and directories below a trusted root, including missing parents.
    /// Existing files are never replaced. Returns the first error in input order.
    /// Independent entries can succeed even on error. See [TreeOptions](crate::TreeOptions)
    /// for path safety and limits.
    /// The manifest is consumed and planned before dispatch. Reader payloads are streamed
    /// one at a time. Use [crate::TreeBuilder::add_stream] for
    /// incremental inputs that cannot all be kept open at once.
    ///
    /// ```
    /// use vfsi_core::{TreeEntry, VfsiExt, VResult};
    /// fn install(fs: &impl VfsiExt) -> VResult<()> {
    ///     fs.build_tree("out", [
    ///         TreeEntry::dir("empty"),
    ///         TreeEntry::file("docs/a", b"hello"),
    ///         TreeEntry::reader("notes", std::io::empty()),
    ///         TreeEntry::copy("logo", "templates/logo"),
    ///     ])
    /// }
    /// ```
    fn build_tree<'a>(
        &self,
        root: impl AsRef<Path>,
        entries: impl IntoIterator<Item = crate::TreeEntry<'a>>,
    ) -> VResult<()> {
        self.build_tree_with(root, entries, crate::TreeOptions::new())
    }

    /// Like [build_tree](Self::build_tree), with one result per original entry.
    /// Invalid entries, later duplicates and children of failed directories are
    /// not attempted. An explicit file takes precedence over descendants.
    /// A batch limit or root setup failure is returned as an outer error.
    ///
    /// ```
    /// use vfsi_core::{TreeEntry, VfsiExt, IoResult};
    /// fn report(fs: &impl VfsiExt) -> IoResult<()> {
    ///     let entries = [TreeEntry::dir("logs"), TreeEntry::file("config", b"")];
    ///     for (i, result) in fs.build_tree_each("app", entries)?.into_iter().enumerate() {
    ///         if let Err(error) = result {
    ///             eprintln!("entry {i}: {}", error.cause());
    ///         }
    ///     }
    ///     Ok(())
    /// }
    /// ```
    fn build_tree_each<'a>(
        &self,
        root: impl AsRef<Path>,
        entries: impl IntoIterator<Item = crate::TreeEntry<'a>>,
    ) -> crate::EachResult<()> {
        self.build_tree_each_with(root, entries, crate::TreeOptions::new())
    }

    /// Create a tree with explicit destination policy and limits.
    ///
    /// Review [`crate::TreeBuildMode`] before choosing a policy. In particular,
    /// `Replace` clears the root before writing on backends without exchange.
    /// See [`Self::build_tree_each_with`] for per-entry errors and cancellation.
    ///
    /// ```
    /// use vfsi_core::{TreeBuildMode, TreeEntry, TreeOptions, VfsiExt, VResult};
    /// fn install(fs: &impl VfsiExt) -> VResult<()> {
    ///     let options = TreeOptions::new().with_mode(TreeBuildMode::Atomic);
    ///     fs.build_tree_with("out", [TreeEntry::dir("logs")], options)
    /// }
    /// ```
    fn build_tree_with<'a>(
        &self,
        root: impl AsRef<Path>,
        entries: impl IntoIterator<Item = crate::TreeEntry<'a>>,
        options: crate::TreeOptions,
    ) -> VResult<()> {
        let results = tree::create(self, root.as_ref(), entries, options, false)
            .map_err(crate::IndexedError::unattributed)?;
        let count = results.len();
        crate::internal::collect_unit(Ok(results), count)
    }

    /// Apply tree options and retain results in input order.
    /// Replace rejects invalid paths, duplicate names and file/descendant conflicts
    /// as outer errors before deleting anything.
    /// Root errors and known-size limit violations are outer errors. Reader failures,
    /// including exceeding the remaining budget, belong to the reader slot. An empty manifest
    /// creates the root in Fresh or Atomic mode or clears it in Replace mode.
    /// An empty merge leaves the root alone unless root attributes are supplied.
    /// In that case the merge creates the root if needed and applies the attributes.
    /// With whole-tree staging a failed entry cancels publication for its siblings. Those slots
    /// report cancellation. Directory publication failures are outer errors.
    /// If unstaged root metadata also fails after an entry error, its diagnostic
    /// is attached to the first failed entry, preserving all entry outcomes.
    /// See [TreeBuildMode](crate::TreeBuildMode) for the destination policies.
    fn build_tree_each_with<'a>(
        &self,
        root: impl AsRef<Path>,
        entries: impl IntoIterator<Item = crate::TreeEntry<'a>>,
        options: crate::TreeOptions,
    ) -> crate::EachResult<()> {
        tree::create(self, root.as_ref(), entries, options, true)
    }

    /// Plan a tree with optional immediate streams and a single [build](crate::TreeBuilder::build) call.
    ///
    /// Use [Self::build_tree] for an existing manifest or [crate::TreeBuilder::add_stream]
    /// when a source must be consumed before the next entry becomes available.
    ///
    /// ```
    /// use vfsi_core::{VfsiExt, VResult, TreeBuildMode};
    /// fn report(fs: &impl VfsiExt) -> VResult<()> {
    ///     fs.tree_builder("report")
    ///         .with_mode(TreeBuildMode::Fresh)
    ///         .add_directory("images")
    ///         .add_file("docs/title", b"Summary")
    ///         .add_reader("rows.csv", &b"id,value\n"[..])
    ///         .build()
    /// }
    /// ```
    fn tree_builder(&self, root: impl AsRef<Path>) -> crate::TreeBuilder<'_, Self> {
        tree::TreeBuilder::borrowed(self, root.as_ref())
    }

    // Read file contents ----------------------------------------------------------
    // Choose bytes, UTF-8 text, or a mix of files and ranges.

    /// Read multiple complete files as bytes in input order.
    ///
    /// The files share one read budget, 16 MiB by default. Use
    /// [`Self::vread_with`] to change it for one call or
    /// [`Vfsi::vstream_each`] to process large files in chunks.
    ///
    /// If a file cannot be read in full, the call returns the first error in
    /// input order. Use [`Self::vread_each`] to keep successful results alongside
    /// errors.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::VResult<()> {
    /// let contents = fs.vread(&["/file-1", "/file-2"])?;
    /// for bytes in contents {
    ///     println!("{} bytes", bytes.len());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn vread(&self, paths: &[impl AsRef<Path>]) -> VResult<Vec<Vec<u8>>> {
        self.vread_with(paths, crate::api::ReadOptions::default())
    }

    /// Read whole files and keep each successful file alongside any errors.
    fn vread_each(&self, paths: &[impl AsRef<Path>]) -> crate::EachResult<Vec<u8>> {
        self.vread_each_with(paths, crate::api::ReadOptions::default())
    }

    /// Read whole files with one outcome per path under a shared byte limit.
    ///
    /// Use [`Vfsi::vread_ops_each`] for ranges or caller-provided buffers.
    ///
    /// ```
    /// use vfsi_core::api::*;
    /// fn vread_example<F: Vfsi>(fs: &F, paths: &[&str]) -> EachResult<Vec<u8>> {
    ///     fs.vread_each_with(paths, ReadOptions::default())
    /// }
    /// ```
    fn vread_each_with(
        &self,
        paths: &[impl AsRef<Path>],
        options: crate::api::ReadOptions,
    ) -> crate::EachResult<Vec<u8>> {
        reads::read_each(self, paths, options)
    }

    /// Fetch metadata for every path and contents for regular files that fit.
    ///
    /// Admission uses final-component no-follow metadata in input order.
    /// A skipped file leaves its budget for later files. The subsequent whole-file
    /// read uses ordinary path semantics and may observe a newer file. Only use
    /// this optimization when concurrent path replacement is acceptable.
    fn vprefetch(
        &self,
        paths: &[impl AsRef<Path>],
        options: super::PrefetchOptions,
    ) -> crate::EachResult<super::PrefetchedFile> {
        let attrs = self.vattrs_each(paths, super::AttrsOptions::nofollow(options.fields()))?;
        let slots = crate::internal::vec_result_slots(Ok(attrs), paths.len());
        super::prefetch::read(self, paths.iter().map(AsRef::as_ref).zip(slots), options)
    }

    /// Prefetch from directory entries without querying metadata again.
    ///
    /// The supplied entries determine admission. Request mode, size and any
    /// additional fields when listing. Entries without a size are skipped.
    /// The same path replacement considerations as [`Self::vprefetch`] apply.
    fn vprefetch_entries(
        &self,
        entries: &[super::DirEntry],
        options: super::PrefetchOptions,
    ) -> crate::EachResult<super::PrefetchedFile> {
        super::prefetch::read(
            self,
            entries.iter().map(|e| (e.path(), Ok(e.attrs().clone()))),
            options,
        )
    }

    /// Read multiple complete files under a shared byte budget.
    ///
    /// The limit applies to all files combined. The same error handling as
    /// [`Self::vread`] applies if any file exceeds the remaining budget.
    ///
    /// ```no_run
    /// use std::num::NonZeroUsize;
    /// use vfsi_core::api::{Vfsi, VfsiExt, ReadOptions};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::VResult<()> {
    /// let limit = NonZeroUsize::new(1024 * 1024).unwrap();
    /// let options = ReadOptions::new().with_max_total_bytes(limit);
    /// let files = fs.vread_with(&["/config", "/defaults"], options)?;
    /// # let _ = files;
    /// # Ok(())
    /// # }
    /// ```
    fn vread_with(
        &self,
        paths: &[impl AsRef<Path>],
        options: crate::api::ReadOptions,
    ) -> VResult<Vec<Vec<u8>>> {
        reads::read_files(self, paths, options, |_, bytes| Ok(bytes))
    }

    /// Read multiple complete files as UTF-8 text in input order.
    ///
    /// The files share the same byte budget as [`Self::vread`]. The first
    /// read or decoding error in input order fails the batch. Invalid UTF-8
    /// returns [`InvalidData`](std::io::ErrorKind::InvalidData) with the file's
    /// index and path.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::VResult<()> {
    /// let configs = fs.vread_to_strings(&["/defaults.toml", "/local.toml"])?;
    /// for config in configs {
    ///     println!("{config}");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn vread_to_strings(&self, paths: &[impl AsRef<Path>]) -> VResult<Vec<String>> {
        self.vread_to_strings_with(paths, crate::api::ReadOptions::default())
    }

    /// Read multiple UTF-8 files under a shared byte budget.
    ///
    /// The limit counts bytes across all files, including every byte of a
    /// multibyte character. Error handling matches [`Self::vread_to_strings`].
    ///
    /// ```no_run
    /// use std::num::NonZeroUsize;
    /// use vfsi_core::api::{ReadOptions, Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::VResult<()> {
    /// let limit = NonZeroUsize::new(4096).unwrap();
    /// let options = ReadOptions::new().with_max_total_bytes(limit);
    /// let configs = fs.vread_to_strings_with(&["/defaults", "/local"], options)?;
    /// # let _ = configs;
    /// # Ok(())
    /// # }
    /// ```
    fn vread_to_strings_with(
        &self,
        paths: &[impl AsRef<Path>],
        options: crate::api::ReadOptions,
    ) -> VResult<Vec<String>> {
        reads::read_files(self, paths, options, |index, bytes| {
            reads::decode_utf8(bytes, "vread_to_strings", &paths[index])
        })
    }

    /// Mix whole files, byte ranges, and reads into caller-provided buffers.
    ///
    /// Pass operations by value so each read can take exclusive access to
    /// its destination buffer. Arrays, vectors, and iterators are accepted.
    ///
    /// Results follow request order. Range reads can return fewer bytes than
    /// requested. If any read fails, the batch returns the first error in
    /// input order. Other requests can still have run. Use [`Vfsi::vread_ops_each`] to
    /// inspect their results.
    fn vread_ops<'a>(
        &self,
        ops: impl IntoIterator<Item = crate::api::ReadOp<'a, Self::File>>,
        options: crate::api::ReadOptions,
    ) -> VResult<Vec<crate::api::ReadOutput>> {
        reads::read_batch(self, ops, options, |_, read| Ok(read))
    }

    // Write and replace files -----------------------------------------------------
    // Use `write` for direct updates and `replace` for atomic publication.

    /// Write several files directly from `(path, contents)` pairs.
    ///
    /// Supply one `(path, contents)` pair per file.
    ///
    /// The client opens the files together, writes all the bytes, then closes
    /// the handles. Parent directories must exist. Existing files are truncated
    /// as soon as they open. Use [`Self::vreplace`] to publish each
    /// file only after all contents have been written.
    ///
    /// Each path must name a distinct file. Duplicate paths are rejected before
    /// opening any files. Different names can still refer to the same file
    /// through hard links or symlinks. For successive updates to the same file,
    /// call [`ScalarExt::write`] in the desired order.
    ///
    /// The batch is not atomic. An error can leave some files created, truncated,
    /// or partly written, even when another file caused the failure. Check the
    /// destinations before retrying. For durability, open the files explicitly
    /// and sync them before closing.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::VResult<()> {
    /// fs.vwrite(&[
    ///     ("/file-1", b"hello".as_slice()),
    ///     ("/file-2", b"world".as_slice()),
    /// ])?;
    /// # Ok(())
    /// # }
    /// ```
    fn vwrite(&self, entries: &[(impl AsRef<Path>, impl AsRef<[u8]>)]) -> VResult<()> {
        writes::write_files(self, entries)
    }

    /// Write whole files and report each open, write, or close failure by input.
    ///
    /// Duplicate paths reject the batch before opening files. Successful opens
    /// are written even when another open fails. A failed write can leave an
    /// empty or partially written file. The write error takes precedence if
    /// cleanup also fails. Use [`Vfsi::vwrite_ops_each`] for positional writes.
    fn vwrite_each(
        &self,
        entries: &[(impl AsRef<Path>, impl AsRef<[u8]>)],
    ) -> crate::EachResult<()> {
        writes::write_each(
            self,
            entries,
            crate::OpenFlags::CREATE | crate::OpenFlags::TRUNCATE,
        )
    }

    /// Write byte ranges to open files and return results in request order.
    ///
    /// Pass an array, a vector, or a borrowed slice of [`WriteOp`](crate::api::WriteOp)
    /// values. Each operation borrows its file and payload.
    ///
    /// A successful write can be short unless `with_write_all(true)` is set.
    /// If a write fails, this reports the first error in input order and
    /// discards the other results. Later writes may already have taken effect.
    /// Use [`Vfsi::vwrite_ops_each`] to inspect progress before retrying.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt, WriteOp, WriteOptions};
    /// # fn example<F: Vfsi>(fs: &F, file: &F::File) -> vfsi_core::VResult<()> {
    /// let ops = [WriteOp::at(file, 0, b"hello"), WriteOp::at(file, 5, b" world")];
    /// let options = WriteOptions::new().with_write_all(true);
    /// fs.vwrite_ops(ops, options)?;
    /// # Ok(())
    /// # }
    /// ```
    fn vwrite_ops<'a>(
        &self,
        ops: impl AsRef<[crate::api::WriteOp<'a, Self::File>]>,
        options: crate::api::WriteOptions,
    ) -> VResult<Vec<crate::api::WriteOutput>> {
        let ops = ops.as_ref();
        collect_write_results(self.vwrite_ops_each(ops, options), ops, options, false)
    }

    /// Publish multiple files with a separate atomic rename for each.
    ///
    /// Pass one `(path, contents)` pair per file.
    ///
    /// Each pair follows [`ScalarExt::replace`]. Use distinct destinations in
    /// existing directories. All writes and closes finish before renames
    /// begin. Each rename is atomic, but a failure can leave some destinations
    /// updated. A lost reply can leave the result uncertain.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::VResult<()> {
    /// fs.vreplace(&[("/a", b"one"), ("/b", b"two")])?;
    /// # Ok(())
    /// # }
    /// ```
    fn vreplace(&self, entries: &[(impl AsRef<Path>, impl AsRef<[u8]>)]) -> VResult<()> {
        self.vreplace_with(entries, super::ReplaceOptions::new())
    }

    /// Share permissions, sync, and overwrite settings across file replacements.
    ///
    /// See [`Self::vreplace`] for batch behavior on failure.
    ///
    /// Concurrent writers use exclusively created temporary files. With
    /// overwrite enabled the last successful rename wins. Use stable parent
    /// directories where other actors cannot move or replace temporary entries.
    /// Cleanup is best effort. A crash or ambiguous failure can leave temporary files.
    fn vreplace_with(
        &self,
        entries: &[(impl AsRef<Path>, impl AsRef<[u8]>)],
        options: super::ReplaceOptions,
    ) -> VResult<()> {
        super::replace::replace_files(self, entries, options)
    }

    // File attributes --------------------------------------------------------------
    // Use `attrs` for the target of a symlink and `attrs_nofollow` for the link itself.

    /// Read standard metadata for multiple paths without following final symlinks.
    ///
    /// For custom fields, pass [`AttrsOptions::nofollow`](crate::api::AttrsOptions::nofollow)
    /// to [`Self::vattrs_with`].
    fn vattrs_nofollow(&self, paths: &[impl AsRef<Path>]) -> VResult<Vec<Attrs>> {
        self.vattrs_with(
            paths,
            crate::api::AttrsOptions::nofollow(crate::api::Attributes::stat()),
        )
    }

    /// Read standard metadata for multiple paths, opened files, or object handles.
    ///
    /// Use [`Self::vattrs_with`] to select fields or symlink behavior.
    fn vattrs(&self, targets: &[impl AsTarget<Self::File>]) -> VResult<Vec<Attrs>> {
        self.vattrs_with(targets, crate::api::AttrsOptions::new())
    }

    /// Select metadata fields and symlink handling for multiple targets.
    ///
    /// Pass an `Attributes` mask to follow final symlinks or `AttrsOptions` for
    /// custom behavior. Use [`super::Target`] to mix paths and handles.
    /// This returns the first error in input
    /// order and discards the other outcomes. Use [`Vfsi::vattrs_each`] to keep each result.
    fn vattrs_with(
        &self,
        targets: &[impl AsTarget<Self::File>],
        options: impl Into<crate::api::AttrsOptions>,
    ) -> VResult<Vec<Attrs>> {
        let options = options.into();
        let required = options.required_fields();
        crate::internal::collect_checked(
            self.vattrs_each(targets, options),
            targets.len(),
            |_, attrs| {
                if !required.is_empty() {
                    attrs.require(required)?;
                }
                Ok(attrs)
            },
        )
    }

    // List and traverse directories -----------------------------------------------
    // Use `list` for children, `tree` for recursive listings, and `walk` for callbacks.

    /// Collect one shallow listing per directory in input order.
    ///
    /// The entry and path-byte limits apply across all input directories.
    ///
    /// Entry order is backend-defined. Entries include metadata, avoiding a
    /// separate stat per child. The default policy comes from this client's limits.
    /// Use [`vlist_with`](VfsiExt::vlist_with) to select
    /// attributes, or a visitor instead of collecting large listings.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, ScalarExt, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::VResult<()> {
    /// for listing in fs.vlist(&["/input", "/output"])? {
    ///     for entry in listing.entries {
    ///         let size = entry.attrs().len();
    ///         println!("{}: {size:?} bytes", entry.path().display());
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn vlist(&self, paths: &[impl AsRef<Path>]) -> VResult<Vec<DirectoryListing>> {
        self.vlist_with(paths, crate::api::ListDirOptions::new())
    }

    /// List several directories with selected metadata and shared limits.
    ///
    /// Each input produces one shallow listing, even with recursive options. All directories share the entry and
    /// path-byte limits. Use [`Self::vtree`] for recursive groups or
    /// [`Self::vlist_each`] for per-directory results on failure.
    fn vlist_with(
        &self,
        paths: &[impl AsRef<Path>],
        options: impl Into<crate::api::ListDirOptions>,
    ) -> VResult<Vec<DirectoryListing>> {
        let options = options.into();
        collect_shallow(self, paths, options)
    }

    /// Keep a shallow listing or error for each directory.
    ///
    /// A single batched visit shares the entry and path budgets across roots.
    /// Duplicate paths keep separate slots. A failed root loses its partial
    /// pages while successful siblings keep theirs. No request is retried.
    /// This always lists immediate children. Use
    /// [`Self::vtree`] for trees.
    /// Missing required fields fail the affected root before delivery.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Attributes, ListDirOptions, Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::IoResult<()> {
    /// let paths = ["/input", "/output"];
    /// let options = ListDirOptions::new().with_fields(Attributes::MODE);
    /// for (path, result) in paths.iter().zip(fs.vlist_each(&paths, options)?) {
    ///     match result {
    ///         Ok(listing) => println!("{path}: {} entries", listing.entries.len()),
    ///         Err(error) => eprintln!("{path} failed with {error}"),
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn vlist_each(
        &self,
        paths: &[impl AsRef<Path>],
        options: impl Into<crate::api::ListDirOptions>,
    ) -> crate::EachResult<DirectoryListing> {
        let options = options.into();
        let ShallowListings {
            pages,
            delivered,
            outcomes,
        } = shallow_pages(self, paths, options);
        let outcomes = match outcomes {
            Err(cause) if delivered => crate::internal::errors::fanout(cause, paths.len())
                .map(|cause| Err(crate::OpError::unknown(cause, None)))
                .collect(),
            result => crate::internal::vec_result_slots(Ok(result?), paths.len()),
        };
        Ok(outcomes
            .into_iter()
            .zip(pages)
            .map(|(outcome, page)| {
                if outcome
                    .as_ref()
                    .is_err_and(|error| error.progress().is_some())
                {
                    return Err(crate::OpError::unknown(
                        crate::internal::errors::invalid_reply("inconsistent directory outcome"),
                        None,
                    ));
                }
                complete_listing(outcome?, page)
                    .map_err(|error| crate::OpError::unknown(error, None))
            })
            .collect())
    }

    /// List immediate children from a fresh lookup or an existing cursor.
    ///
    /// Pass `None` to start, a continuation for the remaining entries, or a
    /// child cursor to descend. A continuation can keep or narrow the previous
    /// field mask. A child cursor starts a new listing with its own mask.
    /// Budgets apply across pages. A failure discards all entries and cursors.
    ///
    /// A backend may omit child cursors. In that case, passing `None` looks up
    /// the child by path again. Disable symlink traversal to avoid following a
    /// replacement symlink between listing the parent and opening the child.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Attributes, ListDirOptions, Vfsi, ScalarExt, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::IoResult<()> {
    /// let listing = fs.list_from_cursor("/data", None, Attributes::MODE)?;
    /// let options = ListDirOptions::new()
    ///     .with_fields(Attributes::SIZE)
    ///     .with_allow_symlink_components(false);
    /// for (entry, cursor) in listing.into_entries_with_cursors() {
    ///     if entry.attrs().is_dir() {
    ///         let child = fs.list_from_cursor(entry.path(), cursor, options)?;
    ///         println!("{} entries", child.entries.len());
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn list_from_cursor(
        &self,
        path: impl AsRef<Path>,
        cursor: Option<crate::api::DirectoryCursor>,
        options: impl Into<crate::api::ListDirOptions>,
    ) -> IoResult<crate::api::CursorListing> {
        let options = options.into();
        let (entries, children) = super::paging::collect_directory(
            self,
            path.as_ref(),
            cursor,
            options.with_recursive(false),
            usize::MAX,
        )?;
        let mut seeds = std::collections::HashMap::with_capacity(children.len());
        for child in children {
            if seeds.insert(child.path().to_owned(), child).is_some() {
                return Err(crate::internal::errors::invalid_reply(
                    "duplicate child directory cursor",
                ));
            }
        }
        Ok(crate::api::CursorListing {
            entries,
            children: seeds,
        })
    }

    // The pinned findutils port still destructures the old tuple.
    #[doc(hidden)]
    fn list_with_cursors(
        &self,
        path: impl AsRef<Path>,
        cursor: Option<crate::api::DirectoryCursor>,
        options: crate::api::ListDirOptions,
    ) -> IoResult<(
        Vec<crate::api::DirEntry>,
        std::collections::HashMap<std::path::PathBuf, crate::api::DirectoryCursor>,
    )> {
        let listing = self.list_from_cursor(path, cursor, options)?;
        Ok((listing.entries, listing.children))
    }

    /// Collect one tree recursively, returning a listing for each directory.
    ///
    /// Each listing contains the directory path and its immediate children.
    /// The result includes the starting directory, even when it is empty.
    /// The whole tree must fit the client's entry, path-byte and depth limits.
    /// Use [`Self::walk`] to process entries as you go.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::IoResult<()> {
    /// for dir in fs.tree("/project")? {
    ///     println!("{}: {} entries", dir.path.display(), dir.entries.len());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn tree(&self, path: impl AsRef<Path>) -> IoResult<Vec<DirectoryListing>> {
        self.tree_with(path, crate::api::ListDirOptions::new())
    }

    /// Collect one tree with selected metadata and custom traversal limits.
    ///
    /// Recursion is always enabled. Use the options to limit the depth or
    /// select the metadata to fetch for each entry.
    /// The traversal never follows symlinks found among the entries.
    fn tree_with(
        &self,
        path: impl AsRef<Path>,
        options: impl Into<crate::api::ListDirOptions>,
    ) -> IoResult<Vec<DirectoryListing>> {
        let options = options.into();
        if options == crate::api::ListDirOptions::new()
            && let Some(tree) = self.native_tree(path.as_ref())?
        {
            return Ok(tree);
        }
        let mut tree = Vec::new();
        scalar(listings::collect_trees(
            self,
            &[path],
            options,
            std::slice::from_mut(&mut tree),
        ))?;
        Ok(tree)
    }

    /// Collect several trees recursively, grouping listings by root.
    ///
    /// Groups follow input order. Each group has the same shape as [`Self::tree`].
    /// All roots share the client's entry and path-byte limits. Use
    /// [`Self::walk_pages`] to process large trees a page at a time.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::VResult<()> {
    /// let roots = ["/src", "/docs"];
    /// for (root, tree) in roots.iter().zip(fs.vtree(&roots)?) {
    ///     println!("{root}: {} directories", tree.len());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn vtree(&self, paths: &[impl AsRef<Path>]) -> VResult<Vec<Vec<DirectoryListing>>> {
        self.vtree_with(paths, crate::api::ListDirOptions::new())
    }

    /// Collect several trees with selected metadata and shared traversal limits.
    ///
    /// Recursion is always enabled. The entry and path-byte limits apply across
    /// all roots. The depth limit applies from each root. If any root fails,
    /// the call returns the first error in input order.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt, Attributes, ListDirOptions};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::VResult<()> {
    /// let options = ListDirOptions::new()
    ///     .with_fields(Attributes::MODE)
    ///     .with_max_entries(10_000)
    ///     .with_max_path_bytes(1024 * 1024);
    /// let trees = fs.vtree_with(&["/input", "/output"], options)?;
    /// for tree in trees {
    ///     for listing in tree {
    ///         let count = listing.entries.len();
    ///         println!("{}: {count} entries", listing.path.display());
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn vtree_with(
        &self,
        paths: &[impl AsRef<Path>],
        options: impl Into<crate::api::ListDirOptions>,
    ) -> VResult<Vec<Vec<DirectoryListing>>> {
        let options = options.into();
        let mut trees: Vec<Vec<DirectoryListing>> = (0..paths.len()).map(|_| Vec::new()).collect();
        listings::collect_trees(self, paths, options, &mut trees)?;
        Ok(trees)
    }

    /// Visit entries or traversal events under one root, optionally recursively.
    ///
    /// For independent roots and owned pages, prefer [`Vfsi::vwalk_pages_each`].
    ///
    /// The default visits immediate children. [`WalkOptions::tree`](crate::api::WalkOptions::tree)
    /// visits descendants in backend order using native paging and sibling batches.
    /// Return `SkipSubtree` on a directory to prune it before listing its children.
    /// Return `Stop` to end delivery immediately. Callback errors propagate without replay.
    ///
    /// # Order and depth
    ///
    /// Use `with_include_root(true)` for depth-first entries starting at depth zero.
    /// This also accepts a file as the root. Use `with_contents_first(true)` to
    /// report each directory after its children, or `with_enter_leave(true)` for
    /// paired directory events including the root. Pruning on `Enter` still emits
    /// `Leave`. Stopping does not synthesize pending leaves. Shallow lifecycle walks
    /// report children as entries. `SkipSiblings` requires depth-first traversal.
    ///
    /// `with_min_depth` hides shallower events. `with_max_entry_depth` stops
    /// before listing directories at the specified depth. The separate `with_max_depth`
    /// budget limits recursive descent and can fail the walk. Hidden entries still
    /// count against budgets. Depth-first traversal and filename sorting buffer
    /// bounded listings. Use [`Self::walk_by`] for custom sibling order.
    ///
    /// # Links and concurrent changes
    ///
    /// Recursive walks report links as entries by default. `with_follow_root_links`
    /// and `with_follow_links` opt into following root and descendant links separately.
    /// Following links can leave the tree. Ancestor loops fail with `ELOOP`.
    /// Reopening a followed directory requires filesystem and file IDs. A
    /// changed target detected around listing fails with `ESTALE`. Concurrent
    /// changes that are reversed between checks can go undetected.
    /// `with_same_file_system(true)` emits mount points but skips descent when
    /// the filesystem ID differs. These checks use observed metadata, not a snapshot.
    ///
    /// Native cursors retain parent identity when available. Without link following,
    /// recursive path reopens reject substituted symlinks. Ordinary shallow listing
    /// uses backend path resolution. Set `with_allow_symlink_components(false)` for
    /// strict directory opens. Strict lifecycle walks reject `..` and require
    /// parent search permission (also read permission on fallback backends).
    /// Callbacks run outside backend locks and may reenter the client.
    ///
    /// ```no_run
    /// use vfsi_core::api::{ListDirOptions, Vfsi, VfsiExt, WalkControl};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::IoResult<()> {
    /// fs.walk("/input", ListDirOptions::new(), |event| {
    ///     println!("{}", event.entry.path().display());
    ///     Ok(WalkControl::Continue)
    /// })?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Recursive lifecycle events allow pruning before listing children:
    ///
    /// ```no_run
    /// use std::ffi::OsStr;
    /// use vfsi_core::api::{Vfsi, VfsiExt, WalkControl, WalkEventKind, WalkOptions};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::IoResult<()> {
    ///
    /// let options = WalkOptions::tree()
    ///     .with_enter_leave(true)
    ///     .with_sort_by_name(true);
    /// fs.walk("/project", options, |event| {
    ///     if event.kind == WalkEventKind::Enter
    ///         && event.entry.file_name() == Some(OsStr::new(".git"))
    ///     {
    ///         return Ok(WalkControl::SkipSubtree);
    ///     }
    ///     println!("{:?}: {}", event.kind, event.entry.path().display());
    ///     Ok(WalkControl::Continue)
    /// })?;
    /// # Ok(())
    /// # }
    /// ```
    fn walk(
        &self,
        root: impl AsRef<Path>,
        options: impl Into<crate::api::WalkOptions>,
        visitor: impl FnMut(&crate::api::WalkEvent) -> IoResult<crate::api::WalkControl>,
    ) -> IoResult<crate::api::TraversalCompletion> {
        super::listdir::listdir(self, root.as_ref(), options.into(), visitor)
    }

    /// Walk depth first with a custom sibling order.
    ///
    /// The comparator receives each directory's entries before link resolution.
    /// It takes precedence over filename sorting. Use `left.file_name().cmp(&right.file_name())`
    /// for ascending names, or compare keys computed from entry attributes.
    fn walk_by(
        &self,
        root: impl AsRef<Path>,
        options: impl Into<crate::api::WalkOptions>,
        mut order: impl FnMut(&crate::api::DirEntry, &crate::api::DirEntry) -> std::cmp::Ordering,
        visitor: impl FnMut(&crate::api::WalkEvent) -> IoResult<crate::api::WalkControl>,
    ) -> IoResult<crate::api::TraversalCompletion> {
        super::listdir::buffered(
            self,
            root.as_ref(),
            options.into(),
            Some(&mut order),
            visitor,
            |_, _, error| Err(error),
        )
    }

    /// Handle entries and recoverable errors in a single callback.
    ///
    /// Like [`Self::walk_with_errors`], with one visitor for both outcomes.
    /// On an error, return `Stop` to end the walk, propagate the error to fail,
    /// or return `Continue` to skip the failed listing or lookup. Pruning
    /// decisions on errors are treated as `Continue`.
    fn walk_results(
        &self,
        root: impl AsRef<Path>,
        options: impl Into<crate::api::WalkOptions>,
        visitor: impl FnMut(
            Result<&crate::api::WalkEvent, crate::api::WalkIssue<'_>>,
        ) -> IoResult<crate::api::WalkControl>,
    ) -> IoResult<crate::api::TraversalCompletion> {
        super::listdir::visit_results(self, root.as_ref(), options.into(), None, visitor)
    }

    /// Decide which directory listing errors to skip during a walk.
    ///
    /// The error callback receives the path, root-relative depth, and error for
    /// a failed directory listing or descendant link lookup. Permission-denied,
    /// not-found, symlink-loop, and not-a-directory errors
    /// may be reported and skipped with Continue, or stop with Break. The caller
    /// records any desired failure exit status. In lifecycle mode, a skipped
    /// listing still produces a Leave after Enter. A failed link lookup produces
    /// neither event. Events are never replayed.
    ///
    /// With a peak budget and explicitly unlimited totals, a directory too large
    /// to stage is also reported before any child is visited. The caller may
    /// process its children independently and continue with the next sibling.
    /// Root metadata failures, transport/invalid replies, cumulative quota failures, and
    /// visitor errors remain terminal. The default walk method still fails on
    /// the first error. This workflow buffers bounded directories for recovery.
    fn walk_with_errors(
        &self,
        root: impl AsRef<Path>,
        options: impl Into<crate::api::WalkOptions>,
        visitor: impl FnMut(&crate::api::WalkEvent) -> IoResult<crate::api::WalkControl>,
        on_error: impl FnMut(&Path, usize, IoError) -> IoResult<std::ops::ControlFlow<()>>,
    ) -> IoResult<crate::api::TraversalCompletion> {
        super::listdir::listdir_with_errors(self, root.as_ref(), options.into(), visitor, on_error)
    }

    /// Visit one entry at a time across multiple roots.
    ///
    /// Return `ControlFlow::Break(())` to stop all roots. Empty directories produce
    /// no entries. Use [`Self::walk_pages`] to see empty directories or prune children.
    fn walk_entries(
        &self,
        paths: &[impl AsRef<Path>],
        options: impl Into<crate::api::ListDirOptions>,
        mut callback: impl FnMut(usize, &crate::api::DirEntry) -> IoResult<std::ops::ControlFlow<()>>,
    ) -> VResult<Vec<crate::api::TraversalCompletion>> {
        let options = options.into();
        self.walk_pages(paths, options, |index, page| {
            for entry in &page.entries {
                if callback(index, entry)?.is_break() {
                    return Ok(std::ops::ControlFlow::Break(()));
                }
            }
            Ok(std::ops::ControlFlow::Continue(()))
        })
    }

    /// Visit one page of entries at a time across multiple roots.
    ///
    /// Use `ListDirOptions::new()` for immediate children or
    /// `ListDirOptions::tree()` to descend into subdirectories.
    /// The callback receives the root's input index and an owned page.
    /// A directory can span several pages, and roots can interleave.
    /// Tune the request size with [`ListDirOptions::with_page_size`](crate::api::ListDirOptions::with_page_size).
    /// Return `ControlFlow` to continue or stop, or [`crate::api::ListDirControl`]
    /// to prune selected children. For individual entries, use [`Self::walk_entries`].
    ///
    /// If any root fails, this returns the first error in input order.
    /// Use [`Vfsi::vwalk_pages_each`] to keep each root's outcome.
    fn walk_pages<C: Into<crate::api::ListDirControl>>(
        &self,
        paths: &[impl AsRef<Path>],
        options: impl Into<crate::api::ListDirOptions>,
        callback: impl FnMut(usize, DirectoryListing) -> IoResult<C>,
    ) -> VResult<Vec<crate::api::TraversalCompletion>> {
        let options = options.into();
        traversal::walk_pages(self, paths, options, callback)
    }

    /// Walk one tree depth-first with custom sorting and descent rules.
    ///
    /// This always enables recursion. The visitor receives a complete listing
    /// of immediate children and the directory's depth, starting at zero for
    /// the root. Use [`Self::walk_pages`] to process large listings in pages.
    ///
    /// `order` compares siblings. `descend` chooses which subdirectories to
    /// read. Skipped directories still appear in their parent's listing.
    /// `visitor` runs outside backend locks and can stop the walk or skip
    /// all children of the current directory.
    ///
    /// The walk follows the root's path-resolution policy and never descends
    /// through symlink entries. Native child cursors preserve the identity of
    /// the observed parent. Path-only backends must reject symlink components
    /// when opening descendants or report `Unsupported`.
    ///
    /// The client buffers one complete listing plus the directories waiting
    /// to be visited. Entry and path limits count every fetched child, even
    /// those excluded by `descend`. Use [`Vfsi::vwalk_pages_each`] to batch independent
    /// directories when you already know which ones to visit. After delivery
    /// begins, switching backends and retrying can repeat callback effects.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Attributes, ListDirOptions, IoResult, Vfsi, VfsiExt, WalkControl};
    /// # fn example(fs: &impl Vfsi) -> IoResult<()> {
    /// let options = ListDirOptions::new().with_fields(Attributes::MODE);
    /// fs.walk_ordered(
    ///     "/input",
    ///     options,
    ///     |a, b| a.path().cmp(b.path()),
    ///     |entry| entry.file_name() != Some(std::ffi::OsStr::new(".git")),
    ///     |listing, depth| {
    ///         let count = listing.entries.len();
    ///         let path = listing.path.display();
    ///         println!("{path}: {count} entries at depth {depth}");
    ///         Ok(WalkControl::Continue)
    ///     },
    /// )?;
    /// # Ok(())
    /// # }
    /// ```
    fn walk_ordered(
        &self,
        root: impl AsRef<Path>,
        options: impl Into<crate::api::ListDirOptions>,
        order: impl FnMut(&crate::api::DirEntry, &crate::api::DirEntry) -> std::cmp::Ordering,
        descend: impl FnMut(&crate::api::DirEntry) -> bool,
        visitor: impl FnMut(DirectoryListing, usize) -> IoResult<crate::api::WalkControl>,
    ) -> IoResult<crate::api::TraversalCompletion> {
        let options = options.into();
        traversal::walk_ordered(self, root, options, order, descend, visitor)
            .map_err(|failure| failure.error)
    }

    /// Recover undelivered subtree roots after an ordered walk fails.
    ///
    /// Like [`Self::walk_ordered`], but on a listing or budget failure,
    /// [`WalkFailure::remaining`](crate::api::WalkFailure::remaining) contains the
    /// failed directory and unvisited siblings in depth-first order. A visitor
    /// failure leaves no safe retry list. Retrying by path resolves names anew
    /// and does not preserve the walk's directory handles or budget.
    fn walk_ordered_recoverable(
        &self,
        root: impl AsRef<Path>,
        options: impl Into<crate::api::ListDirOptions>,
        order: impl FnMut(&crate::api::DirEntry, &crate::api::DirEntry) -> std::cmp::Ordering,
        descend: impl FnMut(&crate::api::DirEntry) -> bool,
        visitor: impl FnMut(DirectoryListing, usize) -> IoResult<crate::api::WalkControl>,
    ) -> Result<crate::api::TraversalCompletion, crate::api::WalkFailure> {
        traversal::walk_ordered(self, root, options.into(), order, descend, visitor)
    }

    // Capture and reopen filesystem objects -------------------------------------

    /// Capture opaque references to files or directories without keeping an I/O stream open.
    /// Paths follow symlinks. Keep handles only as long as needed. They can pin resources.
    /// Use [`Self::vattrs`] directly on the result or [`Self::vopen_handles`] for file I/O.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Target, Vfsi, VfsiExt, VResult};
    /// # fn example(fs: &impl Vfsi) -> VResult<()> {
    /// let objects = fs.vobject_handles(&["a", "b"])?;
    /// let files = fs.vopen_handles(&objects)?;
    /// let attrs = fs.vattrs(&[
    ///     Target::path(&"a"),
    ///     Target::opened(&files[0]),
    ///     Target::handle(&objects[1]),
    /// ])?;
    /// fs.vclose(files)
    /// # }
    /// ```
    fn vobject_handles(
        &self,
        targets: &[impl AsTarget<Self::File>],
    ) -> VResult<Vec<crate::FsObjHandle>> {
        crate::internal::collect_vec_result(self.vobject_handles_each(targets), targets.len())
    }

    /// Reopen regular files for reading, retaining independent outcomes.
    fn vopen_handles_each(&self, handles: &[crate::FsObjHandle]) -> crate::EachResult<Self::File> {
        Ok(checked_open_slots(
            self,
            self.vopen_handles_each_with(handles, OpenOptions::new().with_read(true))?,
            handles.len(),
        ))
    }

    /// Reopen regular files for reading without resolving their original names.
    fn vopen_handles(&self, handles: &[crate::FsObjHandle]) -> VResult<Vec<Self::File>> {
        self.vopen_handles_with(handles, crate::api::OpenOptions::new().with_read(true))
    }

    /// Acquire new open instances with the requested read, write or append access.
    /// The issuing client must still be available. Reopening can fail if access
    /// has changed or the object is stale. Creation and truncation are rejected.
    /// If any open fails, successful opens are closed before returning the first
    /// error. Use [`Vfsi::vopen_handles_each_with`] to retain successful opens.
    fn vopen_handles_with(
        &self,
        handles: &[crate::FsObjHandle],
        options: impl Into<crate::api::OpenOptions>,
    ) -> VResult<Vec<Self::File>> {
        collect_open_files(
            self,
            self.vopen_handles_each_with(handles, options.into()),
            handles.len(),
        )
    }

    // Open and close files --------------------------------------------------------
    // Use `open` to read an existing file and `create` to write a new file exclusively.

    /// Open existing files for reading and return handles in input order.
    ///
    /// Use [`Self::vopen_with`] for shared flags or
    /// [`Self::vopen_ops`] for different flags per file.
    /// Uses one [`Vfsi::vopen_ops_each`] call. See [`Self::vopen_ops`] for error handling.
    fn vopen(&self, paths: &[impl AsRef<Path>]) -> VResult<Vec<Self::File>> {
        self.vopen_with(paths, OpenOptions::new().with_read(true))
    }

    /// Open files for reading and keep each successful handle even on partial failure.
    ///
    /// The caller owns every successful handle. Use [`Vfsi::vopen_ops_each`]
    /// when each file needs different flags or permissions.
    fn vopen_each(&self, paths: &[impl AsRef<Path>]) -> crate::EachResult<Self::File> {
        self.vopen_each_with(paths, OpenOptions::new().with_read(true))
    }

    /// Open files with common options and return one outcome per input.
    ///
    /// The caller owns every successful handle, even if other paths fail.
    /// Use [`Self::vopen_with`] to close successful handles automatically on error.
    ///
    /// ```
    /// use vfsi_core::api::*;
    /// fn vopen_example<F: Vfsi>(fs: &F, paths: &[&str]) -> EachResult<F::File> {
    ///     fs.vopen_each_with(paths, OpenOptions::new().with_read(true))
    /// }
    /// ```
    fn vopen_each_with(
        &self,
        paths: &[impl AsRef<Path>],
        options: OpenOptions,
    ) -> crate::EachResult<Self::File> {
        let requests = Scratch::new(paths.len(), |i| options.request(paths[i].as_ref()));
        open_each(self, requests.as_slice())
    }

    /// Open several files with the same flags and creation permissions.
    ///
    /// This submits one [`Vfsi::vopen_ops_each`] vector. If any open fails, the client
    /// attempts to close successful opens. Files may already have been created
    /// or truncated. For different flags per file, use [`Self::vopen_ops`].
    ///
    /// ```no_run
    /// use vfsi_core::api::{OpenOptions, Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::VResult<()> {
    /// let options = OpenOptions::new().with_read(true).with_write(true);
    /// let files = fs.vopen_with(&["/a", "/b"], options)?;
    /// fs.vclose(files)?;
    /// # Ok(())
    /// # }
    /// ```
    fn vopen_with(
        &self,
        paths: &[impl AsRef<Path>],
        options: OpenOptions,
    ) -> VResult<Vec<Self::File>> {
        let requests = Scratch::new(paths.len(), |i| options.request(paths[i].as_ref()));
        self.vopen_ops(requests.as_slice())
    }

    /// Open files with individual flags and permissions for each request.
    ///
    /// If any open fails, this reports the first error in input order and
    /// attempts to close every file that opened successfully. Dropping the
    /// handles takes care of any remaining cleanup on a best-effort basis.
    ///
    /// Files already created or truncated stay that way. Use [`Vfsi::vopen_ops_each`]
    /// to keep each handle or error and decide how to proceed.
    fn vopen_ops(&self, ops: &[OpenOp]) -> VResult<Vec<Self::File>> {
        collect_open_files(self, self.vopen_ops_each(ops), ops.len())
    }

    /// Create new files for writing and fail on existing names.
    ///
    /// Shorthand for [`Self::vopen_with`] with `WRITE | CREATE_NEW`.
    /// Parents must exist. Each creation is exclusive. An existing name returns
    /// `AlreadyExists` without truncation. Other files may already have been
    /// created when the batch fails. See [`Self::vopen_ops`] for cleanup.
    ///
    /// Use [`Self::vopen_each_with`] with `WRITE | CREATE_NEW` to retain successful
    /// handles on partial failure.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::VResult<()> {
    /// let files = fs.vcreate(&["new-a", "new-b"])?;
    /// fs.vclose(files)?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// To explicitly create missing files and truncate existing ones on open:
    ///
    /// ```no_run
    /// use vfsi_core::api::{OpenOptions, Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::VResult<()> {
    /// let options = OpenOptions::new().with_write(true).with_create(true).with_truncate(true);
    /// let files = fs.vopen_with(&["a", "b"], options)?;
    /// fs.vclose(files)?;
    /// # Ok(())
    /// # }
    /// ```
    fn vcreate(&self, paths: &[impl AsRef<Path>]) -> VResult<Vec<Self::File>> {
        self.vopen_with(paths, OpenOptions::exclusive_write())
    }

    /// Close multiple files, borrowing or consuming their handles.
    ///
    /// Pass `&mut files` to keep failed handles available for cleanup or
    /// `files` to consume them and let drop attempt any remaining cleanup.
    /// Returns the first error in input order. Use [`Vfsi::vclose_each`] for
    /// per-file outcomes. Sync writes before closing if durability matters.
    /// When passing an iterator's results directly, use `collect::<Vec<_>>()`.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::VResult<()> {
    /// let files = fs.vopen(&["/config", "/manifest"])?;
    /// fs.vclose(files)?; // Report close errors.
    /// # Ok(())
    /// # }
    /// ```
    fn vclose(&self, mut files: impl AsMut<[Self::File]>) -> VResult<()> {
        let files = files.as_mut();
        crate::internal::collect_unit(self.vclose_each(files), files.len())
    }

    // Stream file contents --------------------------------------------------------
    // Process large files in bounded chunks without buffering entire files.

    /// Stream multiple files with the client’s default chunk size.
    ///
    /// The callback receives the input index and a borrowed [`StreamChunk`](crate::api::StreamChunk).
    /// Process `chunk.data` first, then check `chunk.eof` to finish that file.
    /// The EOF chunk can be empty, including for an empty file.
    /// Return `Ok(ControlFlow::Break(()))` to stop delivery for all files.
    /// On success, completions follow input order. If any file fails, the call
    /// returns the first error in input order after the batch finishes.
    ///
    /// Use [`Self::vstream_with`] to set a chunk size for one
    /// call, or [`Vfsi::vstream_each`] to keep each file's outcome on failure.
    ///
    /// ```no_run
    /// use std::ops::ControlFlow;
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::VResult<()> {
    /// let paths = ["/images", "/labels"];
    /// fs.vstream(&paths, |index, chunk| {
    ///     println!("{} bytes at {}", chunk.data.len(), chunk.offset);
    ///     if chunk.eof {
    ///         println!("finished reading {}", paths[index]);
    ///     }
    ///     Ok(ControlFlow::Continue(()))
    /// })?;
    /// # Ok(())
    /// # }
    /// ```
    fn vstream(
        &self,
        paths: &[impl AsRef<Path>],
        callback: impl FnMut(usize, crate::api::StreamChunk<'_>) -> IoResult<std::ops::ControlFlow<()>>,
    ) -> VResult<Vec<crate::api::StreamCompletion>> {
        self.vstream_with(paths, self.limits().stream_options(), callback)
    }

    /// Stream multiple files with the same maximum chunk size.
    ///
    /// Like [`Self::vstream`], this returns completions in input order
    /// or one indexed error. Callbacks are never replayed. Returning
    /// `Ok(ControlFlow::Break(()))` stops delivery for the whole batch.
    fn vstream_with(
        &self,
        paths: &[impl AsRef<Path>],
        options: crate::api::StreamOptions,
        callback: impl FnMut(usize, crate::api::StreamChunk<'_>) -> IoResult<std::ops::ControlFlow<()>>,
    ) -> VResult<Vec<crate::api::StreamCompletion>> {
        streaming::stream_files_with_options(self, paths, options, callback)
    }

    // Create directories ----------------------------------------------------------
    // Use `create_dir_all` for missing parents and `vmkdir` for independent paths.

    /// Create multiple independent directories with default permissions.
    ///
    /// Each parent must already exist. Use [`Self::vmkdir_ops`] for per-path modes.
    fn vmkdir(&self, paths: &[impl AsRef<Path>]) -> VResult<()> {
        let requests = Scratch::new(paths.len(), |i| CreateDirOp::new(&paths[i], 0o777));
        self.vmkdir_ops(requests.as_slice())
    }

    /// Create directories with default permissions and retain each outcome.
    fn vmkdir_each(&self, paths: &[impl AsRef<Path>]) -> crate::EachResult<()> {
        let requests = Scratch::new(paths.len(), |i| CreateDirOp::new(&paths[i], 0o777));
        Ok(crate::internal::vec_result_slots(
            Ok(self.vmkdir_ops_each(requests.as_slice())?),
            paths.len(),
        ))
    }

    /// Create independent directories with a separate mode for each.
    ///
    /// This calls [`Vfsi::vmkdir_ops_each`] once and returns the first error in input order. Later
    /// directories may already exist after a failure. There is no retry or rollback.
    fn vmkdir_ops(&self, ops: &[CreateDirOp<impl AsRef<Path>>]) -> VResult<()> {
        crate::internal::collect_unit(self.vmkdir_ops_each(ops), ops.len())
    }

    /// Create a directory and any missing parents.
    ///
    /// Existing directories are accepted. A non-directory component causes
    /// an error. The operation can leave some directories created if it fails,
    /// and concurrent changes to ancestor paths can affect the result.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::IoResult<()> {
    /// fs.create_dir_all("/workspace/results/2026")?;
    /// # Ok(())
    /// # }
    /// ```
    fn create_dir_all(&self, path: impl AsRef<Path>) -> IoResult<()> {
        use std::path::Component;
        let path = path.as_ref().components().as_path();
        if path.as_os_str().as_encoded_bytes().contains(&0)
            || matches!(path.components().next(), Some(Component::Prefix(_)))
        {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }

        // Usually only the leaf is missing. Keep parent references in order,
        // though: a/../b must still create a before resolving b.
        if path.file_name().is_some() && !path.components().any(|part| part == Component::ParentDir)
        {
            // Work upward only on NotFound. A successful mkdir or a verified
            // existing directory anchors the missing suffix.
            let mut missing = Vec::new();
            let mut current = path;
            loop {
                match create_or_check_directory(self, current) {
                    Ok(()) => break,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        let Some(parent) = current.parent().filter(|p| p.file_name().is_some())
                        else {
                            return Err(error);
                        };
                        missing.push(current);
                        current = parent;
                    }
                    Err(error) => return Err(error),
                }
            }
            for dir in missing.into_iter().rev() {
                create_or_check_directory(self, dir)?;
            }
            return Ok(());
        }

        // Borrow prefixes from the input. Skip roots, "." and ".." themselves.
        let directories: Vec<_> = path
            .ancestors()
            .filter(|dir| dir.file_name().is_some())
            .collect();
        for dir in directories.into_iter().rev() {
            create_or_check_directory(self, dir)?;
        }
        Ok(())
    }

    // Copy and rename -------------------------------------------------------------
    // Copy file contents or move existing entries to new names.

    /// Copy multiple file pairs, following source symlinks.
    ///
    /// Supply one `(source, destination)` pair per file.
    ///
    /// Follows source symlinks and does not recurse into directories.
    /// Use [`Self::vcopy_with`] to preserve symlinks.
    ///
    /// Returns the first error in input order. Other pairs may have succeeded,
    /// including pairs after the failed one. Use [`Vfsi::vcopy_each`] to keep each outcome.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::VResult<()> {
    /// fs.vcopy(&[("/in/a", "/out/a"), ("/in/b", "/out/b")])?;
    /// # Ok(())
    /// # }
    /// ```
    fn vcopy(&self, pairs: &[(impl AsRef<Path>, impl AsRef<Path>)]) -> VResult<()> {
        self.vcopy_with(pairs, CopyOptions::default())
    }

    /// Copy file pairs with a shared source symlink policy.
    ///
    /// Like [`Self::vcopy`], this reports the first error in input order.
    /// Other pairs may have succeeded, so retrying the whole batch can repeat writes.
    fn vcopy_with(
        &self,
        pairs: &[(impl AsRef<Path>, impl AsRef<Path>)],
        options: CopyOptions,
    ) -> VResult<()> {
        crate::internal::collect_unit(self.vcopy_each(pairs, options), pairs.len())
    }

    /// Copy regular files to exclusive temporary siblings for later publication.
    ///
    /// Each success owns one [StagedCopy](crate::api::StagedCopy). Publish
    /// individually in application order, use
    /// [StagedCopy::publish_all](crate::api::StagedCopy::publish_all) to batch
    /// independent names, or discard unwanted results. The
    /// destination is never replaced. Only an outer rejection or an individual
    /// `NotAttempted` result guarantees no input effects for the respective work.
    /// Cloning the client must share a namespace. Keep source files, destination
    /// parents and staging names stable and trusted until publication or discard.
    /// A crash or ambiguous outcome can leave temporary files.
    fn vstage_copy(
        &self,
        pairs: &[(impl AsRef<Path>, impl AsRef<Path>)],
    ) -> crate::EachResult<crate::api::StagedCopy<Self>>
    where
        Self: Clone,
    {
        tree::stage_copies(self, pairs)
    }

    /// Move multiple entries using the default replacement rules.
    ///
    /// Each `(source, destination)` pair follows the rules of [`ScalarExt::rename`].
    ///
    /// Returns the first error in input order. Other renames may have succeeded.
    /// Use [`Vfsi::vrename_each`] to keep each outcome.
    fn vrename(&self, pairs: &[(impl AsRef<Path>, impl AsRef<Path>)]) -> VResult<()> {
        self.vrename_with(pairs, crate::api::RenameMode::Replace)
    }

    /// Set replacement, exchange or destination checks for multiple renames.
    ///
    /// The selected [`RenameMode`](crate::api::RenameMode) applies to every pair.
    /// A guarded mode compares every destination to the same [`Vfsi::rename_guard`].
    ///
    /// Like [`Self::vrename`], this returns the first error in input order.
    /// The batch is not atomic. Other pairs may have succeeded.
    fn vrename_with(
        &self,
        pairs: &[(impl AsRef<Path>, impl AsRef<Path>)],
        options: crate::api::RenameMode,
    ) -> VResult<()> {
        crate::internal::collect_unit(self.vrename_each(pairs, options), pairs.len())
    }

    // Remove files and directories ------------------------------------------------
    // Choose between removing an entry, a whole tree, or just its contents.

    /// Remove multiple entries without descending into directories.
    ///
    /// Returns the first error in input order. Other inputs may have succeeded. Use
    /// [`Self::vremove_with`] for recursive removal.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::VResult<()> {
    /// fs.vremove(&["/tmp/a", "/tmp/b"])?;
    /// # Ok(())
    /// # }
    /// ```
    fn vremove(&self, paths: &[impl AsRef<Path>]) -> VResult<()> {
        self.vremove_with(paths, crate::api::RemoveMode::Entry)
    }

    /// Select a shared removal mode and error policy for multiple paths.
    ///
    /// Choose [`RemoveMode::Entry`](crate::api::RemoveMode::Entry) for files,
    /// symlinks and empty directories. `EntryOrTree` also removes nonempty directories
    /// recursively. `Contents` empties directories and keeps their roots.
    ///
    /// Other paths can succeed even when the call returns an error. Changes
    /// are not rolled back. Use [`Vfsi::vremove_each`] for per-path outcomes.
    ///
    /// ```no_run
    /// use vfsi_core::api::{RemoveMode, Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::VResult<()> {
    /// let paths = ["/scratch-1", "/scratch-2"];
    /// fs.vremove_with(&paths, RemoveMode::Contents)?;
    /// # Ok(())
    /// # }
    /// ```
    fn vremove_with(
        &self,
        paths: &[impl AsRef<Path>],
        options: impl Into<crate::RemoveOptions>,
    ) -> VResult<()> {
        crate::internal::collect_unit(self.vremove_each(paths, options), paths.len())
    }

    /// Recursively delete a directory and its descendants.
    ///
    /// Traversal never follows directory symlinks.
    ///
    /// A failure can leave part of the tree in place. Use trusted ancestor
    /// paths because concurrent path changes can redirect path-based operations.
    /// Use [`Self::remove_tree_with`] to tune recursive removal
    /// or [`Self::vremove_tree`] for several directory roots. `RemoveMode::EntryOrTree` also accepts files and symlinks.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::IoResult<()> {
    /// fs.remove_tree("/scratch/build")?;
    /// # Ok(())
    /// # }
    /// ```
    fn remove_tree(&self, path: impl AsRef<Path>) -> IoResult<()> {
        self.remove_with(path, crate::api::RemoveMode::Tree)
    }

    /// Delete a directory tree with custom batching, retries, or error handling.
    ///
    /// As with [`Self::remove_tree`], a symlink at the root is rejected.
    fn remove_tree_with(
        &self,
        path: impl AsRef<Path>,
        options: crate::api::RemoveOptions,
    ) -> IoResult<()> {
        self.remove_with(path, options.with_mode(crate::api::RemoveMode::Tree))
    }

    /// Delete multiple directory trees, including their roots.
    ///
    /// Each root must be a directory. Files and symlinks at the root are
    /// rejected. Other roots can still succeed. Use [`Vfsi::vremove_each`] with
    /// `RemoveMode::Tree` for per-root outcomes.
    fn vremove_tree(&self, paths: &[impl AsRef<Path>]) -> VResult<()> {
        self.vremove_with(paths, crate::api::RemoveMode::Tree)
    }

    /// Create a missing directory or recursively empty an existing one.
    ///
    /// The parent must exist. Existing files and final symlinks are rejected.
    /// An existing directory keeps its identity and permissions. As with
    /// [`Self::empty_tree`], concurrent changes can affect the result and
    /// failures may leave a partially emptied tree.
    fn ensure_empty_tree(&self, path: impl AsRef<Path>) -> IoResult<()> {
        let path = path.as_ref();
        if path.as_os_str().is_empty() {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        // Preserve the operation state until we know it is safe to start
        // deletion. A batch rejection or unknown mkdir outcome is terminal.
        let [outcome] = self
            .vmkdir_ops_each(&[CreateDirOp::new(path, 0o777)])?
            .try_into()
            .map_err(|_: Vec<_>| {
                crate::internal::errors::invalid_reply("invalid mkdir result count")
            })?;
        match outcome {
            Err(error)
                if error.state() == crate::FailureState::Failed
                    && error.cause().kind() == std::io::ErrorKind::AlreadyExists
                    && crate::transport_kind(error.cause()).is_none() =>
            {
                self.empty_tree(path)
            }
            result => result.map_err(crate::OpError::into_cause),
        }
    }

    /// Delete all descendants while keeping the root directory.
    ///
    /// Use [`Self::remove_tree`] to remove the root directory too.
    ///
    /// The root must be a directory. A symlink at the root is rejected, and
    /// child symlinks are removed without following their targets. An error can
    /// leave some entries in place.
    ///
    /// Each call resolves the current path. Use trusted ancestors and account
    /// for possible renames between calls. For several roots, use
    /// [`Self::vempty_tree`].
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::IoResult<()> {
    /// fs.empty_tree("/owned-scratch-directory")?;
    /// // The scratch directory remains available for subsequent work.
    /// # Ok(())
    /// # }
    /// ```
    fn empty_tree(&self, path: impl AsRef<Path>) -> IoResult<()> {
        self.remove_with(path, crate::api::RemoveMode::Contents)
    }

    /// Empty a directory with custom batching, retries, or error handling.
    ///
    /// Like [`Self::empty_tree`], this resolves the current path and keeps the root.
    /// Use [`Vfsi::vempty_open_dirs_each`] to empty previously opened directories.
    fn empty_tree_with(
        &self,
        path: impl AsRef<Path>,
        options: crate::api::RemoveOptions,
    ) -> IoResult<()> {
        self.remove_with(path, options.with_mode(crate::api::RemoveMode::Contents))
    }

    /// Empty multiple directory trees, keeping their roots.
    ///
    /// Each root must be a directory. Files and symlinks at the root are
    /// rejected. Other roots can still succeed. Use [`Vfsi::vremove_each`] with
    /// `RemoveMode::Contents` for per-root outcomes.
    fn vempty_tree(&self, paths: &[impl AsRef<Path>]) -> VResult<()> {
        self.vremove_with(paths, crate::api::RemoveMode::Contents)
    }

    // Modify metadata -------------------------------------------------------------
    // Apply a shared change to multiple targets or specify individual changes.

    /// Set multiple files’ modification times to the same client timestamp.
    ///
    /// Each target follows the same rules as [`ScalarExt::touch`]. Returns the first
    /// error in input order, even if later updates succeeded. Use [`Vfsi::vset_attrs_ops_each`]
    /// to keep each outcome or to supply individual timestamps.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::VResult<()> {
    /// fs.vtouch(&["/a.csv", "/b.csv"])?;
    /// # Ok(())
    /// # }
    /// ```
    fn vtouch(&self, targets: &[impl AsTarget<Self::File>]) -> VResult<()> {
        self.vset_attrs(
            targets,
            SetAttrs::new().modified(std::time::SystemTime::now()),
        )
    }

    /// Shrink or extend multiple files to the same length.
    ///
    /// A length of zero empties each file. Open handles require write access.
    /// Paths follow the final symlink.
    /// Returns the first error in input order. Later changes may have succeeded.
    /// Use [`Vfsi::vset_attrs_ops_each`] to inspect every outcome.
    fn vtruncate(&self, targets: &[impl AsTarget<Self::File>], len: u64) -> VResult<()> {
        self.vset_attrs(targets, SetAttrs::new().len(len))
    }

    /// Apply the same permissions to multiple paths, opened files, or object handles.
    ///
    /// Paths follow the final symlink.
    /// Returns the first error in input order. Later changes may have succeeded.
    /// Use [`Vfsi::vset_attrs_ops_each`] to inspect every outcome.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Permissions, Target, Vfsi, VfsiExt};
    /// # fn example<F: Vfsi>(fs: &F, file: &F::File) -> vfsi_core::VResult<()> {
    /// let path = "/data/report.csv";
    /// let targets = [Target::path(&path), Target::opened(file)];
    /// fs.vchmod(&targets, Permissions::from_mode(0o640))?;
    /// # Ok(())
    /// # }
    /// ```
    fn vchmod(
        &self,
        targets: &[impl AsTarget<Self::File>],
        permissions: crate::api::Permissions,
    ) -> VResult<()> {
        self.vset_attrs(targets, SetAttrs::new().permissions(permissions))
    }

    /// Set the same owner, group, or both on multiple paths, opened files, or object handles.
    ///
    /// `None` leaves the corresponding ID unchanged. Use `None` instead of
    /// `u32::MAX`, which is invalid. Paths follow the final symlink.
    /// Returns the first error in input order. Later changes may have succeeded.
    /// Use [`Vfsi::vset_attrs_ops_each`] to inspect every outcome.
    fn vchown(
        &self,
        targets: &[impl AsTarget<Self::File>],
        uid: Option<u32>,
        gid: Option<u32>,
    ) -> VResult<()> {
        let mut op = SetAttrs::new();
        if let Some(uid) = uid {
            op = op.uid(uid);
        }
        if let Some(gid) = gid {
            op = op.gid(gid);
        }
        self.vset_attrs(targets, op)
    }

    /// Apply the same metadata changes to several paths, opened files, or object handles.
    ///
    /// This uses one vector call for a nonempty batch. Use [`Self::vset_attrs_ops`]
    /// for different changes per target and [`Vfsi::vset_attrs_ops_each`] for each outcome.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Permissions, SetAttrs, Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::VResult<()> {
    /// let changes = SetAttrs::new().permissions(Permissions::from_mode(0o640)).gid(42);
    /// fs.vset_attrs(&["first", "second"], changes)?;
    /// # Ok(())
    /// # }
    /// ```
    fn vset_attrs(&self, targets: &[impl AsTarget<Self::File>], changes: SetAttrs) -> VResult<()> {
        update_targets(self, targets, changes)
    }

    /// Apply individual metadata changes to multiple paths or handles.
    ///
    /// This calls [`Vfsi::vset_attrs_ops_each`] once and returns the first error in input order. Later
    /// changes may already have taken effect. Check the results before retrying.
    fn vset_attrs_ops(&self, ops: &[SetAttrsOp<impl AsTarget<Self::File>>]) -> VResult<()> {
        crate::internal::collect_unit(self.vset_attrs_ops_each(ops), ops.len())
    }

    // Work with links -------------------------------------------------------------
    // Create hard or symbolic links, or read the target stored in a symlink.

    /// Create symbolic links from `(target, link)` pairs.
    ///
    /// This returns the first error in input order. Later links may already exist. Use
    /// [`Vfsi::vsymlink_each`] to check each outcome before retrying.
    fn vsymlink(&self, pairs: &[(impl AsRef<Path>, impl AsRef<Path>)]) -> VResult<()> {
        crate::internal::collect_unit(self.vsymlink_each(pairs), pairs.len())
    }

    /// Read symbolic link targets in input order.
    ///
    /// This returns the first error in input order. Use [`Vfsi::vread_link_each`] to keep successful
    /// results alongside failures.
    fn vread_link(&self, paths: &[impl AsRef<Path>]) -> VResult<Vec<std::path::PathBuf>> {
        crate::internal::collect_vec_result(self.vread_link_each(paths), paths.len())
    }

    /// Create hard links from `(source, link)` pairs.
    ///
    /// This returns the first error in input order. Later links may already exist. Use
    /// [`Vfsi::vhard_link_each`] to check each outcome before retrying.
    fn vhard_link(&self, pairs: &[(impl AsRef<Path>, impl AsRef<Path>)]) -> VResult<()> {
        crate::internal::collect_unit(self.vhard_link_each(pairs), pairs.len())
    }

    // Use handles and synchronize data --------------------------------------------
    // Borrow a standard I/O adapter or request durability for open files.

    /// Borrow an open file for standard Rust I/O with an independent cursor.
    ///
    /// The cursor starts at byte zero. The adapter uses the client’s vector operations and
    /// leaves the file open when dropped.
    ///
    /// A failed read leaves the cursor unchanged for that request. Collecting reads enforce the
    /// client’s byte budget. `read_to_end` keeps bytes from earlier successful reads. At the
    /// limit, a one-byte EOF probe can advance the cursor without appending that byte before
    /// returning `EFBIG`.
    ///
    /// If a write fails after confirming bytes, `write` returns the confirmed count, which
    /// can equal the full buffer length. The next nonempty read or write, flush, or seek
    /// reports the saved error. A nonempty `write_all` reports the failure before returning.
    /// After observing the error, restore the cursor with an absolute or end-relative seek.
    /// Uncertain writes without confirmed progress and malformed write replies also leave
    /// the cursor unresolved.
    ///
    /// The adapter returns the underlying [`std::io::Error`], including for whole-call
    /// rejections. Uncertain writes and errors after acknowledged bytes never surface as
    /// retryable `Interrupted` errors. Use [`Vfsi::vwrite_ops_each`] to keep per-input completion
    /// information.
    fn std_io<'a>(
        &'a self,
        file: &'a Self::File,
    ) -> impl std::io::Read + std::io::Write + std::io::Seek + 'a {
        super::io::StdIo::new(self, file)
    }

    /// Synchronize multiple open files with the same sync mode.
    ///
    /// This returns the first error in input order. Flushes can finish in any order. Use
    /// [`Vfsi::vfsync_each`] to check each outcome before retrying.
    fn vfsync(&self, files: &[&Self::File], mode: crate::api::SyncMode) -> VResult<()> {
        crate::internal::collect_unit(self.vfsync_each(files, mode), files.len())
    }

    // Filesystem information ------------------------------------------------------
    // Query capacity, free space, and limits of the containing filesystem.

    /// Query the filesystem for each path, opened file, or object handle in input order.
    ///
    /// This returns the first error in input order. Use [`Vfsi::vfilesystem_stats_each`] to keep successful
    /// results alongside failures.
    fn vfilesystem_stats(
        &self,
        targets: &[impl AsTarget<Self::File>],
    ) -> VResult<Vec<crate::FilesystemStats>> {
        crate::internal::collect_vec_result(self.vfilesystem_stats_each(targets), targets.len())
    }
}

impl<C: Vfsi + ?Sized> VfsiExt for C {}

mod scalar;
pub use scalar::ScalarExt;

/// Execute a single request, including internal positioned I/O requests.
pub fn open_one<F: Vfsi + ?Sized>(fs: &F, request: OpenOp) -> IoResult<F::File> {
    let requests = [request];
    single_path_result(fs.vopen_ops(&requests), "open", requests[0].path())
}

#[inline]
fn scalar<T>(result: VResult<T>) -> IoResult<T> {
    result.map_err(crate::IndexedError::into_cause)
}

fn single_path_result<T>(
    result: VResult<Vec<T>>,
    operation: &'static str,
    path: &Path,
) -> IoResult<T> {
    single_completion(result, operation)
        .map_err(|error| crate::internal::errors::with_context(error, operation, path))
}

fn single_completion<T>(result: VResult<Vec<T>>, operation: &'static str) -> IoResult<T> {
    let mut values = scalar(result)?;
    if values.len() != 1 {
        return Err(crate::internal::errors::invalid_reply(format!(
            "{operation} returned an invalid result count"
        )));
    }
    Ok(values.remove(0))
}

fn create_or_check_directory(fs: &(impl Vfsi + ?Sized), path: &Path) -> IoResult<()> {
    match fs.mkdir(path) {
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            if fs
                .attrs_with(
                    path,
                    crate::api::AttrsOptions::follow(crate::api::Attributes::empty()),
                )?
                .is_dir()
            {
                Ok(())
            } else {
                Err(crate::internal::errors::with_context(
                    crate::internal::errors::from_errno(crate::ERR_NOTDIR as i32),
                    "create_dir_all",
                    path,
                ))
            }
        }
        result => result,
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Delivery {
    Unseen,
    Accepted,
    Rejected,
}

// Keep small vectors on the stack. Limit the slice to the submitted inputs.
enum DeliveryHistory<T> {
    Inline([T; 32], usize),
    Large(Vec<T>),
}

impl<T: Copy> DeliveryHistory<T> {
    fn new(count: usize, initial: T) -> Self {
        if count <= 32 {
            Self::Inline([initial; 32], count)
        } else {
            Self::Large(vec![initial; count])
        }
    }

    fn states(&mut self) -> &mut [T] {
        match self {
            Self::Inline(states, count) => &mut states[..*count],
            Self::Large(states) => states,
        }
    }
}

impl DeliveryHistory<Delivery> {
    fn check<T>(&mut self, result: &mut crate::EachResult<T>) {
        let Ok(slots) = result else { return };
        // Missing or excess slots follow the caller's collection policy.
        for (state, slot) in self.states().iter().zip(slots) {
            let inconsistent = match slot {
                Ok(_) => *state == Delivery::Rejected,
                Err(error) => {
                    *state != Delivery::Unseen && error.state() == crate::FailureState::NotAttempted
                }
            };
            if inconsistent {
                *slot = Err(crate::OpError::unknown(
                    crate::internal::errors::invalid_reply("outcome contradicts callback delivery"),
                    None,
                ));
            }
        }
    }
}
