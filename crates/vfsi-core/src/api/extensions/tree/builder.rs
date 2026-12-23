use super::*;
use crate::{IndexedError, VResult};
use std::borrow::Cow;

enum Client<'a, F: ?Sized> {
    Borrowed(&'a F),
    Owned(Box<F>),
}

/// A deferred tree plan. Start with [VfsiExt::tree_builder].
///
/// Configure limits before adding entries. Missing parents are inferred.
/// All destination names are relative to the root. Copy and rename sources
/// use the client's namespace and must remain stable through [Self::build].
/// Owned data and readers stay in the plan until execution. For short-lived
/// archive entries or a producer requiring [Write], use [TreeWriter].
///
/// Dropping a plan does no destination I/O. A failed build can leave partial
/// output unless publication is staged. See [TreeCreateMode] and [TreeOptions].
#[must_use = "call build to execute the plan"]
pub struct TreeBuilder<'a, F: Vfsi + ?Sized> {
    client: Client<'a, F>,
    root: PathBuf,
    entries: Vec<TreeEntry<'a>>,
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
            client,
            root: root.to_owned(),
            entries: Vec::new(),
            options: TreeOptions::new(),
            remaining: TreeOptions::new(),
            error: None,
        }
    }

    /// Set limits and publication mode before adding any entries.
    pub fn with_options(mut self, options: TreeOptions) -> Self {
        if !self.entries.is_empty() {
            self.error.get_or_insert_with(|| {
                IndexedError::unattributed(Error::new(
                    ErrorKind::InvalidInput,
                    "configure tree options before adding entries",
                ))
            });
        }
        self.options = options;
        self.remaining = options;
        self
    }

    /// Select a destination policy. Defaults to [TreeCreateMode::Merge].
    pub fn with_mode(mut self, mode: TreeCreateMode) -> Self {
        self.options.mode = mode;
        self
    }

    /// Append an entry in a loop. The first planning failure is returned by [Self::build].
    pub fn push(&mut self, entry: TreeEntry<'a>) {
        if self.error.is_some() {
            return;
        }
        let check = self
            .remaining
            .reserve(&entry.path)
            .and_then(|()| validate(&entry.path))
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

    /// Borrow a byte slice or take ownership of a byte vector without copying.
    pub fn add_file(self, path: impl Into<PathBuf>, bytes: impl Into<Cow<'a, [u8]>>) -> Self {
        self.add_entry(TreeEntry {
            path: path.into(),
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

    /// Copy a regular file to a new relative destination, retaining the source.
    pub fn add_copy(self, destination: impl Into<PathBuf>, source: impl Into<PathBuf>) -> Self {
        self.add_entry(TreeEntry::copy(destination, source))
    }

    /// Move a regular file after dependent copies succeed. Requires no-replace
    /// rename and rejects whole-tree staging. Never falls back to copy and delete.
    pub fn add_rename(self, destination: impl Into<PathBuf>, source: impl Into<PathBuf>) -> Self {
        self.add_entry(TreeEntry::rename(destination, source))
    }

    /// Consume this plan and return one result, including close and publication errors.
    /// Entry indices follow declaration order. Use [VfsiExt::build_tree_each_with]
    /// for independent outcomes. Success does not guarantee crash durability.
    pub fn build(self) -> VResult<()> {
        if let Some(e) = self.error {
            return Err(e);
        }
        let fs = match &self.client {
            Client::Borrowed(fs) => *fs,
            Client::Owned(fs) => fs.as_ref(),
        };
        fs.build_tree_with(self.root, self.entries, self.options)
    }
}
