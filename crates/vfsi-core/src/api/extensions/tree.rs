use crate::api::{
    EachResult, Error, ErrorKind, IoResult, OpError, OpenOptions, ScalarExt, Vfsi, VfsiExt,
    WriteOp, WriteOptions,
};
use crate::internal::errors::{from_shared, share_op_cause, shared_source, suppress_interrupted};
use std::{
    collections::{HashMap, HashSet},
    io::{Read, Write},
    path::{Component, Path, PathBuf},
};

mod builder;
pub use builder::TreeBuilder;
mod publication;
use publication::Stage;
mod sources;
use sources::{Transfer, source_len, stream, transfer};

/// A relative destination and its single-use content source.
///
/// Use [`Self::dir`] for empty directories. Missing parents are inferred,
/// so a directory entry may follow its children.
/// Use normal relative components such as `docs/index.html`. Empty components,
/// trailing separators, components ending in a dot or space, colons and NULs
/// are rejected. Both slash styles are checked for invalid components.
///
/// Source paths use the client's namespace. Keep sources stable and independent of output
/// paths, including aliases. Only the destination is relative to the tree root.
pub struct TreeEntry<'a> {
    path: PathBuf,
    kind: Kind<'a>,
}

enum Kind<'a> {
    Directory,
    Bytes(std::borrow::Cow<'a, [u8]>),
    Reader(Box<dyn Read + 'a>),
    Copy(PathBuf),
    Rename(PathBuf),
}

impl Kind<'_> {
    fn is_file(&self) -> bool {
        !matches!(self, Self::Directory)
    }
    fn source(&self) -> Option<&Path> {
        match self {
            Self::Copy(p) | Self::Rename(p) => Some(p),
            _ => None,
        }
    }
}
impl std::fmt::Debug for TreeEntry<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self.kind {
            Kind::Directory => "dir",
            Kind::Bytes(_) => "file",
            Kind::Reader(_) => "reader",
            Kind::Copy(_) => "copy",
            Kind::Rename(_) => "rename",
        };
        f.debug_struct("TreeEntry")
            .field("path", &self.path)
            .field("kind", &kind)
            .finish()
    }
}
impl<'a> TreeEntry<'a> {
    /// Include a directory even when it has no children.
    pub fn dir(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            kind: Kind::Directory,
        }
    }
    /// Borrow bytes for a vectorized file write, including zero-length files.
    pub fn file(path: impl Into<PathBuf>, data: &'a [u8]) -> Self {
        Self {
            path: path.into(),
            kind: Kind::Bytes(data.into()),
        }
    }
    /// Read from the current position through EOF using bounded storage.
    /// A read error or byte limit can leave partial output in Fresh or direct Replace mode.
    pub fn reader(path: impl Into<PathBuf>, reader: impl Read + 'a) -> Self {
        Self {
            path: path.into(),
            kind: Kind::Reader(Box::new(reader)),
        }
    }
    /// Copy a regular file via the backend. Merge modes publish via no-replace rename.
    /// The backend may offload copying. The source is retained.
    pub fn copy(path: impl Into<PathBuf>, source: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            kind: Kind::Copy(source.into()),
        }
    }
    /// Atomically move a staged regular file to this destination without replacement.
    /// Cross-filesystem or unsupported moves fail without a copy/delete fallback.
    /// Whole-tree staging rejects this operation because it consumes an external source.
    pub fn rename(path: impl Into<PathBuf>, source: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            kind: Kind::Rename(source.into()),
        }
    }
}

/// Destination policy for batch and streaming tree creation.
///
/// New files in merge modes and new roots in [`Self::Atomic`] require
/// [`Capabilities::RENAME_NOREPLACE`](crate::Capabilities::RENAME_NOREPLACE).
/// Backends such as direct NFS and SMB can return [`ErrorKind::Unsupported`]
/// at publication, after consuming input. [`Self::Replace`] without
/// [`Capabilities::RENAME_EXCHANGE`](crate::Capabilities::RENAME_EXCHANGE)
/// clears an existing directory before writing any entries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum TreeCreateMode {
    /// Create a new root under an existing parent and write files exclusively.
    /// No publication rename is needed for files or copies. Useful on direct NFS.
    /// Readers may see partial output and failures do not roll back the tree.
    /// A rename entry still requires no-replace rename support.
    Fresh,
    /// Require an absent, named root and publish the entire tree by one atomic
    /// no-replace directory rename. Missing ancestors may be created. Consuming
    /// rename entries are rejected to protect their sources on rollback.
    Atomic,
    /// Replace all contents. Linux POSIX and io_uring stage a sibling and atomically
    /// exchange it with an existing directory, or publish a missing root exclusively.
    /// Backends without RENAME_EXCHANGE clear the root immediately and write directly.
    /// Those writes are destructive and can leave partial files.
    /// Staged replacement rejects consuming renames. A rejected exchange never
    /// falls back to direct writes. Cleanup after a successful swap is best effort.
    Replace,
    /// Reuse directories and publish each completed file by no-replace rename.
    /// Retry only definitively failed entries with fresh input. A successful
    /// sibling will report AlreadyExists if replayed.
    #[default]
    Merge,
    /// Atomically replace existing regular byte and reader targets with new files.
    /// Hard links and open handles retain the old file identity.
    /// Copy and rename always require a missing destination.
    /// Reject symlinks, special files and file/directory conflicts.
    MergeOverwrite,
}

/// Limits for creating regular files and directories. The destination root and
/// its ancestors must be trusted. Existing directories below it are checked
/// without following the final link. Path checks and opens are separate operations:
/// use a private, stable destination. This is **not** a sandbox for hostile archives
/// or concurrent namespace changes.
///
/// [`TreeCreateMode`] controls when readers see changes. A crash or ambiguous
/// rename may leave a staging name. Publication does not imply durability.
#[derive(Debug, Clone, Copy)]
pub struct TreeOptions {
    mode: TreeCreateMode,
    entries: usize,
    depth: usize,
    bytes: u64,
    paths: usize,
    batch: usize,
}
impl Default for TreeOptions {
    fn default() -> Self {
        Self::new()
    }
}
impl TreeOptions {
    /// Allow 100,000 explicit entries, 128 levels, 64 MiB of names and 16 GiB of data.
    pub const fn new() -> Self {
        Self {
            mode: TreeCreateMode::Merge,
            entries: 100_000,
            depth: 128,
            bytes: 16 << 30,
            paths: 64 << 20,
            batch: BATCH_SIZE,
        }
    }
    /// Choose the destination policy. Defaults to [TreeCreateMode::Merge].
    pub const fn with_mode(mut self, mode: TreeCreateMode) -> Self {
        self.mode = mode;
        self
    }
    /// Return the destination policy.
    pub const fn mode(self) -> TreeCreateMode {
        self.mode
    }
    /// Bound the number of independent operations per batch. Backends can split
    /// batches further to respect protocol and resource limits.
    pub const fn with_batch_size(mut self, size: std::num::NonZeroUsize) -> Self {
        self.batch = size.get();
        self
    }
    /// Limit explicit entries.
    pub const fn with_max_entries(mut self, n: usize) -> Self {
        self.entries = n;
        self
    }
    /// Limit relative path components.
    pub const fn with_max_depth(mut self, n: usize) -> Self {
        self.depth = n;
        self
    }
    /// Limit cumulative file contents, including logical sizes of copies and moves.
    /// A batch reserves known sizes before readers share the remainder.
    /// A [`TreeWriter`] charges entries in the order supplied.
    pub const fn with_max_bytes(mut self, n: u64) -> Self {
        self.bytes = n;
        self
    }
    /// Limit cumulative encoded bytes of explicit relative names.
    pub const fn with_max_path_bytes(mut self, n: usize) -> Self {
        self.paths = n;
        self
    }
    fn reserve(&mut self, path: &Path) -> IoResult<()> {
        if self.entries == 0
            || path.as_os_str().len() > self.paths
            || path.components().count() > self.depth
        {
            return Err(limit());
        }
        self.entries -= 1;
        self.paths -= path.as_os_str().len();
        Ok(())
    }
}
fn limit() -> Error {
    Error::new(ErrorKind::InvalidInput, "tree creation limit exceeded")
}
fn invalid() -> Error {
    Error::new(ErrorKind::InvalidInput, "invalid or duplicate tree entry")
}
fn validate(path: &Path) -> IoResult<()> {
    let raw = path.as_os_str().as_encoded_bytes();
    if raw.is_empty()
        || raw.contains(&0)
        || raw.contains(&b':')
        || path
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
        || raw
            .split(|&b| b == b'/' || b == b'\\')
            .any(|s| s.is_empty() || s.ends_with(b".") || s.ends_with(b" "))
    {
        return Err(invalid());
    }
    Ok(())
}
fn check_dir(fs: &(impl Vfsi + ?Sized), path: &Path) -> IoResult<()> {
    if fs.attrs_nofollow(path)?.is_dir() {
        Ok(())
    } else {
        Err(ErrorKind::NotADirectory.into())
    }
}
fn directory_result(
    fs: &(impl Vfsi + ?Sized),
    path: &Path,
    outcome: crate::OpResult<()>,
) -> crate::OpResult<()> {
    match outcome {
        Err(e)
            if e.state() == crate::FailureState::Failed
                && e.cause().kind() == ErrorKind::AlreadyExists =>
        {
            check_dir(fs, path).map_err(|e| OpError::failed(e, None))
        }
        other => other,
    }
}
fn ensure_dir(fs: &(impl Vfsi + ?Sized), path: &Path) -> crate::OpResult<()> {
    let outcome = crate::internal::vec_result_slots(fs.vmkdir_each(&[path]), 1)
        .pop()
        .unwrap();
    directory_result(fs, path, outcome)
}
// Only a definitive missing-path reply permits creation. Keep rejected or
// uncertain metadata requests distinct from a missing file.
fn overwrite_checks(
    fs: &(impl Vfsi + ?Sized),
    paths: &[PathBuf],
) -> impl Iterator<Item = IoResult<bool>> {
    let options = crate::api::AttrsOptions::nofollow(crate::api::Attributes::stat());
    crate::internal::vec_result_slots(fs.vattrs_each(paths, options), paths.len())
        .into_iter()
        .map(|reply| match reply {
            Ok(attrs) if attrs.is_file() => Ok(true),
            Ok(_) => Err(Error::new(
                ErrorKind::AlreadyExists,
                "tree destination is not a regular file",
            )),
            Err(e)
                if e.state() == crate::FailureState::Failed
                    && e.cause().kind() == ErrorKind::NotFound =>
            {
                Ok(false)
            }
            Err(e) => Err(e.into_cause()),
        })
}

fn setup(fs: &(impl Vfsi + ?Sized), root: &Path, mode: TreeCreateMode) -> IoResult<()> {
    if root.as_os_str().is_empty() {
        return Err(invalid());
    }
    if root.file_name().is_none() {
        return match mode {
            TreeCreateMode::Atomic | TreeCreateMode::Fresh => Err(ErrorKind::AlreadyExists.into()),
            TreeCreateMode::Replace => Err(invalid()),
            _ => check_dir(fs, root),
        };
    }
    // Strip trailing separators and dot components before checking a final link.
    let root = root.components().as_path();
    let create_root = || {
        crate::internal::vec_result_slots(fs.vmkdir_each(&[root]), 1)
            .pop()
            .unwrap()
    };
    if mode == TreeCreateMode::Fresh {
        return create_root().map_err(OpError::into_cause);
    }
    let outcome = match create_root() {
        Err(e)
            if e.state() == crate::FailureState::Failed
                && e.cause().kind() == ErrorKind::NotFound =>
        {
            let parent = root
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .ok_or_else(|| e.into_cause())?;
            fs.create_dir_all(parent)?;
            create_root()
        }
        other => other,
    };
    if mode == TreeCreateMode::Atomic || outcome.is_ok() {
        return outcome.map_err(OpError::into_cause);
    }
    directory_result(fs, root, outcome).map_err(OpError::into_cause)?;
    if mode == TreeCreateMode::Replace {
        fs.empty_tree(root)?;
    }
    Ok(())
}

const BATCH_SIZE: usize = 128;

pub(super) fn create<'a>(
    fs: &(impl Vfsi + ?Sized),
    root: &Path,
    manifest: impl IntoIterator<Item = TreeEntry<'a>>,
    mut budget: TreeOptions,
    report_cancelled: bool,
) -> EachResult<()> {
    let mut entries = Vec::new();
    for entry in manifest {
        if budget.mode == TreeCreateMode::Atomic && matches!(entry.kind, Kind::Rename(_)) {
            return Err(invalid());
        }
        budget.reserve(&entry.path)?;
        entries.push(entry);
    }
    // Use the same comparison for duplicate detection, parent dependencies
    // and destructive preflight. Keep the original spelling for backend I/O.
    #[cfg(windows)]
    let keys = entries
        .iter()
        .map(|e| sources::key(&e.path))
        .collect::<Vec<_>>();
    #[cfg(windows)]
    let key = |i: usize| keys[i].as_path();
    #[cfg(not(windows))]
    let key = |i: usize| entries[i].path.as_path();
    let mut names = HashMap::new();
    let mut results = Vec::with_capacity(entries.len());
    for (i, e) in entries.iter().enumerate() {
        let result = validate(&e.path).and_then(|()| {
            if names.contains_key(key(i)) {
                return Err(invalid());
            }
            names.insert(key(i), i);
            Ok(())
        });
        if result.is_ok()
            && let Kind::Bytes(data) = &e.kind
        {
            budget.bytes = budget
                .bytes
                .checked_sub(data.len() as u64)
                .ok_or_else(limit)?;
        }
        results.push(result.map_err(OpError::not_attempted));
    }
    // Per-entry merge can still apply independent siblings. Whole-tree
    // policies and single-result builds reject manifest conflicts up front.
    let strict = !report_cancelled
        || matches!(
            budget.mode,
            TreeCreateMode::Replace | TreeCreateMode::Atomic | TreeCreateMode::Fresh
        );
    if strict {
        for (path, &i) in &names {
            for parent in path.ancestors().skip(1) {
                if let Some(&j) = names.get(parent)
                    && entries[j].kind.is_file()
                {
                    results[i.max(j)] = Err(OpError::not_attempted(invalid()));
                    break;
                }
            }
        }
    }
    if !strict || results.iter().all(Result::is_ok) {
        sources::preflight(fs, root, &entries, &mut results, &mut budget)?;
    }
    if strict && results.iter().any(Result::is_err) {
        if report_cancelled {
            // No entry ran. Preserve the preflight cause (for example a
            // missing copy source) instead of reporting a generic conflict.
            return Err(results
                .into_iter()
                .find_map(Result::err)
                .unwrap()
                .into_cause());
        }
        return Ok(results);
    }
    if !strict && results.iter().all(Result::is_err) {
        return Ok(results);
    }
    if matches!(
        budget.mode,
        TreeCreateMode::Merge | TreeCreateMode::MergeOverwrite
    ) && entries.is_empty()
    {
        return Ok(results);
    }
    let consumes_source = entries
        .iter()
        .any(|entry| matches!(entry.kind, Kind::Rename(_)));
    if consumes_source
        && budget.mode == TreeCreateMode::Fresh
        && !fs
            .capabilities()?
            .contains(crate::Capabilities::RENAME_NOREPLACE)
    {
        return Err(ErrorKind::Unsupported.into());
    }
    let stage = Stage::root(fs, root, budget.mode, consumes_source)?;
    let root = stage.path.as_path();
    // Borrow prefixes from the manifest. At each level only independent names are submitted.
    let mut levels = Vec::<Vec<(&Path, &Path)>>::new();
    let mut scheduled = HashSet::new();
    for (i, entry) in entries.iter().enumerate() {
        if results[i].is_err() {
            continue;
        }
        let path = &entry.path;
        let mut parts = key(i)
            .ancestors()
            .zip(path.ancestors())
            .skip(usize::from(entry.kind.is_file()))
            .take_while(|(k, _)| !k.as_os_str().is_empty())
            .collect::<Vec<_>>();
        levels.resize_with(levels.len().max(parts.len()), Vec::new);
        for (level, (k, p)) in levels.iter_mut().zip(parts.drain(..).rev()) {
            if scheduled.insert(k) {
                let original = names.get(k).map_or(p, |&j| entries[j].path.as_path());
                level.push((k, original));
            }
        }
    }
    drop(scheduled);
    let mut blocked = HashMap::new();
    for level in levels {
        let mut dirs = Vec::new();
        for (path, original) in level {
            if names.get(path).is_some_and(|&i| entries[i].kind.is_file()) {
                blocked.insert(path, shared_source(ErrorKind::NotADirectory.into()));
            } else if let Some(cause) = blocked.get(path.parent().unwrap()) {
                let cause = cause.clone();
                if let Some(&i) = names.get(path) {
                    results[i] = Err(OpError::not_attempted(from_shared(&cause)));
                }
                blocked.insert(path, cause);
            } else {
                dirs.push((path, original));
            }
        }
        for batch in dirs.chunks(budget.batch) {
            let paths = batch
                .iter()
                .map(|(_, original)| root.join(original))
                .collect::<Vec<_>>();
            let outcomes = crate::internal::vec_result_slots(fs.vmkdir_each(&paths), paths.len());
            for ((&(path, _), full), outcome) in batch.iter().zip(&paths).zip(outcomes) {
                let result = if budget.mode == TreeCreateMode::Fresh {
                    outcome
                } else {
                    directory_result(fs, full, outcome)
                };
                if let Err(mut e) = result {
                    blocked.insert(path, share_op_cause(&mut e));
                    if let Some(&i) = names.get(path) {
                        results[i] = Err(e);
                    }
                }
            }
        }
    }
    let mut files = Vec::new();
    for (i, e) in entries.iter().enumerate() {
        if e.kind.is_file() && results[i].is_ok() {
            if let Some(cause) = blocked.get(key(i).parent().unwrap()) {
                results[i] = Err(OpError::not_attempted(from_shared(cause)));
            } else if let Kind::Bytes(data) = &e.kind {
                files.push((i, &e.path, data.as_ref()));
            }
        }
    }
    for batch in files.chunks(budget.batch) {
        publication::write_batch(fs, root, budget.mode, batch, &mut results);
    }
    let mut buffer = Vec::new();
    let mut copies = Vec::new();
    let mut moves = Vec::new();
    let mut failed_sources = HashSet::new();
    for (i, entry) in entries.into_iter().enumerate() {
        if results[i].is_err() {
            if let Kind::Copy(source) = entry.kind {
                failed_sources.insert(sources::key(&source));
            }
            continue;
        }
        match entry.kind {
            Kind::Reader(mut reader) => {
                results[i] = stream(
                    fs,
                    &root.join(entry.path),
                    reader.as_mut(),
                    &mut budget,
                    &mut buffer,
                )
            }
            Kind::Copy(source) => copies.push(Transfer {
                i,
                source,
                path: entry.path,
            }),
            Kind::Rename(source) => moves.push(Transfer {
                i,
                source,
                path: entry.path,
            }),
            _ => {}
        }
    }
    for batch in copies.chunks(budget.batch) {
        transfer(fs, root, batch, true, budget.mode, &mut results);
    }
    // A rename consumes its source. Preserve it when a dependent copy still
    // needs to be retried or reconciled, even across batch boundaries.
    if !moves.is_empty() {
        for copy in &copies {
            if results[copy.i].is_err() {
                failed_sources.insert(sources::key(&copy.source));
            }
        }
        moves.retain(|m| {
            if failed_sources.contains(&sources::key(&m.source)) {
                results[m.i] = Err(OpError::not_attempted(Error::other(
                    "source retained because a copy failed",
                )));
                return false;
            }
            true
        });
        for batch in moves.chunks(budget.batch) {
            transfer(fs, root, batch, false, budget.mode, &mut results);
        }
    }
    if !stage.staged() || results.iter().all(Result::is_ok) {
        stage.publish().map_err(OpError::into_cause)?;
    } else if report_cancelled {
        report_atomic_cancellation(&mut results);
    }
    Ok(results)
}

// Keep cancellation separate from the original entry failures so build_tree_with
// can report the real failure index even if an earlier sibling was cancelled.
fn report_atomic_cancellation(results: &mut [crate::OpResult<()>]) {
    if results.iter().any(Result::is_err) {
        for outcome in results {
            if outcome.is_ok() {
                *outcome = Err(OpError::failed(
                    Error::other("atomic tree publication cancelled by another entry"),
                    None,
                ));
            }
        }
    }
}

// A pending explicit file must be finished. In merge modes an unpublished
// file can instead be restarted with its original entry and byte budgets.
enum WriterState {
    Ready,
    Blocked,
    Retry(PathBuf),
}

/// Write a directory tree one entry at a time with [`VfsiExt::tree_writer`](crate::VfsiExt::tree_writer).
///
/// Use [`Self::write`] for bytes, [`Self::add`] for any [`TreeEntry`], or
/// [`Self::create_file`] for a producer that writes chunks. The writer retains
/// entry names for duplicate checks and reuses a 64 KiB buffer for readers.
/// For a known batch, [`VfsiExt::build_tree`](crate::VfsiExt::build_tree)
/// can group independent operations.
///
/// Finish each [`TreeFile`] before adding another entry. Then call [`Self::finish`]
/// even for an empty tree. Dropping a writer attempts to discard staged work.
/// Changes already visible at the destination remain in place.
///
/// This example requires a missing root and atomic no-replace rename.
///
/// ```
/// use std::io::{self, Write};
/// use vfsi_core::{TreeCreateMode, TreeOptions, VfsiExt};
///
/// fn report(fs: &impl VfsiExt) -> io::Result<()> {
///     let options = TreeOptions::new().with_mode(TreeCreateMode::Atomic);
///     let mut tree = fs.tree_writer("report", options)?;
///     tree.write("title", b"Results")?;
///     let mut file = tree.create_file("rows.csv")?;
///     for row in 0..10 {
///         writeln!(file, "{row},ok")?;
///     }
///     file.finish()?;
///     tree.finish()
/// }
/// ```
#[must_use = "finish the tree to check for unfinished files"]
pub struct TreeWriter<'a, F: Vfsi + ?Sized> {
    fs: &'a F,
    root: Stage<'a, F>,
    budget: TreeOptions,
    names: HashSet<PathBuf>,
    state: WriterState,
    buffer: Vec<u8>,
}
impl<'a, F: Vfsi + ?Sized> TreeWriter<'a, F> {
    pub(super) fn new(fs: &'a F, root: &Path, budget: TreeOptions) -> IoResult<Self> {
        let root = Stage::root(fs, root, budget.mode, false)?;
        Ok(Self {
            fs,
            root,
            budget,
            names: HashSet::new(),
            state: WriterState::Ready,
            buffer: Vec::new(),
        })
    }
    fn prepare(&self, path: &Path) -> IoResult<(PathBuf, TreeOptions)> {
        if !matches!(self.state, WriterState::Ready) {
            return Err(unfinished());
        }
        self.prepare_name(path)
    }
    fn prepare_name(&self, path: &Path) -> IoResult<(PathBuf, TreeOptions)> {
        validate(path)?;
        let mut available = self.budget;
        available.reserve(path)?;
        if self.names.contains(&sources::key(path)) {
            return Err(invalid());
        }
        let mut target = self.root.path.clone();
        for part in path.parent().unwrap().components() {
            target.push(part);
            ensure_dir(self.fs, &target).map_err(OpError::into_cause)?;
        }
        target.push(path.file_name().unwrap());
        Ok((target, available))
    }
    fn record(&mut self, path: &Path, available: TreeOptions) {
        self.budget = available;
        self.names.insert(sources::key(path));
    }
    /// Apply one entry immediately. A successful rename consumes its source.
    /// Unlike a manifest, the writer cannot check conflicts with future entries.
    /// Reader entries are closed before this call returns.
    ///
    /// ```
    /// use vfsi_core::{VfsiExt, TreeEntry, TreeOptions, IoResult};
    /// fn unpack(fs: &impl VfsiExt, input: impl std::io::Read) -> IoResult<()> {
    ///     let mut tree = fs.tree_writer("out", TreeOptions::new())?;
    ///     tree.add(TreeEntry::reader("data", input))?;
    ///     tree.add(TreeEntry::copy("logo", "assets/logo"))?;
    ///     tree.add(TreeEntry::rename("report", "staging/draft"))?;
    ///     tree.finish()
    /// }
    /// ```
    pub fn add(&mut self, entry: TreeEntry<'_>) -> IoResult<()> {
        let result = self.add_entry(entry);
        if result.is_err() && self.root.staged() {
            self.state = WriterState::Blocked;
        }
        result
    }
    fn add_entry(&mut self, entry: TreeEntry<'_>) -> IoResult<()> {
        let TreeEntry { path, kind } = entry;
        if self.root.staged() && matches!(kind, Kind::Rename(_)) {
            return Err(invalid());
        }
        match kind {
            Kind::Directory => self.mkdir(path),
            Kind::Bytes(data) => self.write(path, &data),
            Kind::Reader(mut reader) => {
                let (target, mut available) = self.prepare(&path)?;
                // A caller-provided reader can unwind. Leave the writer blocked
                // until the entry has returned a definite outcome.
                self.state = WriterState::Blocked;
                let result = stream(
                    self.fs,
                    &target,
                    reader.as_mut(),
                    &mut available,
                    &mut self.buffer,
                );
                self.state = WriterState::Ready;
                if result.as_ref().err().is_none_or(|e| {
                    e.state() == crate::FailureState::Unknown
                        || (matches!(
                            available.mode,
                            TreeCreateMode::Replace | TreeCreateMode::Fresh
                        ) && e.state() == crate::FailureState::Failed)
                }) {
                    self.record(&path, available);
                }
                if result
                    .as_ref()
                    .is_err_and(|e| e.state() == crate::FailureState::Unknown)
                {
                    self.state = WriterState::Blocked;
                }
                result.map_err(OpError::into_cause)
            }
            kind => {
                let copy = matches!(kind, Kind::Copy(_));
                let source = kind.source().unwrap();
                if !copy
                    && sources::key(source)
                        .strip_prefix(sources::key(&self.root.path))
                        .is_ok_and(|relative| self.names.contains(relative))
                {
                    return Err(Error::new(
                        ErrorKind::InvalidInput,
                        "cannot move a previously published tree entry",
                    ));
                }
                let (_, mut available) = self.prepare(&path)?;
                let len = source_len(self.fs, source)?;
                available.bytes = available.bytes.checked_sub(len).ok_or_else(limit)?;
                let mut results = [Ok(())];
                transfer(
                    self.fs,
                    &self.root.path,
                    &[Transfer {
                        i: 0,
                        source: source.to_owned(),
                        path: path.clone(),
                    }],
                    copy,
                    available.mode,
                    &mut results,
                );
                let [result] = results;
                if result
                    .as_ref()
                    .err()
                    .is_none_or(|e| e.state() == crate::FailureState::Unknown)
                {
                    self.record(&path, available);
                }
                if result
                    .as_ref()
                    .is_err_and(|e| e.state() == crate::FailureState::Unknown)
                {
                    self.state = WriterState::Blocked;
                }
                result.map_err(OpError::into_cause)
            }
        }
    }
    /// Create a directory and any missing parents.
    pub fn mkdir(&mut self, path: impl AsRef<Path>) -> IoResult<()> {
        let path = path.as_ref();
        let result = self.prepare(path).and_then(|(target, available)| {
            ensure_dir(self.fs, &target).map_err(OpError::into_cause)?;
            Ok(available)
        });
        if result.is_err() && self.root.staged() {
            self.state = WriterState::Blocked;
        }
        let available = result?;
        self.record(path, available);
        Ok(())
    }
    /// Create, write and close one file.
    pub fn write(&mut self, path: impl AsRef<Path>, data: &[u8]) -> IoResult<()> {
        if data.len() as u64 > self.budget.bytes {
            if self.root.staged() {
                self.state = WriterState::Blocked;
            }
            return Err(limit());
        }
        let mut file = self.create_file(path)?;
        file.write_all(data)?;
        file.finish()
    }
    /// Open a file under the configured destination policy. Call [TreeFile::finish] before the next entry.
    /// In merge modes, after dropping a file or a definite failure, reopen the same
    /// path to restart at byte zero. An uncertain publication blocks the writer.
    pub fn create_file(&mut self, path: impl AsRef<Path>) -> IoResult<TreeFile<'_, F>> {
        let path = path.as_ref();
        let prepared = match &self.state {
            WriterState::Retry(name) if name == path => self.prepare_name(path),
            _ => self.prepare(path),
        };
        let opened = prepared.and_then(|(target, available)| {
            let (stage, file) =
                Stage::open(self.fs, target, available.mode).map_err(OpError::into_cause)?;
            Ok((stage, file, available))
        });
        if opened.is_err() && self.root.staged() {
            self.state = WriterState::Blocked;
        }
        let (stage, file, available) = opened?;
        self.state = WriterState::Blocked;
        Ok(TreeFile {
            fs: self.fs,
            file: Some(file),
            stage: Some(stage),
            state: &mut self.state,
            budget: &mut self.budget,
            available,
            names: &mut self.names,
            path: path.to_owned(),
            offset: 0,
            failed: false,
        })
    }
    /// Publish a staged tree or check that no file remains unfinished.
    ///
    /// Any failed entry prevents whole-tree publication. In direct modes, check
    /// every entry result as well. This call does not repeat earlier errors or
    /// sync data to stable storage.
    pub fn finish(self) -> IoResult<()> {
        if !matches!(self.state, WriterState::Ready) {
            Err(unfinished())
        } else {
            self.root.publish().map_err(OpError::into_cause)
        }
    }
}
fn unfinished() -> Error {
    Error::other("tree file failed or was not finished")
}

/// An unbuffered, sequential [`Write`] sink from [`TreeWriter::create_file`].
///
/// Writes borrow the supplied chunk directly. [`Write::flush`] checks for
/// prior write errors. Only [`Self::finish`] reports close and publication
/// errors for this file. Neither operation requests a storage barrier.
///
/// A rejected interruption can be retried. Other failures leave the file
/// unfinished, since partial progress is possible.
#[must_use = "call finish to check the close result"]
pub struct TreeFile<'a, F: Vfsi + ?Sized> {
    fs: &'a F,
    file: Option<F::File>,
    stage: Option<Stage<'a, F>>,
    state: &'a mut WriterState,
    budget: &'a mut TreeOptions,
    available: TreeOptions,
    names: &'a mut HashSet<PathBuf>,
    path: PathBuf,
    offset: u64,
    failed: bool,
}
impl<F: Vfsi + ?Sized> TreeFile<'_, F> {
    fn allow_retry(&mut self) {
        if matches!(
            self.available.mode,
            TreeCreateMode::Merge | TreeCreateMode::MergeOverwrite
        ) {
            *self.state = WriterState::Retry(std::mem::take(&mut self.path));
        }
    }
    /// Close the file and publish it in merge modes.
    ///
    /// For a staged tree the file stays inside the staging directory until
    /// [`TreeWriter::finish`]. Dropping a file without finishing it leaves
    /// the writer unfinished. See [`TreeWriter::create_file`] for retry rules.
    pub fn finish(mut self) -> IoResult<()> {
        self.fs
            .vclose([self.file.take().unwrap()])
            .map_err(crate::IndexedError::into_cause)?;
        if self.failed {
            return Err(unfinished());
        }
        if let Err(error) = self.stage.take().unwrap().publish() {
            if error.state() != crate::FailureState::Unknown {
                self.allow_retry();
            }
            return Err(error.into_cause());
        }
        *self.budget = self.available;
        self.names.insert(sources::key(&self.path));
        *self.state = WriterState::Ready;
        Ok(())
    }
}
impl<F: Vfsi + ?Sized> Drop for TreeFile<'_, F> {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = self.fs.vclose([file]);
        }
        if self.stage.is_some() {
            self.allow_retry();
        }
    }
}
impl<F: Vfsi + ?Sized> Write for TreeFile<'_, F> {
    fn write(&mut self, data: &[u8]) -> IoResult<usize> {
        if self.failed {
            return Err(unfinished());
        }
        if data.is_empty() {
            return Ok(0);
        }
        let n = data.len() as u64;
        if n > self.available.bytes {
            self.failed = true;
            return Err(limit());
        }
        let ops = [WriteOp::at(self.file.as_ref().unwrap(), self.offset, data)];
        // Preserve interruption semantics for std::io::copy/write_all. A rejected
        // submission is retryable, but never replay uncertain or partial writes.
        let options = WriteOptions::new();
        let outcomes = self.fs.vwrite_ops_each(ops.as_slice(), options);
        let result = match outcomes {
            Err(e) if e.kind() == ErrorKind::Interrupted => return Err(e),
            Ok(mut slots) if slots.len() == 1 => match slots.pop().unwrap() {
                Ok(output) => super::writes::validate_write(&ops[0], output, options, true)
                    .map(|()| output.bytes_written),
                Err(e)
                    if e.state() == crate::FailureState::NotAttempted
                        && e.progress().is_none()
                        && e.cause().kind() == ErrorKind::Interrupted =>
                {
                    return Err(e.into_cause());
                }
                Err(e) => Err(suppress_interrupted(e.into_cause())),
            },
            Err(e) => Err(e),
            Ok(_) => Err(crate::internal::errors::invalid_reply(
                "invalid tree write result count",
            )),
        };
        let written = match result {
            Ok(n) if n > 0 => n,
            other => {
                self.failed = true;
                return Err(other.err().unwrap_or_else(|| ErrorKind::WriteZero.into()));
            }
        };
        self.offset += written as u64;
        self.available.bytes -= written as u64;
        Ok(written)
    }
    fn flush(&mut self) -> IoResult<()> {
        if self.failed {
            Err(unfinished())
        } else {
            Ok(())
        }
    }
}
