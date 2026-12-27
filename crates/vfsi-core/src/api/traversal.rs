//! Incremental traversal shared by application adapters.
use crate::api::{DirEntry, ListDirOptions, TraversalCompletion};
use crate::{IoResult, internal::TraversalBudget};
use std::path::Path;

/// Callback decision. Pruning never reads the directory's contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalkControl {
    Continue,
    SkipSubtree,
    /// Skip this subtree and the remaining siblings in a depth-first walk.
    SkipSiblings,
    Stop,
}
/// Enter/Leave surround a directory, including a pruned directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalkEventKind {
    Enter,
    Entry,
    Leave,
}
/// Root is depth zero. Followed links carry their target attributes.
#[derive(Debug, Clone)]
pub struct WalkEvent {
    pub kind: WalkEventKind,
    pub entry: DirEntry,
    pub depth: usize,
    /// True for both followed and unfollowed symbolic links.
    pub path_is_symlink: bool,
}

impl WalkEvent {
    /// Path relative to the walk root, preserving followed link names.
    /// The root itself has an empty relative path.
    pub fn relative_path(&self) -> &Path {
        let mut components = self.entry.path().components();
        let prefix = components.clone().count().saturating_sub(self.depth);
        if prefix > 0 {
            components.nth(prefix - 1);
        }
        components.as_path()
    }

    /// Whether the final name starts with a dot, including non-UTF-8 names.
    pub fn is_hidden(&self) -> bool {
        self.entry
            .file_name()
            .is_some_and(|name| name.as_encoded_bytes().starts_with(b"."))
    }
}

/// A recoverable problem while walking a tree.
#[derive(Debug)]
pub struct WalkIssue<'a> {
    /// Directory or link that could not be read.
    pub path: &'a Path,
    /// Depth relative to the walk root.
    pub depth: usize,
    /// The underlying lookup or listing error.
    pub error: std::io::Error,
    /// The listing was too large under a peak budget with unlimited totals.
    /// No children from this directory have been delivered.
    pub listing_too_large: bool,
}

/// An interrupted ordered walk. Retry only unvisited paths and only when
/// the application can safely resolve them again. No cursors are retained.
#[derive(Debug)]
pub struct WalkFailure {
    /// The listing, budget or visitor failure.
    pub error: std::io::Error,
    /// Roots of undelivered subtrees in visit order. Empty on visitor error.
    pub remaining: Vec<std::path::PathBuf>,
}

impl std::fmt::Display for WalkFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}
impl std::error::Error for WalkFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// Adapter hook; application callers should use their client's method.
/// Each directory is bounded before sorting; only the active frontier is kept.
/// Limits charge fetched entries (including the root), even if later pruned.
#[doc(hidden)]
pub fn walk_events(
    root: DirEntry,
    options: ListDirOptions,
    sort_by_name: bool,
    read_dir: impl FnMut(&Path, ListDirOptions) -> IoResult<Vec<DirEntry>>,
    callback: impl FnMut(&WalkEvent) -> IoResult<WalkControl>,
) -> IoResult<TraversalCompletion> {
    walk_events_with_errors(
        root,
        options,
        sort_by_name,
        read_dir,
        callback,
        |_, _, error| Err(error),
    )
}

pub(super) fn walk_events_with_errors(
    root: DirEntry,
    options: ListDirOptions,
    sort_by_name: bool,
    mut read_dir: impl FnMut(&Path, ListDirOptions) -> IoResult<Vec<DirEntry>>,
    callback: impl FnMut(&WalkEvent) -> IoResult<WalkControl>,
    on_error: impl FnMut(&Path, usize, std::io::Error) -> IoResult<std::ops::ControlFlow<()>>,
) -> IoResult<TraversalCompletion> {
    walk_configured(
        root,
        options,
        Order {
            sorted: sort_by_name,
            peak: None,
            leave_from: Some(0),
            charge_descent: false,
        },
        |_| Ok(()),
        |event, opts| read_dir(event.entry.path(), opts),
        callbacks(callback, on_error),
    )
}

pub(super) fn callbacks(
    mut callback: impl FnMut(&WalkEvent) -> IoResult<WalkControl>,
    mut on_error: impl FnMut(&Path, usize, std::io::Error) -> IoResult<std::ops::ControlFlow<()>>,
) -> impl FnMut(Result<&WalkEvent, WalkIssue<'_>>) -> IoResult<WalkControl> {
    move |item| match item {
        Ok(event) => callback(event),
        Err(issue) => Ok(
            if on_error(issue.path, issue.depth, issue.error)?.is_break() {
                WalkControl::Stop
            } else {
                WalkControl::Continue
            },
        ),
    }
}

fn recoverable(error: &std::io::Error) -> bool {
    crate::transport_kind(error).is_none()
        && (matches!(
            error.kind(),
            std::io::ErrorKind::PermissionDenied
                | std::io::ErrorKind::NotFound
                | std::io::ErrorKind::NotADirectory
        ) || crate::internal::errors::to_errno(error) == libc::ELOOP)
}

pub(super) struct Order {
    pub sorted: bool,
    pub peak: Option<super::WalkBudget>,
    pub charge_descent: bool,
    pub leave_from: Option<usize>,
}

pub(super) fn walk_configured(
    root: DirEntry,
    options: ListDirOptions,
    order: Order,
    mut prepare: impl FnMut(&mut WalkEvent) -> IoResult<()>,
    mut read_dir: impl FnMut(&WalkEvent, ListDirOptions) -> IoResult<Vec<DirEntry>>,
    mut callback: impl FnMut(Result<&WalkEvent, WalkIssue<'_>>) -> IoResult<WalkControl>,
) -> IoResult<TraversalCompletion> {
    let mut budget = TraversalBudget::new(
        options.max_entries_or(crate::api::DEFAULT_DIRECTORY_MAX_ENTRIES),
        options.max_path_bytes_or(crate::api::DEFAULT_DIRECTORY_MAX_PATH_BYTES),
    );
    budget.charge(root.path())?;
    let kind = if root.attrs().is_dir() {
        WalkEventKind::Enter
    } else {
        WalkEventKind::Entry
    };
    let mut pending = vec![WalkEvent {
        kind,
        path_is_symlink: root.attrs().is_symlink(),
        entry: root,
        depth: 0,
    }];
    let mut pending_bytes = 0usize;
    let peak = order.peak.unwrap_or_default();
    let peak_recovery = order.peak.is_some()
        && options.max_entries() == Some(usize::MAX)
        && options.max_path_bytes() == Some(usize::MAX);
    while let Some(mut event) = pending.pop() {
        if event.depth != 0 || event.kind == WalkEventKind::Leave {
            pending_bytes -= event.entry.path().as_os_str().len();
        }
        if event.kind != WalkEventKind::Leave
            && let Err(error) = prepare(&mut event)
        {
            if event.depth == 0 || !recoverable(&error) {
                return Err(error);
            }
            if callback(Err(WalkIssue {
                path: event.entry.path(),
                depth: event.depth,
                error,
                listing_too_large: false,
            }))? == WalkControl::Stop
            {
                return Ok(TraversalCompletion::Stopped);
            }
            continue;
        }
        let decision = callback(Ok(&event))?;
        if decision == WalkControl::SkipSiblings {
            while pending.last().is_some_and(|next| next.depth == event.depth) {
                pending_bytes -= pending.pop().unwrap().entry.path().as_os_str().len();
            }
        }
        match decision {
            WalkControl::Stop => return Ok(TraversalCompletion::Stopped),
            decision if event.kind == WalkEventKind::Enter => {
                event.kind = WalkEventKind::Leave;
                let leave = order.leave_from.is_some_and(|depth| event.depth >= depth);
                if leave {
                    pending_bytes += event.entry.path().as_os_str().len();
                    if pending.len() >= peak.entries || pending_bytes > peak.bytes {
                        return Err(crate::internal::errors::file_too_large());
                    }
                }
                if matches!(
                    decision,
                    WalkControl::SkipSubtree | WalkControl::SkipSiblings
                ) {
                    if leave {
                        pending.push(event);
                    }
                    continue;
                }
                if event.depth > options.max_depth_or(Default::default()).get() {
                    if options.truncate_at_max_depth() {
                        if leave {
                            pending.push(event);
                        }
                        continue;
                    }
                    return Err(crate::internal::errors::with_context(
                        crate::internal::errors::file_too_large(),
                        "walk_events",
                        event.entry.path(),
                    ));
                }
                // Entry-only recursive listings charge descent against cumulative
                // path bytes, independently of pending entry storage.
                if order.charge_descent && event.depth > 0 {
                    budget.charge_path(event.entry.path()).map_err(|error| {
                        crate::internal::errors::with_context(
                            error,
                            "walk_events",
                            event.entry.path(),
                        )
                    })?;
                }
                let remaining = ListDirOptions::new()
                    .with_max_entries(
                        budget.remaining_entries().min(
                            peak.entries
                                .saturating_sub(pending.len() + usize::from(leave)),
                        ),
                    )
                    .with_max_path_bytes(
                        budget
                            .remaining_path_bytes()
                            .min(peak.bytes.saturating_sub(pending_bytes)),
                    );
                let mut entries = match read_dir(&event, remaining) {
                    Ok(entries) => entries,
                    Err(error)
                        if recoverable(&error)
                            || (peak_recovery
                                && crate::transport_kind(&error).is_none()
                                && error.kind() == std::io::ErrorKind::FileTooLarge) =>
                    {
                        let listing_too_large =
                            peak_recovery && error.kind() == std::io::ErrorKind::FileTooLarge;
                        if callback(Err(WalkIssue {
                            path: event.entry.path(),
                            depth: event.depth,
                            error,
                            listing_too_large,
                        }))? == WalkControl::Stop
                        {
                            return Ok(TraversalCompletion::Stopped);
                        }
                        if leave {
                            pending.push(event);
                        }
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                let mut leaves = true;
                let mut bytes = 0;
                for entry in &entries {
                    leaves &= !entry.attrs().is_dir() && !entry.attrs().is_symlink();
                    bytes += entry.path().as_os_str().len();
                    budget.charge(entry.path()).map_err(|error| {
                        crate::internal::errors::with_context(error, "walk_events", entry.path())
                    })?;
                }
                if entries.len() > remaining.max_entries_or(usize::MAX)
                    || bytes > remaining.max_path_bytes_or(usize::MAX)
                {
                    return Err(crate::internal::errors::file_too_large());
                }
                if order.sorted {
                    DirEntry::sort_by_file_name(&mut entries);
                }
                let child_depth = event.depth + 1;
                if leave {
                    pending.push(event);
                }
                // Plain leaves cannot need directory preparation or link resolution.
                // Consume them in order without moving the page onto the DFS stack.
                if leaves {
                    for entry in entries {
                        match callback(Ok(&WalkEvent {
                            kind: WalkEventKind::Entry,
                            entry,
                            depth: child_depth,
                            path_is_symlink: false,
                        }))? {
                            WalkControl::Stop => return Ok(TraversalCompletion::Stopped),
                            WalkControl::SkipSiblings => break,
                            _ => {}
                        }
                    }
                    continue;
                }
                pending_bytes += bytes;
                for entry in entries.into_iter().rev() {
                    let kind = if entry.attrs().is_dir() {
                        WalkEventKind::Enter
                    } else {
                        WalkEventKind::Entry
                    };
                    pending.push(WalkEvent {
                        kind,
                        path_is_symlink: entry.attrs().is_symlink(),
                        entry,
                        depth: child_depth,
                    });
                }
            }
            _ => {}
        }
    }
    Ok(TraversalCompletion::Complete)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::{AttrMask, FileOperand, VfAttrs, VfType};
    fn entry(path: &str, dir: bool) -> DirEntry {
        DirEntry::new(
            path.into(),
            crate::metadata_from_attrs(VfAttrs {
                file: FileOperand::from_path(path),
                masks: AttrMask::MODE,
                ftype: if dir {
                    VfType::Directory
                } else {
                    VfType::Regular
                },
                ..Default::default()
            }),
        )
    }

    #[test]
    fn file_name_order_handles_siblings_and_mixed_paths() {
        for paths in [
            ["/d/z", "/d/a", "/d/a.b", "/d/b"],
            ["/a/z", "/b/a", "/", "/c/a"],
            ["/d//z", "/d/a/.", "/d/b/", "/d/a"],
        ] {
            let mut entries = paths.map(|path| entry(path, false));
            let mut expected = entries.clone();
            expected.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
            DirEntry::sort_by_file_name(&mut entries);
            assert_eq!(entries, expected);
        }
    }

    #[test]
    fn sibling_skip_balances_ancestors_and_keeps_the_next_parent() {
        use WalkEventKind::{Enter, Entry, Leave};
        let mut events = Vec::new();
        walk_events(
            entry("/", true),
            ListDirOptions::tree(),
            true,
            |path, _| match path.to_str().unwrap() {
                "/" => Ok(vec![entry("/a", true), entry("/z", false)]),
                "/a" => Ok(vec![entry("/a/first", true), entry("/a/skip", true)]),
                _ => panic!("unexpected read of {path:?}"),
            },
            |event| {
                events.push((event.kind, event.relative_path().to_owned()));
                Ok(if event.depth == 2 && event.kind == Enter {
                    WalkControl::SkipSiblings
                } else {
                    WalkControl::Continue
                })
            },
        )
        .unwrap();
        assert_eq!(
            events,
            [
                (Enter, ""),
                (Enter, "a"),
                (Enter, "a/first"),
                (Leave, "a/first"),
                (Leave, "a"),
                (Entry, "z"),
                (Leave, "")
            ]
            .map(|(kind, name)| (kind, PathBuf::from(name)))
        );
    }

    #[test]
    fn contextual_loop_error_can_be_skipped_without_losing_leave() {
        let mut events = Vec::new();
        let result = walk_events_with_errors(
            entry("/r", true),
            ListDirOptions::tree(),
            false,
            |path, _| {
                Err(crate::internal::errors::with_context(
                    crate::internal::errors::from_errno(libc::ELOOP),
                    "open",
                    path,
                ))
            },
            |event| {
                events.push(event.kind);
                Ok(WalkControl::Continue)
            },
            |path, depth, error| {
                assert_eq!(path, Path::new("/r"));
                assert_eq!(depth, 0);
                assert_eq!(crate::internal::errors::to_errno(&error), libc::ELOOP);
                Ok(std::ops::ControlFlow::Continue(()))
            },
        )
        .unwrap();
        assert_eq!(result, TraversalCompletion::Complete);
        assert_eq!(events, [WalkEventKind::Enter, WalkEventKind::Leave]);
    }

    #[test]
    fn directory_error_continues_siblings_without_replaying_events() {
        let mut events = Vec::new();
        let mut errors = Vec::new();
        let result = walk_events_with_errors(
            entry("/", true),
            ListDirOptions::new().with_recursive(true),
            true,
            |path, _| match path.to_str().unwrap() {
                "/" => Ok(vec![entry("/a-denied", true), entry("/z-readable", true)]),
                "/a-denied" => Err(crate::internal::errors::from_errno(libc::EACCES)),
                "/z-readable" => Ok(vec![entry("/z-readable/keep", false)]),
                _ => panic!("unexpected directory"),
            },
            |event| {
                events.push((event.kind, event.entry.path().to_path_buf()));
                Ok(WalkControl::Continue)
            },
            |path, depth, error| {
                errors.push((path.to_path_buf(), depth, error.kind()));
                Ok(std::ops::ControlFlow::Continue(()))
            },
        )
        .unwrap();
        assert_eq!(result, TraversalCompletion::Complete);
        assert_eq!(
            errors,
            vec![(
                std::path::PathBuf::from("/a-denied"),
                1,
                std::io::ErrorKind::PermissionDenied
            )]
        );
        assert_eq!(
            events,
            vec![
                (WalkEventKind::Enter, "/".into()),
                (WalkEventKind::Enter, "/a-denied".into()),
                (WalkEventKind::Leave, "/a-denied".into()),
                (WalkEventKind::Enter, "/z-readable".into()),
                (WalkEventKind::Entry, "/z-readable/keep".into()),
                (WalkEventKind::Leave, "/z-readable".into()),
                (WalkEventKind::Leave, "/".into()),
            ]
        );
    }

    #[test]
    fn directory_error_handler_can_stop_or_fail_without_later_events() {
        for fail in [false, true] {
            let mut events = 0;
            let result = walk_events_with_errors(
                entry("/", true),
                ListDirOptions::new(),
                false,
                |_, _| Err(crate::internal::errors::from_errno(libc::ENOENT)),
                |_| {
                    events += 1;
                    Ok(WalkControl::Continue)
                },
                |_, _, _| {
                    if fail {
                        Err(std::io::Error::from_raw_os_error(libc::EPIPE))
                    } else {
                        Ok(std::ops::ControlFlow::Break(()))
                    }
                },
            );
            assert_eq!(events, 1);
            if fail {
                assert_eq!(
                    result.unwrap_err().raw_os_error().expect("OS errno") as u32,
                    libc::EPIPE as u32
                );
            } else {
                assert_eq!(result.unwrap(), TraversalCompletion::Stopped);
            }
        }
    }

    #[test]
    fn directory_error_recovery_never_swallows_transport_or_budget_failures() {
        for error in [
            crate::internal::errors::invalid_reply("bad page"),
            crate::internal::errors::file_too_large(),
            crate::internal::errors::from_errno(libc::EIO),
        ] {
            let expected = (
                error.kind(),
                error.raw_os_error(),
                crate::native_status(&error),
                crate::transport_kind(&error),
                error.to_string(),
            );
            let mut error = Some(error);
            let actual = walk_events_with_errors(
                entry("/", true),
                ListDirOptions::new(),
                false,
                |_, _| Err(error.take().expect("terminal error must not replay")),
                |_| Ok(WalkControl::Continue),
                |_, _, _| panic!("terminal errors must bypass recovery"),
            )
            .unwrap_err();
            assert_eq!(
                (
                    actual.kind(),
                    actual.raw_os_error(),
                    crate::native_status(&actual),
                    crate::transport_kind(&actual),
                    actual.to_string()
                ),
                expected
            );
        }
    }

    #[test]
    fn prune_prevents_io_and_events_have_depth_first_order() {
        let mut events = Vec::new();
        walk_events(
            entry("/", true),
            ListDirOptions::default().with_recursive(true),
            true,
            |path, _| {
                assert_eq!(path, Path::new("/"), "pruned directory must not be read");
                Ok(vec![entry("/z", false), entry("/a", true)])
            },
            |event| {
                events.push((event.kind, event.entry.path().to_path_buf(), event.depth));
                Ok(if event.entry.path() == Path::new("/a") {
                    WalkControl::SkipSubtree
                } else {
                    WalkControl::Continue
                })
            },
        )
        .unwrap();
        assert_eq!(
            events
                .iter()
                .map(|e| (e.0, e.1.as_path(), e.2))
                .collect::<Vec<_>>(),
            vec![
                (WalkEventKind::Enter, Path::new("/"), 0),
                (WalkEventKind::Enter, Path::new("/a"), 1),
                (WalkEventKind::Leave, Path::new("/a"), 1),
                (WalkEventKind::Entry, Path::new("/z"), 1),
                (WalkEventKind::Leave, Path::new("/"), 0)
            ]
        );
    }
    #[test]
    fn depth_limit_allows_boundary_entries_and_only_blocks_directory_descent() {
        let options = ListDirOptions::new()
            .with_recursive(true)
            .with_max_depth(crate::api::DepthLimit::new(0).expect("finite depth"));
        let mut events = Vec::new();
        assert_eq!(
            walk_events(
                entry("/", true),
                options,
                false,
                |path, _| {
                    assert_eq!(path, Path::new("/"));
                    Ok(vec![entry("/file", false)])
                },
                |event| {
                    events.push((event.kind, event.entry.path().to_path_buf(), event.depth));
                    Ok(WalkControl::Continue)
                },
            )
            .unwrap(),
            TraversalCompletion::Complete
        );
        assert_eq!(
            events,
            vec![
                (WalkEventKind::Enter, PathBuf::from("/"), 0),
                (WalkEventKind::Entry, PathBuf::from("/file"), 1),
                (WalkEventKind::Leave, PathBuf::from("/"), 0),
            ]
        );

        let mut strict_entries = Vec::new();
        let error = walk_events(
            entry("/", true),
            options,
            false,
            |path, _| {
                assert_eq!(path, Path::new("/"));
                Ok(vec![entry("/file", false), entry("/child", true)])
            },
            |event| {
                strict_entries.push(event.entry.path().to_path_buf());
                Ok(WalkControl::Continue)
            },
        )
        .unwrap_err();
        assert_eq!(
            crate::native_status(&error),
            Some(crate::StatusCode::Errno(libc::EFBIG as u32))
        );
        assert!(strict_entries.contains(&PathBuf::from("/file")));

        let mut truncated_events = Vec::new();
        let mut listed = Vec::new();
        assert_eq!(
            walk_events(
                entry("/", true),
                options.with_truncate_at_max_depth(true),
                false,
                |path, _| {
                    listed.push(path.to_path_buf());
                    assert_eq!(path, Path::new("/"));
                    Ok(vec![entry("/file", false), entry("/child", true)])
                },
                |event| {
                    truncated_events.push((event.kind, event.entry.path().to_path_buf()));
                    Ok(WalkControl::Continue)
                },
            )
            .unwrap(),
            TraversalCompletion::Complete
        );
        assert_eq!(listed, [PathBuf::from("/")]);
        assert!(truncated_events.contains(&(WalkEventKind::Entry, PathBuf::from("/file"))));
        assert!(truncated_events.contains(&(WalkEventKind::Enter, PathBuf::from("/child"))));
    }

    #[test]
    fn stop_error_and_limits_do_not_read_descendants() {
        assert_eq!(
            walk_events(
                entry("/", true),
                ListDirOptions::default().with_recursive(true),
                false,
                |_, _| panic!("stopped"),
                |_| Ok(WalkControl::Stop)
            )
            .unwrap(),
            TraversalCompletion::Stopped
        );
        assert!(
            walk_events(
                entry("/", true),
                ListDirOptions::default().with_recursive(true),
                false,
                |_, _| panic!("callback failed"),
                |_| Err(crate::internal::errors::from_errno(libc::EIO))
            )
            .is_err()
        );
        for options in [
            ListDirOptions::new()
                .with_recursive(true)
                .with_max_entries(1),
            ListDirOptions::new()
                .with_recursive(true)
                .with_max_path_bytes(1),
            ListDirOptions::new()
                .with_recursive(true)
                .with_max_depth(crate::api::DepthLimit::new(0).expect("finite depth")),
        ] {
            assert_eq!(
                crate::native_status(
                    &walk_events(
                        entry("/", true),
                        options,
                        false,
                        |path, _| {
                            assert_eq!(path, Path::new("/"));
                            Ok(vec![entry("/a", true)])
                        },
                        |_| Ok(WalkControl::Continue)
                    )
                    .unwrap_err()
                ),
                Some(crate::StatusCode::Errno(libc::EFBIG as u32))
            );
        }
    }
}
