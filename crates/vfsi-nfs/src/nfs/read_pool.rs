//! Bounded, ordered read-ahead across independent NFS sessions.

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use vfsi_core::ScalarExt;

use vfsi_core::{AttrMask, FsObjId, IoResult, api::AttrsOptions};
use vfsi_sync::{FsClient, OpenFile, OpenFlags, OpenOp, StreamCompletion, VfsiExt};

use super::{NfsClientBuilder, NfsVecFs};

/// Configure how far [`NfsReadPool`] reads ahead and how much data it buffers.
///
/// The pool limits outstanding ranges to the number of whole chunks that
/// fit in the buffer budget, up to [`Self::max_in_flight`]. It starts at
/// most one worker per outstanding range. The getters report the requested
/// settings even when the pool uses fewer workers.
///
/// ```
/// use std::num::NonZeroUsize;
/// # use vfsi_nfs::NfsReadPoolOptions;
///
/// let options = NfsReadPoolOptions::new()
///     .with_worker_count(NonZeroUsize::new(2).unwrap())
///     .with_chunk_size(NonZeroUsize::new(256 * 1024).unwrap());
/// assert_eq!(options.worker_count(), 2);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use = "configuration and requests have no effect until used"]
pub struct NfsReadPoolOptions {
    worker_count: usize,
    chunk_size: usize,
    max_in_flight: usize,
    max_buffered_bytes: usize,
}

impl NfsReadPoolOptions {
    /// Start with four workers, 1 MiB chunks, up to eight outstanding ranges,
    /// and a 16 MiB buffer budget.
    pub const fn new() -> Self {
        Self {
            worker_count: 4,
            chunk_size: 1024 * 1024,
            max_in_flight: 8,
            max_buffered_bytes: 16 * 1024 * 1024,
        }
    }

    /// Set the maximum number of workers. Each worker uses its own NFS session.
    pub const fn with_worker_count(mut self, count: std::num::NonZeroUsize) -> Self {
        self.worker_count = count.get();
        self
    }

    /// Set the maximum number of bytes to request per range.
    pub const fn with_chunk_size(mut self, bytes: std::num::NonZeroUsize) -> Self {
        self.chunk_size = bytes.get();
        self
    }

    /// Maximum scheduled ranges not yet delivered to the callback.
    pub const fn with_max_in_flight(mut self, count: std::num::NonZeroUsize) -> Self {
        self.max_in_flight = count.get();
        self
    }

    /// Limit the total bytes in completed and in-progress range buffers.
    ///
    /// Connecting the pool fails if the budget cannot hold one full chunk.
    pub const fn with_max_buffered_bytes(mut self, bytes: usize) -> Self {
        self.max_buffered_bytes = bytes;
        self
    }

    /// Return the requested worker count before applying the other limits.
    pub const fn worker_count(self) -> usize {
        self.worker_count
    }

    /// Return the configured chunk size in bytes.
    pub const fn chunk_size(self) -> usize {
        self.chunk_size
    }

    /// Return the requested limit on outstanding ranges.
    pub const fn max_in_flight(self) -> usize {
        self.max_in_flight
    }

    /// Return the buffer budget in bytes.
    pub const fn max_buffered_bytes(self) -> usize {
        self.max_buffered_bytes
    }

    fn effective(self) -> IoResult<(usize, usize)> {
        if self.max_buffered_bytes < self.chunk_size {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        let in_flight = self
            .max_in_flight
            .min(self.max_buffered_bytes / self.chunk_size);
        Ok((self.worker_count.min(in_flight), in_flight))
    }
}

impl Default for NfsReadPoolOptions {
    fn default() -> Self {
        Self::new()
    }
}

enum WorkerCommand {
    Start {
        stream_id: u64,
        path: PathBuf,
    },
    Read {
        stream_id: u64,
        index: u64,
        offset: u64,
        length: usize,
    },
    Finish {
        stream_id: u64,
    },
    Shutdown,
}

struct StreamFile {
    identity: Option<FsObjId>,
    size: Option<u64>,
}

enum WorkerEvent {
    Ready {
        worker: usize,
        result: IoResult<crate::session::ServerIdentity>,
    },
    Started {
        stream_id: u64,
        worker: usize,
        result: IoResult<StreamFile>,
    },
    Chunk {
        stream_id: u64,
        worker: usize,
        index: u64,
        offset: u64,
        result: IoResult<Vec<u8>>,
    },
    Finished {
        stream_id: u64,
        worker: usize,
        result: IoResult<()>,
    },
    Stopped {
        worker: usize,
    },
}

/// Reusable bounded pool that pipelines positional reads over separate NFS sessions.
///
/// The pool owns one persistent connection per worker. Before fetching ranges,
/// it verifies that the workers opened the same server object. It uses one
/// worker when a server omits object identity. Concurrent in-place changes
/// may still be observed by independent range reads.
pub struct NfsReadPool {
    commands: Vec<Sender<WorkerCommand>>,
    events: Receiver<WorkerEvent>,
    threads: Vec<JoinHandle<()>>,
    options: NfsReadPoolOptions,
    effective_workers: usize,
    effective_in_flight: usize,
    worker_alive: Vec<bool>,
    next_stream_id: u64,
}

impl std::fmt::Debug for NfsReadPool {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NfsReadPool")
            .field("options", &self.options)
            .field("workers", &self.effective_workers)
            .field("max_in_flight", &self.effective_in_flight)
            .finish_non_exhaustive()
    }
}

impl NfsReadPool {
    pub(super) fn connect(
        builder: NfsClientBuilder,
        options: NfsReadPoolOptions,
    ) -> IoResult<Self> {
        let (worker_count, in_flight) = options.effective()?;
        let (event_tx, events) = mpsc::channel();
        let ready_workers = reserve_worker_slots(worker_count)?;
        // Install the owner before starting threads. A later spawn error drops
        // the pool, shutting down and joining workers that already started.
        let mut pool = Self {
            commands: reserve_worker_slots(worker_count)?,
            events,
            threads: reserve_worker_slots(worker_count)?,
            options,
            effective_workers: worker_count,
            effective_in_flight: in_flight,
            worker_alive: reserve_worker_slots(worker_count)?,
            next_stream_id: 1,
        };
        let pool_id = crate::session::next_client_token();
        for worker in 0..worker_count {
            // Start and Finish are separate phases and the in-flight window
            // bounds queued reads. Allocate queue nodes only when needed.
            let (command_tx, command_rx) = mpsc::channel();
            let worker_builder = builder.pool_member(pool_id, worker);
            let worker_events = event_tx.clone();
            let run_events = worker_events.clone();
            let thread = spawn_worker_thread(worker, worker_events, move || {
                worker_main(worker, worker_builder, command_rx, run_events)
            })
            .map_err(|error| {
                vfsi_core::internal::errors::transport(
                    vfsi_core::TransportKind::Other,
                    format!("failed to spawn read worker: {error}"),
                )
            })?;
            pool.commands.push(command_tx);
            pool.threads.push(thread);
            pool.worker_alive.push(true);
        }
        drop(event_tx);

        pool.wait_for_startup(ready_workers, Path::new(builder.host.as_ref()))?;
        Ok(pool)
    }

    fn wait_for_startup(&mut self, mut ready_workers: Vec<bool>, host: &Path) -> IoResult<()> {
        let mut first_error = None;
        let mut server: Option<crate::session::ServerIdentity> = None;
        let worker_count = self.effective_workers;
        ready_workers.resize(worker_count, false);
        for _ in 0..worker_count {
            match self.events.recv() {
                Ok(WorkerEvent::Ready { worker, result })
                    if worker < worker_count && !ready_workers[worker] =>
                {
                    ready_workers[worker] = true;
                    match result {
                        Ok(identity) => {
                            if server
                                .as_ref()
                                .is_some_and(|first| !first.matches_server(&identity))
                            {
                                first_error.get_or_insert_with(|| {
                                    vfsi_core::internal::errors::with_context(
                                        std::io::Error::from_raw_os_error(libc::ESTALE),
                                        "read pool server identity",
                                        host,
                                    )
                                });
                            }
                            server.get_or_insert(identity);
                        }
                        Err(error) => {
                            self.worker_alive[worker] = false;
                            first_error.get_or_insert(error);
                        }
                    }
                }
                Ok(WorkerEvent::Stopped { worker }) if worker < worker_count => {
                    self.worker_alive[worker] = false;
                    first_error.get_or_insert_with(|| {
                        vfsi_core::internal::errors::transport(
                            vfsi_core::TransportKind::Other,
                            format!("read worker {worker} stopped during startup"),
                        )
                    });
                }
                Ok(_) => {
                    first_error.get_or_insert_with(|| {
                        vfsi_core::internal::errors::transport(
                            vfsi_core::TransportKind::Other,
                            "read worker sent an invalid startup response",
                        )
                    });
                }
                Err(_) => {
                    first_error.get_or_insert_with(|| {
                        vfsi_core::internal::errors::transport(
                            vfsi_core::TransportKind::Other,
                            "read worker startup channel closed",
                        )
                    });
                    break;
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    /// Stream a file in order while independent sessions fetch ranges ahead.
    ///
    /// Return `Ok(std::ops::ControlFlow::Break(()))` to cancel successfully. Callback errors propagate.
    /// Cancellation waits for already-scheduled reads to finish before
    /// returning, so outstanding memory remains bounded by the configured
    /// in-flight and byte limits. Range errors are encountered in file order.
    /// The callback must not reenter this pool.
    pub fn read_stream(
        &mut self,
        path: impl AsRef<Path>,
        mut callback: impl FnMut(u64, &[u8]) -> IoResult<std::ops::ControlFlow<()>>,
    ) -> IoResult<StreamCompletion> {
        let path = path.as_ref().to_path_buf();
        let stream_id = self.next_stream_id;
        self.next_stream_id = self.next_stream_id.wrapping_add(1).max(1);

        // One slot per worker makes membership and duplicate checks constant
        // time. Reuse the slots for cleanup after all start replies arrive.
        let mut awaiting = vec![false; self.effective_workers];
        let mut remaining = 0;
        let mut primary_error = None;
        for (worker, command) in self.commands.iter().enumerate() {
            if command
                .send(WorkerCommand::Start {
                    stream_id,
                    path: path.clone(),
                })
                .is_ok()
            {
                awaiting[worker] = true;
                remaining += 1;
            } else {
                self.worker_alive[worker] = false;
                primary_error.get_or_insert_with(|| {
                    vfsi_core::internal::errors::transport(
                        vfsi_core::TransportKind::Other,
                        "read worker stopped before stream start",
                    )
                });
            }
        }

        let mut file_size = None;
        let mut identity = None;
        let mut all_identities = true;
        while remaining != 0 {
            match self.events.recv() {
                Ok(WorkerEvent::Started {
                    stream_id: result_stream,
                    worker,
                    result,
                }) if result_stream == stream_id && awaiting.get(worker) == Some(&true) => {
                    remaining -= 1;
                    awaiting[worker] = false;
                    match result {
                        Ok(file) => {
                            match (worker, file.size) {
                                (0, Some(size)) => file_size = Some(size),
                                (1.., None) => {}
                                _ => {
                                    primary_error.get_or_insert_with(|| {
                                        vfsi_core::internal::errors::invalid_reply(
                                            "invalid read worker file-size response",
                                        )
                                    });
                                }
                            }
                            if let Some(opened) = file.identity {
                                if *identity.get_or_insert(opened) != opened {
                                    primary_error.get_or_insert_with(|| {
                                        vfsi_core::internal::errors::with_context(
                                            std::io::Error::from_raw_os_error(libc::ESTALE),
                                            "read_stream_pipelined",
                                            &path,
                                        )
                                    });
                                }
                            } else {
                                all_identities = false;
                            }
                        }
                        Err(error) => {
                            primary_error.get_or_insert(vfsi_core::internal::errors::with_context(
                                error,
                                "read_stream_pipelined",
                                &path,
                            ));
                        }
                    }
                }
                Ok(WorkerEvent::Stopped { worker }) if awaiting.get(worker) == Some(&true) => {
                    remaining -= 1;
                    awaiting[worker] = false;
                    self.worker_alive[worker] = false;
                    primary_error.get_or_insert_with(|| {
                        vfsi_core::internal::errors::transport(
                            vfsi_core::TransportKind::Other,
                            format!("read worker {worker} stopped during stream start"),
                        )
                    });
                }
                Ok(_) => {
                    primary_error.get_or_insert_with(|| {
                        vfsi_core::internal::errors::transport(
                            vfsi_core::TransportKind::Other,
                            "read worker sent an unexpected stream response",
                        )
                    });
                }
                Err(_) => {
                    primary_error.get_or_insert_with(|| {
                        vfsi_core::internal::errors::transport(
                            vfsi_core::TransportKind::Other,
                            "read worker channel closed during stream start",
                        )
                    });
                    break;
                }
            }
        }

        if primary_error.is_none() && file_size.is_none() {
            primary_error = Some(vfsi_core::internal::errors::transport(
                vfsi_core::TransportKind::Other,
                "read worker omitted file size",
            ));
        }
        let (workers, in_flight) = if all_identities || self.effective_workers == 1 {
            (self.effective_workers, self.effective_in_flight)
        } else {
            (1, 1)
        };
        let size = file_size.unwrap_or(0);
        let chunk_size = self.options.chunk_size;
        let total_ranges = if size == 0 {
            0
        } else {
            size.div_ceil(chunk_size as u64)
        };
        let mut next_job = 0u64;
        let mut next_delivery = 0u64;
        let mut jobs = BTreeMap::<u64, usize>::new();
        let mut pending = BTreeMap::new();
        let mut prefetch_failed = false;
        let mut cancelled = false;
        let mut callback_error = None;
        let mut callback_panic = None;

        while primary_error.is_none() && !cancelled && next_delivery < total_ranges {
            while !prefetch_failed
                && next_job < total_ranges
                && next_job.saturating_sub(next_delivery) < in_flight as u64
            {
                let offset = next_job
                    .checked_mul(chunk_size as u64)
                    .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EOVERFLOW))?;
                let length = (size - offset).min(chunk_size as u64) as usize;
                let worker = (next_job % workers as u64) as usize;
                if self.commands[worker]
                    .send(WorkerCommand::Read {
                        stream_id,
                        index: next_job,
                        offset,
                        length,
                    })
                    .is_err()
                {
                    primary_error = Some(vfsi_core::internal::errors::transport(
                        vfsi_core::TransportKind::Other,
                        format!("read worker {worker} stopped before range {next_job}"),
                    ));
                    self.worker_alive[worker] = false;
                    break;
                }
                jobs.insert(next_job, worker);
                next_job += 1;
            }
            if primary_error.is_some() {
                break;
            }

            match self.events.recv() {
                Ok(WorkerEvent::Chunk {
                    stream_id: result_stream,
                    worker,
                    index,
                    offset,
                    result,
                }) if result_stream == stream_id => {
                    if jobs.remove(&index) != Some(worker) {
                        primary_error.get_or_insert_with(|| {
                            vfsi_core::internal::errors::transport(
                                vfsi_core::TransportKind::Other,
                                "read worker returned an unassigned range",
                            )
                        });
                        continue;
                    }
                    let result = result.and_then(|data| {
                        let expected_offset = index.saturating_mul(chunk_size as u64);
                        if expected_offset >= size {
                            return Err(vfsi_core::internal::errors::transport(
                                vfsi_core::TransportKind::Other,
                                format!("worker returned out-of-range index {index}"),
                            ));
                        }
                        let expected_len = (size - expected_offset).min(chunk_size as u64) as usize;
                        if offset != expected_offset || data.len() != expected_len {
                            return Err(vfsi_core::internal::errors::transport(
                                vfsi_core::TransportKind::Other,
                                format!("worker returned malformed range {index}"),
                            ));
                        }
                        Ok(data)
                    });
                    // All earlier ranges have already been dispatched. Stop
                    // scheduling at the first known failure and let the
                    // ordered consumer reach that slot before reporting it.
                    prefetch_failed |= result.is_err();
                    if pending.insert(index, result).is_some() {
                        primary_error = Some(vfsi_core::internal::errors::transport(
                            vfsi_core::TransportKind::Other,
                            format!("worker returned range {index} more than once"),
                        ));
                        continue;
                    }
                    while let Some(result) = pending.remove(&next_delivery) {
                        let data = match result {
                            Ok(data) => data,
                            Err(error) => {
                                primary_error = Some(vfsi_core::internal::errors::with_context(
                                    error,
                                    "read_stream_pipelined",
                                    &path,
                                ));
                                break;
                            }
                        };
                        let start = next_delivery * chunk_size as u64;
                        match catch_unwind(AssertUnwindSafe(|| callback(start, &data))) {
                            Ok(Ok(std::ops::ControlFlow::Continue(()))) => next_delivery += 1,
                            Ok(Ok(std::ops::ControlFlow::Break(()))) => {
                                next_delivery += 1;
                                cancelled = true;
                                break;
                            }
                            Ok(Err(error)) => {
                                callback_error = Some(error);
                                next_delivery += 1;
                                cancelled = true;
                                break;
                            }
                            Err(payload) => {
                                callback_panic = Some(payload);
                                next_delivery += 1;
                                cancelled = true;
                                break;
                            }
                        }
                    }
                }
                Ok(WorkerEvent::Stopped { worker }) if worker < self.effective_workers => {
                    self.worker_alive[worker] = false;
                    jobs.retain(|_, assigned| *assigned != worker);
                    primary_error.get_or_insert_with(|| {
                        vfsi_core::internal::errors::transport(
                            vfsi_core::TransportKind::Other,
                            format!("read worker {worker} stopped during range reads"),
                        )
                    });
                }
                Ok(_) => {
                    primary_error.get_or_insert_with(|| {
                        vfsi_core::internal::errors::transport(
                            vfsi_core::TransportKind::Other,
                            "read worker sent an unexpected range response",
                        )
                    });
                }
                Err(_) => {
                    primary_error.get_or_insert_with(|| {
                        vfsi_core::internal::errors::transport(
                            vfsi_core::TransportKind::Other,
                            "read worker channel closed during range reads",
                        )
                    });
                    break;
                }
            }
        }

        // Stop scheduling after cancellation/failure, but drain every request
        // already sent before closing worker descriptors.
        while !jobs.is_empty() {
            match self.events.recv() {
                Ok(WorkerEvent::Chunk {
                    stream_id: result_stream,
                    worker,
                    index,
                    result,
                    ..
                }) if result_stream == stream_id => {
                    if jobs.remove(&index) != Some(worker) {
                        primary_error.get_or_insert_with(|| {
                            vfsi_core::internal::errors::transport(
                                vfsi_core::TransportKind::Other,
                                "read worker returned an unassigned range while draining",
                            )
                        });
                        continue;
                    }
                    if primary_error.is_none()
                        && let Err(error) = result
                    {
                        primary_error = Some(vfsi_core::internal::errors::with_context(
                            error,
                            "read_stream_pipelined",
                            &path,
                        ));
                    }
                }
                Ok(WorkerEvent::Stopped { worker }) if worker < self.effective_workers => {
                    self.worker_alive[worker] = false;
                    jobs.retain(|_, assigned| *assigned != worker);
                    primary_error.get_or_insert_with(|| {
                        vfsi_core::internal::errors::transport(
                            vfsi_core::TransportKind::Other,
                            format!("read worker {worker} stopped while draining"),
                        )
                    });
                }
                Ok(_) => {
                    primary_error.get_or_insert_with(|| {
                        vfsi_core::internal::errors::transport(
                            vfsi_core::TransportKind::Other,
                            "read worker sent an unexpected drain response",
                        )
                    });
                }
                Err(_) => {
                    primary_error.get_or_insert_with(|| {
                        vfsi_core::internal::errors::transport(
                            vfsi_core::TransportKind::Other,
                            "read worker channel closed while draining",
                        )
                    });
                    break;
                }
            }
        }

        let close_error = self.finish_stream(stream_id, &mut awaiting);
        if let Some(payload) = callback_panic {
            std::panic::resume_unwind(payload);
        }
        // A callback failure starts cancellation. Later prefetch/drain or
        // cleanup errors must not replace its original cause.
        if let Some(error) = callback_error {
            return Err(error);
        }
        if cancelled {
            return Ok(StreamCompletion::Stopped {
                next_offset: next_delivery.saturating_mul(chunk_size as u64).min(size),
            });
        }
        if let Some(error) = primary_error {
            return Err(error);
        }
        close_error.map(|()| StreamCompletion::Complete)
    }

    fn finish_stream(&mut self, stream_id: u64, awaiting: &mut [bool]) -> IoResult<()> {
        let mut error = None;
        let mut remaining = 0;
        // A failed Start send or a stopped worker already cleared worker_alive.
        for (worker, slot) in awaiting.iter_mut().enumerate() {
            *slot = false;
            if !self.worker_alive[worker] {
                continue;
            }
            if self.commands[worker]
                .send(WorkerCommand::Finish { stream_id })
                .is_err()
            {
                self.worker_alive[worker] = false;
                error.get_or_insert_with(|| {
                    vfsi_core::internal::errors::transport(
                        vfsi_core::TransportKind::Other,
                        "read worker stopped before stream cleanup",
                    )
                });
            } else {
                *slot = true;
                remaining += 1;
            }
        }
        while remaining != 0 {
            match self.events.recv() {
                Ok(WorkerEvent::Finished {
                    stream_id: result_stream,
                    worker,
                    result,
                }) if result_stream == stream_id && awaiting.get(worker) == Some(&true) => {
                    remaining -= 1;
                    awaiting[worker] = false;
                    if let Err(close_error) = result {
                        error.get_or_insert(close_error);
                    }
                }
                Ok(WorkerEvent::Stopped { worker }) if awaiting.get(worker) == Some(&true) => {
                    remaining -= 1;
                    awaiting[worker] = false;
                    self.worker_alive[worker] = false;
                    error.get_or_insert_with(|| {
                        vfsi_core::internal::errors::transport(
                            vfsi_core::TransportKind::Other,
                            format!("read worker {worker} stopped during cleanup"),
                        )
                    });
                }
                Ok(_) => {
                    error.get_or_insert_with(|| {
                        vfsi_core::internal::errors::transport(
                            vfsi_core::TransportKind::Other,
                            "read worker sent an unexpected cleanup response",
                        )
                    });
                }
                Err(_) => {
                    error.get_or_insert_with(|| {
                        vfsi_core::internal::errors::transport(
                            vfsi_core::TransportKind::Other,
                            "read worker channel closed during cleanup",
                        )
                    });
                    self.worker_alive.fill(false);
                    break;
                }
            }
        }
        error.map_or(Ok(()), Err)
    }
}

impl Drop for NfsReadPool {
    fn drop(&mut self) {
        for command in &self.commands {
            let _ = command.send(WorkerCommand::Shutdown);
        }
        self.commands.clear();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

fn reserve_worker_slots<T>(count: usize) -> IoResult<Vec<T>> {
    let mut slots = Vec::new();
    slots
        .try_reserve_exact(count)
        .map_err(|_| std::io::Error::from_raw_os_error(libc::ENOMEM))?;
    Ok(slots)
}

fn spawn_worker_thread(
    worker: usize,
    events: mpsc::Sender<WorkerEvent>,
    run: impl FnOnce() + Send + 'static,
) -> IoResult<JoinHandle<()>> {
    thread::Builder::new()
        .name(format!("vnfs-read-pool-{worker}"))
        .spawn(move || {
            let panic_events = events.clone();
            if catch_unwind(AssertUnwindSafe(run)).is_err() {
                let _ = panic_events.send(WorkerEvent::Stopped { worker });
            }
        })
}

fn worker_main(
    worker: usize,
    builder: NfsClientBuilder,
    commands: Receiver<WorkerCommand>,
    events: mpsc::Sender<WorkerEvent>,
) {
    let backend = match builder.connect() {
        Ok(backend) => backend,
        Err(error) => {
            let _ = events.send(WorkerEvent::Ready {
                worker,
                result: Err(error),
            });
            return;
        }
    };
    if events
        .send(WorkerEvent::Ready {
            worker,
            result: Ok(backend.nfs.server_identity().clone()),
        })
        .is_err()
    {
        return;
    }

    let client = FsClient::new(backend);
    let mut active: Option<(u64, OpenFile<NfsVecFs>)> = None;
    while let Ok(command) = commands.recv() {
        match command {
            WorkerCommand::Start { stream_id, path } => {
                let result = (|| {
                    if active.is_some() {
                        return Err(std::io::Error::from_raw_os_error(libc::EBUSY));
                    }
                    let (file, started) = open_stream_file(
                        || {
                            vfsi_core::api::internal::open_one(
                                &client,
                                OpenOp::for_positioned_io(&path, OpenFlags::READ),
                            )
                        },
                        |file| {
                            let mut fields = AttrMask::identity();
                            if worker == 0 {
                                fields |= AttrMask::SIZE;
                            }
                            let attrs = client.attrs_with(
                                vfsi_core::Target::opened(file),
                                AttrsOptions::new().with_fields(fields),
                            )?;
                            let size = if worker == 0 {
                                Some(attrs.len().ok_or_else(|| {
                                    std::io::Error::from(std::io::ErrorKind::Unsupported)
                                })?)
                            } else {
                                None
                            };
                            Ok(StreamFile {
                                identity: attrs.fs_obj_id(),
                                size,
                            })
                        },
                        |file| file.close(),
                    )?;
                    active = Some((stream_id, file));
                    Ok(started)
                })();
                let _ = events.send(WorkerEvent::Started {
                    stream_id,
                    worker,
                    result,
                });
            }
            WorkerCommand::Read {
                stream_id,
                index,
                offset,
                length,
            } => {
                let result = match active.as_ref() {
                    Some((active_id, file)) if *active_id == stream_id => {
                        read_range(&client, file, offset, length)
                    }
                    _ => Err(std::io::Error::from_raw_os_error(
                        (vfsi_core::ERR_EBADF) as i32,
                    )),
                };
                let _ = events.send(WorkerEvent::Chunk {
                    stream_id,
                    worker,
                    index,
                    offset,
                    result,
                });
            }
            WorkerCommand::Finish { stream_id } => {
                let result = match active.take() {
                    Some((active_id, file)) if active_id == stream_id => file.close(),
                    Some(active_file) => {
                        active = Some(active_file);
                        Err(std::io::Error::from(std::io::ErrorKind::InvalidInput))
                    }
                    None => Ok(()),
                };
                let _ = events.send(WorkerEvent::Finished {
                    stream_id,
                    worker,
                    result,
                });
            }
            WorkerCommand::Shutdown => {
                if let Some((_, file)) = active.take() {
                    let _ = file.close();
                }
                return;
            }
        }
    }
    if let Some((_, file)) = active.take() {
        let _ = file.close();
    }
}

fn open_stream_file<T, M>(
    open: impl FnOnce() -> IoResult<T>,
    measure: impl FnOnce(&T) -> IoResult<M>,
    close: impl FnOnce(T) -> IoResult<()>,
) -> IoResult<(T, M)> {
    let file = open()?;
    match measure(&file) {
        Ok(metadata) => Ok((file, metadata)),
        Err(error) => {
            let _ = close(file);
            Err(error)
        }
    }
}

fn read_range(
    client: &FsClient<NfsVecFs>,
    file: &OpenFile<NfsVecFs>,
    offset: u64,
    length: usize,
) -> IoResult<Vec<u8>> {
    let mut data = vfsi_core::internal::zeroed_read_buffer(length)?;
    let mut filled = 0;
    while filled < length {
        let current_offset = offset
            .checked_add(filled as u64)
            .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EOVERFLOW))?;
        let results = client
            .vread_ops(
                [vfsi_core::api::ReadOp::into(
                    file,
                    current_offset,
                    &mut data[filled..],
                )],
                vfsi_core::api::ReadOptions::new()
                    .with_max_total_bytes(std::num::NonZeroUsize::new(length - filled).unwrap()),
            )
            .map_err(vfsi_core::IndexedError::into_cause)?;
        let count = results[0].bytes_read();
        if count == 0 {
            return Err(vfsi_core::internal::errors::with_context(
                std::io::Error::from_raw_os_error(libc::EIO),
                "read_pipeline",
                file.path(),
            ));
        }
        filled += count;
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::{NfsReadPoolOptions, WorkerEvent, spawn_worker_thread};
    use std::sync::mpsc;

    #[test]
    fn worker_startup_rejects_a_mixed_server_identity() {
        use super::{NfsReadPool, WorkerCommand};
        use crate::session::ServerIdentity;

        for (scope, owner, mismatch) in [
            (b"scope".as_slice(), b"owner".as_slice(), false),
            (b"other".as_slice(), b"owner".as_slice(), true),
            (b"scope".as_slice(), b"other".as_slice(), true),
        ] {
            let (first, first_requests) = mpsc::channel();
            let (second, second_requests) = mpsc::channel();
            let (send, events) = mpsc::channel();
            for (worker, identity) in [
                (0, ServerIdentity::test_identity(b"scope", b"owner")),
                (1, ServerIdentity::test_identity(scope, owner)),
            ] {
                send.send(WorkerEvent::Ready {
                    worker,
                    result: Ok(identity),
                })
                .unwrap();
            }
            let mut pool = NfsReadPool {
                commands: vec![first, second],
                events,
                threads: Vec::new(),
                options: NfsReadPoolOptions::new(),
                effective_workers: 2,
                effective_in_flight: 2,
                worker_alive: vec![true; 2],
                next_stream_id: 1,
            };
            let result =
                pool.wait_for_startup(Vec::with_capacity(2), std::path::Path::new("server"));
            if mismatch {
                assert_eq!(
                    vfsi_core::native_status(&result.unwrap_err()),
                    Some(vfsi_core::StatusCode::Errno(libc::ESTALE as u32))
                );
            } else {
                result.unwrap();
            }
            drop(pool);
            for requests in [first_requests, second_requests] {
                assert!(matches!(requests.try_recv(), Ok(WorkerCommand::Shutdown)));
            }
        }
    }

    #[test]
    fn a_prefetched_error_cannot_overtake_an_earlier_range() {
        use super::{FsObjId, NfsReadPool, StreamCompletion, StreamFile, WorkerCommand};
        use std::num::NonZeroUsize;
        use std::ops::ControlFlow;

        for stopped in [false, true] {
            let (first, first_requests) = mpsc::channel();
            let (second, second_requests) = mpsc::channel();
            let (send, events) = mpsc::channel();
            for worker in 0..2 {
                send.send(WorkerEvent::Started {
                    stream_id: 1,
                    worker,
                    result: Ok(StreamFile {
                        identity: Some(FsObjId::new(1, 2)),
                        size: (worker == 0).then_some(4),
                    }),
                })
                .unwrap();
            }
            send.send(WorkerEvent::Chunk {
                stream_id: 1,
                worker: 1,
                index: 1,
                offset: 1,
                result: Err(std::io::Error::from_raw_os_error(libc::EIO)),
            })
            .unwrap();
            send.send(WorkerEvent::Chunk {
                stream_id: 1,
                worker: 0,
                index: 0,
                offset: 0,
                result: Ok(vec![b'a']),
            })
            .unwrap();
            for worker in 0..2 {
                send.send(WorkerEvent::Finished {
                    stream_id: 1,
                    worker,
                    result: Ok(()),
                })
                .unwrap();
            }
            drop(send);
            let mut pool = NfsReadPool {
                commands: vec![first, second],
                events,
                threads: Vec::new(),
                options: NfsReadPoolOptions::new().with_chunk_size(NonZeroUsize::new(1).unwrap()),
                effective_workers: 2,
                effective_in_flight: 2,
                worker_alive: vec![true; 2],
                next_stream_id: 1,
            };
            let mut delivered = Vec::new();
            let result = pool.read_stream("/file", |offset, data| {
                assert_eq!(offset, 0);
                delivered.extend_from_slice(data);
                Ok(if stopped {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                })
            });
            assert_eq!(delivered, b"a");
            if stopped {
                assert_eq!(
                    result.unwrap(),
                    StreamCompletion::Stopped { next_offset: 1 }
                );
            } else {
                assert_eq!(
                    vfsi_core::native_status(&result.unwrap_err()),
                    Some(vfsi_core::StatusCode::Errno(libc::EIO as u32))
                );
            }
            for (index, requests) in [first_requests, second_requests].into_iter().enumerate() {
                let calls: Vec<_> = requests.try_iter().collect();
                assert!(matches!(
                    calls.as_slice(),
                    [
                        WorkerCommand::Start { .. },
                        WorkerCommand::Read { index: range, .. },
                        WorkerCommand::Finish { .. },
                    ] if *range == index as u64
                ));
            }
            assert!(pool.events.try_recv().is_err());
        }
    }

    #[test]
    fn callback_outcome_survives_later_prefetch_and_close_failures() {
        use super::{NfsReadPool, WorkerCommand};
        for (failed_prefetch, stopped) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let (commands, requests) = mpsc::channel();
            let (send, events) = mpsc::channel();
            send.send(WorkerEvent::Started {
                stream_id: 1,
                worker: 0,
                result: Ok(super::StreamFile {
                    identity: None,
                    size: Some(2),
                }),
            })
            .unwrap();
            for index in 0..2 {
                send.send(WorkerEvent::Chunk {
                    stream_id: 1,
                    worker: 0,
                    index,
                    offset: index,
                    result: if index == 1 && failed_prefetch {
                        Err(std::io::Error::from_raw_os_error(libc::EIO))
                    } else {
                        Ok(vec![b'x'])
                    },
                })
                .unwrap();
            }
            send.send(WorkerEvent::Finished {
                stream_id: 1,
                worker: 0,
                result: Err(std::io::Error::from_raw_os_error(libc::EBADF)),
            })
            .unwrap();
            let mut pool = NfsReadPool {
                commands: vec![commands],
                events,
                threads: Vec::new(),
                options: NfsReadPoolOptions::new()
                    .with_worker_count(std::num::NonZeroUsize::new(1).unwrap())
                    .with_chunk_size(std::num::NonZeroUsize::new(1).unwrap())
                    .with_max_in_flight(std::num::NonZeroUsize::new(2).unwrap())
                    .with_max_buffered_bytes(2),
                effective_workers: 1,
                effective_in_flight: 2,
                worker_alive: vec![true],
                next_stream_id: 1,
            };
            let mut calls = 0;
            let cause = std::sync::Arc::new(std::io::Error::from_raw_os_error(libc::EACCES));
            let original = std::sync::Arc::clone(&cause);
            let outcome = pool.read_stream("/file", |offset, bytes| {
                calls += 1;
                assert_eq!((offset, bytes), (0, b"x".as_slice()));
                if stopped {
                    Ok(std::ops::ControlFlow::Break(()))
                } else {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        original.clone(),
                    ))
                }
            });
            assert_eq!(calls, 1, "no callback for the drained prefetch");
            if stopped {
                assert_eq!(
                    outcome.unwrap(),
                    super::StreamCompletion::Stopped { next_offset: 1 }
                );
            } else {
                let error = outcome.unwrap_err();
                assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
                let retained = error
                    .get_ref()
                    .unwrap()
                    .downcast_ref::<std::sync::Arc<std::io::Error>>()
                    .unwrap();
                assert!(
                    std::sync::Arc::ptr_eq(retained, &cause),
                    "original cause retained"
                );
            }
            let requests: Vec<_> = requests.try_iter().collect();
            assert!(
                matches!(
                    requests.as_slice(),
                    [
                        WorkerCommand::Start { .. },
                        WorkerCommand::Read { index: 0, .. },
                        WorkerCommand::Read { index: 1, .. },
                        WorkerCommand::Finish { .. },
                    ]
                ),
                "drain and close finish before returning"
            );
            assert!(
                pool.events.try_recv().is_err(),
                "all submitted work drained"
            );
        }
    }

    #[test]
    fn duplicate_replies_cannot_complete_another_workers_start_or_finish() {
        use super::{NfsReadPool, StreamFile};

        for duplicate_start in [true, false] {
            let (first, _first_requests) = mpsc::channel();
            let (second, _second_requests) = mpsc::channel();
            let (send, events) = mpsc::channel();
            for worker in [0, 0, 1].into_iter().skip(usize::from(!duplicate_start)) {
                send.send(WorkerEvent::Started {
                    stream_id: 1,
                    worker,
                    result: Ok(StreamFile {
                        identity: None,
                        size: (worker == 0).then_some(0),
                    }),
                })
                .unwrap();
            }
            for worker in [1, 1, 0].into_iter().skip(usize::from(duplicate_start)) {
                send.send(WorkerEvent::Finished {
                    stream_id: 1,
                    worker,
                    result: Ok(()),
                })
                .unwrap();
            }
            drop(send);
            let mut pool = NfsReadPool {
                commands: vec![first, second],
                events,
                threads: Vec::new(),
                options: NfsReadPoolOptions::new(),
                effective_workers: 2,
                effective_in_flight: 2,
                worker_alive: vec![true; 2],
                next_stream_id: 1,
            };
            let error = pool
                .read_stream("/empty", |_, _| unreachable!())
                .unwrap_err();
            let phase = if duplicate_start { "stream" } else { "cleanup" };
            assert!(
                error
                    .to_string()
                    .contains(&format!("unexpected {phase} response"))
            );
            assert!(pool.events.try_recv().is_err(), "all replies drained");
        }
    }

    #[test]
    fn worker_identity_mismatch_stops_before_reads_and_missing_identity_uses_one_worker() {
        use super::{FsObjId, NfsReadPool, StreamCompletion, StreamFile, WorkerCommand};

        for mismatch in [true, false] {
            let (first_command, first_requests) = mpsc::channel();
            let (second_command, second_requests) = mpsc::channel();
            let (send, events) = mpsc::channel();
            for (worker, file) in [
                (
                    1,
                    StreamFile {
                        identity: mismatch.then(|| FsObjId::new(1, 2)),
                        size: None,
                    },
                ),
                (
                    0,
                    StreamFile {
                        identity: Some(FsObjId::new(1, 1)),
                        size: Some(2),
                    },
                ),
            ] {
                send.send(WorkerEvent::Started {
                    stream_id: 1,
                    worker,
                    result: Ok(file),
                })
                .unwrap();
            }
            if !mismatch {
                for index in 0..2 {
                    send.send(WorkerEvent::Chunk {
                        stream_id: 1,
                        worker: 0,
                        index,
                        offset: index,
                        result: Ok(vec![b'x']),
                    })
                    .unwrap();
                }
            }
            for worker in 0..2 {
                send.send(WorkerEvent::Finished {
                    stream_id: 1,
                    worker,
                    result: Ok(()),
                })
                .unwrap();
            }
            let mut pool = NfsReadPool {
                commands: vec![first_command, second_command],
                events,
                threads: Vec::new(),
                options: NfsReadPoolOptions::new()
                    .with_chunk_size(std::num::NonZeroUsize::new(1).unwrap())
                    .with_max_buffered_bytes(2),
                effective_workers: 2,
                effective_in_flight: 2,
                worker_alive: vec![true; 2],
                next_stream_id: 1,
            };
            let mut data = Vec::new();
            let result = pool.read_stream("/file", |_, bytes| {
                data.extend_from_slice(bytes);
                Ok(std::ops::ControlFlow::Continue(()))
            });
            let first: Vec<_> = first_requests.try_iter().collect();
            let second: Vec<_> = second_requests.try_iter().collect();
            assert!(matches!(
                second.as_slice(),
                [WorkerCommand::Start { .. }, WorkerCommand::Finish { .. }]
            ));
            if mismatch {
                assert_eq!(
                    crate::test_native_code(&result.unwrap_err()),
                    libc::ESTALE as u32
                );
                assert!(data.is_empty());
                assert!(matches!(
                    first.as_slice(),
                    [WorkerCommand::Start { .. }, WorkerCommand::Finish { .. }]
                ));
            } else {
                assert_eq!(result.unwrap(), StreamCompletion::Complete);
                assert_eq!(data, b"xx");
                assert!(matches!(
                    first.as_slice(),
                    [
                        WorkerCommand::Start { .. },
                        WorkerCommand::Read { index: 0, .. },
                        WorkerCommand::Read { index: 1, .. },
                        WorkerCommand::Finish { .. }
                    ]
                ));
            }
        }
    }

    #[test]
    fn options_enforce_minimums_and_cap_concurrency_by_memory_budget() {
        assert!(
            NfsReadPoolOptions::new()
                .with_max_buffered_bytes(1024)
                .effective()
                .is_err()
        );

        // A 3-block budget prevents an 8-request window from allocating more
        // than 3 chunks, regardless of the worker count.
        let options = NfsReadPoolOptions::new()
            .with_worker_count(std::num::NonZeroUsize::new(8).expect("nonzero tuning value"))
            .with_chunk_size(std::num::NonZeroUsize::new(4096).expect("nonzero tuning value"))
            .with_max_in_flight(std::num::NonZeroUsize::new(8).expect("nonzero tuning value"))
            .with_max_buffered_bytes(12 * 1024);
        // Getters expose configuration, not concurrency after memory clamping.
        assert_eq!(options.worker_count(), 8);
        assert_eq!(options.chunk_size(), 4096);
        assert_eq!(options.max_in_flight(), 8);
        assert_eq!(options.max_buffered_bytes(), 12 * 1024);
        assert_eq!(options.effective().unwrap(), (3, 3));
    }

    #[test]
    fn oversized_worker_tables_fail_before_starting_workers() {
        let largest = std::num::NonZeroUsize::new(usize::MAX).unwrap();
        let options = NfsReadPoolOptions::new()
            .with_worker_count(largest)
            .with_chunk_size(std::num::NonZeroUsize::new(1).unwrap())
            .with_max_in_flight(largest)
            .with_max_buffered_bytes(usize::MAX);
        let error = super::NfsReadPool::connect(super::NfsClientBuilder::new("127.0.0.1"), options)
            .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENOMEM));
    }

    #[test]
    fn stream_start_measures_the_open_handle_and_closes_it_on_metadata_error() {
        use super::open_stream_file;
        use std::cell::{Cell, RefCell};

        let steps = RefCell::new(Vec::new());
        let (file, size) = open_stream_file(
            || {
                steps.borrow_mut().push("open");
                Ok::<_, std::io::Error>(41)
            },
            |file| {
                steps.borrow_mut().push("attrs");
                assert_eq!(*file, 41);
                Ok(Some(123))
            },
            |file| {
                steps.borrow_mut().push("close");
                assert_eq!(file, 41);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(file, 41);
        assert_eq!(size, Some(123));
        assert_eq!(*steps.borrow(), ["open", "attrs"]);

        let closed = Cell::new(false);
        let error = open_stream_file(
            || Ok::<_, std::io::Error>(42),
            |_| Err::<(), _>(std::io::Error::from_raw_os_error(libc::EIO)),
            |file| {
                assert_eq!(file, 42);
                closed.set(true);
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(crate::test_native_code(&(error)), libc::EIO as u32);
        assert!(closed.get());
    }

    #[test]
    fn panicking_worker_emits_a_terminal_event() {
        let (events, received) = mpsc::channel();
        let thread = spawn_worker_thread(2, events, || panic!("injected worker panic"))
            .expect("spawn test worker");
        assert!(matches!(
            received
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("worker must emit its terminal event within five seconds"),
            WorkerEvent::Stopped { worker: 2 }
        ));
        thread.join().expect("panic is contained by worker wrapper");
    }
}
