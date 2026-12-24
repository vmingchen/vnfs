use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use nfsv41_sys::*;

use crate::callback::{Notification, NotificationKind, Route};
use crate::export::{FileCache, WireHandle};
use crate::locking::StateKey;

pub const DEFAULT_COPY_WORKERS: usize = 8;
const OFFLOAD_STATE_LIMIT: usize = 1024;
static ACTIVE_COPIES: AtomicUsize = AtomicUsize::new(0);
const BUFFER_SIZE: usize = 256 * 1024;

pub struct WorkerSlot(());

impl WorkerSlot {
    pub fn acquire(limit: usize) -> Result<Self, nfsstat4> {
        let mut active = ACTIVE_COPIES.load(Ordering::Relaxed);
        loop {
            if active >= limit {
                return Err(nfsstat4_NFS4ERR_OFFLOAD_DENIED);
            }
            match ACTIVE_COPIES.compare_exchange_weak(
                active,
                active + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(Self(())),
                Err(current) => active = current,
            }
        }
    }
}

impl Drop for WorkerSlot {
    fn drop(&mut self) {
        ACTIVE_COPIES.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy)]
pub struct CopyRange {
    pub source: u64,
    pub destination: u64,
    pub count: u64,
}

pub fn copy_with_faults(
    operation: nfs_opnum4,
    reader: &File,
    writer: &File,
    range: CopyRange,
    progress: impl FnMut(u64) -> bool,
) -> Result<u64, nfsstat4> {
    let (failure, delay) = crate::operation_faults(operation);
    if let Some(delay) = delay {
        eprintln!("FAULT delaying COPY worker");
        std::thread::sleep(delay);
    }
    failure.map_or_else(|| copy_bytes(reader, writer, range, progress), Err)
}

fn copy_bytes(
    reader: &File,
    writer: &File,
    range: CopyRange,
    mut progress: impl FnMut(u64) -> bool,
) -> Result<u64, nfsstat4> {
    if range.count == 0 {
        return Ok(0);
    }
    let mut buffer = Vec::new();
    let mut copied = 0;
    while copied < range.count {
        if !progress(copied) {
            return Err(nfsstat4_NFS4ERR_OFFLOAD_DENIED);
        }
        let length = (range.count - copied).min(BUFFER_SIZE as u64) as usize;
        // OPEN state may also be serving other requests. Never use sendfile
        // or implicit offsets on those descriptors. Keep cancellation bounded
        // to the same work unit as the buffered path.
        if buffer.is_empty() {
            match vfsi_posix::linux::copy_range_at(
                reader,
                range.source + copied,
                writer,
                range.destination + copied,
                length,
            )
            .map_err(crate::operations::status)?
            {
                Some(n) if n > 0 => {
                    copied += n as u64;
                    if !progress(copied) {
                        return Err(nfsstat4_NFS4ERR_OFFLOAD_DENIED);
                    }
                    continue;
                }
                // Confirm apparent EOF by reading. Some filesystems report
                // zero for an unsupported range even when data is available.
                _ => buffer.resize(length, 0),
            }
        }
        let read = reader
            .read_at(&mut buffer[..length], range.source + copied)
            .map_err(crate::operations::status)?;
        if read == 0 {
            break;
        }
        let mut data = &buffer[..read];
        while !data.is_empty() {
            let written = writer
                .write_at(data, range.destination + copied)
                .map_err(crate::operations::status)?;
            if written == 0 {
                return Err(crate::operations::status(io::ErrorKind::WriteZero.into()));
            }
            copied += written as u64;
            data = &data[written..];
            if !progress(copied) {
                return Err(nfsstat4_NFS4ERR_OFFLOAD_DENIED);
            }
        }
    }
    writer.sync_all().map_err(crate::operations::status)?;
    Ok(copied)
}

struct Job {
    client: u64,
    destination: WireHandle,
    canceled: AtomicBool,
    worker_done: AtomicBool,
    copied: AtomicU64,
    completion: Mutex<Option<nfsstat4>>,
}

#[derive(Default)]
struct Jobs {
    next: u32,
    entries: HashMap<StateKey, Arc<Job>>,
}

fn jobs() -> &'static Mutex<Jobs> {
    static JOBS: OnceLock<Mutex<Jobs>> = OnceLock::new();
    JOBS.get_or_init(|| Mutex::new(Jobs::default()))
}

pub struct Pending {
    worker: WorkerSlot,
    job: Arc<Job>,
    source_cache: Option<Arc<FileCache>>,
    destination_cache: Arc<FileCache>,
    anonymous_destination: bool,
    stateid: stateid4,
    reader: Arc<File>,
    writer: Arc<File>,
    range: CopyRange,
    callback: Route,
    referring: SEQUENCE4args,
    verifier: [u8; 8],
}

pub struct CopyRequest {
    pub client: u64,
    pub destination: WireHandle,
    pub source_cache: Option<Arc<FileCache>>,
    pub destination_cache: Arc<FileCache>,
    pub anonymous_destination: bool,
    pub reader: Arc<File>,
    pub writer: Arc<File>,
    pub range: CopyRange,
    pub callback: Route,
    pub referring: SEQUENCE4args,
    pub verifier: [u8; 8],
}

impl Pending {
    pub fn new(request: CopyRequest, worker: WorkerSlot) -> Result<(stateid4, Self), nfsstat4> {
        let mut jobs = jobs().lock().unwrap();
        if jobs.entries.len() >= OFFLOAD_STATE_LIMIT {
            return Err(nfsstat4_NFS4ERR_OFFLOAD_DENIED);
        }
        jobs.next = jobs
            .next
            .checked_add(1)
            .ok_or(nfsstat4_NFS4ERR_OFFLOAD_DENIED)?;
        let mut key = [0; 12];
        // The high bit distinguishes copy state from open and lock state
        // issued in this boot, whose first eight bytes are the client ID.
        key[..8].copy_from_slice(&(request.client ^ (1u64 << 63)).to_be_bytes());
        key[8..].copy_from_slice(&jobs.next.to_be_bytes());
        let stateid = stateid4 {
            seqid: 1,
            other: key.map(|byte| byte as _),
        };
        let job = Arc::new(Job {
            client: request.client,
            destination: request.destination,
            canceled: AtomicBool::new(false),
            worker_done: AtomicBool::new(false),
            copied: AtomicU64::new(0),
            completion: Mutex::new(None),
        });
        jobs.entries.insert(key, Arc::clone(&job));
        Ok((
            stateid,
            Self {
                worker,
                job,
                source_cache: request.source_cache,
                destination_cache: request.destination_cache,
                anonymous_destination: request.anonymous_destination,
                stateid,
                reader: request.reader,
                writer: request.writer,
                range: request.range,
                callback: request.callback,
                referring: request.referring,
                verifier: request.verifier,
            },
        ))
    }

    pub fn start(self) {
        let job = Arc::clone(&self.job);
        let id = self.stateid;
        if std::thread::Builder::new()
            .name("nfs-copy".into())
            .spawn(move || self.run())
            .is_err()
        {
            *job.completion.lock().unwrap() = Some(nfsstat4_NFS4ERR_RESOURCE);
            worker_finished(id);
        }
    }

    fn run(self) {
        let result = copy_with_faults(
            crate::faults::COPY_WORKER,
            &self.reader,
            &self.writer,
            self.range,
            |copied| {
                self.job.copied.store(copied, Ordering::Release);
                !self.job.canceled.load(Ordering::Acquire)
            },
        );
        if self.job.copied.load(Ordering::Acquire) != 0 {
            if let Some(cache) = self.source_cache.as_ref() {
                cache.remember_anonymous_data();
            }
            if self.anonymous_destination {
                self.destination_cache.remember_anonymous_data();
            }
            self.destination_cache.observe_attributes(&self.writer);
        }
        // A completed worker frees capacity even if CB_OFFLOAD is still pending.
        drop(self.worker);
        let status = result.err().unwrap_or(nfsstat4_NFS4_OK);
        if !self.callback.usable() {
            acknowledge(self.stateid);
        } else {
            *self.job.completion.lock().unwrap() = Some(status);
            if !self.job.canceled.load(Ordering::Acquire)
                && crate::operation_fault(crate::faults::OFFLOAD_CALLBACK).is_none()
                && !self.job.canceled.load(Ordering::Acquire)
            {
                self.callback.notify(Notification {
                    referring: Some(self.referring),
                    destination: self.job.destination,
                    stateid: self.stateid,
                    kind: NotificationKind::Offload {
                        copied: self.job.copied.load(Ordering::Acquire),
                        status,
                        verifier: self.verifier,
                        retries: 0,
                    },
                });
            }
        }
        worker_finished(self.stateid);
    }
}

// Serialize the final cancellation check with cancel and expire_clients.
// Whichever runs last must reclaim the canceled job's slot.
fn worker_finished(id: stateid4) {
    let mut jobs = jobs().lock().unwrap();
    let key = key(id);
    if let Some(job) = jobs.entries.get(&key) {
        if job.canceled.load(Ordering::Acquire) {
            jobs.entries.remove(&key);
        } else {
            job.worker_done.store(true, Ordering::Release);
        }
    }
}

fn key(id: stateid4) -> StateKey {
    id.other.map(|byte| byte.to_ne_bytes()[0])
}

fn find<'a>(
    jobs: &'a Jobs,
    client: u64,
    file: &WireHandle,
    id: stateid4,
) -> Result<&'a Job, nfsstat4> {
    if id.seqid != 1 {
        return Err(nfsstat4_NFS4ERR_BAD_STATEID);
    }
    jobs.entries
        .get(&key(id))
        .filter(|job| {
            job.client == client
                && job.destination == *file
                && !job.canceled.load(Ordering::Acquire)
        })
        .map(Arc::as_ref)
        .ok_or(nfsstat4_NFS4ERR_BAD_STATEID)
}

pub fn status(
    client: u64,
    file: &WireHandle,
    id: stateid4,
) -> Result<(u64, Option<nfsstat4>), nfsstat4> {
    let jobs = jobs().lock().unwrap();
    let job = find(&jobs, client, file, id)?;
    let completion = *job.completion.lock().unwrap();
    Ok((job.copied.load(Ordering::Acquire), completion))
}

pub fn cancel(client: u64, file: &WireHandle, id: stateid4) -> Result<(), nfsstat4> {
    let mut jobs = jobs().lock().unwrap();
    let job = find(&jobs, client, file, id)?;
    job.canceled.store(true, Ordering::Release);
    let complete = job.worker_done.load(Ordering::Acquire);
    if complete {
        jobs.entries.remove(&key(id));
    }
    Ok(())
}

pub fn awaiting_acknowledgement(id: stateid4) -> bool {
    jobs()
        .lock()
        .unwrap()
        .entries
        .get(&key(id))
        .is_some_and(|job| !job.canceled.load(Ordering::Acquire))
}

pub fn acknowledge(id: stateid4) {
    jobs().lock().unwrap().entries.remove(&key(id));
}

pub fn expire_clients(clients: &[u64]) {
    if clients.is_empty() {
        return;
    }
    jobs().lock().unwrap().entries.retain(|_, job| {
        if clients.contains(&job.client) {
            job.canceled.store(true, Ordering::Release);
            !job.worker_done.load(Ordering::Acquire)
        } else {
            true
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canceled_jobs_release_capacity_in_either_completion_order() {
        let client = u64::MAX;
        let destination = [0; crate::export::WIRE_HANDLE_SIZE];
        let id = stateid4 {
            seqid: 1,
            other: [0; 12],
        };
        for finish_first in [false, true] {
            for expire in [false, true] {
                let job = Arc::new(Job {
                    client,
                    destination,
                    canceled: AtomicBool::new(false),
                    worker_done: AtomicBool::new(false),
                    copied: AtomicU64::new(0),
                    completion: Mutex::new(None),
                });
                jobs().lock().unwrap().entries.insert(key(id), job);
                if finish_first {
                    worker_finished(id);
                    assert!(awaiting_acknowledgement(id));
                }
                if expire {
                    expire_clients(&[client]);
                } else {
                    cancel(client, &destination, id).unwrap();
                }
                if !finish_first {
                    assert!(jobs().lock().unwrap().entries.contains_key(&key(id)));
                    worker_finished(id);
                }
                assert!(!jobs().lock().unwrap().entries.contains_key(&key(id)));
            }
        }
    }
}
