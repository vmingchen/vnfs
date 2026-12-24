//! Owned, shareable synchronous client and file handles.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use vfsi_core::api::internal::OwnedReadResult as FsReadResult;
use vfsi_core::api::{
    DirectoryListing, ReadIntoResult as FsReadIntoResult, ResourceLimits,
    WriteOutput as FsWriteResult,
};

use crate::backend::{HandleBackend, VectorBackend};
use crate::contracts::{validate_read_into_results, validate_read_results, validate_write_results};
use crate::{
    AttrMask, Attrs, Capabilities, DirEntry, FileOperand, IoResult, OpenFlags, OpenOp,
    ReadAllOptions, ReadOp, ReadOutput, RemoveOptions, VfDir, VfOffset, WriteOp, WriteOutput,
};

fn validate_close_result(result: vfsi_core::OpResult<()>) -> vfsi_core::OpResult<()> {
    match result {
        Err(error) if error.progress().is_some() => Err(vfsi_core::OpError::unknown(
            vfsi_core::internal::errors::invalid_reply("close cannot report I/O byte progress"),
            None,
        )),
        result => result,
    }
}

fn read_result(result: ReadOutput) -> FsReadResult {
    FsReadResult {
        offset: result.offset,
        data: result.data,
        eof: result.eof,
    }
}

fn write_result(result: WriteOutput) -> FsWriteResult {
    FsWriteResult {
        offset: result.offset,
        bytes_written: result.bytes_written,
        stable: result.stable,
    }
}

fn poisoned() -> std::io::Error {
    vfsi_core::internal::errors::from_errno((crate::ERR_IO) as i32)
}

/// Cloneable owner of one synchronous backend connection.
/// Clones share a mutex and serialize backend calls; use separate connections
/// for parallel RPCs. Explicitly close handles to observe cleanup failures.
/// Handle Drop queues cleanup, drained before later operations or by
/// `drain_cleanup`. Dropping the final backend owner performs synchronous
/// teardown and may wait for pending closes and backend request timeouts.
pub struct FsClient<F: HandleBackend> {
    inner: Arc<SharedBackend<F>>,
    limits: ResourceLimits,
}

impl<F: HandleBackend> Clone for FsClient<F> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            limits: self.limits,
        }
    }
}

impl<F: HandleBackend> fmt::Debug for FsClient<F> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("FsClient").finish_non_exhaustive()
    }
}

impl<F: HandleBackend> FsClient<F> {
    pub fn new(filesystem: F) -> Self {
        Self {
            inner: Arc::new(SharedBackend::new(filesystem)),
            limits: ResourceLimits::default(),
        }
    }

    /// Configure this client view and its future clones. Existing clones keep
    /// their policy; all views still share the same connection and ownership.
    pub fn with_limits(mut self, limits: ResourceLimits) -> Self {
        self.limits = limits;
        self
    }

    #[doc(hidden)]
    pub fn normalizes_symlink_targets_lexically(&self) -> bool {
        self.inner
            .lock_without_cleanup()
            .is_ok_and(|backend| backend.normalizes_symlink_targets_lexically())
    }

    #[doc(hidden)]
    pub fn check_transfer_mounts(
        &self,
        roots: &[vfsi_core::internal::TransferRoot<'_>],
        max_path_bytes: usize,
    ) -> vfsi_core::VResult<()> {
        self.inner
            .lock_without_cleanup()
            .map_err(|_| vfsi_core::IndexedError::unattributed(poisoned()))?
            .check_transfer_mounts(roots, max_path_bytes)
    }

    pub fn limits(&self) -> ResourceLimits {
        self.limits
    }

    fn validate_owner(&self, file: &OpenFile<F>, _index: usize) -> IoResult<()> {
        if Arc::ptr_eq(&self.inner, &file.inner) {
            Ok(())
        } else {
            Err(std::io::Error::from(std::io::ErrorKind::InvalidInput))
        }
    }

    fn lock(&self) -> IoResult<BackendGuard<'_, F>> {
        self.inner.lock().map_err(|_| poisoned())
    }

    #[doc(hidden)]
    pub fn cache_observations(
        &self,
        files: &[&OpenFile<F>],
    ) -> IoResult<Vec<Option<crate::backend::CacheEvidence>>>
    where
        F: VectorBackend,
    {
        let operands = files
            .iter()
            .enumerate()
            .map(|(i, file)| {
                self.validate_owner(file, i)?;
                file.file
                    .as_ref()
                    .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))
            })
            .collect::<IoResult<Vec<_>>>()?;
        Ok(self.lock()?.cache_observations(&operands))
    }

    pub fn into_inner(self) -> Result<F, Self> {
        if self.drain_cleanup().is_err() {
            return Err(self);
        }
        let limits = self.limits;
        match Arc::try_unwrap(self.inner) {
            Ok(shared) => shared.into_backend().map_err(|shared| Self {
                inner: Arc::new(shared),
                limits,
            }),
            Err(inner) => Err(Self { inner, limits }),
        }
    }

    /// Attempt queued cleanup in queue order, retaining each unsuccessful target.
    /// Completion states are conservative because scalar cleanup hooks expose no
    /// finer submission knowledge. Ordinary file operations are never replayed.
    pub fn drain_cleanup_outcomes(&self) -> vfsi_core::EachResult<()> {
        Ok(self
            .inner
            .lock_without_cleanup()
            .map_err(|_| poisoned())?
            .drain_cleanup_outcomes())
    }

    /// Take bounded diagnostics from previous cleanup attempts, including implicit
    /// drains before ordinary I/O. The second value counts older diagnostics
    /// evicted since the previous call. Taking diagnostics never retires targets.
    pub fn take_cleanup_errors(&self) -> (Vec<std::io::Error>, u64) {
        self.inner.take_cleanup_errors()
    }

    /// Drain queued Drop cleanup and report the first failure. Failed targets
    /// remain owned for later cleanup. No new file operation is replayed.
    pub fn drain_cleanup(&self) -> IoResult<()> {
        self.inner
            .lock_without_cleanup()
            .map_err(|_| poisoned())?
            .drain_cleanup()
    }
}

impl<F: HandleBackend> FsClient<F> {
    pub(crate) fn capabilities(&self) -> IoResult<Capabilities> {
        Ok(self.lock()?.capabilities())
    }
}

impl<F: VectorBackend> FsClient<F> {
    /// Project facade inputs once, before taking the backend lock.
    #[doc(hidden)]
    pub fn vobject_handles_projected_native<'a, P>(
        &self,
        targets: &'a [P],
        project: impl Fn(&'a P) -> vfsi_core::Target<'a, OpenFile<F>>,
    ) -> vfsi_core::EachResult<vfsi_core::FsObjHandle>
    where
        F: 'a,
    {
        use vfsi_core::{OpError, Target};
        let mut rejected = Vec::new();
        let mut operands = Vec::with_capacity(targets.len());
        for (index, input) in targets.iter().enumerate() {
            let operand = match project(input) {
                Target::Path(path) if path.as_os_str().is_empty() => {
                    Err(std::io::ErrorKind::NotFound.into())
                }
                Target::Path(path) => Ok(FileOperand::from_os_path(path)),
                Target::Opened(f) => self
                    .validate_owner(f, index)
                    .and_then(|()| f.raw().cloned()),
                Target::Handle(h) => Ok(FileOperand::Object(h.clone())),
            };
            match operand {
                Ok(file) => operands.push(file),
                Err(error) => rejected.push((index, OpError::not_attempted(error))),
            }
        }
        let results = if operands.is_empty() {
            Ok(Vec::new())
        } else {
            self.lock()?.vobject_handles_impl(&operands)
        };
        if rejected.is_empty() {
            return results
                .map(|slots| vfsi_core::internal::vec_result_slots(Ok(slots), targets.len()));
        }
        let mut results =
            vfsi_core::internal::vec_result_slots(results, operands.len()).into_iter();
        let mut rejected = rejected.into_iter().peekable();
        Ok((0..targets.len())
            .map(|index| {
                if let Some((_, error)) = rejected.next_if(|(i, _)| *i == index) {
                    Err(error)
                } else {
                    results.next().expect("one outcome per admitted input")
                }
            })
            .collect())
    }

    pub(crate) fn reopen_objects(
        &self,
        handles: &[vfsi_core::FsObjHandle],
        options: vfsi_core::api::OpenOptions,
    ) -> vfsi_core::EachResult<OpenFile<F>> {
        if handles.is_empty() {
            return Ok(Vec::new());
        }
        let flags = vfsi_core::internal::reopen_flags(options)?;
        let outcomes = self.lock()?.vopen_handles_impl(handles, flags)?;
        self.own_open_results(
            handles.len(),
            |_| (Path::new(""), options.flags()),
            outcomes,
        )
    }

    /// Acquire one independent owned handle per successful input.
    pub(crate) fn vopen_native(&self, requests: &[OpenOp]) -> vfsi_core::EachResult<OpenFile<F>> {
        vfsi_core::internal::validate_open_requests(requests)?;
        if requests.is_empty() {
            return Ok(Vec::new());
        }
        let mut filesystem = self.lock()?;
        let outcomes = filesystem.vopen_impl(requests)?;
        drop(filesystem);
        self.own_open_results(
            requests.len(),
            |i| (requests[i].path(), requests[i].flags()),
            outcomes,
        )
    }

    fn own_open_results<'a>(
        &self,
        count: usize,
        request: impl Fn(usize) -> (&'a Path, OpenFlags),
        mut outcomes: Vec<vfsi_core::OpResult<FileOperand>>,
    ) -> vfsi_core::EachResult<OpenFile<F>> {
        use vfsi_core::OpError;
        let own = |file, index: usize| OpenFile {
            inner: Arc::clone(&self.inner),
            file: Some(file),
            append: index < count && request(index).1.contains(OpenFlags::APPEND),
            path: if index < count {
                request(index).0.to_path_buf()
            } else {
                PathBuf::new()
            },
        };
        if outcomes.len() > count {
            let mut seen = HashSet::new();
            for (index, file) in outcomes
                .into_iter()
                .enumerate()
                .filter_map(|(index, outcome)| outcome.ok().map(|file| (index, file)))
            {
                if file.fd().is_some_and(|fd| fd >= 0 && seen.insert(fd)) {
                    drop(own(file, index));
                }
            }
            let output = (0..count)
                .map(|index| {
                    Err(OpError::unknown(
                        vfsi_core::internal::errors::invalid_reply("too many open outcomes"),
                        None,
                    )
                    .with_context("vopen", request(index).0))
                })
                .collect();
            return Ok(output);
        }
        // Native allocators normally return increasing descriptor slots.
        // Avoid a hash allocation on that common path; unordered external
        // backends still receive full duplicate-owner validation.
        let mut previous = None;
        let increasing = outcomes
            .iter()
            .filter_map(|outcome| outcome.as_ref().ok().and_then(FileOperand::fd))
            .all(|fd| {
                let valid = previous.is_none_or(|previous| previous < fd);
                previous = Some(fd);
                valid
            });
        if !increasing {
            let mut seen = HashMap::new();
            for index in 0..outcomes.len() {
                let Some(fd) = outcomes[index]
                    .as_ref()
                    .ok()
                    .and_then(FileOperand::fd)
                    .filter(|fd| *fd >= 0)
                else {
                    continue;
                };
                if let Some(&first) = seen.get(&fd) {
                    let cause =
                        vfsi_core::internal::errors::invalid_reply("duplicate open descriptor");
                    let original = std::mem::replace(
                        &mut outcomes[first],
                        Err(OpError::unknown(
                            vfsi_core::internal::errors::invalid_reply("duplicate open descriptor"),
                            None,
                        )),
                    );
                    if let Ok(file) = original {
                        drop(own(file, first));
                    }
                    outcomes[index] = Err(OpError::unknown(cause, None));
                } else {
                    seen.insert(fd, index);
                }
            }
        }
        outcomes.resize_with(count, || {
            Err(OpError::unknown(
                vfsi_core::internal::errors::invalid_reply("missing open outcome"),
                None,
            ))
        });
        let output = outcomes
            .into_iter()
            .enumerate()
            .map(|(index, result)| {
                match result {
                    Ok(file) if file.fd().is_some_and(|fd| fd >= 0) => Ok(own(file, index)),
                    Ok(_) => Err(OpError::unknown(
                        vfsi_core::internal::errors::invalid_reply(
                            "open did not return a valid descriptor",
                        ),
                        None,
                    )),
                    Err(error) if error.progress().is_some() => Err(OpError::unknown(
                        vfsi_core::internal::errors::invalid_reply(
                            "open cannot report I/O byte progress",
                        ),
                        None,
                    )),
                    Err(error) => Err(error),
                }
                .map_err(|error| error.with_context("vopen", request(index).0))
            })
            .collect();
        Ok(output)
    }

    /// Close one native batch, preserving cleanup ownership per outcome.
    #[doc(hidden)]
    pub fn vclose_native<'a>(
        &self,
        files: impl IntoIterator<Item = &'a mut OpenFile<F>>,
    ) -> vfsi_core::EachResult<()>
    where
        F: 'a,
    {
        use vfsi_core::OpError;
        let mut files: Vec<_> = files.into_iter().collect();
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let mut output: Vec<_> = (0..files.len()).map(|_| None).collect();
        let mut positions = Vec::with_capacity(files.len());
        let mut descriptors = Vec::with_capacity(files.len());
        for (index, file) in files.iter().enumerate() {
            if let Err(error) = self.validate_owner(file, index) {
                output[index] = Some(Err(
                    OpError::not_attempted(error).with_context("vclose", file.path())
                ));
            } else if file.is_closed() {
                output[index] = Some(Ok(()));
            } else {
                positions.push(index);
                descriptors.push(file.raw()?.clone());
            }
        }
        if !descriptors.is_empty() {
            let result = self.lock()?.vclose_impl(&descriptors);
            let results = match result {
                Err(error) if positions.len() == files.len() => return Err(error),
                result => vfsi_core::internal::vec_result_slots(result, descriptors.len()),
            };
            for (index, result) in positions.into_iter().zip(results) {
                let result = validate_close_result(result);
                if result.is_ok() {
                    files[index].file = None;
                }
                output[index] =
                    Some(result.map_err(|error| error.with_context("vclose", files[index].path())));
            }
        }
        Ok(output
            .into_iter()
            .map(|slot| slot.expect("every close input assigned"))
            .collect())
    }

    /// Consume handles after selecting the first error in input order.
    #[doc(hidden)]
    pub fn vclose_owned(&self, mut files: Vec<OpenFile<F>>) -> vfsi_core::VResult<()> {
        let expected = files.len();
        vfsi_core::internal::collect_vec_result(self.vclose_native(&mut files), expected)
            .map(|_| ())
    }
}

mod shared;
use shared::{BackendGuard, CleanupTarget, SharedBackend};
mod handles;
pub use handles::{FsDir, FsRead, FsReadInto, FsWrite, OpenFile};
mod directory;
mod metadata;
mod namespace;
mod read;
mod write;
