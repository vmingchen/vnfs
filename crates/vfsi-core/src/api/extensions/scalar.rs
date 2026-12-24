use super::*;

/// Operate on one file, target, or pair at a time.
///
/// Import this trait explicitly when one operation depends on another.
/// When several inputs are known up front, [`VfsiExt`] can batch them.
/// Tree operations such as [`VfsiExt::tree`] already batch work from one root.
///
/// ```no_run
/// use vfsi_core::{ScalarExt, Vfsi};
/// # fn example(fs: &impl Vfsi) -> vfsi_core::IoResult<()> {
/// let config = fs.read("config.toml")?;
/// # Ok(())
/// # }
/// ```
///
/// ```compile_fail,E0599
/// use vfsi_core::api::prelude::*;
/// fn missing_import(fs: &impl Vfsi) {
///     let _ = fs.read("config.toml");
/// }
/// ```
pub trait ScalarExt: Vfsi {
    /// Read one complete file as bytes.
    ///
    /// The file must fit the client's read budget. Use [`VfsiExt::vread`] for
    /// several small files or [`Self::stream`] for a large file.
    fn read(&self, path: impl AsRef<Path>) -> IoResult<Vec<u8>> {
        self.read_with(path, crate::api::ReadOptions::default())
    }

    /// Read one file as bytes with a custom size limit.
    ///
    /// For multiple inputs, use [`VfsiExt::vread_with`].
    fn read_with(
        &self,
        path: impl AsRef<Path>,
        options: crate::api::ReadOptions,
    ) -> IoResult<Vec<u8>> {
        let path = path.as_ref();
        single_path_result(self.vread_with(&[path], options), "read", path)
    }

    /// Read one complete file as UTF-8 text.
    ///
    /// Invalid UTF-8 returns [`InvalidData`](std::io::ErrorKind::InvalidData).
    /// For several files, use [`VfsiExt::vread_to_strings`].
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, ScalarExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::IoResult<()> {
    /// let text = fs.read_to_string("/config")?;
    /// println!("{text}");
    /// # Ok(())
    /// # }
    /// ```
    fn read_to_string(&self, path: impl AsRef<Path>) -> IoResult<String> {
        self.read_to_string_with(path, crate::api::ReadOptions::default())
    }

    /// Read one UTF-8 file with a custom byte budget.
    ///
    /// [`ReadOptions::new`](crate::api::ReadOptions::new) inherits the client limit.
    /// For several files, use [`VfsiExt::vread_to_strings_with`].
    ///
    /// ```no_run
    /// use std::num::NonZeroUsize;
    /// use vfsi_core::api::{ReadOptions, Vfsi, ScalarExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::IoResult<()> {
    /// let limit = NonZeroUsize::new(4096).unwrap();
    /// let options = ReadOptions::new().with_max_total_bytes(limit);
    /// let text = fs.read_to_string_with("/config", options)?;
    /// println!("{text}");
    /// # Ok(())
    /// # }
    /// ```
    fn read_to_string_with(
        &self,
        path: impl AsRef<Path>,
        options: crate::api::ReadOptions,
    ) -> IoResult<String> {
        let path = path.as_ref();
        let bytes = self.read_with(path, options)?;
        reads::decode_utf8(bytes, "read_to_string", path)
    }

    /// Create or truncate one file and write its contents directly.
    ///
    /// The parent directory must exist. The file is truncated when opened and
    /// closed after writing. An error can leave an empty or partially written
    /// file. Use an explicit handle for exclusive creation or to sync before
    /// closing. Use [`VfsiExt::vwrite`] for several files or [`Self::replace`]
    /// to publish complete contents atomically.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, ScalarExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::IoResult<()> {
    /// fs.write("/output", b"replacement contents")?;
    /// # Ok(())
    /// # }
    /// ```
    fn write(&self, path: impl AsRef<Path>, data: &[u8]) -> IoResult<()> {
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
            self.vwrite_ops_each(writes.as_slice(), options),
            &writes,
            options,
            true,
        ));
        let close_result = file.close();
        result?;
        close_result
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
    /// Use [`Self::replace_with`] to change permissions or sync the file.
    /// Atomic visibility does not guarantee crash durability. A lost rename
    /// reply can mean the destination changed even if the call returned an error.
    ///
    /// Concurrent writers use exclusive temporary files. The last successful
    /// rename wins. Use a stable parent directory where other processes cannot
    /// tamper with temporary entries. Cleanup after an error is best effort.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, ScalarExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::IoResult<()> {
    /// fs.replace("/config.toml", b"enabled = true")?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// For multiple inputs, use [`VfsiExt::vreplace`].
    fn replace(&self, path: impl AsRef<Path>, data: &[u8]) -> IoResult<()> {
        self.replace_with(path, data, crate::api::ReplaceOptions::new())
    }

    /// Replace one file atomically with custom permissions, sync, and overwrite settings.
    ///
    /// See [`Self::replace`] for the publication and cleanup guarantees.
    ///
    /// For multiple inputs, use [`VfsiExt::vreplace_with`].
    fn replace_with(
        &self,
        path: impl AsRef<Path>,
        data: &[u8],
        options: crate::api::ReplaceOptions,
    ) -> IoResult<()> {
        scalar(self.vreplace_with(&[(path, data)], options))
    }

    /// Read file attributes like `stat(2)` for a path or `fstat(2)` for an open file.
    ///
    /// Paths follow the final symlink. Use [`Self::attrs_nofollow`] to inspect
    /// the link itself. To query a file after a rename, pass its open handle
    /// with [`crate::api::Target::opened`]. Missing fields return `None`.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, ScalarExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::IoResult<()> {
    /// let attrs = fs.attrs("/file-1")?;
    /// println!("{:?} bytes; directory={}", attrs.len(), attrs.is_dir());
    /// # Ok(())
    /// # }
    /// ```
    #[doc(alias = "stat", alias = "fstat")]
    ///
    /// For multiple inputs, use [`VfsiExt::vattrs`].
    fn attrs(&self, path: impl AsTarget<Self::File>) -> IoResult<Attrs> {
        attrs_query(self, path, crate::api::AttrsOptions::new(), "attrs")
    }

    /// Read attributes without following the final symlink, like `lstat(2)`.
    ///
    /// A dangling symlink returns the link's own attributes. Other files and
    /// directories behave as with [`Self::attrs`]. Ancestor components can still
    /// follow symlinks.
    ///
    /// To select specific fields, use [`Self::attrs_with`] with
    /// [`AttrsOptions::nofollow`](crate::api::AttrsOptions::nofollow).
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, ScalarExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::IoResult<()> {
    /// let attrs = fs.attrs_nofollow("/link-or-file")?;
    /// println!("symlink={}", attrs.is_symlink());
    /// # Ok(())
    /// # }
    /// ```
    #[doc(alias = "lstat")]
    ///
    /// For multiple inputs, use [`VfsiExt::vattrs_nofollow`].
    fn attrs_nofollow(&self, path: impl AsRef<Path>) -> IoResult<Attrs> {
        attrs_query(
            self,
            path,
            crate::api::AttrsOptions::nofollow(crate::api::Attributes::stat()),
            "attrs_nofollow",
        )
    }

    /// Select metadata fields and symlink handling for one target.
    ///
    /// Pass an `Attributes` mask directly to follow the final symlink, or
    /// `AttrsOptions` to control symlink handling and required fields.
    /// The backend may also request type and size. Optional fields can be
    /// absent, so check their `Option` values or use [`Attrs::require`].
    /// Use [`VfsiExt::vattrs_with`] for several paths or handles.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Attributes, AttrsOptions, Vfsi, ScalarExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::IoResult<()> {
    /// let fields = Attributes::MODE | Attributes::BLOCKS;
    /// let attrs = fs.attrs_with("/file-1", fields)?;
    /// let link = fs.attrs_with("/link", AttrsOptions::nofollow(fields))?;
    /// # let _ = link;
    /// if let Some(blocks) = attrs.blocks() {
    ///     println!("allocated blocks: {blocks}");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn attrs_with(
        &self,
        path: impl AsTarget<Self::File>,
        options: impl Into<crate::api::AttrsOptions>,
    ) -> IoResult<Attrs> {
        attrs_query(self, path, options.into(), "attrs_with_options")
    }

    /// Collect the immediate children of one directory.
    ///
    /// The listing must fit the client's entry and path-byte limits. Use
    /// [`VfsiExt::vlist`] for multiple directories or [`VfsiExt::walk_pages`]
    /// to process large listings a page at a time.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, ScalarExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::IoResult<()> {
    /// for entry in fs.list("/input")? {
    ///     println!("{}", entry.path().display());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn list(&self, path: impl AsRef<Path>) -> IoResult<Vec<crate::api::DirEntry>> {
        self.list_with(path, crate::api::ListDirOptions::new())
    }

    /// List one directory with selected metadata and custom limits.
    ///
    /// This always lists immediate children. Use [`VfsiExt::tree_with`]
    /// to include descendants or [`VfsiExt::vlist_with`] to share
    /// a budget across several shallow listings.
    ///
    /// ```no_run
    /// use vfsi_core::api::{ListDirOptions, Vfsi, ScalarExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::IoResult<()> {
    /// let options = ListDirOptions::new().with_max_entries(100);
    /// let entries = fs.list_with("/input", options)?;
    /// println!("{} entries", entries.len());
    /// # Ok(())
    /// # }
    /// ```
    fn list_with(
        &self,
        path: impl AsRef<Path>,
        options: impl Into<crate::api::ListDirOptions>,
    ) -> IoResult<Vec<crate::api::DirEntry>> {
        let options = options.into();
        let path = path.as_ref();
        Ok(single_path_result(collect_shallow(self, &[path], options), "list", path)?.entries)
    }

    /// Open an existing file for reading.
    ///
    /// Use [`VfsiExt::std_io`] for a cursor or [`Vfsi::vread_ops_each`] to read at explicit
    /// offsets. Use [`Self::open_with`] for other access modes and
    /// [`VfsiExt::vopen_ops`] to open several files together.
    ///
    /// ```no_run
    /// use vfsi_core::api::{OpenedFile, ReadOp, Vfsi, ScalarExt, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::VResult<()> {
    /// let file = fs.open("/config").map_err(vfsi_core::IndexedError::unattributed)?;
    /// let mut header = [0_u8; 128];
    /// let reads = [ReadOp::into(&file, 0, &mut header)];
    /// let result = fs.vread_ops(reads, Default::default());
    /// let close = file.close().map_err(vfsi_core::IndexedError::unattributed);
    /// let bytes = result?[0].bytes_read();
    /// close?;
    /// println!("read {bytes} bytes");
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// For multiple inputs, use [`VfsiExt::vopen`].
    fn open(&self, path: impl AsRef<Path>) -> IoResult<Self::File> {
        self.open_with(path, OpenOptions::new().with_read(true))
    }

    /// Open one file with explicit flags and creation permissions.
    ///
    /// Use [`VfsiExt::vopen_with`] to reuse these settings across paths.
    ///
    /// ```no_run
    /// use vfsi_core::api::{OpenedFile, OpenOptions, Vfsi, ScalarExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::IoResult<()> {
    /// let options = OpenOptions::new()
    ///     .with_write(true)
    ///     .with_create_new(true)
    ///     .with_mode(0o600);
    /// let file = fs.open_with("/new-file", options)?;
    /// file.close()?;
    /// # Ok(())
    /// # }
    /// ```
    fn open_with(&self, path: impl AsRef<Path>, options: OpenOptions) -> IoResult<Self::File> {
        open_one(self, options.request(path.as_ref()))
    }

    /// Create a new file for writing and fail if the name exists.
    ///
    /// Shorthand for [`Self::open_with`] with `WRITE | CREATE_NEW`. The parent
    /// must exist. Unlike [`std::fs::File::create`], this returns `AlreadyExists`
    /// for an existing name and leaves its contents intact. To truncate on open,
    /// use [`Self::open_with`] with `WRITE | CREATE | TRUNCATE`.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, ScalarExt, VfsiExt, OpenedFile, WriteOp, WriteOptions};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::VResult<()> {
    /// let file = fs.create("/new-output")
    ///     .map_err(vfsi_core::IndexedError::unattributed)?;
    /// let writes = [WriteOp::at(&file, 0, b"complete contents")];
    /// let options = WriteOptions::new().with_write_all(true);
    /// let result = fs.vwrite_ops(writes, options);
    /// let close = file.close().map_err(vfsi_core::IndexedError::unattributed);
    /// result?;
    /// close?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// For multiple inputs, use [`VfsiExt::vcreate`].
    fn create(&self, path: impl AsRef<Path>) -> IoResult<Self::File> {
        self.open_with(path, OpenOptions::exclusive_write())
    }

    /// Stream one file with the client’s default chunk size.
    ///
    /// Each [`StreamChunk`](crate::api::StreamChunk) carries its offset, borrowed
    /// data, and an EOF flag. Process the final bytes before checking `chunk.eof`.
    /// An empty file produces one empty EOF chunk.
    ///
    /// The callback runs outside the backend lock. Return `Ok(ControlFlow::Break(()))`
    /// to stop after a chunk and get the next byte offset. Use
    /// [`Self::stream_with`] to set a chunk size for this call.
    /// Use [`VfsiExt::vstream`] for several paths or [`Vfsi::vstream_each`] to
    /// inspect per-file progress on failure.
    ///
    /// ```no_run
    /// use std::ops::ControlFlow;
    /// use vfsi_core::api::{Vfsi, ScalarExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::IoResult<()> {
    /// fs.stream("/large", |chunk| {
    ///     println!("{} bytes at {}", chunk.data.len(), chunk.offset);
    ///     if chunk.eof {
    ///         println!("reached EOF");
    ///     }
    ///     Ok(ControlFlow::Continue(()))
    /// })?;
    /// # Ok(())
    /// # }
    /// ```
    fn stream(
        &self,
        path: impl AsRef<Path>,
        callback: impl FnMut(crate::api::StreamChunk<'_>) -> IoResult<std::ops::ControlFlow<()>>,
    ) -> IoResult<crate::api::StreamCompletion> {
        self.stream_with(path, self.limits().stream_options(), callback)
    }

    /// Stream one file with a custom maximum chunk size.
    ///
    /// As with [`Self::stream`], check `chunk.eof` even when `chunk.data` is empty.
    /// The callback runs outside the backend lock. Returning `Ok(ControlFlow::Break(()))`
    /// stops after the current chunk and reports the next offset. Errors retain
    /// the underlying cause, including a callback's diagnostic index. Use
    /// [`Vfsi::vstream_each`] to also retain delivery progress on failure.
    /// Chunks are never replayed and reads do not provide a snapshot.
    ///
    /// Consume each chunk as it arrives to keep memory bounded. Protocol
    /// limits and short reads can produce chunks smaller than `chunk_size`.
    /// The internally opened file is closed on completion, stopping,
    /// callback error, or read failure. Stopping successfully does not mean EOF.
    /// This simple stream does not promise RTT-hiding parallelism; direct NFS
    /// applications can use `NfsBuilder::connect_read_pool` for pipelined reads.
    ///
    /// ```no_run
    /// use std::num::NonZeroUsize;
    /// use std::ops::ControlFlow;
    /// use vfsi_core::api::{Vfsi, ScalarExt, StreamOptions, StreamCompletion};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::IoResult<()> {
    /// let size = NonZeroUsize::new(256 * 1024).unwrap();
    /// let options = StreamOptions::new().with_chunk_size(size);
    /// let completion = fs.stream_with("/large", options, |chunk| {
    ///     println!("first chunk: {} bytes", chunk.data.len());
    ///     Ok(ControlFlow::Break(()))
    /// })?;
    ///
    /// if let StreamCompletion::Stopped { next_offset } = completion {
    ///     println!("stopped at {next_offset}");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// For multiple inputs, use [`VfsiExt::vstream_with`].
    fn stream_with(
        &self,
        path: impl AsRef<Path>,
        options: crate::api::StreamOptions,
        callback: impl FnMut(crate::api::StreamChunk<'_>) -> IoResult<std::ops::ControlFlow<()>>,
    ) -> IoResult<crate::api::StreamCompletion> {
        let path = path.as_ref();
        let mut callback = callback;
        // A visitor error belongs to the visitor, including its path and operation.
        single_completion(
            self.vstream_with(&[path], options, |_, chunk| callback(chunk)),
            "stream",
        )
    }

    /// Create one directory under an existing parent.
    ///
    /// An existing entry is an error, even if it is a directory. Use
    /// [`VfsiExt::create_dir_all`] to create missing parents or [`Vfsi::vmkdir_ops_each`]
    /// to create several independent directories.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, ScalarExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::IoResult<()> {
    /// fs.mkdir("/fresh-directory")?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// For multiple inputs, use [`VfsiExt::vmkdir`].
    fn mkdir(&self, path: impl AsRef<Path>) -> IoResult<()> {
        self.mkdir_with_mode(path, 0o777)
    }

    /// Create one directory with explicit Unix permission bits.
    ///
    /// For multiple inputs, use [`VfsiExt::vmkdir_ops`].
    fn mkdir_with_mode(&self, path: impl AsRef<Path>, mode: u32) -> IoResult<()> {
        scalar(self.vmkdir_ops(&[CreateDirOp::new(path, mode)]))
    }

    /// Copy one file, following source symlinks.
    ///
    /// The backend uses server-side copy when supported.
    ///
    /// The backend determines how the destination is created or replaced.
    /// An error can leave a partial destination. Metadata, sparse layout, and
    /// durability are not guaranteed. Use [`VfsiExt::vcopy`] for several file pairs.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, ScalarExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::IoResult<()> {
    /// fs.copy("/source", "/destination")?;
    /// # Ok(())
    /// # }
    /// ```
    fn copy(&self, source: impl AsRef<Path>, destination: impl AsRef<Path>) -> IoResult<()> {
        self.copy_with(source, destination, CopyOptions::default())
    }

    /// Copy one file and choose whether to follow source symlinks.
    ///
    /// Use [`VfsiExt::vcopy_with`] when submitting multiple pairs.
    fn copy_with(
        &self,
        source: impl AsRef<Path>,
        destination: impl AsRef<Path>,
        options: CopyOptions,
    ) -> IoResult<()> {
        scalar(self.vcopy_with(&[(source, destination)], options))
    }

    /// Move one entry using the default replacement rules.
    ///
    /// Replacement follows the backend's rules. A cross-filesystem move can
    /// fail without a copy fallback. Use [`VfsiExt::vrename`] for several pairs
    /// or [`VfsiExt::vrename_with`] to choose the replacement policy.
    /// Success does not guarantee that directory changes are durable.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, ScalarExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::IoResult<()> {
    /// fs.rename("/old-name", "/new-name")?;
    /// # Ok(())
    /// # }
    /// ```
    fn rename(&self, source: impl AsRef<Path>, destination: impl AsRef<Path>) -> IoResult<()> {
        self.rename_with(source, destination, crate::api::RenameMode::Replace)
    }

    /// Move one entry with explicit replacement or exchange rules.
    ///
    /// Use [`RenameMode::NoReplace`](crate::api::RenameMode::NoReplace) to
    /// fail if the destination exists. Use [`Vfsi::rename_guard`] to require a
    /// particular destination identity. Unsupported modes return an error.
    ///
    /// For multiple inputs, use [`VfsiExt::vrename_with`].
    fn rename_with(
        &self,
        source: impl AsRef<Path>,
        destination: impl AsRef<Path>,
        mode: crate::api::RenameMode,
    ) -> IoResult<()> {
        scalar(self.vrename_with(&[(source, destination)], mode))
    }

    /// Remove one file, symlink, or empty directory.
    ///
    /// This submits one [`RemoveMode::Entry`](crate::api::RemoveMode::Entry)
    /// operation without a separate metadata request. Removing a symlink
    /// leaves its target intact. A missing path or nonempty directory is an error.
    ///
    /// Use [`Self::remove_file`] to reject directories, [`Self::remove_dir`]
    /// to require a directory, or [`VfsiExt::remove_tree`] to remove a directory
    /// and its descendants.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, ScalarExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::IoResult<()> {
    /// fs.remove("/scratch/finished")?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// For multiple inputs, use [`VfsiExt::vremove`].
    fn remove(&self, path: impl AsRef<Path>) -> IoResult<()> {
        self.remove_with(path, crate::api::RemoveMode::Entry)
    }

    /// Remove one path with a chosen mode or a custom error and retry policy.
    ///
    /// `Tree` requires a directory. `EntryOrTree` also accepts a file or
    /// symlink, removing the link itself. A failure can leave partial changes.
    ///
    /// ```no_run
    /// use vfsi_core::api::{RemoveMode, Vfsi, ScalarExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::IoResult<()> {
    /// fs.remove_with("scratch", RemoveMode::EntryOrTree)?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// For multiple inputs, use [`VfsiExt::vremove_with`].
    fn remove_with(
        &self,
        path: impl AsRef<Path>,
        options: impl Into<crate::RemoveOptions>,
    ) -> IoResult<()> {
        scalar(self.vremove_with(&[path], options))
    }

    /// Remove a non-directory entry, including a symlink.
    ///
    /// A missing path is an error. For directories, use [`Self::remove_dir`]
    /// or [`VfsiExt::remove_tree`]. For mixed batches, [`VfsiExt::vremove_with`]
    /// with `RemoveMode::Entry` also accepts empty directories.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, ScalarExt, ErrorKind};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::IoResult<()> {
    /// match fs.remove_file("/temporary-file") {
    ///     Ok(()) => (),
    ///     Err(error) if error.kind() == ErrorKind::NotFound => (),
    ///     Err(error) => return Err(error),
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn remove_file(&self, path: impl AsRef<Path>) -> IoResult<()> {
        self.remove_with(path, crate::api::RemoveMode::File)
    }

    /// Remove one empty directory, rejecting symlinks.
    ///
    /// A nonempty directory causes an error. Use [`VfsiExt::empty_tree`]
    /// to empty it or [`VfsiExt::remove_tree`] to remove the whole tree.
    /// A symlink to a directory is rejected. Use [`Self::remove_file`] to
    /// remove the link itself.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, ScalarExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::IoResult<()> {
    /// fs.remove_dir("/empty-temporary-directory")?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// For multiple inputs, use [`VfsiExt::vremove_with`].
    fn remove_dir(&self, path: impl AsRef<Path>) -> IoResult<()> {
        self.remove_with(path, crate::api::RemoveMode::Directory)
    }

    /// Set one existing file’s modification time to the client’s current time.
    ///
    /// Accepts a path, [`crate::FsObjHandle`], or [`Target::opened`](crate::api::Target::opened).
    /// Follows symlinks, leaves access time unchanged and returns an error
    /// if the target is missing.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, ScalarExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::IoResult<()> {
    /// fs.touch("/report.csv")?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// For multiple inputs, use [`VfsiExt::vtouch`].
    fn touch(&self, target: impl AsTarget<Self::File>) -> IoResult<()> {
        scalar(self.vtouch(&[target]))
    }

    /// Shrink or extend a file to the requested length.
    ///
    /// For multiple inputs, use [`VfsiExt::vtruncate`].
    fn truncate(&self, target: impl AsTarget<Self::File>, len: u64) -> IoResult<()> {
        scalar(self.vtruncate(&[target], len))
    }

    /// Change the permissions of a path, opened file, or object handle.
    ///
    /// For multiple inputs, use [`VfsiExt::vchmod`].
    fn chmod(
        &self,
        target: impl AsTarget<Self::File>,
        permissions: crate::api::Permissions,
    ) -> IoResult<()> {
        scalar(self.vchmod(&[target], permissions))
    }

    /// Change the owner, group, or both for a path, opened file, or object handle.
    ///
    /// `None` leaves the corresponding owner/group unchanged. Use the vector with
    /// [`SetAttrsOp::with_follow_final_symlink(false)`](SetAttrsOp::with_follow_final_symlink)
    /// to change a symlink itself.
    ///
    /// For multiple inputs, use [`VfsiExt::vchown`].
    fn chown(
        &self,
        target: impl AsTarget<Self::File>,
        uid: Option<u32>,
        gid: Option<u32>,
    ) -> IoResult<()> {
        scalar(self.vchown(&[target], uid, gid))
    }

    /// Apply several metadata changes to one path, opened file, or object handle.
    ///
    /// Unspecified fields stay unchanged. Combining changes allows the backend
    /// to submit them together, without guaranteeing atomicity.
    ///
    /// For multiple inputs, use [`VfsiExt::vset_attrs`].
    fn set_attrs(&self, target: impl AsTarget<Self::File>, changes: SetAttrs) -> IoResult<()> {
        scalar(self.vset_attrs(&[target], changes))
    }

    /// Create one symbolic link to the supplied target.
    ///
    /// For multiple pairs, use [`VfsiExt::vsymlink`].
    fn symlink(&self, target: impl AsRef<Path>, link: impl AsRef<Path>) -> IoResult<()> {
        scalar(self.vsymlink(&[(target, link)]))
    }

    /// Read the target stored in one symbolic link.
    ///
    /// For multiple paths, use [`VfsiExt::vread_link`].
    fn read_link(&self, path: impl AsRef<Path>) -> IoResult<std::path::PathBuf> {
        crate::internal::collect_one(self.vread_link_each(&[path]))
    }

    /// Create another name for an existing file.
    ///
    /// For multiple pairs, use [`VfsiExt::vhard_link`].
    fn hard_link(&self, source: impl AsRef<Path>, link: impl AsRef<Path>) -> IoResult<()> {
        scalar(self.vhard_link(&[(source, link)]))
    }

    /// Synchronize one open file’s data.
    ///
    /// For multiple inputs, use [`VfsiExt::vfsync`].
    fn sync_data(&self, file: &Self::File) -> IoResult<()> {
        scalar(self.vfsync(&[file], crate::api::SyncMode::Data))
    }

    /// Synchronize one open file’s data and metadata.
    ///
    /// For multiple inputs, use [`VfsiExt::vfsync`].
    fn sync_all(&self, file: &Self::File) -> IoResult<()> {
        scalar(self.vfsync(&[file], crate::api::SyncMode::All))
    }

    /// Query the filesystem containing a path, opened file, or object handle.
    ///
    /// Use this for capacity, free space, and filesystem limits. For the size,
    /// permissions, or timestamps of the file itself, use [`Self::attrs`].
    /// Fields the backend cannot report return `None`.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, ScalarExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::IoResult<()> {
    /// let file = fs.attrs("/data/report.txt")?;
    /// let volume = fs.filesystem_stats("/data/report.txt")?;
    /// println!("File size: {:?} bytes", file.len());
    /// println!("Available space: {:?} bytes", volume.available_bytes());
    /// # Ok(())
    /// # }
    /// ```
    #[doc(alias = "statfs", alias = "statvfs")]
    ///
    /// For multiple inputs, use [`VfsiExt::vfilesystem_stats`].
    fn filesystem_stats(
        &self,
        target: impl AsTarget<Self::File>,
    ) -> IoResult<crate::FilesystemStats> {
        crate::internal::collect_one(self.vfilesystem_stats_each(&[target]))
    }
}

impl<C: Vfsi + ?Sized> ScalarExt for C {}
