use super::{
    Builder,
    engine::{Admission, Engine, Mutation, Observation, Stats},
    read::Demand,
};
use std::path::Path;
use vfsi_core::api::*;

type Observe<F> = fn(&F, &[&<F as Vfsi>::File]) -> IoResult<Vec<Option<Observation>>>;

/// Decorate an independently owned filesystem. Share this client through an Arc.
pub struct Cached<F: Vfsi> {
    observe: Option<Observe<F>>,
    source: F,
    engine: Engine,
    bypass: bool,
}
pub struct Cache;
impl Cache {
    pub fn builder() -> Builder {
        Builder::default()
    }
}
impl<F: Vfsi> Cached<F> {
    pub(crate) fn new(source: F, engine: Engine) -> Self {
        Self {
            observe: None,
            source,
            engine,
            bypass: false,
        }
    }
    #[doc(hidden)]
    pub fn with_adapter(source: F, engine: Engine, observe: Observe<F>) -> Self {
        Self {
            source,
            engine,
            observe: Some(observe),
            bypass: false,
        }
    }
    pub fn stats(&self) -> Stats {
        self.engine.stats()
    }
    pub fn clear(&self) {
        self.engine.evict(None)
    }
    pub fn evict(&self, id: FsObjId) {
        self.engine.evict(Some(id))
    }
    /// Suppress read admission and hits while retaining write fencing.
    pub fn bypass(mut self, yes: bool) -> Self {
        self.bypass = yes;
        self
    }
}

/// The only owner of this authorized source open. Admission never pins a generation.
pub struct CachedFile<H> {
    source: Option<H>,
    engine: Engine,
    admission: Option<Admission>,
}
impl<H> CachedFile<H> {
    fn inner(&self) -> &H {
        self.source
            .as_ref()
            .expect("handle borrowed for vector close")
    }
}
impl<H: OpenedFile> OpenedFile for CachedFile<H> {
    fn path(&self) -> &Path {
        self.inner().path()
    }
    fn is_closed(&self) -> bool {
        self.inner().is_closed()
    }
    fn try_close(&mut self) -> IoResult<()> {
        self.admission = None;
        self.source.as_mut().unwrap().try_close()
    }
    fn close(self) -> IoResult<()> {
        self.source.unwrap().close()
    }
}

fn target<H>(t: Target<'_, CachedFile<H>>) -> Target<'_, H> {
    match t {
        Target::Path(p) => Target::Path(p),
        Target::Handle(h) => Target::Handle(h),
        Target::Opened(f) => Target::Opened(f.inner()),
    }
}

impl<F: Vfsi> Cached<F> {
    fn open_batch(
        &self,
        flags: impl Iterator<Item = OpenFlags>,
        open: impl FnOnce() -> EachResult<F::File>,
    ) -> EachResult<CachedFile<F::File>> {
        let flags: Vec<_> = flags.collect();
        let destructive = OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::CREATE_NEW;
        let fence = flags
            .iter()
            .any(|f| f.intersects(destructive))
            .then(|| self.engine.fence(None));
        let ticket = if self.bypass {
            None
        } else {
            self.engine.begin_open()
        };
        let result = match open() {
            Ok(rows) if rows.len() != flags.len() => {
                let mut files = rows.into_iter().flatten().collect::<Vec<_>>();
                if !files.is_empty() {
                    let _ = self.source.vclose_each(&mut files);
                }
                // Dropping the fence treats the destructive OPEN as uncertain.
                return Ok(crate::integration::invalid_outcomes(flags.len()));
            }
            result => result,
        };
        if let Some(f) = fence {
            f.finish(&result)
        }
        let mut files = result?
            .into_iter()
            .map(|slot| {
                slot.map(|source| CachedFile {
                    source: Some(source),
                    engine: self.engine.clone(),
                    admission: None,
                })
            })
            .collect::<Vec<_>>();
        if let Some(ticket) = ticket {
            let mut slots = Vec::new();
            let mut targets = Vec::new();
            for (index, (file, flag)) in files.iter().zip(flags).enumerate() {
                if flag == OpenFlags::READ
                    && let Ok(file) = file
                    && !file.is_closed()
                {
                    slots.push(index);
                    targets.push(Target::opened(file.inner()));
                }
            }
            if !targets.is_empty() {
                self.engine.validation(targets.len());
                if let Some(observe) = self.observe {
                    let opened = slots
                        .iter()
                        .map(|&i| files[i].as_ref().unwrap().inner())
                        .collect::<Vec<_>>();
                    if let Ok(rows) = observe(&self.source, &opened)
                        && rows.len() == slots.len()
                    {
                        for (index, row) in slots.into_iter().zip(rows) {
                            files[index].as_mut().unwrap().admission =
                                self.engine.admit(ticket, row);
                        }
                    }
                    return Ok(files);
                }
                let attrs = self.source.vattrs_each(&targets, Attributes::stat().into());
                if let Ok(rows) = attrs
                    && rows.len() == slots.len()
                {
                    for (index, row) in slots.into_iter().zip(rows) {
                        let obs = row.ok().and_then(|a| Observation::from_attrs(&a, None));
                        files[index].as_mut().unwrap().admission = self.engine.admit(ticket, obs)
                    }
                }
            }
        }
        Ok(files)
    }

    fn fence_targets(&self, targets: &[Target<'_, F::File>]) -> Mutation {
        let scope = if targets.iter().all(|t| matches!(t, Target::Opened(_))) && !targets.is_empty()
        {
            self.source
                .vattrs_each(targets, Attributes::identity().into())
                .ok()
                .filter(|v| v.len() == targets.len())
                .and_then(|v| v.into_iter().map(|r| r.ok()?.fs_obj_id()).collect())
        } else {
            None
        };
        self.engine.fence(scope)
    }
    fn mutate<T>(&self, expected: usize, op: impl FnOnce() -> EachResult<T>) -> EachResult<T> {
        let fence = self.engine.fence(None);
        fence.finish_batch(expected, op())
    }
}

// Borrow the actual backend files as a contiguous slice without duplicating
// ownership. Restore every handle even if a backend unwinds during close.
struct Closing<'a, H> {
    files: &'a mut [CachedFile<H>],
    inner: Vec<H>,
}
impl<H> Drop for Closing<'_, H> {
    fn drop(&mut self) {
        for (file, inner) in self.files.iter_mut().zip(self.inner.drain(..)) {
            file.source = Some(inner)
        }
    }
}

impl<F: Vfsi> Vfsi for Cached<F> {
    type File = CachedFile<F::File>;
    type Dir = F::Dir;
    fn vopen_ops_each(&self, ops: &[OpenOp]) -> EachResult<Self::File> {
        self.open_batch(ops.iter().map(OpenOp::flags), || {
            self.source.vopen_ops_each(ops)
        })
    }
    fn vopen_handles_each_with(
        &self,
        handles: &[FsObjHandle],
        options: OpenOptions,
    ) -> EachResult<Self::File> {
        self.open_batch(handles.iter().map(|_| options.flags()), || {
            self.source.vopen_handles_each_with(handles, options)
        })
    }
    fn vclose_each(&self, files: &mut [Self::File]) -> EachResult<()> {
        let mut batch = Closing {
            inner: Vec::with_capacity(files.len()),
            files,
        };
        for file in &mut *batch.files {
            file.admission = None;
            batch.inner.push(file.source.take().unwrap());
        }
        self.source.vclose_each(&mut batch.inner)
    }
    fn vread_ops_each<'a>(
        &self,
        ops: impl IntoIterator<Item = ReadOp<'a, Self::File>>,
        options: ReadOptions,
    ) -> EachResult<ReadOutput> {
        let mut ops: Vec<_> = ops.into_iter().collect();
        if self.bypass || ops.iter().any(|op| op.whole_file_path().is_some()) {
            return self.source.vread_ops_each(
                ops.iter_mut().map(|op| {
                    if let Some(path) = op.whole_file_path() {
                        ReadOp::whole(path)
                    } else if let Some((f, o, l)) = op.range_parts() {
                        ReadOp::range(f.inner(), o, l)
                    } else {
                        let (f, o, b) = op.buffer_parts_mut().unwrap();
                        ReadOp::into(f.inner(), o, b)
                    }
                }),
                options,
            );
        }
        let mut files = Vec::with_capacity(ops.len());
        let mut demands = Vec::with_capacity(ops.len());
        for op in &mut ops {
            let (file, offset, length) = op.range_parts().unwrap_or_else(|| {
                let (f, o, b) = op.buffer_parts_mut().unwrap();
                (f, o, b.len())
            });
            let admission = if self.engine.same_partition(&file.engine) && !file.is_closed() {
                file.admission.as_ref()
            } else {
                None
            };
            files.push(file.inner());
            demands.push(Demand {
                admission,
                offset,
                length,
            });
        }
        let budget = options.max_total_bytes_or(self.source.limits().max_read_bytes());
        let rows = self.engine.read(&demands, budget, |misses| {
            self.source.vread_ops_each(
                misses
                    .iter()
                    .map(|m| ReadOp::range(files[m.slot], m.offset, m.length)),
                options,
            )
        })?;
        Ok(rows
            .into_iter()
            .zip(&mut ops)
            .map(|(row, op)| {
                let read = row?;
                if let Some((_, offset, buf)) = op.buffer_parts_mut() {
                    let bytes = read
                        .data()
                        .filter(|b| b.len() <= buf.len() && read.offset() == offset)
                        .ok_or_else(|| OpError::failed(ErrorKind::InvalidData.into(), None))?;
                    buf[..bytes.len()].copy_from_slice(bytes);
                    Ok(ReadOutput::buffered(offset, bytes.len(), read.eof()))
                } else {
                    Ok(read)
                }
            })
            .collect())
    }
    fn vwrite_ops_each<'a>(
        &self,
        ops: impl AsRef<[WriteOp<'a, Self::File>]>,
        options: WriteOptions,
    ) -> EachResult<WriteOutput> {
        let ops = ops.as_ref();
        let writes = ops
            .iter()
            .map(|op| WriteOp::at(op.file().inner(), op.offset(), op.data()))
            .collect::<Vec<_>>();
        let fence = self.fence_targets(
            &writes
                .iter()
                .map(|op| Target::Opened(op.file()))
                .collect::<Vec<_>>(),
        );
        let result = self.source.vwrite_ops_each(writes, options);
        fence.finish_batch(ops.len(), result)
    }
    fn vset_attrs_ops_each(&self, ops: &[SetAttrsOp<impl AsTarget<Self::File>>]) -> EachResult<()> {
        let targets = ops
            .iter()
            .map(|op| target(op.target().as_target()))
            .collect::<Vec<_>>();
        let mapped = ops
            .iter()
            .zip(&targets)
            .map(|(op, &t)| op.with_target(t))
            .collect::<Vec<_>>();
        let fence = self.fence_targets(&targets);
        let result = self.source.vset_attrs_ops_each(&mapped);
        fence.finish_batch(ops.len(), result)
    }
    fn vattrs_each(
        &self,
        paths: &[impl AsTarget<Self::File>],
        options: AttrsOptions,
    ) -> EachResult<Attrs> {
        self.source.vattrs_each(
            &paths
                .iter()
                .map(|t| target(t.as_target()))
                .collect::<Vec<_>>(),
            options,
        )
    }
    fn vobject_handles_each(
        &self,
        targets: &[impl AsTarget<Self::File>],
    ) -> EachResult<FsObjHandle> {
        self.source.vobject_handles_each(
            &targets
                .iter()
                .map(|t| target(t.as_target()))
                .collect::<Vec<_>>(),
        )
    }
    fn vfilesystem_stats_each(
        &self,
        targets: &[impl AsTarget<Self::File>],
    ) -> EachResult<FilesystemStats> {
        self.source.vfilesystem_stats_each(
            &targets
                .iter()
                .map(|t| target(t.as_target()))
                .collect::<Vec<_>>(),
        )
    }
    fn vfsync_each(&self, files: &[&Self::File], mode: SyncMode) -> EachResult<()> {
        self.source
            .vfsync_each(&files.iter().map(|f| f.inner()).collect::<Vec<_>>(), mode)
    }
    fn strict_child_attrs(
        &self,
        parent: &Path,
        name: &std::ffi::OsStr,
        fields: Attributes,
    ) -> Option<IoResult<Attrs>> {
        self.source.strict_child_attrs(parent, name, fields)
    }
    fn vwalk_pages_each<C: Into<ListDirControl>>(
        &self,
        paths: &[impl AsRef<Path>],
        options: ListDirOptions,
        callback: impl FnMut(usize, DirectoryListing) -> IoResult<C>,
    ) -> EachResult<TraversalCompletion> {
        self.source.vwalk_pages_each(paths, options, callback)
    }
    fn vlist_pages_each(
        &self,
        paths: &[impl AsRef<Path>],
        cursors: Vec<Option<DirectoryCursor>>,
        options: ListDirOptions,
    ) -> EachResult<DirectoryPage> {
        self.source.vlist_pages_each(paths, cursors, options)
    }
    fn vstream_each(
        &self,
        paths: &[impl AsRef<Path>],
        options: StreamOptions,
        callback: impl FnMut(usize, StreamChunk<'_>) -> IoResult<std::ops::ControlFlow<()>>,
    ) -> EachResult<StreamCompletion> {
        self.source.vstream_each(paths, options, callback)
    }
    fn vmkdir_ops_each(&self, ops: &[CreateDirOp<impl AsRef<Path>>]) -> EachResult<()> {
        self.source.vmkdir_ops_each(ops)
    }
    fn vcopy_each(
        &self,
        pairs: &[(impl AsRef<Path>, impl AsRef<Path>)],
        options: CopyOptions,
    ) -> EachResult<()> {
        self.mutate(pairs.len(), || self.source.vcopy_each(pairs, options))
    }
    fn rename_guard(&self, path: impl AsRef<Path>) -> IoResult<RenameGuard> {
        self.source.rename_guard(path)
    }
    fn vrename_each(
        &self,
        pairs: &[(impl AsRef<Path>, impl AsRef<Path>)],
        options: RenameMode,
    ) -> EachResult<()> {
        self.mutate(pairs.len(), || self.source.vrename_each(pairs, options))
    }
    fn vremove_each(
        &self,
        paths: &[impl AsRef<Path>],
        options: impl Into<RemoveOptions>,
    ) -> EachResult<()> {
        self.mutate(paths.len(), || self.source.vremove_each(paths, options))
    }
    fn vempty_open_dirs_each(&self, dirs: &[&Self::Dir], options: RemoveOptions) -> EachResult<()> {
        self.mutate(dirs.len(), || {
            self.source.vempty_open_dirs_each(dirs, options)
        })
    }
    fn vsymlink_each(&self, pairs: &[(impl AsRef<Path>, impl AsRef<Path>)]) -> EachResult<()> {
        self.source.vsymlink_each(pairs)
    }
    fn vread_link_each(&self, paths: &[impl AsRef<Path>]) -> EachResult<std::path::PathBuf> {
        self.source.vread_link_each(paths)
    }
    fn vhard_link_each(&self, pairs: &[(impl AsRef<Path>, impl AsRef<Path>)]) -> EachResult<()> {
        self.source.vhard_link_each(pairs)
    }
    fn vopen_dirs_each(&self, paths: &[impl AsRef<Path>]) -> EachResult<Self::Dir> {
        self.source.vopen_dirs_each(paths)
    }
    fn capabilities(&self) -> IoResult<Capabilities> {
        self.source.capabilities()
    }
    fn limits(&self) -> ResourceLimits {
        self.source.limits()
    }
    fn same_object_namespace(&self, left: &Path, right: &Path) -> bool {
        self.source.same_object_namespace(left, right)
    }
    fn check_transfer_mounts(
        &self,
        roots: &[vfsi_core::internal::TransferRoot<'_>],
        max_path_bytes: usize,
    ) -> VResult<()> {
        self.source.check_transfer_mounts(roots, max_path_bytes)
    }
    fn normalizes_symlink_targets_lexically(&self) -> bool {
        self.source.normalizes_symlink_targets_lexically()
    }
    fn compare_routed_objects(
        &self,
        pairs: &[(
            vfsi_core::internal::ObservedObject<'_>,
            vfsi_core::internal::ObservedObject<'_>,
        )],
    ) -> Vec<IoResult<Option<bool>>> {
        self.source.compare_routed_objects(pairs)
    }
    fn supports_regular_path_copies(&self, pairs: &[(&Path, &Path)]) -> Vec<bool> {
        self.source.supports_regular_path_copies(pairs)
    }
}
