# vfsi-seaweedfs

Read a batch of SeaweedFS files directly from Rust without mounting FUSE.
The client looks up many paths in one filer RPC, then fetches data from
volume servers concurrently. Results preserve input order, including duplicates.

This experimental Linux backend lives in the vNFS workspace. Add it as a
path dependency, for example `vfsi-seaweedfs = { path = "../vnfs/crates/vfsi-seaweedfs" }`.
It uses SeaweedFS's existing APIs and requires no NFS gateway or server patch.

```rust
use vfsi_seaweedfs::{SeaweedFs, VfsiExt};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let fs = SeaweedFs::builder("127.0.0.1:18888")
        .root("/datasets")
        .connect()?;
    let files = fs.vread(&["train/a", "train/b"])?;
    fs.tree_builder("report")
        .add_file("docs/title", b"Summary")
        .add_copy("sample", "train/a")
        .build()?;
    println!("Read {} files", files.len());
    Ok(())
}
```

Use the **filer gRPC port** (normally HTTP port + 10000). The root must
already exist. Both absolute and relative names start there. Use UTF-8
paths without parent components, trailing slashes or a final `/.`.
The root itself accepts `/`. Use a dedicated OS thread from async programs.

## What works

| Task | Behavior |
| --- | --- |
| `vattrs`, `vread`, `vread_each` | Up to 256 exact lookup keys per RPC, with shared volume routes. Sorted sibling attributes can use one directory scan. Whole-file and positioned batches adapt concurrency to the requested sizes. |
| `vlist`, `tree`, `walk` | Ordered filer pages of up to 512 entries. The cursor resumes after the last name. Concurrent edits can change later pages. |
| `vopen`, `vread_ops`, `vwrite_ops`, `vclose` | Client-local handles, offsets and append. Cursor-dependent operations run in order. |
| `vwrite`, `copy` | Upload new 4 MiB chunks and publish through CreateEntry. Partial updates reconstruct the file in memory. Copies transfer bytes through the client. |
| `tree_builder`, rename, recursive removal | Default strict merge, skip, replace, fresh trees and no-replace rename. Directory publication inherits the filer's storage and transaction guarantees. |

Import `VfsiExt` for application batches, `Vfsi` for low-level operations
and `ScalarExt` for single paths. Use `cargo doc -p vfsi-seaweedfs --open`
to browse the API. The backend reports LSTAT and RENAME_NOREPLACE.

### Uncached access

The client resolves paths in groups of up to 256 with at most four
groups in flight. For groups of at least eight sorted sibling paths,
attribute requests start with a bounded scan at the first name. A
mismatch stops the scan and triggers exact lookups for that group.
Results preserve input order even across groups and local errors.

Listings treat a nonempty filer stream as evidence of a directory, as
the native client does. An empty first page triggers a separate lookup
to distinguish an empty directory, a missing path and a regular file.
Use this backend on consistent filer namespaces. Orphaned children may
be visible when their parent entry is missing.

Transport connections are reused independently of the optional cache.
The synchronous client can move between OS threads. Small requests run
on the calling thread. A batch of reads up to 8 KiB each allows 64
concurrent requests. Larger batches allow 32. Reads over 64 KiB use
separate volume connections on two shared workers when available.
A batch with few files can use the remaining slots to read up to eight
disjoint chunks per file in parallel. Overlapping chunks still apply in
timestamp order.

## Cache repeated reads

For repeated scans of mostly static data, opt in per client.

```rust
use std::time::Duration;
use vfsi_seaweedfs::SeaweedFs;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let _fs = SeaweedFs::builder("127.0.0.1:18888")
        .cache(64 << 20, Duration::from_secs(5))
        .connect()?;
    Ok(())
}
```

- A client and its clones share one least-recently-used cache. A zero
  duration or byte budget disables it. The default is off. The budget
  charges retained payloads and estimated metadata, with at most 16,384
  entries. In-flight buffers and returned values consume additional memory.
- Successful whole-file path reads populate the cache. Subsequent path
  ranges can reuse those bytes. Attributes and complete listings that
  fit one filer response are also eligible. Large directories still
  stream from the filer. Errors and missing paths are never cached.
- Hits do not extend expiry. Writes and namespace changes flush the
  client cache before publication. Opens and handle reads bypass the
  path cache. Changes made by other clients can remain invisible until
  expiry. Leave caching disabled when immediate visibility is required.

## Deployment limits

- Tested with SeaweedFS [8eb6bf603](https://github.com/seaweedfs/seaweedfs/commit/8eb6bf603492d81c787660841faf3802811eb7c5).
  Use a homogeneous, trusted, unencrypted cluster with batch lookups,
  IF_ENTRY_EQUAL, metadata events and rename-noreplace support. The client
  checks the cipher setting and rename capability at connection time. Both
  gRPC and HTTP use plaintext. Volume addresses must be reachable. The
  selected root is a naming convenience, not an authorization boundary.
- Use ordinary files and directories. Inline and plain chunk data are
  supported. Encrypted, compressed, manifest and remote chunks, symlink
  traversal, link creation and attribute updates are outside this version.
  Root metadata for `/` is synthetic. A single read request or resulting
  write is limited to 64 MiB. Use smaller ranges to read larger files.
- Mutations execute in order. Conditional updates compare the previous
  entry, and creates use exclusive publication. Batches are not transactions.
  A failed publication may leave unreferenced uploads. Check state after an
  ambiguous failure before retrying. Preserve backups for destructive tests.
- Handles track same-client renames when the client can verify the moved
  file. A failed refresh detaches the handle from the path so subsequent
  writes fail. Other clients can invalidate the
  underlying chunks or read tokens. Reopen after outside changes. No
  cross-client open-unlink lifetime or atomic append guarantee is provided.

## Verification

From the vNFS checkout, run the offline tests and optionally exercise a
**disposable** filer. Live tests create and remove directories.

```sh
./scripts/test-rust.sh --package vfsi-seaweedfs --lib
VFSI_SEAWEEDFS=127.0.0.1:28888 ./scripts/test-rust.sh --package vfsi-seaweedfs --test live
```

See [benchmarks](BENCHMARK.md) for measured results and reproduction steps.
The pinned [filer schema](proto/filer.proto) comes from
[weed/pb/filer.proto](https://github.com/seaweedfs/seaweedfs/blob/8eb6bf603492d81c787660841faf3802811eb7c5/weed/pb/filer.proto)
under the [upstream Apache license](proto/LICENSE). The build generates
only client bindings and uses a bundled protoc.
