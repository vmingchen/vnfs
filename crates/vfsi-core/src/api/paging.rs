//! Owned, connection-scoped directory paging for application frontiers.
use super::{Attributes, DirectoryListing, ListDirOptions, Result, TraversalCompletion, Vfsi};
use crate::VfResult;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Immediate children and any cursors the backend retained for them.
///
/// The entries may be sorted before consuming the listing. Cursors follow
/// their child paths, independent of the order of the entries. Dropping this
/// listing releases any unused cursors.
#[derive(Debug, Default)]
pub struct CursorListing {
    /// The collected entries, in listing order unless reordered by the caller.
    pub entries: Vec<super::DirEntry>,
    pub(super) children: std::collections::HashMap<PathBuf, DirectoryCursor>,
}

impl CursorListing {
    /// Take a child's cursor at most once. A missing cursor requires a fresh lookup.
    pub fn take_cursor(&mut self, path: impl AsRef<Path>) -> Option<DirectoryCursor> {
        self.children.remove(path.as_ref())
    }

    /// Keep only the entries, releasing all retained cursors.
    pub fn into_entries(self) -> Vec<super::DirEntry> {
        self.entries
    }

    /// Pair each entry with its optional cursor in the current entry order.
    /// Reverse the iterator to push children onto a depth-first stack.
    pub fn into_entries_with_cursors(
        self,
    ) -> impl DoubleEndedIterator<Item = (super::DirEntry, Option<DirectoryCursor>)> + ExactSizeIterator
    {
        let mut children = self.children;
        self.entries.into_iter().map(move |entry| {
            let cursor = children.remove(entry.path());
            (entry, cursor)
        })
    }
}

/// Backend-owned continuation state for a paged directory visit.
///
/// The state is dropped automatically when the caller stops or an error
/// occurs, so backends do not need an explicit cursor-close operation.
#[doc(hidden)]
pub struct NativeDirectoryCursor(Box<dyn std::any::Any + Send>);

impl NativeDirectoryCursor {
    pub fn new<T: std::any::Any + Send>(state: T) -> Self {
        Self(Box::new(state))
    }

    pub fn is<T: std::any::Any + Send>(&self) -> bool {
        self.0.is::<T>()
    }

    pub fn state<T: std::any::Any + Send>(&self) -> Option<&T> {
        self.0.downcast_ref()
    }

    pub fn into_state<T: std::any::Any + Send>(self) -> VfResult<T> {
        self.0
            .downcast::<T>()
            .map(|state| *state)
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))
    }
}

/// An owned continuation or child seed from this client's directory pages.
///
/// Continuations retain the opened directory's identity when supported and
/// can keep or narrow the previous page's requested metadata fields. Child
/// seeds resolve a name relative to its observed parent; replacing that name
/// can change the child opened. Paths identify the original operand and do not
/// redirect an anchored seed.
/// Seeds cannot be cloned, must stay with their originating client, and release
/// their retained resources on drop. They do not provide a filesystem snapshot.
pub struct DirectoryCursor {
    path: PathBuf,
    state: NativeDirectoryCursor,
    owner: Arc<()>,
    fields: Option<Attributes>,
}

impl DirectoryCursor {
    pub fn path(&self) -> &Path {
        &self.path
    }
}
impl std::fmt::Debug for DirectoryCursor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirectoryCursor")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

/// One owned directory page. None continuation means EOF for this directory.
/// Children are optional anchored seeds for directory entries in this page.
/// Retain only admitted children; dropping the rest performs no enumeration.
#[derive(Debug)]
pub struct DirectoryPage {
    pub listing: DirectoryListing,
    pub continuation: Option<DirectoryCursor>,
    pub children: Vec<DirectoryCursor>,
}

/// Adapter projection before applying public cursor ownership.
#[doc(hidden)]
pub type NativeDirectoryPage = (
    DirectoryListing,
    Option<NativeDirectoryCursor>,
    Vec<(PathBuf, NativeDirectoryCursor)>,
);

const MAX_OWNED_PAGE_INPUTS: usize = 32;

/// Owned paging with a capacity query over valid input paths.
#[doc(hidden)]
pub fn native_directory_pages<P: AsRef<Path>>(
    owner: &Arc<()>,
    paths: &[P],
    cursors: Vec<Option<DirectoryCursor>>,
    options: ListDirOptions,
    page_size: NonZeroUsize,
    mut capacity: impl FnMut(&[&Path]) -> Result<usize>,
    fetch: impl FnMut(
        &[&Path],
        Vec<Option<NativeDirectoryCursor>>,
        usize,
        usize,
    ) -> crate::VecResult<NativeDirectoryPage>,
) -> crate::VecResult<DirectoryPage> {
    native_directory_pages_with_cursors(
        owner,
        paths,
        cursors,
        options,
        page_size,
        |candidates| {
            let mut paths = [Path::new(""); MAX_OWNED_PAGE_INPUTS];
            for (path, (candidate, _)) in paths.iter_mut().zip(candidates) {
                *path = candidate;
            }
            capacity(&paths[..candidates.len()])
        },
        fetch,
    )
}

/// Owned paging with a capacity query that can reuse retained cursor state.
#[doc(hidden)]
pub fn native_directory_pages_with_cursors<P: AsRef<Path>>(
    owner: &Arc<()>,
    paths: &[P],
    cursors: Vec<Option<DirectoryCursor>>,
    options: ListDirOptions,
    page_size: NonZeroUsize,
    mut capacity: impl FnMut(&[(&Path, Option<&NativeDirectoryCursor>)]) -> Result<usize>,
    mut fetch: impl FnMut(
        &[&Path],
        Vec<Option<NativeDirectoryCursor>>,
        usize,
        usize,
    ) -> crate::VecResult<NativeDirectoryPage>,
) -> crate::VecResult<DirectoryPage> {
    use crate::{OpError, internal::vec_result_slots};
    if paths.len() > MAX_OWNED_PAGE_INPUTS || paths.len() != cursors.len() {
        return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
    }
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    if options.recursive() {
        return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
    }
    let fields = options.fields();
    let paths: Vec<_> = paths.iter().map(AsRef::as_ref).collect();
    let mut output: Vec<_> = (0..paths.len()).map(|_| None).collect();
    let mut pending = std::collections::VecDeque::with_capacity(paths.len());
    for (index, (path, cursor)) in paths.iter().zip(cursors).enumerate() {
        match cursor {
            Some(cursor) if cursor.path != *path || !Arc::ptr_eq(&cursor.owner, owner) => {
                output[index] = Some(Err(OpError::not_attempted(
                    std::io::Error::from_raw_os_error(libc::EBADF),
                )
                .with_context("vlistdir_pages", path)));
            }
            Some(cursor)
                if cursor
                    .fields
                    .is_some_and(|previous| !previous.contains(fields)) =>
            {
                output[index] = Some(Err(OpError::not_attempted(
                    std::io::Error::from_raw_os_error(libc::EINVAL),
                )
                .with_context("vlistdir_pages", path)));
            }
            cursor => pending.push_back((index, cursor.map(|cursor| cursor.state))),
        }
    }
    let mut remaining_entries = options.max_entries_or(super::DEFAULT_DIRECTORY_MAX_ENTRIES);
    let mut remaining_bytes = options.max_path_bytes_or(super::DEFAULT_DIRECTORY_MAX_PATH_BYTES);
    while !pending.is_empty() {
        let mut candidates = [(Path::new(""), None); MAX_OWNED_PAGE_INPUTS];
        for (candidate, (index, state)) in candidates.iter_mut().zip(&pending) {
            *candidate = (paths[*index], state.as_ref());
        }
        let width = match capacity(&candidates[..pending.len()]) {
            Ok(width) => width.clamp(1, MAX_OWNED_PAGE_INPUTS).min(pending.len()),
            Err(cause) => {
                // Capacity is a preflight policy query. Reject its first input
                // without blocking a different route behind that input.
                let (index, _) = pending.pop_front().unwrap();
                output[index] = Some(Err(
                    OpError::not_attempted(cause).with_context("vlistdir_pages", paths[index])
                ));
                continue;
            }
        };
        let mut operands = [Path::new(""); MAX_OWNED_PAGE_INPUTS];
        let mut states = Vec::with_capacity(width);
        for (operand, (index, state)) in operands[..width].iter_mut().zip(&mut pending) {
            *operand = paths[*index];
            states.push(state.take());
        }
        let size = page_size
            .get()
            .min(128)
            .min(remaining_entries.saturating_add(1));
        let pages = vec_result_slots(
            fetch(
                &operands[..width],
                states,
                size,
                remaining_entries.saturating_add(1),
            ),
            width,
        );
        for ((index, _), result) in pending.drain(..width).zip(pages) {
            let path = paths[index];
            let result = result
                .map_err(|error| {
                    if error.progress().is_some() {
                        OpError::unknown(
                            crate::internal::errors::invalid_reply(
                                "directory page cannot report byte progress",
                            ),
                            None,
                        )
                    } else {
                        error
                    }
                })
                .and_then(|(listing, next, children)| {
                    let invalid = |message| {
                        OpError::unknown(crate::internal::errors::invalid_reply(message), None)
                    };
                    if listing.path != path
                        || listing.entries.len() > size
                        || (listing.entries.is_empty() && next.is_some())
                        || listing.entries.iter().any(|entry| !entry.is_child_of(path))
                    {
                        return Err(invalid("invalid directory page parent or progress"));
                    }
                    if !children.is_empty() {
                        let mut directories: std::collections::HashSet<_> = listing
                            .entries
                            .iter()
                            .filter(|entry| entry.attrs().is_dir())
                            .map(|entry| entry.path())
                            .collect();
                        for (child, _) in &children {
                            if !directories.remove(child.as_path()) {
                                return Err(invalid("invalid child directory seed"));
                            }
                        }
                    }
                    let bytes = listing.entries.iter().try_fold(0usize, |total, entry| {
                        total.checked_add(entry.path().as_os_str().len())
                    });
                    let Some(bytes) = bytes.filter(|&bytes| bytes <= remaining_bytes) else {
                        return Err(OpError::failed(
                            std::io::Error::from_raw_os_error(libc::EFBIG),
                            None,
                        ));
                    };
                    if listing.entries.len() > remaining_entries {
                        return Err(OpError::failed(
                            std::io::Error::from_raw_os_error(libc::EFBIG),
                            None,
                        ));
                    }
                    // Charge only complete returned pages, atomically; rejecting a
                    // page does not consume a sibling's returned-data allowance.
                    remaining_entries -= listing.entries.len();
                    remaining_bytes -= bytes;
                    let cursor = |path, state, fields| DirectoryCursor {
                        path,
                        state,
                        owner: owner.clone(),
                        fields,
                    };
                    Ok(DirectoryPage {
                        continuation: next
                            .map(|state| cursor(path.to_owned(), state, Some(fields))),
                        children: children
                            .into_iter()
                            .map(|(path, state)| cursor(path, state, None))
                            .collect(),
                        listing,
                    })
                })
                .map_err(|error| error.with_context("vlistdir_pages", path));
            output[index] = Some(result);
        }
    }
    Ok(output
        .into_iter()
        .map(|slot| slot.expect("all page inputs assigned"))
        .collect())
}

pub(super) fn fallback_pages<F: Vfsi + ?Sized, P: AsRef<Path>>(
    fs: &F,
    paths: &[P],
    cursors: Vec<Option<DirectoryCursor>>,
    options: ListDirOptions,
) -> crate::VecResult<DirectoryPage> {
    use crate::{OpError, internal::vec_result_slots};
    if paths.len() > MAX_OWNED_PAGE_INPUTS || paths.len() != cursors.len() {
        return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
    }
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    if options.recursive() {
        return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
    }
    let paths: Vec<_> = paths.iter().map(AsRef::as_ref).collect();
    let mut output: Vec<_> = (0..paths.len()).map(|_| None).collect();
    let mut indices = Vec::new();
    for (index, cursor) in cursors.into_iter().enumerate() {
        if cursor.is_some() {
            output[index] = Some(Err(OpError::not_attempted(
                std::io::Error::from_raw_os_error(libc::EBADF),
            )
            .with_context("vlistdir_pages", paths[index])));
        } else {
            indices.push(index);
        }
    }
    if indices.is_empty() {
        return Ok(output.into_iter().map(Option::unwrap).collect());
    }
    let pending: Vec<_> = indices.iter().map(|&index| paths[index]).collect();
    let mut pages: Vec<Option<DirectoryListing>> = (0..pending.len()).map(|_| None).collect();
    let mut errors: Vec<Option<OpError>> = (0..pending.len()).map(|_| None).collect();
    let mut invalid_index = false;
    let options = options.resolve(fs.limits());
    let mut remaining_entries = options.max_entries().expect("resolved");
    let mut remaining_bytes = options.max_path_bytes().expect("resolved");
    let mut delivered = false;
    let result = fs.vlistdirs(&pending, options, |index, mut listing| {
        delivered = true;
        let Some(page) = pages.get_mut(index) else {
            invalid_index = true;
            return Err(crate::internal::errors::invalid_reply(
                "invalid directory page index",
            ));
        };
        let valid = (|| -> Result<usize> {
            if pending[index] != listing.path
                || listing
                    .entries
                    .iter()
                    .any(|entry| !entry.is_child_of(&listing.path))
            {
                return Err(crate::internal::errors::invalid_reply(
                    "invalid directory page parent",
                ));
            }
            let bytes = listing
                .entries
                .iter()
                .try_fold(0usize, |total, entry| {
                    total.checked_add(entry.path().as_os_str().len())
                })
                .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EFBIG))?;
            if listing.entries.len() > remaining_entries || bytes > remaining_bytes {
                return Err(std::io::Error::from_raw_os_error(libc::EFBIG));
            }
            Ok(bytes)
        })();
        match valid {
            Ok(bytes) => {
                remaining_entries -= listing.entries.len();
                remaining_bytes -= bytes;
                if let Some(page) = page {
                    page.entries.append(&mut listing.entries);
                } else {
                    if listing.path.as_os_str() != pending[index].as_os_str() {
                        listing.path = pending[index].to_path_buf();
                    }
                    *page = Some(listing);
                }
                Ok(std::ops::ControlFlow::Continue(()))
            }
            Err(cause) => {
                let mut causes = crate::internal::errors::fanout(cause, 2);
                errors[index] = Some(OpError::failed(causes.next().unwrap(), None));
                Err(causes.next().unwrap())
            }
        }
    });
    let results = match result {
        Err(cause) if delivered => crate::internal::errors::fanout(cause, pending.len())
            .map(|cause| Err(OpError::unknown(cause, None)))
            .collect(),
        result => vec_result_slots(result, pending.len()),
    };
    for (((index, result), page), own_error) in
        indices.into_iter().zip(results).zip(pages).zip(errors)
    {
        let result = if invalid_index {
            Err(OpError::unknown(
                crate::internal::errors::invalid_reply("invalid directory page index"),
                None,
            ))
        } else if result.as_ref().is_err_and(|error| {
            error.progress().is_some()
                || (page.is_some() && error.state() == crate::FailureState::NotAttempted)
        }) {
            Err(OpError::unknown(
                crate::internal::errors::invalid_reply("inconsistent directory outcome"),
                None,
            ))
        } else if let Some(error) = own_error {
            Err(error)
        } else {
            result.and_then(|completion| {
                if let (TraversalCompletion::Complete, Some(listing)) = (completion, page) {
                    Ok(DirectoryPage {
                        listing,
                        continuation: None,
                        children: Vec::new(),
                    })
                } else {
                    Err(OpError::unknown(
                        crate::internal::errors::invalid_reply("incomplete fallback page"),
                        None,
                    ))
                }
            })
        };
        output[index] =
            Some(result.map_err(|error| error.with_context("vlistdir_pages", paths[index])));
    }
    Ok(output.into_iter().map(Option::unwrap).collect())
}

// The collector requests exactly one directory at a time. Check the reply
// before accepting entries or using a continuation cursor.
fn checked_page(
    outcomes: crate::VecResult<DirectoryPage>,
    options: ListDirOptions,
) -> Result<DirectoryPage> {
    let [outcome]: [_; 1] = outcomes?
        .try_into()
        .map_err(|_| crate::internal::errors::invalid_reply("invalid vector outcome count"))?;
    let page = outcome.map_err(crate::OpError::into_cause)?;
    options.check_entries(&page.listing)?;
    Ok(page)
}

/// Collect a bounded directory while preserving child seeds and continuations.
pub(super) fn collect_directory<F: Vfsi + ?Sized>(
    fs: &F,
    path: &Path,
    cursor: Option<DirectoryCursor>,
    options: ListDirOptions,
    max_children: usize,
) -> Result<(Vec<super::DirEntry>, Vec<DirectoryCursor>)> {
    let mut options = options.resolve(fs.limits());
    let mut cursor = cursor;
    let mut entries = Vec::new();
    let mut children = Vec::new();
    loop {
        let outcomes = fs.vlistdir_pages(
            &[path],
            vec![cursor],
            options,
            NonZeroUsize::new(128).expect("nonzero page size"),
        );
        let mut page = checked_page(outcomes, options)?;
        if page.listing.path != path
            || (page.listing.entries.is_empty() && page.continuation.is_some())
            || page
                .listing
                .entries
                .iter()
                .any(|entry| !entry.is_child_of(path))
        {
            return Err(crate::internal::errors::invalid_reply(
                "invalid directory page progress",
            ));
        }
        let remaining_entries = options
            .max_entries()
            .expect("resolved")
            .checked_sub(page.listing.entries.len())
            .ok_or_else(|| {
                crate::internal::errors::with_context(
                    std::io::Error::from_raw_os_error(libc::EFBIG),
                    "listdir",
                    path,
                )
            })?;
        let remaining_bytes = page
            .listing
            .entries
            .iter()
            .try_fold(
                options.max_path_bytes().expect("resolved"),
                |bytes, entry| bytes.checked_sub(entry.path().as_os_str().len()),
            )
            .ok_or_else(|| {
                crate::internal::errors::with_context(
                    std::io::Error::from_raw_os_error(libc::EFBIG),
                    "listdir",
                    path,
                )
            })?;
        options = options
            .with_max_entries(remaining_entries)
            .with_max_path_bytes(remaining_bytes);
        // Release excess anchors before requesting another page. A wide
        // directory can span many pages even when the walk retains one child.
        page.children
            .truncate(max_children.saturating_sub(children.len()));
        if entries.is_empty() {
            entries = page.listing.entries;
            children = page.children;
        } else {
            entries.extend(page.listing.entries);
            children.extend(page.children);
        }
        cursor = page.continuation;
        if cursor.is_none() {
            return Ok((entries, children));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountDrop(Arc<AtomicUsize>);
    impl Drop for CountDrop {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
    fn entry(path: &str) -> super::super::DirEntry {
        super::super::DirEntry::new(
            path.into(),
            crate::metadata_from_attrs(crate::VfAttrs {
                file: crate::FileOperand::from_path(path),
                masks: crate::AttrMask::MODE,
                ftype: crate::VfType::Directory,
                ..Default::default()
            }),
        )
    }

    #[test]
    fn child_cursors_follow_reordered_entries_and_are_consumed_once() {
        let mut listing = CursorListing {
            entries: vec![entry("/a"), entry("/b"), entry("/c")],
            children: ["/a", "/b"]
                .into_iter()
                .map(|p| {
                    (
                        PathBuf::from(p),
                        DirectoryCursor {
                            path: p.into(),
                            state: NativeDirectoryCursor::new(()),
                            owner: Arc::new(()),
                            fields: None,
                        },
                    )
                })
                .collect(),
        };
        listing.entries.swap(1, 2);
        assert_eq!(listing.take_cursor("/a").unwrap().path(), Path::new("/a"));
        assert!(listing.take_cursor("/a").is_none());
        let mut iter = listing.into_entries_with_cursors().rev();
        let (child, cursor) = iter.next().unwrap();
        assert_eq!(child.path(), Path::new("/b"));
        assert_eq!(cursor.unwrap().path(), child.path());
        assert_eq!(iter.len(), 2);
        assert!(iter.all(|(_, cursor)| cursor.is_none()));
    }

    #[test]
    fn checked_page_rejects_wrong_counts_and_missing_required_metadata() {
        let page = || {
            Ok(DirectoryPage {
                listing: DirectoryListing {
                    path: "/root".into(),
                    entries: vec![entry("/root/child")],
                },
                continuation: None,
                children: Vec::new(),
            })
        };
        for outcomes in [vec![], vec![page(), page()]] {
            let error = checked_page(Ok(outcomes), ListDirOptions::new()).unwrap_err();
            assert_eq!(
                crate::transport_kind(&error),
                Some(crate::TransportKind::InvalidReply)
            );
        }
        let options = ListDirOptions::new().with_required_fields(Attributes::SIZE);
        let error = checked_page(Ok(vec![page()]), options).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
    }

    #[test]
    fn child_validation_preserves_path_component_semantics() {
        for child in [
            "", "/", ".", "..", "a", "./a", "/a", "/a/b", "/a//b/.", "/a/..", "a/../b",
        ] {
            let item = entry(child);
            for parent in ["", "/", ".", "/a", "/a/", "/a/.", "a/..", "a"] {
                let path = std::path::Path::new(parent);
                assert_eq!(
                    item.is_child_of(path),
                    item.file_name().is_some() && item.path().parent() == Some(path),
                    "child {child:?}, parent {parent:?}"
                );
            }
        }
    }

    #[test]
    fn empty_pages_use_negotiated_waves_and_a_single_entry_probe() {
        let owner = Arc::new(());
        let paths = ["/a", "/b", "/c", "/d", "/e"];
        let mut waves = Vec::new();
        let pages = native_directory_pages(
            &owner,
            &paths,
            (0..paths.len()).map(|_| None).collect(),
            ListDirOptions::new()
                .with_max_entries(0)
                .with_max_path_bytes(0),
            NonZeroUsize::new(128).unwrap(),
            |pending: &[&Path]| {
                assert_eq!(pending.last(), Some(&Path::new("/e")));
                Ok(2)
            },
            |paths, _, size, probe| {
                assert_eq!((size, probe), (1, 1));
                waves.push(paths.len());
                Ok(paths
                    .iter()
                    .map(|path| {
                        (
                            DirectoryListing {
                                path: path.to_path_buf(),
                                entries: vec![],
                            },
                            None,
                            vec![],
                        )
                    })
                    .map(Ok)
                    .collect())
            },
        )
        .unwrap();
        assert_eq!(waves, [2, 2, 1]);
        assert_eq!(pages.len(), 5);
    }

    #[test]
    fn capacity_failure_preserves_later_cursor_and_result_slots() {
        let owner = Arc::new(());
        let paths = ["/a", "/blocked", "/c"];
        let cursors = paths
            .iter()
            .map(|&path| {
                Some(DirectoryCursor {
                    path: path.into(),
                    state: NativeDirectoryCursor::new(path),
                    owner: owner.clone(),
                    fields: None,
                })
            })
            .collect();
        let pages = native_directory_pages_with_cursors(
            &owner,
            &paths,
            cursors,
            ListDirOptions::new(),
            NonZeroUsize::MIN,
            |pending| {
                if pending[0].0 == Path::new("/blocked") {
                    return Err(std::io::Error::from_raw_os_error(libc::EACCES));
                }
                Ok(1)
            },
            |paths, states, _, _| {
                assert_eq!(paths.len(), 1);
                let state = states[0].as_ref().unwrap().state::<&str>().unwrap();
                assert_eq!(paths[0], Path::new(state));
                Ok(vec![Ok((
                    DirectoryListing {
                        path: paths[0].to_owned(),
                        entries: vec![],
                    },
                    None,
                    vec![],
                ))])
            },
        )
        .unwrap();
        assert!(pages[0].is_ok());
        let error = pages[1].as_ref().unwrap_err();
        assert_eq!(error.state(), crate::FailureState::NotAttempted);
        assert_eq!(error.cause().kind(), std::io::ErrorKind::PermissionDenied);
        assert!(pages[2].is_ok());
    }

    #[test]
    fn oversized_frontier_is_rejected_before_capacity_or_io() {
        let owner = Arc::new(());
        let paths = ["/"; 33];
        let error = native_directory_pages(
            &owner,
            &paths,
            (0..paths.len()).map(|_| None).collect(),
            ListDirOptions::new(),
            NonZeroUsize::new(128).unwrap(),
            |_| panic!("oversized cohort must fail before route discovery"),
            |_, _, _, _| panic!("oversized cohort must fail before I/O"),
        )
        .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn quota_failure_keeps_prior_pages_and_allows_later_empty_roots() {
        let owner = Arc::new(());
        let paths = ["/a", "/b", "/c"];
        let mut fetched = Vec::new();
        let results = native_directory_pages(
            &owner,
            &paths,
            (0..paths.len()).map(|_| None).collect(),
            ListDirOptions::new().with_max_entries(1),
            NonZeroUsize::new(128).unwrap(),
            |_| Ok(1),
            |paths, _, size, _| {
                fetched.push(paths[0].to_path_buf());
                assert!(size <= 2);
                Ok(vec![Ok((
                    DirectoryListing {
                        path: paths[0].to_path_buf(),
                        entries: if paths[0] == Path::new("/c") {
                            vec![]
                        } else {
                            vec![entry(paths[0].join("child").to_str().unwrap())]
                        },
                    },
                    None,
                    vec![],
                ))])
            },
        )
        .unwrap();
        assert_eq!(
            fetched,
            [
                PathBuf::from("/a"),
                PathBuf::from("/b"),
                PathBuf::from("/c")
            ]
        );
        assert!(results[0].is_ok() && results[2].is_ok());
        let error = results[1].as_ref().unwrap_err();
        let _: &std::io::Error = error.cause();
        assert_eq!(
            crate::native_status(error.cause()),
            Some(crate::StatusCode::Errno(libc::EFBIG as u32))
        );
    }

    #[test]
    fn foreign_or_retargeted_cursors_are_isolated_before_fetch() {
        fn send<T: Send>() {}
        send::<DirectoryCursor>();
        let owner = Arc::new(());
        let other = Arc::new(());
        for (actual_owner, path) in [(&other, "/original"), (&owner, "/different")] {
            let cursor = DirectoryCursor {
                path: "/original".into(),
                state: NativeDirectoryCursor::new(()),
                owner: owner.clone(),
                fields: None,
            };
            let results = native_directory_pages_with_cursors(
                actual_owner,
                &[Path::new("/missing"), Path::new(path)],
                vec![None, Some(cursor)],
                ListDirOptions::new(),
                NonZeroUsize::new(1).unwrap(),
                |candidates| {
                    let [(path, cursor)] = candidates else {
                        panic!("expected one candidate")
                    };
                    assert_eq!(*path, Path::new("/missing"));
                    assert!(cursor.is_none());
                    Ok(32)
                },
                |paths, cursors, _, _| {
                    assert_eq!(paths, &[Path::new("/missing")]);
                    assert!(cursors[0].is_none());
                    Ok(vec![Ok((
                        DirectoryListing {
                            path: paths[0].to_owned(),
                            entries: vec![],
                        },
                        None,
                        vec![],
                    ))])
                },
            )
            .unwrap();
            assert!(results[0].is_ok());
            let error = results[1].as_ref().unwrap_err();
            assert_eq!(error.state(), crate::FailureState::NotAttempted);
            let _: &std::io::Error = error.cause();
            assert_eq!(
                crate::native_status(error.cause()),
                Some(crate::StatusCode::Errno(libc::EBADF as u32))
            );
        }
    }

    #[test]
    fn continuations_cannot_expand_fields_but_child_seeds_can() {
        let owner = Arc::new(());
        let page_size = NonZeroUsize::MIN;
        let mut first = native_directory_pages(
            &owner,
            &["/a", "/b"],
            vec![None, None],
            ListDirOptions::new().with_fields(Attributes::SIZE),
            page_size,
            |_| Ok(32),
            |_, _, _, _| {
                Ok(vec![
                    Ok((
                        DirectoryListing {
                            path: "/a".into(),
                            entries: vec![entry("/a/child")],
                        },
                        Some(NativeDirectoryCursor::new(())),
                        vec![("/a/child".into(), NativeDirectoryCursor::new(()))],
                    )),
                    Ok((
                        DirectoryListing {
                            path: "/b".into(),
                            entries: vec![entry("/b/child")],
                        },
                        Some(NativeDirectoryCursor::new(())),
                        vec![],
                    )),
                ])
            },
        )
        .unwrap()
        .into_iter();
        let a = first.next().unwrap().unwrap();
        let b = first.next().unwrap().unwrap();
        let results = native_directory_pages_with_cursors(
            &owner,
            &["/a", "/a/child"],
            vec![a.continuation, a.children.into_iter().next()],
            ListDirOptions::new().with_fields(Attributes::SIZE | Attributes::FILEID),
            page_size,
            |candidates| {
                let [(path, cursor)] = candidates else {
                    panic!("expected one candidate")
                };
                assert_eq!(*path, Path::new("/a/child"));
                assert!(cursor.is_some());
                Ok(32)
            },
            |paths, cursors, _, _| {
                assert_eq!(paths, [Path::new("/a/child")]);
                assert!(cursors[0].is_some());
                Ok(vec![Ok((
                    DirectoryListing {
                        path: "/a/child".into(),
                        entries: vec![],
                    },
                    None,
                    vec![],
                ))])
            },
        )
        .unwrap();
        let error = results[0].as_ref().unwrap_err();
        assert_eq!(error.state(), crate::FailureState::NotAttempted);
        assert_eq!(error.cause().kind(), std::io::ErrorKind::InvalidInput);
        assert!(results[1].is_ok());

        let narrowed = native_directory_pages(
            &owner,
            &["/b"],
            vec![b.continuation],
            ListDirOptions::new().with_fields(Attributes::MODE),
            page_size,
            |_| Ok(32),
            |_, _, _, _| {
                Ok(vec![Ok((
                    DirectoryListing {
                        path: "/b".into(),
                        entries: vec![],
                    },
                    None,
                    vec![],
                ))])
            },
        )
        .unwrap();
        assert!(narrowed[0].is_ok());
    }

    #[test]
    fn quota_failure_drops_all_undelivered_child_states() {
        let owner = Arc::new(());
        let drops = Arc::new(AtomicUsize::new(0));
        let error = native_directory_pages(
            &owner,
            &[Path::new("/")],
            vec![None],
            ListDirOptions::new().with_max_entries(1),
            NonZeroUsize::new(128).unwrap(),
            |_| Ok(32),
            |_, _, _, _| {
                Ok(vec![Ok((
                    DirectoryListing {
                        path: "/".into(),
                        entries: vec![entry("/a"), entry("/b")],
                    },
                    None,
                    vec![
                        (
                            "/a".into(),
                            NativeDirectoryCursor::new(CountDrop(drops.clone())),
                        ),
                        (
                            "/b".into(),
                            NativeDirectoryCursor::new(CountDrop(drops.clone())),
                        ),
                    ],
                ))])
            },
        )
        .unwrap()
        .remove(0)
        .unwrap_err();
        assert_eq!(
            crate::native_status(error.cause()),
            Some(crate::StatusCode::Errno(libc::EFBIG as u32))
        );
        assert_eq!(drops.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn invalid_progress_and_child_projection_are_rejected() {
        let owner = Arc::new(());
        for invalid in 0..4 {
            let error = native_directory_pages(
                &owner,
                &[Path::new("/")],
                vec![None],
                ListDirOptions::new(),
                NonZeroUsize::new(128).unwrap(),
                |_| Ok(32),
                |_, _, _, _| {
                    Ok(vec![Ok(match invalid {
                        0 => (
                            DirectoryListing {
                                path: "/".into(),
                                entries: vec![],
                            },
                            Some(NativeDirectoryCursor::new(())),
                            vec![],
                        ),
                        1 => (
                            DirectoryListing {
                                path: "/".into(),
                                entries: vec![entry("/a")],
                            },
                            None,
                            vec![("/unobserved".into(), NativeDirectoryCursor::new(()))],
                        ),
                        2 => (
                            DirectoryListing {
                                path: "/".into(),
                                entries: vec![entry("/..")],
                            },
                            None,
                            vec![],
                        ),
                        _ => (
                            DirectoryListing {
                                path: "/".into(),
                                entries: vec![entry("/a")],
                            },
                            None,
                            vec![
                                ("/a".into(), NativeDirectoryCursor::new(())),
                                ("/a".into(), NativeDirectoryCursor::new(())),
                            ],
                        ),
                    })])
                },
            )
            .unwrap()
            .remove(0)
            .unwrap_err();
            assert_eq!(
                crate::transport_kind(error.cause()),
                Some(crate::TransportKind::InvalidReply)
            );
        }
    }
}
