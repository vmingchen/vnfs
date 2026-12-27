//! Vector dispatch and per-input mapping across backend route cohorts.

use super::*;
use crate::ScalarExt;
use vfsi_core::FsObjHandle;

// Project caller-owned operands once before routing. Fallback and error
// reporting must use the same names as the initial resolution.
fn pair_paths<P: AsRef<Path>, Q: AsRef<Path>>(pairs: &[(P, Q)]) -> Vec<(&Path, &Path)> {
    pairs
        .iter()
        .map(|(from, to)| (from.as_ref(), to.as_ref()))
        .collect()
}

struct RoutedObject {
    owner: Arc<()>,
    route: Route,
    inner: FsObjHandle,
}

impl Auto {
    fn routed_object<'a>(&self, handle: &'a FsObjHandle) -> IoResult<&'a RoutedObject> {
        let object = handle
            .backend_ref::<RoutedObject>()
            .filter(|object| Arc::ptr_eq(&object.owner, &self.owner))
            .ok_or(std::io::ErrorKind::InvalidInput)?;
        object.route.check_credentials(Path::new(""))?;
        Ok(object)
    }

    pub(crate) fn capture_objects(
        &self,
        inputs: &[impl vfsi_core::AsTarget<AutoFile>],
    ) -> vfsi_core::EachResult<FsObjHandle> {
        self.query_targets(
            inputs,
            "vobject_handles",
            |batch| self.mounted.vobject_handles_each(batch),
            |client, batch| client.vobject_handles_each(batch),
            |inner, route| {
                FsObjHandle::from_backend(RoutedObject {
                    owner: self.owner.clone(),
                    route: route.clone(),
                    inner,
                })
            },
        )
    }

    pub(crate) fn reopen_objects(
        &self,
        handles: &[FsObjHandle],
        options: vfsi_core::api::OpenOptions,
    ) -> vfsi_core::EachResult<AutoFile> {
        if handles.is_empty() {
            return Ok(Vec::new());
        }
        vfsi_core::internal::reopen_flags(options)?;
        let mut output = Vec::with_capacity(handles.len());
        let mut objects = handles.iter().map(|h| self.routed_object(h)).peekable();
        while let Some(result) = objects.next() {
            let first = match result {
                Ok(o) => o,
                Err(error) => {
                    output.push(Err(vfsi_core::OpError::not_attempted(error)));
                    continue;
                }
            };
            let mut batch = vec![first.inner.clone()];
            while let Some(Ok(next)) =
                objects.next_if(|r| r.as_ref().is_ok_and(|o| first.route.same_backend(&o.route)))
            {
                batch.push(next.inner.clone());
            }
            macro_rules! route {
                ($client:expr,$variant:ident) => {
                    route_results(
                        $client.vopen_handles_each_with(&batch, options),
                        batch.len(),
                    )
                    .into_iter()
                    .map(|r| {
                        r.map(|file| {
                            AutoFile::new(
                                PathBuf::new(),
                                first.route.clone(),
                                AutoFileInner::$variant(file),
                                &self.owner,
                            )
                        })
                    })
                };
            }
            match &first.route {
                Route::Posix => output.extend(route!(self.mounted, Posix)),
                Route::Nfs(c) => output.extend(route!(c.client, Nfs)),
            }
        }
        Ok(output)
    }

    pub(crate) fn limits_impl(&self) -> ResourceLimits {
        self.limits
    }
    /// Drain Drop cleanup on mounted and already-connected NFS backends.
    /// Each connected backend is drained once, including aliases and live
    /// handles retained after their mount disappears. This also retires cached
    /// sessions for removed mounts and may wait for their teardown RPCs.
    /// No new connections are created; failed targets retain cleanup ownership.
    pub fn drain_cleanup(&self) -> IoResult<()> {
        self.drain_cleanup_with_mounts(|| routing::read_mount_table(false, false))
    }

    pub(super) fn drain_cleanup_with_mounts(
        &self,
        snapshot: impl FnOnce() -> IoResult<MountTable>,
    ) -> IoResult<()> {
        let (routes, obsolete) = {
            let active = self
                .connections
                .lock()
                .map_err(|_| io::Error::from_raw_os_error(libc::EIO))?;
            // Capture the table under the publication lock. A stale snapshot
            // must not choose a route created by a newer mount observation.
            let obsolete: Vec<_> = snapshot()
                .ok()
                .into_iter()
                .flat_map(|mounts| {
                    let eligible: HashSet<_> = mounts.eligible.into_iter().collect();
                    active
                        .values()
                        .filter(move |route| !eligible.contains(&route.spec))
                        .cloned()
                })
                .collect();
            let mut retired = self
                .retired_connections
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            retired.retain(|route| route.strong_count() > 0);
            let routes: Vec<_> = active
                .values()
                .cloned()
                .chain(retired.iter().filter_map(Weak::upgrade))
                .collect();
            (routes, obsolete)
        };
        let mut seen = HashSet::new();
        let mut drained = HashSet::new();
        let mut result = self.mounted.drain_cleanup();
        for route in &routes {
            let identity = Arc::as_ptr(&route.identity);
            if !seen.insert(identity) {
                continue;
            }
            match route.client.drain_cleanup() {
                Ok(()) => {
                    drained.insert(identity);
                }
                Err(error) if result.is_ok() => result = Err(error),
                Err(_) => {}
            }
        }
        if !obsolete.is_empty() {
            let mut active = self
                .connections
                .lock()
                .map_err(|_| io::Error::from_raw_os_error(libc::EIO))?;
            let retired: Vec<_> = obsolete
                .iter()
                .filter_map(|route| {
                    let id = route.spec.id;
                    if drained.contains(&Arc::as_ptr(&route.identity))
                        && active
                            .get(&id)
                            .is_some_and(|current| Arc::ptr_eq(route, current))
                    {
                        active.remove(&id)
                    } else {
                        None
                    }
                })
                .collect();
            self.track_retired_connections(&retired);
            // Both snapshots still retain their owners. Their eventual
            // teardown must run after releasing the route cache lock.
            drop(active);
            drop(retired);
        }
        result
    }

    pub(crate) fn vopen_dirs_impl<P: AsRef<Path>>(
        &self,
        paths: &[P],
    ) -> vfsi_core::EachResult<AutoDir> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let paths: Vec<_> = paths.iter().map(AsRef::as_ref).collect();
        let mounts = self.routing_mounts(true);
        let resolved: Vec<_> = paths
            .iter()
            .map(|path| self.resolve_tree(path, &mounts))
            .collect();
        self.vopen_dirs_resolved(&paths, &resolved)
    }

    pub(super) fn vopen_dirs_resolved(
        &self,
        paths: &[&Path],
        resolved: &[Resolved],
    ) -> vfsi_core::EachResult<AutoDir> {
        let mut output = Vec::with_capacity(paths.len());
        let mut start = 0;
        while start < paths.len() {
            let end = cohort_end(resolved, start);
            let batch: Vec<_> = resolved[start..end].iter().map(|r| &r.path).collect();
            let result = match &resolved[start].route {
                Route::Posix => self.mounted.vopen_dirs_each(&batch).map(|dirs| {
                    dirs.into_iter()
                        .map(|result| result.map(AutoDirInner::Posix))
                        .collect()
                }),
                Route::Nfs(connection) => connection.client.vopen_dirs_each(&batch).map(|dirs| {
                    dirs.into_iter()
                        .map(|result| result.map(AutoDirInner::Nfs))
                        .collect()
                }),
            };
            for (index, result) in (start..end).zip(route_results(result, end - start)) {
                output.push(
                    result
                        .map(|inner| AutoDir {
                            path: paths[index].to_owned(),
                            route: resolved[index].route.clone(),
                            inner,
                            owner: Arc::clone(&self.owner),
                        })
                        .map_err(|error| error.with_context("vopen_dirs", paths[index])),
                );
            }
            start = end;
        }
        Ok(output)
    }

    pub(crate) fn vempty_trees_impl(
        &self,
        dirs: &[&AutoDir],
        options: crate::RemoveOptions,
    ) -> vfsi_core::EachResult<()> {
        use vfsi_core::OpError;
        if dirs.is_empty() {
            return Ok(Vec::new());
        }
        let mut slots: Vec<_> = (0..dirs.len()).map(|_| None).collect();
        for (index, dir) in dirs.iter().enumerate() {
            let cause = if !Arc::ptr_eq(&self.owner, &dir.owner) || dir.is_closed() {
                Some(vfsi_core::internal::errors::with_context(
                    std::io::Error::from_raw_os_error(libc::EBADF),
                    "vempty_trees",
                    &dir.path,
                ))
            } else {
                dir.route.check_credentials(&dir.path).err()
            };
            if let Some(cause) = cause {
                slots[index] = Some(Err(OpError::not_attempted(cause)));
            }
        }
        let mut start = 0;
        for cohort in dirs.chunk_by(|left, right| left.route.same_backend(&right.route)) {
            let end = start + cohort.len();
            let indices: Vec<_> = (start..end)
                .filter(|&index| slots[index].is_none())
                .collect();
            macro_rules! batch {
                ($variant:ident) => {
                    indices
                        .iter()
                        .map(|&index| match &dirs[index].inner {
                            AutoDirInner::$variant(inner) => inner,
                            _ => unreachable!("retained directory route"),
                        })
                        .collect::<Vec<_>>()
                };
            }
            let result = if indices.is_empty() {
                Ok(Vec::new())
            } else {
                match &cohort[0].route {
                    Route::Posix => self.mounted.vempty_open_dirs_each(&batch!(Posix), options),
                    Route::Nfs(connection) => connection
                        .client
                        .vempty_open_dirs_each(&batch!(Nfs), options),
                }
            };
            for (index, result) in indices
                .iter()
                .copied()
                .zip(route_results(result, indices.len()))
            {
                slots[index] = Some(
                    result.map_err(|error| error.with_context("vempty_trees", &dirs[index].path)),
                );
            }
            start = end;
        }
        Ok(slots.into_iter().map(Option::unwrap).collect())
    }

    /// Common routed capabilities. Server-copy acceleration is route-specific
    /// and is not advertised as a guarantee for the whole namespace.
    pub(crate) fn capabilities_impl(&self) -> IoResult<crate::Capabilities> {
        self.mounted.capabilities().map(|caps| {
            caps & !(crate::Capabilities::RENAME_NOREPLACE | crate::Capabilities::RENAME_EXCHANGE)
        })
    }

    /// Keep target text unchanged and let the kernel interpret it in the
    /// mounted namespace, matching the scalar symlink operation.
    pub(crate) fn vsymlink_impl<P: AsRef<Path>, Q: AsRef<Path>>(
        &self,
        pairs: &[(P, Q)],
    ) -> vfsi_core::EachResult<()> {
        self.mounted.vsymlink_each(pairs)
    }

    /// Read link text through the mounted namespace without following links.
    pub(crate) fn vreadlink_impl<P: AsRef<Path>>(
        &self,
        paths: &[P],
    ) -> vfsi_core::EachResult<std::path::PathBuf> {
        self.mounted.vread_link_each(paths)
    }

    /// Batch same-backend hard links. Cross-route requests retain their own
    /// EXDEV rejection while other route cohorts still execute.
    pub(crate) fn vhardlink_impl<P: AsRef<Path>, Q: AsRef<Path>>(
        &self,
        pairs: &[(P, Q)],
    ) -> vfsi_core::EachResult<()> {
        use vfsi_core::OpError;
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        let pairs = pair_paths(pairs);
        let mounts = self.routing_mounts(false);
        let (sources, links): (Vec<_>, Vec<_>) = pairs
            .iter()
            .map(|(source, link)| self.resolve_entry_pair(source, link, &mounts))
            .unzip();
        let mut output = Vec::with_capacity(pairs.len());
        let mut start = 0;
        while start < pairs.len() {
            let end = cohort_end(&sources, start);
            let same_route = |index: usize| sources[index].route.same_backend(&links[index].route);
            let batch: Vec<_> = (start..end)
                .filter(|&index| same_route(index))
                .map(|index| (sources[index].path.as_path(), links[index].path.as_path()))
                .collect();
            let result = if batch.is_empty() {
                Ok(Vec::new())
            } else {
                match &sources[start].route {
                    Route::Posix => self.mounted.vhard_link_each(&batch),
                    Route::Nfs(connection) => connection.client.vhard_link_each(&batch),
                }
            };
            let mut outcomes = route_results(result, batch.len()).into_iter();
            for (index, (_, link)) in pairs.iter().enumerate().take(end).skip(start) {
                let result = if same_route(index) {
                    outcomes.next().expect("validated hard-link route count")
                } else {
                    Err(OpError::not_attempted(std::io::Error::from_raw_os_error(
                        libc::EXDEV,
                    )))
                };
                output.push(result.map_err(|error| error.with_context("vhardlink", *link)));
            }
            start = end;
        }
        Ok(output)
    }

    pub(crate) fn vstatfs_impl<P: vfsi_core::AsTarget<AutoFile>>(
        &self,
        inputs: &[P],
    ) -> vfsi_core::EachResult<crate::FilesystemStats> {
        self.query_targets(
            inputs,
            "vstatfs",
            |batch| self.mounted.vfilesystem_stats_each(batch),
            |client, batch| client.vfilesystem_stats_each(batch),
            |v, _| v,
        )
    }

    /// Update route-coherent batches of paths and open objects.
    pub(crate) fn vsetattrs_impl<P: vfsi_core::AsTarget<AutoFile>>(
        &self,
        updates: &[crate::SetAttrsOp<P>],
    ) -> vfsi_core::EachResult<()> {
        use vfsi_core::{OpError, Target};
        if updates.is_empty() {
            return Ok(Vec::new());
        }
        let mut mounts = None;
        let mut slots = (0..updates.len()).map(|_| None).collect::<Vec<_>>();
        let mut resolved = Vec::with_capacity(updates.len());
        let mut admitted = Vec::with_capacity(updates.len());
        for (index, op) in updates.iter().enumerate() {
            let mut target = op.target().as_target();
            let valid = (|| {
                if let Target::Opened(file) = target {
                    self.check_owner(file, index)?;
                    if file.is_closed() {
                        return Err(std::io::Error::from_raw_os_error(libc::EBADF));
                    }
                }
                vfsi_core::internal::validate_setattrs(op).map(|_| ())
            })();
            if let Err(cause) = valid {
                let path = match target {
                    Target::Path(path) => path,
                    Target::Opened(file) => file.path.as_path(),
                    Target::Handle(_) => Path::new(""),
                };
                slots[index] = Some(Err(
                    OpError::not_attempted(cause).with_context("vsetattrs", path)
                ));
                continue;
            }
            let route = match target {
                Target::Handle(handle) => match self.routed_object(handle) {
                    Ok(object) => {
                        target = Target::Handle(&object.inner);
                        Resolved {
                            route: object.route.clone(),
                            path: PathBuf::new(),
                        }
                    }
                    Err(error) => {
                        slots[index] = Some(Err(OpError::not_attempted(error)));
                        continue;
                    }
                },
                Target::Path(path) => self.resolve(
                    path,
                    mounts.get_or_insert_with(|| self.routing_mounts(false)),
                ),
                Target::Opened(file) => Resolved {
                    route: file.route.clone(),
                    path: file.path.clone(),
                },
            };
            resolved.push(route);
            admitted.push((index, op.with_target(target)));
        }
        let mut start = 0;
        while start < admitted.len() {
            let end = cohort_end(&resolved, start);
            macro_rules! batch {
                ($variant:ident) => {{
                    (start..end)
                        .map(|index| {
                            let op = &admitted[index].1;
                            let target = match *op.target() {
                                Target::Path(_) => Target::Path(resolved[index].path.as_path()),
                                Target::Handle(h) => Target::Handle(h),
                                Target::Opened(file) => match &file.inner {
                                    AutoFileInner::$variant(inner) => Target::Opened(inner),
                                    _ => unreachable!("validated route"),
                                },
                            };
                            op.with_target(target)
                        })
                        .collect::<Vec<_>>()
                }};
            }
            let result = match &resolved[start].route {
                Route::Posix => self.mounted.vset_attrs_ops_each(&batch!(Posix)),
                Route::Nfs(connection) => connection.client.vset_attrs_ops_each(&batch!(Nfs)),
            };
            for ((index, op), result) in admitted[start..end]
                .iter()
                .zip(route_results(result, end - start))
            {
                let path = match *op.target() {
                    Target::Path(path) => path,
                    Target::Opened(file) => file.path.as_path(),
                    Target::Handle(_) => Path::new(""),
                };
                slots[*index] = Some(result.map_err(|error| error.with_context("vsetattrs", path)));
            }
            start = end;
        }
        Ok(slots
            .into_iter()
            .map(|slot| slot.expect("all routed attribute inputs assigned"))
            .collect())
    }

    pub(crate) fn strict_child_attrs_impl(
        &self,
        parent: &Path,
        name: &std::ffi::OsStr,
        fields: vfsi_core::api::Attributes,
    ) -> Option<IoResult<crate::Attrs>> {
        let resolved = self.resolve_directory_page(parent, &self.routing_mounts(true), None);
        match resolved.route {
            Route::Posix => self
                .mounted
                .strict_child_attrs(&resolved.path, name, fields),
            Route::Nfs(connection) => {
                connection
                    .client
                    .strict_child_attrs(&resolved.path, name, fields)
            }
        }
    }

    pub(crate) fn vgetattrs_impl<P: vfsi_core::AsTarget<AutoFile>>(
        &self,
        inputs: &[P],
        options: crate::AttrsOptions,
    ) -> vfsi_core::EachResult<crate::Attrs> {
        self.query_targets(
            inputs,
            "vgetattrs",
            |batch| self.mounted.vattrs_each(batch, options),
            |client, batch| client.vattrs_each(batch, options),
            |v, _| v,
        )
    }

    // Validate handles once and restore the original slot order after
    // querying each consecutive group on its own backend.
    fn query_targets<P: vfsi_core::AsTarget<AutoFile>, T>(
        &self,
        inputs: &[P],
        operation: &'static str,
        local: impl Fn(&[vfsi_core::Target<'_, OpenFile<PosixBackend>>]) -> vfsi_core::EachResult<T>,
        direct: impl Fn(&NfsClient, &[vfsi_core::Target<'_, NfsFile>]) -> vfsi_core::EachResult<T>,
        wrap: impl Fn(T, &Route) -> T,
    ) -> vfsi_core::EachResult<T> {
        use vfsi_core::{OpError, Target};
        let mut output: Vec<Option<vfsi_core::OpResult<T>>> =
            (0..inputs.len()).map(|_| None).collect();
        if inputs.is_empty() {
            return Ok(Vec::new());
        }
        let mut mounts = None;
        let mut targets = Vec::with_capacity(inputs.len());
        let mut resolved = Vec::with_capacity(inputs.len());
        let mut indices = Vec::with_capacity(inputs.len());
        for (index, input) in inputs.iter().enumerate() {
            let mut target = input.as_target();
            let route = match target {
                Target::Handle(handle) => match self.routed_object(handle) {
                    Ok(object) => {
                        target = Target::Handle(&object.inner);
                        Resolved {
                            route: object.route.clone(),
                            path: PathBuf::new(),
                        }
                    }
                    Err(error) => {
                        output[index] = Some(Err(OpError::not_attempted(error)));
                        continue;
                    }
                },
                Target::Path(path) => self.resolve(
                    path,
                    mounts.get_or_insert_with(|| self.routing_mounts(false)),
                ),
                Target::Opened(file) => {
                    let valid = self.check_owner(file, index).and_then(|()| {
                        if file.is_closed() {
                            Err(std::io::Error::from_raw_os_error(libc::EBADF))
                        } else {
                            Ok(())
                        }
                    });
                    if let Err(error) = valid {
                        output[index] = Some(Err(
                            OpError::not_attempted(error).with_context(operation, &file.path)
                        ));
                        continue;
                    }
                    Resolved {
                        route: file.route.clone(),
                        // Handle requests borrow the original file for dispatch and errors.
                        path: PathBuf::new(),
                    }
                }
            };
            indices.push(index);
            targets.push(target);
            resolved.push(route);
        }
        let mut start = 0;
        while start < targets.len() {
            let end = cohort_end(&resolved, start);
            macro_rules! batch {
                ($variant:ident) => {{
                    (start..end)
                        .map(|index| match targets[index] {
                            Target::Path(_) => Target::Path(resolved[index].path.as_path()),
                            Target::Handle(h) => Target::Handle(h),
                            Target::Opened(file) => match &file.inner {
                                AutoFileInner::$variant(inner) => Target::Opened(inner),
                                _ => unreachable!("validated route"),
                            },
                        })
                        .collect::<Vec<_>>()
                }};
            }
            let result = match &resolved[start].route {
                Route::Posix => local(&batch!(Posix)),
                Route::Nfs(connection) => direct(&connection.client, &batch!(Nfs)),
            };
            let results = match result {
                Ok(results) if results.len() == end - start => results,
                Ok(_) => (start..end)
                    .map(|_| {
                        Err(OpError::unknown(
                            vfsi_core::internal::errors::invalid_reply(
                                "invalid routed metadata outcome count",
                            ),
                            None,
                        ))
                    })
                    .collect(),
                Err(error) => vfsi_core::internal::errors::fanout(error, end - start)
                    .map(|error| Err(OpError::not_attempted(error)))
                    .collect(),
            };
            for (local, result) in results.into_iter().enumerate() {
                let index = start + local;
                output[indices[index]] = Some(
                    result
                        .map(|v| wrap(v, &resolved[index].route))
                        .map_err(|error| {
                            let path = match targets[index] {
                                Target::Path(path) => path,
                                Target::Opened(file) => file.path.as_path(),
                                Target::Handle(_) => Path::new(""),
                            };
                            error.with_context(operation, path)
                        }),
                );
            }
            start = end;
        }
        Ok(output
            .into_iter()
            .map(|slot| slot.expect("every routed metadata input assigned"))
            .collect())
    }
    pub(crate) fn vfsync_impl(
        &self,
        files: &[&AutoFile],
        mode: crate::SyncMode,
    ) -> vfsi_core::EachResult<()> {
        use vfsi_core::OpError;
        let mut output: Vec<_> = files
            .iter()
            .enumerate()
            .map(|(index, file)| {
                self.check_owner(file, index)
                    .and_then(|()| {
                        if file.is_closed() {
                            Err(std::io::Error::from_raw_os_error(libc::EBADF))
                        } else {
                            Ok(())
                        }
                    })
                    .err()
                    .map(|error| {
                        Err(OpError::not_attempted(error).with_context("vfsync", &file.path))
                    })
            })
            .collect();
        let mut start = 0;
        while start < files.len() {
            let route = &files[start].route;
            let mut end = start + 1;
            while end < files.len() && route.same_backend(&files[end].route) {
                end += 1;
            }
            macro_rules! batch {
                ($variant:ident) => {{
                    files[start..end]
                        .iter()
                        .enumerate()
                        .filter(|(index, _)| output[start + index].is_none())
                        .map(|(_, file)| match &file.inner {
                            AutoFileInner::$variant(inner) => inner,
                            _ => unreachable!("validated route"),
                        })
                        .collect::<Vec<_>>()
                }};
            }
            let result = match route {
                Route::Posix => {
                    let batch = batch!(Posix);
                    self.mounted.vfsync_each(&batch, mode)
                }
                Route::Nfs(connection) => {
                    let batch = batch!(Nfs);
                    connection.client.vfsync_each(&batch, mode)
                }
            };
            let count = output[start..end]
                .iter()
                .filter(|slot| slot.is_none())
                .count();
            let mut result = route_results(result, count).into_iter();
            for (index, slot) in output[start..end].iter_mut().enumerate() {
                if slot.is_none() {
                    *slot = Some(
                        result
                            .next()
                            .expect("validated synchronization count")
                            .map_err(|error| {
                                error.with_context("vfsync", &files[start + index].path)
                            }),
                    );
                }
            }
            start = end;
        }
        Ok(output
            .into_iter()
            .map(|slot| slot.expect("every routed sync input assigned"))
            .collect())
    }

    pub(crate) fn vmkdir_impl<P: AsRef<Path>>(
        &self,
        paths: &[crate::CreateDirOp<P>],
    ) -> vfsi_core::EachResult<()> {
        use vfsi_core::OpError;
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let operands: Vec<_> = paths.iter().map(crate::CreateDirOp::path).collect();
        let mut seen = std::collections::HashSet::with_capacity(paths.len());
        let mut slots = (0..paths.len()).map(|_| None).collect::<Vec<_>>();
        for (index, &path) in operands.iter().enumerate() {
            if vfsi_core::path::terminal_dot(path) || !seen.insert(path) {
                slots[index] = Some(Err(OpError::not_attempted(std::io::Error::from(
                    std::io::ErrorKind::InvalidInput,
                ))
                .with_context("vmkdir", path)));
            }
        }
        let mounts = self.routing_mounts(true);
        let resolved: Vec<_> = operands
            .iter()
            .map(|path| self.resolve(path, &mounts))
            .collect();
        let mut start = 0;
        while start < paths.len() {
            let end = cohort_end(&resolved, start);
            let batch: Vec<_> = (start..end)
                .filter(|&index| slots[index].is_none())
                .map(|index| {
                    crate::CreateDirOp::new(resolved[index].path.as_path(), paths[index].mode())
                })
                .collect();
            let result = if batch.is_empty() {
                Ok(Vec::new())
            } else {
                match &resolved[start].route {
                    Route::Posix => self.mounted.vmkdir_ops_each(&batch),
                    Route::Nfs(connection) => connection.client.vmkdir_ops_each(&batch),
                }
            };
            let mut outcomes = route_results(result, batch.len()).into_iter();
            for (offset, slot) in slots[start..end].iter_mut().enumerate() {
                if slot.is_none() {
                    *slot = Some(
                        outcomes
                            .next()
                            .expect("validated directory route count")
                            .map_err(|error| {
                                error.with_context("vmkdir", operands[start + offset])
                            }),
                    );
                }
            }
            start = end;
        }
        Ok(slots
            .into_iter()
            .map(|slot| slot.expect("all mounted directory inputs assigned"))
            .collect())
    }

    pub(crate) fn vremove_impl<P: AsRef<Path>>(
        &self,
        paths: &[P],
        mode: vfsi_core::api::RemoveMode,
        options: crate::RemoveOptions,
    ) -> vfsi_core::EachResult<()> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let paths: Vec<_> = paths.iter().map(AsRef::as_ref).collect();
        let mounts = self.routing_mounts(true);
        let resolved: Vec<_> = paths
            .iter()
            .map(|path| {
                if mode != vfsi_core::api::RemoveMode::Contents
                    && (vfsi_core::path::requires_directory(path)
                        || self.host_path(path).as_deref() == Some(self.root.as_path()))
                {
                    // The Auto root may sit below the backend export root.
                    // Preserve local namespace admission on this operand.
                    Resolved::posix(path)
                } else if matches!(
                    mode,
                    vfsi_core::api::RemoveMode::Entry
                        | vfsi_core::api::RemoveMode::File
                        | vfsi_core::api::RemoveMode::Directory
                ) {
                    self.resolve(path, &mounts)
                } else {
                    self.resolve_tree(path, &mounts)
                }
            })
            .collect();
        let mut output = Vec::with_capacity(paths.len());
        let mut start = 0;
        while start < paths.len() {
            let end = cohort_end(&resolved, start);
            let batch: Vec<_> = resolved[start..end]
                .iter()
                .map(|route| route.path.as_path())
                .collect();
            let result = match &resolved[start].route {
                Route::Posix => self.mounted.vremove_impl(&batch, mode, options),
                Route::Nfs(connection) => connection.client.vremove_impl(&batch, mode, options),
            };
            output.extend(
                route_results(result, batch.len())
                    .into_iter()
                    .zip(&paths[start..end])
                    .map(|(result, path)| {
                        result.map_err(|error| error.with_context("vremove", path))
                    }),
            );
            start = end;
        }
        Ok(output)
    }

    pub(crate) fn vcopy_impl<P: AsRef<Path>, Q: AsRef<Path>>(
        &self,
        pairs: &[(P, Q)],
        options: vfsi_core::api::CopyOptions,
    ) -> vfsi_core::EachResult<()> {
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        let pairs = pair_paths(pairs);
        let mounts = self.routing_mounts(false);
        let mut sources: Vec<_> = pairs
            .iter()
            .map(|(from, _)| {
                if options.follow_source_symlinks() {
                    self.resolve(from, &mounts)
                } else {
                    self.resolve_entry(from, &mounts)
                }
            })
            .collect();
        let mut targets: Vec<_> = pairs
            .iter()
            .map(|(_, to)| self.resolve(to, &mounts))
            .collect();
        let mut slots = (0..pairs.len()).map(|_| None).collect::<Vec<_>>();
        for (index, (source, target)) in sources.iter_mut().zip(&mut targets).enumerate() {
            if source.route.same_backend(&target.route)
                || (options.follow_source_symlinks()
                    && matches!(
                        (&source.route, &target.route),
                        (Route::Nfs(_), Route::Nfs(_))
                    ))
            {
                continue;
            }
            let (from, to) = pairs[index];
            // Keep both operands under kernel resolution when the mounted
            // spelling still addresses the same eligible backend.
            let mounted_pair = if options.follow_source_symlinks() {
                self.mounted_regular_copy_pair(from, to, &mounts, &source.route, &target.route)
            } else {
                match (&source.route, &target.route) {
                    (other @ Route::Nfs(_), Route::Posix) => {
                        // A symlink-preserving copy cannot replace an existing
                        // link. Decide from the destination entry's mount, without
                        // dispatching a copy that could reclassify the source.
                        if self
                            .mounted
                            .attrs_nofollow(from)
                            .is_ok_and(|attrs| attrs.is_symlink())
                            && self
                                .mounted
                                .attrs_nofollow(to)
                                .is_ok_and(|attrs| attrs.is_symlink())
                        {
                            if self.mounted_path_on_route(to, false, &mounts, other) {
                                slots[index] = Some(Err(vfsi_core::OpError::not_attempted(
                                    std::io::Error::from_raw_os_error(libc::EEXIST),
                                )
                                .with_context("vcopy", to)));
                                continue;
                            }
                            false
                        } else {
                            self.mounted_path_on_route(to, true, &mounts, other)
                        }
                    }
                    (Route::Posix, other @ Route::Nfs(_)) => {
                        self.mounted_path_on_route(from, false, &mounts, other)
                    }
                    _ => false,
                }
            };
            if mounted_pair {
                *source = Resolved::posix(from);
                *target = Resolved::posix(to);
            } else {
                slots[index] = Some(Err(vfsi_core::OpError::not_attempted(
                    std::io::Error::from(std::io::ErrorKind::Unsupported),
                )
                .with_context("vcopy", to)));
            }
        }
        dispatch_pairs(
            &sources,
            &targets,
            slots,
            |route, target, batch| match (route, target) {
                (Route::Nfs(src), Route::Nfs(dst)) if !route.same_backend(target) => Ok(batch
                    .iter()
                    .map(|(from, to)| src.client.copy_to_client(from, &dst.client, to).map(|_| ()))
                    .collect()),
                (Route::Posix, _) => self.mounted.vcopy_each(batch, options),
                (Route::Nfs(connection), _) => connection.client.vcopy_each(batch, options),
            },
            |index, error| error.with_context("vcopy", pairs[index].1),
        )
    }

    pub(crate) fn directory_page_batch_size(&self, paths: &[&Path]) -> IoResult<usize> {
        self.directory_page_capacity(paths.iter().map(|&path| (path, None)))
    }

    fn directory_page_capacity<'a>(
        &self,
        mut candidates: impl Iterator<Item = (&'a Path, Option<&'a vfsi_sync::DirPageCursor>)>,
    ) -> IoResult<usize> {
        let Some((path, cursor)) = candidates.next() else {
            return Ok(1);
        };
        let mut mounts = None;
        let mut route = |path, cursor: Option<&vfsi_sync::DirPageCursor>| {
            if let Some(saved) = cursor.and_then(|state| state.state::<RoutedDirectoryCursor>()) {
                return saved.route.clone();
            }
            // Fresh pages and child seeds still resolve the current route.
            let seed = cursor
                .and_then(|cursor| cursor.state::<RoutedChildDirectoryCursor>())
                .map(|child| &child.0);
            self.resolve_directory_page(
                path,
                mounts.get_or_insert_with(|| self.routing_mounts(true)),
                seed,
            )
            .route
        };
        let first = route(path, cursor);
        let Route::Nfs(connection) = &first else {
            return Ok(1);
        };
        let limit = connection.client.directory_page_batch_size()?;
        let siblings = candidates
            .take(limit - 1)
            .take_while(|&(path, cursor)| first.same_backend(&route(path, cursor)))
            .count();
        Ok(1 + siblings)
    }
    pub(crate) fn read_dir_pages_with_fields(
        &self,
        paths: &[&Path],
        fields: crate::Attributes,
        cursors: Vec<Option<vfsi_sync::DirPageCursor>>,
        page_size: usize,
        max_entries: usize,
        symlinks: impl Into<vfsi_sync::backend::DirectorySymlinkPolicy>,
    ) -> vfsi_core::EachResult<vfsi_sync::DirectoryPage> {
        use vfsi_core::OpError;
        let symlinks = symlinks.into();
        if paths.len() != cursors.len() || page_size == 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let mounts = if cursors.iter().any(|cursor| {
            cursor
                .as_ref()
                .is_none_or(|cursor| cursor.is::<RoutedChildDirectoryCursor>())
        }) {
            self.routing_mounts(true)
        } else {
            MountTable::default()
        };
        let mut output: Vec<_> = (0..paths.len()).map(|_| None).collect();
        let mut states = Vec::new();
        for (index, (path, cursor)) in paths.iter().zip(cursors).enumerate() {
            let state = (|| {
                Ok(match cursor {
                    Some(cursor) => {
                        let child = cursor.is::<RoutedChildDirectoryCursor>();
                        let saved = if child {
                            cursor.into_state::<RoutedChildDirectoryCursor>()?.0
                        } else {
                            cursor.into_state::<RoutedDirectoryCursor>()?
                        };
                        if !Arc::ptr_eq(&saved.owner, &self.owner) || saved.public_path != *path {
                            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
                        }
                        saved.route.check_credentials(path)?;
                        if child {
                            let resolved = self.resolve_directory_page(path, &mounts, Some(&saved));
                            if !saved.route.same_backend(&resolved.route)
                                || saved.backend_path != resolved.path
                            {
                                // Reopening by name could select a replacement parent.
                                return Err(io::Error::from_raw_os_error(libc::ESTALE));
                            }
                        }
                        let excluded = if child && matches!(saved.route, Route::Nfs(_)) {
                            self.mounted_children(path, &mounts)
                        } else {
                            saved.mounted_children
                        };
                        (
                            saved.route,
                            saved.backend_path,
                            Some(saved.cursor),
                            excluded,
                        )
                    }
                    None => {
                        let resolved = self.resolve_directory_page(path, &mounts, None);
                        let excluded = if matches!(resolved.route, Route::Nfs(_)) {
                            self.mounted_children(path, &mounts)
                        } else {
                            None
                        };
                        (resolved.route, resolved.path, None, excluded)
                    }
                })
            })();
            match state {
                Ok((route, path, cursor, excluded)) => {
                    states.push((index, route, path, cursor, excluded))
                }
                Err(cause) => {
                    output[index] = Some(Err(
                        OpError::not_attempted(cause).with_context("vlist_pages_each", path)
                    ))
                }
            }
        }
        let mut start = 0;
        while start < states.len() {
            let mut end = start + 1;
            if matches!(states[start].1, Route::Nfs(_)) {
                while end < states.len() && states[start].1.same_backend(&states[end].1) {
                    end += 1;
                }
            }
            let cursors = states[start..end]
                .iter_mut()
                .map(|state| state.3.take())
                .collect();
            let batch: Vec<_> = states[start..end]
                .iter()
                .map(|state| state.2.as_path())
                .collect();
            let pages = match &states[start].1 {
                Route::Posix => self.mounted.read_dir_pages_with_fields(
                    &batch,
                    fields,
                    cursors,
                    page_size,
                    max_entries,
                    symlinks,
                ),
                Route::Nfs(connection) => connection.client.read_dir_pages_with_fields(
                    &batch,
                    fields,
                    cursors,
                    page_size,
                    max_entries,
                    symlinks,
                ),
            };
            for (relative, result) in route_results(pages, end - start).into_iter().enumerate() {
                let state = &states[start + relative];
                let index = state.0;
                output[index] = Some(
                    result
                        .map_err(|error| {
                            if error.progress().is_some() {
                                OpError::unknown(
                                    vfsi_core::internal::errors::invalid_reply(
                                        "directory page cannot report byte progress",
                                    ),
                                    None,
                                )
                            } else {
                                error
                            }
                        })
                        .and_then(|(mut listing, next, children)| {
                            let convert = |cause| OpError::unknown(cause, None);
                            let public_root = paths[index];
                            if listing.path != state.2 {
                                return Err(convert(vfsi_core::internal::errors::invalid_reply(
                                    "directory page returned the wrong backend root",
                                )));
                            }
                            listing.path = public_root.to_path_buf();
                            if matches!(&state.1, Route::Nfs(_)) {
                                listing.entries = listing
                                    .entries
                                    .into_iter()
                                    .map(|entry| {
                                        let (backend_path, attrs) = entry.into_parts();
                                        let path =
                                            project_nfs_child(&state.2, public_root, &backend_path)
                                                .map_err(convert)?;
                                        Ok(DirEntry::new(path, attrs))
                                    })
                                    .collect::<Result<_, _>>()?;
                            }
                            let next = next.map(|cursor| {
                                vfsi_sync::DirPageCursor::new(RoutedDirectoryCursor {
                                    route: state.1.clone(),
                                    backend_path: state.2.clone(),
                                    public_path: paths[index].to_path_buf(),
                                    owner: self.owner.clone(),
                                    mounted_children: state.4.clone(),
                                    cursor,
                                })
                            });
                            let children = children
                                .into_iter()
                                .filter(|(path, _)| {
                                    !state.4.as_ref().is_some_and(|excluded| {
                                        path.file_name().is_some_and(|name| excluded.contains(name))
                                    })
                                })
                                .map(|(backend_path, cursor)| {
                                    let public_path = match &state.1 {
                                        Route::Posix => backend_path.clone(),
                                        Route::Nfs(_) => {
                                            project_nfs_child(&state.2, public_root, &backend_path)
                                                .map_err(convert)?
                                        }
                                    };
                                    let seed = vfsi_sync::DirPageCursor::new(
                                        RoutedChildDirectoryCursor(RoutedDirectoryCursor {
                                            route: state.1.clone(),
                                            backend_path,
                                            public_path: public_path.clone(),
                                            owner: self.owner.clone(),
                                            mounted_children: None,
                                            cursor,
                                        }),
                                    );
                                    Ok((public_path, seed))
                                })
                                .collect::<Result<Vec<_>, vfsi_core::OpError>>()?;
                            Ok((listing, next, children))
                        })
                        .map_err(|error| error.with_context("vlist_pages_each", paths[index])),
                );
            }
            start = end;
        }
        Ok(output
            .into_iter()
            .map(|slot| slot.expect("all routed page inputs assigned"))
            .collect())
    }

    pub(crate) fn read_files_native<P: AsRef<Path>>(
        &self,
        paths: &[P],
        options: crate::ReadAllOptions,
    ) -> vfsi_core::EachResult<Vec<u8>> {
        let paths: Vec<_> = paths.iter().map(AsRef::as_ref).collect();
        let mounts = self.routing_mounts(false);
        let resolved: Vec<_> = paths
            .iter()
            .map(|&path| {
                // Preserve the application root even when it maps to an
                // ordinary subdirectory of a larger direct NFS export.
                if vfsi_core::path::requires_directory(path) {
                    Resolved::posix(path)
                } else {
                    self.resolve(path, &mounts)
                }
            })
            .collect();
        let mut output = Vec::with_capacity(paths.len());
        let mut remaining = options.max_total_bytes();
        let mut start = 0;
        while start < paths.len() {
            let mut end = start + 1;
            while end < paths.len() && resolved[start].route.same_backend(&resolved[end].route) {
                end += 1;
            }
            let batch: Vec<_> = resolved[start..end]
                .iter()
                .map(|item| item.path.as_path())
                .collect();
            let options = crate::ReadAllOptions::new().with_max_total_bytes(remaining);
            let buffers = match &resolved[start].route {
                Route::Posix => self.mounted.read_files_native(&batch, options),
                Route::Nfs(connection) => connection.client.read_files_native(&batch, options),
            };
            for (index, outcome) in route_results(buffers, end - start).into_iter().enumerate() {
                let bytes = match &outcome {
                    Ok(data) => data.len(),
                    Err(error) => match error.progress() {
                        Some(vfsi_core::IoProgress::Read(prefix)) => prefix.bytes_read(),
                        _ => 0,
                    },
                };
                if bytes > remaining {
                    output.push(Err(vfsi_core::OpError::unknown(
                        vfsi_core::internal::errors::invalid_reply(
                            "routed whole-file byte budget exceeded",
                        ),
                        None,
                    )));
                } else {
                    remaining -= bytes;
                    output.push(
                        outcome.map_err(|error| error.with_context("vread", paths[start + index])),
                    );
                }
            }
            start = end;
        }
        Ok(output)
    }

    pub(crate) fn vopen_impl(&self, requests: &[OpenOp]) -> vfsi_core::EachResult<AutoFile> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }
        vfsi_core::internal::validate_open_requests(requests)?;
        let mounts = self.routing_mounts(true);
        let resolved = self.resolve_open_batch(requests, &mounts);
        self.vopen_resolved(requests, &resolved)
    }

    pub(super) fn vopen_resolved(
        &self,
        requests: &[OpenOp],
        resolved: &[Resolved],
    ) -> vfsi_core::EachResult<AutoFile> {
        let mut output = Vec::with_capacity(requests.len());
        let mut start = 0;
        while start < requests.len() {
            let mut end = start + 1;
            while end < requests.len() && resolved[start].route.same_backend(&resolved[end].route) {
                end += 1;
            }
            let batch: Vec<_> = (start..end)
                .map(|index| requests[index].with_path(&resolved[index].path))
                .collect();
            macro_rules! route {
                ($client:expr, $variant:ident) => {
                    route_results($client.vopen_ops_each(&batch), batch.len())
                        .into_iter()
                        .enumerate()
                        .map(|(relative, outcome)| {
                            let index = start + relative;
                            outcome
                                .map(|file| {
                                    AutoFile::new(
                                        requests[index].path().to_path_buf(),
                                        resolved[index].route.clone(),
                                        AutoFileInner::$variant(file),
                                        &self.owner,
                                    )
                                })
                                .map_err(|error| {
                                    error.with_context("vopen", requests[index].path())
                                })
                        })
                };
            }
            match &resolved[start].route {
                Route::Posix => output.extend(route!(self.mounted, Posix)),
                Route::Nfs(connection) => output.extend(route!(connection.client, Nfs)),
            }
            start = end;
        }
        Ok(output)
    }

    fn check_owner(&self, file: &AutoFile, _index: usize) -> IoResult<()> {
        if !Arc::ptr_eq(&self.owner, &file.owner) {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        file.route.check_credentials(&file.path)
    }

    /// Consume a batch with an explicit aggregate read budget.
    pub(crate) fn vread_impl<'a>(
        &self,
        ops: impl IntoIterator<Item = crate::ReadOp<'a, AutoFile>>,
        options: crate::ReadOptions,
    ) -> vfsi_core::EachResult<crate::ReadOutput> {
        crate::read::consume_ops(
            ops,
            options.max_total_bytes_or(self.limits.max_read_bytes()),
            |file, offset, length| AutoRead {
                file,
                offset,
                length,
            },
            |file, offset, buffer| AutoReadInto {
                file,
                offset,
                buffer,
            },
            |requests, options| self.readv_owned(requests, options),
            |requests, bytes| self.vread_into_with_limit_native(requests, bytes),
        )
    }
    fn readv_owned(
        &self,
        requests: &[crate::ReadRequest<'_, AutoRead<'_>>],
        budget: usize,
    ) -> vfsi_core::EachResult<ReadOutput> {
        if requests.iter().all(|request| request.range_ref().is_some()) {
            return self.vread_with_limit_projected_native(requests, budget, |request| {
                request.range_ref().expect("checked range requests")
            });
        }
        crate::read::read_batch(
            requests,
            budget,
            |ranges, bytes| {
                self.vread_with_limit_projected_native(ranges, bytes, |request| request)
            },
            |paths, bytes| {
                self.read_files_native(
                    paths,
                    crate::ReadAllOptions::new().with_max_total_bytes(bytes),
                )
            },
        )
    }

    fn vread_with_limit_projected_native<'a, T>(
        &self,
        requests: &[T],
        max_bytes: usize,
        project: impl for<'r> Fn(&'r T) -> &'r AutoRead<'a>,
    ) -> vfsi_core::EachResult<ReadOutput> {
        use vfsi_core::OpError;
        let mut requested = 0usize;
        let mut output: Vec<_> = (0..requests.len()).map(|_| None).collect();
        for (index, request) in requests.iter().map(&project).enumerate() {
            requested = requested
                .checked_add(request.length)
                .filter(|bytes| *bytes <= max_bytes)
                .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EFBIG))?;
            if let Err(error) = self.check_owner(request.file, index) {
                output[index] = Some(Err(
                    OpError::not_attempted(error).with_context("vread", &request.file.path)
                ));
            }
        }
        let mut start = 0;
        while start < requests.len() {
            let route = &project(&requests[start]).file.route;
            let mut end = start + 1;
            while end < requests.len() && route.same_backend(&project(&requests[end]).file.route) {
                end += 1;
            }
            let count = output[start..end]
                .iter()
                .filter(|slot| slot.is_none())
                .count();
            let valid = || {
                requests[start..end]
                    .iter()
                    .enumerate()
                    .filter(|(index, _)| output[start + index].is_none())
                    .map(|(_, request)| project(request))
            };
            let results = match route {
                Route::Posix => {
                    let mut batch = Vec::with_capacity(count);
                    batch.extend(valid().map(|request| {
                        let AutoFileInner::Posix(file) = &request.file.inner else {
                            unreachable!()
                        };
                        file.read_request_at(request.offset, request.length)
                    }));
                    if batch.is_empty() {
                        Ok(Vec::new())
                    } else {
                        self.mounted.vread_with_limit_native(&batch, max_bytes)
                    }
                }
                Route::Nfs(connection) => {
                    let mut batch = Vec::with_capacity(count);
                    batch.extend(valid().map(|request| {
                        let AutoFileInner::Nfs(file) = &request.file.inner else {
                            unreachable!()
                        };
                        file.read_request_at(request.offset, request.length)
                    }));
                    if batch.is_empty() {
                        Ok(Vec::new())
                    } else {
                        connection.client.vread_with_limit_native(&batch, max_bytes)
                    }
                }
            };
            let mut results = route_results(results, count).into_iter();
            for (index, slot) in output[start..end].iter_mut().enumerate() {
                if slot.is_none() {
                    *slot = Some(results.next().expect("validated read route count").map_err(
                        |error| {
                            error
                                .with_context("vread", &project(&requests[start + index]).file.path)
                        },
                    ));
                }
            }
            start = end;
        }
        Ok(output
            .into_iter()
            .map(|slot| slot.expect("every routed read input assigned"))
            .collect())
    }

    fn vread_into_with_limit_native(
        &self,
        requests: &mut [AutoReadInto<'_>],
        max_bytes: usize,
    ) -> vfsi_core::EachResult<ReadIntoResult> {
        use vfsi_core::OpError;
        let mut requested = 0usize;
        let mut output: Vec<_> = (0..requests.len()).map(|_| None).collect();
        for (index, request) in requests.iter().enumerate() {
            requested = requested
                .checked_add(request.buffer.len())
                .filter(|bytes| *bytes <= max_bytes)
                .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EFBIG))?;
            if let Err(error) = self.check_owner(request.file, index) {
                output[index] = Some(Err(
                    OpError::not_attempted(error).with_context("vread", &request.file.path)
                ));
            }
        }
        let mut start = 0;
        while start < requests.len() {
            let route = requests[start].file.route.clone();
            let mut end = start + 1;
            while end < requests.len() && route.same_backend(&requests[end].file.route) {
                end += 1;
            }
            let results = match &route {
                Route::Posix => {
                    let mut batch: Vec<_> = requests[start..end]
                        .iter_mut()
                        .enumerate()
                        .filter(|(index, _)| output[start + index].is_none())
                        .map(|(_, request)| {
                            let AutoFileInner::Posix(file) = &request.file.inner else {
                                unreachable!()
                            };
                            file.read_request_at_into(request.offset, &mut *request.buffer)
                        })
                        .collect();
                    if batch.is_empty() {
                        Ok(Vec::new())
                    } else {
                        self.mounted
                            .vread_into_with_limit_native(&mut batch, max_bytes)
                    }
                }
                Route::Nfs(connection) => {
                    let mut batch: Vec<_> = requests[start..end]
                        .iter_mut()
                        .enumerate()
                        .filter(|(index, _)| output[start + index].is_none())
                        .map(|(_, request)| {
                            let AutoFileInner::Nfs(file) = &request.file.inner else {
                                unreachable!()
                            };
                            file.read_request_at_into(request.offset, &mut *request.buffer)
                        })
                        .collect();
                    if batch.is_empty() {
                        Ok(Vec::new())
                    } else {
                        connection
                            .client
                            .vread_into_with_limit_native(&mut batch, max_bytes)
                    }
                }
            };
            let count = output[start..end]
                .iter()
                .filter(|slot| slot.is_none())
                .count();
            let mut results = route_results(results, count).into_iter();
            for (index, slot) in output[start..end].iter_mut().enumerate() {
                if slot.is_none() {
                    *slot = Some(
                        results
                            .next()
                            .expect("validated buffered route count")
                            .map_err(|error| {
                                error.with_context("vread", &requests[start + index].file.path)
                            }),
                    );
                }
            }
            start = end;
        }
        Ok(output
            .into_iter()
            .map(|slot| slot.expect("every routed buffer assigned"))
            .collect())
    }

    pub(crate) fn write_partial_native(
        &self,
        requests: &[crate::WriteOp<'_, AutoFile>],
    ) -> vfsi_core::EachResult<WriteOutput> {
        self.write_vector(requests, false)
    }

    pub(crate) fn write_complete(
        &self,
        requests: &[crate::WriteOp<'_, AutoFile>],
    ) -> vfsi_core::EachResult<WriteOutput> {
        self.write_vector(requests, true)
    }

    fn write_vector<'a>(
        &self,
        requests: &[crate::WriteOp<'a, AutoFile>],
        complete: bool,
    ) -> vfsi_core::EachResult<WriteOutput> {
        use vfsi_core::OpError;
        let mut output: Vec<_> = requests
            .iter()
            .enumerate()
            .map(|(index, request)| {
                self.check_owner(request.file(), index).err().map(|cause| {
                    Err(OpError::not_attempted(cause)
                        .with_context("vwrite_native", &request.file().path))
                })
            })
            .collect();
        let indices: Vec<_> = (0..requests.len())
            .filter(|&i| output[i].is_none())
            .collect();
        let mut dispatch_batch = |batch: &[usize]| {
            let route = &requests[batch[0]].file().route;
            macro_rules! dispatch {
                ($client:expr, $variant:ident) => {{
                    let project = |&index: &usize| {
                        let request = &requests[index];
                        let AutoFileInner::$variant(file) = &request.file().inner else {
                            unreachable!("validated route")
                        };
                        file.write_request_at(request.offset(), request.data())
                    };
                    if complete {
                        $client.vwrite_all_mapped_native(batch, project)
                    } else {
                        $client.vwrite_mapped_native(batch, project)
                    }
                }};
            }
            let results = match route {
                Route::Posix => dispatch!(self.mounted, Posix),
                Route::Nfs(connection) => dispatch!(connection.client, Nfs),
            };
            for (&index, result) in batch.iter().zip(route_results(results, batch.len())) {
                output[index] = Some(result.map_err(|error| {
                    error.with_context("vwrite_native", &requests[index].file().path)
                }));
            }
        };
        let mut runs = indices.chunk_by(|&a, &b| {
            requests[a]
                .file()
                .route
                .same_backend(&requests[b].file().route)
        });
        if let Some(first) = runs.next() {
            if !complete || first.len() == indices.len() {
                dispatch_batch(first);
                runs.for_each(dispatch_batch);
            } else {
                // Complete writes need one dependency graph per backend, even
                // when another route separates overlapping writes. Preserve
                // first-seen route order and input order within each graph.
                let mut batches: Vec<Vec<usize>> = Vec::new();
                let mut groups = HashMap::new();
                for run in std::iter::once(first).chain(runs) {
                    let key = match &requests[run[0]].file().route {
                        Route::Posix => None,
                        Route::Nfs(connection) => Some(Arc::as_ptr(&connection.identity)),
                    };
                    let group = *groups.entry(key).or_insert_with(|| {
                        batches.push(Vec::new());
                        batches.len() - 1
                    });
                    batches[group].extend_from_slice(run);
                }
                for batch in &batches {
                    dispatch_batch(batch);
                }
            }
        }
        Ok(output
            .into_iter()
            .map(|slot| slot.expect("every write assigned"))
            .collect())
    }

    /// Close independent cohorts, retaining every per-input outcome.
    pub(crate) fn vclose_impl(&self, files: &mut [AutoFile]) -> vfsi_core::EachResult<()> {
        use vfsi_core::OpError;
        let mut output: Vec<_> = files
            .iter()
            .map(|file| {
                if !Arc::ptr_eq(&self.owner, &file.owner) {
                    let error = io::Error::from(io::ErrorKind::InvalidInput);
                    Some(Err(
                        OpError::not_attempted(error).with_context("vclose", &file.path)
                    ))
                } else if file.is_closed() {
                    Some(Ok(()))
                } else {
                    file.route.check_credentials(&file.path).err().map(|error| {
                        Err(OpError::not_attempted(error).with_context("vclose", &file.path))
                    })
                }
            })
            .collect();
        let mut start = 0;
        while start < files.len() {
            let route = files[start].route.clone();
            let mut end = start + 1;
            while end < files.len() && route.same_backend(&files[end].route) {
                end += 1;
            }
            macro_rules! batch {
                ($variant:ident) => {{
                    files[start..end]
                        .iter_mut()
                        .enumerate()
                        .filter(|(index, _)| output[start + index].is_none())
                        .map(|(_, file)| match &mut file.inner {
                            AutoFileInner::$variant(inner) => inner,
                            _ => unreachable!("validated route"),
                        })
                }};
            }
            let count = output[start..end]
                .iter()
                .filter(|slot| slot.is_none())
                .count();
            if count == 0 {
                start = end;
                continue;
            }
            let result = match &route {
                Route::Posix => self.mounted.vclose_native(batch!(Posix)),
                Route::Nfs(connection) => connection.client.vclose_native(batch!(Nfs)),
            };
            let mut outcomes = route_results(result, count).into_iter();
            for (index, slot) in output[start..end].iter_mut().enumerate() {
                if slot.is_none() {
                    *slot = Some(
                        outcomes
                            .next()
                            .expect("validated close count")
                            .map_err(|error| {
                                error.with_context("vclose", &files[start + index].path)
                            }),
                    );
                }
            }
            start = end;
        }
        Ok(output
            .into_iter()
            .map(|slot| slot.expect("every close route assigned"))
            .collect())
    }

    /// Rename adjacent pairs on the same backend as a vector, preserving order.
    /// Options are atomic per pair; unsupported semantics are never emulated.
    pub(crate) fn vrename_impl<P: AsRef<Path>, Q: AsRef<Path>>(
        &self,
        pairs: &[(P, Q)],
        options: crate::RenameMode,
    ) -> vfsi_core::EachResult<()> {
        use vfsi_core::OpError;
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        let pairs = pair_paths(pairs);
        let mounts = self.routing_mounts(false);
        let (sources, targets): (Vec<_>, Vec<_>) = pairs
            .iter()
            .map(|(from, to)| self.resolve_entry_pair(from, to, &mounts))
            .unzip();
        let mut slots = (0..pairs.len()).map(|_| None).collect::<Vec<_>>();
        for (index, (source, target)) in sources.iter().zip(&targets).enumerate() {
            let cause = if !source.route.same_backend(&target.route) {
                Some(std::io::Error::from_raw_os_error(libc::EXDEV))
            } else if options != crate::RenameMode::Replace && !matches!(source.route, Route::Posix)
            {
                Some(std::io::Error::from(std::io::ErrorKind::Unsupported))
            } else {
                None
            };
            if let Some(cause) = cause {
                slots[index] = Some(Err(
                    OpError::not_attempted(cause).with_context("vrename", pairs[index].0)
                ));
            }
        }
        dispatch_pairs(
            &sources,
            &targets,
            slots,
            |route, _, batch| match route {
                Route::Posix => self.mounted.vrename_each(batch, options),
                Route::Nfs(connection) => connection.client.vrename_each(batch, options),
            },
            |index, error| error.with_context("vrename", pairs[index].0),
        )
    }
}

pub(super) fn project_nfs_child(
    backend_root: &Path,
    public_root: &Path,
    child: &Path,
) -> IoResult<PathBuf> {
    let name = child
        .file_name()
        .filter(|_| child.parent() == Some(backend_root))
        .ok_or_else(|| {
            vfsi_core::internal::errors::invalid_reply("invalid NFS directory page child path")
        })?;
    Ok(public_root.join(name))
}

// Keep contiguous backend runs in input order. Slots populated during
// preflight already carry their own errors and must never be dispatched.
fn dispatch_pairs(
    sources: &[Resolved],
    targets: &[Resolved],
    mut slots: Vec<Option<vfsi_core::OpResult<()>>>,
    mut dispatch: impl FnMut(&Route, &Route, &[(&Path, &Path)]) -> vfsi_core::EachResult<()>,
    context: impl Fn(usize, vfsi_core::OpError) -> vfsi_core::OpError,
) -> vfsi_core::EachResult<()> {
    let mut start = 0;
    let mut batch = Vec::new();
    while start < sources.len() {
        let mut end = start + 1;
        while end < sources.len()
            && sources[start].route.same_backend(&sources[end].route)
            && targets[start].route.same_backend(&targets[end].route)
        {
            end += 1;
        }
        batch.clear();
        for index in start..end {
            if slots[index].is_none() {
                batch.push((sources[index].path.as_path(), targets[index].path.as_path()));
            }
        }
        if !batch.is_empty() {
            let results = route_results(
                dispatch(&sources[start].route, &targets[start].route, &batch),
                batch.len(),
            );
            let pending = slots[start..end]
                .iter_mut()
                .enumerate()
                .filter(|(_, slot)| slot.is_none());
            for ((offset, slot), result) in pending.zip(results) {
                *slot = Some(result.map_err(|error| context(start + offset, error)));
            }
        }
        start = end;
    }
    Ok(slots
        .into_iter()
        .map(|slot| slot.expect("all pair routes assigned"))
        .collect())
}

fn cohort_end(resolved: &[Resolved], start: usize) -> usize {
    let mut end = start + 1;
    while end < resolved.len() && resolved[start].route.same_backend(&resolved[end].route) {
        end += 1;
    }
    end
}

impl super::Auto {
    pub(crate) fn vlistdir_pages_impl<P: AsRef<Path>>(
        &self,
        paths: &[P],
        cursors: Vec<Option<vfsi_core::api::DirectoryCursor>>,
        options: vfsi_core::api::ListDirOptions,
    ) -> vfsi_core::EachResult<vfsi_core::api::DirectoryPage> {
        let options = options.resolve(self.limits);
        vfsi_core::api::internal::native_directory_pages_with_cursors(
            &self.owner,
            paths,
            cursors,
            options,
            |candidates| self.directory_page_capacity(candidates.iter().copied()),
            |paths, states, size, probe| {
                self.read_dir_pages_with_fields(
                    paths,
                    options.fields(),
                    states,
                    size,
                    probe,
                    options,
                )
            },
        )
    }
}

fn route_results<T>(result: vfsi_core::EachResult<T>, count: usize) -> Vec<vfsi_core::OpResult<T>> {
    vfsi_core::internal::vec_result_slots(result, count)
}
