use crate::api::{
    AsTarget, Attrs, CopyOptions, CreateDirOp, DirectoryListing, OpenOp, ResourceLimits, Result,
    SetAttrsOp, WriteOutput,
};
use std::path::Path;

use super::{DirHandle, FileHandle};

/// Vectorized filesystem operations with one outcome per input.
///
/// Submit independent requests together so the backend can batch them. Results
/// follow input order even when requests execute in a different order. A failed
/// operation can have partial effects and does not roll back successful ones.
///
/// In `&[impl AsRef<Path>]`, each path has the same concrete type.
/// For pairs such as those in [`Self::vrename`], Rust infers the source
/// and destination types independently.
///
/// For complete small files, start with [`VfsiExt::read_files`](super::VfsiExt::read_files)
/// or [`VfsiExt::write_files`](super::VfsiExt::write_files). Use the vector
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
/// | [`vread`](Self::vread) | Read whole files and byte ranges with a separate result for each request. |
/// | [`vwrite`](Self::vwrite) | Write ranges to open files and report progress for each request. |
///
/// ## Query metadata
///
/// Query individual objects or their containing filesystems.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`vgetattrs`](Self::vgetattrs) | Read selected metadata for each path or open file. |
/// | [`vstatfs`](Self::vstatfs) | Query the containing filesystem for each path or open file. |
///
/// ## List and traverse directories
///
/// Choose callback delivery or manage page cursors yourself.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`vlistdirs`](Self::vlistdirs) | Visit pages of entries across roots, optionally descending into subdirectories. |
/// | [`vlistdir_pages`](Self::vlistdir_pages) | Fetch one page per directory and return cursors for further pages. |
///
/// ## File handles and streaming
///
/// Manage file handles explicitly or stream chunks directly from paths.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`vopen`](Self::vopen) | Open files with individual options and keep every successful handle. |
/// | [`vclose`](Self::vclose) | Close file handles in place and report each outcome. |
/// | [`vstream`](Self::vstream) | Deliver bounded chunks by callback and track progress for each file. |
///
/// ## Create and move entries
///
/// Create independent directories, copy file contents, or move existing entries.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`vmkdir`](Self::vmkdir) | Create independent directories with per-path permissions and outcomes. |
/// | [`vcopy`](Self::vcopy) | Copy file pairs with a separate outcome for each pair. |
/// | [`vrename`](Self::vrename) | Rename path pairs using one replacement or exchange policy. |
///
/// ## Remove entries and empty directories
///
/// Use paths for removal or retained handles to keep directory identity.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`vremove`](Self::vremove) | Remove entries, trees, or directory contents by path. |
/// | [`vempty_trees`](Self::vempty_trees) | Empty open directories recursively while keeping the directories themselves. |
///
/// ## Modify metadata and work with links
///
/// Update objects, create new links, or inspect symbolic link targets.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`vsetattrs`](Self::vsetattrs) | Apply selected changes to each path or open handle. |
/// | [`vsymlink`](Self::vsymlink) | Create symbolic links from `(target text, link path)` pairs. |
/// | [`vreadlink`](Self::vreadlink) | Read the target of each symbolic link without following it. |
/// | [`vhardlink`](Self::vhardlink) | Create hard links from `(existing source, new link path)` pairs. |
///
/// ## Retain directories and synchronize files
///
/// Retain directory identity or request durability for open files.
///
/// | Method | Purpose |
/// | --- | --- |
/// | [`vopen_dirs`](Self::vopen_dirs) | Open directory handles without following final symlinks. |
/// | [`vfsync`](Self::vfsync) | Synchronize open files and report the outcome for each handle. |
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
/// To stream data, use [`VfsiExt::stream`](super::VfsiExt::stream) for one file
/// or [`VfsiExt::stream_files`](super::VfsiExt::stream_files) for several.
/// [`vstream`](Self::vstream) keeps each file's progress.
///
/// Use `&impl Vfsi` or a generic type parameter. The generic methods rule out
/// `dyn Vfsi`. Import [`VfsiExt`](super::VfsiExt) to call convenience methods
/// on any implementation.
///
/// ```no_run
/// use vfsi_core::api::{Vfsi, VfsiExt};
/// use vfsi_core::IndexedError;
///
/// fn load_parts(fs: &impl Vfsi) -> Result<Vec<Vec<u8>>, IndexedError> {
///     fs.read_files(&["/file-1", "/file-2"])
/// }
/// ```
///
/// # Paths and handles
///
/// A leading `/` refers to the client's configured root. This maps paths
/// without providing security confinement. Use handles from the same
/// connection as the client that issues the request.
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
/// To request durability, call [`Self::vfsync`] before closing. Close handles
/// explicitly to observe errors. Dropping a handle attempts cleanup but
/// cannot report failures.
pub trait Vfsi {
    // Handle types ----------------------------------------------------------------
    // File and directory handles belong to the client that opened them.

    /// An open file handle owned by this client.
    type File: FileHandle + 'static;

    /// A directory handle that retains its identity across renames.
    type Dir: DirHandle + 'static;

    /// Look up one child without following symlinks in the parent or leaf.
    /// Return None only if the portable parent-page fallback is needed.
    #[doc(hidden)]
    fn strict_child_attrs(
        &self,
        _parent: &Path,
        _name: &std::ffi::OsStr,
        _fields: super::Attributes,
    ) -> Option<Result<Attrs>> {
        None
    }

    // Read and write files --------------------------------------------------------
    // Choose whole files or ranges for reads and open handles for writes.

    /// Read whole files and byte ranges with a separate result for each request.
    ///
    /// Use `ReadOp::whole` for a complete file, `ReadOp::range` to return bytes
    /// from an open file, or `ReadOp::into` to fill your own buffer. If you only
    /// need complete files and all must succeed, use
    /// [`VfsiExt::read_files`](super::VfsiExt::read_files) for bytes or
    /// [`VfsiExt::read_to_strings`](super::VfsiExt::read_to_strings) for UTF-8 text.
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
    /// reads. Use `ReadOptions` to override [`Self::limits`] or [`Self::vstream`]
    /// for large files. Reads do not provide a snapshot.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, ReadOp, ReadOptions};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    /// let outcomes = fs.vread(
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
    /// use vfsi_core::api::{Vfsi, VfsiExt, FileHandle, ReadOp};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    /// let file = fs.open("/large")?;
    /// let mut buffer = [0_u8; 4096];
    /// let requests = [
    ///     ReadOp::whole("/config"),
    ///     ReadOp::range(&file, 1024, 4096),
    ///     ReadOp::into(&file, 8192, &mut buffer),
    /// ];
    /// let result = fs.vread(requests, Default::default());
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
    fn vread<'a>(
        &self,
        ops: impl IntoIterator<Item = crate::api::ReadOp<'a, Self::File>>,
        options: crate::api::ReadOptions,
    ) -> crate::VecResult<crate::api::ReadOutput>;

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
    /// [`Self::vfsync`] to request durability.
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
    /// # fn example<F: Vfsi>(fs: &F, file: &F::File) -> vfsi_core::api::Result<()> {
    ///
    /// let writes = [
    ///     WriteOp::at(file, 0, b"hello"),
    ///     WriteOp::at(file, 4096, b"world"),
    /// ];
    /// let options = WriteOptions::new().with_write_all(true);
    /// let outcomes = fs.vwrite(writes, options)?;
    /// for (index, outcome) in outcomes.into_iter().enumerate() {
    ///     match outcome {
    ///         Ok(write) => println!("{index}: {} bytes", write.bytes_written),
    ///         Err(error) => eprintln!("{index}: {error}"),
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn vwrite<'a>(
        &self,
        ops: impl AsRef<[crate::api::WriteOp<'a, Self::File>]>,
        options: crate::api::WriteOptions,
    ) -> crate::VecResult<WriteOutput>;

    // Query metadata --------------------------------------------------------------
    // Query individual objects or their containing filesystems.

    /// Read selected metadata for each path or open file.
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
    /// # fn example(fs: &impl Vfsi) -> std::io::Result<()> {
    /// let options = AttrsOptions::nofollow(Attributes::MODE | Attributes::SIZE);
    /// let paths = ["/file-1", "/link"];
    /// for (path, result) in paths.iter().zip(fs.vgetattrs(&paths, options)?) {
    ///     match result {
    ///         Ok(attrs) => println!("{path} size {:?}", attrs.len()),
    ///         Err(error) => eprintln!("{path} {error}"),
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn vgetattrs(
        &self,
        paths: &[impl AsTarget<Self::File>],
        options: crate::api::AttrsOptions,
    ) -> crate::VecResult<Attrs>;

    /// Query the containing filesystem for each path or open file.
    ///
    /// Path queries follow symlinks. Open handles retain their original identity. Unsupported
    /// fields are `None`.
    ///
    /// Outcomes follow input order even if execution does not. Outer errors reject the call
    /// before dispatch. One failed query leaves independent results available. Use
    /// [`filesystem_stats_targets`](super::VfsiExt::filesystem_stats_targets) if every query must succeed.
    fn vstatfs(
        &self,
        targets: &[impl AsTarget<Self::File>],
    ) -> crate::VecResult<crate::FilesystemStats>;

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
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    ///
    /// let roots = ["/tree-1", "/tree-2"];
    /// let depth = DepthLimit::new(8).expect("finite depth");
    /// let options = ListDirOptions::tree().with_max_depth(depth);
    /// let outcomes = fs.vlistdirs(&roots, options, |index, page| {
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
    fn vlistdirs<C: Into<crate::api::ListDirControl>>(
        &self,
        paths: &[impl AsRef<Path>],
        options: crate::api::ListDirOptions,
        callback: impl FnMut(usize, DirectoryListing) -> Result<C>,
    ) -> crate::VecResult<crate::api::TraversalCompletion>;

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
    /// let pages = fs.vlistdir_pages(&paths, vec![None, None], options)?;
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
    fn vlistdir_pages(
        &self,
        paths: &[impl AsRef<Path>],
        cursors: Vec<Option<crate::api::DirectoryCursor>>,
        options: crate::api::ListDirOptions,
    ) -> crate::VecResult<crate::api::DirectoryPage> {
        super::paging::fallback_pages(self, paths, cursors, options)
    }

    // File handles and streaming --------------------------------------------------
    // Manage file handles explicitly or stream chunks directly from paths.

    /// Open files with individual options and keep every successful handle.
    ///
    /// Each successful handle belongs to the caller even if another open fails. A failed open
    /// may already have created or truncated a file. There is no rollback or execution order
    /// guarantee. Single requests use the same engine and symlink rules. Use
    /// [`VfsiExt::open_batch`](super::VfsiExt::open_batch) when all opens must succeed.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, FileHandle, OpenFlags, OpenOp};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    /// let outcomes = fs.vopen(&[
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
    fn vopen(&self, ops: &[OpenOp]) -> crate::VecResult<Self::File>;

    /// Close file handles in place and report each outcome.
    ///
    /// A confirmed close disarms the handle even if another close fails. Already closed handles
    /// succeed without I/O. A failed handle retains cleanup ownership. After a lost reply, the
    /// remote file may already be closed.
    ///
    /// Unlike [`close_files`](super::VfsiExt::close_files), this borrows the handles. After an error,
    /// `is_closed()` reports local cleanup ownership only; reconcile/close the
    /// retained handles rather than resuming ordinary I/O as if nothing happened.
    /// A successful retry can retire a local handle after cleanup has already
    /// transferred to the backend and remains pending until session teardown.
    ///
    /// ```no_run
    /// use vfsi_core::api::{FileHandle, Vfsi};
    /// # fn example<F: Vfsi>(fs: &F, files: &mut [F::File]) -> std::io::Result<()> {
    /// let outcomes = fs.vclose(files)?;
    /// for (file, outcome) in files.iter().zip(outcomes) {
    ///     if let Err(error) = outcome {
    ///         eprintln!("close failed ({error}), cleanup retained = {}", !file.is_closed());
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn vclose(&self, files: &mut [Self::File]) -> crate::VecResult<()>;

    /// Deliver bounded chunks by callback and track progress for each file.
    ///
    /// [`StreamOptions`](crate::api::StreamOptions) sets the maximum chunk size.
    /// The callback receives the input index, byte offset, and a borrowed chunk.
    /// Deliver nonempty, contiguous chunks starting at offset zero for each
    /// file. Chunks from different files can be interleaved.
    /// A read or callback error affects that file. Other files can still succeed.
    /// Use [`VfsiExt::stream`](super::VfsiExt::stream) for one file or
    /// [`VfsiExt::stream_files`](super::VfsiExt::stream_files) if you only need
    /// the first error in input order.
    ///
    /// ```no_run
    /// use std::num::NonZeroUsize;
    /// use std::ops::ControlFlow;
    /// # use vfsi_core::api::{StreamOptions, Vfsi};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    ///
    /// let size = NonZeroUsize::new(256 * 1024).unwrap();
    /// let options = StreamOptions::new().with_chunk_size(size);
    /// let paths = ["/large-1", "/large-2"];
    ///
    /// let outcomes = fs.vstream(&paths, options, |index, offset, chunk| {
    ///     println!("{} at {offset}: {} bytes", paths[index], chunk.len());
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
    fn vstream(
        &self,
        paths: &[impl AsRef<Path>],
        options: crate::api::StreamOptions,
        callback: impl FnMut(usize, u64, &[u8]) -> Result<std::ops::ControlFlow<()>>,
    ) -> crate::VecResult<crate::api::StreamCompletion>;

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
    /// # fn example(fs: &impl Vfsi) -> std::io::Result<()> {
    /// fs.create_dir_all("/workspace")?;
    /// let dirs = [
    ///     CreateDirOp::new("/workspace/input", 0o750),
    ///     CreateDirOp::new("/workspace/output", 0o700),
    /// ];
    /// for (dir, result) in dirs.iter().zip(fs.vmkdir(&dirs)?) {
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
    fn vmkdir(&self, ops: &[CreateDirOp<impl AsRef<Path>>]) -> crate::VecResult<()>;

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
    /// # fn example(fs: &impl Vfsi) -> std::io::Result<()> {
    /// let pairs = [("/input/file-1", "/output/file-1"), ("/input/file-2", "/output/file-2")];
    /// for ((source, _), result) in pairs.iter().zip(fs.vcopy(&pairs, CopyOptions::default())?) {
    ///     if let Err(error) = result {
    ///         eprintln!("{source}: {}", error.cause());
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn vcopy(
        &self,
        pairs: &[(impl AsRef<Path>, impl AsRef<Path>)],
        options: CopyOptions,
    ) -> crate::VecResult<()>;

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
    /// # fn example(fs: &impl Vfsi) -> std::io::Result<()> {
    /// let pairs = [("/old-1", "/new-1"), ("/old-2", "/new-2")];
    /// let results = fs.vrename(&pairs, RenameMode::Replace)?;
    /// for ((from, to), result) in pairs.iter().zip(results) {
    ///     if let Err(error) = result {
    ///         eprintln!("{from} -> {to} failed ({:?})", error.state());
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn vrename(
        &self,
        pairs: &[(impl AsRef<Path>, impl AsRef<Path>)],
        options: crate::api::RenameMode,
    ) -> crate::VecResult<()>;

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
    /// [`Self::vempty_trees`] on a backend that supports retained handles.
    ///
    /// Failures may follow partial mutations, without rollback. Each root retains
    /// its own outcome. Ordinary failures do not suppress independent roots.
    /// Options control bounded retries and continuation within each root. Fatal
    /// errors may leave later roots untouched.
    ///
    /// ```no_run
    /// use vfsi_core::api::{RemoveMode, Vfsi};
    /// # fn example(fs: &impl Vfsi) -> vfsi_core::api::Result<()> {
    /// let paths = ["/scratch-1", "/scratch-2"];
    /// let outcomes = fs.vremove(&paths, RemoveMode::Contents)?;
    /// for (path, outcome) in paths.iter().zip(outcomes) {
    ///     if let Err(error) = outcome {
    ///         eprintln!("{path}: {error}");
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn vremove(
        &self,
        paths: &[impl AsRef<Path>],
        options: impl Into<crate::api::RemoveOptions>,
    ) -> crate::VecResult<()>;

    /// Empty open directories recursively while keeping the directories themselves.
    ///
    /// Borrow handles from [`Self::vopen_dirs`]. Each handle continues to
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
    /// let dirs = fs.vopen_dirs(&["/scratch", "/cache"])?
    ///     .into_iter()
    ///     .collect::<Result<Vec<_>, _>>()?;
    /// let handles: Vec<_> = dirs.iter().collect();
    /// for outcome in fs.vempty_trees(&handles, RemoveOptions::new())? {
    ///     outcome?;
    /// }
    /// # Ok(())
    /// # }
    /// ```
    fn vempty_trees(
        &self,
        dirs: &[&Self::Dir],
        options: crate::RemoveOptions,
    ) -> crate::VecResult<()> {
        let _ = options;
        if dirs.is_empty() {
            Ok(Vec::new())
        } else {
            Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
        }
    }

    // Modify metadata and work with links -----------------------------------------
    // Update objects, create new links, or inspect symbolic link targets.

    /// Apply selected changes to each path or open handle.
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
    /// [`VfsiExt::set_attrs_batch`](super::VfsiExt::set_attrs_batch) to select the first error
    /// after execution.
    ///
    /// ```no_run
    /// use vfsi_core::api::{Vfsi, Permissions, SetAttrsOp};
    /// # fn example(fs: &impl Vfsi) -> std::io::Result<()> {
    /// let results = fs.vsetattrs(&[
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
    /// # fn example<F: Vfsi>(fs: &F, file: &F::File) -> std::io::Result<()> {
    /// let results = fs.vsetattrs(&[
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
    fn vsetattrs(&self, ops: &[SetAttrsOp<impl AsTarget<Self::File>>]) -> crate::VecResult<()>;

    /// Create symbolic links from `(target text, link path)` pairs.
    ///
    /// Targets are stored verbatim, including relative or dangling targets. Parents must exist.
    /// Each request has its own outcome. Failures do not undo successful links.
    fn vsymlink(&self, pairs: &[(impl AsRef<Path>, impl AsRef<Path>)]) -> crate::VecResult<()>;

    /// Read the target of each symbolic link without following it.
    ///
    /// Each result preserves the original path bytes, including non-UTF-8 names on Unix. Failed
    /// inputs leave other results available.
    fn vreadlink(&self, paths: &[impl AsRef<Path>]) -> crate::VecResult<std::path::PathBuf>;

    /// Create hard links from `(existing source, new link path)` pairs.
    ///
    /// A final source symlink is linked directly. Cross-filesystem links can fail independently
    /// without undoing successful links.
    fn vhardlink(&self, pairs: &[(impl AsRef<Path>, impl AsRef<Path>)]) -> crate::VecResult<()>;

    // Retain directories and synchronize files ------------------------------------
    // Retain directory identity or request durability for open files.

    /// Open directory handles without following final symlinks.
    ///
    /// Empty paths are invalid. Path-only backends report unsupported for valid
    /// directories and may report path validation errors for other inputs.
    /// Successful handles remain available across sibling failures. Empty vectors
    /// perform no I/O. See [`Self::vempty_trees`] for an example that requires
    /// all opens to succeed.
    fn vopen_dirs(&self, paths: &[impl AsRef<Path>]) -> crate::VecResult<Self::Dir> {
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
    fn vfsync(&self, files: &[&Self::File], mode: crate::api::SyncMode) -> crate::VecResult<()>;

    // Inspect the client ----------------------------------------------------------
    // Check supported operations, resource limits, and object ID scope.

    /// Report which operations the client supports.
    ///
    /// Routed clients report operations common to their routes. Access to a particular path
    /// still depends on permissions.
    fn capabilities(&self) -> Result<crate::api::Capabilities>;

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
    ) -> std::result::Result<(), crate::IndexedError> {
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
    ) -> Vec<crate::VfResult<Option<bool>>> {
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
