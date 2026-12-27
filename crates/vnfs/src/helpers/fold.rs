//! Directory accumulation over paginated, potentially interleaved discovery.
use crate::directory::DirectoryListing;
use crate::{IoError, IoResult};
use std::collections::{HashMap, hash_map::Entry};
use std::io::ErrorKind;
use std::path::PathBuf;

struct Node<T> {
    value: T,
    position: EntryPosition,
    entries: usize,
}

/// A child's location in a single [DirectoryFold]. Valid across later pages
/// of that fold, so applications can defer accounting for hard links.
/// Use each position only with its originating fold. Indices can coincide across folds.
#[derive(Debug, Clone, Copy)]
pub struct EntryPosition {
    parent: usize,
    depth: usize,
    ordinal: usize,
}

impl EntryPosition {
    /// Distance from the root. Its direct children are at depth one.
    pub fn depth(self) -> usize {
        self.depth
    }
}

/// Accumulate a value per directory over one root of [walk_pages](crate::VfsiExt::walk_pages).
///
/// Call [positions](Self::positions) once per page. For each child directory,
/// either [admit](Self::admit) it or prune it in the walk callback. Update
/// [parent values](Self::parent_mut) as files arrive, then [reduce](Self::reduce)
/// after a complete walk. Reduction processes descendants before ancestors,
/// even when the backend batches siblings. No file entries or pages are held.
/// Walk entry and path budgets bound the retained directory names and nodes.
pub struct DirectoryFold<T> {
    nodes: Vec<Node<T>>,
    paths: HashMap<PathBuf, usize>,
}

fn invalid(msg: &'static str) -> IoError {
    IoError::new(ErrorKind::InvalidData, msg)
}

impl<T> DirectoryFold<T> {
    /// Initialize the accumulator for the root's backend path.
    pub fn new(root: impl Into<PathBuf>, value: T) -> Self {
        Self {
            nodes: vec![Node {
                value,
                position: EntryPosition {
                    parent: 0,
                    depth: 0,
                    ordinal: 0,
                },
                entries: 0,
            }],
            paths: HashMap::from([(root.into(), 0)]),
        }
    }

    /// Allocate sibling ordinals across all pages of a directory. Zip this
    /// iterator with the page entries before filtering. Reject extra roots
    /// or pages for directories that have not been admitted.
    pub fn positions(
        &mut self,
        index: usize,
        page: &DirectoryListing,
    ) -> IoResult<impl Iterator<Item = EntryPosition> + use<T>> {
        if index != 0 {
            return Err(invalid("expected a single walk root"));
        }
        self.reserve(&page.path, page.entries.len())
    }
    fn reserve(
        &mut self,
        path: &std::path::Path,
        count: usize,
    ) -> IoResult<impl Iterator<Item = EntryPosition> + use<T>> {
        let parent = *self
            .paths
            .get(path)
            .ok_or_else(|| invalid("unadmitted directory page"))?;
        let node = &mut self.nodes[parent];
        let start = node.entries;
        node.entries = start
            .checked_add(count)
            .ok_or_else(|| invalid("directory entry count overflow"))?;
        let depth = node.position.depth + 1;
        Ok((start..node.entries).map(move |ordinal| EntryPosition {
            parent,
            depth,
            ordinal,
        }))
    }

    fn parent(&self, pos: EntryPosition) -> IoResult<usize> {
        self.nodes
            .get(pos.parent)
            .filter(|n| n.position.depth + 1 == pos.depth && pos.ordinal < n.entries)
            .map(|_| pos.parent)
            .ok_or_else(|| invalid("invalid directory position"))
    }

    /// Register an included child directory and its initial value before descent.
    pub fn admit(&mut self, pos: EntryPosition, path: PathBuf, value: T) -> IoResult<()> {
        self.parent(pos)?;
        match self.paths.entry(path) {
            Entry::Occupied(_) => Err(invalid("duplicate directory")),
            Entry::Vacant(slot) => {
                slot.insert(self.nodes.len());
                self.nodes.push(Node {
                    position: pos,
                    value,
                    entries: 0,
                });
                Ok(())
            }
        }
    }

    /// Borrow the accumulator containing an entry.
    pub fn parent_mut(&mut self, pos: EntryPosition) -> IoResult<&mut T> {
        let parent = self.parent(pos)?;
        Ok(&mut self.nodes[parent].value)
    }

    /// A lexicographic key for depth-first order under the walk's sibling order.
    /// Computes a key only for the entries that require ordering.
    pub fn depth_first_key(&self, mut pos: EntryPosition) -> IoResult<Vec<usize>> {
        self.parent(pos)?;
        let mut key = Vec::with_capacity(pos.depth);
        while pos.depth > 0 {
            key.push(pos.ordinal);
            pos = self.nodes[pos.parent].position;
        }
        key.reverse();
        Ok(key)
    }

    /// After checking walk completion, merge each child directory into its parent in
    /// reverse discovery order. Return the root value. The callback receives
    /// the mutable parent, owned child value, and child depth. A callback
    /// error stops reduction without undoing earlier calls.
    pub fn reduce(
        mut self,
        mut merge: impl FnMut(&mut T, T, usize) -> IoResult<()>,
    ) -> IoResult<T> {
        drop(self.paths);
        while self.nodes.len() > 1 {
            let child = self.nodes.pop().unwrap();
            merge(
                &mut self.nodes[child.position.parent].value,
                child.value,
                child.position.depth,
            )?;
        }
        Ok(self.nodes.pop().unwrap().value)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn interleaved_pages_reduce_in_reverse_discovery_order() -> IoResult<()> {
        let mut fold = DirectoryFold::new("/", 1);
        let [a, b] = fold
            .reserve(Path::new("/"), 2)?
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        fold.admit(a, "/a".into(), 10)?;
        fold.admit(b, "/b".into(), 20)?;
        let b_file = fold.reserve(Path::new("/b"), 1)?.next().unwrap();
        *fold.parent_mut(b_file)? += 2;
        let nested = fold.reserve(Path::new("/a"), 1)?.next().unwrap();
        fold.admit(nested, "/a/sub".into(), 3)?;
        let later = fold.reserve(Path::new("/a"), 1)?.next().unwrap();
        assert_eq!(fold.depth_first_key(later)?, [0, 1]);
        assert!(fold.depth_first_key(later)? < fold.depth_first_key(b_file)?);
        let mut emitted = vec![];
        let total = fold.reduce(|parent, child, depth| {
            emitted.push((child, depth));
            *parent += child;
            Ok(())
        })?;
        assert_eq!(total, 36);
        assert_eq!(emitted, [(3, 2), (22, 1), (13, 1)]);
        Ok(())
    }

    #[test]
    fn rejects_unadmitted_pages_duplicate_children_and_merge_failures() -> IoResult<()> {
        let mut fold = DirectoryFold::new("/", ());
        let mut page = DirectoryListing {
            path: "/missing".into(),
            entries: vec![],
        };
        assert!(fold.positions(0, &page).is_err());
        page.path = "/".into();
        assert!(fold.positions(1, &page).is_err());
        let child = fold.reserve(Path::new("/"), 1)?.next().unwrap();
        fold.admit(child, "/child".into(), ())?;
        assert!(fold.admit(child, "/child".into(), ()).is_err());
        assert!(fold.reduce(|_, _, _| Err(invalid("stop"))).is_err());
        Ok(())
    }
}
