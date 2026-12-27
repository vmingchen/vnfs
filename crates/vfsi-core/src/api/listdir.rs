//! Execution policies for the scalar directory visitor; all I/O uses Vfsi vectors.
use super::{
    AttrsOptions, ControlFlow, DirEntry, IoError, IoResult, ListDirControl, ScalarExt,
    TraversalCompletion, Vfsi, VfsiExt, WalkControl, WalkEvent, WalkEventKind,
};
use std::path::Path;

pub(super) fn listdir<F: Vfsi + ?Sized>(
    fs: &F,
    root: &Path,
    presentation: super::WalkOptions,
    mut visitor: impl FnMut(&WalkEvent) -> IoResult<WalkControl>,
) -> IoResult<TraversalCompletion> {
    let options = presentation.listing_options();
    if presentation.buffered() {
        return buffered(fs, root, presentation, None, visitor, |_, _, error| {
            Err(error)
        });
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
            if depth < presentation.min_depth() {
                return Ok(ListDirControl::Continue);
            }
            let mut prune = Vec::new();
            for entry in page.entries {
                let event = WalkEvent {
                    kind: WalkEventKind::Entry,
                    path_is_symlink: entry.attrs().is_symlink(),
                    entry,
                    depth,
                };
                let decision = visitor(&event)?;
                match decision {
                    WalkControl::Stop => return Ok(ListDirControl::Stop),
                    WalkControl::SkipSiblings => return Err(pruning_error(event.entry.path())),
                    WalkControl::SkipSubtree
                        if options.recursive() && event.entry.attrs().is_dir() =>
                    {
                        prune.push(event.entry.into_parts().0);
                    }
                    _ => {}
                }
            }
            Ok(if prune.is_empty() {
                ListDirControl::Continue
            } else {
                ListDirControl::Prune(prune)
            })
        })
        .map_err(crate::IndexedError::into_cause)?;
    // walk_pages validates one completion per root and the visitor's stop decision.
    Ok(completions[0])
}

fn pruning_error(path: &Path) -> IoError {
    crate::internal::errors::with_context(
        std::io::Error::from(std::io::ErrorKind::InvalidInput),
        "walk: SkipSiblings needs a depth-first walk, use with_enter_leave(true)",
        path,
    )
}

fn limit_error(path: &Path) -> IoError {
    crate::internal::errors::with_context(
        crate::internal::errors::file_too_large(),
        "listdir",
        path,
    )
}

pub(super) fn listdir_with_errors<F: Vfsi + ?Sized>(
    fs: &F,
    root: &Path,
    presentation: super::WalkOptions,
    visitor: impl FnMut(&WalkEvent) -> IoResult<WalkControl>,
    on_error: impl FnMut(&Path, usize, IoError) -> IoResult<ControlFlow<()>>,
) -> IoResult<TraversalCompletion> {
    buffered(fs, root, presentation, None, visitor, on_error)
}

// A final-component lstat can still follow an ancestor. For a strict
// lifecycle walk, look up the root relative to its no-follow parent
// so even a visitor that immediately stops never sees a redirected root.
fn strict_root_attrs<F: Vfsi + ?Sized>(
    fs: &F,
    root: &Path,
    options: super::ListDirOptions,
) -> IoResult<crate::Attrs> {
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
        return fs.attrs_with(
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
        return Err(crate::internal::errors::from_errno(libc::ENOTDIR));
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
) -> IoResult<crate::Attrs> {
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
    found.ok_or_else(|| crate::internal::errors::from_errno(libc::ENOENT))
}

pub(super) type Compare<'a> = dyn FnMut(&DirEntry, &DirEntry) -> std::cmp::Ordering + 'a;

pub(super) fn buffered<F: Vfsi + ?Sized>(
    fs: &F,
    root: &Path,
    presentation: super::WalkOptions,
    order: Option<&mut Compare<'_>>,
    visitor: impl FnMut(&WalkEvent) -> IoResult<WalkControl>,
    on_error: impl FnMut(&Path, usize, IoError) -> IoResult<ControlFlow<()>>,
) -> IoResult<TraversalCompletion> {
    visit_results(
        fs,
        root,
        presentation,
        order,
        super::traversal::callbacks(visitor, on_error),
    )
}

pub(super) fn visit_results<F: Vfsi + ?Sized>(
    fs: &F,
    root: &Path,
    presentation: super::WalkOptions,
    mut order: Option<&mut Compare<'_>>,
    mut visitor: impl FnMut(Result<&WalkEvent, super::WalkIssue<'_>>) -> IoResult<WalkControl>,
) -> IoResult<TraversalCompletion> {
    let options = presentation.listing_options();
    let lifecycle = presentation.enter_leave();
    let include_root = lifecycle || presentation.include_root();
    let follow = presentation.follow_links();
    if !options.allow_symlink_components() && (follow || presentation.follow_root_links()) {
        return Err(IoError::new(
            std::io::ErrorKind::InvalidInput,
            "link following conflicts with strict directory opens",
        ));
    }
    let mut fields = options.fields();
    if follow || presentation.follow_root_links() {
        fields |= crate::AttrMask::identity();
    }
    if presentation.same_file_system() {
        fields |= crate::AttrMask::FS_ID;
    }
    let options = options.with_fields(fields);
    let inspect_root = include_root
        || presentation.max_entry_depth() == Some(0)
        || follow
        || presentation.follow_root_links()
        || presentation.same_file_system();
    let root_options = if include_root {
        options
    } else {
        options.with_required_fields(crate::AttrMask::empty())
    };
    let attrs = if inspect_root && !options.allow_symlink_components() {
        strict_root_attrs(fs, root, root_options)
            .map_err(|error| crate::internal::errors::with_context(error, "walk", root))?
    } else if inspect_root {
        fs.attrs_with(
            root,
            AttrsOptions::nofollow(fields).with_required_fields(root_options.required_fields()),
        )?
    } else if options.recursive() && options.allow_symlink_components() {
        // Descent needs the root type, but entry-only walks never deliver
        // the root and must not require the caller's other fields on it.
        fs.attrs_with(root, AttrsOptions::nofollow(crate::AttrMask::MODE))?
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
    if !include_root && !attrs.is_dir() && !(attrs.is_symlink() && presentation.follow_root_links())
    {
        return Err(crate::internal::errors::with_context(
            crate::internal::errors::from_errno(libc::ENOTDIR),
            "listdir",
            root,
        ));
    }
    let walk = options.walk_options(fs.limits());
    // The shared event walker charges the root. Entry-only listing excludes it
    // from the entry budget; shallow listing also excludes its retained path.
    let mut budget = walk;
    if !include_root {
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
    let seeds = std::cell::RefCell::new(std::collections::HashMap::<
        std::path::PathBuf,
        super::DirectoryCursor,
    >::new());
    let mut ancestors = Vec::new();
    let mut followed_depth = None;
    let root_fs = std::cell::Cell::new(None);
    let sorted = order.is_none() && presentation.sort_by_name();
    super::traversal::walk_configured(
        DirEntry::new(root.to_path_buf(), attrs),
        budget,
        super::traversal::Order {
            sorted,
            peak: presentation.peak,
            charge_descent: !include_root && options.recursive(),
            leave_from: (lifecycle || presentation.contents_first())
                .then_some(presentation.min_depth().max(usize::from(!include_root))),
        },
        |event| {
            let is_root = event.depth == 0;
            let resolve = if is_root {
                presentation.follow_root_links()
            } else {
                follow
            };
            if event.path_is_symlink && resolve {
                let path = event.entry.path();
                let required = if is_root {
                    root_options.required_fields()
                } else {
                    options.required_fields()
                };
                let attrs = fs.attrs_with(
                    path,
                    AttrsOptions::follow(fields).with_required_fields(required),
                )?;
                if attrs.is_dir() {
                    event.kind = WalkEventKind::Enter;
                } else if is_root && !include_root {
                    return Err(crate::internal::errors::from_errno(libc::ENOTDIR));
                }
                event.entry = DirEntry::new(path.to_owned(), attrs);
            }
            if event.kind == WalkEventKind::Enter {
                let attrs = event.entry.attrs();
                if presentation.same_file_system() {
                    attrs.require(crate::AttrMask::FS_ID)?;
                    if is_root {
                        root_fs.set(attrs.fs_id());
                    }
                }
                if follow {
                    let id = attrs.fs_obj_id().ok_or(std::io::ErrorKind::Unsupported)?;
                    ancestors.truncate(event.depth);
                    if ancestors.contains(&id) {
                        return Err(crate::internal::errors::with_context(
                            crate::internal::errors::from_errno(libc::ELOOP),
                            "walk",
                            event.entry.path(),
                        ));
                    }
                    ancestors.push(id);
                }
            }
            Ok(())
        },
        |event, remaining| {
            let path = event.entry.path();
            let cursor = seeds.borrow_mut().remove(path);
            // Only reopen through a symlink when the caller explicitly
            // followed it. Never follow a swapped final directory component.
            followed_depth = followed_depth.filter(|depth| *depth < event.depth);
            if event.path_is_symlink && followed_depth.is_none() {
                followed_depth = Some(event.depth);
            }
            let shallow = !options.recursive() && !inspect_root;
            let mut query = remaining
                .with_recursive(false)
                .with_fields(fields)
                .with_required_fields(options.required_fields())
                .with_allow_symlink_components(
                    followed_depth.is_some() || (shallow && options.allow_symlink_components()),
                );
            if !shallow && !event.path_is_symlink {
                query = query.without_following_final_symlink();
            }
            // A link has no anchored child cursor. Check its observed target
            // after the visitor and again before exposing the buffered listing.
            // Also check path reopens below a followed link after cursor eviction.
            let reopening = cursor.is_none();
            let check_target = || -> IoResult<()> {
                if followed_depth.is_none() || !reopening {
                    return Ok(());
                }
                let expected = event
                    .entry
                    .attrs()
                    .fs_obj_id()
                    .ok_or(std::io::ErrorKind::Unsupported)?;
                let current = fs.attrs_with(
                    path,
                    AttrsOptions::follow(crate::AttrMask::identity()).require_all(),
                )?;
                if current.fs_obj_id() != Some(expected) {
                    return Err(crate::internal::errors::with_context(
                        #[cfg(not(windows))]
                        IoError::from_raw_os_error(libc::ESTALE),
                        #[cfg(windows)]
                        IoError::other("directory identity changed"),
                        "walk",
                        path,
                    ));
                }
                Ok(())
            };
            check_target()?;
            let slots = presentation.max_open().map_or(usize::MAX, |limit| {
                limit.get().saturating_sub(seeds.borrow().len())
            });
            let (mut entries, children) =
                super::paging::collect_directory(fs, path, cursor, query, slots)?;
            check_target()?;
            if let Some(compare) = order.as_deref_mut() {
                entries.sort_by(compare);
            }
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
        |item| {
            let event = match item {
                Ok(event) => event,
                Err(issue) => return visitor(Err(issue)),
            };
            let dir = event.kind != WalkEventKind::Entry;
            let leave = event.kind == WalkEventKind::Leave;
            let visible =
                event.depth >= presentation.min_depth() && (include_root || event.depth != 0);
            let decision = if !visible {
                WalkControl::Continue
            } else if !dir || (lifecycle && (options.recursive() || event.depth == 0)) {
                visitor(Ok(event))?
            } else if leave == presentation.contents_first() {
                visitor(Ok(&WalkEvent {
                    kind: WalkEventKind::Entry,
                    ..event.clone()
                }))?
            } else {
                WalkControl::Continue
            };
            if decision == WalkControl::SkipSiblings {
                // Discard anchors belonging to the siblings the event stack drops.
                let parent = event.entry.path().parent();
                seeds.borrow_mut().retain(|path, _| path.parent() != parent);
            }
            if decision == WalkControl::Stop || event.kind != WalkEventKind::Enter {
                return Ok(decision);
            }
            let boundary = presentation
                .max_entry_depth()
                .is_some_and(|end| event.depth >= end)
                || (presentation.same_file_system()
                    && event.entry.attrs().fs_id() != root_fs.get())
                || (!options.recursive() && event.depth != 0);
            if boundary || decision != WalkControl::Continue {
                seeds.borrow_mut().remove(event.entry.path());
                return Ok(if decision == WalkControl::SkipSiblings {
                    decision
                } else {
                    WalkControl::SkipSubtree
                });
            }
            if event.depth > walk.max_depth_or(Default::default()).get() {
                if !walk.truncate_at_max_depth() {
                    return Err(limit_error(event.entry.path()));
                }
                seeds.borrow_mut().remove(event.entry.path());
                return Ok(WalkControl::SkipSubtree);
            }
            Ok(decision)
        },
    )
}
