# vfsi-cache

Reuse bytes across repeated reads. Use an in-memory window for repeated
reads on one open file, or share cached blocks across opens with private
sparse files on Linux. Measure one-pass scans and local SSD workloads
against uncached reads before enabling disk storage.

## Buffer a single open without disk storage

Use a shared [memory::MemoryPool] to bound retained bytes. Give each open
its own [memory::ReadWindow] and use [memory::ReadGroup] for speculative
sibling data. The planner owns buffers and never opens files or performs
I/O. Supply a nonempty demand within the known size and read limit.
Consume any resident prefix before replacing the window. Record the actual
length received, including short fills.

```rust
use vfsi_cache::memory::{MemoryPool, ReadWindow};

let pool = MemoryPool::new(1 << 20);
let mut window = ReadWindow::new(&pool);
let plan = window.plan(0..128, 8192, 4096, 8192, 1);
assert_eq!(plan.fetch, 0..4096);
let data = vec![7u8; 4096]; // Simulated source response.
window.fill(plan.fetch.start, data.len(), data);
let again = window.plan(0..128, 8192, 4096, 8192, 1);
assert!(again.fetch.is_empty());
assert_eq!(&window.data().unwrap()[again.prefix], &[7; 128]);
```

For asynchronous read-ahead, use [memory::ReadWindow::prefetch] after
sequential access to plan one bounded fill. Keep the current window until
the next one is needed. A failed speculative read must leave demand reads
free to retry.

Use [memory::policy::RangePolicy] to retain only the first block or to
extend a contiguous range in either direction. Check the source response
against [memory::policy::RangePlan::required_end] before joining adjacent
data. A short prepend would shift the resident bytes to the wrong offsets.
For an immutable snapshot or a set of known ranges, [memory::policy::Regions]
indexes caller-owned buffers. Initialize the destination with zeros before
visiting a non-strict range and discard the result if coverage fails.

## Reuse blocks and listings

Use [lru::Lru::blocks] for random access. The per-open block count and
shared payload budget both apply. Insert only complete responses and
charge the actual byte length. Use [lru::Lru::expiring_blocks] when the
same byte budget also needs a fixed lifetime for every entry. Use [lru::Lru::listings] for directory
contents with a separate path limit and monotonic expiry. A hit updates
eviction order and preserves the original expiry time. Invalidate affected
listings after mutations.

For a sparse file with an existing validity map, [sparse::SparsePlan::plan]
combines adjacent missing blocks. When full fills would exceed the read
budget, it clips gaps to the demand and disables publication. The caller
owns validation, storage and synchronization.

## Back an existing persistent index

The [persistent] module supports wrappers that already maintain their own
index, such as fsspec blockcache. It is separate from the session-only
[Cache] store. Use [persistent::Backing] to create a new sparse generation
or open one at the validated length. The descriptor stays pinned even if
a later generation replaces the path. Publish only ranges whose fills
succeeded completely. Open completed generations with
[persistent::open_complete].

Serialize writers under the wrapper's storage lock. Use [persistent::IndexWriter]
to stream the encoded index and commit it with an atomic rename. Dropping
an uncommitted writer removes its temporary file. [persistent::read_index]
returns bytes and file metadata from the same descriptor. The caller owns
source validation, private directory permissions, file naming, accounting
and recovery after a crash. These helpers do not sync data to durable storage.

## Read an immutable dataset

Use a dataset with fixed contents and stable filesystem and file IDs for the
whole session. Point the cache at a separate local disk directory.

```rust,no_run
use vfsi_cache::{Cache, Consistency};
use vfsi_posix::api::{ReadOp, VfsiExt};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let fs = Cache::builder()
        .directory("/var/cache/my-app/blocks")
        .dataset_root("/data/release")
        .max_disk_bytes(10 << 30)
        .consistency(Consistency::Immutable)
        .build(vfsi_posix::local())?;
    for _ in 0..2 {
        let files = fs.vopen(&["/data/release/a", "/data/release/b"])?;
        let ranges = files.iter().map(|file| ReadOp::range(file, 0, 4096));
        let data = fs.vread_ops(ranges, Default::default())?;
        println!("{} ranges, {} cache hits", data.len(), fs.stats().hits);
        fs.vclose(files)?;
    }
    Ok(())
}
```

Use the returned client for every operation. The original backend, module
functions and other clients operate independently. Share the returned client
with an Arc. Each new open still checks access. A hit requires a live read-only
regular file and the same admitted generation. Whole-path reads, streams,
update handles and mixed whole-file vectors keep their original execution path.
The wrapper forwards source writes and syncs. A known write revokes immutable
reuse of the affected object, including hard links. Mutations with unknown
targets can disable the entire immutable session. Start a new session when
switching datasets. Keep mutable outputs elsewhere.

The optional dataset root checks for directory overlap at construction.
It does not confine paths. Keep the store out of the application input namespace,
including aliases. POSIX timestamps are insufficient to detect recycled IDs.
For mutable NFS data use the direct vfsi-nfs backend with its cache feature
and CloseToOpen policy.

## Storage and consistency

- Supply a trusted local directory owned by the process user with mode 0700.
  The builder can create the last directory. Ancestors must exist and cannot
  be symlinks. Use a disk filesystem supporting sparse files and O_TMPFILE.
  The first client locks the directory. Other sessions bypass a busy store.
- Opening a file records its identity without creating a store file. The first
  complete fill creates an anonymous inode. Its logical size matches
  the source. A segmented validity bitmap records fully written blocks,
  including valid zero data. Closing a source handle leaves the entry eligible
  for reuse. Eviction detaches live opens until they reopen. The kernel
  reclaims anonymous files after the last reference, including after a crash.
  Each new session starts cold. Create new clients after fork.
- The default unit is 4 KiB. Exact reads fill only complete units and the
  complete last partial block. Optional max_speculative_bytes permits bounded
  alignment of small reads. Default limits are 256 objects, 16 MiB of bitmap
  metadata, 64 MiB of in-flight scratch accounting and 64 MiB of free space
  reserved on disk. The disk budget tracks charged allocations. Filesystem
  overhead and concurrent writers can temporarily exceed it. Use filesystem
  quotas for hard isolation.
- New entries start on probation. A local hit promotes an entry. When space
  runs low, the cache evicts unpinned probationary entries before reused
  entries, oldest first within each group. Disk eviction skips empty entries.
  The object limit also bounds entries that have no store file yet.
- A read of at least 256 KiB from offset zero or a contiguous run reaching
  256 KiB is treated as a scan. Only bytes within the observed file size
  count toward this threshold. Scan misses that would displace resident
  data go directly to the source. Hits remain usable. If the working set
  changes completely, clear the cache to make room for a new large scan.
  `stats().scan_bypasses` counts skipped scan fills and `stats().objects`
  counts allocated store files.
- A native read that combines cached and remote ranges can fail with
  `ESTALE` if the source generation changes during the batch. Reopen the
  file before retrying. The cache does not replay a partially completed read.
- Local cache failures fall back to the authorized source. The cache trusts full
  local reads. It performs no checksums or synchronous disk flushes. Undetected
  local corruption or delayed writeback errors can return incorrect bytes.
  Never use cached data as a backup. Treat the local disk as sensitive.
- Use stats() to distinguish read hits, validation batches, source traffic
  through the planner and storage pressure. Direct whole-file operations
  skip the planner. clear() evicts all generations and evict(id) removes one.
  Neither reauthorizes existing handles.

Run the local experiment with
`cargo run --release -p vfsi-cache --example posix -- target`.
