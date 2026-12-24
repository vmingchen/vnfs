//! Metadata, filesystem statistics, and synchronization dispatch.

use super::*;

impl<F: HandleBackend> FsClient<F> {
    // Query capabilities lazily, once per batch. Unsupported backends must
    // never interpret an object token as an empty path or current directory.
    fn object_support(&self) -> impl FnMut() -> IoResult<()> + '_ {
        let mut supported = None;
        move || {
            if supported.is_none() {
                supported = Some(self.capabilities()?.contains(Capabilities::OBJECT_HANDLES));
            }
            if supported == Some(true) {
                Ok(())
            } else {
                Err(std::io::ErrorKind::Unsupported.into())
            }
        }
    }

    /// Synchronize valid independent handles in one backend batch.
    pub(crate) fn vfsync_impl(
        &self,
        files: &[&OpenFile<F>],
        mode: vfsi_core::api::SyncMode,
    ) -> vfsi_core::EachResult<()> {
        self.vfsync_projected_native(files, mode, |file| *file)
    }

    /// Project each input once before locking the backend. Invalid owners and
    /// closed handles retain their own NotAttempted slots.
    #[doc(hidden)]
    pub fn vfsync_projected_native<'a, P>(
        &self,
        files: &'a [P],
        mode: vfsi_core::api::SyncMode,
        project: impl Fn(&'a P) -> &'a OpenFile<F>,
    ) -> vfsi_core::EachResult<()>
    where
        F: 'a,
    {
        use vfsi_core::OpError;
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let mut raw = Vec::with_capacity(files.len());
        let mut projected = Vec::with_capacity(files.len());
        let mut rejected = Vec::new();
        for (index, input) in files.iter().enumerate() {
            let file = project(input);
            match self
                .validate_owner(file, index)
                .and_then(|()| file.raw().cloned())
            {
                Ok(file_raw) => {
                    raw.push(file_raw);
                    projected.push(file);
                }
                Err(error) => {
                    rejected.push((
                        index,
                        OpError::not_attempted(error).with_context("vfsync", &file.path),
                    ));
                }
            }
        }
        let outcomes = if raw.is_empty() {
            Ok(Vec::new())
        } else {
            self.lock()
                .and_then(|mut backend| backend.vfsync_impl(&raw, mode))
        };
        if rejected.is_empty() && outcomes.is_err() {
            return outcomes;
        }
        Ok(vfsi_core::internal::sync_result_slots(
            outcomes,
            raw.len(),
            rejected,
            |index, error| error.with_context("vfsync", &projected[index].path),
        ))
    }

    /// Query filesystems using one native vector of paths and retained handles.
    pub(crate) fn vstatfs_native<P: vfsi_core::AsTarget<OpenFile<F>>>(
        &self,
        targets: &[P],
    ) -> vfsi_core::EachResult<crate::FilesystemStats> {
        self.vstatfs_projected_native(targets, |target| target.as_target())
    }

    /// Adapter projection fused with full-vector ownership preflight.
    #[doc(hidden)]
    pub fn vstatfs_projected_native<'a, P>(
        &self,
        targets: &'a [P],
        project: impl Fn(&'a P) -> vfsi_core::Target<'a, OpenFile<F>>,
    ) -> vfsi_core::EachResult<crate::FilesystemStats>
    where
        F: 'a,
    {
        use vfsi_core::{OpError, Target};
        if targets.is_empty() {
            return Ok(Vec::new());
        }
        let mut output: Vec<Option<vfsi_core::OpResult<crate::FilesystemStats>>> =
            (0..targets.len()).map(|_| None).collect();
        let mut files = Vec::with_capacity(targets.len());
        let mut paths = Vec::with_capacity(targets.len());
        let mut indices = Vec::with_capacity(targets.len());
        let mut check_object = self.object_support();
        for (index, target) in targets.iter().enumerate() {
            let (raw, path) = match project(target) {
                Target::Path(path) => (Ok(FileOperand::from_os_path(path)), path),
                Target::Handle(h) => (
                    check_object().map(|()| FileOperand::Object(h.clone())),
                    Path::new(""),
                ),
                Target::Opened(file) => {
                    let raw = self
                        .validate_owner(file, index)
                        .and_then(|()| file.raw().cloned())
                        .map_err(|error| {
                            vfsi_core::internal::errors::with_context(error, "vstatfs", &file.path)
                        });
                    (raw, file.path.as_path())
                }
            };
            match raw {
                Ok(raw) => {
                    files.push(raw);
                    paths.push(path);
                    indices.push(index);
                }
                Err(error) => output[index] = Some(Err(OpError::not_attempted(error))),
            }
        }
        if !files.is_empty() {
            let result = super::namespace::namespace_results(
                self.lock()?.vstatfs_impl(&files),
                &paths,
                "vstatfs",
            );
            let results = match result {
                Ok(results) => results,
                Err(cause) => vfsi_core::internal::errors::fanout(cause, files.len())
                    .zip(&paths)
                    .map(|(cause, path)| {
                        Err(OpError::not_attempted(cause).with_context("vstatfs", *path))
                    })
                    .collect(),
            };
            for (index, result) in indices.into_iter().zip(results) {
                output[index] = Some(result);
            }
        }
        Ok(output
            .into_iter()
            .map(|slot| slot.expect("every input assigned a statfs outcome"))
            .collect())
    }

    /// Update paths and open objects with one native attribute vector.
    pub(crate) fn vsetattrs_native<P: vfsi_core::AsTarget<OpenFile<F>>>(
        &self,
        updates: &[vfsi_core::SetAttrsOp<P>],
    ) -> vfsi_core::EachResult<()> {
        self.vsetattrs_projected_native(updates, |target| target.as_target())
    }

    /// Project each target once and isolate validation failures before dispatch.
    #[doc(hidden)]
    pub fn vsetattrs_projected_native<'a, P>(
        &self,
        updates: &'a [vfsi_core::SetAttrsOp<P>],
        project: impl Fn(&'a P) -> vfsi_core::Target<'a, OpenFile<F>>,
    ) -> vfsi_core::EachResult<()>
    where
        F: 'a,
    {
        use vfsi_core::{OpError, Target};
        if updates.is_empty() {
            return Ok(Vec::new());
        }
        let mut slots = (0..updates.len()).map(|_| None).collect::<Vec<_>>();
        let mut paths = Vec::with_capacity(updates.len());
        let mut attrs = Vec::with_capacity(updates.len());
        let mut indices = Vec::with_capacity(updates.len());
        let mut check_object = self.object_support();
        for (index, op) in updates.iter().enumerate() {
            let target = project(op.target());
            let path = match target {
                Target::Path(path) => path,
                Target::Handle(_) => Path::new(""),
                Target::Opened(file) => file.path.as_path(),
            };
            let raw = (|| {
                vfsi_core::internal::validate_setattrs(op)?;
                Ok(match target {
                    Target::Path(path) => Target::Path(path),
                    Target::Handle(h) => {
                        check_object()?;
                        Target::Handle(h)
                    }
                    Target::Opened(file) => {
                        self.validate_owner(file, index)?;
                        Target::Opened(file.raw()?)
                    }
                })
            })();
            match raw {
                Ok(raw) => {
                    indices.push(index);
                    paths.push(path);
                    attrs.push(op.with_target(raw));
                }
                Err(cause) => {
                    slots[index] = Some(Err(
                        OpError::not_attempted(cause).with_context("vsetattrs", path)
                    ))
                }
            }
        }
        if !attrs.is_empty() {
            let mut backend = self.lock()?;
            let mut start = 0;
            while start < attrs.len() {
                let follow = attrs[start].follow_final_symlink();
                let count = attrs[start..]
                    .iter()
                    .take_while(|op| op.follow_final_symlink() == follow)
                    .count();
                let result = super::namespace::namespace_results(
                    backend.vsetattrs_impl(&attrs[start..start + count]),
                    &paths[start..start + count],
                    "vsetattrs",
                );
                let results = match result {
                    Ok(results) => results,
                    Err(cause) => vfsi_core::internal::errors::fanout(cause, count)
                        .enumerate()
                        .map(|(offset, cause)| {
                            Err(OpError::not_attempted(cause)
                                .with_context("vsetattrs", paths[start + offset]))
                        })
                        .collect(),
                };
                for (&index, result) in indices[start..start + count].iter().zip(results) {
                    slots[index] = Some(result);
                }
                start += count;
            }
        }
        Ok(slots
            .into_iter()
            .map(|slot| slot.expect("all attribute inputs assigned"))
            .collect())
    }
}

impl<F: VectorBackend> FsClient<F> {
    pub(crate) fn strict_child_metadata(
        &self,
        parent: &Path,
        name: &std::ffi::OsStr,
        fields: AttrMask,
    ) -> IoResult<Option<Attrs>> {
        if Path::new(name).file_name() != Some(name) {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        self.lock()?
            .strict_child_attrs_impl(parent, name, fields | AttrMask::MODE)
            .map(|attrs| attrs.map(vfsi_core::metadata_from_attrs))
    }

    /// Vector metadata query with explicit fields and final-symlink handling.
    /// Ancestor symlinks follow the backend's normal namespace semantics.
    #[doc(hidden)]
    pub fn vgetattrs_native<P: vfsi_core::AsTarget<OpenFile<F>>>(
        &self,
        targets: &[P],
        fields: AttrMask,
        follow: bool,
    ) -> vfsi_core::EachResult<Attrs> {
        self.vgetattrs_projected_native(targets, fields, follow, |target| target.as_target())
    }

    /// Adapter projection fused with ownership preflight and metadata dispatch.
    #[doc(hidden)]
    pub fn vgetattrs_projected_native<'a, P>(
        &self,
        targets: &'a [P],
        fields: AttrMask,
        follow: bool,
        project: impl Fn(&'a P) -> vfsi_core::Target<'a, OpenFile<F>>,
    ) -> vfsi_core::EachResult<Attrs>
    where
        F: 'a,
    {
        use vfsi_core::{OpError, Target};
        let mut output: Vec<Option<vfsi_core::OpResult<Attrs>>> =
            (0..targets.len()).map(|_| None).collect();
        if targets.is_empty() {
            return Ok(Vec::new());
        }
        let mut attrs = Vec::with_capacity(targets.len());
        let mut paths = Vec::with_capacity(targets.len());
        let mut policies = Vec::with_capacity(targets.len());
        let mut indices = Vec::with_capacity(targets.len());
        let mut check_object = self.object_support();
        for (index, target) in targets.iter().enumerate() {
            let (raw, path, policy) = match project(target) {
                Target::Path(path) => (Ok(FileOperand::from_os_path(path)), path, follow),
                Target::Handle(h) => (
                    check_object().map(|()| FileOperand::Object(h.clone())),
                    Path::new(""),
                    true,
                ),
                Target::Opened(file) => (
                    self.validate_owner(file, index)
                        .and_then(|()| file.raw().cloned())
                        .map_err(|error| {
                            vfsi_core::internal::errors::with_context(
                                error,
                                "vgetattrs",
                                &file.path,
                            )
                        }),
                    file.path.as_path(),
                    true,
                ),
            };
            match raw {
                Ok(file) => {
                    indices.push(index);
                    paths.push(path);
                    policies.push(policy);
                    attrs.push(crate::VfAttrs {
                        file,
                        masks: fields | AttrMask::MODE,
                        ..Default::default()
                    });
                }
                Err(error) => output[index] = Some(Err(OpError::not_attempted(error))),
            }
        }
        let mut statuses = Vec::with_capacity(attrs.len());
        if !attrs.is_empty() {
            let mut backend = self.lock()?;
            let mut start = 0;
            while start < attrs.len() {
                let end = start
                    + policies[start..]
                        .iter()
                        .take_while(|policy| **policy == policies[start])
                        .count();
                let result = if policies[start] {
                    backend.vgetattrs_impl(&mut attrs[start..end])
                } else {
                    backend.vgetattrs_nofollow_impl(&mut attrs[start..end])
                };
                let result =
                    super::namespace::namespace_results(result, &paths[start..end], "vgetattrs");
                let results = match result {
                    Ok(results) => results,
                    Err(cause) => vfsi_core::internal::errors::fanout(cause, end - start)
                        .zip(&paths[start..end])
                        .map(|(cause, path)| {
                            Err(OpError::not_attempted(cause).with_context("vgetattrs", *path))
                        })
                        .collect(),
                };
                statuses.extend(results);
                start = end;
            }
        }
        for ((index, attr), status) in indices.into_iter().zip(attrs).zip(statuses) {
            output[index] = Some(status.and_then(|()| {
                // The lookup already returned the resolved type, including after
                // following a symlink. No separate metadata probe is needed.
                vfsi_core::internal::validate_attr_path(&attr).map_err(|cause| {
                    OpError::failed(cause, None)
                        .with_context("vgetattrs", attr.file.path().expect("rejected path"))
                })?;
                Ok(vfsi_core::metadata_from_attrs(attr))
            }));
        }
        Ok(output
            .into_iter()
            .map(|slot| slot.expect("every metadata input assigned"))
            .collect())
    }
}
