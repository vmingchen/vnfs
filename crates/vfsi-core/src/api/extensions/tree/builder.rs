mod import;
use super::*;
use crate::{IndexedError, VResult};
pub use import::{TreeImport, TreeImportOptions};
use std::{borrow::Cow, collections::BTreeMap};

pub(super) enum Client<'a, F: ?Sized> {
    Borrowed(&'a F),
    Owned(Box<F>),
}

impl<F: ?Sized> Client<'_, F> {
    pub(super) fn get(&self) -> &F {
        match self {
            Self::Borrowed(fs) => fs,
            Self::Owned(fs) => fs,
        }
    }
}

// Only streamed plans need an index before batch execution. File names
// cannot be parents, even when their children are declared first.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Planned {
    File,
    Directory,
    PrivateDirectory,
}

impl Planned {
    fn entry(entry: &TreeEntry<'_>) -> Self {
        if entry.kind.is_file() {
            Self::File
        } else if entry.attrs.is_some() {
            Self::PrivateDirectory
        } else {
            Self::Directory
        }
    }
}

fn register(names: &mut BTreeMap<PathBuf, Planned>, path: &Path, kind: Planned) -> IoResult<()> {
    let key = sources::key(path);
    if key
        .ancestors()
        .skip(1)
        .any(|p| names.get(p) == Some(&Planned::File))
        || (kind == Planned::File
            && names
                .range(key.clone()..)
                .next()
                .is_some_and(|(next, _)| next.starts_with(&key)))
        || names.insert(key, kind).is_some()
    {
        return Err(invalid());
    }
    Ok(())
}

/// A tree plan. Start with [VfsiExt::tree_builder].
///
/// Configure limits before adding entries. Missing parents are inferred.
/// All destination names are relative to the root. Copy sources
/// use the client's namespace and must remain stable through [Self::build].
/// Owned data and readers stay in the plan until execution. For short-lived
/// archive entries use [Self::add_stream]. For generated output use [Self::add_writer].
///
/// Immediate streams start destination I/O before [Self::build]. Queued
/// entries execute later, regardless of declaration order. A failed or
/// abandoned plan attempts to discard staged output. Direct changes remain.
/// See [TreeBuildMode] and [TreeOptions].
#[must_use = "call build to execute the plan"]
pub struct TreeBuilder<'a, F: Vfsi + ?Sized> {
    client: Option<Client<'a, F>>,
    stage: Option<Stage<'a, F>>,
    buffer: Vec<u8>,
    names: BTreeMap<PathBuf, Planned>,
    sources: HashSet<PathBuf>,
    root: PathBuf,
    entries: Vec<TreeEntry<'a>>,
    imported: bool,
    options: TreeOptions,
    remaining: TreeOptions,
    error: Option<IndexedError>,
}

impl<'a, F: Vfsi> TreeBuilder<'a, F> {
    /// Bind an owned client, for example in a standalone backend function.
    pub fn from_client(client: F, root: impl AsRef<Path>) -> Self {
        Self::new(Client::Owned(Box::new(client)), root.as_ref())
    }
}

impl<'a, F: Vfsi + ?Sized> TreeBuilder<'a, F> {
    pub(in crate::api::extensions) fn borrowed(client: &'a F, root: &Path) -> Self {
        Self::new(Client::Borrowed(client), root)
    }

    fn new(client: Client<'a, F>, root: &Path) -> Self {
        Self {
            client: Some(client),
            stage: None,
            buffer: Vec::new(),
            names: BTreeMap::new(),
            sources: HashSet::new(),
            root: root.to_owned(),
            entries: Vec::new(),
            imported: false,
            options: TreeOptions::new(),
            remaining: TreeOptions::new(),
            error: None,
        }
    }

    fn fs(&self) -> &F {
        self.stage
            .as_ref()
            .map(|s| &s.client)
            .or(self.client.as_ref())
            .unwrap()
            .get()
    }

    /// Set limits and build mode before adding any entries.
    pub fn with_options(mut self, options: TreeOptions) -> Self {
        if self.imported || !self.entries.is_empty() {
            self.error.get_or_insert_with(|| {
                IndexedError::unattributed(IoError::new(
                    ErrorKind::InvalidInput,
                    "configure tree options before adding entries",
                ))
            });
        }
        self.options = options;
        self.remaining = options;
        self
    }

    /// Select a destination policy before importing trees or streaming. Defaults to [TreeBuildMode::MergeStrict].
    pub fn with_mode(mut self, mode: TreeBuildMode) -> Self {
        if self.imported || self.stage.is_some() {
            self.error
                .get_or_insert_with(|| IndexedError::unattributed(invalid()));
        }
        self.options.mode = mode;
        self.remaining.mode = mode;
        self
    }

    /// Append an entry in a loop. The first planning failure is returned by [Self::build].
    pub fn push(&mut self, entry: TreeEntry<'a>) {
        if self.error.is_some() {
            return;
        }
        let check = self
            .remaining
            .reserve_entry(&entry)
            .and_then(|()| entry.validate(&self.remaining, self.fs()))
            .and_then(|()| {
                if let Kind::Bytes(data) = &entry.kind {
                    self.remaining.bytes = self
                        .remaining
                        .bytes
                        .checked_sub(data.len() as u64)
                        .ok_or_else(limit)?;
                }
                Ok(())
            });
        if let Err(e) = check {
            self.error = Some(
                IndexedError::at(self.entries.len(), e)
                    .with_context("build_tree", self.root.join(entry.path)),
            );
            self.entries.clear();
        } else {
            if self.stage.is_some()
                && register(&mut self.names, &entry.path, Planned::entry(&entry)).is_err()
            {
                self.error = Some(IndexedError::at(self.entries.len(), invalid()));
                return;
            }
            self.entries.push(entry);
        }
    }

    /// Chain an arbitrary [TreeEntry].
    pub fn add_entry(mut self, entry: TreeEntry<'a>) -> Self {
        self.push(entry);
        self
    }

    /// Include a directory, even if empty.
    pub fn add_directory(self, path: impl Into<PathBuf>) -> Self {
        self.add_entry(TreeEntry::dir(path))
    }

    /// Create a symbolic link, retaining the target text verbatim.
    pub fn add_symlink(self, path: impl Into<PathBuf>, target: impl Into<PathBuf>) -> Self {
        self.add_entry(TreeEntry::symlink(path, target))
    }

    /// Share the contents and identity of a file declared in this tree.
    /// See [TreeEntry::hard_link] for restrictions.
    pub fn add_hard_link(self, path: impl Into<PathBuf>, primary: impl Into<PathBuf>) -> Self {
        self.add_entry(TreeEntry::hard_link(path, primary))
    }

    /// Borrow a byte slice or take ownership of a byte vector without copying.
    pub fn add_file(self, path: impl Into<PathBuf>, bytes: impl Into<Cow<'a, [u8]>>) -> Self {
        self.add_entry(TreeEntry {
            path: path.into(),
            attrs: None,
            kind: Kind::Bytes(bytes.into()),
        })
    }

    /// Create a zero-length file.
    pub fn add_empty_file(self, path: impl Into<PathBuf>) -> Self {
        self.add_file(path, b"")
    }

    /// Read from the current position through EOF during [Self::build].
    pub fn add_reader(self, path: impl Into<PathBuf>, reader: impl Read + 'a) -> Self {
        self.add_entry(TreeEntry::reader(path, reader))
    }

    /// Copy a regular file to a relative destination, retaining the source.
    pub fn add_copy(self, destination: impl Into<PathBuf>, source: impl Into<PathBuf>) -> Self {
        self.add_entry(TreeEntry::copy(destination, source))
    }

    /// Check for a latched error without submitting deferred entries.
    pub fn status(&self) -> Result<(), &IndexedError> {
        self.error.as_ref().map_or(Ok(()), Err)
    }

    /// Consume a short-lived reader now, reusing a bounded buffer.
    /// The first stream sets up the root. In direct Replace mode this can
    /// clear an existing tree. Queued entries still run at build time.
    pub fn add_stream(self, path: impl Into<PathBuf>, mut reader: impl Read) -> Self {
        self.immediate(path.into(), |fs, target, budget, buffer| {
            stream(fs, target, &mut reader, None, budget, buffer).map_err(OpError::into_cause)
        })
    }

    /// Generate a file now. The builder closes it and records any error.
    /// Returning an error prevents publication of staged output. Use
    /// [Self::status] to stop a loop early and [Self::build] for the final result.
    pub fn add_writer(
        self,
        path: impl Into<PathBuf>,
        produce: impl FnOnce(&mut dyn Write) -> IoResult<()>,
    ) -> Self {
        self.immediate(path.into(), |fs, target, budget, _| {
            let Some((stage, file)) =
                Stage::open(fs, target.clone(), budget.mode, false).map_err(OpError::into_cause)?
            else {
                return Ok(());
            };
            let mut sink = Sink {
                fs,
                file: Some(file),
                available: *budget,
                offset: 0,
                failed: false,
            };
            produce(&mut sink)?;
            sink.flush()?;
            fs.vclose([sink.file.take().unwrap()])
                .map_err(IndexedError::into_cause)?;
            stage.publish().map_err(OpError::into_cause)?;
            *budget = sink.available;
            Ok(())
        })
    }

    fn immediate(
        mut self,
        path: PathBuf,
        write: impl FnOnce(&F, &PathBuf, &mut TreeOptions, &mut Vec<u8>) -> IoResult<()>,
    ) -> Self {
        if self.error.is_some() {
            return self;
        }
        let mut index = self.entries.len();
        let result = (|| {
            self.remaining.validate(&path, self.fs())?;
            self.remaining.reserve(&path)?;
            if self.stage.is_none() {
                for (i, entry) in self.entries.iter().enumerate() {
                    index = i;
                    register(&mut self.names, &entry.path, Planned::entry(entry))?;
                }
                index = self.entries.len();
            }
            register(&mut self.names, &path, Planned::File)?;
            // Reserve known sizes before an immediate write can publish. Only
            // check declarations since the previous stream. The batch planner
            // rechecks all sources at build time against the final manifest.
            let pending = self
                .entries
                .rsplit(|e| matches!(e.kind, Kind::Streamed))
                .next()
                .unwrap();
            if pending.iter().any(|e| matches!(e.kind, Kind::Copy(_))) {
                let first = self.entries.len() - pending.len();
                let client = match &self.stage {
                    Some(stage) => &stage.client,
                    None => self.client.as_ref().unwrap(),
                };
                let mut results = (0..pending.len()).map(|_| Ok(())).collect::<Vec<_>>();
                if let Err((i, cause)) = sources::preflight(
                    client.get(),
                    &self.root,
                    pending,
                    &mut results,
                    &mut self.remaining,
                ) {
                    index = first + i;
                    return Err(cause);
                }
                for (i, outcome) in results.into_iter().enumerate() {
                    if let Err(error) = outcome {
                        index = first + i;
                        return Err(error.into_cause());
                    }
                }
                self.sources
                    .extend(pending.iter().filter_map(|entry| match &entry.kind {
                        Kind::Copy(path) => Some(sources::key(path)),
                        _ => None,
                    }));
            }
            if let Some(client) = self.client.take() {
                self.stage = Some(Stage::root(client, &self.root, &self.options)?);
            }
            if !self.sources.is_empty()
                && self.sources.contains(&sources::key(&self.root.join(&path)))
            {
                return Err(invalid());
            }
            let root = self.stage.as_ref().unwrap();
            let fs = root.client.get();
            let mut target = root.path.clone();
            for part in path.parent().unwrap().components() {
                target.push(part);
                let relative = target.strip_prefix(&root.path).unwrap();
                #[cfg(windows)]
                let relative = &*sources::key(relative);
                let mode = if self.names.get(relative) == Some(&Planned::PrivateDirectory) {
                    0o700
                } else {
                    0o777
                };
                let op = crate::api::CreateDirOp::new(&target, mode);
                let result = crate::internal::vec_result_slots(fs.vmkdir_ops_each(&[op]), 1)
                    .pop()
                    .unwrap();
                directory_result(fs, &target, result).map_err(OpError::into_cause)?;
            }
            target.push(path.file_name().unwrap());
            let before = self.remaining.bytes;
            write(fs, &target, &mut self.remaining, &mut self.buffer)?;
            self.options.bytes -= before - self.remaining.bytes;
            Ok(())
        })();
        match result {
            Ok(()) => self.entries.push(TreeEntry {
                path,
                attrs: None,
                kind: Kind::Streamed,
            }),
            Err(e) => {
                let target = self.entries.get(index).map_or(&path, |entry| &entry.path);
                self.error = Some(
                    IndexedError::at(index, e).with_context("build_tree", self.root.join(target)),
                );
            }
        }
        self
    }

    /// Execute deferred entries and publish staged output. Returns the first
    /// immediate failure or one batch error. Success does not imply durability.
    pub fn build(self) -> VResult<()> {
        if let Some(e) = self.error {
            return Err(e);
        }
        if let Some(stage) = self.stage {
            // The batch planner builds its own index over the full manifest.
            drop(self.names);
            drop(self.sources);
            if self
                .entries
                .iter()
                .any(|e| !matches!(e.kind, Kind::Streamed))
            {
                let count = self.entries.len();
                crate::internal::collect_unit(
                    execute(
                        stage.client.get(),
                        &self.root,
                        self.entries,
                        self.options,
                        false,
                        Some(&stage),
                    ),
                    count,
                )?;
            }
            stage
                .publish()
                .map_err(|e| IndexedError::unattributed(e.into_cause()))
        } else {
            self.client
                .unwrap()
                .get()
                .build_tree_with(self.root, self.entries, self.options)
        }
    }
}
