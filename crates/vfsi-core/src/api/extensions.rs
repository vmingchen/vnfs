use crate::api::{
    AsTarget, Attrs, BatchResult, CopyOptions, CreateDirOp, DirectoryListing, Error, OpenOp,
    OpenOptions, Result, SetAttrs, SetAttrsOp,
};
use std::path::Path;

use super::{FileHandle, Vfsi};
mod listings;
mod metadata;
mod reads;
mod streaming;
mod traversal;
mod writes;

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

/// Work with files and directories one path at a time or in batches.
///
/// Import `VfsiExt` to use these methods on any [`Vfsi`] implementation.
/// Generic functions only need a `Vfsi` bound.
///
/// A target can be a path or an open file. Submit independent paths together
/// so the backend can batch work. A batch may span multiple requests and
/// is never a transaction. Helpers returning [`BatchResult`] report one
/// error and discard other outcomes. Use [`Vfsi`] or [`Self::list_dirs_each`]
/// to keep each result.
///
/// # Reading method names
///
/// | Pattern | Meaning | Example |
/// | --- | --- | --- |
/// | Verb alone | One input | `read` |
/// | `_files`, `_dirs`, `_paths` | Several files, directories, or paths | `read_files`, `list_dirs`, `remove_paths` |
/// | `_targets` | Paths, open files, or a mix of both | `set_attrs_targets` |
/// | `_batch` | A separate operation descriptor for each input | `open_batch` |
/// | `_with_options` | A shared policy for the call | `copy_files_with_options` |
/// | `_each` | Keep a result for every input | `list_dirs_each` |
///
/// Use `list` for children, `tree` for recursive listings, and `walk` to visit
/// entries incrementally. Use `remove` for a single entry, `remove_tree` to
/// delete a directory and its descendants, or `empty_tree` to keep the root.
///
/// For example, [`Self::list_dirs_with_options`] reports one indexed error.
/// [`Self::list_dirs_each`] keeps successful listings alongside failed roots.
/// Both accept a field mask or a [`ListDirOptions`](crate::api::ListDirOptions) value.
///
/// # Methods by task
///
/// - [Read](#read-file-contents) · [Write](#write-and-replace-files) · [File attributes](#file-attributes)
/// - [Traverse](#list-and-traverse-directories) · [Open and close](#open-and-close-files) · [Stream](#stream-file-contents)
/// - [Create directories](#create-directories) · [Copy and rename](#copy-and-rename) · [Remove](#remove-files-and-directories)
/// - [Modify metadata](#modify-metadata) · [Links](#work-with-links) · [I/O and sync](#use-handles-and-synchronize-data)
/// - [Filesystem information](#filesystem-information)
///
/// ## Read file contents
///
/// Choose bytes, UTF-8 text, or a mix of files and ranges.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`read`](Self::read) | Read one complete file as bytes. |
/// | [`read_with_options`](Self::read_with_options) | Read one file as bytes with a custom size limit. |
/// | [`read_files`](Self::read_files) | Read multiple complete files as bytes in input order. |
/// | [`read_files_with_options`](Self::read_files_with_options) | Read multiple complete files under a shared byte budget. |
/// | [`read_to_string`](Self::read_to_string) | Read one complete file as UTF-8 text. |
/// | [`read_to_string_with_options`](Self::read_to_string_with_options) | Read one UTF-8 file with a custom byte budget. |
/// | [`read_to_strings`](Self::read_to_strings) | Read multiple complete files as UTF-8 text in input order. |
/// | [`read_to_strings_with_options`](Self::read_to_strings_with_options) | Read multiple UTF-8 files under a shared byte budget. |
/// | [`read_batch`](Self::read_batch) | Mix whole files, byte ranges, and reads into caller-provided buffers. |
///
/// ## Write and replace files
///
/// Use `write` for direct updates and `replace` for atomic publication.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`write`](Self::write) | Create or truncate one file and write its contents directly. |
/// | [`write_files`](Self::write_files) | Write several files directly from `(path, contents)` pairs. |
/// | [`write_batch`](Self::write_batch) | Write byte ranges to open files and return results in request order. |
/// | [`replace`](Self::replace) | Publish one file atomically by renaming a temporary file. |
/// | [`replace_with_options`](Self::replace_with_options) | Replace one file atomically with custom permissions, sync, and overwrite settings. |
/// | [`replace_files`](Self::replace_files) | Publish multiple files with a separate atomic rename for each. |
/// | [`replace_files_with_options`](Self::replace_files_with_options) | Share permissions, sync, and overwrite settings across file replacements. |
///
/// ## File attributes
///
/// Use `attrs` for the target of a symlink and `attrs_nofollow` for the link itself.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`attrs`](Self::attrs) | Read file attributes like `stat(2)` for a path or `fstat(2)` for an open file. |
/// | [`attrs_nofollow`](Self::attrs_nofollow) | Read attributes without following the final symlink, like `lstat(2)`. |
/// | [`attrs_nofollow_paths`](Self::attrs_nofollow_paths) | Read standard metadata for multiple paths without following final symlinks. |
/// | [`attrs_with_options`](Self::attrs_with_options) | Select metadata fields and symlink handling for one target. |
/// | [`attrs_targets`](Self::attrs_targets) | Read standard metadata for multiple paths or open files. |
/// | [`attrs_targets_with_options`](Self::attrs_targets_with_options) | Select metadata fields and symlink handling for multiple targets. |
///
/// ## List and traverse directories
///
/// `list` helpers always return immediate children. `tree` helpers and `walk_ordered`
/// always recurse within configured limits. Other walks honor the recursion flag.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`list`](Self::list) | Collect the immediate children of one directory. |
/// | [`list_with_options`](Self::list_with_options) | List one directory with selected metadata and custom limits. |
/// | [`list_dirs`](Self::list_dirs) | Collect one shallow listing per directory in input order. |
/// | [`list_dirs_with_options`](Self::list_dirs_with_options) | List several directories with selected metadata and shared limits. |
/// | [`list_dirs_each`](Self::list_dirs_each) | Keep a shallow listing or error for each directory. |
/// | [`list_from_cursor`](Self::list_from_cursor) | List immediate children from a fresh lookup or an existing cursor. |
/// | [`tree`](Self::tree) | Collect one tree recursively, returning a listing for each directory. |
/// | [`tree_with_options`](Self::tree_with_options) | Collect one tree with selected metadata and custom traversal limits. |
/// | [`tree_dirs`](Self::tree_dirs) | Collect several trees recursively, grouping listings by root. |
/// | [`tree_dirs_with_options`](Self::tree_dirs_with_options) | Collect several trees with selected metadata and shared traversal limits. |
/// | [`walk`](Self::walk) | Visit entries or traversal events under one root, optionally recursively. |
/// | [`walk_by`](Self::walk_by) | Walk depth first with a custom sibling order. |
/// | [`walk_with_errors`](Self::walk_with_errors) | Decide which directory listing errors to skip during a walk. |
/// | [`walk_entries`](Self::walk_entries) | Visit one entry at a time across multiple roots. |
/// | [`walk_pages`](Self::walk_pages) | Visit one page of entries at a time across multiple roots. |
/// | [`walk_ordered`](Self::walk_ordered) | Walk one tree depth-first with custom sorting and descent rules. |
///
/// ## Open and close files
///
/// Use `open` for reading and `create` to start writing an empty file.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`open`](Self::open) | Open an existing file for reading. |
/// | [`open_with_options`](Self::open_with_options) | Open one file with explicit flags and creation permissions. |
/// | [`open_files`](Self::open_files) | Open existing files for reading and return handles in input order. |
/// | [`open_files_with_options`](Self::open_files_with_options) | Open several files with the same flags and creation permissions. |
/// | [`open_batch`](Self::open_batch) | Open files with individual flags and permissions for each request. |
/// | [`create`](Self::create) | Open one file for writing, creating or truncating it. |
/// | [`create_files`](Self::create_files) | Open several files for writing, creating or truncating each. |
/// | [`close_files`](Self::close_files) | Close multiple files, borrowing or consuming their handles. |
///
/// ## Stream file contents
///
/// Process large files in bounded chunks without buffering entire files.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`stream`](Self::stream) | Stream one file with the client’s default chunk size. |
/// | [`stream_with_options`](Self::stream_with_options) | Stream one file with a custom maximum chunk size. |
/// | [`stream_files`](Self::stream_files) | Stream multiple files with the client’s default chunk size. |
/// | [`stream_files_with_options`](Self::stream_files_with_options) | Stream multiple files with the same maximum chunk size. |
///
/// ## Create directories
///
/// Use `create_dir_all` for missing parents and `create_dirs` for independent paths.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`create_dir`](Self::create_dir) | Create one directory under an existing parent. |
/// | [`create_dir_with_mode`](Self::create_dir_with_mode) | Create one directory with explicit Unix permission bits. |
/// | [`create_dirs`](Self::create_dirs) | Create multiple independent directories with default permissions. |
/// | [`create_dir_batch`](Self::create_dir_batch) | Create independent directories with a separate mode for each. |
/// | [`create_dir_all`](Self::create_dir_all) | Create a directory and any missing parents. |
///
/// ## Copy and rename
///
/// Copy file contents or move existing entries to new names.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`copy`](Self::copy) | Copy one file, following source symlinks. |
/// | [`copy_with_options`](Self::copy_with_options) | Copy one file and choose whether to follow source symlinks. |
/// | [`copy_files`](Self::copy_files) | Copy multiple file pairs, following source symlinks. |
/// | [`copy_files_with_options`](Self::copy_files_with_options) | Copy file pairs with a shared source symlink policy. |
/// | [`rename`](Self::rename) | Move one entry using the default replacement rules. |
/// | [`rename_with_options`](Self::rename_with_options) | Move one entry with explicit replacement or exchange rules. |
/// | [`rename_paths`](Self::rename_paths) | Move multiple entries using the default replacement rules. |
/// | [`rename_paths_with_options`](Self::rename_paths_with_options) | Choose replacement, no replacement, or exchange for multiple renames. |
///
/// ## Remove files and directories
///
/// Choose between removing an entry, a whole tree, or just its contents.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`remove`](Self::remove) | Remove one file, symlink, or empty directory. |
/// | [`remove_with_options`](Self::remove_with_options) | Remove one path with a chosen mode or a custom error and retry policy. |
/// | [`remove_file`](Self::remove_file) | Remove a non-directory entry, including a symlink. |
/// | [`remove_dir`](Self::remove_dir) | Remove one empty directory, rejecting symlinks. |
/// | [`remove_paths`](Self::remove_paths) | Remove multiple entries without descending into directories. |
/// | [`remove_paths_with_options`](Self::remove_paths_with_options) | Select a shared removal mode and error policy for multiple paths. |
/// | [`remove_tree`](Self::remove_tree) | Recursively delete a directory and its descendants. |
/// | [`remove_tree_with_options`](Self::remove_tree_with_options) | Delete a directory tree with custom batching, retries, or error handling. |
/// | [`remove_trees`](Self::remove_trees) | Delete multiple directory trees, including their roots. |
/// | [`ensure_empty_tree`](Self::ensure_empty_tree) | Create a missing directory or recursively empty an existing one. |
/// | [`empty_tree`](Self::empty_tree) | Delete all descendants while keeping the root directory. |
/// | [`empty_tree_with_options`](Self::empty_tree_with_options) | Empty a directory with custom batching, retries, or error handling. |
/// | [`empty_trees`](Self::empty_trees) | Empty multiple directory trees, keeping their roots. |
///
/// ## Modify metadata
///
/// Use `_targets` to apply the same change to paths, open files, or both.
/// Use [`set_attrs_batch`](Self::set_attrs_batch) for different changes per target.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`touch`](Self::touch) | Set one existing file’s modification time to the client’s current time. |
/// | [`touch_targets`](Self::touch_targets) | Set multiple files’ modification times to the same client timestamp. |
/// | [`truncate`](Self::truncate) | Shrink or extend a file to the requested length. |
/// | [`truncate_targets`](Self::truncate_targets) | Shrink or extend multiple files to the same length. |
/// | [`chmod`](Self::chmod) | Change the permissions of a path or open file. |
/// | [`chmod_targets`](Self::chmod_targets) | Apply the same permissions to multiple paths or open files. |
/// | [`chown`](Self::chown) | Change the owner, group, or both for a path or open file. |
/// | [`chown_targets`](Self::chown_targets) | Set the same owner, group, or both on multiple paths or open files. |
/// | [`set_attrs`](Self::set_attrs) | Apply several metadata changes to one path or open file. |
/// | [`set_attrs_targets`](Self::set_attrs_targets) | Apply the same metadata changes to several paths or open files. |
/// | [`set_attrs_batch`](Self::set_attrs_batch) | Apply individual metadata changes to multiple paths or handles. |
///
/// ## Work with links
///
/// Create hard or symbolic links, or read the target stored in a symlink.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`symlink`](Self::symlink) | Create one symbolic link to the supplied target. |
/// | [`symlinks`](Self::symlinks) | Create symbolic links from `(target, link)` pairs. |
/// | [`read_link`](Self::read_link) | Read the target stored in one symbolic link. |
/// | [`read_links`](Self::read_links) | Read symbolic link targets in input order. |
/// | [`hard_link`](Self::hard_link) | Create another name for an existing file. |
/// | [`hard_links`](Self::hard_links) | Create hard links from `(source, link)` pairs. |
///
/// ## Use handles and synchronize data
///
/// Borrow a standard I/O adapter or request durability for open files.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`std_io`](Self::std_io) | Borrow an open file for standard Rust I/O with an independent cursor. |
/// | [`sync_data`](Self::sync_data) | Synchronize one open file’s data. |
/// | [`sync_all`](Self::sync_all) | Synchronize one open file’s data and metadata. |
/// | [`sync_files`](Self::sync_files) | Synchronize multiple open files with the same sync mode. |
///
/// ## Filesystem information
///
/// Use these methods for capacity, free space, and limits of the containing filesystem.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`filesystem_stats`](Self::filesystem_stats) | Query the filesystem containing a path or open file. |
/// | [`filesystem_stats_targets`](Self::filesystem_stats_targets) | Query the filesystem for each path or open file in input order. |
///
/// # Batches and operation descriptors
///
/// Methods ending in `_batch` take individual operation descriptors.
///
/// | Task | Method | Descriptor |
/// | --- | --- | --- |
/// | Read ranges or whole files | [`Self::read_batch`] | [`ReadOp`](crate::api::ReadOp) |
/// | Write at offsets | [`Self::write_batch`] | [`WriteOp`](crate::api::WriteOp) |
/// | Open files with different flags | [`Self::open_batch`] | [`OpenOp`] |
/// | Create directories with different permissions | [`Self::create_dir_batch`] | [`CreateDirOp`] |
/// | Update metadata | [`Self::set_attrs_batch`] | [`SetAttrsOp`] |
///
/// A path slice has one element type. In a batch of pairs, the source and
/// destination types can differ. For an empty batch, specify the element
/// type explicitly, as in `let paths: &[&str] = &[];`.
///
/// ```no_run
/// use vfsi_core::{BatchResult, Vfsi, VfsiExt};
/// use std::path::Path;
///
/// fn rename(fs: &impl Vfsi) -> BatchResult<()> {
///     fs.rename_paths(&[("draft", Path::new("final"))])
/// }
/// ```
///
/// # Removal modes
///
/// Pass a [`RemoveMode`](crate::api::RemoveMode) to [`Self::remove_with_options`]
/// or [`Self::remove_paths_with_options`]. Use [`RemoveOptions`](crate::RemoveOptions)
/// to also control retries, batch size, or continuation within a root.
///
/// | One path | Several paths | Mode |
/// | --- | --- | --- |
/// | [`remove`](Self::remove) | [`remove_paths`](Self::remove_paths) | `Entry` for files, symlinks or empty directories |
/// | [`remove_file`](Self::remove_file) | `remove_paths_with_options` | `File` rejects directories |
/// | [`remove_dir`](Self::remove_dir) | `remove_paths_with_options` | `Directory` requires an empty directory |
/// | [`remove_tree`](Self::remove_tree) | [`remove_trees`](Self::remove_trees) | `Tree` removes each directory and its descendants |
/// | [`empty_tree`](Self::empty_tree) | [`empty_trees`](Self::empty_trees) | `Contents` keeps each directory root |
/// | [`remove_with_options`](Self::remove_with_options) | [`remove_paths_with_options`](Self::remove_paths_with_options) | `EntryOrTree` accepts mixed files, symlinks and directory trees |
///
/// POSIX enforces `File` and `Directory` at deletion. NFS checks the type before
/// removing the name, so a concurrent rename can change what gets removed.
/// Use [`Vfsi::vremove`] for per-path outcomes or [`Vfsi::vempty_trees`] for open directories.
pub trait VfsiExt: Vfsi {
    // Read file contents ----------------------------------------------------------
    // Choose bytes, UTF-8 text, or a mix of files and ranges.

    /// Read one complete file as bytes.
    ///
    /// The file must fit the client's read budget. Use [`Self::read_files`] for
    /// several small files or [`Self::stream`] for a large file.
    fn read(&self, path: impl AsRef<Path>) -> Result<Vec<u8>> {
        self.read_with_options(path, crate::api::ReadOptions::default())
    }

    /// Read one file as bytes with a custom size limit.
    fn read_with_options(
        &self,
        path: impl AsRef<Path>,
        options: crate::api::ReadOptions,
    ) -> Result<Vec<u8>> {
        let path = path.as_ref();
        single_path_result(self.read_files_with_options(&[path], options), "read", path)
    }

    /// Read multiple complete files as bytes in input order.
    ///
    /// The files share one read budget, 16 MiB by default. Use
    /// [`Self::read_files_with_options`] to change it for one call or
    /// [`Vfsi::vstream`] to process large files in chunks.
    ///
    /// If a file cannot be read in full, the call returns the first error in
    /// input order. Use [`Vfsi::vread`] to keep successful results alongside
    /// errors.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::BatchResult<()> {
    /// let contents = fs.read_files(&["/file-1", "/file-2"])?;
    /// for bytes in contents {
    ///     println!("{} bytes", bytes.len());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn read_files(&self, paths: &[impl AsRef<Path>]) -> BatchResult<Vec<Vec<u8>>> {
        self.read_files_with_options(paths, crate::api::ReadOptions::default())
    }

    /// Read multiple complete files under a shared byte budget.
    ///
    /// The limit applies to all files combined. The same error handling as
    /// [`Self::read_files`] applies if any file exceeds the remaining budget.
    ///
    /// ```no_run
    /// use std::num::NonZeroUsize;
    /// use vfsi_core::api::{Vfsi, VfsiExt, ReadOptions};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::BatchResult<()> {
    /// let limit = NonZeroUsize::new(1024 * 1024).unwrap();
    /// let options = ReadOptions::new().with_max_total_bytes(limit);
    /// let files = fs.read_files_with_options(&["/config", "/defaults"], options)?;
    /// # let _ = files;
    /// # Ok(())
    /// # }
    /// ```
    fn read_files_with_options(
        &self,
        paths: &[impl AsRef<Path>],
        options: crate::api::ReadOptions,
    ) -> BatchResult<Vec<Vec<u8>>> {
        reads::read_files(self, paths, options, |_, bytes| Ok(bytes))
    }

    /// Read one complete file as UTF-8 text.
    ///
    /// Invalid UTF-8 returns [`InvalidData`](std::io::ErrorKind::InvalidData).
    /// For several files, use [`Self::read_to_strings`].
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    /// let text = fs.read_to_string("/config")?;
    /// println!("{text}");
    /// # Ok(())
    /// # }
    /// ```
    fn read_to_string(&self, path: impl AsRef<Path>) -> Result<String> {
        self.read_to_string_with_options(path, crate::api::ReadOptions::default())
    }

    /// Read one UTF-8 file with a custom byte budget.
    ///
    /// [`ReadOptions::new`](crate::api::ReadOptions::new) inherits the client limit.
    /// For several files, use [`Self::read_to_strings_with_options`].
    ///
    /// ```no_run
    /// use std::num::NonZeroUsize;
    /// use vfsi_core::api::{ReadOptions, Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    /// let limit = NonZeroUsize::new(4096).unwrap();
    /// let options = ReadOptions::new().with_max_total_bytes(limit);
    /// let text = fs.read_to_string_with_options("/config", options)?;
    /// println!("{text}");
    /// # Ok(())
    /// # }
    /// ```
    fn read_to_string_with_options(
        &self,
        path: impl AsRef<Path>,
        options: crate::api::ReadOptions,
    ) -> Result<String> {
        let path = path.as_ref();
        let bytes = self.read_with_options(path, options)?;
        reads::decode_utf8(bytes, "read_to_string", path)
    }

    /// Read multiple complete files as UTF-8 text in input order.
    ///
    /// The files share the same byte budget as [`Self::read_files`]. The first
    /// read or decoding error in input order fails the batch. Invalid UTF-8
    /// returns [`InvalidData`](std::io::ErrorKind::InvalidData) with the file's
    /// index and path.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::BatchResult<()> {
    /// let configs = fs.read_to_strings(&["/defaults.toml", "/local.toml"])?;
    /// for config in configs {
    ///     println!("{config}");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn read_to_strings(&self, paths: &[impl AsRef<Path>]) -> BatchResult<Vec<String>> {
        self.read_to_strings_with_options(paths, crate::api::ReadOptions::default())
    }

    /// Read multiple UTF-8 files under a shared byte budget.
    ///
    /// The limit counts bytes across all files, including every byte of a
    /// multibyte character. Error handling matches [`Self::read_to_strings`].
    ///
    /// ```no_run
    /// use std::num::NonZeroUsize;
    /// use vfsi_core::api::{ReadOptions, Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::BatchResult<()> {
    /// let limit = NonZeroUsize::new(4096).unwrap();
    /// let options = ReadOptions::new().with_max_total_bytes(limit);
    /// let configs = fs.read_to_strings_with_options(&["/defaults", "/local"], options)?;
    /// # let _ = configs;
    /// # Ok(())
    /// # }
    /// ```
    fn read_to_strings_with_options(
        &self,
        paths: &[impl AsRef<Path>],
        options: crate::api::ReadOptions,
    ) -> BatchResult<Vec<String>> {
        reads::read_files(self, paths, options, |index, bytes| {
            reads::decode_utf8(bytes, "read_to_strings", &paths[index])
        })
    }

    /// Mix whole files, byte ranges, and reads into caller-provided buffers.
    ///
    /// Pass operations by value so each read can take exclusive access to
    /// its destination buffer. Arrays, vectors, and iterators are accepted.
    ///
    /// Results follow request order. Range reads can return fewer bytes than
    /// requested. If any read fails, the batch returns the first error in
    /// input order. Other requests can still have run. Use [`Vfsi::vread`] to
    /// inspect their results.
    fn read_batch<'a>(
        &self,
        ops: impl IntoIterator<Item = crate::api::ReadOp<'a, Self::File>>,
        options: crate::api::ReadOptions,
    ) -> BatchResult<Vec<crate::api::ReadOutput>> {
        reads::read_batch(self, ops, options, |_, read| Ok(read))
    }

    // Write and replace files -----------------------------------------------------
    // Use `write` for direct updates and `replace` for atomic publication.

    /// Create or truncate one file and write its contents directly.
    ///
    /// The parent directory must exist. The file is truncated when opened and
    /// closed after writing. An error can leave an empty or partially written
    /// file. Use an explicit handle for exclusive creation or to sync before
    /// closing. Use [`Self::write_files`] for several files or [`Self::replace`]
    /// to publish complete contents atomically.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    /// fs.write("/output", b"replacement contents")?;
    /// # Ok(())
    /// # }
    /// ```
    fn write(&self, path: impl AsRef<Path>, data: &[u8]) -> Result<()> {
        // Scalar open preserves backend-specific final-symlink resolution.
        // Always attempt close, but retain the write error if both fail.
        let file = open_one(
            self,
            OpenOp::for_positioned_io(
                path.as_ref(),
                crate::api::OpenFlags::WRITE
                    | crate::api::OpenFlags::CREATE
                    | crate::api::OpenFlags::TRUNCATE,
            ),
        )?;
        let writes = [crate::api::WriteOp::at(&file, 0, data)];
        let options = crate::api::WriteOptions::new().with_write_all(true);
        let result = scalar(collect_write_results(
            self.vwrite(writes.as_slice(), options),
            &writes,
            options,
            true,
        ));
        let close_result = file.close();
        result?;
        close_result
    }

    /// Write several files directly from `(path, contents)` pairs.
    ///
    /// Supply one `(path, contents)` pair per file.
    ///
    /// The client opens the files together, writes all the bytes, then closes
    /// the handles. Parent directories must exist. Existing files are truncated
    /// as soon as they open. Use [`Self::replace_files`] to publish each
    /// file only after all contents have been written.
    ///
    /// Each path must name a distinct file. Duplicate paths are rejected before
    /// opening any files. Different names can still refer to the same file
    /// through hard links or symlinks. For successive updates to the same file,
    /// call [`Self::write`] in the desired order.
    ///
    /// The batch is not atomic. An error can leave some files created, truncated,
    /// or partly written, even when another file caused the failure. Check the
    /// destinations before retrying. For durability, open the files explicitly
    /// and sync them before closing.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::BatchResult<()> {
    /// fs.write_files(&[
    ///     ("/file-1", b"hello".as_slice()),
    ///     ("/file-2", b"world".as_slice()),
    /// ])?;
    /// # Ok(())
    /// # }
    /// ```
    fn write_files(&self, entries: &[(impl AsRef<Path>, impl AsRef<[u8]>)]) -> BatchResult<()> {
        writes::write_files(self, entries)
    }

    /// Write byte ranges to open files and return results in request order.
    ///
    /// Pass an array, a vector, or a borrowed slice of [`WriteOp`](crate::api::WriteOp)
    /// values. Each operation borrows its file and payload.
    ///
    /// A successful write can be short unless `with_write_all(true)` is set.
    /// If a write fails, this reports the first error in input order and
    /// discards the other results. Later writes may already have taken effect.
    /// Use [`Vfsi::vwrite`] to inspect progress before retrying.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt, WriteOp, WriteOptions};
    /// # fn example<F: Vfsi>(fs: &F, file: &F::File) -> vfsi_core::BatchResult<()> {
    /// let ops = [WriteOp::at(file, 0, b"hello"), WriteOp::at(file, 5, b" world")];
    /// let options = WriteOptions::new().with_write_all(true);
    /// fs.write_batch(ops, options)?;
    /// # Ok(())
    /// # }
    /// ```
    fn write_batch<'a>(
        &self,
        ops: impl AsRef<[crate::api::WriteOp<'a, Self::File>]>,
        options: crate::api::WriteOptions,
    ) -> BatchResult<Vec<crate::api::WriteOutput>> {
        let ops = ops.as_ref();
        collect_write_results(self.vwrite(ops, options), ops, options, false)
    }

    /// Publish one file atomically by renaming a temporary file.
    ///
    /// Writes and closes a new file in the same directory, then renames it
    /// into place. Readers opening the destination see the old or new file.
    /// A missing destination is created. If the destination is a symlink,
    /// the rename replaces the link and leaves its target untouched.
    /// Other hard links and open handles still refer to the old file.
    ///
    /// The new file requests mode `0o600`. Existing metadata is not preserved.
    /// Use [`Self::replace_with_options`] to change permissions or sync the file.
    /// Atomic visibility does not guarantee crash durability. A lost rename
    /// reply can mean the destination changed even if the call returned an error.
    ///
    /// Concurrent writers use exclusive temporary files. The last successful
    /// rename wins. Use a stable parent directory where other processes cannot
    /// tamper with temporary entries. Cleanup after an error is best effort.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> std::io::Result<()> {
    /// fs.replace("/config.toml", b"enabled = true")?;
    /// # Ok(())
    /// # }
    /// ```
    fn replace(&self, path: impl AsRef<Path>, data: &[u8]) -> Result<()> {
        self.replace_with_options(path, data, super::ReplaceOptions::new())
    }

    /// Replace one file atomically with custom permissions, sync, and overwrite settings.
    ///
    /// See [`Self::replace`] for the publication and cleanup guarantees.
    fn replace_with_options(
        &self,
        path: impl AsRef<Path>,
        data: &[u8],
        options: super::ReplaceOptions,
    ) -> Result<()> {
        scalar(self.replace_files_with_options(&[(path, data)], options))
    }

    /// Publish multiple files with a separate atomic rename for each.
    ///
    /// Pass one `(path, contents)` pair per file.
    ///
    /// Each pair follows [`Self::replace`]. Use distinct destinations in
    /// existing directories. All writes and closes finish before renames
    /// begin. Each rename is atomic, but a failure can leave some destinations
    /// updated. A lost reply can leave the result uncertain.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::BatchResult<()> {
    /// fs.replace_files(&[("/a", b"one"), ("/b", b"two")])?;
    /// # Ok(())
    /// # }
    /// ```
    fn replace_files(&self, entries: &[(impl AsRef<Path>, impl AsRef<[u8]>)]) -> BatchResult<()> {
        self.replace_files_with_options(entries, super::ReplaceOptions::new())
    }

    /// Share permissions, sync, and overwrite settings across file replacements.
    ///
    /// See [`Self::replace_files`] for batch behavior on failure.
    ///
    /// Concurrent writers use exclusively created temporary files. With
    /// overwrite enabled the last successful rename wins. Use stable parent
    /// directories where other actors cannot move or replace temporary entries.
    /// Cleanup is best effort. A crash or ambiguous failure can leave temporary files.
    fn replace_files_with_options(
        &self,
        entries: &[(impl AsRef<Path>, impl AsRef<[u8]>)],
        options: super::ReplaceOptions,
    ) -> BatchResult<()> {
        super::replace::replace_files(self, entries, options)
    }

    // File attributes --------------------------------------------------------------
    // Use `attrs` for the target of a symlink and `attrs_nofollow` for the link itself.

    /// Read file attributes like `stat(2)` for a path or `fstat(2)` for an open file.
    ///
    /// Paths follow the final symlink. Use [`Self::attrs_nofollow`] to inspect
    /// the link itself. To query a file after a rename, pass its open handle
    /// with [`crate::api::Target::file`]. Missing fields return `None`.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    /// let attrs = fs.attrs("/file-1")?;
    /// println!("{:?} bytes; directory={}", attrs.len(), attrs.is_dir());
    /// # Ok(())
    /// # }
    /// ```
    #[doc(alias = "stat", alias = "fstat")]
    fn attrs(&self, path: impl AsTarget<Self::File>) -> Result<Attrs> {
        attrs_query(self, path, crate::api::AttrsOptions::new(), "attrs")
    }

    /// Read attributes without following the final symlink, like `lstat(2)`.
    ///
    /// A dangling symlink returns the link's own attributes. Other files and
    /// directories behave as with [`Self::attrs`]. Ancestor components can still
    /// follow symlinks.
    ///
    /// To select specific fields, use [`Self::attrs_with_options`] with
    /// [`AttrsOptions::nofollow`](crate::api::AttrsOptions::nofollow).
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    /// let attrs = fs.attrs_nofollow("/link-or-file")?;
    /// println!("symlink={}", attrs.is_symlink());
    /// # Ok(())
    /// # }
    /// ```
    #[doc(alias = "lstat")]
    fn attrs_nofollow(&self, path: impl AsRef<Path>) -> Result<Attrs> {
        attrs_query(
            self,
            path,
            crate::api::AttrsOptions::nofollow(crate::api::Attributes::stat()),
            "attrs_nofollow",
        )
    }

    /// Read standard metadata for multiple paths without following final symlinks.
    ///
    /// For custom fields, pass [`AttrsOptions::nofollow`](crate::api::AttrsOptions::nofollow)
    /// to [`Self::attrs_targets_with_options`].
    fn attrs_nofollow_paths(&self, paths: &[impl AsRef<Path>]) -> BatchResult<Vec<Attrs>> {
        self.attrs_targets_with_options(
            paths,
            crate::api::AttrsOptions::nofollow(crate::api::Attributes::stat()),
        )
    }

    /// Select metadata fields and symlink handling for one target.
    ///
    /// Pass an `Attributes` mask directly to follow the final symlink, or
    /// `AttrsOptions` to control symlink handling and required fields.
    /// The backend may also request type and size. Optional fields can be
    /// absent, so check their `Option` values or use [`Attrs::require`].
    /// Use [`Self::attrs_targets_with_options`] for several paths or handles.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Attributes, AttrsOptions, Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    /// let fields = Attributes::MODE | Attributes::BLOCKS;
    /// let attrs = fs.attrs_with_options("/file-1", fields)?;
    /// let link = fs.attrs_with_options("/link", AttrsOptions::nofollow(fields))?;
    /// # let _ = link;
    /// if let Some(blocks) = attrs.blocks() {
    ///     println!("allocated blocks: {blocks}");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn attrs_with_options(
        &self,
        path: impl AsTarget<Self::File>,
        options: impl Into<crate::api::AttrsOptions>,
    ) -> Result<Attrs> {
        attrs_query(self, path, options.into(), "attrs_with_options")
    }

    /// Read standard metadata for multiple paths or open files.
    ///
    /// Use [`Self::attrs_targets_with_options`] to select fields or symlink behavior.
    fn attrs_targets(&self, targets: &[impl AsTarget<Self::File>]) -> BatchResult<Vec<Attrs>> {
        self.attrs_targets_with_options(targets, crate::api::AttrsOptions::new())
    }

    /// Select metadata fields and symlink handling for multiple targets.
    ///
    /// Pass an `Attributes` mask to follow final symlinks or `AttrsOptions` for
    /// custom behavior. Use [`super::Target`] to mix paths and handles.
    /// This returns the first error in input
    /// order and discards the other outcomes. Use [`Vfsi::vgetattrs`] to keep each result.
    fn attrs_targets_with_options(
        &self,
        targets: &[impl AsTarget<Self::File>],
        options: impl Into<crate::api::AttrsOptions>,
    ) -> BatchResult<Vec<Attrs>> {
        let options = options.into();
        let required = options.required_fields();
        crate::internal::collect_checked(
            self.vgetattrs(targets, options),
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

    /// Collect the immediate children of one directory.
    ///
    /// The listing must fit the client's entry and path-byte limits. Use
    /// [`Self::list_dirs`] for multiple directories or [`Self::walk_pages`]
    /// to process large listings a page at a time.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    /// for entry in fs.list("/input")? {
    ///     println!("{}", entry.path().display());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn list(&self, path: impl AsRef<Path>) -> Result<Vec<crate::api::DirEntry>> {
        self.list_with_options(path, crate::api::ListDirOptions::new())
    }

    /// List one directory with selected metadata and custom limits.
    ///
    /// This always lists immediate children. Use [`Self::tree_with_options`]
    /// to include descendants or [`Self::list_dirs_with_options`] to share
    /// a budget across several shallow listings.
    ///
    /// ```no_run
    /// use vfsi_core::api::{ListDirOptions, Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    /// let options = ListDirOptions::new().with_max_entries(100);
    /// let entries = fs.list_with_options("/input", options)?;
    /// println!("{} entries", entries.len());
    /// # Ok(())
    /// # }
    /// ```
    fn list_with_options(
        &self,
        path: impl AsRef<Path>,
        options: impl Into<crate::api::ListDirOptions>,
    ) -> Result<Vec<crate::api::DirEntry>> {
        let options = options.into();
        let path = path.as_ref();
        Ok(single_path_result(collect_shallow(self, &[path], options), "list", path)?.entries)
    }

    /// Collect one shallow listing per directory in input order.
    ///
    /// The entry and path-byte limits apply across all input directories.
    ///
    /// Entry order is backend-defined. Entries include metadata, avoiding a
    /// separate stat per child. The default policy comes from this client's limits.
    /// Use [`list_dirs_with_options`](VfsiExt::list_dirs_with_options) to select
    /// attributes, or a visitor instead of collecting large listings.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::BatchResult<()> {
    /// for listing in fs.list_dirs(&["/input", "/output"])? {
    ///     for entry in listing.entries {
    ///         let size = entry.attrs().len();
    ///         println!("{}: {size:?} bytes", entry.path().display());
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn list_dirs(&self, paths: &[impl AsRef<Path>]) -> BatchResult<Vec<DirectoryListing>> {
        self.list_dirs_with_options(paths, crate::api::ListDirOptions::new())
    }

    /// List several directories with selected metadata and shared limits.
    ///
    /// Each input produces one shallow listing, even with recursive options. All directories share the entry and
    /// path-byte limits. Use [`Self::tree_dirs`] for recursive groups or
    /// [`Self::list_dirs_each`] for per-directory results on failure.
    fn list_dirs_with_options(
        &self,
        paths: &[impl AsRef<Path>],
        options: impl Into<crate::api::ListDirOptions>,
    ) -> BatchResult<Vec<DirectoryListing>> {
        let options = options.into();
        collect_shallow(self, paths, options)
    }

    /// Keep a shallow listing or error for each directory.
    ///
    /// A single batched visit shares the entry and path budgets across roots.
    /// Duplicate paths keep separate slots. A failed root loses its partial
    /// pages while successful siblings keep theirs. No request is retried.
    /// This always lists immediate children. Use
    /// [`Self::tree_dirs`] for trees.
    /// Missing required fields fail the affected root before delivery.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Attributes, ListDirOptions, Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    /// let paths = ["/input", "/output"];
    /// let options = ListDirOptions::new().with_fields(Attributes::MODE);
    /// for (path, result) in paths.iter().zip(fs.list_dirs_each(&paths, options)?) {
    ///     match result {
    ///         Ok(listing) => println!("{path}: {} entries", listing.entries.len()),
    ///         Err(error) => eprintln!("{path} failed with {error}"),
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn list_dirs_each(
        &self,
        paths: &[impl AsRef<Path>],
        options: impl Into<crate::api::ListDirOptions>,
    ) -> crate::VecResult<DirectoryListing> {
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
    /// use vfsi_core::api::{Attributes, ListDirOptions, Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> std::io::Result<()> {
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
    ) -> Result<crate::api::CursorListing> {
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
    ) -> Result<(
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
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    /// for dir in fs.tree("/project")? {
    ///     println!("{}: {} entries", dir.path.display(), dir.entries.len());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn tree(&self, path: impl AsRef<Path>) -> Result<Vec<DirectoryListing>> {
        self.tree_with_options(path, crate::api::ListDirOptions::new())
    }

    /// Collect one tree with selected metadata and custom traversal limits.
    ///
    /// Recursion is always enabled. Use the options to limit the depth or
    /// select the metadata to fetch for each entry.
    /// The traversal never follows symlinks found among the entries.
    fn tree_with_options(
        &self,
        path: impl AsRef<Path>,
        options: impl Into<crate::api::ListDirOptions>,
    ) -> Result<Vec<DirectoryListing>> {
        let options = options.into();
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
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::BatchResult<()> {
    /// let roots = ["/src", "/docs"];
    /// for (root, tree) in roots.iter().zip(fs.tree_dirs(&roots)?) {
    ///     println!("{root}: {} directories", tree.len());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn tree_dirs(&self, paths: &[impl AsRef<Path>]) -> BatchResult<Vec<Vec<DirectoryListing>>> {
        self.tree_dirs_with_options(paths, crate::api::ListDirOptions::new())
    }

    /// Collect several trees with selected metadata and shared traversal limits.
    ///
    /// Recursion is always enabled. The entry and path-byte limits apply across
    /// all roots. The depth limit applies from each root. If any root fails,
    /// the call returns the first error in input order.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt, Attributes, ListDirOptions};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::BatchResult<()> {
    /// let options = ListDirOptions::new()
    ///     .with_fields(Attributes::MODE)
    ///     .with_max_entries(10_000)
    ///     .with_max_path_bytes(1024 * 1024);
    /// let trees = fs.tree_dirs_with_options(&["/input", "/output"], options)?;
    /// for tree in trees {
    ///     for listing in tree {
    ///         let count = listing.entries.len();
    ///         println!("{}: {count} entries", listing.path.display());
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn tree_dirs_with_options(
        &self,
        paths: &[impl AsRef<Path>],
        options: impl Into<crate::api::ListDirOptions>,
    ) -> BatchResult<Vec<Vec<DirectoryListing>>> {
        let options = options.into();
        let mut trees: Vec<Vec<DirectoryListing>> = (0..paths.len()).map(|_| Vec::new()).collect();
        listings::collect_trees(self, paths, options, &mut trees)?;
        Ok(trees)
    }

    /// Visit entries or traversal events under one root, optionally recursively.
    ///
    /// For independent roots and owned pages, prefer [`Vfsi::vlistdirs`].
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
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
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
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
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
        visitor: impl FnMut(&crate::api::WalkEvent) -> Result<crate::api::WalkControl>,
    ) -> Result<crate::api::TraversalCompletion> {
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
        visitor: impl FnMut(&crate::api::WalkEvent) -> Result<crate::api::WalkControl>,
    ) -> Result<crate::api::TraversalCompletion> {
        super::listdir::buffered(
            self,
            root.as_ref(),
            options.into(),
            Some(&mut order),
            visitor,
            |_, _, error| Err(error),
        )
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
    /// Root metadata failures, transport/invalid replies, quota failures, and
    /// visitor errors remain terminal. The default walk method still fails on
    /// the first error. This workflow buffers bounded directories for recovery.
    fn walk_with_errors(
        &self,
        root: impl AsRef<Path>,
        options: impl Into<crate::api::WalkOptions>,
        visitor: impl FnMut(&crate::api::WalkEvent) -> Result<crate::api::WalkControl>,
        on_error: impl FnMut(&Path, usize, Error) -> Result<std::ops::ControlFlow<()>>,
    ) -> Result<crate::api::TraversalCompletion> {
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
        mut callback: impl FnMut(usize, &crate::api::DirEntry) -> Result<std::ops::ControlFlow<()>>,
    ) -> BatchResult<Vec<crate::api::TraversalCompletion>> {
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
    /// Use [`Vfsi::vlistdirs`] to keep each root's outcome.
    fn walk_pages<C: Into<crate::api::ListDirControl>>(
        &self,
        paths: &[impl AsRef<Path>],
        options: impl Into<crate::api::ListDirOptions>,
        callback: impl FnMut(usize, DirectoryListing) -> Result<C>,
    ) -> BatchResult<Vec<crate::api::TraversalCompletion>> {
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
    /// those excluded by `descend`. Use [`Vfsi::vlistdirs`] to batch independent
    /// directories when you already know which ones to visit. After delivery
    /// begins, switching backends and retrying can repeat callback effects.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Attributes, ListDirOptions, Result, Vfsi, VfsiExt, WalkControl};
    /// # fn example(fs: &impl Vfsi) -> Result<()> {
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
        visitor: impl FnMut(DirectoryListing, usize) -> Result<crate::api::WalkControl>,
    ) -> Result<crate::api::TraversalCompletion> {
        let options = options.into();
        traversal::walk_ordered(self, root, options, order, descend, visitor)
    }

    // Open and close files --------------------------------------------------------
    // Use `open` for reading and `create` to start writing an empty file.

    /// Open an existing file for reading.
    ///
    /// Use [`Self::std_io`] for a cursor or [`Vfsi::vread`] to read at explicit
    /// offsets. Use [`Self::open_with_options`] for other access modes and
    /// [`Self::open_batch`] to open several files together.
    ///
    /// ```no_run
    /// use vfsi_core::api::{FileHandle, ReadOp, Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::BatchResult<()> {
    /// let file = fs.open("/config").map_err(vfsi_core::IndexedError::unattributed)?;
    /// let mut header = [0_u8; 128];
    /// let reads = [ReadOp::into(&file, 0, &mut header)];
    /// let result = fs.read_batch(reads, Default::default());
    /// let close = file.close().map_err(vfsi_core::IndexedError::unattributed);
    /// let bytes = result?[0].bytes_read();
    /// close?;
    /// println!("read {bytes} bytes");
    /// # Ok(())
    /// # }
    /// ```
    fn open(&self, path: impl AsRef<Path>) -> Result<Self::File> {
        self.open_with_options(path, OpenOptions::new().with_read(true))
    }

    /// Open one file with explicit flags and creation permissions.
    ///
    /// Use [`Self::open_files_with_options`] to reuse these settings across paths.
    ///
    /// ```no_run
    /// use vfsi_core::api::{FileHandle, OpenOptions, Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> std::io::Result<()> {
    /// let options = OpenOptions::new()
    ///     .with_write(true)
    ///     .with_create_new(true)
    ///     .with_mode(0o600);
    /// let file = fs.open_with_options("/new-file", options)?;
    /// file.close()?;
    /// # Ok(())
    /// # }
    /// ```
    fn open_with_options(
        &self,
        path: impl AsRef<Path>,
        options: OpenOptions,
    ) -> Result<Self::File> {
        open_one(self, options.request(path.as_ref()))
    }

    /// Open existing files for reading and return handles in input order.
    ///
    /// Use [`Self::open_files_with_options`] for shared flags or
    /// [`Self::open_batch`] for different flags per file.
    /// Uses one [`Vfsi::vopen`] call. See [`Self::open_batch`] for error handling.
    fn open_files(&self, paths: &[impl AsRef<Path>]) -> BatchResult<Vec<Self::File>> {
        self.open_files_with_options(paths, OpenOptions::new().with_read(true))
    }

    /// Open several files with the same flags and creation permissions.
    ///
    /// This submits one [`Vfsi::vopen`] vector. If any open fails, the client
    /// attempts to close successful opens. Files may already have been created
    /// or truncated. For different flags per file, use [`Self::open_batch`].
    ///
    /// ```no_run
    /// use vfsi_core::api::{OpenOptions, Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::BatchResult<()> {
    /// let options = OpenOptions::new().with_read(true).with_write(true);
    /// let files = fs.open_files_with_options(&["/a", "/b"], options)?;
    /// fs.close_files(files)?;
    /// # Ok(())
    /// # }
    /// ```
    fn open_files_with_options(
        &self,
        paths: &[impl AsRef<Path>],
        options: OpenOptions,
    ) -> BatchResult<Vec<Self::File>> {
        let requests = Scratch::new(paths.len(), |i| options.request(paths[i].as_ref()));
        self.open_batch(requests.as_slice())
    }

    /// Open files with individual flags and permissions for each request.
    ///
    /// If any open fails, this reports the first error in input order and
    /// attempts to close every file that opened successfully. Dropping the
    /// handles takes care of any remaining cleanup on a best-effort basis.
    ///
    /// Files already created or truncated stay that way. Use [`Vfsi::vopen`]
    /// to keep each handle or error and decide how to proceed.
    fn open_batch(&self, ops: &[OpenOp]) -> BatchResult<Vec<Self::File>> {
        let outcomes = self.vopen(ops).map_err(crate::IndexedError::unattributed)?;
        let bad_count = outcomes.len() != ops.len();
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
            let _ = self.vclose(&mut files);
        }
        Err(primary)
    }

    /// Open one file for writing, creating or truncating it.
    ///
    /// The parent directory must exist. Opening the file immediately discards
    /// its old contents. To fail if the path already exists, use
    /// [`Self::open_with_options`] with `WRITE | CREATE_NEW`.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt, FileHandle, WriteOp, WriteOptions};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::BatchResult<()> {
    /// let file = fs.create("/output")
    ///     .map_err(vfsi_core::IndexedError::unattributed)?;
    /// let writes = [WriteOp::at(&file, 0, b"complete contents")];
    /// let options = WriteOptions::new().with_write_all(true);
    /// let result = fs.write_batch(writes, options);
    /// let close = file.close().map_err(vfsi_core::IndexedError::unattributed);
    /// result?;
    /// close?;
    /// # Ok(())
    /// # }
    /// ```
    fn create(&self, path: impl AsRef<Path>) -> Result<Self::File> {
        self.open_with_options(path, OpenOptions::create_or_truncate())
    }

    /// Open several files for writing, creating or truncating each.
    ///
    /// Parents must exist. If an open fails, other files may already have
    /// been created or truncated. Use [`Self::write_files`] for complete contents.
    fn create_files(&self, paths: &[impl AsRef<Path>]) -> BatchResult<Vec<Self::File>> {
        self.open_files_with_options(paths, OpenOptions::create_or_truncate())
    }

    /// Close multiple files, borrowing or consuming their handles.
    ///
    /// Pass `&mut files` to keep failed handles available for cleanup or
    /// `files` to consume them and let drop attempt any remaining cleanup.
    /// Returns the first error in input order. Use [`Vfsi::vclose`] for
    /// per-file outcomes. Sync writes before closing if durability matters.
    /// When passing an iterator's results directly, use `collect::<Vec<_>>()`.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::BatchResult<()> {
    /// let files = fs.open_files(&["/config", "/manifest"])?;
    /// fs.close_files(files)?; // Report close errors.
    /// # Ok(())
    /// # }
    /// ```
    fn close_files(&self, mut files: impl AsMut<[Self::File]>) -> BatchResult<()> {
        let files = files.as_mut();
        crate::internal::collect_unit(self.vclose(files), files.len())
    }

    // Stream file contents --------------------------------------------------------
    // Process large files in bounded chunks without buffering entire files.

    /// Stream one file with the client’s default chunk size.
    ///
    /// The callback runs outside the backend lock. Return `Ok(ControlFlow::Break(()))`
    /// to stop after a chunk and get the next byte offset. Use
    /// [`Self::stream_with_options`] to set a chunk size for this call.
    /// Use [`Self::stream_files`] for several paths or [`Vfsi::vstream`] to
    /// inspect per-file progress on failure.
    ///
    /// ```no_run
    /// use std::ops::ControlFlow;
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    /// fs.stream("/large", |offset, bytes| {
    ///     println!("{} bytes at {offset}", bytes.len());
    ///     Ok(ControlFlow::Continue(()))
    /// })?;
    /// # Ok(())
    /// # }
    /// ```
    fn stream(
        &self,
        path: impl AsRef<Path>,
        callback: impl FnMut(u64, &[u8]) -> Result<std::ops::ControlFlow<()>>,
    ) -> Result<crate::api::StreamCompletion> {
        self.stream_with_options(path, self.limits().stream_options(), callback)
    }

    /// Stream one file with a custom maximum chunk size.
    ///
    /// The callback runs outside the backend lock. Returning `Ok(ControlFlow::Break(()))`
    /// stops after the current chunk and reports the next offset. Errors retain
    /// the underlying cause, including a callback's diagnostic index. Use
    /// [`Vfsi::vstream`] to also retain delivery progress on failure.
    /// Chunks are never replayed and reads do not provide a snapshot.
    ///
    /// The callback borrows each chunk only for its invocation. Consume it
    /// without collecting chunks to keep memory bounded. `chunk_size` is a
    /// maximum; negotiated protocol limits and short reads can produce smaller
    /// chunks. The internally opened file is closed on completion, stopping,
    /// callback error, or read failure. Stopping successfully does not mean EOF.
    /// This simple stream does not promise RTT-hiding parallelism; direct NFS
    /// applications can use `NfsBuilder::connect_read_pool` for pipelined reads.
    ///
    /// ```no_run
    /// use std::num::NonZeroUsize;
    /// use std::ops::ControlFlow;
    /// use vfsi_core::api::{Vfsi, VfsiExt, StreamOptions, StreamCompletion};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    /// let size = NonZeroUsize::new(256 * 1024).unwrap();
    /// let options = StreamOptions::new().with_chunk_size(size);
    /// let completion = fs.stream_with_options("/large", options, |_, chunk| {
    ///     println!("first chunk: {} bytes", chunk.len());
    ///     Ok(ControlFlow::Break(()))
    /// })?;
    ///
    /// if let StreamCompletion::Stopped { next_offset } = completion {
    ///     println!("stopped at {next_offset}");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn stream_with_options(
        &self,
        path: impl AsRef<Path>,
        options: crate::api::StreamOptions,
        callback: impl FnMut(u64, &[u8]) -> Result<std::ops::ControlFlow<()>>,
    ) -> Result<crate::api::StreamCompletion> {
        let path = path.as_ref();
        let mut callback = callback;
        // A visitor error belongs to the visitor, including its path and operation.
        single_completion(
            self.stream_files_with_options(&[path], options, |_, offset, data| {
                callback(offset, data)
            }),
            "stream",
        )
    }

    /// Stream multiple files with the client’s default chunk size.
    ///
    /// The callback receives the input index, byte offset, and a borrowed chunk.
    /// Return `Ok(ControlFlow::Break(()))` to stop delivery for all files.
    /// On success, completions follow input order. If any file fails, the call
    /// returns the first error in input order after the batch finishes.
    ///
    /// Use [`Self::stream_files_with_options`] to set a chunk size for one
    /// call, or [`Vfsi::vstream`] to keep each file's outcome on failure.
    ///
    /// ```no_run
    /// use std::ops::ControlFlow;
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::BatchResult<()> {
    /// let paths = ["/images", "/labels"];
    /// fs.stream_files(&paths, |index, offset, chunk| {
    ///     println!("{} at {offset}: {} bytes", paths[index], chunk.len());
    ///     Ok(ControlFlow::Continue(()))
    /// })?;
    /// # Ok(())
    /// # }
    /// ```
    fn stream_files(
        &self,
        paths: &[impl AsRef<Path>],
        callback: impl FnMut(usize, u64, &[u8]) -> Result<std::ops::ControlFlow<()>>,
    ) -> BatchResult<Vec<crate::api::StreamCompletion>> {
        self.stream_files_with_options(paths, self.limits().stream_options(), callback)
    }

    /// Stream multiple files with the same maximum chunk size.
    ///
    /// Like [`Self::stream_files`], this returns completions in input order
    /// or one indexed error. Callbacks are never replayed. Returning
    /// `Ok(ControlFlow::Break(()))` stops delivery for the whole batch.
    fn stream_files_with_options(
        &self,
        paths: &[impl AsRef<Path>],
        options: crate::api::StreamOptions,
        callback: impl FnMut(usize, u64, &[u8]) -> Result<std::ops::ControlFlow<()>>,
    ) -> BatchResult<Vec<crate::api::StreamCompletion>> {
        streaming::stream_files_with_options(self, paths, options, callback)
    }

    // Create directories ----------------------------------------------------------
    // Use `create_dir_all` for missing parents and `create_dirs` for independent paths.

    /// Create one directory under an existing parent.
    ///
    /// An existing entry is an error, even if it is a directory. Use
    /// [`Self::create_dir_all`] to create missing parents or [`Vfsi::vmkdir`]
    /// to create several independent directories.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    /// fs.create_dir("/fresh-directory")?;
    /// # Ok(())
    /// # }
    /// ```
    fn create_dir(&self, path: impl AsRef<Path>) -> Result<()> {
        self.create_dir_with_mode(path, 0o777)
    }

    /// Create one directory with explicit Unix permission bits.
    fn create_dir_with_mode(&self, path: impl AsRef<Path>, mode: u32) -> Result<()> {
        scalar(self.create_dir_batch(&[CreateDirOp::new(path, mode)]))
    }

    /// Create multiple independent directories with default permissions.
    ///
    /// Each parent must already exist. Use [`Self::create_dir_batch`] for per-path modes.
    fn create_dirs(&self, paths: &[impl AsRef<Path>]) -> BatchResult<()> {
        let requests = Scratch::new(paths.len(), |i| CreateDirOp::new(&paths[i], 0o777));
        self.create_dir_batch(requests.as_slice())
    }

    /// Create independent directories with a separate mode for each.
    ///
    /// This calls [`Vfsi::vmkdir`] once and returns the first error in input order. Later
    /// directories may already exist after a failure. There is no retry or rollback.
    fn create_dir_batch(&self, ops: &[CreateDirOp<impl AsRef<Path>>]) -> BatchResult<()> {
        crate::internal::collect_unit(self.vmkdir(ops), ops.len())
    }

    /// Create a directory and any missing parents.
    ///
    /// Existing directories are accepted. A non-directory component causes
    /// an error. The operation can leave some directories created if it fails,
    /// and concurrent changes to ancestor paths can affect the result.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    /// fs.create_dir_all("/workspace/results/2026")?;
    /// # Ok(())
    /// # }
    /// ```
    fn create_dir_all(&self, path: impl AsRef<Path>) -> Result<()> {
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

    /// Copy one file, following source symlinks.
    ///
    /// The backend uses server-side copy when supported.
    ///
    /// The backend determines how the destination is created or replaced.
    /// An error can leave a partial destination. Metadata, sparse layout, and
    /// durability are not guaranteed. Use [`Self::copy_files`] for several file pairs.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    /// fs.copy("/source", "/destination")?;
    /// # Ok(())
    /// # }
    /// ```
    fn copy(&self, source: impl AsRef<Path>, destination: impl AsRef<Path>) -> Result<()> {
        self.copy_with_options(source, destination, CopyOptions::default())
    }

    /// Copy one file and choose whether to follow source symlinks.
    ///
    /// Use [`Self::copy_files_with_options`] when submitting multiple pairs.
    fn copy_with_options(
        &self,
        source: impl AsRef<Path>,
        destination: impl AsRef<Path>,
        options: CopyOptions,
    ) -> Result<()> {
        scalar(self.copy_files_with_options(&[(source, destination)], options))
    }

    /// Copy multiple file pairs, following source symlinks.
    ///
    /// Supply one `(source, destination)` pair per file.
    ///
    /// Follows source symlinks and does not recurse into directories.
    /// Use [`Self::copy_files_with_options`] to preserve symlinks.
    ///
    /// Returns the first error in input order. Other pairs may have succeeded,
    /// including pairs after the failed one. Use [`Vfsi::vcopy`] to keep each outcome.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::BatchResult<()> {
    /// fs.copy_files(&[("/in/a", "/out/a"), ("/in/b", "/out/b")])?;
    /// # Ok(())
    /// # }
    /// ```
    fn copy_files(&self, pairs: &[(impl AsRef<Path>, impl AsRef<Path>)]) -> BatchResult<()> {
        self.copy_files_with_options(pairs, CopyOptions::default())
    }

    /// Copy file pairs with a shared source symlink policy.
    ///
    /// Like [`Self::copy_files`], this reports the first error in input order.
    /// Other pairs may have succeeded, so retrying the whole batch can repeat writes.
    fn copy_files_with_options(
        &self,
        pairs: &[(impl AsRef<Path>, impl AsRef<Path>)],
        options: CopyOptions,
    ) -> BatchResult<()> {
        crate::internal::collect_unit(self.vcopy(pairs, options), pairs.len())
    }

    /// Move one entry using the default replacement rules.
    ///
    /// Replacement follows the backend's rules. A cross-filesystem move can
    /// fail without a copy fallback. Use [`Self::rename_paths`] for several pairs
    /// or [`Self::rename_paths_with_options`] to choose the replacement policy.
    /// Success does not guarantee that directory changes are durable.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    /// fs.rename("/old-name", "/new-name")?;
    /// # Ok(())
    /// # }
    /// ```
    fn rename(&self, source: impl AsRef<Path>, destination: impl AsRef<Path>) -> Result<()> {
        self.rename_with_options(source, destination, crate::api::RenameMode::Replace)
    }

    /// Move one entry with explicit replacement or exchange rules.
    ///
    /// Use [`RenameMode::NoReplace`](crate::api::RenameMode::NoReplace) to
    /// fail if the destination exists. Unsupported modes return an error.
    fn rename_with_options(
        &self,
        source: impl AsRef<Path>,
        destination: impl AsRef<Path>,
        mode: crate::api::RenameMode,
    ) -> Result<()> {
        scalar(self.rename_paths_with_options(&[(source, destination)], mode))
    }

    /// Move multiple entries using the default replacement rules.
    ///
    /// Each `(source, destination)` pair follows the rules of [`Self::rename`].
    ///
    /// Returns the first error in input order. Other renames may have succeeded.
    /// Use [`Vfsi::vrename`] to keep each outcome.
    fn rename_paths(&self, pairs: &[(impl AsRef<Path>, impl AsRef<Path>)]) -> BatchResult<()> {
        self.rename_paths_with_options(pairs, crate::api::RenameMode::Replace)
    }

    /// Choose replacement, no replacement, or exchange for multiple renames.
    ///
    /// The selected [`RenameMode`](crate::api::RenameMode) applies to every pair.
    ///
    /// Like [`Self::rename_paths`], this returns the first error in input order.
    /// The batch is not atomic. Other pairs may have succeeded.
    fn rename_paths_with_options(
        &self,
        pairs: &[(impl AsRef<Path>, impl AsRef<Path>)],
        options: crate::api::RenameMode,
    ) -> BatchResult<()> {
        crate::internal::collect_unit(self.vrename(pairs, options), pairs.len())
    }

    // Remove files and directories ------------------------------------------------
    // Choose between removing an entry, a whole tree, or just its contents.

    /// Remove one file, symlink, or empty directory.
    ///
    /// This submits one [`RemoveMode::Entry`](crate::api::RemoveMode::Entry)
    /// operation without a separate metadata request. Removing a symlink
    /// leaves its target intact. A missing path or nonempty directory is an error.
    ///
    /// Use [`Self::remove_file`] to reject directories, [`Self::remove_dir`]
    /// to require a directory, or [`Self::remove_tree`] to remove a directory
    /// and its descendants.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    /// fs.remove("/scratch/finished")?;
    /// # Ok(())
    /// # }
    /// ```
    fn remove(&self, path: impl AsRef<Path>) -> Result<()> {
        self.remove_with_options(path, crate::api::RemoveMode::Entry)
    }

    /// Remove one path with a chosen mode or a custom error and retry policy.
    ///
    /// `Tree` requires a directory. `EntryOrTree` also accepts a file or
    /// symlink, removing the link itself. A failure can leave partial changes.
    ///
    /// ```no_run
    /// use vfsi_core::api::{RemoveMode, Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> std::io::Result<()> {
    /// fs.remove_with_options("scratch", RemoveMode::EntryOrTree)?;
    /// # Ok(())
    /// # }
    /// ```
    fn remove_with_options(
        &self,
        path: impl AsRef<Path>,
        options: impl Into<crate::RemoveOptions>,
    ) -> Result<()> {
        scalar(self.remove_paths_with_options(&[path], options))
    }

    /// Remove a non-directory entry, including a symlink.
    ///
    /// A missing path is an error. For directories, use [`Self::remove_dir`]
    /// or [`Self::remove_tree`]. For mixed batches, [`Self::remove_paths_with_options`]
    /// with `RemoveMode::Entry` also accepts empty directories.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt, ErrorKind};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    /// match fs.remove_file("/temporary-file") {
    ///     Ok(()) => (),
    ///     Err(error) if error.kind() == ErrorKind::NotFound => (),
    ///     Err(error) => return Err(error),
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn remove_file(&self, path: impl AsRef<Path>) -> Result<()> {
        self.remove_with_options(path, crate::api::RemoveMode::File)
    }

    /// Remove one empty directory, rejecting symlinks.
    ///
    /// A nonempty directory causes an error. Use [`Self::empty_tree`]
    /// to empty it or [`Self::remove_tree`] to remove the whole tree.
    /// A symlink to a directory is rejected. Use [`Self::remove_file`] to
    /// remove the link itself.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    /// fs.remove_dir("/empty-temporary-directory")?;
    /// # Ok(())
    /// # }
    /// ```
    fn remove_dir(&self, path: impl AsRef<Path>) -> Result<()> {
        self.remove_with_options(path, crate::api::RemoveMode::Directory)
    }

    /// Remove multiple entries without descending into directories.
    ///
    /// Returns the first error in input order. Other inputs may have succeeded. Use
    /// [`Self::remove_paths_with_options`] for recursive removal.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::BatchResult<()> {
    /// fs.remove_paths(&["/tmp/a", "/tmp/b"])?;
    /// # Ok(())
    /// # }
    /// ```
    fn remove_paths(&self, paths: &[impl AsRef<Path>]) -> BatchResult<()> {
        self.remove_paths_with_options(paths, crate::api::RemoveMode::Entry)
    }

    /// Select a shared removal mode and error policy for multiple paths.
    ///
    /// Choose [`RemoveMode::Entry`](crate::api::RemoveMode::Entry) for files,
    /// symlinks and empty directories. `EntryOrTree` also removes nonempty directories
    /// recursively. `Contents` empties directories and keeps their roots.
    ///
    /// Other paths can succeed even when the call returns an error. Changes
    /// are not rolled back. Use [`Vfsi::vremove`] for per-path outcomes.
    ///
    /// ```no_run
    /// use vfsi_core::api::{RemoveMode, Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::BatchResult<()> {
    /// let paths = ["/scratch-1", "/scratch-2"];
    /// fs.remove_paths_with_options(&paths, RemoveMode::Contents)?;
    /// # Ok(())
    /// # }
    /// ```
    fn remove_paths_with_options(
        &self,
        paths: &[impl AsRef<Path>],
        options: impl Into<crate::RemoveOptions>,
    ) -> BatchResult<()> {
        crate::internal::collect_unit(self.vremove(paths, options), paths.len())
    }

    /// Recursively delete a directory and its descendants.
    ///
    /// Traversal never follows directory symlinks.
    ///
    /// A failure can leave part of the tree in place. Use trusted ancestor
    /// paths because concurrent path changes can redirect path-based operations.
    /// Use [`Self::remove_tree_with_options`] to tune recursive removal
    /// or [`Self::remove_trees`] for several directory roots. `RemoveMode::EntryOrTree` also accepts files and symlinks.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    /// fs.remove_tree("/scratch/build")?;
    /// # Ok(())
    /// # }
    /// ```
    fn remove_tree(&self, path: impl AsRef<Path>) -> Result<()> {
        self.remove_with_options(path, crate::api::RemoveMode::Tree)
    }

    /// Delete a directory tree with custom batching, retries, or error handling.
    ///
    /// As with [`Self::remove_tree`], a symlink at the root is rejected.
    fn remove_tree_with_options(
        &self,
        path: impl AsRef<Path>,
        options: crate::api::RemoveOptions,
    ) -> Result<()> {
        self.remove_with_options(path, options.with_mode(crate::api::RemoveMode::Tree))
    }

    /// Delete multiple directory trees, including their roots.
    ///
    /// Each root must be a directory. Files and symlinks at the root are
    /// rejected. Other roots can still succeed. Use [`Vfsi::vremove`] with
    /// `RemoveMode::Tree` for per-root outcomes.
    fn remove_trees(&self, paths: &[impl AsRef<Path>]) -> BatchResult<()> {
        self.remove_paths_with_options(paths, crate::api::RemoveMode::Tree)
    }

    /// Create a missing directory or recursively empty an existing one.
    ///
    /// The parent must exist. Existing files and final symlinks are rejected.
    /// An existing directory keeps its identity and permissions. As with
    /// [`Self::empty_tree`], concurrent changes can affect the result and
    /// failures may leave a partially emptied tree.
    fn ensure_empty_tree(&self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        if path.as_os_str().is_empty() {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        // Preserve the operation state until we know it is safe to start
        // deletion. A batch rejection or unknown mkdir outcome is terminal.
        let [outcome] = self
            .vmkdir(&[CreateDirOp::new(path, 0o777)])?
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
    /// [`Self::empty_trees`].
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    /// fs.empty_tree("/owned-scratch-directory")?;
    /// // The scratch directory remains available for subsequent work.
    /// # Ok(())
    /// # }
    /// ```
    fn empty_tree(&self, path: impl AsRef<Path>) -> Result<()> {
        self.remove_with_options(path, crate::api::RemoveMode::Contents)
    }

    /// Empty a directory with custom batching, retries, or error handling.
    ///
    /// Like [`Self::empty_tree`], this resolves the current path and keeps the root.
    /// Use [`Vfsi::vempty_trees`] to empty previously opened directories.
    fn empty_tree_with_options(
        &self,
        path: impl AsRef<Path>,
        options: crate::api::RemoveOptions,
    ) -> Result<()> {
        self.remove_with_options(path, options.with_mode(crate::api::RemoveMode::Contents))
    }

    /// Empty multiple directory trees, keeping their roots.
    ///
    /// Each root must be a directory. Files and symlinks at the root are
    /// rejected. Other roots can still succeed. Use [`Vfsi::vremove`] with
    /// `RemoveMode::Contents` for per-root outcomes.
    fn empty_trees(&self, paths: &[impl AsRef<Path>]) -> BatchResult<()> {
        self.remove_paths_with_options(paths, crate::api::RemoveMode::Contents)
    }

    // Modify metadata -------------------------------------------------------------
    // Apply a shared change to multiple targets or specify individual changes.

    /// Set one existing file’s modification time to the client’s current time.
    ///
    /// Accepts a path or an open file via [`Target::file`](super::Target::file).
    /// Follows symlinks, leaves access time unchanged and returns an error
    /// if the target is missing.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> std::io::Result<()> {
    /// fs.touch("/report.csv")?;
    /// # Ok(())
    /// # }
    /// ```
    fn touch(&self, target: impl AsTarget<Self::File>) -> Result<()> {
        scalar(self.touch_targets(&[target]))
    }

    /// Set multiple files’ modification times to the same client timestamp.
    ///
    /// Each target follows the same rules as [`Self::touch`]. Returns the first
    /// error in input order, even if later updates succeeded. Use [`Vfsi::vsetattrs`]
    /// to keep each outcome or to supply individual timestamps.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::BatchResult<()> {
    /// fs.touch_targets(&["/a.csv", "/b.csv"])?;
    /// # Ok(())
    /// # }
    /// ```
    fn touch_targets(&self, targets: &[impl AsTarget<Self::File>]) -> BatchResult<()> {
        self.set_attrs_targets(
            targets,
            SetAttrs::new().modified(std::time::SystemTime::now()),
        )
    }

    /// Shrink or extend a file to the requested length.
    fn truncate(&self, target: impl AsTarget<Self::File>, len: u64) -> Result<()> {
        scalar(self.truncate_targets(&[target], len))
    }

    /// Shrink or extend multiple files to the same length.
    ///
    /// A length of zero empties each file. Open handles require write access.
    /// Paths follow the final symlink.
    /// Returns the first error in input order. Later changes may have succeeded.
    /// Use [`Vfsi::vsetattrs`] to inspect every outcome.
    fn truncate_targets(&self, targets: &[impl AsTarget<Self::File>], len: u64) -> BatchResult<()> {
        self.set_attrs_targets(targets, SetAttrs::new().len(len))
    }

    /// Change the permissions of a path or open file.
    fn chmod(
        &self,
        target: impl AsTarget<Self::File>,
        permissions: crate::api::Permissions,
    ) -> Result<()> {
        scalar(self.chmod_targets(&[target], permissions))
    }

    /// Apply the same permissions to multiple paths or open files.
    ///
    /// Paths follow the final symlink.
    /// Returns the first error in input order. Later changes may have succeeded.
    /// Use [`Vfsi::vsetattrs`] to inspect every outcome.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Permissions, Target, Vfsi, VfsiExt};
    /// # fn example<F: Vfsi>(fs: &F, file: &F::File) -> vfsi_core::BatchResult<()> {
    /// let path = "/data/report.csv";
    /// let targets = [Target::path(&path), Target::file(file)];
    /// fs.chmod_targets(&targets, Permissions::from_mode(0o640))?;
    /// # Ok(())
    /// # }
    /// ```
    fn chmod_targets(
        &self,
        targets: &[impl AsTarget<Self::File>],
        permissions: crate::api::Permissions,
    ) -> BatchResult<()> {
        self.set_attrs_targets(targets, SetAttrs::new().permissions(permissions))
    }

    /// Change the owner, group, or both for a path or open file.
    ///
    /// `None` leaves the corresponding owner/group unchanged. Use the vector with
    /// [`SetAttrsOp::with_follow_final_symlink(false)`](SetAttrsOp::with_follow_final_symlink)
    /// to change a symlink itself.
    fn chown(
        &self,
        target: impl AsTarget<Self::File>,
        uid: Option<u32>,
        gid: Option<u32>,
    ) -> Result<()> {
        scalar(self.chown_targets(&[target], uid, gid))
    }

    /// Set the same owner, group, or both on multiple paths or open files.
    ///
    /// `None` leaves the corresponding ID unchanged. Use `None` instead of
    /// `u32::MAX`, which is invalid. Paths follow the final symlink.
    /// Returns the first error in input order. Later changes may have succeeded.
    /// Use [`Vfsi::vsetattrs`] to inspect every outcome.
    fn chown_targets(
        &self,
        targets: &[impl AsTarget<Self::File>],
        uid: Option<u32>,
        gid: Option<u32>,
    ) -> BatchResult<()> {
        let mut op = SetAttrs::new();
        if let Some(uid) = uid {
            op = op.uid(uid);
        }
        if let Some(gid) = gid {
            op = op.gid(gid);
        }
        self.set_attrs_targets(targets, op)
    }

    /// Apply several metadata changes to one path or open file.
    ///
    /// Unspecified fields stay unchanged. Combining changes allows the backend
    /// to submit them together, without guaranteeing atomicity.
    fn set_attrs(&self, target: impl AsTarget<Self::File>, changes: SetAttrs) -> Result<()> {
        scalar(self.set_attrs_targets(&[target], changes))
    }

    /// Apply the same metadata changes to several paths or open files.
    ///
    /// This uses one vector call for a nonempty batch. Use [`Self::set_attrs_batch`]
    /// for different changes per target and [`Vfsi::vsetattrs`] for each outcome.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Permissions, SetAttrs, Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::BatchResult<()> {
    /// let changes = SetAttrs::new().permissions(Permissions::from_mode(0o640)).gid(42);
    /// fs.set_attrs_targets(&["first", "second"], changes)?;
    /// # Ok(())
    /// # }
    /// ```
    fn set_attrs_targets(
        &self,
        targets: &[impl AsTarget<Self::File>],
        changes: SetAttrs,
    ) -> BatchResult<()> {
        update_targets(self, targets, changes)
    }

    /// Apply individual metadata changes to multiple paths or handles.
    ///
    /// This calls [`Vfsi::vsetattrs`] once and returns the first error in input order. Later
    /// changes may already have taken effect. Check the results before retrying.
    fn set_attrs_batch(&self, ops: &[SetAttrsOp<impl AsTarget<Self::File>>]) -> BatchResult<()> {
        crate::internal::collect_unit(self.vsetattrs(ops), ops.len())
    }

    // Work with links -------------------------------------------------------------
    // Create hard or symbolic links, or read the target stored in a symlink.

    /// Create one symbolic link to the supplied target.
    ///
    /// For multiple pairs, use [`Self::symlinks`].
    fn symlink(&self, target: impl AsRef<Path>, link: impl AsRef<Path>) -> Result<()> {
        scalar(self.symlinks(&[(target, link)]))
    }

    /// Create symbolic links from `(target, link)` pairs.
    ///
    /// This returns the first error in input order. Later links may already exist. Use
    /// [`Vfsi::vsymlink`] to check each outcome before retrying.
    fn symlinks(&self, pairs: &[(impl AsRef<Path>, impl AsRef<Path>)]) -> BatchResult<()> {
        crate::internal::collect_unit(self.vsymlink(pairs), pairs.len())
    }

    /// Read the target stored in one symbolic link.
    ///
    /// For multiple paths, use [`Self::read_links`].
    fn read_link(&self, path: impl AsRef<Path>) -> Result<std::path::PathBuf> {
        crate::internal::collect_one(self.vreadlink(&[path]))
    }

    /// Read symbolic link targets in input order.
    ///
    /// This returns the first error in input order. Use [`Vfsi::vreadlink`] to keep successful
    /// results alongside failures.
    fn read_links(&self, paths: &[impl AsRef<Path>]) -> BatchResult<Vec<std::path::PathBuf>> {
        crate::internal::collect_vec_result(self.vreadlink(paths), paths.len())
    }

    /// Create another name for an existing file.
    ///
    /// For multiple pairs, use [`Self::hard_links`].
    fn hard_link(&self, source: impl AsRef<Path>, link: impl AsRef<Path>) -> Result<()> {
        scalar(self.hard_links(&[(source, link)]))
    }

    /// Create hard links from `(source, link)` pairs.
    ///
    /// This returns the first error in input order. Later links may already exist. Use
    /// [`Vfsi::vhardlink`] to check each outcome before retrying.
    fn hard_links(&self, pairs: &[(impl AsRef<Path>, impl AsRef<Path>)]) -> BatchResult<()> {
        crate::internal::collect_unit(self.vhardlink(pairs), pairs.len())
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
    /// retryable `Interrupted` errors. Use [`Vfsi::vwrite`] to keep per-input completion
    /// information.
    fn std_io<'a>(
        &'a self,
        file: &'a Self::File,
    ) -> impl std::io::Read + std::io::Write + std::io::Seek + 'a {
        super::io::StdIo::new(self, file)
    }

    /// Synchronize one open file’s data.
    fn sync_data(&self, file: &Self::File) -> Result<()> {
        scalar(self.sync_files(&[file], crate::api::SyncMode::Data))
    }

    /// Synchronize one open file’s data and metadata.
    fn sync_all(&self, file: &Self::File) -> Result<()> {
        scalar(self.sync_files(&[file], crate::api::SyncMode::All))
    }

    /// Synchronize multiple open files with the same sync mode.
    ///
    /// This returns the first error in input order. Flushes can finish in any order. Use
    /// [`Vfsi::vfsync`] to check each outcome before retrying.
    fn sync_files(&self, files: &[&Self::File], mode: crate::api::SyncMode) -> BatchResult<()> {
        crate::internal::collect_unit(self.vfsync(files, mode), files.len())
    }

    // Filesystem information ------------------------------------------------------
    // Query capacity, free space, and limits of the containing filesystem.

    /// Query the filesystem containing a path or open file.
    ///
    /// Use this for capacity, free space, and filesystem limits. For the size,
    /// permissions, or timestamps of the file itself, use [`Self::attrs`].
    /// Fields the backend cannot report return `None`.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    /// let file = fs.attrs("/data/report.txt")?;
    /// let volume = fs.filesystem_stats("/data/report.txt")?;
    /// println!("File size: {:?} bytes", file.len());
    /// println!("Available space: {:?} bytes", volume.available_bytes());
    /// # Ok(())
    /// # }
    /// ```
    #[doc(alias = "statfs", alias = "statvfs")]
    fn filesystem_stats(
        &self,
        target: impl AsTarget<Self::File>,
    ) -> Result<crate::FilesystemStats> {
        crate::internal::collect_one(self.vstatfs(&[target]))
    }

    /// Query the filesystem for each path or open file in input order.
    ///
    /// This returns the first error in input order. Use [`Vfsi::vstatfs`] to keep successful
    /// results alongside failures.
    fn filesystem_stats_targets(
        &self,
        targets: &[impl AsTarget<Self::File>],
    ) -> BatchResult<Vec<crate::FilesystemStats>> {
        crate::internal::collect_vec_result(self.vstatfs(targets), targets.len())
    }
}

impl<C: Vfsi + ?Sized> VfsiExt for C {}

/// Execute a single request, including internal positioned I/O requests.
pub fn open_one<F: Vfsi + ?Sized>(fs: &F, request: OpenOp) -> Result<F::File> {
    let requests = [request];
    single_path_result(fs.open_batch(&requests), "open", requests[0].path())
}

#[inline]
fn scalar<T>(result: BatchResult<T>) -> Result<T> {
    result.map_err(crate::IndexedError::into_cause)
}

fn single_path_result<T>(
    result: BatchResult<Vec<T>>,
    operation: &'static str,
    path: &Path,
) -> Result<T> {
    single_completion(result, operation)
        .map_err(|error| crate::internal::errors::with_context(error, operation, path))
}

fn single_completion<T>(result: BatchResult<Vec<T>>, operation: &'static str) -> Result<T> {
    let mut values = scalar(result)?;
    if values.len() != 1 {
        return Err(crate::internal::errors::invalid_reply(format!(
            "{operation} returned an invalid result count"
        )));
    }
    Ok(values.remove(0))
}

fn create_or_check_directory(fs: &(impl Vfsi + ?Sized), path: &Path) -> Result<()> {
    match fs.create_dir(path) {
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            if fs
                .attrs_with_options(
                    path,
                    crate::api::AttrsOptions::follow(crate::api::Attributes::empty()),
                )?
                .is_dir()
            {
                Ok(())
            } else {
                Err(crate::internal::errors::with_context(
                    std::io::Error::from_raw_os_error(crate::ERR_NOTDIR as i32),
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
    fn check<T>(&mut self, result: &mut crate::VecResult<T>) {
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
