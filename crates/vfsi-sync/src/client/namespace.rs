//! Namespace mutation and copy dispatch.

use super::*;

impl<F: VectorBackend> FsClient<F> {
    /// Copy a file to a distinct client of the same backend type.
    ///
    /// The NFS backend attempts direct server transfer when enabled and
    /// streams otherwise. Backends without cross-client support return
    /// `Unsupported`. Use ordinary copy for a single client or its clones.
    pub fn copy_to_client(
        &self,
        source: impl AsRef<Path>,
        destination: &Self,
        target: impl AsRef<Path>,
    ) -> vfsi_core::OpResult<u64> {
        use vfsi_core::OpError;
        if Arc::ptr_eq(&self.inner, &destination.inner) {
            return Err(OpError::not_attempted(
                std::io::ErrorKind::InvalidInput.into(),
            ));
        }
        let (source, target) = (source.as_ref(), target.as_ref());
        // Acquire both clients in a stable order even for A -> B and B -> A.
        let (mut src, mut dst) = if Arc::as_ptr(&self.inner) < Arc::as_ptr(&destination.inner) {
            (
                self.lock().map_err(OpError::not_attempted)?,
                destination.lock().map_err(OpError::not_attempted)?,
            )
        } else {
            let dst = destination.lock().map_err(OpError::not_attempted)?;
            (self.lock().map_err(OpError::not_attempted)?, dst)
        };
        src.copy_to_backend(source, &mut dst, target)
    }

    pub(crate) fn observe_rename(&self, path: &Path) -> IoResult<vfsi_core::api::RenameGuard> {
        self.lock()?.rename_guard_impl(path)
    }

    /// Rename independent source/destination pairs in one vector phase.
    /// Requested atomic destination semantics are applied per pair; the vector
    /// is not transactional. Unsupported semantics are never emulated.
    pub(crate) fn vrename_native<P: AsRef<Path>, Q: AsRef<Path>>(
        &self,
        pairs: &[(P, Q)],
        options: vfsi_core::api::RenameMode,
    ) -> vfsi_core::EachResult<()> {
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        let mut paths = Vec::with_capacity(pairs.len());
        let requests: Vec<_> = pairs
            .iter()
            .map(|(from, to)| {
                let source = from.as_ref();
                let destination = to.as_ref();
                paths.push(source);
                (
                    FileOperand::from_os_path(source),
                    FileOperand::from_os_path(destination),
                )
            })
            .collect();
        namespace_results(
            self.lock()?.vrename_with_options_impl(&requests, options),
            &paths,
            "vrename",
        )
    }

    /// Create independent directories, isolating duplicate-input rejections.
    pub(crate) fn vmkdir_native<P: AsRef<Path>>(
        &self,
        directories: &[vfsi_core::CreateDirOp<P>],
    ) -> vfsi_core::EachResult<()> {
        use vfsi_core::OpError;
        if directories.is_empty() {
            return Ok(Vec::new());
        }
        let mut paths = Vec::with_capacity(directories.len());
        let mut seen = HashSet::with_capacity(directories.len());
        let mut raw = Vec::with_capacity(directories.len());
        let mut rejected = Vec::new();
        for (index, op) in directories.iter().enumerate() {
            let path = op.path();
            if vfsi_core::path::terminal_dot(path) || !seen.insert(path) {
                rejected.push((
                    index,
                    OpError::not_attempted(std::io::Error::from(std::io::ErrorKind::InvalidInput))
                        .with_context("vmkdir", path),
                ));
            } else {
                paths.push(path);
                raw.push(crate::VfAttrs {
                    file: FileOperand::from_os_path(path),
                    masks: AttrMask::MODE,
                    mode: op.mode(),
                    ..Default::default()
                });
            }
        }
        dispatch_namespace(&paths, "vmkdir", rejected, || {
            self.lock()?.vmkdir_impl(&raw)
        })
    }

    /// Create independent symbolic links in one native vector phase.
    pub(crate) fn vsymlink_native<P: AsRef<Path>, Q: AsRef<Path>>(
        &self,
        pairs: &[(P, Q)],
    ) -> vfsi_core::EachResult<()> {
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        let targets: Vec<_> = pairs.iter().map(|(target, _)| target.as_ref()).collect();
        let links: Vec<_> = pairs.iter().map(|(_, link)| link.as_ref()).collect();
        namespace_results(
            self.lock()?.vsymlink_impl(&targets, &links),
            &links,
            "vsymlink",
        )
    }

    /// Read independent targets without converting Unix path bytes through UTF-8.
    pub(crate) fn vreadlink_native<P: AsRef<Path>>(
        &self,
        paths: &[P],
    ) -> vfsi_core::EachResult<PathBuf> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let paths: Vec<_> = paths.iter().map(AsRef::as_ref).collect();
        namespace_results(self.lock()?.vreadlink_impl(&paths), &paths, "vreadlink").map(|results| {
            results
                .into_iter()
                .map(|result| result.map(crate::backend::bytes_to_path))
                .collect()
        })
    }

    /// Create independent hard links in one native vector phase.
    pub(crate) fn vhardlink_native<P: AsRef<Path>, Q: AsRef<Path>>(
        &self,
        pairs: &[(P, Q)],
    ) -> vfsi_core::EachResult<()> {
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        let sources: Vec<_> = pairs.iter().map(|(source, _)| source.as_ref()).collect();
        let links: Vec<_> = pairs.iter().map(|(_, link)| link.as_ref()).collect();
        namespace_results(
            self.lock()?.vhardlink_impl(&sources, &links),
            &links,
            "vhardlink",
        )
    }
}

impl<F: VectorBackend> FsClient<F> {
    /// Copy independent whole-file pairs, retaining one outcome per input.
    /// Sibling copies may succeed around failures; this operation is not atomic.
    pub(crate) fn vcopy_native<P: AsRef<Path>, Q: AsRef<Path>>(
        &self,
        pairs: &[(P, Q)],
        options: vfsi_core::api::CopyOptions,
    ) -> vfsi_core::EachResult<()> {
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        // Both regular and no-follow copies can create a destination.
        // Reject directory-only endpoints before either path is normalized.
        let mut extents = Vec::with_capacity(pairs.len());
        let mut rejected = Vec::new();
        for (index, (from, to)) in pairs.iter().enumerate() {
            let (from, to) = (from.as_ref(), to.as_ref());
            if vfsi_core::path::requires_directory(from) || vfsi_core::path::requires_directory(to)
            {
                rejected.push((
                    index,
                    vfsi_core::OpError::not_attempted(vfsi_core::internal::errors::from_errno(
                        libc::ENOTDIR,
                    ))
                    .with_context("vcopy", to),
                ));
            } else {
                extents.push(crate::ExtentPair::from_os_paths(from, 0, to, 0, None));
            }
        }
        let paths: Vec<_> = extents.iter().map(|pair| pair.dst_path.as_path()).collect();
        dispatch_namespace(&paths, "vcopy", rejected, || {
            self.lock()?.vcopy_impl(&extents, options)
        })
    }
}

// A rejection of the submitted subgroup must not erase earlier per-input errors.
fn dispatch_namespace(
    paths: &[&Path],
    operation: &'static str,
    rejected: Vec<(usize, vfsi_core::OpError)>,
    dispatch: impl FnOnce() -> vfsi_core::EachResult<()>,
) -> vfsi_core::EachResult<()> {
    if rejected.is_empty() {
        return namespace_results(dispatch(), paths, operation);
    }
    dispatch_namespace_slots(paths, operation, rejected, dispatch)
}

// Retained-directory removal also reports whole-batch rejection per handle.
pub(super) fn dispatch_namespace_slots(
    paths: &[&Path],
    operation: &'static str,
    rejected: Vec<(usize, vfsi_core::OpError)>,
    dispatch: impl FnOnce() -> vfsi_core::EachResult<()>,
) -> vfsi_core::EachResult<()> {
    let results = if paths.is_empty() {
        Vec::new()
    } else {
        let outcomes = dispatch().unwrap_or_else(|cause| {
            vfsi_core::internal::errors::fanout(cause, paths.len())
                .map(|cause| Err(vfsi_core::OpError::not_attempted(cause)))
                .collect()
        });
        namespace_results(Ok(outcomes), paths, operation)?
    };
    Ok(vfsi_core::internal::merge_rejected(
        results.into_iter(),
        rejected,
    ))
}

// COPY can confirm a written prefix. Other namespace and metadata operations
// cannot report byte progress. Preserve validated siblings and caller paths.
pub(super) fn namespace_results<T>(
    result: vfsi_core::EachResult<T>,
    paths: &[&Path],
    operation: &'static str,
) -> vfsi_core::EachResult<T> {
    use vfsi_core::OpError;
    let outcomes = vfsi_core::internal::ownership_slots(Ok(result?), paths.len());
    Ok(outcomes
        .into_iter()
        .zip(paths)
        .map(|(result, path)| {
            result.map_err(|error| {
                let valid_progress = match error.progress() {
                    None => true,
                    Some(vfsi_core::IoProgress::Write { .. }) => operation == "vcopy",
                    Some(_) => false,
                };
                let error = if !valid_progress {
                    OpError::unknown(
                        vfsi_core::internal::errors::invalid_reply(format!(
                            "{operation} cannot report I/O byte progress"
                        )),
                        None,
                    )
                } else {
                    error
                };
                error.with_context(operation, path)
            })
        })
        .collect())
}
