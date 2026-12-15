#![cfg_attr(
    test,
    allow(clippy::undocumented_unsafe_blocks, unsafe_op_in_unsafe_fn)
)]
//! Compare facade adapters with the existing backend path, including allocations.
#![cfg(target_os = "linux")]
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use vnfs::files::VfsiExt;
use vnfs::files::{OpenFlags, OpenOp};
use vnfs::posix::Posix;

thread_local! {
    static TRACK: Cell<bool> = const { Cell::new(false) };
    static COUNTS: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
}
struct CountingAllocator;
fn record(bytes: usize) {
    let _ = TRACK.try_with(|track| {
        if track.get() {
            let _ = COUNTS.try_with(|counts| {
                let (calls, total) = counts.get();
                counts.set((calls + 1, total + bytes));
            });
        }
    });
}
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record(size);
        unsafe { System.realloc(pointer, layout, size) }
    }
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) }
    }
}
#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;
fn measured<T>(f: impl FnOnce() -> T) -> (T, (usize, usize)) {
    COUNTS.with(|counts| counts.set((0, 0)));
    TRACK.with(|track| track.set(true));
    let value = f();
    TRACK.with(|track| track.set(false));
    (value, COUNTS.with(Cell::get))
}

#[test]
fn cancelled_traversal_does_not_copy_pending_root_paths() {
    use vnfs::Vfsi;
    use vnfs::directory::{ListDirControl, ListDirOptions};

    let root = tempfile::tempdir().unwrap();
    let fs = Posix::new(root.path()).unwrap();
    let long = String::from("/") + &"x".repeat(8192);
    let measure_roots = |tail| {
        let mut roots = vec![tail; 128];
        roots[0] = "/";
        let options = ListDirOptions::new()
            .with_recursive(true)
            .with_max_path_bytes(1);
        let mut calls = 0;
        let (outcomes, allocations) = measured(|| {
            fs.vlistdirs(&roots, options, |index, page| {
                calls += 1;
                assert_eq!(index, 0);
                assert!(page.entries.is_empty());
                Ok(ListDirControl::Stop)
            })
        });
        assert_eq!(calls, 1);
        let outcomes = outcomes.unwrap();
        assert_eq!(outcomes.len(), roots.len());
        assert!(outcomes.into_iter().all(|outcome| outcome.is_ok()));
        allocations
    };

    let short_bytes = measure_roots("/ordinary").1;
    let long_bytes = measure_roots(long.as_str()).1;
    // A descriptor's decimal spelling can vary across concurrent tests.
    assert!(
        long_bytes <= short_bytes + 1024,
        "long pending roots allocated {long_bytes} bytes vs {short_bytes} for short roots"
    );
}

#[test]
fn stream_bookkeeping_allocations_do_not_scale_with_rounds() {
    use vfsi_sync::backend::{HandleBackend, VectorBackend};
    let root = tempfile::tempdir().unwrap();
    let mut backend = vfsi_posix::backend(root.path()).unwrap();
    let mut overhead = Vec::new();
    for length in [8, 128] {
        std::fs::write(root.path().join("file"), vec![0x5a; length]).unwrap();
        let file = backend
            .open_impl(&vfsi_sync::OpenOp::new("/file", OpenFlags::READ))
            .unwrap();
        let mut received = 0;
        let (_, stream) = measured(|| {
            backend
                .vstream_impl(
                    std::slice::from_ref(&file),
                    1,
                    1,
                    &mut |index, offset, data, eof| {
                        assert_eq!(index, 0);
                        assert_eq!(offset as usize, received);
                        assert_eq!(eof, data.is_empty());
                        assert!(data.is_empty() || data == [0x5a]);
                        received += data.len();
                        true
                    },
                )
                .unwrap();
        });
        assert_eq!(received, length);
        // Subtract the same native result/payload allocations. Only the
        // stream's queue, offsets, indices and request planning remain.
        let (_, direct) = measured(|| {
            for offset in 0..=length {
                backend
                    .vread_impl(&[vfsi_sync::ReadOp::at(file.clone(), offset as u64, 1)])
                    .map_err(vfsi_core::IndexedError::unattributed)
                    .and_then(|outcomes| {
                        let count = outcomes.len();
                        vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                    })
                    .unwrap();
            }
        });
        overhead.push(stream.0.checked_sub(direct.0).unwrap());
        backend.close_impl(&file).unwrap();
    }
    assert!(
        overhead[1] <= overhead[0],
        "per-round planner allocations: {overhead:?}"
    );
    assert!(
        overhead[1] <= 4,
        "retain only four bounded bookkeeping allocations: {overhead:?}"
    );
}

#[test]
fn owned_collection_saves_only_right_sized_small_output_allocations() {
    use vfsi_sync::{
        ReadAllOptions,
        backend::{HandleBackend, helpers},
    };
    let root = tempfile::tempdir().unwrap();
    let mut backend = vfsi_posix::backend(root.path()).unwrap();
    for (length, budget, saved_allocations) in [
        (4096, 4096, 1),
        (3073, 1024 * 1024, 0),
        (1024 * 1024, 1024 * 1024, 0),
    ] {
        std::fs::write(root.path().join("file"), vec![0x5a; length]).unwrap();
        let file = backend
            .open_impl(&vfsi_sync::OpenOp::new("/file", OpenFlags::READ))
            .unwrap();
        let files = [file];
        let options = ReadAllOptions::new().with_max_total_bytes(budget);
        let (borrowed, before) = measured(|| {
            helpers::vread_all_with_options_impl_default(&mut backend, &files, options)
                .map_err(vfsi_core::IndexedError::unattributed)
                .and_then(|outcomes| {
                    let count = outcomes.len();
                    vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
                })
                .unwrap()
        });
        let (owned, after) = measured(|| {
            helpers::vread_all_owned_impl_default(
                &mut backend,
                &files,
                options,
                std::num::NonZeroUsize::new(1).unwrap(),
            )
            .map_err(vfsi_core::IndexedError::unattributed)
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
            })
            .unwrap()
        });
        assert_eq!(owned, borrowed);
        assert_eq!(owned[0], vec![0x5a; length]);
        assert_eq!(
            after.0 + saved_allocations,
            before.0,
            "output allocations for {length}-byte file"
        );
        assert_eq!(
            after.1 + saved_allocations * length,
            before.1,
            "allocated bytes for {length}-byte file"
        );
        assert_eq!(owned[0].capacity(), length);
        backend.close_impl(&files[0]).unwrap();
    }
}

#[test]
fn auto_range_only_reads_keep_the_legacy_routing_allocation_cost() {
    let root = tempfile::tempdir().unwrap();
    let auto = vnfs::mounted::Auto::new(root.path()).unwrap();
    let mounted = Posix::new(root.path()).unwrap();
    mounted
        .write_files(&[("/a", b"abc"), ("/b", b"def")])
        .unwrap();
    let paths = ["/a", "/b"];
    let options = vnfs::files::OpenOptions::new().with_read(true);
    let auto_files = auto.open_files_with_options(&paths, options).unwrap();
    let files = mounted.open_files_with_options(&paths, options).unwrap();
    let auto_reads: Vec<_> = auto_files
        .iter()
        .map(|file| vnfs::files::ReadOp::range(file, 0, 3))
        .collect();
    let reads: Vec<_> = files
        .iter()
        .map(|file| vnfs::files::ReadOp::range(file, 0, 3))
        .collect();
    let (actual, cost) = measured(|| auto.read_batch(auto_reads, Default::default()).unwrap());
    let (expected, baseline) = measured(|| mounted.read_batch(reads, Default::default()).unwrap());
    assert_eq!(actual, expected);
    // Auto needs only its rich outcome vector and one backend request vector
    // beyond Posix. Measure the required outcome type rather than its smaller
    // success payload; scattering needs no partition or extra index vector.
    let routing_bytes = paths.len()
        * (std::mem::size_of::<vnfs::error::OpResult<vnfs::files::ReadOutput>>()
            + std::mem::size_of::<vfsi_sync::FsRead<'_, vfsi_posix::PosixBackend>>());
    assert_eq!(cost.0, baseline.0 + 2);
    assert!(
        cost.1 <= baseline.1 + routing_bytes,
        "cost={cost:?} baseline={baseline:?} routing_bytes={routing_bytes} outcome={} slot={}",
        std::mem::size_of::<vnfs::error::OpResult<vnfs::files::ReadOutput>>(),
        std::mem::size_of::<Option<vnfs::error::OpResult<vnfs::files::ReadOutput>>>()
    );
}

#[test]
fn unified_operation_construction_does_not_allocate() {
    let temp = tempfile::tempdir().unwrap();
    let fs = Posix::new(temp.path()).unwrap();
    fs.write("/a", b"abc").unwrap();
    let file = fs.open("/a").unwrap();
    let mut buffer = [0; 1];
    let (ops, cost) = measured(|| {
        [
            vnfs::files::ReadOp::whole("/a"),
            vnfs::files::ReadOp::range(&file, 0, 1),
            vnfs::files::ReadOp::into(&file, 0, &mut buffer),
        ]
    });
    assert_eq!(cost, (0, 0));
    let results = fs.read_batch(ops, Default::default()).unwrap();
    assert_eq!(results[2].data(), None);
    assert_eq!(&buffer, b"a");
}

#[test]
fn opaque_adapters_preserve_batch_allocations_and_borrowed_storage() {
    use vfsi_sync::FsClient;
    let root = tempfile::TempDir::new().unwrap();
    let mounted = Posix::new(root.path()).unwrap();
    let raw = FsClient::new(vfsi_posix::backend(root.path()).unwrap());
    let paths = ["/a", "/b", "/c"];
    mounted
        .write_files(&paths.map(|path| (path, b"payload")))
        .unwrap();
    // Both clients must have warmed descriptor maps before comparing OPEN.
    raw.write_files(&paths.map(|path| (path, b"payload")))
        .unwrap();
    let requests = paths.map(|path| OpenOp::new(path, OpenFlags::READ | OpenFlags::WRITE));
    let (mut files, open_cost) = measured(|| mounted.open_batch(&requests).unwrap());
    let (mut raw_files, raw_open_cost) = measured(|| raw.open_batch(&requests).unwrap());
    assert_eq!(
        open_cost, raw_open_cost,
        "opaque OPEN must reuse the result allocation"
    );
    let reads: Vec<_> = files
        .iter()
        .map(|f| vnfs::files::ReadOp::range(f, 0, 7))
        .collect();
    let raw_reads: Vec<_> = raw_files
        .iter()
        .map(|f| vnfs::files::ReadOp::range(f, 0, 7))
        .collect();
    let (results, cost) = measured(|| mounted.read_batch(reads, Default::default()).unwrap());
    let (expected, raw_cost) =
        measured(|| vnfs::files::VfsiExt::read_batch(&raw, raw_reads, Default::default()).unwrap());
    assert_eq!(results, expected);
    assert_eq!(
        cost, raw_cost,
        "READ projection must not allocate another request vector"
    );
    let writes: Vec<_> = files
        .iter()
        .map(|f| vnfs::files::WriteOp::at(f, 0, b"payload"))
        .collect();
    let raw_writes: Vec<_> = raw_files
        .iter()
        .map(|f| vnfs::files::WriteOp::at(f, 0, b"payload"))
        .collect();
    let (results, cost) = measured(|| {
        mounted
            .write_batch(
                &writes,
                vnfs::files::WriteOptions::new().with_write_all(true),
            )
            .unwrap()
    });
    let (expected, raw_cost) = measured(|| {
        raw.write_batch(
            &raw_writes,
            vnfs::files::WriteOptions::new().with_write_all(true),
        )
        .unwrap()
    });
    assert_eq!(results, expected);
    assert_eq!(
        cost, raw_cost,
        "WRITE waves must not allocate facade request vectors"
    );
    drop(writes);
    drop(raw_writes);

    let ((), cost) = measured(|| mounted.close_files_mut(&mut files).unwrap());
    let ((), raw_cost) = measured(|| raw.close_files_mut(&mut raw_files).unwrap());
    assert_eq!(cost, raw_cost);
    assert!(files.iter().all(|file| file.is_closed()));
    let mut buffers = [[0; 7]; 3];
    let mut raw_buffers = [[0; 7]; 3];
    let reopened = mounted.open_batch(&requests).unwrap();
    let raw_reopened = raw.open_batch(&requests).unwrap();
    let requests: Vec<_> = reopened
        .iter()
        .zip(&mut buffers)
        .map(|(file, buffer)| vnfs::files::ReadOp::into(file, 0, buffer))
        .collect();
    let raw_requests: Vec<_> = raw_reopened
        .iter()
        .zip(&mut raw_buffers)
        .map(|(file, buffer)| vnfs::files::ReadOp::into(file, 0, buffer))
        .collect();
    let (results, cost) = measured(|| mounted.read_batch(requests, Default::default()).unwrap());
    let (expected, raw_cost) = measured(|| {
        vnfs::files::VfsiExt::read_batch(&raw, raw_requests, Default::default()).unwrap()
    });
    assert_eq!(results, expected);
    assert_eq!(
        cost, raw_cost,
        "READ_INTO projection must not allocate another request vector"
    );
    assert!(buffers.iter().all(|buffer| buffer == b"payload"));
    mounted.close_files(reopened).unwrap();
    raw.vclose_owned(raw_reopened).unwrap();
    mounted.remove_paths(&paths).unwrap();
}

#[test]
fn opaque_requests_preserve_owner_preflight_and_error_sources() {
    let root = tempfile::TempDir::new().unwrap();
    let owner = Posix::new(root.path()).unwrap();
    let other = Posix::new(root.path()).unwrap();
    owner.write("/a", b"original").unwrap();
    let mut file = owner
        .open_with_options(
            "/a",
            vnfs::files::OpenOptions::new()
                .with_read(true)
                .with_write(true),
        )
        .unwrap();
    let (request, allocations) = measured(|| vnfs::files::WriteOp::at(&file, 0, b"changed"));
    assert_eq!(allocations, (0, 0));
    assert!(other.write_batch(&[request], Default::default()).is_err());
    assert_eq!(
        owner
            .read_batch(
                [vnfs::files::ReadOp::whole("/a")],
                vnfs::files::ReadOptions::default()
            )
            .unwrap()[0]
            .data()
            .unwrap(),
        b"original"
    );
    assert!(
        other
            .close_files_mut(std::slice::from_mut(&mut file))
            .is_err()
    );
    assert!(!file.is_closed());
    owner
        .close_files_mut(std::slice::from_mut(&mut file))
        .unwrap();
    assert!(file.is_closed());
    let error = std::io::Read::read(&mut owner.std_io(&file), &mut [0; 1]).unwrap_err();
    assert_eq!(
        vfsi_core::native_status(&error),
        Some(vfsi_core::StatusCode::Errno(libc::EBADF as u32))
    );
    owner.remove_file("/a").unwrap();
}

#[test]
fn handles_remain_send_sync_and_clients_remain_cheaply_cloneable() {
    fn send_sync<T: Send + Sync>() {}
    fn cloneable<T: Clone>() {}
    send_sync::<vnfs::nfs::NfsClient>();
    send_sync::<vnfs::nfs::NfsFile>();
    send_sync::<vnfs::nfs::NfsDir>();
    send_sync::<vnfs::posix::Posix>();
    send_sync::<vnfs::posix::PosixFile>();
    cloneable::<vnfs::nfs::NfsClient>();
    cloneable::<vnfs::posix::Posix>();
    let root = tempfile::TempDir::new().unwrap();
    let client = Posix::new(root.path()).unwrap();
    let (clone, allocations) = measured(|| client.clone());
    assert_eq!(allocations, (0, 0), "client clone must share its backend");
    client.write("/shared", b"data").unwrap();
    let mut file = client.open("/shared").unwrap();
    clone
        .close_files_mut(std::slice::from_mut(&mut file))
        .unwrap();
    assert!(
        file.is_closed(),
        "clones must retain the same ownership identity"
    );
    assert_eq!(
        std::mem::size_of::<vnfs::nfs::NfsFile>(),
        std::mem::size_of::<vfsi_sync::OpenFile<vfsi_nfs::NfsVecFs>>()
    );
}
