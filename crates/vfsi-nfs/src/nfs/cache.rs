//! Shared binding adapter. The caller pins its descriptor table across read(),
//! and takes the backend lock only inside the miss callback.
use super::*;
use std::collections::HashMap;
use std::sync::Mutex;
use vfsi_cache::integration::{Admission, Demand, Engine, Observation};

pub(super) struct Attachment {
    pub engine: Engine,
    // Rust's decorator fences its own calls. Bindings use raw dispatch.
    pub raw: bool,
}

pub struct Session {
    pub engine: Engine,
    opens: Mutex<HashMap<i32, Admission>>,
}

impl NfsVecFs {
    pub fn attach_cache(&mut self, engine: Engine) {
        self.cache = Some(Attachment { engine, raw: true });
    }

    // A path mutation can reach an admitted reader through a hard link.
    // Before the operation we have no reliable destination object identity.
    pub(super) fn fence_raw_paths(&self) -> Option<vfsi_cache::integration::Mutation> {
        self.cache
            .as_ref()
            .filter(|c| c.raw)
            .map(|c| c.engine.fence(None))
    }

    pub(super) fn fence_raw<'a>(
        &mut self,
        targets: impl Iterator<Item = &'a FileOperand>,
    ) -> Option<vfsi_cache::integration::Mutation> {
        let engine = self.cache.as_ref().filter(|c| c.raw)?.engine.clone();
        let files: Vec<_> = targets.collect();
        let scope = if files.iter().all(|file| {
            file.fd()
                .is_some_and(|fd| self.open_files.contains_key(&fd))
        }) && self.populate_object_ids(&files).is_ok()
        {
            files
                .iter()
                .map(|file| self.open_object_ids.get(&file.fd()?).copied().flatten())
                .collect()
        } else {
            None
        };
        Some(engine.fence(scope))
    }
}

impl Session {
    pub fn new(engine: Engine) -> Self {
        Self {
            engine,
            opens: Mutex::default(),
        }
    }

    pub fn forget(&self, fds: impl IntoIterator<Item = i32>) {
        let mut opens = self.opens.lock().unwrap();
        for fd in fds {
            opens.remove(&fd);
        }
    }

    /// The caller holds the open-table lease, but no connection lock.
    pub fn register_observed(
        &self,
        ticket: vfsi_cache::integration::Ticket,
        attrs: &[VfAttrs],
        identities: Vec<Option<Box<[u8]>>>,
    ) {
        self.engine.validation(attrs.len());
        for (attr, incarnation) in attrs.iter().zip(identities) {
            let Some(fd) = attr.file.fd() else {
                continue;
            };
            let required = AttrMask::SIZE | AttrMask::identity() | AttrMask::CHANGE;
            let obs =
                (attr.returned.contains(required) && attr.ftype == VfType::Regular).then(|| {
                    Observation {
                        id: FsObjId::new(attr.fs_id, attr.fileid),
                        size: attr.size,
                        change: Some(attr.change),
                        incarnation,
                    }
                });
            if let Some(a) = self.engine.admit(ticket, obs) {
                self.opens.lock().unwrap().insert(fd, a);
            }
        }
    }

    /// Collect evidence while the connection is locked. Run the returned
    /// closure after releasing it, before publishing the new descriptors.
    pub fn prepare<'a>(
        &'a self,
        fs: &mut dyn VectorBackend,
        files: &[FileOperand],
        flags: &[i32],
        bypass: bool,
    ) -> Option<impl FnOnce() + use<'a>> {
        self.forget(files.iter().filter_map(FileOperand::fd));
        if bypass {
            return None;
        }
        let ticket = self.engine.begin_open()?;
        let eligible = files
            .iter()
            .zip(flags)
            .filter_map(|(f, flags)| {
                (flags
                    & (libc::O_ACCMODE
                        | libc::O_CREAT
                        | libc::O_TRUNC
                        | libc::O_PATH
                        | libc::O_DIRECT)
                    == libc::O_RDONLY
                    && f.fd().is_some())
                .then_some(f)
            })
            .collect::<Vec<_>>();
        if eligible.is_empty() {
            return None;
        }
        self.engine.validation(eligible.len());
        let rows = fs.cache_observations(&eligible);
        if rows.len() != eligible.len() {
            return None;
        }
        let fds = eligible
            .into_iter()
            .filter_map(FileOperand::fd)
            .collect::<Vec<_>>();
        Some(move || {
            for (fd, row) in fds.into_iter().zip(rows) {
                if let Some(a) = self.engine.admit(ticket, row.map(observation)) {
                    self.opens.lock().unwrap().insert(fd, a);
                }
            }
        })
    }

    pub fn read(
        &self,
        ops: &[ReadOp],
        budget: usize,
        mut fetch: impl FnMut(&[ReadOp]) -> vfsi_core::EachResult<ReadOutput>,
    ) -> vfsi_core::EachResult<ReadOutput> {
        let admissions = {
            let opens = self.opens.lock().unwrap();
            ops.iter()
                .map(|op| op.file.fd().and_then(|fd| opens.get(&fd).cloned()))
                .collect::<Vec<_>>()
        };
        if admissions.iter().all(Option::is_none)
            || ops.iter().any(|op| !matches!(op.offset, VfOffset::At(_)))
        {
            return fetch(ops);
        }
        let requests = ops
            .iter()
            .zip(&admissions)
            .map(|(op, a)| {
                let VfOffset::At(offset) = op.offset else {
                    unreachable!()
                };
                Demand {
                    admission: a.as_ref(),
                    offset,
                    length: op.length,
                }
            })
            .collect::<Vec<_>>();
        let result = self.engine.read_native(&requests, budget, |misses| {
            let batch = misses
                .iter()
                .map(|m| ReadOp::at(ops[m.slot].file.clone(), m.offset, m.length))
                .collect::<Vec<_>>();
            let rows = fetch(&batch)?;
            if rows.len() != batch.len() {
                return Ok(vfsi_cache::integration::invalid_outcomes(batch.len()));
            }
            Ok(rows
                .into_iter()
                .zip(batch)
                .map(|(row, op)| {
                    row.and_then(|r| {
                        if r.file != op.file
                            || VfOffset::At(r.offset) != op.offset
                            || r.data.len() > op.length
                            || (op.length == 0 && r.eof)
                            || (op.length != 0 && r.data.is_empty() && !r.eof)
                        {
                            return Err(vfsi_core::OpError::unknown(
                                vfsi_core::internal::errors::invalid_reply("invalid cache read"),
                                None,
                            ));
                        }
                        Ok(vfsi_core::api::ReadOutput::owned(r.offset, r.data, r.eof))
                    })
                })
                .collect())
        })?;
        Ok(result
            .into_iter()
            .zip(ops)
            .map(|(row, op)| {
                row.map(|r| ReadOutput {
                    file: op.file.clone(),
                    offset: r.offset(),
                    eof: r.eof(),
                    data: r.into_data().unwrap(),
                })
            })
            .collect())
    }
}
pub(super) fn observation(v: vfsi_sync::backend::CacheEvidence) -> Observation {
    Observation {
        id: v.id,
        size: v.size,
        change: Some(v.change),
        incarnation: Some(v.incarnation),
    }
}
