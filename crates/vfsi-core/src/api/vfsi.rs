use crate::api::{
    AsTarget, Attrs, CopyOptions, CreateDirOp, DirectoryListing, IoResult, OpenOp, ResourceLimits,
    SetAttrsOp, WriteOutput,
};
use std::path::Path;

use super::{OpenedDir, OpenedFile};

/// Vectorized filesystem operations with one outcome per input.
///
/// Submit independent requests together so the backend can batch them. Results
/// follow input order even when requests execute in a different order. A failed
/// operation can have partial effects and does not roll back successful ones.
///
/// In `&[impl AsRef<Path>]`, each path has the same concrete type.
/// For pairs such as those in [`Self::vrename_each`], Rust infers the source
/// and destination types independently.
///
/// For complete small files, start with [`VfsiExt::vread`](super::VfsiExt::vread)
/// or [`VfsiExt::vwrite`](super::VfsiExt::vwrite). Use the vector
/// methods below for per-input outcomes or individual byte ranges.
///
/// # Methods by task
///
/// - [File I/O](#read-and-write-files) · [Metadata](#query-metadata) · [Traverse](#list-and-traverse-directories)
/// - [File handles and streaming](#file-handles-and-streaming) · [Create and move](#create-and-move-entries) · [Remove](#remove-entries-and-empty-directories)
/// - [Metadata and links](#modify-metadata-and-work-with-links) · [Directory handles and sync](#retain-directories-and-synchronize-files) · [Client properties](#inspect-the-client)
///
/// ## Read and write files
///
/// Choose whole files or ranges for reads and open handles for writes.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`vread_ops_each`](Self::vread_ops_each) | Read whole files and byte ranges with a separate result for each request. |
/// | [`vwrite_ops_each`](Self::vwrite_ops_each) | Write ranges to open files and report progress for each request. |
///
/// ## Query metadata
///
/// Query individual objects or their containing filesystems.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`vattrs_each`](Self::vattrs_each) | Read selected metadata for each path, opened file, or object handle. |
/// | [`vfilesystem_stats_each`](Self::vfilesystem_stats_each) | Query the containing filesystem for each path, opened file, or object handle. |
///
/// ## List and traverse directories
///
/// Choose callback delivery or manage page cursors yourself.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`vwalk_pages_each`](Self::vwalk_pages_each) | Visit pages of entries across roots, optionally descending into subdirectories. |
/// | [`vlist_pages_each`](Self::vlist_pages_each) | Fetch one page per directory and return cursors for further pages. |
///
/// ## File handles and streaming
///
/// Manage file handles explicitly or stream chunks directly from paths.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`vopen_ops_each`](Self::vopen_ops_each) | Open files with individual options and keep every successful handle. |
/// | [`vobject_handles_each`](Self::vobject_handles_each) | Capture client-scoped object handles from paths, opened files or existing handles. |
/// | [`vopen_handles_each_with`](Self::vopen_handles_each_with) | Reopen existing regular files, with one outcome per object handle. |
/// | [`vclose_each`](Self::vclose_each) | Close file handles in place and report each outcome. |
/// | [`vstream_each`](Self::vstream_each) | Deliver bounded chunks by callback and track progress for each file. |
///
/// ## Create and move entries
///
/// Create independent directories, copy file contents, or move existing entries.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`vmkdir_ops_each`](Self::vmkdir_ops_each) | Create independent directories with per-path permissions and outcomes. |
/// | [`vcopy_each`](Self::vcopy_each) | Copy file pairs with a separate outcome for each pair. |
/// | [`rename_guard`](Self::rename_guard) | Identify a destination for conditional rename. |
/// | [`vrename_each`](Self::vrename_each) | Rename path pairs using one replacement or exchange policy. |
///
/// ## Remove entries and empty directories
///
/// Use paths for removal or retained handles to keep directory identity.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`vremove_each`](Self::vremove_each) | Remove entries, trees, or directory contents by path. |
/// | [`vempty_open_dirs_each`](Self::vempty_open_dirs_each) | Empty open directories recursively while keeping the directories themselves. |
///
/// ## Modify metadata and work with links
///
/// Update objects, create new links, or inspect symbolic link targets.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`vset_attrs_ops_each`](Self::vset_attrs_ops_each) | Apply selected changes to each path, opened file, or object handle. |
/// | [`vsymlink_each`](Self::vsymlink_each) | Create symbolic links from `(target text, link path)` pairs. |
/// | [`vread_link_each`](Self::vread_link_each) | Read the target of each symbolic link without following it. |
/// | [`vhard_link_each`](Self::vhard_link_each) | Create hard links from `(existing source, new link path)` pairs. |
///
/// ## Retain directories and synchronize files
///
/// Retain directory identity or request durability for open files.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`vopen_dirs_each`](Self::vopen_dirs_each) | Open directory handles without following final symlinks. |
/// | [`vfsync_each`](Self::vfsync_each) | Synchronize open files and report the outcome for each handle. |
///
/// ## Inspect the client
///
/// Check supported operations, resource limits, and object ID scope.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`capabilities`](Self::capabilities) | Report which operations the client supports. |
/// | [`limits`](Self::limits) | Return the client’s default resource limits for reads and traversal. |
/// | [`same_object_namespace`](Self::same_object_namespace) | Check whether two paths share a namespace for object IDs. |
///
/// # Using the trait
///
/// To stream data, use [`ScalarExt::stream`](super::ScalarExt::stream) for one file
/// or [`VfsiExt::vstream`](super::VfsiExt::vstream) for several.
/// [`vstream_each`](Self::vstream_each) keeps each file's progress.
///
/// Use `&impl Vfsi` or a generic type parameter. The generic methods rule out
/// `dyn Vfsi`. Import [`VfsiExt`](super::VfsiExt) to call convenience methods
/// on any implementation.
///
/// ```no_run
/// use vfsi_core::api::{Vfsi, VfsiExt};
/// use vfsi_core::VResult;
///
/// fn load_parts(fs: &impl Vfsi) -> VResult<Vec<Vec<u8>>> {
///     fs.vread(&["/file-1", "/file-2"])
/// }
/// ```
///
/// # Paths and handles
///
/// A leading `/` refers to the client's configured root. This maps paths
/// without providing security confinement. Use handles from the same
/// connection as the client that issues the request.
/// [`super::Target::Opened`] borrows a live file instance. On clients that
/// advertise [`crate::Capabilities::OBJECT_HANDLES`], [`super::Target::Handle`]
/// borrows a captured object reference that can outlive the original open.
/// Captured handles can become stale. Their use never retries by pathname.
///
/// # Results and partial failures
///
/// A vector can span several requests. Each result corresponds to the input
/// at the same position. Check [`crate::OpError`] for the failure state and any
/// confirmed progress before repeating a write. A later input may already have
/// succeeded. Helpers that return [`crate::IndexedError`] keep just one error.
///
/// Calls are synchronous. Callbacks run outside the backend lock. Stopping
/// delivery retains known results and marks unfinished inputs as stopped.
/// A read or traversal does not provide a filesystem snapshot.
///
/// # Limits and cleanup
///
/// Per-call options override the defaults in [`Self::limits`]. These limits
/// apply to the operation and do not cap total process memory.
///
/// To request durability, call [`Self::vfsync_each`] before closing. Close handles
/// explicitly to observe errors. Dropping a handle attempts cleanup but
/// cannot report failures.
pub trait Vfsi {
    // Handle types ----------------------------------------------------------------
    // File and directory handles belong to the client that opened them.

    /// An open file handle owned by this client.
    type File: OpenedFile + 'static;

    /// A directory handle that retains its identity across renames.
    type Dir: OpenedDir + 'static;

    /// Collect a default tree under the client's traversal limits. Return
    /// None to use portable paging. No results are delivered before success.
    #[doc(hidden)]
    fn native_tree(&self, _root: &Path) -> IoResult<Option<Vec<super::DirectoryListing>>> {
        Ok(None)
    }

    /// Look up one child without following symlinks in the parent or leaf.
    /// Return None only if the portable parent-page fallback is needed.
    #[doc(hidden)]
    fn strict_child_attrs(
        &self,
        _parent: &Path,
        _name: &std::ffi::OsStr,
        _fields: super::Attributes,
    ) -> Option<IoResult<Attrs>> {
        None
    }

    // Read and write files --------------------------------------------------------
    // Choose whole files or ranges for reads and open handles for writes.

    /// Read whole files and byte ranges with a separate result for each request.
    ///
    /// Use `ReadOp::whole` for a complete file, `ReadOp::range` to return bytes
    /// from an open file, or `ReadOp::into` to fill your own buffer. If you only
    /// need complete files and all must succeed, use
    /// [`VfsiExt::vread`](super::VfsiExt::vread) for bytes or
    /// [`VfsiExt::vread_to_strings`](super::VfsiExt::vread_to_strings) for UTF-8 text.
    ///
    /// An outer error rejects the batch before dispatch. Otherwise the results
    /// follow input order, even if the backend groups requests by read type.
    /// An error on one input leaves independent requests eligible to run.
    ///
    /// Whole-file reads reach EOF or fail. Range reads can return fewer bytes
    /// than requested. For a caller-provided buffer, only the first
    /// `bytes_read()` bytes are valid on success. On failure the contents are
    /// unspecified and the error reports no partial byte count.
    ///
    /// The requested range and buffer lengths must fit the batch budget before
    /// dispatch. Whole files share the budget remaining after the actual range
    /// reads. Use `ReadOptions` to override [`Self::limits`] or [`Self::vstream_each`]
    /// for large files. Reads do not provide a snapshot.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, ReadOp, ReadOptions};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::IoResult<()> {
    /// let outcomes = fs.vread_ops_each(
    ///     [ReadOp::whole("/config"), ReadOp::whole("/optional")],
    ///     ReadOptions::new(),
    /// )?;
    /// for (index, outcome) in outcomes.iter().enumerate() {
    ///     match outcome {
    ///         Ok(read) => println!("input {index}: {} bytes", read.bytes_read()),
    ///         Err(error) => eprintln!("input {index}: {error}"),
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, ScalarExt, VfsiExt, OpenedFile, ReadOp};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::IoResult<()> {
    /// let file = fs.open("/large")?;
    /// let mut buffer = [0_u8; 4096];
    /// let requests = [
    ///     ReadOp::whole("/config"),
    ///     ReadOp::range(&file, 1024, 4096),
    ///     ReadOp::into(&file, 8192, &mut buffer),
    /// ];
    /// let result = fs.vread_ops_each(requests, Default::default());
    /// let close = file.close();
    /// let outcomes = result?;
    /// close?;
    /// if let Ok(progress) = &outcomes[2] {
    ///     println!("buffer: {:?}", &buffer[..progress.bytes_read()]);
    /// }
    /// for (index, outcome) in outcomes.iter().enumerate() {
    ///     if let Err(error) = outcome {
    ///         eprintln!("input {index}: {error}");
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn vread_ops_each<'a>(
        &self,
        ops: impl IntoIterator<Item = crate::api::ReadOp<'a, Self::File>>,
        options: crate::api::ReadOptions,
    ) -> crate::EachResult<crate::api::ReadOutput>;

    /// Write ranges to open files and report progress for each request.
    ///
    /// Pass an array, a vector, or a borrowed slice. To reuse a vector of
    /// operations after the call, pass `ops.as_slice()`.
    ///
    /// By default a successful write can be short. Check `bytes_written` or
    /// set `WriteOptions::new().with_write_all(true)` to keep writing from
    /// the next offset until each payload is complete or fails.
    ///
    /// An outer error rejects the batch before dispatch. Each input otherwise
    /// has its own result. A failed write can report confirmed progress while
    /// other writes succeed. Check uncertain outcomes before retrying. Use
    /// [`Self::vfsync_each`] to request durability.
    ///
    /// When completing short writes, the backend orders writes it knows target
    /// the same file within one route. A write with uncertain effects leaves
    /// dependent writes `NotAttempted`. Use separate calls to order writes
    /// across routes. The batch as a whole is not atomic.
    ///
    /// Nonempty append writes start at EOF regardless of the supplied offset.
    /// Empty writes can return the supplied offset without querying EOF.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, WriteOp, WriteOptions};
    /// # fn example<F: Vfsi>(fs: &F, file: &F::File) -> vfsi_core::api::IoResult<()> {
    ///
    /// let writes = [
    ///     WriteOp::at(file, 0, b"hello"),
    ///     WriteOp::at(file, 4096, b"world"),
    /// ];
    /// let options = WriteOptions::new().with_write_all(true);
    /// let outcomes = fs.vwrite_ops_each(writes, options)?;
    /// for (index, outcome) in outcomes.into_iter().enumerate() {
    ///     match outcome {
    ///         Ok(write) => println!("{index}: {} bytes", write.bytes_written),
    ///         Err(error) => eprintln!("{index}: {error}"),
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn vwrite_ops_each<'a>(
        &self,
        ops: impl AsRef<[crate::api::WriteOp<'a, Self::File>]>,
        options: crate::api::WriteOptions,
    ) -> crate::EachResult<WriteOutput>;

    // Query metadata --------------------------------------------------------------
    // Query individual objects or their containing filesystems.

    /// Read selected metadata for each path, opened file, or object handle.
    ///
    /// Final symlink handling applies to paths. Open handles keep their identity after rename
    /// or unlink. The backend validates handles before dispatch and reports invalid ones
    /// individually. Independent valid inputs still run.
    ///
    /// The backend batches requests and returns outcomes in input order. An outer error rejects
    /// the call before dispatch. Later failures appear in individual slots. Empty batches
    /// perform no I/O. Ancestor symlinks follow ordinary backend rules. The operation provides
    /// neither a snapshot nor path confinement.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Attributes, AttrsOptions, Vfsi};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::IoResult<()> {
    /// let options = AttrsOptions::nofollow(Attributes::MODE | Attributes::SIZE);
    /// let paths = ["/file-1", "/link"];
    /// for (path, result) in paths.iter().zip(fs.vattrs_each(&paths, options)?) {
    ///     match result {
    ///         Ok(attrs) => println!("{path} size {:?}", attrs.len()),
    ///         Err(error) => eprintln!("{path} {error}"),
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn vattrs_each(
        &self,
        paths: &[impl AsTarget<Self::File>],
        options: crate::api::AttrsOptions,
    ) -> crate::EachResult<Attrs>;

    /// Query the containing filesystem for each path, opened file, or object handle.
    ///
    /// Path queries follow symlinks. Open handles retain their original identity. Unsupported
    /// fields are `None`.
    ///
    /// Outcomes follow input order even if execution does not. Outer errors reject the call
    /// before dispatch. One failed query leaves independent results available. Use
    /// [`vfilesystem_stats`](super::VfsiExt::vfilesystem_stats) if every query must succeed.
    fn vfilesystem_stats_each(
        &self,
        targets: &[impl AsTarget<Self::File>],
    ) -> crate::EachResult<crate::FilesystemStats>;

    // List and traverse directories -----------------------------------------------
    // Choose callback delivery or manage page cursors yourself.

    /// Visit pages of entries across roots, optionally descending into subdirectories.
    ///
    /// Each callback receives the root index and an owned page, even for an empty directory. A
    /// directory can span several pages, and pages from different roots can interleave. Entry
    /// and path-byte limits apply across roots. Recursive visits also count retained directory
    /// paths.
    ///
    /// Visits are shallow by default. Enable
    /// [`ListDirOptions::with_recursive`](crate::api::ListDirOptions::with_recursive) to visit
    /// entire trees. Return [`ListDirControl`](crate::api::ListDirControl) to prune child
    /// directories before descent. Each pruned directory must appear on the current page.
    ///
    /// Callbacks run outside backend locks and can reenter the client. Returning `Stop` or
    /// `ControlFlow::Break(())` ends delivery across all roots. Unfinished and unvisited roots
    /// report `Stopped`. Known successes and failures remain available.
    ///
    /// Each root has one outcome in input order. A filesystem or callback failure affects its
    /// own root and can follow earlier page deliveries. Other roots can still proceed.
    /// Callbacks are never replayed.
    ///
    /// For sorting and enter/leave events, use [`VfsiExt::walk`](super::VfsiExt::walk)
    /// with [`WalkOptions`](crate::api::WalkOptions). Directory pages supply
    /// metadata without a separate stat call per entry.
    ///
    /// Recursive descent never follows entry symlinks.
    /// Descendants reopened by pathname reject symlinks in every component.
    /// Backends unable to guarantee this return Unsupported. Recursive roots
    /// are validated as directories. Local and NFS also enforce final-component
    /// no-follow at open while allowing ancestor symlinks when requested.
    /// Each page owns its entries, so collection can transfer them without cloning.
    /// The backend determines traversal order. A walk can observe concurrent changes.
    ///
    /// ```no_run
    /// use std::ops::ControlFlow;
    /// use vfsi_core::api::{DepthLimit, ListDirOptions, Vfsi};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::IoResult<()> {
    ///
    /// let roots = ["/tree-1", "/tree-2"];
    /// let depth = DepthLimit::new(8).expect("finite depth");
    /// let options = ListDirOptions::tree().with_max_depth(depth);
    /// let outcomes = fs.vwalk_pages_each(&roots, options, |index, page| {
    ///     let count = page.entries.len();
    ///     println!("{index}: {} ({count} entries)", page.path.display());
    ///     Ok(ControlFlow::Continue(()))
    /// })?;
    ///
    /// for (root, outcome) in roots.iter().zip(outcomes) {
    ///     if let Err(error) = outcome {
    ///         eprintln!("{root}: {error}");
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn vwalk_pages_each<C: Into<crate::api::ListDirControl>>(
        &self,
        paths: &[impl AsRef<Path>],
        options: crate::api::ListDirOptions,
        callback: impl FnMut(usize, DirectoryListing) -> IoResult<C>,
    ) -> crate::EachResult<crate::api::TraversalCompletion>;

    /// Fetch one page per directory and return cursors for further pages.
    ///
    /// Start with `None` for each path. To continue a directory, pass its
    /// [`DirectoryPage::continuation`](crate::api::DirectoryPage::continuation)
    /// with the same path. A missing continuation means the listing is complete.
    /// Use [`VfsiExt::walk_pages`](super::VfsiExt::walk_pages) to let the client
    /// manage pagination and validate required metadata.
    ///
    /// This method requests the selected fields. Check fields you rely on
    /// with [`Attrs::require`](crate::Attrs::require) before using each entry.
    ///
    /// ```no_run
    /// use std::num::NonZeroUsize;
    /// use vfsi_core::api::{Attributes, ListDirOptions, Vfsi};
    /// # fn example(fs: &impl Vfsi) -> Result<(), Box<dyn std::error::Error>> {
    /// let paths = ["/input", "/output"];
    /// let options = ListDirOptions::new()
    ///     .with_fields(Attributes::SIZE)
    ///     .with_page_size(NonZeroUsize::new(64).unwrap());
    /// let pages = fs.vlist_pages_each(&paths, vec![None, None], options)?;
    /// for (path, outcome) in paths.iter().zip(pages) {
    ///     let page = outcome?;
    ///     for entry in &page.listing.entries {
    ///         entry.attrs().require(Attributes::SIZE)?;
    ///     }
    ///     let more = page.continuation.is_some();
    ///     println!("{path}: {} entries, more pages: {more}", page.listing.entries.len());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// A cohort has at most 32 paths and is split by native negotiated capacity.
    /// Pass one optional continuation/child cursor per path. Every cursor must
    /// originate from this client and name that same original path. Inputs move
    /// into the call and are released on failure. Invalid/foreign cursors are
    /// NotAttempted without blocking valid independent siblings. Ownership is
    /// checked before use. Each input retains its own page/error; successful
    /// pages keep their cursors across sibling failures. Zero-entry pages have
    /// no continuation. Structural rejection occurs before input dispatch.
    /// Options set aggregate entry/path budgets and metadata fields; recursive
    /// options are rejected. A continuation may keep or narrow the requested
    /// fields from its previous page. Adding fields makes that input NotAttempted
    /// with InvalidInput. Child seeds start a new listing and can select any
    /// fields. You can change the [page-size hint](super::ListDirOptions::with_page_size)
    /// between calls. Each call applies its own entry and path-byte budgets.
    ///
    /// Native implementations retain anchored identity across pages and child
    /// descent. The default supports path-only implementations by collecting a
    /// complete bounded listing with no cursors; it may exceed the page-size hint.
    /// Descendant path-only opens should disable symlink components. These pages
    /// do not provide snapshots or kernel/direct-client cache coherence.
    fn vlist_pages_each(
        &self,
        paths: &[impl AsRef<Path>],
        cursors: Vec<Option<crate::api::DirectoryCursor>>,
        options: crate::api::ListDirOptions,
    ) -> crate::EachResult<crate::api::DirectoryPage> {
        super::paging::fallback_pages(self, paths, cursors, options)
    }

    // File handles and streaming --------------------------------------------------
    // Manage file handles explicitly or stream chunks directly from paths.

    /// Open files with individual options and keep every successful handle.
    ///
    /// Each successful handle belongs to the caller even if another open fails. A failed open
    /// may already have created or truncated a file. There is no rollback or execution order
    /// guarantee. Single requests use the same engine and symlink rules. Use
    /// [`VfsiExt::vopen_ops`](super::VfsiExt::vopen_ops) when all opens must succeed.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, OpenedFile, OpenFlags, OpenOp};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::IoResult<()> {
    /// let outcomes = fs.vopen_ops_each(&[
    ///     OpenOp::new("/file-1", OpenFlags::READ),
    ///     OpenOp::new("/file-2", OpenFlags::READ),
    /// ])?;
    /// for outcome in outcomes {
    ///     match outcome {
    ///         Ok(file) => file.close()?,
    ///         Err(error) => eprintln!("open failed: {:?}", error.state()),
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn vopen_ops_each(&self, ops: &[OpenOp]) -> crate::EachResult<Self::File>;

    /// Capture client-scoped object handles from paths, opened files or existing handles.
    /// Paths follow symlinks. Check [`crate::Capabilities::OBJECT_HANDLES`] for support.
    fn vobject_handles_each(
        &self,
        targets: &[impl AsTarget<Self::File>],
    ) -> crate::EachResult<crate::FsObjHandle> {
        if targets.is_empty() {
            Ok(Vec::new())
        } else {
            Err(std::io::ErrorKind::Unsupported.into())
        }
    }

    /// Reopen existing regular files, with one outcome per object handle.
    /// Creation and truncation flags are invalid. Use a separate truncate operation.
    fn vopen_handles_each_with(
        &self,
        handles: &[crate::FsObjHandle],
        _options: crate::api::OpenOptions,
    ) -> crate::EachResult<Self::File> {
        if handles.is_empty() {
            Ok(Vec::new())
        } else {
            Err(std::io::ErrorKind::Unsupported.into())
        }
    }

    /// Close file handles in place and report each outcome.
    ///
    /// A confirmed close disarms the handle even if another close fails. Already closed handles
    /// succeed without I/O. A failed handle retains cleanup ownership. After a lost reply, the
    /// remote file may already be closed.
    ///
    /// Unlike [`vclose`](super::VfsiExt::vclose), this borrows the handles. After an error,
    /// `is_closed()` reports local cleanup ownership only; reconcile/close the
    /// retained handles rather than resuming ordinary I/O as if nothing happened.
    /// A successful retry can retire a local handle after cleanup has already
    /// transferred to the backend and remains pending until session teardown.
    ///
    /// ```no_run
    /// use vfsi_core::api::{OpenedFile, Vfsi};
    /// # fn example<F: Vfsi>(fs: &F, files: &mut [F::File]) -> vfsi_core::IoResult<()> {
    /// let outcomes = fs.vclose_each(files)?;
    /// for (file, outcome) in files.iter().zip(outcomes) {
    ///     if let Err(error) = outcome {
    ///         eprintln!("close failed ({error}), cleanup retained = {}", !file.is_closed());
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn vclose_each(&self, files: &mut [Self::File]) -> crate::EachResult<()>;

    /// Deliver bounded chunks by callback and track progress for each file.
    ///
    /// [`StreamOptions`](crate::api::StreamOptions) sets the maximum chunk size.
    /// The callback receives the input index and a borrowed [`StreamChunk`](crate::api::StreamChunk).
    /// Process `chunk.data` first, then check `chunk.eof` to finish that file.
    /// The EOF chunk can be empty, including for an empty file.
    /// Deliver contiguous chunks from offset zero and signal EOF exactly once
    /// per completed file. Only an EOF chunk may be empty. Do not signal EOF
    /// for a partial read that failed. Different files may be interleaved.
    /// A read or callback error affects that file. Other files can still succeed.
    /// Use [`ScalarExt::stream`](super::ScalarExt::stream) for one file or
    /// [`VfsiExt::vstream`](super::VfsiExt::vstream) if you only need
    /// the first error in input order.
    ///
    /// ```no_run
    /// use std::num::NonZeroUsize;
    /// use std::ops::ControlFlow;
    /// # use vfsi_core::api::{StreamOptions, Vfsi};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::IoResult<()> {
    ///
    /// let size = NonZeroUsize::new(256 * 1024).unwrap();
    /// let options = StreamOptions::new().with_chunk_size(size);
    /// let paths = ["/large-1", "/large-2"];
    ///
    /// let outcomes = fs.vstream_each(&paths, options, |index, chunk| {
    ///     println!("{} bytes at {}", chunk.data.len(), chunk.offset);
    ///     if chunk.eof {
    ///         println!("finished reading {}", paths[index]);
    ///     }
    ///     Ok(ControlFlow::Continue(()))
    /// })?;
    ///
    /// for (path, outcome) in paths.iter().zip(outcomes) {
    ///     if let Err(error) = outcome {
    ///         eprintln!("{path}: {error}");
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Returning `Ok(ControlFlow::Break(()))` stops delivery for **all** paths.
    /// Unvisited files report `Stopped` at offset zero. Known failures remain
    /// errors. Callbacks are never replayed. On failure, `IoProgress::Stream`
    /// counts bytes accepted by successful callbacks. The failing callback may
    /// have consumed additional bytes.
    ///
    /// Backends may stream sequentially. Native clients deliver chunks in input
    /// order and prefetch at most one chunk per file in groups of up to 32 files.
    /// Each group fits the client's aggregate read budget, which also caps the
    /// chunk size. A zero budget rejects nonempty calls before dispatch.
    /// Streaming does not provide a snapshot.
    fn vstream_each(
        &self,
        paths: &[impl AsRef<Path>],
        options: crate::api::StreamOptions,
        callback: impl FnMut(usize, crate::api::StreamChunk<'_>) -> IoResult<std::ops::ControlFlow<()>>,
    ) -> crate::EachResult<crate::api::StreamCompletion>;

    // Create and move entries -----------------------------------------------------
    // Create independent directories, copy file contents, or move existing entries.

    /// Create independent directories with per-path permissions and outcomes.
    ///
    /// Parents must already exist. One failure leaves independent requests eligible to run and
    /// does not undo successful creations.
    ///
    /// Submit independent siblings together. Do not rely on creating a parent
    /// and its child in the same vector; create parents first or use
    /// a dependency-aware tree builder to create fresh trees.
    ///
    /// ```no_run
    /// use vfsi_core::api::{CreateDirOp, Vfsi, VfsiExt};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::IoResult<()> {
    /// fs.create_dir_all("/workspace")?;
    /// let dirs = [
    ///     CreateDirOp::new("/workspace/input", 0o750),
    ///     CreateDirOp::new("/workspace/output", 0o700),
    /// ];
    /// for (dir, result) in dirs.iter().zip(fs.vmkdir_ops_each(&dirs)?) {
    ///     if let Err(error) = result {
    ///         eprintln!("{} {error}", dir.path().display());
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    /// Each [`CreateDirOp`] supplies a path and Unix permission bits; backends apply the
    /// requested mode rather than relying on the process umask. Unsupported
    /// permission semantics are reported by the backend.
    fn vmkdir_ops_each(&self, ops: &[CreateDirOp<impl AsRef<Path>>]) -> crate::EachResult<()>;

    /// Copy file pairs with a separate outcome for each pair.
    ///
    /// Successful siblings remain copied after an input fails. Vector position identifies the
    /// input, not completion order or a successful prefix.
    ///
    /// Pairs are `(source, destination)` in this client's namespace. Contents
    /// are copied, not a recursive tree or a metadata-preserving snapshot.
    /// `options` controls whether final source symlinks are followed; ancestor
    /// symlinks retain ordinary path-resolution behavior.
    /// Avoid aliasing sources/destinations; batching does not make overlapping
    /// copies transactional or safe to replay after ambiguous failure.
    /// A failed input may report a confirmed destination write prefix.
    ///
    /// ```no_run
    /// use vfsi_core::api::{CopyOptions, Vfsi};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::IoResult<()> {
    /// let pairs = [("/input/file-1", "/output/file-1"), ("/input/file-2", "/output/file-2")];
    /// for ((source, _), result) in pairs.iter().zip(fs.vcopy_each(&pairs, CopyOptions::default())?) {
    ///     if let Err(error) = result {
    ///         eprintln!("{source}: {}", error.cause());
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn vcopy_each(
        &self,
        pairs: &[(impl AsRef<Path>, impl AsRef<Path>)],
        options: CopyOptions,
    ) -> crate::EachResult<()>;

    /// Identify a destination for conditional rename.
    ///
    /// The guard captures the existing entry without following a final symlink.
    /// Pass it to [`ReplaceIf`](crate::api::RenameMode::ReplaceIf)
    /// or [`ExchangeIf`](crate::api::RenameMode::ExchangeIf). Changes to file
    /// contents or directory children do not invalidate the guard.
    /// Backends without conditional rename return `Unsupported`.
    fn rename_guard(&self, _path: impl AsRef<Path>) -> IoResult<crate::api::RenameGuard> {
        Err(std::io::ErrorKind::Unsupported.into())
    }

    /// Rename path pairs using one replacement or exchange policy.
    ///
    /// Each pair uses the selected [`RenameMode`](crate::api::RenameMode). Both paths must be
    /// nonempty and in this client’s namespace. Backends reject unsupported atomic guarantees before
    /// mutation. They never emulate an atomic rename with a separate check.
    ///
    /// Results follow input order. Completed renames stand even if another pair fails. Renames
    /// with unknown effects are never replayed.
    ///
    /// ```no_run
    /// use vfsi_core::api::{RenameMode, Vfsi};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::IoResult<()> {
    /// let pairs = [("/old-1", "/new-1"), ("/old-2", "/new-2")];
    /// let results = fs.vrename_each(&pairs, RenameMode::Replace)?;
    /// for ((from, to), result) in pairs.iter().zip(results) {
    ///     if let Err(error) = result {
    ///         eprintln!("{from} -> {to} failed ({:?})", error.state());
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn vrename_each(
        &self,
        pairs: &[(impl AsRef<Path>, impl AsRef<Path>)],
        options: crate::api::RenameMode,
    ) -> crate::EachResult<()>;

    // Remove entries and empty directories ----------------------------------------
    // Use paths for removal or retained handles to keep directory identity.

    /// Remove entries, trees, or directory contents by path.
    ///
    /// Pass a [`RemoveMode`](crate::api::RemoveMode) directly or use
    /// [`RemoveOptions`](crate::api::RemoveOptions) for custom retry and error policies.
    /// `Entry` removes files, symlinks and empty directories. `EntryOrTree` also
    /// removes nonempty trees. `File` rejects directories. `Directory`, `Tree`
    /// and `Contents` require directory roots. Only `Contents` keeps the root.
    /// All modes reject an empty path. Use an explicit path such as
    /// `.` to empty the working directory with `RemoveMode::Contents`.
    /// Final symlinks are never followed during type checks. Path-based
    /// backends can resolve names again during removal.
    /// When directory identity must remain stable, use
    /// [`Self::vempty_open_dirs_each`] on a backend that supports retained handles.
    ///
    /// Failures may follow partial mutations, without rollback. Each root retains
    /// its own outcome. Ordinary failures do not suppress independent roots.
    /// Options control bounded retries and continuation within each root. Fatal
    /// errors may leave later roots untouched.
    ///
    /// ```no_run
    /// use vfsi_core::api::{RemoveMode, Vfsi};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::IoResult<()> {
    /// let paths = ["/scratch-1", "/scratch-2"];
    /// let outcomes = fs.vremove_each(&paths, RemoveMode::Contents)?;
    /// for (path, outcome) in paths.iter().zip(outcomes) {
    ///     if let Err(error) = outcome {
    ///         eprintln!("{path}: {error}");
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn vremove_each(
        &self,
        paths: &[impl AsRef<Path>],
        options: impl Into<crate::api::RemoveOptions>,
    ) -> crate::EachResult<()>;

    /// Empty open directories recursively while keeping the directories themselves.
    ///
    /// Borrow handles from [`Self::vopen_dirs_each`]. Each handle continues to
    /// refer to the same directory after a move. The operation never reopens
    /// the original path.
    ///
    /// The outcomes follow input order. An invalid handle does not prevent
    /// other directories from being emptied. An error can follow partial
    /// removal, so check the directory before retrying.
    ///
    /// ```no_run
    /// use vfsi_core::api::{RemoveOptions, Vfsi};
    /// # fn example(fs: &impl Vfsi) -> Result<(), Box<dyn std::error::Error>> {
    /// // Check every open before emptying any directory.
    /// let dirs = fs.vopen_dirs_each(&["/scratch", "/cache"])?
    ///     .into_iter()
    ///     .collect::<Result<Vec<_>, _>>()?;
    /// let handles: Vec<_> = dirs.iter().collect();
    /// for outcome in fs.vempty_open_dirs_each(&handles, RemoveOptions::new())? {
    ///     outcome?;
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn vempty_open_dirs_each(
        &self,
        dirs: &[&Self::Dir],
        options: crate::RemoveOptions,
    ) -> crate::EachResult<()> {
        let _ = options;
        if dirs.is_empty() {
            Ok(Vec::new())
        } else {
            Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
        }
    }

    // Modify metadata and work with links -----------------------------------------
    // Update objects, create new links, or inspect symbolic link targets.

    /// Apply selected changes to each path, opened file, or object handle.
    ///
    /// Unspecified fields stay unchanged. Each [`SetAttrsOp`] controls whether to follow the
    /// final symlink. Ancestors follow ordinary backend rules. Open handles retain their
    /// identity. Changing a file’s length through a handle requires write access.
    ///
    /// The client validates handle ownership and closure before dispatch. Invalid, closed, or
    /// foreign handles report `NotAttempted`. Independent valid requests can still run.
    /// Consecutive updates with the same policy stay batched. Empty batches perform no I/O.
    ///
    /// Results follow input order. A failed update can leave some attributes changed. `Unknown`
    /// means the effects could not be confirmed. There is no rollback or automatic replay. Use
    /// [`VfsiExt::vset_attrs_ops`](super::VfsiExt::vset_attrs_ops) to select the first error
    /// after execution.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, Permissions, SetAttrsOp};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::IoResult<()> {
    /// let results = fs.vset_attrs_ops_each(&[
    ///     SetAttrsOp::new("/file-1")
    ///         .permissions(Permissions::from_mode(0o640))
    ///         .len(1024),
    ///     SetAttrsOp::new("/file-2").len(0),
    /// ])?;
    /// for result in results {
    ///     result.map_err(vfsi_core::OpError::into_cause)?;
    /// }
    /// # Ok(())
    /// # }
    /// ```
    /// Handle targets and paths can share a batch:
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, Target, SetAttrsOp};
    /// # fn example<F: Vfsi>(fs: &F, file: &F::File) -> vfsi_core::IoResult<()> {
    /// let results = fs.vset_attrs_ops_each(&[
    ///     SetAttrsOp::file(file).len(1024),
    ///     SetAttrsOp::new(Target::Path(std::path::Path::new("/other"))).len(0)
    ///         .with_follow_final_symlink(false),
    /// ])?;
    /// for result in results {
    ///     result.map_err(vfsi_core::OpError::into_cause)?;
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn vset_attrs_ops_each(
        &self,
        ops: &[SetAttrsOp<impl AsTarget<Self::File>>],
    ) -> crate::EachResult<()>;

    /// Create symbolic links from `(target text, link path)` pairs.
    ///
    /// Targets are stored verbatim, including relative or dangling targets. Parents must exist.
    /// Each request has its own outcome. Failures do not undo successful links.
    fn vsymlink_each(
        &self,
        pairs: &[(impl AsRef<Path>, impl AsRef<Path>)],
    ) -> crate::EachResult<()>;

    /// Read the target of each symbolic link without following it.
    ///
    /// Each result preserves the original path bytes, including non-UTF-8 names on Unix. Failed
    /// inputs leave other results available.
    fn vread_link_each(&self, paths: &[impl AsRef<Path>]) -> crate::EachResult<std::path::PathBuf>;

    /// Create hard links from `(existing source, new link path)` pairs.
    ///
    /// A final source symlink is linked directly. Cross-filesystem links can fail independently
    /// without undoing successful links.
    fn vhard_link_each(
        &self,
        pairs: &[(impl AsRef<Path>, impl AsRef<Path>)],
    ) -> crate::EachResult<()>;

    // Retain directories and synchronize files ------------------------------------
    // Retain directory identity or request durability for open files.

    /// Open directory handles without following final symlinks.
    ///
    /// Empty paths are invalid. Path-only backends report unsupported for valid
    /// directories and may report path validation errors for other inputs.
    /// Successful handles remain available across sibling failures. Empty vectors
    /// perform no I/O. See [`Self::vempty_open_dirs_each`] for an example that requires
    /// all opens to succeed.
    fn vopen_dirs_each(&self, paths: &[impl AsRef<Path>]) -> crate::EachResult<Self::Dir> {
        if paths.is_empty() {
            Ok(Vec::new())
        } else {
            Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
        }
    }

    /// Synchronize open files and report the outcome for each handle.
    ///
    /// Closed or foreign handles report `NotAttempted`. Valid handles can still be
    /// synchronized. Outcomes follow input order. Empty batches perform no I/O. Ambiguous
    /// failures are never replayed automatically.
    fn vfsync_each(
        &self,
        files: &[&Self::File],
        mode: crate::api::SyncMode,
    ) -> crate::EachResult<()>;

    // Inspect the client ----------------------------------------------------------
    // Check supported operations, resource limits, and object ID scope.

    /// Report which operations the client supports.
    ///
    /// Routed clients report operations common to their routes. Access to a particular path
    /// still depends on permissions.
    fn capabilities(&self) -> IoResult<crate::api::Capabilities>;

    /// Return the client’s default resource limits for reads and traversal.
    ///
    /// This only inspects policy; it performs no filesystem I/O. Configure a
    /// concrete client's builder or `with_limits` to change its defaults.
    ///
    /// ```no_run
    /// use vfsi_core::api::Vfsi;
    /// # fn example(fs: &impl Vfsi) {
    /// let limits = fs.limits();
    /// println!("aggregate read budget: {} bytes", limits.max_read_bytes());
    /// println!("walk depth: {}", limits.max_walk_depth().get());
    /// # }
    /// ```
    fn limits(&self) -> ResourceLimits;

    /// Check whether two paths share a namespace for object IDs.
    ///
    /// Single-backend clients use the default. Routers must override it because unrelated
    /// servers can assign the same numeric ID. This checks the routes without testing object
    /// equality or existence.
    fn same_object_namespace(&self, _left: &Path, _right: &Path) -> bool {
        true
    }

    /// Reject transfer overlap visible in a client's mounted namespace.
    #[doc(hidden)]
    fn check_transfer_mounts(
        &self,
        _roots: &[crate::internal::TransferRoot<'_>],
        _max_path_bytes: usize,
    ) -> crate::VResult<()> {
        Ok(())
    }

    /// Report whether symlink targets collapse parent components before lookup.
    /// Transfer helpers use this for otherwise ambiguous ancestor aliases.
    #[doc(hidden)]
    fn normalizes_symlink_targets_lexically(&self) -> bool {
        false
    }

    /// Compare names from routed filesystem views using observed metadata.
    /// Routers may use a common identity representation or return an error if
    /// it is unsafe to assume the objects differ. `None` uses ordinary IDs.
    #[doc(hidden)]
    fn compare_routed_objects(
        &self,
        pairs: &[(
            crate::internal::ObservedObject<'_>,
            crate::internal::ObservedObject<'_>,
        )],
    ) -> Vec<crate::IoResult<Option<bool>>> {
        pairs.iter().map(|_| Ok(None)).collect()
    }

    /// Check which regular-file pairs can use a single backend for copying.
    /// This advisory route check returns one decision per pair in input order.
    /// A compatible route does not guarantee that COPY will succeed.
    #[doc(hidden)]
    fn supports_regular_path_copies(&self, pairs: &[(&Path, &Path)]) -> Vec<bool> {
        vec![true; pairs.len()]
    }
}
