use super::*;

pub fn vcopy_impl_default<F: VectorBackend + ?Sized>(
    backend: &mut F,
    pairs: &[ExtentPair],
    options: CopyOptions,
) -> vfsi_core::EachResult<()> {
    if pairs.is_empty() {
        return Ok(Vec::new());
    }
    if !options.follow_source_symlinks() {
        return Err(std::io::Error::from(std::io::ErrorKind::Unsupported));
    }
    backend.vcopy_data_impl(pairs)
}

/// Compatibility adapter for scalar copy strategies; traversal uses native pages.
pub fn copy_tree_with<F: VectorBackend + ?Sized>(
    backend: &mut F,
    source: &Path,
    destination: &Path,
    symlinks: bool,
    masks: AttrMask,
    mut copy_file: impl FnMut(&mut F, &ExtentPair) -> IoResult<()>,
    map_error: impl Fn(std::io::Error) -> std::io::Error,
) -> IoResult<()> {
    copy_tree_batches_with(
        backend,
        source,
        destination,
        symlinks,
        masks,
        |backend, pairs| {
            for pair in pairs {
                copy_file(backend, pair)?;
            }
            Ok(())
        },
        map_error,
    )
}

/// Preserve a backend-specific legacy listing policy without duplicating traversal.
#[allow(clippy::too_many_arguments)]
pub fn copy_tree_with_listdir<F: VectorBackend + ?Sized>(
    backend: &mut F,
    source: &Path,
    destination: &Path,
    symlinks: bool,
    masks: AttrMask,
    mut list_directory: impl FnMut(&mut F, &Path, AttrMask) -> IoResult<Vec<VfAttrs>>,
    mut copy_file: impl FnMut(&mut F, &ExtentPair) -> IoResult<()>,
    map_error: impl Fn(std::io::Error) -> std::io::Error,
) -> IoResult<()> {
    copy_tree_batches_with_pages(
        backend,
        source,
        destination,
        symlinks,
        masks,
        |backend, path, masks, cursor| {
            let mut entries = match cursor {
                Some(cursor) => cursor.into_state::<std::vec::IntoIter<VfAttrs>>()?,
                None => list_directory(backend, path, masks)?.into_iter(),
            };
            let page: Vec<_> = entries.by_ref().take(256).collect();
            let children = (0..page.len()).map(|_| None).collect();
            let next = (entries.len() != 0).then(|| DirPageCursor::new(entries));
            Ok((page, next, children))
        },
        |backend, pairs| {
            for pair in pairs {
                copy_file(backend, pair)?;
            }
            Ok(())
        },
        map_error,
    )
}

/// Copy with bounded native directory pages and contiguous file-copy vectors.
/// Child seeds retain native directory identity; scalar strategies can use
/// copy_tree_with. Failed copy vectors are never replayed.
pub fn copy_tree_batches_with<F: VectorBackend + ?Sized>(
    backend: &mut F,
    source: &Path,
    destination: &Path,
    symlinks: bool,
    masks: AttrMask,
    copy_files: impl FnMut(&mut F, &[ExtentPair]) -> IoResult<()>,
    map_error: impl Fn(std::io::Error) -> std::io::Error,
) -> IoResult<()> {
    copy_tree_batches_with_pages(
        backend,
        source,
        destination,
        symlinks,
        masks,
        |backend, path, masks, cursor| {
            let mut pages = vfsi_core::internal::collect_vec_result(
                backend.vlistdir_pages_impl(&[path], masks, vec![cursor], 256, usize::MAX, true),
                1,
            )
            .map_err(vfsi_core::IndexedError::into_cause)?;
            Ok(pages.pop().expect("validated one page"))
        },
        copy_files,
        map_error,
    )
}

type DirectoryIdentity = (u128, u64);

fn directory_identity(attrs: &VfAttrs) -> Option<DirectoryIdentity> {
    attrs
        .returned
        .contains(AttrMask::identity())
        .then_some((attrs.fs_id, attrs.fileid))
}

fn checked_tree_page(page: BackendDirectoryPage) -> IoResult<BackendDirectoryPage> {
    let (entries, next, seeds) = &page;
    if entries.len() > 256 || seeds.len() != entries.len() || (entries.is_empty() && next.is_some())
    {
        return Err(vfsi_core::internal::errors::invalid_reply(
            "invalid tree-copy page progress",
        ));
    }
    Ok(page)
}

fn tree_entry_name(entry: &VfAttrs) -> IoResult<&std::ffi::OsStr> {
    entry
        .file
        .path()
        .and_then(Path::file_name)
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))
}

fn create_tree_child<F: VectorBackend + ?Sized>(
    backend: &mut F,
    path: &Path,
    mode: u32,
    source_root: Option<DirectoryIdentity>,
) -> IoResult<Option<DirectoryIdentity>> {
    match backend.mkdir_raw_impl(path, mode) {
        Ok(()) => return Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        // Some backends implement the higher-level directory creation hook.
        Err(error) if error.kind() == std::io::ErrorKind::Unsupported => {
            backend.ensure_dir_impl(path, mode)?;
        }
        Err(error) => return Err(error),
    }
    match backend.lstat_impl(path) {
        Ok(attrs) if attrs.ftype == VfType::Directory => {
            if source_root.is_some() && directory_identity(&attrs) == source_root {
                return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
            }
            return Ok(None);
        }
        Ok(attrs) if attrs.ftype == VfType::Symlink => {}
        Ok(_) => return Err(vfsi_core::internal::errors::from_errno(ERR_NOTDIR as i32)),
        Err(error) if error.kind() == std::io::ErrorKind::Unsupported => {}
        Err(error) => return Err(error),
    }
    let attrs = backend.stat_impl(path)?;
    if attrs.ftype != VfType::Directory {
        return Err(vfsi_core::internal::errors::from_errno(ERR_NOTDIR as i32));
    }
    Ok(directory_identity(&attrs))
}

fn source_contains_directory<F: VectorBackend + ?Sized>(
    backend: &mut F,
    source: &Path,
    target: DirectoryIdentity,
    page: &mut impl FnMut(
        &mut F,
        &Path,
        AttrMask,
        Option<DirPageCursor>,
    ) -> IoResult<BackendDirectoryPage>,
) -> IoResult<bool> {
    let mut pending = vec![(source.to_path_buf(), None)];
    while let Some((directory, mut cursor)) = pending.pop() {
        loop {
            let (entries, next, seeds) =
                checked_tree_page(page(backend, &directory, AttrMask::identity(), cursor)?)?;
            for (entry, seed) in entries.into_iter().zip(seeds) {
                if entry.ftype == VfType::Directory {
                    if directory_identity(&entry) == Some(target) {
                        return Ok(true);
                    }
                    pending.push((directory.join(tree_entry_name(&entry)?), seed));
                }
            }
            cursor = next;
            if cursor.is_none() {
                break;
            }
        }
    }
    Ok(false)
}

/// Shared traversal for backends requiring a custom native page policy.
#[doc(hidden)]
#[allow(clippy::too_many_arguments)] // Native listing/copy strategies share one traversal.
pub fn copy_tree_batches_with_pages<F: VectorBackend + ?Sized>(
    backend: &mut F,
    source: &Path,
    destination: &Path,
    symlinks: bool,
    masks: AttrMask,
    mut page: impl FnMut(
        &mut F,
        &Path,
        AttrMask,
        Option<DirPageCursor>,
    ) -> IoResult<BackendDirectoryPage>,
    mut copy_files: impl FnMut(&mut F, &[ExtentPair]) -> IoResult<()>,
    map_error: impl Fn(std::io::Error) -> std::io::Error,
) -> IoResult<()> {
    let source_abs = backend.abs_path(source);
    let destination_abs = backend.abs_path(destination);
    // Copying into an ancestor merely merges this directory's children there.
    // Only an equal/descendant destination can recursively consume its own output.
    if destination_abs.starts_with(&source_abs) {
        return Err(map_error(std::io::Error::from(
            std::io::ErrorKind::InvalidInput,
        )));
    }
    let destination_is_ancestor = source_abs.starts_with(&destination_abs);
    let source_attrs = backend.stat_impl(source).map_err(&map_error)?;
    if source_attrs.ftype != VfType::Directory {
        return Err(map_error(std::io::Error::from(
            std::io::ErrorKind::NotADirectory,
        )));
    }
    let source_identity = directory_identity(&source_attrs);
    let directory_mode = if backend
        .capabilities()
        .contains(Capabilities::POSIX_METADATA)
    {
        0o755
    } else {
        0o777
    };
    // Also reject an existing non-directory destination, even for an empty source.
    backend
        .ensure_dir_impl(destination, directory_mode)
        .map_err(&map_error)?;
    let destination_identity =
        directory_identity(&backend.stat_impl(destination).map_err(&map_error)?);
    if source_identity.is_some() && source_identity == destination_identity {
        return Err(map_error(std::io::Error::from(
            std::io::ErrorKind::InvalidInput,
        )));
    }
    // A lexical alias may resolve to any depth inside the source. Reuse
    // identities from the existing pages to stop before consuming our output,
    // without a metadata request per entry. Earlier siblings can be copied.
    // Identityless backends retain the lexical guard above; concurrent namespace
    // replacement is not a snapshot or confinement guarantee.
    let masks = if destination_identity.is_some() {
        masks | AttrMask::identity()
    } else {
        masks
    };
    let mut pending = vec![(source.to_path_buf(), destination.to_path_buf(), None)];
    let source_root = source;
    let mut copies = Vec::with_capacity(32);
    while let Some((source, destination, mut cursor)) = pending.pop() {
        let mut directories = Vec::new();
        loop {
            let (entries, next, seeds) =
                checked_tree_page(page(backend, &source, masks, cursor).map_err(&map_error)?)
                    .map_err(&map_error)?;
            for (entry, seed) in entries.into_iter().zip(seeds) {
                let name = tree_entry_name(&entry).map_err(&map_error)?;
                let source_child = source.join(name);
                let destination_child = destination.join(name);
                if entry.ftype == VfType::Directory || (entry.ftype == VfType::Symlink && symlinks)
                {
                    if !copies.is_empty() {
                        copy_files(backend, &copies).map_err(&map_error)?;
                        copies.clear();
                    }
                    if entry.ftype == VfType::Directory {
                        // An ancestor merge can map a child back onto the source root.
                        if (destination_is_ancestor
                            && backend
                                .abs_path(&destination_child)
                                .starts_with(&source_abs))
                            || (destination_identity.is_some()
                                && directory_identity(&entry) == destination_identity)
                        {
                            return Err(map_error(std::io::Error::from(
                                std::io::ErrorKind::InvalidInput,
                            )));
                        }
                        if let Some(id) = create_tree_child(
                            backend,
                            &destination_child,
                            directory_mode,
                            source_identity,
                        )
                        .map_err(&map_error)?
                        {
                            // Check each alias against the current source tree.
                            // A directory can move without changing its identity.
                            if source_identity == Some(id)
                                || source_contains_directory(backend, source_root, id, &mut page)
                                    .map_err(&map_error)?
                            {
                                return Err(map_error(std::io::Error::from(
                                    std::io::ErrorKind::InvalidInput,
                                )));
                            }
                        }
                        directories.push((source_child, destination_child, seed));
                    } else {
                        let target = backend
                            .readlink_raw_impl(&source_child)
                            .map_err(&map_error)?;
                        backend
                            .symlink_raw_impl(&bytes_to_path(target), &destination_child)
                            .map_err(&map_error)?;
                    }
                } else {
                    copies.push(ExtentPair {
                        src_path: source_child,
                        dst_path: destination_child,
                        src_offset: 0,
                        dst_offset: 0,
                        length: None,
                    });
                    if copies.len() == 32 {
                        copy_files(backend, &copies).map_err(&map_error)?;
                        copies.clear();
                    }
                }
            }
            if !copies.is_empty() {
                copy_files(backend, &copies).map_err(&map_error)?;
                copies.clear();
            }
            cursor = next;
            if cursor.is_none() {
                break;
            }
        }
        pending.extend(directories.into_iter().rev());
    }
    Ok(())
}
