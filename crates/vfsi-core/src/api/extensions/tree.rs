use crate::api::{
    EachResult, Error, ErrorKind, IoResult, OpError, OpenOptions, ScalarExt, Vfsi, VfsiExt,
    WriteOp, WriteOptions,
};
use crate::internal::errors::{from_shared, share_op_cause, shared_source, suppress_interrupted};
use std::{
    collections::{HashMap, HashSet},
    io::Write,
    path::{Component, Path, PathBuf},
};

/// One relative destination with borrowed file data. Directory entries may follow their children.
#[derive(Debug, Clone)]
pub struct TreeEntry<'a> {
    path: PathBuf,
    data: Option<&'a [u8]>,
}

impl<'a> TreeEntry<'a> {
    /// Include a directory even when it has no children.
    pub fn dir(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            data: None,
        }
    }
    /// Create a new regular file, including zero-length files.
    pub fn file(path: impl Into<PathBuf>, data: &'a [u8]) -> Self {
        Self {
            path: path.into(),
            data: Some(data),
        }
    }
}

/// Destination policy for batch and streaming tree creation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum TreeCreateMode {
    /// Require an exclusive mkdir of the root. Missing ancestors may be created.
    CreateNew,
    /// Empty the existing directory before writing. This is destructive and non-atomic.
    Replace,
    /// Reuse directories and create files exclusively.
    #[default]
    Merge,
    /// Truncate existing regular files in place. Hard links observe the changes.
    /// Reject symlinks, special files and file/directory conflicts.
    MergeOverwrite,
}

/// Limits for creating regular files and directories. The destination root and
/// its ancestors must be trusted. Existing directories below it are checked
/// without following the final link. Path checks and opens are separate operations:
/// use a private, stable destination. This is **not** a sandbox for hostile archives
/// or concurrent namespace changes. There is no rollback on failure.
#[derive(Debug, Clone, Copy)]
pub struct TreeOptions {
    mode: TreeCreateMode,
    entries: usize,
    depth: usize,
    bytes: u64,
    paths: usize,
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
    /// Limit cumulative file contents.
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
            TreeCreateMode::CreateNew => Err(ErrorKind::AlreadyExists.into()),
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
    if mode == TreeCreateMode::CreateNew || outcome.is_ok() {
        return outcome.map_err(OpError::into_cause);
    }
    directory_result(fs, root, outcome).map_err(OpError::into_cause)?;
    if mode == TreeCreateMode::Replace {
        fs.empty_tree(root)?;
    }
    Ok(())
}

const BATCH_SIZE: usize = 128;

pub(super) fn create(
    fs: &(impl Vfsi + ?Sized),
    root: &Path,
    entries: &[TreeEntry<'_>],
    mut budget: TreeOptions,
) -> EachResult<()> {
    if entries.len() > budget.entries {
        return Err(limit());
    }
    let mut names = HashMap::new();
    let mut results = Vec::with_capacity(entries.len());
    for (i, e) in entries.iter().enumerate() {
        budget.reserve(&e.path)?;
        let result = validate(&e.path).and_then(|()| {
            if names.contains_key(e.path.as_path()) {
                return Err(invalid());
            }
            names.insert(e.path.as_path(), i);
            Ok(())
        });
        if result.is_ok() {
            budget.bytes = budget
                .bytes
                .checked_sub(e.data.map_or(0, |b| b.len() as u64))
                .ok_or_else(limit)?;
        }
        results.push(result.map_err(OpError::not_attempted));
    }
    if budget.mode == TreeCreateMode::Replace {
        // A malformed manifest must never erase a previously valid tree.
        if results.iter().any(Result::is_err)
            || names.keys().any(|path| {
                path.ancestors()
                    .skip(1)
                    .any(|p| names.get(p).is_some_and(|&i| entries[i].data.is_some()))
            })
        {
            return Err(invalid());
        }
    } else if names.is_empty() && !(entries.is_empty() && budget.mode == TreeCreateMode::CreateNew)
    {
        return Ok(results);
    }
    setup(fs, root, budget.mode)?;
    // Borrow prefixes from the manifest. At each level only independent names are submitted.
    let mut levels = Vec::<Vec<&Path>>::new();
    let mut scheduled = HashSet::new();
    for (i, entry) in entries.iter().enumerate() {
        if results[i].is_err() {
            continue;
        }
        let path = &entry.path;
        let mut parts = path
            .ancestors()
            .skip(usize::from(entries[i].data.is_some()))
            .take_while(|p| !p.as_os_str().is_empty())
            .collect::<Vec<_>>();
        levels.resize_with(levels.len().max(parts.len()), Vec::new);
        for (level, p) in levels.iter_mut().zip(parts.drain(..).rev()) {
            if scheduled.insert(p) {
                level.push(p);
            }
        }
    }
    drop(scheduled);
    let mut blocked = HashMap::new();
    for level in levels {
        let mut dirs = Vec::new();
        for path in level {
            if names.get(path).is_some_and(|&i| entries[i].data.is_some()) {
                blocked.insert(path, shared_source(ErrorKind::NotADirectory.into()));
            } else if let Some(cause) = blocked.get(path.parent().unwrap()) {
                let cause = cause.clone();
                if let Some(&i) = names.get(path) {
                    results[i] = Err(OpError::not_attempted(from_shared(&cause)));
                }
                blocked.insert(path, cause);
            } else {
                dirs.push(path);
            }
        }
        for batch in dirs.chunks(BATCH_SIZE) {
            let paths = batch.iter().map(|p| root.join(p)).collect::<Vec<_>>();
            let outcomes = crate::internal::vec_result_slots(fs.vmkdir_each(&paths), paths.len());
            for ((&path, full), outcome) in batch.iter().zip(&paths).zip(outcomes) {
                let result = directory_result(fs, full, outcome);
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
        if let Some(data) = e.data
            && results[i].is_ok()
        {
            if let Some(cause) = blocked.get(e.path.parent().unwrap()) {
                results[i] = Err(OpError::not_attempted(from_shared(cause)));
            } else {
                files.push((i, &e.path, data));
            }
        }
    }
    for batch in files.chunks(BATCH_SIZE) {
        let paths = batch
            .iter()
            .map(|(_, p, _)| root.join(p))
            .collect::<Vec<_>>();
        let mut existing = Vec::new();
        let mut missing = Vec::new();
        if budget.mode == TreeCreateMode::MergeOverwrite {
            for (slot, check) in overwrite_checks(fs, &paths).enumerate() {
                match check {
                    Ok(true) => existing.push(slot),
                    Ok(false) => missing.push(slot),
                    Err(e) => results[batch[slot].0] = Err(OpError::not_attempted(e)),
                }
            }
        } else {
            missing.extend(0..batch.len());
        }
        for (slots, flags) in [
            (existing, crate::OpenFlags::TRUNCATE),
            (missing, crate::OpenFlags::CREATE_NEW),
        ] {
            if slots.is_empty() {
                continue;
            }
            let requests = slots
                .iter()
                .map(|&i| (&paths[i], batch[i].2))
                .collect::<Vec<_>>();
            let outcomes = crate::internal::vec_result_slots(
                super::writes::write_each(fs, &requests, flags),
                requests.len(),
            );
            for (slot, outcome) in slots.into_iter().zip(outcomes) {
                results[batch[slot].0] = outcome;
            }
        }
    }
    Ok(results)
}

/// Incremental tree creation. Only names are retained between files.
#[must_use = "finish the tree to check for unfinished files"]
pub struct TreeWriter<'a, F: Vfsi + ?Sized> {
    fs: &'a F,
    root: PathBuf,
    budget: TreeOptions,
    names: HashSet<PathBuf>,
    pending: bool,
}
impl<'a, F: Vfsi + ?Sized> TreeWriter<'a, F> {
    pub(super) fn new(fs: &'a F, root: &Path, budget: TreeOptions) -> IoResult<Self> {
        setup(fs, root, budget.mode)?;
        Ok(Self {
            fs,
            root: root.into(),
            budget,
            names: HashSet::new(),
            pending: false,
        })
    }
    fn prepare(&self, path: &Path) -> IoResult<(PathBuf, TreeOptions)> {
        if self.pending {
            return Err(unfinished());
        }
        validate(path)?;
        let mut available = self.budget;
        available.reserve(path)?;
        if self.names.contains(path) {
            return Err(invalid());
        }
        let mut target = self.root.clone();
        for part in path.parent().unwrap().components() {
            target.push(part);
            ensure_dir(self.fs, &target).map_err(OpError::into_cause)?;
        }
        target.push(path.file_name().unwrap());
        Ok((target, available))
    }
    fn record(&mut self, path: &Path, available: TreeOptions) {
        self.budget = available;
        self.names.insert(path.to_owned());
    }
    /// Create a directory and any missing parents.
    pub fn mkdir(&mut self, path: impl AsRef<Path>) -> IoResult<()> {
        let path = path.as_ref();
        let (target, available) = self.prepare(path)?;
        ensure_dir(self.fs, &target).map_err(OpError::into_cause)?;
        self.record(path, available);
        Ok(())
    }
    /// Create, write and close one file.
    pub fn write(&mut self, path: impl AsRef<Path>, data: &[u8]) -> IoResult<()> {
        if data.len() as u64 > self.budget.bytes {
            return Err(limit());
        }
        let mut file = self.create_file(path)?;
        file.write_all(data)?;
        file.finish()
    }
    /// Open a file under the configured destination policy. Call [TreeFile::finish] before the next entry.
    pub fn create_file(&mut self, path: impl AsRef<Path>) -> IoResult<TreeFile<'_, F>> {
        let path = path.as_ref();
        let (target, available) = self.prepare(path)?;
        let options = OpenOptions::new().with_write(true);
        let options = if available.mode == TreeCreateMode::MergeOverwrite
            && overwrite_checks(self.fs, std::slice::from_ref(&target))
                .next()
                .unwrap()?
        {
            options.with_truncate(true)
        } else {
            options.with_create_new(true)
        };
        let file = self.fs.open_with(target, options)?;
        self.record(path, available);
        self.pending = true;
        Ok(TreeFile {
            fs: self.fs,
            file: Some(file),
            pending: &mut self.pending,
            remaining: &mut self.budget.bytes,
            offset: 0,
            failed: false,
        })
    }
    /// Check that every opened file was successfully finished. This does not fsync.
    pub fn finish(self) -> IoResult<()> {
        if self.pending {
            Err(unfinished())
        } else {
            Ok(())
        }
    }
}
fn unfinished() -> Error {
    Error::other("tree file failed or was not finished")
}

/// An unbuffered, sequential file. Writes borrow the supplied chunk directly.
/// A rejected interruption can be retried. Other failures leave the file
/// unfinished, since partial progress is possible.
#[must_use = "call finish to check the close result"]
pub struct TreeFile<'a, F: Vfsi + ?Sized> {
    fs: &'a F,
    file: Option<F::File>,
    pending: &'a mut bool,
    remaining: &'a mut u64,
    offset: u64,
    failed: bool,
}
impl<F: Vfsi + ?Sized> TreeFile<'_, F> {
    /// Close the handle and report any failure. Dropping alone leaves the tree unfinished.
    pub fn finish(mut self) -> IoResult<()> {
        self.fs
            .vclose([self.file.take().unwrap()])
            .map_err(crate::IndexedError::into_cause)?;
        if self.failed {
            return Err(unfinished());
        }
        *self.pending = false;
        Ok(())
    }
}
impl<F: Vfsi + ?Sized> Drop for TreeFile<'_, F> {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = self.fs.vclose([file]);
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
        if n > *self.remaining {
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
        *self.remaining -= written as u64;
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
