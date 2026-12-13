use super::*;

/// Transfer the backend-owned name before converting the remaining metadata.
pub(crate) fn take_entry_path(attributes: &mut VfAttrs) -> Option<PathBuf> {
    match &mut attributes.file {
        FileOperand::Path { path, .. } | FileOperand::CwdPath(path) => Some(std::mem::take(path)),
        _ => None,
    }
}

pub fn listdir_page_impl_default<F: VectorBackend + ?Sized>(
    backend: &mut F,
    dir: &Path,
    masks: AttrMask,
    cursor: Option<DirPageCursor>,
    page_size: usize,
    max_entries: usize,
    follow_symlinks: bool,
) -> VfResult<(Vec<VfAttrs>, Option<DirPageCursor>)> {
    if !follow_symlinks && cursor.is_none() {
        // The legacy whole-listing hook has no atomic no-follow contract.
        return Err(std::io::Error::from(std::io::ErrorKind::Unsupported));
    }
    if page_size == 0 {
        return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
    }
    let mut remaining = match cursor {
        Some(cursor) => cursor.into_state::<std::vec::IntoIter<VfAttrs>>()?,
        None => backend
            .listdir_impl(dir, masks, max_entries, false)?
            .into_iter(),
    };
    let page: Vec<_> = remaining.by_ref().take(page_size).collect();
    let next = if remaining.len() == 0 {
        None
    } else {
        Some(DirPageCursor::new(remaining))
    };
    Ok((page, next))
}

pub fn directory_page_batch_size_default<F: VectorBackend + ?Sized>(_backend: &F) -> usize {
    1
}

pub fn vlistdir_pages_impl_default<F: VectorBackend + ?Sized>(
    backend: &mut F,
    dirs: &[&Path],
    masks: AttrMask,
    cursors: Vec<Option<DirPageCursor>>,
    page_size: usize,
    max_entries: usize,
    follow_symlinks: bool,
) -> vfsi_core::VecResult<BackendDirectoryPage> {
    collect_directory_pages(dirs, cursors, page_size, |dir, cursor| {
        backend.listdir_page_impl(dir, masks, cursor, page_size, max_entries, follow_symlinks)
    })
}

pub fn collect_directory_pages(
    dirs: &[&Path],
    cursors: Vec<Option<DirPageCursor>>,
    page_size: usize,
    mut fetch: impl FnMut(
        &Path,
        Option<DirPageCursor>,
    ) -> VfResult<(Vec<VfAttrs>, Option<DirPageCursor>)>,
) -> vfsi_core::VecResult<BackendDirectoryPage> {
    use vfsi_core::OpError;
    collect_directory_page_outcomes(dirs, cursors, page_size, |dir, cursor| {
        fetch(dir, cursor).map_err(|cause| {
            if vfsi_core::transport_kind(&cause).is_some() {
                OpError::unknown(cause, None)
            } else {
                OpError::failed(cause, None)
            }
        })
    })
}

/// Collect native page outcomes with explicit admission and dispatch states.
#[doc(hidden)]
pub fn collect_directory_page_outcomes(
    dirs: &[&Path],
    cursors: Vec<Option<DirPageCursor>>,
    page_size: usize,
    mut fetch: impl FnMut(
        &Path,
        Option<DirPageCursor>,
    ) -> vfsi_core::OpResult<(Vec<VfAttrs>, Option<DirPageCursor>)>,
) -> vfsi_core::VecResult<BackendDirectoryPage> {
    if dirs.len() != cursors.len() || page_size == 0 {
        return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
    }
    let mut fatal: Option<std::sync::Arc<std::io::Error>> = None;
    Ok(dirs
        .iter()
        .zip(cursors)
        .map(|(dir, cursor)| {
            use vfsi_core::OpError;
            if let Some(cause) = &fatal {
                return Err(OpError::not_attempted(
                    vfsi_core::internal::errors::from_shared(cause),
                ));
            }
            fetch(dir, cursor)
                .map(|(entries, next)| {
                    let children = (0..entries.len()).map(|_| None).collect();
                    (entries, next, children)
                })
                .map_err(|mut error| {
                    if error.state() == vfsi_core::FailureState::Unknown
                        && vfsi_core::transport_kind(error.cause()).is_some()
                    {
                        fatal = Some(vfsi_core::internal::errors::share_op_cause(&mut error));
                    }
                    error
                })
        })
        .collect())
}

pub fn walk_impl_default<F: VectorBackend + ?Sized>(
    backend: &mut F,
    root: &Path,
    masks: AttrMask,
    sort: &mut dyn FnMut(&Path, &mut Vec<VfAttrs>),
) -> VfResult<Vec<WalkEntry>> {
    backend.walk_with_options_impl(
        root,
        masks,
        ListDirOptions::default().with_recursive(true),
        sort,
    )
}

fn directory_budget_error(
    error: std::io::Error,
    operation: Option<&'static str>,
    dir: &Path,
) -> std::io::Error {
    match operation {
        Some(operation) => vfsi_core::internal::errors::with_context(error, operation, dir),
        None => error,
    }
}

/// Retain the owned directory vector for backends without a streaming visitor.
pub fn collect_directory_entries_default<F: VectorBackend + ?Sized>(
    backend: &mut F,
    dir: &Path,
    masks: AttrMask,
    budget: &mut vfsi_core::internal::TraversalBudget,
    budget_operation: Option<&'static str>,
) -> VfResult<Vec<VfAttrs>> {
    let entries = backend.listdir_impl(
        dir,
        masks,
        budget.remaining_entries().saturating_add(1),
        false,
    )?;
    for entry in &entries {
        budget
            .charge_paths(entry.file.path())
            .map_err(|error| directory_budget_error(error, budget_operation, dir))?;
    }
    Ok(entries)
}

/// Retain only entries admitted by the budget when the backend can stream.
pub fn collect_streamed_directory_entries<F: VectorBackend + ?Sized>(
    backend: &mut F,
    dir: &Path,
    masks: AttrMask,
    budget: &mut vfsi_core::internal::TraversalBudget,
    budget_operation: Option<&'static str>,
) -> VfResult<Vec<VfAttrs>> {
    collect_streamed_directory_entries_with(dir, budget, budget_operation, |limit, visit| {
        backend.visit_dir_impl(dir, masks, limit, visit)
    })
}

/// Collect a bounded listing from a visitor with its own path resolution policy.
#[doc(hidden)]
pub fn collect_streamed_directory_entries_with(
    dir: &Path,
    budget: &mut vfsi_core::internal::TraversalBudget,
    budget_operation: Option<&'static str>,
    visit: impl FnOnce(usize, &mut dyn FnMut(&VfAttrs) -> bool) -> VfRes,
) -> VfResult<Vec<VfAttrs>> {
    let mut entries = Vec::new();
    let mut overflow = None;
    visit(
        budget.remaining_entries().saturating_add(1),
        &mut |entry| match budget.charge_paths(entry.file.path()) {
            Ok(()) => {
                entries.push(entry.clone());
                true
            }
            Err(error) => {
                overflow = Some(error);
                false
            }
        },
    )?;
    match overflow {
        Some(error) => Err(directory_budget_error(error, budget_operation, dir)),
        None => Ok(entries),
    }
}

pub fn walk_with_options_impl_default<F: VectorBackend + ?Sized>(
    backend: &mut F,
    root: &Path,
    masks: AttrMask,
    options: ListDirOptions,
    sort: &mut dyn FnMut(&Path, &mut Vec<VfAttrs>),
) -> VfResult<Vec<WalkEntry>> {
    // Explicit stack (pre-order, subdirectories visited in the order the
    // sort callback produced) so deep trees cannot overflow the call
    // stack.
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    let mut budget = vfsi_core::internal::TraversalBudget::new(
        options.max_entries_or(vfsi_core::api::DEFAULT_DIRECTORY_MAX_ENTRIES),
        options.max_path_bytes_or(vfsi_core::api::DEFAULT_DIRECTORY_MAX_PATH_BYTES),
    );
    while let Some((dir, depth)) = stack.pop() {
        let mut entries = backend.listdir_budgeted_impl(&dir, masks, &mut budget, Some("walk"))?;
        sort(dir.as_path(), &mut entries);
        let subdirs: Vec<PathBuf> = entries
            .iter()
            .filter(|e| e.ftype == VfType::Directory)
            .filter_map(|e| e.file.path().map(|p| p.to_path_buf()))
            .collect();
        if !subdirs.is_empty()
            && depth >= options.max_depth_or(Default::default()).get()
            && !options.truncate_at_max_depth()
        {
            return Err(vfsi_core::internal::errors::with_context(
                std::io::Error::from_raw_os_error(libc::EFBIG),
                "walk",
                &dir,
            ));
        }
        if depth < options.max_depth_or(Default::default()).get() {
            for s in subdirs.into_iter().rev() {
                stack.push((s, depth + 1));
            }
        }
        out.push(WalkEntry { path: dir, entries });
    }
    Ok(out)
}

pub fn vlistdirs_impl_default<F: VectorBackend + ?Sized>(
    backend: &mut F,
    dirs: &[&Path],
    masks: AttrMask,
    max_entries: usize,
    recursive: bool,
    cb: &mut dyn FnMut(&VfAttrs, &Path) -> bool,
) -> Result<(), vfsi_core::IndexedError> {
    let mut count = 0usize;
    for (i, d) in dirs.iter().enumerate() {
        if max_entries != 0 && count >= max_entries {
            break;
        }
        let remaining = if max_entries == 0 {
            0
        } else {
            max_entries - count
        };
        if !recursive {
            let mut stopped = false;
            backend
                .visit_dir_impl(d, masks, remaining, &mut |entry| {
                    count += 1;
                    if !cb(entry, d) {
                        stopped = true;
                        return false;
                    }
                    true
                })
                .map_err(|cause| vfsi_core::IndexedError::at(i, cause))?;
            if stopped {
                return Ok(());
            }
            continue;
        }
        let entries = backend
            .listdir_impl(d, masks, remaining, true)
            .map_err(|cause| vfsi_core::IndexedError::at(i, cause))?;
        for e in &entries {
            /* A recursive list contains descendants too, so report each
             * entry's actual parent rather than attributing every row to the
             * original root. VectorBackend overrides follow the same contract. */
            let entry_dir = e.file.path().and_then(Path::parent).unwrap_or(d);
            if !cb(e, entry_dir) {
                return Ok(());
            }
            count += 1;
        }
    }
    Ok(())
}

pub fn visit_dir_impl_default<F: VectorBackend + ?Sized>(
    backend: &mut F,
    dir: &Path,
    masks: AttrMask,
    max_entries: usize,
    cb: &mut dyn FnMut(&VfAttrs) -> bool,
) -> VfRes {
    let entries = backend.listdir_impl(dir, masks, max_entries, false)?;
    for entry in &entries {
        if !cb(entry) {
            break;
        }
    }
    Ok(())
}

pub fn native_read_dir_impl_default<F: VectorBackend + ?Sized>(
    backend: &mut F,
    path: &std::path::Path,
    options: ListDirOptions,
) -> VfResult<Vec<DirEntry>> {
    if !options.allow_symlink_components() {
        // Whole-listing backends cannot guarantee atomic no-follow resolution.
        return Err(vfsi_core::internal::errors::with_context(
            std::io::Error::from(std::io::ErrorKind::Unsupported),
            "read_dir",
            path,
        ));
    }
    let requested = options
        .max_entries_or(vfsi_core::api::DEFAULT_DIRECTORY_MAX_ENTRIES)
        .saturating_add(1);
    let entries = backend
        .listdir_impl(path, options.fields(), requested, false)
        .map_err(|error| vfsi_core::internal::errors::with_context(error, "read_dir", path))?;
    if entries.len() > options.max_entries_or(vfsi_core::api::DEFAULT_DIRECTORY_MAX_ENTRIES) {
        return Err(vfsi_core::internal::errors::with_context(
            std::io::Error::from_raw_os_error(libc::EFBIG),
            "read_dir",
            path,
        ));
    }
    let mut path_bytes = 0usize;
    entries
        .into_iter()
        .map(|mut attributes| {
            let entry_path = take_entry_path(&mut attributes).ok_or_else(|| {
                vfsi_core::internal::errors::with_context(
                    std::io::Error::from_raw_os_error((ERR_IO) as i32),
                    "read_dir",
                    path,
                )
            })?;
            path_bytes = path_bytes
                .checked_add(entry_path.as_os_str().len())
                .ok_or_else(|| {
                    vfsi_core::internal::errors::with_context(
                        std::io::Error::from_raw_os_error(libc::EFBIG),
                        "read_dir",
                        path,
                    )
                })?;
            if path_bytes
                > options.max_path_bytes_or(vfsi_core::api::DEFAULT_DIRECTORY_MAX_PATH_BYTES)
            {
                return Err(vfsi_core::internal::errors::with_context(
                    std::io::Error::from_raw_os_error(libc::EFBIG),
                    "read_dir",
                    path,
                ));
            }
            Ok(DirEntry::new(
                entry_path,
                vfsi_core::metadata_from_attrs(attributes),
            ))
        })
        .collect()
}

pub fn native_read_dir_page_impl_default<F: VectorBackend + ?Sized>(
    backend: &mut F,
    path: &std::path::Path,
    cursor: Option<DirPageCursor>,
    page_size: usize,
    max_entries: usize,
) -> VfResult<(Vec<DirEntry>, Option<DirPageCursor>)> {
    backend.read_dir_page_with_fields_impl(path, metadata_mask(), cursor, page_size, max_entries)
}

pub fn native_read_dir_page_with_fields_impl_default<F: VectorBackend + ?Sized>(
    backend: &mut F,
    path: &std::path::Path,
    fields: AttrMask,
    cursor: Option<DirPageCursor>,
    page_size: usize,
    max_entries: usize,
) -> VfResult<(Vec<DirEntry>, Option<DirPageCursor>)> {
    let (attributes, next) = backend
        .listdir_page_impl(
            path,
            fields | AttrMask::MODE,
            cursor,
            page_size,
            max_entries,
            true,
        )
        .map_err(|error| vfsi_core::internal::errors::with_context(error, "visit_dir", path))?;
    if attributes.len() > page_size {
        return Err(vfsi_core::internal::errors::invalid_reply(
            "listdir_page_impl returned more entries than requested",
        ));
    }
    let entries = attributes
        .into_iter()
        .map(|mut attributes| {
            let entry_path = take_entry_path(&mut attributes).ok_or_else(|| {
                vfsi_core::internal::errors::with_context(
                    std::io::Error::from_raw_os_error((ERR_IO) as i32),
                    "visit_dir",
                    path,
                )
            })?;
            Ok(DirEntry::new(
                entry_path,
                vfsi_core::metadata_from_attrs(attributes),
            ))
        })
        .collect::<VfResult<Vec<_>>>()?;
    Ok((entries, next))
}
