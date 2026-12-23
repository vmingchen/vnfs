# vfsi-ioring

Use Windows I/O Ring to batch file reads, independent positioned writes and explicit flushes. Calls wait for results and return them in input order. Keep one client open to reuse the ring. No async runtime or WSL is required.

See the full client API for
[batch operations (VfsiExt)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.VfsiExt.html),
[low-level operations (Vfsi)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.Vfsi.html)
and [single-file helpers (ScalarExt)](https://docs.rs/vfsi-core/latest/vfsi_core/api/trait.ScalarExt.html).

## Add the dependency

Use Rust 1.88 or newer on Windows 11 with I/O Ring support. The executable imports the ring read API at load time. On a system missing that API the executable may fail to start. This crate is unpublished. Keep the repository checkout intact and add this one entry to your application's `Cargo.toml`, adjusting the checkout path as needed.

```toml
[dependencies]
vfsi-ioring = { path = "C:/dev/vnfs/crates/vfsi-ioring" }
```

## Read your first file

Save this as `src/main.rs` and run `cargo run` from your application directory. It prints the size of your manifest without changing any files.

```rust
use vfsi_ioring::{new, VfsiExt};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let client = new()?;
    let files = client.vread(&["Cargo.toml"])?;
    println!("Cargo.toml contains {} bytes", files[0].len());
    Ok(())
}
```

`new()` and `local()` return a result because opening a ring can fail. Use `Options::default().build_with_telemetry()` for a client and counters. Import `VfsiExt` for batch methods, including `vread` and `vwrite`, `ScalarExt` for single-file helpers and `api` for request types.

## Choose a root and handle partial failure

Relative paths initially use the process working directory. Use `rooted_client` to keep lookups anchored to an existing directory even if it is renamed. Within that client, `/file` starts at the chosen root and `file` starts at the client's current directory. Parent components stop at the root. Drive prefixes, UNC prefixes and alternate data streams are rejected inside it.

```rust
use vfsi_ioring::{Options, VfsiExt, rooted_client};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (client, counters) = rooted_client(".", Options::default())?;
    let paths = ["/Cargo.toml", "/optional.txt"];
    let outcomes = client.vread_each(&paths)?;
    for (path, outcome) in paths.iter().zip(outcomes) {
        match outcome {
            Ok(bytes) => println!("{path} has {} bytes", bytes.len()),
            Err(error) => eprintln!("{path} failed with {}", error.cause()),
        }
    }
    println!("Ring completions {}", counters.snapshot().completions);
    Ok(())
}
```

In a fresh project the manifest succeeds and `optional.txt` reports a missing file. That error is expected.

`vread` reports a batch error with an optional input index. With `vread_each`, the outer `?` handles batch failure and each inner result belongs to one input. Use `vstream` for data that may exceed the whole-file read budget.

## Create a directory tree

Use `fs.tree_builder(root)` to queue directories, byte slices, readers,
copies and moves. Call `build()` once to create missing parents and batch
independent entries. For a new tree under an existing parent, select
`TreeCreateMode::Fresh`. It writes directly and can leave partial output.
Only destinations are relative to the root. Both `add_copy(destination, source)`
and `add_rename(destination, source)` require an unused name. Moves also
require no-replace rename support.

Use `VfsiExt::build_tree` for a batch or `VfsiExt::tree_writer` for entries
that arrive one at a time. Import `TreeEntry`, `TreeOptions` and `TreeCreateMode`
from `api`. Choose distinct names even after case folding.

The default `Merge` preserves existing files. Use `Atomic` to publish a
new root when the writer finishes. Windows lacks directory exchange, so
opening a `Replace` writer clears the root immediately. Call `finish()` on
each file opened with `create_file`, then on the writer.

## Write and flush

`client.vwrite(&[("report.txt", "ready")])?` creates or overwrites a file. A batch can succeed partially. For positioned I/O, open handles with `vopen_ops` and keep using the same client. Check the byte counts from `vwrite_ops` and `vread_ops`. A successful buffered write does not guarantee durability. Use `vfsync` with `api::SyncMode::All` before `vclose` when you need an explicit flush.

For a complete example, run `cargo run -p vfsi-ioring --example ioring_batch` in the checkout. It prints `hello world` after checking both files. It also prints ring submission and completion counts.

## Tune batch size

Set `with_queue_depth` with a `NonZeroU32` and `with_max_batch_bytes` with a `NonZeroUsize`. For process paths, use `Options::build()` or `build_with_telemetry()`.
For example, this client submits up to 32 requests and 256 KiB at once.

```rust
use std::num::{NonZeroU32, NonZeroUsize};
use vfsi_ioring::{Options, VfsiExt};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (client, counters) = Options::default()
        .with_queue_depth(NonZeroU32::new(32).unwrap())
        .with_max_batch_bytes(NonZeroUsize::new(256 * 1024).unwrap())
        .build_with_telemetry()?;
    client.vread(&["Cargo.toml"])?;
    let stats = counters.snapshot();
    assert_eq!(stats.submissions, stats.completions);
    Ok(())
}
```

The default limit is 256 requests and 2 MiB per submission. Queue depths
above 4096 fail at construction. The transfer limit also respects Windows'
32-bit byte count. Larger transfers can span multiple submissions. The
whole-file read budget independently limits returned data.

## Execution and ordering

- Bounded owned reads go directly into their final allocations. Equal-size
  independent reads and writes can also use caller buffers directly. The
  executor builds entries from the descriptor slice and tracks up to 32
  completions on the stack. Larger batches use a heap table. Splits,
  merged writes and irregular groups can still use ring-owned scratch storage.
  Direct here means avoiding a userspace staging copy. Windows can still cache
  the data. Streaming and whole-file reads retain the open file across chunks.
- For eligible batches spanning several byte-limited submissions, the ring
  can submit more work before draining all previous completions. The queue
  depth bounds outstanding entries and the byte limit applies per submission.
  A scope guard drains borrowed buffers before returning or unwinding.
  A stalled driver can therefore delay the call indefinitely. Unexpected
  completion errors retire the ring. For outstanding asynchronous requests,
  the executor first waits for kernel completion. If that safety wait fails
  or would publish a partially built wave, the process aborts to prevent
  the kernel accessing freed caller memory.
- Inspect `direct_read_bytes`, `direct_write_bytes` and `copied_read_bytes`
  to distinguish buffer paths. Direct reads include owned result buffers
  submitted by the equal-size path. `pipelined_waves` counts submissions issued
  with earlier completions outstanding. It does not measure device parallelism.
- Independent positioned writes to open handles can share a submission.
  Adjacent writes on the same handle can share one kernel transfer. A short
  completion resumes at the first unwritten byte. Repeated cursor reads,
  overlapping writes through hard links, append and path mutations use the
  ordered Windows backend.
- Buffered writes report `stable = false`. Use `vfsync` with
  `SyncMode::Data` or `SyncMode::All` for an explicit flush.
  `with_syscall_writes(true)` selects ordinary positional writes without
  changing ring reads or flushes.
- A failed operation has an independent outcome. The executor drains the
  batch and continues subsequent work. For ring-owned transfers with
  unconfirmed completion, the ring is retired and potentially live storage
  is retained for process lifetime. Borrowed storage is always drained. Confirmed prefixes, unknown operations
  and unsubmitted requests are distinguished. Create a fresh client after
  such a failure. Reconcile unknown writes before retrying.

## Windows compatibility

The binary imports the Windows 11 I/O Ring read API. Construction requires a usable read ring.
The executor selects version 3 when available and otherwise uses version 1.
It checks write and flush support independently and resolves the newer
entry points at runtime. Unavailable operations use synchronous Windows
calls. The full native integration tests require ring writes and flushes.

With `with_cached_reads(true)`, small owned reads still use buffered ring I/O.
The `cache_misses` counter records fallback decisions, not physical disk misses.
`cache_probes`, `cache_hits` and `syscall_reads` stay zero.

Short ring writes increment `short_writes`. Synchronous suffix calls count
towards both `syscall_writes` and `write_retries`. Their confirmed bytes
are reported as `retry_write_bytes` separately from direct ring bytes.

## Optional registration for 4 KiB operations

Enable either table independently on Options with
`with_registered_files(true)` or `with_registered_buffers(true)`.
Both default to off. Eligible batches contain independent, equal-sized
4 KiB transfers that fit one submission. Split, merged and larger transfers
keep their usual paths.

Registered files keep their slots across reordered batches, repeated
descriptors and subsets. A new file triggers a replacement table. Closing a member through
the Windows backend clears the table. Direct DescriptorIo users should call
`closing` before dropping a registered file to release kernel references
promptly. Dropping the ring releases both tables.

The registered arena reserves the smaller of queue depth and the number
of whole 4 KiB pages in the byte limit, in pages. Writes copy into the
arena before submission. Reads copy only the completed prefix after the
batch drains. Caller memory is never persistently registered.

Check `registered_files_used` and `registered_buffers_used` for data entries,
`registration_enters` for extra submissions and `registration_failures`
for failures. A rejected registration disables that optimization on the
executor. Uncertain submission state retires the ring.

## Zero-copy registered pool

Use `Options::build_pool()` when the application can produce or consume
data directly in registered memory. The pool owns a dedicated ring and
registers its pages once. Construction fails if registration is unavailable,
the byte limit is below one page or synchronous writes were requested.
The ordinary client and its slice-based staging option are unchanged.

```rust,no_run
use std::{fs::File, io, sync::Arc};
use vfsi_ioring::Options;

fn copy_page(source: Arc<File>, destination: Arc<File>) -> io::Result<()> {
    let (mut pool, telemetry) = Options::default().build_pool()?;
    let read = pool.read(&[(source, 0)])?.remove(0)
        .map_err(|e| e.into_parts().0)?;
    if read != 4096 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    pool.pages_mut()[0][0] = 42;
    pool.write(&[(destination, 0)])?.remove(0)
        .map_err(|e| e.into_parts().0)?;
    let stats = telemetry.snapshot();
    assert_eq!((stats.copied_read_bytes, stats.copied_write_bytes), (0, 0));
    Ok(())
}
```

The default submits registered buffer indices. To request direct addresses
for the same registered allocation, use
`Options::default().with_pool_addresses(true).build_pool()?`. This option
only affects pool requests. Both modes register once and avoid staging.
Only indexed submissions count toward `registered_buffers_used`. Check
`registration_enters`, `direct_read_bytes` and `direct_write_bytes` when
profiling address mode. Single-page calls first check for inline completion
and issue a wait-only submission if the completion queue is still empty.

Request i addresses page i. Reuse the pool and request arrays across calls.
Each batch must fit `capacity()`. Use independent file ranges, including
when two handles refer to the same file. The caller supplies synchronous
Windows file handles. This descriptor-level interface bypasses client path
resolution and cursor management. Reads preserve the previous contents
outside the returned prefix. Initialize every byte before writing a page.
The pool eliminates application staging copies. Windows may still cache data.

Rust prevents submission during a live mutable page borrow.

```compile_fail
fn invalid(pool: &mut vfsi_ioring::RegisteredPool) {
    let page = &mut pool.pages_mut()[0];
    let _ = pool.read(&[]);
    page[0] = 1;
}
```

## Run the examples

From the checkout root in PowerShell, run the following commands. The batch example creates temporary files, writes and flushes them, reads them back and cleans up. The pool example uses a registered page and requires ring write support.

```powershell
cargo run --locked -p vfsi-ioring --example ioring_batch
cargo run --locked -p vfsi-ioring --example ioring_pool
cargo doc --locked -p vfsi-ioring --open
cargo test --locked -p vfsi-ioring
```

The full filesystem tests require permission to create hard links, symbolic links and junctions. They also exercise ring writes and flushes.
