# Standard Rust I/O and handle lifecycle

Use `fs.vread` or `fs.vwrite` for whole files. When a library
expects a standard Rust reader or writer, open the file and pass it
`fs.std_io(&file)`. Import `vnfs::VfsiExt` to use these methods.

## The standard-I/O adapter

The adapter implements `Read`, `Write`, and `Seek`. Each adapter borrows the
client and the file and starts at offset zero. Keep the same adapter to
preserve your position between calls.

```rust,no_run
use std::io::{Read, Seek};
use vnfs::{ScalarExt, VfsiExt};
use vnfs::nfs::Nfs;

fn main() -> vnfs::IoResult<()> {
    let fs = Nfs::connect("nfs.example.com")?;
    let file = fs.open("/file-1")?;
    let mut contents = Vec::new();
    {
        let mut io = fs.std_io(&file);
        io.read_to_end(&mut contents)?;
        assert_eq!(io.stream_position()?, contents.len() as u64);
    }
    file.close()?;
    Ok(())
}
```

Collecting reads enforce the client's read budget. At the limit, `read_to_end`
may consume an additional byte to distinguish EOF from overflow. A failed read
leaves the cursor at that read's starting offset. Collectors retain data from
earlier successful reads, subject to UTF-8 validation for `read_to_string`.
Collectors retry interruptions before any bytes are confirmed. An interruption
after a confirmed prefix is returned as an error with its original native status.
Repeated reads into caller-managed buffers do not impose a total-stream allocation cap.

If a write fails after confirming bytes, `write` returns the confirmed count.
Even a full count can leave an error for the next nonempty read or write,
flush, or seek. A nonempty `write_all` reports the failure before returning.
After observing the error, use `SeekFrom::Start` or `SeekFrom::End` to
restore the cursor.

`Write::flush` reports any saved error first. Otherwise it requests backend
durability (`sync_data`), which can cost a network round trip. Call `fs.sync_data(&file)`
or `fs.sync_all(&file)` explicitly when durability errors matter.

## Opening and closing

Use `fs.open` to read an existing file or `fs.create` to create a new one.
For several paths, use `vopen` or `vcreate`. Both creation shortcuts fail on
existing names. To create or truncate, pass
`OpenOptions::new().with_write(true).with_create(true).with_truncate(true)`
to `open_with` or `vopen_with`. Truncation happens as soon as the open succeeds.

```no_run
use vnfs::files::{FileHandle, OpenOptions, Vfsi, ScalarExt, VfsiExt};
# fn example(fs: &impl Vfsi) -> vnfs::IoResult<()> {
let options = OpenOptions::new().with_read(true).with_write(true);
let file = fs.open_with("/config", options)?;
file.close()?;

let files = fs.vopen_with(&["/a", "/b"], options)
    .map_err(vnfs::error::IndexedError::into_cause)?;
fs.vclose(files).map_err(vnfs::error::IndexedError::into_cause)
# }
```

`OpenOptions::new()` starts with no access flags. Enable read, write or append
before opening a file. Use `vopen_ops` for a mix of flags in one call.

Call `file.close()` when you need to check for close errors. Dropping the
handle attempts cleanup but cannot report an error. For durability, call
`fs.sync_data(&file)` or `fs.sync_all(&file)` before closing.

If you need to keep the handle when closing fails, call `file.try_close()`.
For a group, `fs.vclose(&mut files)` keeps failed handles available for cleanup.
Use `fs.vclose_each(&mut files)` for per-file outcomes or `fs.vclose(files)` to
consume the group. A retained handle does not prove
the file is still open on the server.

On POSIX and io_uring, explicit close reports operating system errors.
If the OS close fails, retrying `try_close()` acknowledges cleanup without
closing the numeric descriptor again.

Standard-I/O adapters report the operation's `std::io::Error` cause. Use
`Vfsi` vector results to inspect individual completion states and confirmed
progress.

See [failure and recovery](#failure-partial-progress-and-recovery) and
[resource limits](#bound-allocations).
