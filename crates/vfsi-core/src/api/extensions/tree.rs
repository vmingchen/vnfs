use crate::api::{
    EachResult, ErrorKind, IoError, IoResult, OpError, OpenOptions, ScalarExt, SetAttrs, Vfsi,
    VfsiExt, WriteOp, WriteOptions,
};
use crate::internal::errors::{from_shared, share_op_cause, shared_source, suppress_interrupted};
use crate::internal::ownership_slots;
use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    io::{Read, Write},
    path::{Component, Path, PathBuf},
};

mod builder;
mod finish;
pub use builder::{TreeBuilder, TreeImport, TreeImportOptions};
mod publication;
use publication::Stage;
mod sources;
pub use sources::StagedCopy;
pub(super) use sources::stage_copies;
use sources::{CopyEntry, copy_batch, stream};

/// A relative destination and its single-use content source.
///
/// Use [`Self::dir`] for empty directories. Missing parents are inferred,
/// so a directory entry may follow its children.
/// Use normal relative components such as `docs/index.html`. Empty components,
/// dot components, trailing separators and NULs are rejected. For stricter
/// cross-platform checks see [TreeOptions::with_portable_names].
///
/// Copy sources use the client's namespace. Keep them stable and independent of
/// outputs, including aliases. Destinations and hard-link primaries are relative
/// to the tree root. Symbolic link targets are stored verbatim.
pub struct TreeEntry<'a> {
    path: PathBuf,
    attrs: Option<Box<SetAttrs>>,
    kind: Kind<'a>,
}

enum Kind<'a> {
    Directory,
    Streamed,
    Bytes(std::borrow::Cow<'a, [u8]>),
    Reader(Box<dyn Read + 'a>),
    Copy(PathBuf),
    Symlink(PathBuf),
    HardLink(PathBuf),
}

impl Kind<'_> {
    fn is_file(&self) -> bool {
        !matches!(self, Self::Directory)
    }
}
impl std::fmt::Debug for TreeEntry<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self.kind {
            Kind::Directory => "dir",
            Kind::Streamed => "streamed",
            Kind::Bytes(_) => "file",
            Kind::Reader(_) => "reader",
            Kind::Copy(_) => "copy",
            Kind::Symlink(_) => "symlink",
            Kind::HardLink(_) => "hard_link",
        };
        f.debug_struct("TreeEntry")
            .field("path", &self.path)
            .field("kind", &kind)
            .finish()
    }
}
impl<'a> TreeEntry<'a> {
    /// Set permissions, ownership or timestamps before publishing a file or
    /// after completing a directory's children. Explicit directory updates
    /// also apply to reused directories. Length changes and link attributes
    /// are rejected. Set hard-link metadata on its primary file.
    pub fn with_attrs(mut self, attrs: SetAttrs) -> Self {
        self.attrs = Some(Box::new(attrs));
        self
    }

    /// Store the target text verbatim. A relative target is interpreted
    /// from the link's parent, and may be dangling or point outside the tree.
    pub fn symlink(path: impl Into<PathBuf>, target: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            attrs: None,
            kind: Kind::Symlink(target.into()),
        }
    }

    /// Link to a regular file declared in this tree, in either order.
    /// Both names are root-relative. MergeSkip cannot guarantee that an
    /// existing primary has the intended identity, so it rejects hard links.
    pub fn hard_link(path: impl Into<PathBuf>, primary: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            attrs: None,
            kind: Kind::HardLink(primary.into()),
        }
    }

    fn validate(&self, options: &TreeOptions, fs: &(impl Vfsi + ?Sized)) -> IoResult<()> {
        options.validate(&self.path, fs)?;
        if let Some(attrs) = &self.attrs
            && (invalid_attrs(**attrs) || matches!(self.kind, Kind::Symlink(_) | Kind::HardLink(_)))
        {
            return Err(invalid());
        }
        match &self.kind {
            Kind::Symlink(target)
                if target.as_os_str().is_empty()
                    || target.as_os_str().as_encoded_bytes().contains(&0) =>
            {
                Err(invalid())
            }
            Kind::HardLink(_) if options.mode == TreeBuildMode::MergeSkip => Err(invalid()),
            Kind::HardLink(target) => options.validate(target, fs),
            _ => Ok(()),
        }
    }

    /// Include a directory even when it has no children.
    pub fn dir(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            attrs: None,
            kind: Kind::Directory,
        }
    }
    /// Borrow bytes for a vectorized file write, including zero-length files.
    pub fn file(path: impl Into<PathBuf>, data: &'a [u8]) -> Self {
        Self {
            path: path.into(),
            attrs: None,
            kind: Kind::Bytes(data.into()),
        }
    }
    /// Read from the current position through EOF using bounded storage.
    /// A read error or byte limit can leave partial output in Fresh, MergeOverwrite or direct Replace mode.
    pub fn reader(path: impl Into<PathBuf>, reader: impl Read + 'a) -> Self {
        Self {
            path: path.into(),
            attrs: None,
            kind: Kind::Reader(Box::new(reader)),
        }
    }
    /// Copy a regular file via the backend. Merge modes apply the selected file conflict policy.
    /// The backend may offload copying. The source is retained.
    pub fn copy(path: impl Into<PathBuf>, source: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            attrs: None,
            kind: Kind::Copy(source.into()),
        }
    }
}

/// Choose how to build a directory tree and handle existing files.
///
/// The default [`Self::MergeStrict`] reuses directories and reports file
/// conflicts. Set the mode before adding entries to [`TreeBuilder`].
///
/// | Goal | Build mode |
/// | --- | --- |
/// | Write directly under a new root | [`Self::Fresh`] |
/// | Make a new tree visible in one rename | [`Self::Atomic`] |
/// | Discard the previous tree contents | [`Self::Replace`] |
/// | Keep existing files and report conflicts | [`Self::MergeStrict`] |
/// | Keep existing regular files and skip them successfully | [`Self::MergeSkip`] |
/// | Replace regular files individually by rename | [`Self::MergeReplace`] |
/// | Preserve existing file identities and hard links | [`Self::MergeOverwrite`] |
///
/// [`Self::MergeStrict`] and [`Self::MergeSkip`] publish completed writes and
/// copies using atomic no-replace rename or, on backends such as direct NFS
/// that advertise [`HARDLINKS`](crate::Capabilities::HARDLINKS) without
/// [`RENAME_NOREPLACE`](crate::Capabilities::RENAME_NOREPLACE), a hard link.
/// Removing the temporary name after a successful link is best effort.
/// A server can reject links after input has been consumed.
/// [`Self::Atomic`] roots still require no-replace rename.
///
/// [`Self::Replace`] without
/// [`Capabilities::RENAME_EXCHANGE`](crate::Capabilities::RENAME_EXCHANGE)
/// clears an existing directory before writing any entries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum TreeBuildMode {
    /// Create a new root under an existing parent and write files exclusively.
    /// No publication rename is needed for files or copies. Useful on direct NFS.
    /// Readers may see partial output and failures do not roll back the tree.
    Fresh,
    /// Require an absent, named root and publish the entire tree by one atomic
    /// no-replace directory rename. Missing ancestors may be created.
    Atomic,
    /// Replace all contents. Exchange-capable backends stage a sibling and atomically
    /// exchange it with an existing directory, or publish a missing root exclusively.
    /// With [`RENAME_CONDITIONAL`](crate::Capabilities::RENAME_CONDITIONAL), exchange
    /// also requires the destination to still name the directory observed at staging.
    /// Backends without RENAME_EXCHANGE clear the root immediately and write directly.
    /// Those writes are destructive and can leave partial files.
    /// A rejected exchange never falls back to direct writes.
    /// Cleanup after a successful swap is best effort.
    Replace,
    /// Reuse directories and fail if the destination file already exists.
    /// Retry only definitively failed entries with fresh input. A successful
    /// sibling will report AlreadyExists if replayed.
    #[default]
    MergeStrict,
    /// Reuse directories and atomically publish each file by replacing rename.
    /// Hard links and open handles retain the old
    /// file identity. A file created after the destination check can be replaced.
    /// Reject observed symlinks, special files and file/directory conflicts.
    MergeReplace,
    /// Write regular files in place, preserving their identity and hard links.
    /// Explicit attributes still apply. Missing files are created exclusively.
    /// Link entries require absent names. Use only in a stable, trusted namespace
    /// with independent inputs and outputs. Failures can leave partial contents.
    MergeOverwrite,
    /// Reuse directories and skip existing regular files successfully.
    /// Known conflicts do not consume readers or invoke producers.
    /// New files use atomic no-replace publication.
    /// Symlinks, special files and file/directory conflicts remain errors.
    MergeSkip,
}

impl TreeBuildMode {
    fn is_merge(self) -> bool {
        self == Self::MergeOverwrite || self.stages_files()
    }

    fn stages_files(self) -> bool {
        matches!(
            self,
            Self::MergeStrict | Self::MergeReplace | Self::MergeSkip
        )
    }

    fn file_rename(self) -> crate::api::RenameMode<'static> {
        if self == Self::MergeReplace {
            crate::api::RenameMode::Replace
        } else {
            crate::api::RenameMode::NoReplace
        }
    }
}

/// Limits for creating files, directories and links. The destination root and
/// its ancestors must be trusted. Existing directories below it are checked
/// without following the final link. Path checks and opens are separate operations:
/// use a private, stable destination. This is **not** a sandbox for hostile archives
/// or concurrent namespace changes.
///
/// [`TreeBuildMode`] controls when readers see changes. A crash or ambiguous
/// rename may leave a staging name. Publication does not imply durability.
#[derive(Debug, Clone, Copy)]
pub struct TreeOptions {
    mode: TreeBuildMode,
    portable: bool,
    root_attrs: Option<SetAttrs>,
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
            mode: TreeBuildMode::MergeStrict,
            portable: false,
            root_attrs: None,
            entries: 100_000,
            depth: 128,
            bytes: 16 << 30,
            paths: 64 << 20,
            batch: BATCH_SIZE,
        }
    }
    /// Choose the destination policy. Defaults to [TreeBuildMode::MergeStrict].
    pub const fn with_mode(mut self, mode: TreeBuildMode) -> Self {
        self.mode = mode;
        self
    }
    /// Return the destination policy.
    pub const fn mode(self) -> TreeBuildMode {
        self.mode
    }
    /// Bound the number of independent operations per batch. Backends can split
    /// batches further to respect protocol and resource limits.
    pub const fn with_batch_size(mut self, size: std::num::NonZeroUsize) -> Self {
        self.batch = size.get();
        self
    }
    /// Apply Windows-style filename restrictions on Unix too. Native Unix
    /// names may contain colons, backslashes, trailing dots and spaces.
    /// Windows always enforces its component restrictions.
    pub const fn with_portable_names(mut self, portable: bool) -> Self {
        self.portable = portable;
        self
    }

    /// Finalize the root after its descendants. Also updates a reused root.
    /// New roots start with mode 0700. Length changes are invalid.
    pub const fn with_root_attrs(mut self, attrs: SetAttrs) -> Self {
        self.root_attrs = Some(attrs);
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
    /// Limit cumulative file contents, including logical sizes of copies.
    /// A batch reserves known sizes before readers share the remainder.
    /// Immediate streams reserve space for previously queued bytes and copies.
    /// Deferred readers share the remainder at build time.
    pub const fn with_max_bytes(mut self, n: u64) -> Self {
        self.bytes = n;
        self
    }
    /// Limit cumulative encoded bytes of explicit relative names and link targets.
    pub const fn with_max_path_bytes(mut self, n: usize) -> Self {
        self.paths = n;
        self
    }
    fn reserve_entry(&mut self, entry: &TreeEntry<'_>) -> IoResult<()> {
        self.reserve(&entry.path)?;
        if let Kind::Symlink(target) | Kind::HardLink(target) = &entry.kind {
            self.paths = self
                .paths
                .checked_sub(target.as_os_str().len())
                .ok_or_else(limit)?;
        }
        Ok(())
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
fn invalid_attrs(attrs: SetAttrs) -> bool {
    let op = attrs.with_target(());
    op.requested_len().is_some() || crate::internal::validate_setattrs(&op).is_err()
}
fn limit() -> IoError {
    IoError::new(ErrorKind::InvalidInput, "tree creation limit exceeded")
}
fn invalid() -> IoError {
    IoError::new(ErrorKind::InvalidInput, "invalid or duplicate tree entry")
}
impl TreeOptions {
    fn validate(&self, path: &Path, fs: &(impl Vfsi + ?Sized)) -> IoResult<()> {
        let raw = path.as_os_str().as_encoded_bytes();
        // A protocol may treat backslashes as separators even on a Unix host.
        let portable = self.portable
            || cfg!(windows)
            || (raw.split(|&b| b == b'/').any(|s| {
                s.contains(&b':') || s.contains(&b'\\') || s.ends_with(b".") || s.ends_with(b" ")
            }) && !fs
                .capabilities()?
                .contains(crate::Capabilities::UNIX_SEMANTICS));
        if raw.is_empty()
            || raw.contains(&0)
            || (portable && (raw.contains(&b':') || (!cfg!(windows) && raw.contains(&b'\\'))))
            || path
                .components()
                .any(|c| !matches!(c, Component::Normal(_)))
            || raw
                .split(|&b| b == b'/' || (portable && b == b'\\'))
                .any(|s| {
                    s.is_empty()
                        || s == b"."
                        || s == b".."
                        || (portable && (s.ends_with(b".") || s.ends_with(b" ")))
                })
        {
            return Err(invalid());
        }
        Ok(())
    }
}
fn check_dir(fs: &(impl Vfsi + ?Sized), path: &Path) -> IoResult<()> {
    if fs.attrs_nofollow(path)?.is_dir() {
        Ok(())
    } else {
        Err(ErrorKind::NotADirectory.into())
    }
}
fn already_exists(error: &OpError) -> bool {
    error.state() == crate::FailureState::Failed && error.cause().kind() == ErrorKind::AlreadyExists
}

// A failed mkdir only permits reuse after checking the final component
// without following symlinks. Batch sibling checks and retain slot order.
fn check_reused_dirs(
    fs: &(impl Vfsi + ?Sized),
    paths: &[PathBuf],
    outcomes: &mut [crate::OpResult<()>],
) {
    let existing: Vec<_> = paths
        .iter()
        .zip(outcomes.iter())
        .filter_map(|(path, result)| result.as_ref().is_err_and(already_exists).then_some(path))
        .collect();
    if existing.is_empty() {
        return;
    }
    let options = crate::api::AttrsOptions::nofollow(crate::api::Attributes::MODE);
    let checks = ownership_slots(fs.vattrs_each(&existing, options), existing.len());
    let conflicts = outcomes
        .iter_mut()
        .filter(|result| result.as_ref().is_err_and(already_exists));
    for (result, check) in conflicts.zip(checks) {
        // mkdir was attempted and definitively failed. A later lookup cannot
        // turn it into a not-attempted or ambiguous mutation.
        *result = match check {
            Ok(attrs) if attrs.is_dir() => Ok(()),
            Ok(_) => Err(OpError::failed(ErrorKind::NotADirectory.into(), None)),
            Err(e) => Err(OpError::failed(e.into_cause(), None)),
        };
    }
}

fn directory_result(
    fs: &(impl Vfsi + ?Sized),
    path: &Path,
    outcome: crate::OpResult<()>,
) -> crate::OpResult<()> {
    match outcome {
        Err(e) if already_exists(&e) => check_dir(fs, path).map_err(|e| OpError::failed(e, None)),
        other => other,
    }
}
// Only a definitive missing-path reply permits creation. Keep rejected or
// uncertain metadata requests distinct from a missing file.
fn overwrite_checks(
    fs: &(impl Vfsi + ?Sized),
    paths: &[PathBuf],
) -> impl Iterator<Item = IoResult<bool>> {
    let options = crate::api::AttrsOptions::nofollow(crate::api::Attributes::MODE);
    ownership_slots(fs.vattrs_each(paths, options), paths.len())
        .into_iter()
        .map(|reply| match reply {
            Ok(attrs) if attrs.is_file() => Ok(true),
            Ok(_) => Err(IoError::new(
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

fn setup(
    fs: &(impl Vfsi + ?Sized),
    root: &Path,
    mode: TreeBuildMode,
    private: bool,
) -> IoResult<()> {
    if root.as_os_str().is_empty() {
        return Err(invalid());
    }
    if root.file_name().is_none() {
        return match mode {
            TreeBuildMode::Atomic | TreeBuildMode::Fresh => Err(ErrorKind::AlreadyExists.into()),
            TreeBuildMode::Replace => Err(invalid()),
            _ => check_dir(fs, root),
        };
    }
    // Strip trailing separators and dot components before checking a final link.
    let root = root.components().as_path();
    let create_root = || {
        crate::internal::vec_result_slots(
            fs.vmkdir_ops_each(&[crate::api::CreateDirOp::new(
                root,
                if private { 0o700 } else { 0o777 },
            )]),
            1,
        )
        .pop()
        .unwrap()
    };
    if mode == TreeBuildMode::Fresh {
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
    if mode == TreeBuildMode::Atomic || outcome.is_ok() {
        return outcome.map_err(OpError::into_cause);
    }
    directory_result(fs, root, outcome).map_err(OpError::into_cause)?;
    if mode == TreeBuildMode::Replace {
        fs.empty_tree(root)?;
    }
    Ok(())
}

const BATCH_SIZE: usize = 128;

pub(super) fn create<'a>(
    fs: &(impl Vfsi + ?Sized),
    root: &Path,
    manifest: impl IntoIterator<Item = TreeEntry<'a>>,
    budget: TreeOptions,
    report_cancelled: bool,
) -> EachResult<()> {
    execute(fs, root, manifest, budget, report_cancelled, None)
}

fn execute<'a, F: Vfsi + ?Sized>(
    fs: &F,
    root: &Path,
    manifest: impl IntoIterator<Item = TreeEntry<'a>>,
    mut budget: TreeOptions,
    report_cancelled: bool,
    started: Option<&Stage<'_, F>>,
) -> EachResult<()> {
    let mut entries = Vec::new();
    for entry in manifest {
        budget.reserve_entry(&entry)?;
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
    let mut names = HashMap::with_capacity(entries.len());
    let mut results = Vec::with_capacity(entries.len());
    for (i, e) in entries.iter().enumerate() {
        let result = e.validate(&budget, fs).and_then(|()| {
            let Entry::Vacant(slot) = names.entry(key(i)) else {
                return Err(invalid());
            };
            slot.insert(i);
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
    let mut primary = HashMap::new();
    for (i, entry) in entries.iter().enumerate() {
        if results[i].is_ok()
            && let Kind::HardLink(path) = &entry.kind
        {
            let target = sources::key(path);
            match names.get(target.as_path()) {
                Some(&j)
                    if matches!(
                        entries[j].kind,
                        Kind::Bytes(_) | Kind::Copy(_) | Kind::Reader(_) | Kind::Streamed
                    ) =>
                {
                    primary.insert(i, j);
                }
                _ => results[i] = Err(OpError::not_attempted(invalid())),
            }
        }
    }
    // Per-entry merge can still apply independent siblings. Whole-tree
    // policies and single-result builds reject manifest conflicts up front.
    let strict = !report_cancelled
        || matches!(
            budget.mode,
            TreeBuildMode::Replace | TreeBuildMode::Atomic | TreeBuildMode::Fresh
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
    let skipped = if !strict || results.iter().all(Result::is_ok) {
        sources::preflight(fs, root, &entries, &mut results, &mut budget)
            .map_err(|(_, error)| error)?
    } else {
        HashSet::new()
    };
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
    if !strict && !results.is_empty() && results.iter().all(Result::is_err) {
        return Ok(results);
    }
    if budget.mode.is_merge() && entries.is_empty() && budget.root_attrs.is_none() {
        return Ok(results);
    }
    let new_stage = if started.is_none() {
        Some(Stage::root(builder::Client::Borrowed(fs), root, &budget)?)
    } else {
        None
    };
    let stage = started.or(new_stage.as_ref()).unwrap();
    let root = stage.path.as_path();
    // Borrow prefixes from the manifest. At each level only independent names are submitted.
    let mut levels = Vec::<Vec<(&Path, &Path)>>::new();
    let mut scheduled = HashSet::new();
    for (i, entry) in entries.iter().enumerate() {
        if results[i].is_err() || matches!(entry.kind, Kind::Streamed) {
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
            let ops = paths
                .iter()
                .zip(batch)
                .map(|(path, (key, _))| {
                    let private = names.get(key).is_some_and(|&i| entries[i].attrs.is_some());
                    crate::api::CreateDirOp::new(path, if private { 0o700 } else { 0o777 })
                })
                .collect::<Vec<_>>();
            let mut outcomes = ownership_slots(fs.vmkdir_ops_each(&ops), paths.len());
            if budget.mode != TreeBuildMode::Fresh || started.is_some() {
                check_reused_dirs(fs, &paths, &mut outcomes);
            }
            for (&(path, _), result) in batch.iter().zip(outcomes) {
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
                files.push((i, &e.path, data.as_ref(), e.attrs.as_deref().copied()));
            }
        }
    }
    for batch in files.chunks(budget.batch) {
        publication::write_batch(fs, root, budget.mode, batch, &mut results);
    }
    let mut buffer = Vec::new();
    let mut copies = Vec::new();
    let mut directories = Vec::new();
    let mut links = Vec::new();
    for (i, entry) in entries.into_iter().enumerate() {
        if results[i].is_err() || skipped.contains(&i) {
            continue;
        }
        match entry.kind {
            Kind::Directory => {
                if let Some(attrs) = entry.attrs {
                    directories.push((entry.path.components().count(), i, entry.path, *attrs));
                }
            }
            Kind::Symlink(target) => links.push((i, entry.path, target, None)),
            Kind::HardLink(target) => {
                links.push((i, entry.path, root.join(target), Some(primary[&i])))
            }
            Kind::Reader(mut reader) => {
                results[i] = stream(
                    fs,
                    &root.join(entry.path),
                    reader.as_mut(),
                    entry.attrs.as_deref().copied(),
                    &mut budget,
                    &mut buffer,
                )
            }
            Kind::Copy(source) => copies.push(CopyEntry {
                attrs: entry.attrs,
                i,
                source,
                path: entry.path,
            }),
            _ => {}
        }
    }
    for batch in copies.chunks(budget.batch) {
        copy_batch(fs, root, batch, budget.mode, &mut results);
    }
    finish::links(fs, root, links, &budget, &mut results);
    // Directory entries often precede their children in the manifest. A
    // failed final chmod must not become the single-result build's primary
    // error just because the directory has a lower index than a failed copy.
    let primary = if report_cancelled || directories.is_empty() {
        None
    } else {
        results.iter().position(Result::is_err)
    };
    finish::directories(fs, root, directories, budget.batch, &mut results, primary);
    if let Some(stage) = new_stage {
        if !stage.staged() || results.iter().all(Result::is_ok) {
            if let Err(finalization) = stage.publish() {
                // Unstaged roots still need their final permissions on partial
                // success. Preserve the entry index, state and original cause.
                match results.iter_mut().find_map(|r| r.as_mut().err()) {
                    Some(primary) => primary.append_diagnostic(format!(
                        "root finalization also failed: {}",
                        finalization.cause()
                    )),
                    None => return Err(finalization.into_cause()),
                }
            }
        } else if report_cancelled {
            report_atomic_cancellation(&mut results);
        }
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
                    IoError::other("atomic tree publication cancelled by another entry"),
                    None,
                ));
            }
        }
    }
}

// Keep the handle private to the producer. Closing during unwind must
// never publish the temporary file.
struct Sink<'a, F: Vfsi + ?Sized> {
    fs: &'a F,
    file: Option<F::File>,
    available: TreeOptions,
    offset: u64,
    failed: bool,
}
fn unfinished() -> IoError {
    IoError::other("tree file write failed")
}
impl<F: Vfsi + ?Sized> Drop for Sink<'_, F> {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = self.fs.vclose([file]);
        }
    }
}
impl<F: Vfsi + ?Sized> Write for Sink<'_, F> {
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
