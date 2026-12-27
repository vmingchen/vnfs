//! Discover independent source trees before any writes, preserving application policy.
use super::*;
use crate::api::{Attributes, DirEntry, TraversalCompletion, WalkControl, WalkOptions};

/// Source fields and link handling for [TreeBuilder::add_trees_with].
#[derive(Clone, Copy, Debug, Default)]
#[must_use]
pub struct TreeImportOptions {
    fields: Attributes,
    hard_links: bool,
}

impl TreeImportOptions {
    /// Request only types and copy each regular file independently.
    pub fn new() -> Self {
        Self::default()
    }

    /// Additional source attributes supplied to the selection callback.
    pub fn with_fields(mut self, fields: Attributes) -> Self {
        self.fields = fields;
        self
    }

    /// Copy each selected regular-file identity once across all roots in
    /// this call. Other names link to its first copy and share its metadata.
    /// Requires reliable filesystem and object identities and hard-link support.
    pub fn with_hard_links(mut self, preserve: bool) -> Self {
        self.hard_links = preserve;
        self
    }
}

/// How to include a visited entry in a tree plan.
#[derive(Clone, Copy, Debug)]
pub enum TreeImport {
    /// Copy the contents, directory or symbolic link without source attributes.
    Copy,
    /// Apply selected attributes to the file or directory, including the root.
    /// Link metadata is unsupported. A hard-linked group uses its primary's attributes.
    WithAttrs(SetAttrs),
    /// Omit this entry. Descendants are still visited and can imply a parent.
    Skip,
}

impl<'a, F: Vfsi + ?Sized> TreeBuilder<'a, F> {
    /// Import a directory under a relative prefix, or use `""` for the build root.
    /// Discover files, empty directories and symlinks now, copy file data at
    /// [Self::build]. Symlinks are copied verbatim. Metadata and hard-link
    /// relationships are not preserved by default. See [Self::add_trees_with].
    pub fn add_tree(self, destination: impl AsRef<Path>, source: impl AsRef<Path>) -> Self {
        self.add_trees_with(
            &[(destination, source)],
            TreeImportOptions::new(),
            |_, _| Ok(TreeImport::Copy),
        )
    }

    /// Import independent `(destination prefix, source directory)` pairs.
    /// The callback receives the root-relative output name and source entry,
    /// including each source root. Return an error to reject the entire plan.
    /// Use [Self::status] to choose a fallback before submitting [Self::build].
    ///
    /// Source discovery and batched readability checks run now. The input
    /// trees and output must remain independent, including aliases, and stable
    /// through execution. Special files must be skipped. Set the build mode
    /// and limits before importing any roots. Plan imports before
    /// immediate streams. Tree limits also bound each discovery pass, counting
    /// skipped entries and directory roots.
    pub fn add_trees_with(
        mut self,
        roots: &[(impl AsRef<Path>, impl AsRef<Path>)],
        options: TreeImportOptions,
        choose: impl FnMut(&Path, &DirEntry) -> IoResult<TreeImport>,
    ) -> Self {
        if self.error.is_some() || roots.is_empty() {
            return self;
        }
        let plan = if self.stage.is_some() {
            Err(invalid())
        } else {
            discover(
                self.fs(),
                &self.root,
                self.remaining,
                roots,
                options,
                choose,
            )
        };
        match plan {
            Ok((entries, root_attrs)) => {
                // Mode governs source overlap checks even for directories
                // without regular files, which leave no copy entries behind.
                self.imported = true;
                if let Some(attrs) = root_attrs {
                    self.options.root_attrs = Some(attrs);
                    self.remaining.root_attrs = Some(attrs);
                }
                for entry in entries {
                    self.push(entry);
                }
            }
            Err(error) => self.error = Some(IndexedError::unattributed(error)),
        }
        self
    }
}

fn discover(
    fs: &(impl Vfsi + ?Sized),
    root: &Path,
    mut budget: TreeOptions,
    roots: &[(impl AsRef<Path>, impl AsRef<Path>)],
    options: TreeImportOptions,
    mut choose: impl FnMut(&Path, &DirEntry) -> IoResult<TreeImport>,
) -> IoResult<(Vec<TreeEntry<'static>>, Option<SetAttrs>)> {
    if roots.len() > budget.entries {
        return Err(limit());
    }
    let mut fields = options.fields | Attributes::MODE;
    if options.hard_links {
        fields |= Attributes::identity();
        if !fs.capabilities()?.contains(crate::Capabilities::HARDLINKS) {
            return Err(ErrorKind::Unsupported.into());
        }
    }
    let mut entries = Vec::new();
    let mut links = Vec::new();
    let mut primaries = HashMap::<_, PathBuf>::new();
    let mut root_attrs = None;
    // Include cross-operand aliases, e.g. the second source below the
    // first destination. Other aliases still require caller cooperation.
    let mut outputs = HashSet::new();
    let mut inputs = HashSet::new();
    for (prefix, source) in roots {
        let prefix = prefix.as_ref();
        if !prefix.as_os_str().is_empty() {
            budget.validate(prefix, fs)?;
        }
        if !outputs.insert(sources::key(&root.join(prefix))) {
            return Err(invalid());
        }
        inputs.insert(sources::key(source.as_ref()));
    }
    if !budget.mode.is_merge() {
        outputs.insert(sources::key(root));
    }
    if inputs
        .iter()
        .any(|s| s.ancestors().any(|p| outputs.contains(p)))
        || outputs
            .iter()
            .any(|d| d.ancestors().any(|p| inputs.contains(p)))
    {
        return Err(invalid());
    }
    for (prefix, source) in roots {
        let prefix = prefix.as_ref();
        let source = source.as_ref();
        let walk = WalkOptions::tree()
            .with_include_root(true)
            .with_follow_root_links(false)
            .with_fields(fields)
            .with_max_entries(budget.entries)
            .with_max_path_bytes(budget.paths);
        let mut saw_root = false;
        let completion = fs.walk(source, walk, |event| {
            let a = event.entry.attrs();
            let name = if event.depth == 0 {
                if !a.is_dir() {
                    return Err(ErrorKind::NotADirectory.into());
                }
                saw_root = true;
                prefix.to_owned()
            } else {
                prefix.join(event.relative_path())
            };
            budget.reserve(&name)?;
            let attrs = match choose(&name, &event.entry)? {
                TreeImport::Skip => return Ok(WalkControl::Continue),
                TreeImport::Copy => None,
                TreeImport::WithAttrs(attrs) => Some(attrs),
            };
            if name.as_os_str().is_empty() {
                if let Some(attrs) = attrs {
                    if invalid_attrs(attrs) || budget.root_attrs.is_some() {
                        return Err(invalid());
                    }
                    root_attrs = Some(attrs);
                }
                return Ok(WalkControl::Continue);
            }
            let path = event.entry.path();
            let mut entry = if a.is_dir() {
                TreeEntry::dir(name)
            } else if a.is_symlink() {
                if attrs.is_some() {
                    return Err(invalid());
                }
                links.push((name, path.to_owned()));
                return Ok(WalkControl::Continue);
            } else if a.is_file() {
                if options.hard_links {
                    let id = a.fs_obj_id().ok_or(ErrorKind::Unsupported)?;
                    if let Some(primary) = primaries.get(&id) {
                        budget.paths = budget
                            .paths
                            .checked_sub(primary.as_os_str().len())
                            .ok_or_else(limit)?;
                        entries.push(TreeEntry::hard_link(name, primary));
                        return Ok(WalkControl::Continue);
                    }
                    primaries.insert(id, name.clone());
                }
                TreeEntry::copy(name, path)
            } else {
                return Err(ErrorKind::Unsupported.into());
            };
            if let Some(attrs) = attrs {
                entry = entry.with_attrs(attrs);
            }
            entries.push(entry);
            Ok(WalkControl::Continue)
        })?;
        if !saw_root || completion != TraversalCompletion::Complete {
            return Err(invalid());
        }
    }
    let batch = budget.batch.min(BATCH_SIZE);
    let copies = entries
        .iter()
        .filter_map(|e| match &e.kind {
            Kind::Copy(path) => Some(path),
            _ => None,
        })
        .collect::<Vec<_>>();
    for paths in copies.chunks(batch) {
        let files = fs.vopen(paths).map_err(IndexedError::into_cause)?;
        fs.vclose(files).map_err(IndexedError::into_cause)?;
    }
    for chunk in links.chunks(batch) {
        let paths = chunk.iter().map(|(_, path)| path).collect::<Vec<_>>();
        let targets = fs.vread_link(&paths).map_err(IndexedError::into_cause)?;
        for ((name, _), target) in chunk.iter().zip(targets) {
            budget.paths = budget
                .paths
                .checked_sub(target.as_os_str().len())
                .ok_or_else(limit)?;
            entries.push(TreeEntry::symlink(name, target));
        }
    }
    Ok((entries, root_attrs))
}
