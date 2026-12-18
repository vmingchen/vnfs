//! Execution policies for the scalar directory visitor; all I/O uses Vfsi vectors.
use super::{
    AttrsOptions, ControlFlow, DirEntry, Error, Result, TraversalCompletion, Vfsi, VfsiExt,
    WalkControl, WalkEvent, WalkEventKind,
};
use std::path::Path;

pub(super) fn listdir<F: Vfsi + ?Sized>(
    fs: &F,
    root: &Path,
    presentation: super::WalkOptions,
    mut visitor: impl FnMut(&WalkEvent) -> Result<WalkControl>,
) -> Result<TraversalCompletion> {
    let options = presentation.listing_options();
    if presentation.enter_leave() || presentation.sort_by_name() {
        return buffered(fs, root, presentation, visitor, |_, _, error| Err(error));
    }

    // Keep the native paging engine, including anchored child cursors, linear
    // deep-path traversal, sibling batching, recovery and aggregate budgets.
    let completions = fs
        .walk_pages(&[root], options, |_, page| {
            // walk_pages checks the callback index and validates page paths.
            let relative = page.path.strip_prefix(root).map_err(|_| {
                crate::internal::errors::invalid_reply("invalid listdir page parent")
            })?;
            let depth = relative.components().count() + 1;
            for entry in page.entries {
                let event = WalkEvent {
                    kind: WalkEventKind::Entry,
                    entry,
                    depth,
                };
                let decision = visitor(&event)?;
                match decision {
                    WalkControl::Stop => return Ok(ControlFlow::Break(())),
                    WalkControl::SkipSubtree
                        if options.recursive() && event.entry.attrs().is_dir() =>
                    {
                        return Err(pruning_error(event.entry.path()));
                    }
                    _ => {}
                }
            }
            Ok(ControlFlow::Continue(()))
        })
        .map_err(crate::IndexedError::into_cause)?;
    // walk_pages validates one completion per root and the visitor's stop decision.
    Ok(completions[0])
}

fn pruning_error(path: &Path) -> Error {
    crate::internal::errors::with_context(
        std::io::Error::from(std::io::ErrorKind::InvalidInput),
        "listdir: set enter_leave(true) for SkipSubtree",
        path,
    )
}

fn limit_error(path: &Path) -> Error {
    crate::internal::errors::with_context(
        std::io::Error::from_raw_os_error(libc::EFBIG),
        "listdir",
        path,
    )
}

pub(super) fn listdir_with_errors<F: Vfsi + ?Sized>(
    fs: &F,
    root: &Path,
    presentation: super::WalkOptions,
    visitor: impl FnMut(&WalkEvent) -> Result<WalkControl>,
    on_error: impl FnMut(&Path, usize, Error) -> Result<ControlFlow<()>>,
) -> Result<TraversalCompletion> {
    buffered(fs, root, presentation, visitor, on_error)
}

// A final-component lstat can still follow an ancestor. For a strict
// lifecycle walk, look up the root relative to its no-follow parent
// so even a visitor that immediately stops never sees a redirected root.
fn strict_root_attrs<F: Vfsi + ?Sized>(
    fs: &F,
    root: &Path,
    options: super::ListDirOptions,
) -> Result<crate::Attrs> {
    if root
        .components()
        .any(|c| c == std::path::Component::ParentDir)
    {
        return Err(std::io::ErrorKind::Unsupported.into());
    }
    let Some((parent, name)) = root.parent().zip(root.file_name()).filter(|(parent, _)| {
        crate::path::requires_directory(root)
            || parent
                .components()
                .any(|c| matches!(c, std::path::Component::Normal(_)))
    }) else {
        // No named ancestor can redirect a final-component lstat.
        return fs.attrs_with_options(
            root,
            AttrsOptions::nofollow(options.fields())
                .with_required_fields(options.required_fields()),
        );
    };
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let attrs = match fs.strict_child_attrs(parent, name, options.fields()) {
        Some(result) => result?,
        None => scan_child_attrs(fs, parent, name, options)?,
    };
    if crate::path::requires_directory(root) && !attrs.is_dir() {
        return Err(Error::from_raw_os_error(libc::ENOTDIR));
    }
    attrs.require(options.required_fields())?;
    Ok(attrs)
}

// Compatibility for portable backends that only implement strict directory pages.
fn scan_child_attrs<F: Vfsi + ?Sized>(
    fs: &F,
    parent: &Path,
    name: &std::ffi::OsStr,
    options: super::ListDirOptions,
) -> Result<crate::Attrs> {
    // Stream the parent one page at a time. Unrelated sibling names
    // are not walk entries; the event walker charges the selected root.
    let query = super::ListDirOptions::unlimited()
        .with_allow_symlink_components(false)
        .with_fields(options.fields());
    let mut found = None;
    fs.walk_pages(&[parent], query, |_, page| {
        if let Some(entry) = page
            .entries
            .into_iter()
            .find(|e| e.file_name() == Some(name))
        {
            found = Some(entry.into_parts().1);
            return Ok(ControlFlow::Break(()));
        }
        Ok(ControlFlow::Continue(()))
    })
    .map_err(crate::IndexedError::into_cause)?;
    found.ok_or_else(|| Error::from_raw_os_error(libc::ENOENT))
}

fn buffered<F: Vfsi + ?Sized>(
    fs: &F,
    root: &Path,
    presentation: super::WalkOptions,
    mut visitor: impl FnMut(&WalkEvent) -> Result<WalkControl>,
    on_error: impl FnMut(&Path, usize, Error) -> Result<ControlFlow<()>>,
) -> Result<TraversalCompletion> {
    let options = presentation.listing_options();
    let fields = options.fields();
    let lifecycle = presentation.enter_leave();
    let attrs = if lifecycle && !options.allow_symlink_components() {
        strict_root_attrs(fs, root, options)
            .map_err(|error| crate::internal::errors::with_context(error, "walk", root))?
    } else if lifecycle {
        fs.attrs_with_options(
            root,
            AttrsOptions::nofollow(fields).with_required_fields(options.required_fields()),
        )?
    } else if options.recursive() && options.allow_symlink_components() {
        // Descent needs the root type, but entry-only walks never deliver
        // the root and must not require the caller's other fields on it.
        fs.attrs_with_options(root, AttrsOptions::nofollow(crate::AttrMask::MODE))?
    } else {
        // The entry-only root is never exposed. READDIR validates its type;
        // avoid an unnecessary stat and a no-follow requirement on SMB.
        crate::metadata_from_attrs(crate::VfAttrs {
            file: crate::FileOperand::from_os_path(root),
            masks: crate::AttrMask::MODE,
            ftype: crate::VfType::Directory,
            ..Default::default()
        })
    };
    if !lifecycle && !attrs.is_dir() {
        return Err(crate::internal::errors::with_context(
            std::io::Error::from_raw_os_error(libc::ENOTDIR),
            "listdir",
            root,
        ));
    }
    let walk = options.walk_options(fs.limits());
    // The shared event walker charges the root. Entry-only listing excludes it
    // from the entry budget; shallow listing also excludes its retained path.
    let mut budget = walk;
    if !lifecycle {
        budget = budget.with_max_entries(
            walk.max_entries_or(crate::api::DEFAULT_DIRECTORY_MAX_ENTRIES)
                .saturating_add(1),
        );
        if !options.recursive() {
            budget = budget.with_max_path_bytes(
                walk.max_path_bytes_or(crate::api::DEFAULT_DIRECTORY_MAX_PATH_BYTES)
                    .saturating_add(root.as_os_str().len()),
            );
        }
    }
    // ListDirOptions depth limits concern descent, not files in a root listing.
    // Admission below enforces them after allowing a directory to be pruned.
    budget = budget
        .with_max_depth(crate::api::DepthLimit::unlimited())
        .with_truncate_at_max_depth(false);
    let mut retained_bytes = 0usize;
    let seeds = std::cell::RefCell::new(std::collections::HashMap::<
        std::path::PathBuf,
        super::DirectoryCursor,
    >::new());
    super::traversal::walk_events_with_errors(
        DirEntry::new(root.to_path_buf(), attrs),
        budget,
        presentation.sort_by_name(),
        |path, remaining| {
            // Match native recursive entry-mode accounting: child paths are
            // charged once as entries and again when retained for descent.
            if !lifecycle && options.recursive() && path != root {
                retained_bytes = retained_bytes
                    .checked_add(path.as_os_str().len())
                    .ok_or_else(|| limit_error(path))?;
            }
            let bytes = remaining
                .max_path_bytes_or(crate::api::DEFAULT_DIRECTORY_MAX_PATH_BYTES)
                .checked_sub(retained_bytes)
                .ok_or_else(|| limit_error(path))?;
            let cursor = seeds.borrow_mut().remove(path);
            let (entries, children) = super::paging::collect_directory(
                fs,
                path,
                cursor,
                remaining
                    .with_recursive(false)
                    .with_max_path_bytes(bytes)
                    .with_fields(fields)
                    .with_required_fields(options.required_fields())
                    // Native seeds preserve observed parent identity. Path-only
                    // fallback must reject swapped symlinks, including ancestors.
                    .with_allow_symlink_components(
                        options.allow_symlink_components() && !options.recursive() && !lifecycle,
                    ),
            )?;
            let mut retained = seeds.borrow_mut();
            for child in children {
                if retained.insert(child.path().to_path_buf(), child).is_some() {
                    return Err(crate::internal::errors::invalid_reply(
                        "duplicate child directory seed",
                    ));
                }
            }
            Ok(entries)
        },
        |event| {
            if event.kind == WalkEventKind::Leave {
                return if lifecycle && (options.recursive() || event.depth == 0) {
                    visitor(event)
                } else {
                    Ok(WalkControl::Continue)
                };
            }
            if event.depth == 0 && event.kind == WalkEventKind::Enter {
                return if lifecycle {
                    visitor(event)
                } else {
                    Ok(WalkControl::Continue)
                };
            }
            let decision =
                if (lifecycle && options.recursive()) || event.kind == WalkEventKind::Entry {
                    visitor(event)?
                } else {
                    visitor(&WalkEvent {
                        kind: WalkEventKind::Entry,
                        ..event.clone()
                    })?
                };
            if decision == WalkControl::Stop {
                return Ok(decision);
            }
            if event.kind == WalkEventKind::Enter {
                if options.recursive() && !lifecycle && decision == WalkControl::SkipSubtree {
                    return Err(pruning_error(event.entry.path()));
                }
                if !options.recursive() || decision == WalkControl::SkipSubtree {
                    seeds.borrow_mut().remove(event.entry.path());
                    return Ok(WalkControl::SkipSubtree);
                }
                if event.depth > walk.max_depth_or(Default::default()).get() {
                    if !walk.truncate_at_max_depth() {
                        return Err(limit_error(event.entry.path()));
                    }
                    seeds.borrow_mut().remove(event.entry.path());
                    return Ok(WalkControl::SkipSubtree);
                }
            }
            Ok(decision)
        },
        on_error,
    )
}
