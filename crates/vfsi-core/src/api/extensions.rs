use crate::api::{
    AsTarget, Attrs, CopyOptions, CreateDirOp, DirectoryListing, Error, OpenOp, OpenOptions,
    Result, SetAttrsOp,
};
use std::path::Path;

use super::{FileHandle, Vfsi};
mod listings;
mod writes;
use listings::{ShallowListings, checked_pages, collect_shallow, complete_listing, shallow_pages};
use writes::collect_write_results;
pub(super) use writes::write_open_files;

/// Work with files and directories one path at a time or in batches.
///
/// Import `VfsiExt` to use these methods on any [`Vfsi`] implementation.
/// Generic functions only need a `Vfsi` bound.
///
/// A target can be a path or an open file. Submit independent paths together
/// so the backend can batch work. A batch may span multiple requests and
/// is never a transaction. Helpers returning [`crate::IndexedError`] report one
/// error and discard other outcomes. Use [`Vfsi`] to keep each result.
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
/// Use `attrs` for the target of a symlink and `symlink_attrs` for the link itself.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`attrs`](Self::attrs) | Read file attributes like `stat(2)` for a path or `fstat(2)` for an open file. |
/// | [`attrs_with_options`](Self::attrs_with_options) | Select metadata fields and symlink handling for one target. |
/// | [`attrs_targets`](Self::attrs_targets) | Read standard metadata for multiple paths or open files. |
/// | [`attrs_targets_with_options`](Self::attrs_targets_with_options) | Select metadata fields and symlink handling for multiple targets. |
/// | [`symlink_attrs`](Self::symlink_attrs) | Read attributes without following the final symlink, like `lstat(2)`. |
///
/// ## List and traverse directories
///
/// Use `list` for children, `tree` for recursive listings, and `walk` for callbacks.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`list`](Self::list) | Collect the immediate children of one directory. |
/// | [`list_with_options`](Self::list_with_options) | List one directory with selected metadata and custom limits. |
/// | [`list_dirs`](Self::list_dirs) | Collect one shallow listing per directory in input order. |
/// | [`list_dirs_with_options`](Self::list_dirs_with_options) | List several directories with selected metadata and shared limits. |
/// | [`list_dirs_each`](Self::list_dirs_each) | Keep a shallow listing or error for each directory. |
/// | [`list_with_cursors`](Self::list_with_cursors) | List one directory and retain available cursors for its children. |
/// | [`tree`](Self::tree) | Collect one tree recursively, returning a listing for each directory. |
/// | [`tree_with_options`](Self::tree_with_options) | Collect one tree with selected metadata and custom traversal limits. |
/// | [`tree_dirs`](Self::tree_dirs) | Collect several trees recursively, grouping listings by root. |
/// | [`tree_dirs_with_options`](Self::tree_dirs_with_options) | Collect several trees with selected metadata and shared traversal limits. |
/// | [`walk`](Self::walk) | Visit entries or traversal events under one root, optionally recursively. |
/// | [`walk_with_errors`](Self::walk_with_errors) | Decide which directory listing errors to skip during a walk. |
/// | [`walk_entries`](Self::walk_entries) | Visit one entry at a time across multiple roots. |
/// | [`walk_pages`](Self::walk_pages) | Visit one page of entries at a time across multiple roots. |
/// | [`walk_tree_ordered`](Self::walk_tree_ordered) | Walk one tree depth-first with custom sorting and descent rules. |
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
/// | [`close_files`](Self::close_files) | Close multiple files and consume their handles. |
/// | [`close_files_mut`](Self::close_files_mut) | Close files in place while retaining ownership of the handles. |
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
/// | [`remove_file`](Self::remove_file) | Remove a file or symlink after checking that it is not a directory. |
/// | [`remove_dir`](Self::remove_dir) | Remove one empty directory after checking its type. |
/// | [`remove_paths`](Self::remove_paths) | Remove multiple entries without descending into directories. |
/// | [`remove_paths_with_options`](Self::remove_paths_with_options) | Select a shared removal mode and error policy for multiple paths. |
/// | [`remove_tree`](Self::remove_tree) | Recursively delete a directory and its descendants. |
/// | [`remove_tree_with_options`](Self::remove_tree_with_options) | Delete a directory tree with custom batching, retries, or error handling. |
/// | [`empty_tree`](Self::empty_tree) | Delete all descendants while keeping the root directory. |
/// | [`empty_tree_with_options`](Self::empty_tree_with_options) | Empty a directory with custom batching, retries, or error handling. |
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
/// use vfsi_core::{IndexedError, Vfsi, VfsiExt};
/// use std::path::Path;
///
/// fn rename(fs: &impl Vfsi) -> Result<(), IndexedError> {
///     fs.rename_paths(&[("draft", Path::new("final"))])
/// }
/// ```
///
/// # Removal modes
///
/// Use [`remove_paths_with_options`](Self::remove_paths_with_options) to choose
/// a [`RemoveMode`](crate::api::RemoveMode) for the whole batch.
///
/// - `Entry` removes files, symlinks, and empty directories.
/// - `Tree` also removes nonempty directories and all descendants.
/// - `Contents` empties each directory and keeps its root.
///
/// [`remove_tree`](Self::remove_tree) requires a directory. Use [`Vfsi::vremove`]
/// to keep each outcome or [`Vfsi::vempty_trees`] for open directories.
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
        let files = self
            .read_files_with_options(&[path], options)
            .map_err(crate::IndexedError::into_cause)
            .map_err(|error| crate::internal::errors::with_context(error, "read", path))?;
        single_completion(files, "read")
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
    /// # fn example(fs: &impl Vfsi) -> std::result::Result<(), vfsi_core::IndexedError> {
    /// let contents = fs.read_files(&["/file-1", "/file-2"])?;
    /// for bytes in contents {
    ///     println!("{} bytes", bytes.len());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn read_files(
        &self,
        paths: &[impl AsRef<Path>],
    ) -> std::result::Result<Vec<Vec<u8>>, crate::IndexedError> {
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
    /// # fn example(fs: &impl Vfsi) -> std::result::Result<(), vfsi_core::IndexedError> {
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
    ) -> std::result::Result<Vec<Vec<u8>>, crate::IndexedError> {
        let results = self.read_batch(
            paths
                .iter()
                .map(|path| crate::api::ReadOp::whole(path.as_ref())),
            options,
        )?;
        Ok(results
            .into_iter()
            .map(|result| result.into_data().expect("validated whole-file read"))
            .collect())
    }

    /// Read one complete file as UTF-8 text.
    ///
    /// Invalid UTF-8 returns [`InvalidData`](std::io::ErrorKind::InvalidData).
    /// For several files, use [`Self::read_files`] and decode each byte vector.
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
    /// For several files, use [`Self::read_files_with_options`] and decode each
    /// byte vector.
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
        String::from_utf8(bytes).map_err(|error| {
            crate::internal::errors::with_context(
                std::io::Error::new(std::io::ErrorKind::InvalidData, error.utf8_error()),
                "read_to_string",
                path,
            )
        })
    }

    /// Mix whole files, byte ranges, and reads into caller-provided buffers.
    ///
    /// Results follow request order. Range reads can return fewer bytes than
    /// requested. If any read fails, the batch returns the first error in
    /// input order. Other requests can still have run. Use [`Vfsi::vread`] to
    /// inspect their results.
    fn read_batch<'a>(
        &self,
        ops: impl IntoIterator<Item = crate::api::ReadOp<'a, Self::File>>,
        options: crate::api::ReadOptions,
    ) -> std::result::Result<Vec<crate::api::ReadOutput>, crate::IndexedError> {
        use super::read::ReadBounds;

        let mut count = 0;
        let mut first = None;
        let mut rest = Vec::new();
        let mut requested = Some(0usize);
        let (result, unconsumed) = {
            let mut ops = ops.into_iter().fuse().inspect(|op| {
                count += 1;
                let bounds = op.bounds();
                requested = requested.and_then(|bytes| bytes.checked_add(bounds.requested_len()));
                // One inline record covers a whole-file-only batch.
                if let ReadBounds::Whole(_) = bounds
                    && let Some(ReadBounds::Whole(run)) = rest.last_mut().or(first.as_mut())
                {
                    *run += 1;
                } else if first.is_none() {
                    first = Some(bounds);
                } else {
                    rest.push(bounds);
                }
            });
            let result = self.vread(&mut ops, options);
            let unconsumed = result.is_ok() && ops.next().is_some();
            (result, unconsumed)
        };
        if unconsumed {
            return Err(crate::IndexedError::unattributed(
                crate::internal::errors::invalid_reply("read vector did not consume every request"),
            ));
        }
        let outcomes = result.map_err(crate::IndexedError::unattributed)?;
        let budget = options.max_total_bytes_or(self.limits().max_read_bytes());
        let mut remaining = budget;
        let mut bounds = first
            .into_iter()
            .chain(rest)
            .flat_map(|run| std::iter::repeat_n(run, run.run_len()));
        let reads = crate::internal::collect_checked(Ok(outcomes), count, |_, read| {
            bounds
                .next()
                .expect("validated read outcome count")
                .check_success(read, &mut remaining)
                .map_err(crate::OpError::into_cause)
        })?;
        if requested.is_none_or(|bytes| bytes > budget) {
            return Err(crate::IndexedError::unattributed(
                crate::internal::errors::invalid_reply(
                    "read requests exceed aggregate byte budget",
                ),
            ));
        }
        Ok(reads)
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
        let result = collect_write_results(self.vwrite(&writes, options), &writes, options, true)
            .map_err(crate::IndexedError::into_cause);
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
    /// # fn example(fs: &impl Vfsi) -> std::result::Result<(), vfsi_core::IndexedError> {
    /// fs.write_files(&[
    ///     ("/file-1", b"hello".as_slice()),
    ///     ("/file-2", b"world".as_slice()),
    /// ])?;
    /// # Ok(())
    /// # }
    /// ```
    fn write_files(
        &self,
        entries: &[(impl AsRef<Path>, impl AsRef<[u8]>)],
    ) -> std::result::Result<(), crate::IndexedError> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut seen = std::collections::HashSet::with_capacity(entries.len());
        let mut requests = Vec::with_capacity(entries.len());
        for (index, (path, _)) in entries.iter().enumerate() {
            let path = path.as_ref();
            if !seen.insert(path) {
                return Err(crate::IndexedError::at(
                    index,
                    crate::internal::errors::with_context(
                        std::io::Error::from(std::io::ErrorKind::InvalidInput),
                        "write_files",
                        path,
                    ),
                ));
            }
            requests.push(OpenOp::for_positioned_io(
                path,
                crate::api::OpenFlags::WRITE
                    | crate::api::OpenFlags::CREATE
                    | crate::api::OpenFlags::TRUNCATE,
            ));
        }
        drop(seen);
        let files = self.open_batch(&requests)?;
        drop(requests);
        let result = write_open_files(self, &files, entries);
        let close_result = self.close_files(files);
        result?;
        close_result
    }

    /// Write byte ranges to open files and return results in request order.
    ///
    /// A successful write can be short unless `with_write_all(true)` is set.
    /// If a write fails, this reports the first error in input order and
    /// discards the other results. Later writes may already have taken effect.
    /// Use [`Vfsi::vwrite`] to inspect progress before retrying.
    fn write_batch<'a>(
        &self,
        requests: &[crate::api::WriteOp<'a, Self::File>],
        options: crate::api::WriteOptions,
    ) -> std::result::Result<Vec<crate::api::WriteOutput>, crate::IndexedError> {
        collect_write_results(self.vwrite(requests, options), requests, options, false)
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
        self.replace_files_with_options(&[(path, data)], options)
            .map_err(crate::IndexedError::into_cause)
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
    /// # fn example(fs: &impl Vfsi) -> Result<(), vfsi_core::IndexedError> {
    /// fs.replace_files(&[("/a", b"one"), ("/b", b"two")])?;
    /// # Ok(())
    /// # }
    /// ```
    fn replace_files(
        &self,
        entries: &[(impl AsRef<Path>, impl AsRef<[u8]>)],
    ) -> std::result::Result<(), crate::IndexedError> {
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
    ) -> std::result::Result<(), crate::IndexedError> {
        super::replace::replace_files(self, entries, options)
    }

    // File attributes --------------------------------------------------------------
    // Use `attrs` for the target of a symlink and `symlink_attrs` for the link itself.

    /// Read file attributes like `stat(2)` for a path or `fstat(2)` for an open file.
    ///
    /// Paths follow the final symlink. Use [`Self::symlink_attrs`] to inspect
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

    /// Select metadata fields and symlink handling for one target.
    ///
    /// The backend may also request type and size. Optional fields can be
    /// absent, so check their `Option` values or use [`Attrs::require`].
    /// Use [`Self::attrs_targets_with_options`] for several paths or handles.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Attributes, AttrsOptions, Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    /// let options = AttrsOptions::new()
    ///     .with_fields(Attributes::MODE | Attributes::BLOCKS)
    ///     .with_follow_final_symlink(false);
    /// let attrs = fs.attrs_with_options("/file-1", options)?;
    /// if let Some(blocks) = attrs.blocks() {
    ///     println!("allocated blocks: {blocks}");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn attrs_with_options(
        &self,
        path: impl AsTarget<Self::File>,
        options: crate::api::AttrsOptions,
    ) -> Result<Attrs> {
        attrs_query(self, path, options, "attrs_with_options")
    }

    /// Read standard metadata for multiple paths or open files.
    ///
    /// Use [`Self::attrs_targets_with_options`] to select fields or symlink behavior.
    fn attrs_targets(
        &self,
        targets: &[impl AsTarget<Self::File>],
    ) -> std::result::Result<Vec<Attrs>, crate::IndexedError> {
        self.attrs_targets_with_options(targets, crate::api::AttrsOptions::new())
    }

    /// Select metadata fields and symlink handling for multiple targets.
    ///
    /// Use [`super::Target`] to mix paths and handles. This returns the first error in input
    /// order and discards the other outcomes. Use [`Vfsi::vgetattrs`] to keep each result.
    fn attrs_targets_with_options(
        &self,
        targets: &[impl AsTarget<Self::File>],
        options: crate::api::AttrsOptions,
    ) -> std::result::Result<Vec<Attrs>, crate::IndexedError> {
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

    /// Read attributes without following the final symlink, like `lstat(2)`.
    ///
    /// Ancestor components can still follow symlinks. Use
    /// [`Self::attrs_with_options`] with [`AttrsOptions::nofollow`](crate::api::AttrsOptions::nofollow)
    /// to select specific fields.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    /// let attrs = fs.symlink_attrs("/link-or-file")?;
    /// println!("symlink={}", attrs.is_symlink());
    /// # Ok(())
    /// # }
    /// ```
    #[doc(alias = "lstat")]
    fn symlink_attrs(&self, path: impl AsRef<Path>) -> Result<Attrs> {
        attrs_query(
            self,
            path,
            crate::api::AttrsOptions::nofollow(crate::api::Attributes::stat()),
            "symlink_attrs",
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
    /// This method rejects recursive options. Use [`Self::tree_with_options`]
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
        options: crate::api::ListDirOptions,
    ) -> Result<Vec<crate::api::DirEntry>> {
        if options.recursive() {
            return Err(crate::internal::errors::with_context(
                std::io::Error::from(std::io::ErrorKind::InvalidInput),
                "list_with_options requires shallow options",
                path.as_ref(),
            ));
        }
        let listings =
            collect_shallow(self, &[path], options).map_err(crate::IndexedError::into_cause)?;
        Ok(single_completion(listings, "list")?.entries)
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
    /// # fn example(fs: &impl Vfsi) -> std::result::Result<(), vfsi_core::IndexedError> {
    /// for listing in fs.list_dirs(&["/input", "/output"])? {
    ///     for entry in listing.entries {
    ///         let size = entry.attrs().len();
    ///         println!("{}: {size:?} bytes", entry.path().display());
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn list_dirs(
        &self,
        paths: &[impl AsRef<Path>],
    ) -> std::result::Result<Vec<DirectoryListing>, crate::IndexedError> {
        self.list_dirs_with_options(paths, crate::api::ListDirOptions::new())
    }

    /// List several directories with selected metadata and shared limits.
    ///
    /// Each input produces one listing. All directories share the entry and
    /// path-byte limits. Use [`Self::tree_dirs`] for recursive groups or
    /// [`Self::list_dirs_each`] for per-directory results on failure.
    fn list_dirs_with_options(
        &self,
        paths: &[impl AsRef<Path>],
        options: crate::api::ListDirOptions,
    ) -> std::result::Result<Vec<DirectoryListing>, crate::IndexedError> {
        if options.recursive() {
            return Err(crate::IndexedError::unattributed(Error::new(
                std::io::ErrorKind::InvalidInput,
                "list_dirs_with_options requires shallow options",
            )));
        }
        collect_shallow(self, paths, options)
    }

    /// Keep a shallow listing or error for each directory.
    ///
    /// A single batched visit shares the entry and path budgets across roots.
    /// Duplicate paths keep separate slots. A failed root loses its partial
    /// pages while successful siblings keep theirs. No request is retried.
    /// Recursive options are rejected before dispatch. Use
    /// [`Self::tree_dirs`] for trees.
    /// As with [`vlistdirs`](Vfsi::vlistdirs), check required metadata with
    /// [`Attrs::require`] before using potentially sparse attributes.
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
        options: crate::api::ListDirOptions,
    ) -> crate::VecResult<DirectoryListing> {
        if options.recursive() {
            return Err(Error::new(
                std::io::ErrorKind::InvalidInput,
                "list_dirs_each requires shallow options",
            ));
        }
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

    /// List one directory and retain available cursors for its children.
    ///
    /// The returned map associates each available cursor with its child path.
    ///
    /// Pass `None` for a fresh listing, or remove the child's cursor from
    /// the parent map and pass it with that child's path. A continuation
    /// cursor collects only the remaining entries. Missing child cursors
    /// require a fresh lookup, so set the desired symlink policy explicitly.
    /// Entry and path budgets apply across pages. Errors discard the staged
    /// listing and cursors before the caller processes any entries.
    fn list_with_cursors(
        &self,
        path: impl AsRef<Path>,
        cursor: Option<crate::api::DirectoryCursor>,
        options: crate::api::ListDirOptions,
    ) -> Result<(
        Vec<crate::api::DirEntry>,
        std::collections::HashMap<std::path::PathBuf, crate::api::DirectoryCursor>,
    )> {
        if options.recursive() {
            return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
        }
        let (entries, children) =
            super::paging::collect_directory(self, path.as_ref(), cursor, options)?;
        let mut seeds = std::collections::HashMap::with_capacity(children.len());
        for child in children {
            if seeds.insert(child.path().to_owned(), child).is_some() {
                return Err(crate::internal::errors::invalid_reply(
                    "duplicate child directory cursor",
                ));
            }
        }
        Ok((entries, seeds))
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
        options: crate::api::ListDirOptions,
    ) -> Result<Vec<DirectoryListing>> {
        let trees = self
            .tree_dirs_with_options(&[path], options)
            .map_err(crate::IndexedError::into_cause)?;
        single_completion(trees, "tree")
    }

    /// Collect several trees recursively, grouping listings by root.
    ///
    /// Groups follow input order. Each group has the same shape as [`Self::tree`].
    /// All roots share the client's entry and path-byte limits. Use
    /// [`Self::walk_pages`] to process large trees a page at a time.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> Result<(), vfsi_core::IndexedError> {
    /// let roots = ["/src", "/docs"];
    /// for (root, tree) in roots.iter().zip(fs.tree_dirs(&roots)?) {
    ///     println!("{root}: {} directories", tree.len());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn tree_dirs(
        &self,
        paths: &[impl AsRef<Path>],
    ) -> std::result::Result<Vec<Vec<DirectoryListing>>, crate::IndexedError> {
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
    /// # fn example(fs: &impl Vfsi) -> std::result::Result<(), vfsi_core::IndexedError> {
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
        options: crate::api::ListDirOptions,
    ) -> std::result::Result<Vec<Vec<DirectoryListing>>, crate::IndexedError> {
        let options = options.with_recursive(true);
        let options = options.resolve(self.limits());
        let mut budget = crate::internal::TraversalBudget::new(
            options.max_entries().expect("resolved"),
            options.max_path_bytes().expect("resolved"),
        );
        let mut trees: Vec<Vec<DirectoryListing>> = (0..paths.len()).map(|_| Vec::new()).collect();
        let mut positions: Vec<std::collections::HashMap<std::path::PathBuf, usize>> = (0..paths
            .len())
            .map(|_| std::collections::HashMap::new())
            .collect();
        self.walk_pages(paths, options, |index, page| {
            let tree = &mut trees[index];
            let positions = &mut positions[index];
            let slot = positions.get(&page.path).copied();
            if slot.is_none() {
                budget.charge_path(&page.path)?;
            }
            for entry in &page.entries {
                budget.charge(entry.path())?;
            }
            if let Some(slot) = slot {
                tree[slot].entries.extend(page.entries);
            } else {
                positions.insert(page.path.clone(), tree.len());
                // Keep the first page's path and entry storage; later pages
                // need only a borrowed lookup to find this directory.
                tree.push(page);
            }
            Ok(std::ops::ControlFlow::Continue(()))
        })?;
        Ok(trees)
    }

    /// Visit entries or traversal events under one root, optionally recursively.
    ///
    /// For independent roots and owned pages, prefer [`Vfsi::vlistdirs`].
    ///
    /// By default, only child `Entry` events are delivered, with no extra root
    /// attribute request or full-listing allocation on paging backends. Set
    /// `with_recursive(true)` to descend without following entry symlinks. Entry-only
    /// traversal retains native anchored child cursors and sibling batching;
    /// its order is backend-defined.
    ///
    /// `with_enter_leave(true)` includes the root and emits depth-first `Enter` and
    /// `Leave` events for traversed directories, including pruned directories.
    /// In shallow lifecycle mode, children are `Entry` events. Symlinks are
    /// always `Entry` events. A non-directory lifecycle root produces one Entry.
    /// Lifecycle traversal retains bounded directory buffers and native cursors,
    /// preserving observed parent identity without reopening ancestor paths.
    /// `with_sort_by_name(true)` also buffers a bounded directory before sorting.
    /// Unsorted entry-only visiting remains paged. This is not a snapshot.
    /// Native recursive/lifecycle visiting retains anchored directory identity.
    /// Reopened paths reject symlinks, including ancestors. Backends unable to guarantee that
    /// return Unsupported instead of checking and then following the path.
    /// Ordinary shallow listing retains the backend's path resolution; use
    /// `with_allow_symlink_components(false)` to require no-follow directory opens explicitly.
    ///
    /// The root is depth zero and its children have depth one. Directory depth
    /// limits control descent; shallow mode ignores them. Lifecycle mode charges
    /// the root against the entry/path budgets; recursive entry-only mode charges
    /// retained directory paths. All unspecified budgets inherit client limits.
    ///
    /// `SkipSubtree` on Enter prevents reading that directory's children;
    /// it does nothing on files or Leave. Pruning a recursive directory Entry
    /// without lifecycle events is rejected: enable `with_enter_leave(true)`.
    /// `Stop` returns Stopped immediately,
    /// without synthesizing pending Leave events. Callback errors propagate
    /// without replay. Callbacks run outside backend locks and may reenter.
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
    /// let options = WalkOptions::recursive()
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

    /// Decide which directory listing errors to skip during a walk.
    ///
    /// The error callback receives the directory path, root-relative depth, and
    /// its error. Permission-denied, not-found and not-a-directory listing errors
    /// may be reported and skipped with Continue, or stop with Break. The caller
    /// records any desired failure exit status. Continued failures still produce
    /// the directory's Leave event in lifecycle mode. Events are never replayed.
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
    /// Empty directories produce pages but no entry callbacks.
    fn walk_entries(
        &self,
        paths: &[impl AsRef<Path>],
        options: crate::api::ListDirOptions,
        mut callback: impl FnMut(usize, &crate::api::DirEntry) -> Result<std::ops::ControlFlow<()>>,
    ) -> std::result::Result<Vec<crate::api::TraversalCompletion>, crate::IndexedError> {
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
    /// For individual entry events, use [`Self::walk`].
    ///
    /// If any root fails, this returns the first error in input order.
    /// Use [`Vfsi::vlistdirs`] to keep each root's outcome.
    fn walk_pages<C: Into<crate::api::ListDirControl>>(
        &self,
        paths: &[impl AsRef<Path>],
        options: crate::api::ListDirOptions,
        mut callback: impl FnMut(usize, DirectoryListing) -> Result<C>,
    ) -> std::result::Result<Vec<crate::api::TraversalCompletion>, crate::IndexedError> {
        // Keep the roots stable across backend dispatch and every callback.
        let roots: Vec<&Path> = paths.iter().map(AsRef::as_ref).collect();
        // Empty directories also deliver a root page. Track input slots
        // separately because roots can repeat and pages can interleave.
        let mut roots_seen = DeliveryHistory::new(paths.len(), false);
        let seen = roots_seen.states();
        let mut stopped_by = None;
        let (_, result) = checked_pages(self, &roots, options, |index, page| {
            let root = page.path == roots[index];
            let control = callback(index, page)?.into();
            if control == crate::api::ListDirControl::Stop {
                stopped_by = Some(index);
            }
            seen[index] |= root;
            Ok(control)
        });
        let completions = crate::internal::collect_vec_result(result, paths.len())?;
        for (index, completion) in completions.iter().enumerate() {
            // A stop also cancels unfinished siblings, but previously completed
            // roots keep their results.
            let valid = match completion {
                crate::api::TraversalCompletion::Complete => {
                    seen[index] && stopped_by != Some(index)
                }
                crate::api::TraversalCompletion::Stopped => stopped_by.is_some(),
            };
            if !valid {
                return Err(crate::IndexedError::at(
                    index,
                    crate::internal::errors::invalid_reply(
                        "inconsistent directory traversal completion",
                    ),
                ));
            }
        }
        Ok(completions)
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
    /// fs.walk_tree_ordered(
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
    fn walk_tree_ordered(
        &self,
        root: impl AsRef<Path>,
        options: crate::api::ListDirOptions,
        mut order: impl FnMut(&crate::api::DirEntry, &crate::api::DirEntry) -> std::cmp::Ordering,
        mut descend: impl FnMut(&crate::api::DirEntry) -> bool,
        mut visitor: impl FnMut(DirectoryListing, usize) -> Result<crate::api::WalkControl>,
    ) -> Result<crate::api::TraversalCompletion> {
        let options = options.walk_options(self.limits());
        let root = root.as_ref();
        let mut budget = crate::internal::TraversalBudget::new(
            options.max_entries_or(crate::api::DEFAULT_DIRECTORY_MAX_ENTRIES),
            options.max_path_bytes_or(crate::api::DEFAULT_DIRECTORY_MAX_PATH_BYTES),
        );
        budget.charge(root)?;
        let mut pending = vec![(root.to_path_buf(), 0usize, None)];
        while let Some((path, depth, cursor)) = pending.pop() {
            let (mut entries, mut seeds) = self.list_with_cursors(
                &path,
                cursor,
                budget.remaining_options(
                    options
                        .with_recursive(false)
                        // Native child seeds resolve relative to the observed
                        // parent; path-only fallback must reject swapped symlinks.
                        .with_allow_symlink_components(
                            depth == 0 && options.allow_symlink_components(),
                        )
                        .without_following_final_symlink(),
                ),
            )?;
            for entry in &entries {
                budget.charge(entry.path()).map_err(|error| {
                    crate::internal::errors::with_context(error, "walk_tree_ordered", entry.path())
                })?;
            }
            entries.sort_by(&mut order);
            let listing = DirectoryListing { path, entries };
            // Stage directly on the DFS stack. Run descend in listing order
            // and reverse only this directory's children after visitor approval.
            let start = pending.len();
            for entry in &listing.entries {
                if entry.attrs().is_dir() && descend(entry) {
                    pending.push((
                        entry.path().to_owned(),
                        depth + 1,
                        seeds.remove(entry.path()),
                    ));
                }
            }
            match visitor(listing, depth)? {
                crate::api::WalkControl::Stop => {
                    return Ok(crate::api::TraversalCompletion::Stopped);
                }
                crate::api::WalkControl::SkipSubtree => pending.truncate(start),
                crate::api::WalkControl::Continue => {}
            }
            if pending.len() == start {
                continue;
            }
            if depth >= options.max_depth_or(Default::default()).get() {
                if !options.truncate_at_max_depth() {
                    return Err(crate::internal::errors::with_context(
                        std::io::Error::from_raw_os_error(libc::EFBIG),
                        "walk_tree_ordered",
                        &pending[start].0,
                    ));
                }
                pending.truncate(start);
            } else {
                pending[start..].reverse();
            }
        }
        Ok(crate::api::TraversalCompletion::Complete)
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
    /// # fn example(fs: &impl Vfsi) -> std::result::Result<(), vfsi_core::IndexedError> {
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
    fn open_files(
        &self,
        paths: &[impl AsRef<Path>],
    ) -> std::result::Result<Vec<Self::File>, crate::IndexedError> {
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
    /// # fn example(fs: &impl Vfsi) -> Result<(), vfsi_core::IndexedError> {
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
    ) -> std::result::Result<Vec<Self::File>, crate::IndexedError> {
        let requests: Vec<_> = paths
            .iter()
            .map(|path| options.request(path.as_ref()))
            .collect();
        self.open_batch(&requests)
    }

    /// Open files with individual flags and permissions for each request.
    ///
    /// If any open fails, this reports the first error in input order and
    /// attempts to close every file that opened successfully. Dropping the
    /// handles takes care of any remaining cleanup on a best-effort basis.
    ///
    /// Files already created or truncated stay that way. Use [`Vfsi::vopen`]
    /// to keep each handle or error and decide how to proceed.
    fn open_batch(
        &self,
        requests: &[OpenOp],
    ) -> std::result::Result<Vec<Self::File>, crate::IndexedError> {
        let outcomes = self
            .vopen(requests)
            .map_err(crate::IndexedError::unattributed)?;
        let bad_count = outcomes.len() != requests.len();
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
    /// # fn example(fs: &impl Vfsi) -> std::result::Result<(), vfsi_core::IndexedError> {
    /// let file = fs.create("/output")
    ///     .map_err(vfsi_core::IndexedError::unattributed)?;
    /// let writes = [WriteOp::at(&file, 0, b"complete contents")];
    /// let options = WriteOptions::new().with_write_all(true);
    /// let result = fs.write_batch(&writes, options);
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
    fn create_files(
        &self,
        paths: &[impl AsRef<Path>],
    ) -> std::result::Result<Vec<Self::File>, crate::IndexedError> {
        self.open_files_with_options(paths, OpenOptions::create_or_truncate())
    }

    /// Close multiple files and consume their handles.
    ///
    /// On failure, dropping the handles attempts any remaining cleanup. Use
    /// [`Vfsi::vclose`] to retain handles whose close failed. To request durable
    /// writes, call [`Self::sync_data`] or [`Self::sync_all`] before closing.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> std::result::Result<(), vfsi_core::IndexedError> {
    /// let files = fs.open_files(&["/config", "/manifest"])?;
    /// fs.close_files(files)?; // Report close errors.
    /// # Ok(())
    /// # }
    /// ```
    fn close_files(
        &self,
        mut files: Vec<Self::File>,
    ) -> std::result::Result<(), crate::IndexedError> {
        self.close_files_mut(&mut files)
    }

    /// Close files in place while retaining ownership of the handles.
    ///
    /// Failed handles remain available for cleanup. This returns the first error in input order
    /// after processing the batch. Use [`Self::close_files`] to give up all handles.
    fn close_files_mut(
        &self,
        files: &mut [Self::File],
    ) -> std::result::Result<(), crate::IndexedError> {
        crate::internal::collect_vec_result(self.vclose(files), files.len()).map(|_| ())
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
        let mut callback = callback;
        single_completion(
            self.stream_files_with_options(&[path], options, |_, offset, data| {
                callback(offset, data)
            })
            .map_err(crate::IndexedError::into_cause)?,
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
    /// # fn example(fs: &impl Vfsi) -> Result<(), vfsi_core::IndexedError> {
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
    ) -> std::result::Result<Vec<crate::api::StreamCompletion>, crate::IndexedError> {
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
        mut callback: impl FnMut(usize, u64, &[u8]) -> Result<std::ops::ControlFlow<()>>,
    ) -> std::result::Result<Vec<crate::api::StreamCompletion>, crate::IndexedError> {
        use crate::api::StreamCompletion;
        // Track the next accepted offset per file. None prevents any further
        // delivery for a rejected file. Keep small streams allocation-free.
        let mut history = DeliveryHistory::new(paths.len(), Some(0u64));
        let offsets = history.states();
        let mut stopped_by = None;
        let mut invalid_index = false;
        let mut result = self.vstream(paths, options, |index, offset, data| {
            if invalid_index || index >= paths.len() {
                invalid_index = true;
                return Err(crate::internal::errors::invalid_reply(
                    "invalid stream input index",
                ));
            }
            let expected = offsets[index].take();
            if stopped_by.is_some()
                || expected != Some(offset)
                || data.is_empty()
                || data.len() > options.chunk_size()
            {
                return Err(crate::internal::errors::invalid_reply(
                    "unexpected stream offset or chunk size",
                ));
            }
            let next = offset
                .checked_add(data.len() as u64)
                .ok_or_else(|| crate::internal::errors::invalid_reply("stream offset overflow"))?;
            let control = callback(index, offset, data)?;
            offsets[index] = Some(next);
            if control.is_break() {
                stopped_by = Some(index);
            }
            Ok(control)
        });
        if invalid_index {
            return Err(crate::IndexedError::unattributed(
                crate::internal::errors::invalid_reply("invalid stream input index"),
            ));
        }
        if let Ok(slots) = &mut result {
            for (index, (offset, slot)) in offsets.iter().zip(slots).enumerate() {
                let inconsistent = match slot {
                    Ok(StreamCompletion::Complete) => offset.is_none() || stopped_by == Some(index),
                    Ok(StreamCompletion::Stopped { next_offset }) => {
                        stopped_by.is_none() || *offset != Some(*next_offset)
                    }
                    Err(error) => {
                        *offset != Some(0) && error.state() == crate::FailureState::NotAttempted
                    }
                };
                if inconsistent {
                    *slot = Err(crate::OpError::unknown(
                        crate::internal::errors::invalid_reply(
                            "outcome contradicts stream delivery",
                        ),
                        None,
                    ));
                }
            }
        }
        crate::internal::collect_vec_result(result, paths.len())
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
        self.create_dir_batch(&[CreateDirOp::new(path, mode)])
            .map_err(crate::IndexedError::into_cause)
    }

    /// Create multiple independent directories with default permissions.
    ///
    /// Each parent must already exist. Use [`Self::create_dir_batch`] for per-path modes.
    fn create_dirs(
        &self,
        paths: &[impl AsRef<Path>],
    ) -> std::result::Result<(), crate::IndexedError> {
        let requests: Vec<_> = paths
            .iter()
            .map(|path| CreateDirOp::new(path, 0o777))
            .collect();
        self.create_dir_batch(&requests)
    }

    /// Create independent directories with a separate mode for each.
    ///
    /// This calls [`Vfsi::vmkdir`] once and returns the first error in input order. Later
    /// directories may already exist after a failure. There is no retry or rollback.
    fn create_dir_batch(
        &self,
        directories: &[CreateDirOp<impl AsRef<Path>>],
    ) -> std::result::Result<(), crate::IndexedError> {
        crate::internal::collect_vec_result(self.vmkdir(directories), directories.len()).map(|_| ())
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
        if matches!(path.components().next(), Some(Component::Prefix(_))) {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }

        // Usually only the leaf is missing. Keep parent references in order,
        // though: a/../b must still create a before resolving b.
        if path.file_name().is_some() && !path.components().any(|part| part == Component::ParentDir)
        {
            match create_or_check_directory(self, path) {
                Err(error)
                    if error.kind() == std::io::ErrorKind::NotFound
                        && path.parent().and_then(Path::file_name).is_some() => {}
                result => return result,
            }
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
        self.copy_files_with_options(&[(source, destination)], options)
            .map_err(crate::IndexedError::into_cause)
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
    /// # fn example(fs: &impl Vfsi) -> std::result::Result<(), vfsi_core::IndexedError> {
    /// fs.copy_files(&[("/in/a", "/out/a"), ("/in/b", "/out/b")])?;
    /// # Ok(())
    /// # }
    /// ```
    fn copy_files(
        &self,
        pairs: &[(impl AsRef<Path>, impl AsRef<Path>)],
    ) -> std::result::Result<(), crate::IndexedError> {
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
    ) -> std::result::Result<(), crate::IndexedError> {
        crate::internal::collect_vec_result(self.vcopy(pairs, options), pairs.len()).map(|_| ())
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
        self.rename_paths(&[(source, destination)])
            .map_err(crate::IndexedError::into_cause)
    }

    /// Move multiple entries using the default replacement rules.
    ///
    /// Each `(source, destination)` pair follows the rules of [`Self::rename`].
    ///
    /// Returns the first error in input order. Other renames may have succeeded.
    /// Use [`Vfsi::vrename`] to keep each outcome.
    fn rename_paths(
        &self,
        pairs: &[(impl AsRef<Path>, impl AsRef<Path>)],
    ) -> std::result::Result<(), crate::IndexedError> {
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
    ) -> std::result::Result<(), crate::IndexedError> {
        crate::internal::collect_vec_result(self.vrename(pairs, options), pairs.len()).map(|_| ())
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
        self.remove_paths(&[path])
            .map_err(crate::IndexedError::into_cause)
    }

    /// Remove a file or symlink after checking that it is not a directory.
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
        let path = path.as_ref();
        if self.symlink_attrs(path)?.is_dir() {
            return Err(crate::internal::errors::with_context(
                std::io::Error::from_raw_os_error((crate::ERR_ISDIR) as i32),
                "remove_file",
                path,
            ));
        }
        self.remove(path)
    }

    /// Remove one empty directory after checking its type.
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
        let path = path.as_ref();
        require_directory(self, path, "remove_dir")?;
        self.remove(path)
    }

    /// Remove multiple entries without descending into directories.
    ///
    /// Returns the first error in input order. Other inputs may have succeeded. Use
    /// [`Self::remove_paths_with_options`] for recursive removal.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> Result<(), vfsi_core::IndexedError> {
    /// fs.remove_paths(&["/tmp/a", "/tmp/b"])?;
    /// # Ok(())
    /// # }
    /// ```
    fn remove_paths(
        &self,
        paths: &[impl AsRef<Path>],
    ) -> std::result::Result<(), crate::IndexedError> {
        self.remove_paths_with_options(paths, crate::RemoveOptions::new())
    }

    /// Select a shared removal mode and error policy for multiple paths.
    ///
    /// Choose [`RemoveMode::Entry`](crate::api::RemoveMode::Entry) for files,
    /// symlinks and empty directories. `Tree` also removes nonempty directories
    /// recursively. `Contents` empties directories and keeps their roots.
    ///
    /// Other paths can succeed even when the call returns an error. Changes
    /// are not rolled back. Use [`Vfsi::vremove`] for per-path outcomes.
    ///
    /// ```no_run
    /// use vfsi_core::api::{RemoveMode, RemoveOptions, Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> Result<(), vfsi_core::IndexedError> {
    /// let paths = ["/scratch-1", "/scratch-2"];
    /// fs.remove_paths_with_options(&paths, RemoveOptions::new().with_mode(RemoveMode::Contents))?;
    /// # Ok(())
    /// # }
    /// ```
    fn remove_paths_with_options(
        &self,
        paths: &[impl AsRef<Path>],
        options: crate::RemoveOptions,
    ) -> std::result::Result<(), crate::IndexedError> {
        crate::internal::collect_vec_result(self.vremove(paths, options), paths.len()).map(|_| ())
    }

    /// Recursively delete a directory and its descendants.
    ///
    /// Traversal never follows directory symlinks.
    ///
    /// A failure can leave part of the tree in place. Use trusted ancestor
    /// paths because concurrent path changes can redirect path-based operations.
    /// Use [`Self::remove_tree_with_options`] to tune recursive removal
    /// or [`Self::remove_paths_with_options`] with `RemoveMode::Tree` for several roots.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    /// fs.remove_tree("/scratch/build")?;
    /// # Ok(())
    /// # }
    /// ```
    fn remove_tree(&self, path: impl AsRef<Path>) -> Result<()> {
        self.remove_tree_with_options(path, crate::api::RemoveOptions::new())
    }

    /// Delete a directory tree with custom batching, retries, or error handling.
    ///
    /// As with [`Self::remove_tree`], a symlink at the root is rejected.
    fn remove_tree_with_options(
        &self,
        path: impl AsRef<Path>,
        options: crate::api::RemoveOptions,
    ) -> Result<()> {
        let path = path.as_ref();
        require_directory(self, path, "remove_tree")?;
        self.remove_paths_with_options(&[path], options.with_mode(crate::api::RemoveMode::Tree))
            .map_err(crate::IndexedError::into_cause)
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
    /// [`Self::remove_paths_with_options`] with `RemoveMode::Contents`.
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
        self.empty_tree_with_options(path, crate::api::RemoveOptions::new())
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
        let path = path.as_ref();
        require_directory(self, path, "empty_tree")?;
        self.remove_paths_with_options(&[path], options.with_mode(crate::api::RemoveMode::Contents))
            .map_err(crate::IndexedError::into_cause)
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
        self.touch_targets(&[target])
            .map_err(crate::IndexedError::into_cause)
    }

    /// Set multiple files’ modification times to the same client timestamp.
    ///
    /// Each target follows the same rules as [`Self::touch`]. Returns the first
    /// error in input order, even if later updates succeeded. Use [`Vfsi::vsetattrs`]
    /// to keep each outcome or to supply individual timestamps.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> std::result::Result<(), vfsi_core::IndexedError> {
    /// fs.touch_targets(&["/a.csv", "/b.csv"])?;
    /// # Ok(())
    /// # }
    /// ```
    fn touch_targets(
        &self,
        targets: &[impl AsTarget<Self::File>],
    ) -> std::result::Result<(), crate::IndexedError> {
        update_targets(
            self,
            targets,
            SetAttrsOp::new(()).modified(std::time::SystemTime::now()),
        )
    }

    /// Shrink or extend a file to the requested length.
    fn truncate(&self, target: impl AsTarget<Self::File>, len: u64) -> Result<()> {
        self.truncate_targets(&[target], len)
            .map_err(crate::IndexedError::into_cause)
    }

    /// Shrink or extend multiple files to the same length.
    ///
    /// A length of zero empties each file. Open handles require write access.
    /// Paths follow the final symlink.
    /// Returns the first error in input order. Later changes may have succeeded.
    /// Use [`Vfsi::vsetattrs`] to inspect every outcome.
    fn truncate_targets(
        &self,
        targets: &[impl AsTarget<Self::File>],
        len: u64,
    ) -> std::result::Result<(), crate::IndexedError> {
        update_targets(self, targets, SetAttrsOp::new(()).len(len))
    }

    /// Change the permissions of a path or open file.
    fn chmod(
        &self,
        target: impl AsTarget<Self::File>,
        permissions: crate::api::Permissions,
    ) -> Result<()> {
        self.chmod_targets(&[target], permissions)
            .map_err(crate::IndexedError::into_cause)
    }

    /// Apply the same permissions to multiple paths or open files.
    ///
    /// Paths follow the final symlink.
    /// Returns the first error in input order. Later changes may have succeeded.
    /// Use [`Vfsi::vsetattrs`] to inspect every outcome.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Permissions, Target, Vfsi, VfsiExt};
    /// # fn example<F: Vfsi>(fs: &F, file: &F::File) -> Result<(), vfsi_core::IndexedError> {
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
    ) -> std::result::Result<(), crate::IndexedError> {
        update_targets(self, targets, SetAttrsOp::new(()).permissions(permissions))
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
        self.chown_targets(&[target], uid, gid)
            .map_err(crate::IndexedError::into_cause)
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
    ) -> std::result::Result<(), crate::IndexedError> {
        let mut op = SetAttrsOp::new(());
        if let Some(uid) = uid {
            op = op.uid(uid);
        }
        if let Some(gid) = gid {
            op = op.gid(gid);
        }
        update_targets(self, targets, op)
    }

    /// Apply individual metadata changes to multiple paths or handles.
    ///
    /// This calls [`Vfsi::vsetattrs`] once and returns the first error in input order. Later
    /// changes may already have taken effect. Check the results before retrying.
    fn set_attrs_batch(
        &self,
        updates: &[SetAttrsOp<impl AsTarget<Self::File>>],
    ) -> std::result::Result<(), crate::IndexedError> {
        crate::internal::collect_vec_result(self.vsetattrs(updates), updates.len()).map(|_| ())
    }

    // Work with links -------------------------------------------------------------
    // Create hard or symbolic links, or read the target stored in a symlink.

    /// Create one symbolic link to the supplied target.
    ///
    /// For multiple pairs, use [`Self::symlinks`].
    fn symlink(&self, target: impl AsRef<Path>, link: impl AsRef<Path>) -> Result<()> {
        self.symlinks(&[(target, link)])
            .map_err(crate::IndexedError::into_cause)
    }

    /// Create symbolic links from `(target, link)` pairs.
    ///
    /// This returns the first error in input order. Later links may already exist. Use
    /// [`Vfsi::vsymlink`] to check each outcome before retrying.
    fn symlinks(
        &self,
        pairs: &[(impl AsRef<Path>, impl AsRef<Path>)],
    ) -> std::result::Result<(), crate::IndexedError> {
        crate::internal::collect_vec_result(self.vsymlink(pairs), pairs.len()).map(|_| ())
    }

    /// Read the target stored in one symbolic link.
    ///
    /// For multiple paths, use [`Self::read_links`].
    fn read_link(&self, path: impl AsRef<Path>) -> Result<std::path::PathBuf> {
        let mut targets = self
            .read_links(&[path])
            .map_err(crate::IndexedError::into_cause)?;
        Ok(targets.pop().expect("validated readlink count"))
    }

    /// Read symbolic link targets in input order.
    ///
    /// This returns the first error in input order. Use [`Vfsi::vreadlink`] to keep successful
    /// results alongside failures.
    fn read_links(
        &self,
        paths: &[impl AsRef<Path>],
    ) -> std::result::Result<Vec<std::path::PathBuf>, crate::IndexedError> {
        crate::internal::collect_vec_result(self.vreadlink(paths), paths.len())
    }

    /// Create another name for an existing file.
    ///
    /// For multiple pairs, use [`Self::hard_links`].
    fn hard_link(&self, source: impl AsRef<Path>, link: impl AsRef<Path>) -> Result<()> {
        self.hard_links(&[(source, link)])
            .map_err(crate::IndexedError::into_cause)
    }

    /// Create hard links from `(source, link)` pairs.
    ///
    /// This returns the first error in input order. Later links may already exist. Use
    /// [`Vfsi::vhardlink`] to check each outcome before retrying.
    fn hard_links(
        &self,
        pairs: &[(impl AsRef<Path>, impl AsRef<Path>)],
    ) -> std::result::Result<(), crate::IndexedError> {
        crate::internal::collect_vec_result(self.vhardlink(pairs), pairs.len()).map(|_| ())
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
    /// If a write acknowledges a prefix and then fails, `write` returns the short count. The
    /// next I/O, flush, or seek reports the saved error. A nonempty `write_all` also reports a
    /// failure after full acknowledgment. If the actual append offset is unknown, reestablish
    /// the cursor with an absolute or end-relative seek after observing the error. Uncertain
    /// writes without confirmed progress and malformed write replies also leave the cursor
    /// unresolved.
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
        self.sync_files(&[file], crate::api::SyncMode::Data)
            .map_err(crate::IndexedError::into_cause)
    }

    /// Synchronize one open file’s data and metadata.
    fn sync_all(&self, file: &Self::File) -> Result<()> {
        self.sync_files(&[file], crate::api::SyncMode::All)
            .map_err(crate::IndexedError::into_cause)
    }

    /// Synchronize multiple open files with the same sync mode.
    ///
    /// This returns the first error in input order. Flushes can finish in any order. Use
    /// [`Vfsi::vfsync`] to check each outcome before retrying.
    fn sync_files(
        &self,
        files: &[&Self::File],
        mode: crate::api::SyncMode,
    ) -> std::result::Result<(), crate::IndexedError> {
        crate::internal::collect_vec_result(self.vfsync(files, mode), files.len()).map(|_| ())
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
        single_completion(
            self.filesystem_stats_targets(&[target])
                .map_err(crate::IndexedError::into_cause)?,
            "statfs backend",
        )
    }

    /// Query the filesystem for each path or open file in input order.
    ///
    /// This returns the first error in input order. Use [`Vfsi::vstatfs`] to keep successful
    /// results alongside failures.
    fn filesystem_stats_targets(
        &self,
        targets: &[impl AsTarget<Self::File>],
    ) -> std::result::Result<Vec<crate::FilesystemStats>, crate::IndexedError> {
        crate::internal::collect_vec_result(self.vstatfs(targets), targets.len())
    }

    // Source compatibility for the published 0.0.47 coreutils and findutils
    // ports. Retire these delegates once both registry pins use the new API.
    #[doc(hidden)]
    #[deprecated(note = "use attrs_with_options with AttrsOptions::nofollow")]
    fn symlink_attrs_with(
        &self,
        path: impl AsRef<Path>,
        fields: crate::api::Attributes,
    ) -> Result<Attrs> {
        self.attrs_with_options(path.as_ref(), crate::api::AttrsOptions::nofollow(fields))
    }

    #[doc(hidden)]
    #[deprecated(note = "use attrs_targets_with_options")]
    fn attrs_batch(
        &self,
        targets: &[impl AsTarget<Self::File>],
        options: crate::api::AttrsOptions,
    ) -> std::result::Result<Vec<Attrs>, crate::IndexedError> {
        self.attrs_targets_with_options(targets, options)
    }

    #[doc(hidden)]
    #[deprecated(note = "use list")]
    fn read_dir(&self, path: impl AsRef<Path>) -> Result<Vec<crate::api::DirEntry>> {
        self.list(path)
    }

    #[doc(hidden)]
    #[deprecated(note = "use list_with_options")]
    fn read_dir_with_options(
        &self,
        path: impl AsRef<Path>,
        options: crate::api::ListDirOptions,
    ) -> Result<Vec<crate::api::DirEntry>> {
        self.list_with_options(path, options)
    }

    #[doc(hidden)]
    #[deprecated(note = "use list_dirs_each")]
    fn read_dirs_each(
        &self,
        paths: &[impl AsRef<Path>],
        options: crate::api::ListDirOptions,
    ) -> crate::VecResult<DirectoryListing> {
        self.list_dirs_each(paths, options)
    }

    #[doc(hidden)]
    #[deprecated(note = "use list_with_cursors")]
    fn read_dir_with_cursors(
        &self,
        path: impl AsRef<Path>,
        cursor: Option<crate::api::DirectoryCursor>,
        options: crate::api::ListDirOptions,
    ) -> Result<(
        Vec<crate::api::DirEntry>,
        std::collections::HashMap<std::path::PathBuf, crate::api::DirectoryCursor>,
    )> {
        self.list_with_cursors(path, cursor, options)
    }

    #[doc(hidden)]
    #[deprecated(note = "use walk_tree_ordered")]
    fn visit_dirs_ordered(
        &self,
        root: impl AsRef<Path>,
        options: crate::api::ListDirOptions,
        order: impl FnMut(&crate::api::DirEntry, &crate::api::DirEntry) -> std::cmp::Ordering,
        descend: impl FnMut(&crate::api::DirEntry) -> bool,
        visitor: impl FnMut(DirectoryListing, usize) -> Result<crate::api::WalkControl>,
    ) -> Result<crate::api::TraversalCompletion> {
        self.walk_tree_ordered(root, options, order, descend, visitor)
    }

    #[doc(hidden)]
    #[deprecated(note = "use walk_pages")]
    fn visit_dir_pages<C: Into<crate::api::ListDirControl>>(
        &self,
        paths: &[impl AsRef<Path>],
        options: crate::api::ListDirOptions,
        callback: impl FnMut(usize, DirectoryListing) -> Result<C>,
    ) -> std::result::Result<Vec<crate::api::TraversalCompletion>, crate::IndexedError> {
        self.walk_pages(paths, options, callback)
    }
}

impl<C: Vfsi + ?Sized> VfsiExt for C {}

/// Execute a single request, including internal positioned I/O requests.
pub fn open_one<F: Vfsi + ?Sized>(fs: &F, request: OpenOp) -> Result<F::File> {
    let requests = [request];
    fs.open_batch(&requests)
        .map_err(crate::IndexedError::into_cause)
        .and_then(|files| single_completion(files, "vopen"))
        .map_err(|error| crate::internal::errors::with_context(error, "open", requests[0].path()))
}

fn single_completion<T>(mut values: Vec<T>, operation: &'static str) -> Result<T> {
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

fn require_directory<C: Vfsi + ?Sized>(fs: &C, path: &Path, operation: &'static str) -> Result<()> {
    if !fs.symlink_attrs(path)?.is_dir() {
        return Err(crate::internal::errors::with_context(
            std::io::Error::from_raw_os_error((crate::ERR_NOTDIR) as i32),
            operation,
            path,
        ));
    }
    Ok(())
}

fn update_targets<C: Vfsi + ?Sized>(
    client: &C,
    targets: &[impl AsTarget<C::File>],
    change: SetAttrsOp<()>,
) -> std::result::Result<(), crate::IndexedError> {
    if targets.is_empty() {
        return Ok(());
    }
    // Scalar helpers also come through here. Keep their descriptor on the stack.
    if let [target] = targets {
        return client.set_attrs_batch(&[change.with_target(target.as_target())]);
    }
    let updates: Vec<_> = targets
        .iter()
        .map(|target| change.with_target(target.as_target()))
        .collect();
    client.set_attrs_batch(&updates)
}

fn attrs_query<C: Vfsi + ?Sized>(
    client: &C,
    target: impl AsTarget<C::File>,
    options: crate::api::AttrsOptions,
    operation: &'static str,
) -> Result<Attrs> {
    let target = target.as_target();
    let path = match target {
        crate::Target::Path(path) => path,
        crate::Target::File(file) => file.path(),
    };
    let results = client
        .attrs_targets_with_options(&[target], options)
        .map_err(crate::IndexedError::into_cause)
        .map_err(|error| crate::internal::errors::with_context(error, operation, path))?;
    single_completion(results, "vgetattrs")
        .map_err(|error| crate::internal::errors::with_context(error, operation, path))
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
