use super::{
    DeliveryHistory, DirectoryListing, IoResult, Path, Scratch, VResult, Vfsi, VfsiExt,
    listings::checked_pages,
};
use crate::api::WalkFailure;

pub(super) fn walk_ordered(
    fs: &(impl Vfsi + ?Sized),
    root: impl AsRef<Path>,
    options: crate::api::ListDirOptions,
    mut order: impl FnMut(&crate::api::DirEntry, &crate::api::DirEntry) -> std::cmp::Ordering,
    mut descend: impl FnMut(&crate::api::DirEntry) -> bool,
    mut visitor: impl FnMut(DirectoryListing, usize) -> IoResult<crate::api::WalkControl>,
) -> Result<crate::api::TraversalCompletion, WalkFailure> {
    let options = options.walk_options(fs.limits());
    let root = root.as_ref();
    let mut budget = crate::internal::TraversalBudget::new(
        options.max_entries_or(crate::api::DEFAULT_DIRECTORY_MAX_ENTRIES),
        options.max_path_bytes_or(crate::api::DEFAULT_DIRECTORY_MAX_PATH_BYTES),
    );
    budget.charge(root).map_err(|error| WalkFailure {
        error,
        remaining: vec![root.to_owned()],
    })?;
    let mut pending = vec![(root.to_path_buf(), 0usize, None)];
    while let Some((path, depth, cursor)) = pending.pop() {
        let result = fs
            .list_from_cursor(
                &path,
                cursor,
                budget.remaining_options(
                    options
                        .with_recursive(false)
                        // Native child seeds resolve relative to the observed
                        // parent; path-only fallback must reject swapped symlinks.
                        .with_allow_symlink_components(
                            depth == 0 && options.allow_symlink_components(),
                        )
                        .without_following_final_symlink(),
                ),
            )
            .and_then(|listing| {
                for entry in &listing.entries {
                    budget.charge(entry.path()).map_err(|error| {
                        crate::internal::errors::with_context(error, "walk_ordered", entry.path())
                    })?;
                }
                Ok(listing)
            });
        let crate::api::CursorListing {
            mut entries,
            children: mut seeds,
        } = match result {
            Ok(listing) => listing,
            Err(error) => {
                return Err(WalkFailure {
                    error,
                    remaining: std::iter::once(path)
                        .chain(pending.into_iter().rev().map(|(path, _, _)| path))
                        .collect(),
                });
            }
        };
        entries.sort_by(&mut order);
        let listing = DirectoryListing { path, entries };
        // Stage directly on the DFS stack. Run descend in listing order
        // and reverse only this directory's children after visitor approval.
        let start = pending.len();
        for entry in &listing.entries {
            if entry.attrs().is_dir() && descend(entry) {
                let child = entry.path();
                let (path, cursor) = match seeds.remove_entry(child) {
                    // Path equality can ignore differences in spelling.
                    Some((key, cursor)) if key.as_os_str() == child.as_os_str() => {
                        (key, Some(cursor))
                    }
                    other => (child.to_owned(), other.map(|(_, cursor)| cursor)),
                };
                pending.push((path, depth + 1, cursor));
            }
        }
        match visitor(listing, depth).map_err(|error| WalkFailure {
            error,
            remaining: Vec::new(),
        })? {
            crate::api::WalkControl::Stop => {
                return Ok(crate::api::TraversalCompletion::Stopped);
            }
            crate::api::WalkControl::SkipSubtree => pending.truncate(start),
            crate::api::WalkControl::SkipSiblings => {
                pending.truncate(start);
                while pending.last().is_some_and(|(_, level, _)| *level == depth) {
                    pending.pop();
                }
                continue;
            }
            crate::api::WalkControl::Continue => {}
        }
        if pending.len() == start {
            continue;
        }
        if depth >= options.max_depth_or(Default::default()).get() {
            if !options.truncate_at_max_depth() {
                let error = crate::internal::errors::with_context(
                    crate::internal::errors::file_too_large(),
                    "walk_ordered",
                    &pending[start].0,
                );
                pending[start..].reverse();
                return Err(WalkFailure {
                    error,
                    remaining: pending.into_iter().rev().map(|(path, _, _)| path).collect(),
                });
            }
            pending.truncate(start);
        } else {
            pending[start..].reverse();
        }
    }
    Ok(crate::api::TraversalCompletion::Complete)
}

pub(super) fn walk_pages<C: Into<crate::api::ListDirControl>>(
    fs: &(impl Vfsi + ?Sized),
    paths: &[impl AsRef<Path>],
    options: crate::api::ListDirOptions,
    mut callback: impl FnMut(usize, DirectoryListing) -> IoResult<C>,
) -> VResult<Vec<crate::api::TraversalCompletion>> {
    // Keep the roots stable across backend dispatch and every callback.
    let storage = Scratch::new(paths.len(), |i| paths[i].as_ref());
    let roots = storage.as_slice();
    // Empty directories also deliver a root page. Track input slots
    // separately because roots can repeat and pages can interleave.
    let mut roots_seen = DeliveryHistory::new(paths.len(), false);
    let seen = roots_seen.states();
    let mut stopped_by = None;
    let (_, result) = checked_pages(fs, roots, options, |index, page| {
        let root = page.path == roots[index];
        let control = callback(index, page)?.into();
        if control == crate::api::ListDirControl::Stop {
            stopped_by = Some(index);
        }
        seen[index] |= root;
        Ok(control)
    });
    let completions = crate::internal::collect_vec_result(result, paths.len())?;
    for (index, completion) in completions.iter().enumerate() {
        // A stop also cancels unfinished siblings, but previously completed
        // roots keep their results.
        let valid = match completion {
            crate::api::TraversalCompletion::Complete => seen[index] && stopped_by != Some(index),
            crate::api::TraversalCompletion::Stopped => stopped_by.is_some(),
        };
        if !valid {
            return Err(crate::IndexedError::at(
                index,
                crate::internal::errors::invalid_reply(
                    "inconsistent directory traversal completion",
                ),
            ));
        }
    }
    Ok(completions)
}
