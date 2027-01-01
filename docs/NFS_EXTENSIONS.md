# vNFS protocol extensions

Use these experimental operations only between explicitly configured peers.
The numbers below are private choices and may collide with future standards
or other implementations. Default clients send standard NFS operations only.
Keep the server options off on endpoints shared with unrelated clients.

| Operation | Decimal opcode | Protocol | Server option | Client builder |
| --- | ---: | --- | --- | --- |
| [RENAME2 v1](#rename2-v1) | 128 | NFSv4.2 | `--rename2` | `experimental_rename2(true)` |
| [TRY_GROUP v1](#try_group-v1) | 129 | NFSv4.2 | `--try-group` | `experimental_try_group(true)` |
| [TRY_GROUP v2](#try_group-v2) | 129 | NFSv4.2 | `--try-group` | `experimental_try_group(true)` |

For future extensions, record the wire version, activation and detection
rules, XDR layout, failure and replay behavior, and interoperability tests
here. Preserve existing layouts while experimenting with new versions.

## RENAME2 v1

Publish a name only if it is absent, atomically exchange two names, or
require the destination to identify an object observed earlier. Plain
replacement continues to use standard `RENAME` (29).

### Try it

Start a Linux test server with a disposable directory on a filesystem
supporting `renameat2`.

```sh
cargo run -p vnfs-test-server -- --rw --rename2 "$(mktemp -d)" 127.0.0.1:12049
```

The following example publishes a new tree, prepares a replacement and
keeps the old tree under the staging name after a successful exchange.

```rust
use vnfs::directory::{RenameMode, TreeBuildMode};
use vnfs::nfs::Nfs;
use vnfs::{ScalarExt, Vfsi, VfsiExt};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let fs = Nfs::builder("127.0.0.1:12049")
        .experimental_rename2(true)
        .connect()?;
    fs.tree_builder("live")
        .with_mode(TreeBuildMode::Atomic)
        .add_file("version", b"one")
        .build()?;

    let guard = fs.rename_guard("live")?;
    fs.tree_builder("staging")
        .with_mode(TreeBuildMode::Fresh)
        .add_file("version", b"two")
        .build()?;
    fs.rename_with("staging", "live", RenameMode::ExchangeIf(&guard))?;
    Ok(())
}
```

With standalone `vfsi-nfs`, use the same builder option on
`NfsVecFs::builder(host)` and wrap the connected backend in `FsClient::new`.
For batches, `vrename_with` and `vrename_each` apply one mode, including
any guard, to every pair. Each rename commits independently.

### Guarantees and limits

The server uses Linux `renameat2` for no-replace and exchange. Both names
must be on the same filesystem. The backing filesystem can reject a flag.
Final symlinks are entries in their own right.

A guard holds the destination filehandle. The server compares it while
holding the export write lock through the rename. **All namespace writers
must go through this server** for the comparison and rename to be atomic
relative to those writers. A local process or a second server can change
the name between the check and the syscall. This check does not protect the
source, detect edits inside a directory, or detect removing and restoring
the same object. Use stable parent directories and the issuing filesystem.
If the backing filesystem provides no inode birth time, the server rejects
MATCH with `NFS4ERR_NOTSUPP` because a recycled inode could match a stale
guard. No-replace and unconditional exchange do not need birth time.

### TreeBuilder

| Mode | With RENAME2 enabled |
| --- | --- |
| `Atomic` | Stage a sibling and publish exclusively. A competing creator wins. |
| `Replace` | Observe the root at the start of staging. Exchange only with that directory, or use no-replace if it was absent. Clean up the displaced tree best effort. |
| `MergeStrict`, `MergeSkip` | Publish completed writes and copies with no-replace. Report a conflict or skip an existing regular file, respectively. |
| `Fresh`, `MergeReplace`, `MergeOverwrite` | Unchanged. Create directly, replace by rename or update in place, respectively. |

A rejected exchange never triggers destructive fallback. On standard NFS,
`Atomic` is unsupported, `Replace` clears an existing root before writing,
and strict/skip file publication requires hard links.

### Wire format and detection

Use the standard `RENAME` saved source directory and current destination
directory filehandles. The argument after opcode 128 is encoded in XDR order.

```xdr
struct RENAME2_4args {
    RENAME4args names;   /* oldname, newname */
    uint32_t flags;
    nfs_fh4 expected;    /* counted opaque, at most 128 bytes */
};
```

The result discriminant is 128. The body is `RENAME4res`, including both
directory change records on success. Always encode the expected handle
field, using zero length unless MATCH is set.

| Flags | Rust mode | Effect |
| ---: | --- | --- |
| 0 | `Replace` (normally sent as 29) | Ordinary rename |
| 1 | `NoReplace` | RENAME_NOREPLACE, fail with `NFS4ERR_EXIST` if occupied |
| 2 | `Exchange` | RENAME_EXCHANGE, both names must exist |
| 4 | `ReplaceIf` | MATCH, replace only the observed destination |
| 6 | `ExchangeIf` | MATCH plus RENAME_EXCHANGE |

An absent guarded destination returns `NFS4ERR_NOENT`. A different handle
returns `NFS4ERR_NOT_SAME`. A wrong-sized MATCH handle returns
`NFS4ERR_BADHANDLE`. Unsupported flag combinations and unexpected handles
without MATCH return `NFS4ERR_INVAL`.

On connect and reconnect the opted-in client requires minor version 2.
It sends `SEQUENCE, RENAME2` with neither directory set, both names and the
handle empty, and the dedicated v1 probe value `0x564e0001` in flags.
Only `NFS4ERR_SAME` for that operation confirms the version. This probe
works on read-only exports and grants no write access. A disabled server
or earlier minor version returns `OP_ILLEGAL` with `NFS4ERR_OP_ILLEGAL`.
The client rejects an unconfirmed extension. The probe cannot make a
private opcode safe to send to an arbitrary endpoint.

### Replay and testing

The client requests a cached session reply for RENAME2 mutations. A
duplicate request with the same session, slot and sequence must return
the cached result. A new exchange would swap the names back. After a lost
reply with unknown outcome, inspect both names before taking further action.
Failure and delay rules for `RENAME2` count probes too. The probe returns an
error status, so `--drop-reply-on RENAME2:1` targets the first successful
cached mutation.

Run `cargo test -p vnfs-test-server --test rename2` for loopback client
and tree publication tests. The Linux `scripts/test-vnfs-server.sh replay`
suite also drops an exchange reply, replays the same request and checks
invalid wire arguments.

## TRY_GROUP v1

Read optional files without checking their existence first. A missing path
produces a per-input error and later groups still execute. Start the test
server with a disposable export, optionally read-only (the default).

```sh
export_dir=$(mktemp -d /tmp/vnfs-example.XXXXXX)
printf A > "$export_dir/a"
printf C > "$export_dir/c"
cargo run -p vnfs-test-server -- --try-group "$export_dir" 127.0.0.1:12049
```

```rust
use vnfs::{VfsiExt, nfs::Nfs};

fn main() -> std::io::Result<()> {
    let fs = Nfs::builder("127.0.0.1:12049")
        .experimental_try_group(true)
        .connect()?;
    let rows = fs.vread_each(&["a", "missing", "c"])?;
    assert_eq!(rows[0].as_ref().unwrap(), b"A");
    assert_eq!(rows[1].as_ref().unwrap_err().cause().kind(), std::io::ErrorKind::NotFound);
    assert_eq!(rows[2].as_ref().unwrap(), b"C");
    Ok(())
}
```

The standalone `NfsVecFs` builder accepts the same option. The fast path
handles whole-file reads in full merged mode. Ranges, descriptors, explicit
phased mode and ineligible path batches use the ordinary implementation.
Symlinks that require resolution go through the existing resolver. The
strict `vread` API still reports failure. Inputs share the usual byte limit.
Concurrent namespace changes can affect which object OPEN selects. After
OPEN, all chunks come from that object. Contents can change during a read.

### Wire format

The request and result both use opcode 129. V1 compresses a fixed sequence
into one operation. A one-based step number and inner status represent the
executed prefix. All prior steps succeeded. There is no arbitrary operation
array, recursive dispatch, mutation or user-selected stateid.

```xdr
struct TRY_GROUP4args {
    uint32_t version;        /* 0x564e0101 */
    nfs_fh4 root;
    opaque path<4096>;
    count4 count;
};
struct TRY_GROUP4resok {
    uint32_t version;
    uint32_t step;
    nfsstat4 inner;
    nfsstat4 cleanup;
    nfs_fh4 retained;
    stateid4 state;
    READ4resok read;
};
union TRY_GROUP4res switch (nfsstat4 status) {
case NFS4_OK: TRY_GROUP4resok result;
default: void;
};
```

On each connection, including reconnects, the opted-in client requires
minor 2 and sends a cached SEQUENCE and an empty group (both buffers empty,
count zero). Only a successful version echo with every other field zero
confirms support. The test server returns OP_ILLEGAL when disabled or on
minor 1. An unknown version returns NOTSUPP. Negotiation fails closed.

A data group requires a positive count and a relative slash-separated path
of 1–29 nonempty components excluding dot, dot-dot and NUL. Each group gets
fresh filehandle and stateid context. The sequence is PUTFH(root), one
LOOKUP per parent, read-only OPEN of the leaf without create, READ at
offset zero, then close on EOF or retain for continuation. At most 32 steps
execute. A successful single-component path ends at step 4. A missing leaf
ends at step 2 with inner NOENT. A failed READ still runs cleanup. The
primary error stays in inner and a separate close error goes in cleanup.
A failure before or during READ carries empty data, zero EOF, no handle
and zero state. If only the inline CLOSE fails, inner and cleanup carry
its status. The confirmed bytes and EOF remain available as read progress
and count against the shared byte limit. Completed reads clear handle and
state. A short non-EOF reply supplies the exact handle and stateid for
ordinary batched READ and CLOSE operations. Distinct temporary owners
isolate aliases. No group changes the outer current or saved handle.

If earlier groups retain enough opens to reach the per-client limit, the
server returns outer NFS4ERR_RESOURCE before resolving the next path.
The client finishes the retained reads, closes their states and resumes
at the rejected group. Before opening more files, it drains deferred closes
from both retained groups and ordinary descriptors, including symlink fallbacks.
Continuation waves limit both read size and the number of files to the
remaining byte budget. Once it is exhausted, the client probes one file at
a time with a one-byte READ to distinguish EOF from an oversized file.
If a continuation READ fails and the CLOSE reply is lost, the outcome is
unknown and preserves the READ error and any confirmed prefix.

Malformed requests, unavailable replay space, security and session failures
can stop the outer COMPOUND. The server requires cachethis and checks the
worst-case reply for a contiguous run before opening a file. The calculation
includes each operation header once and reserves space for an error from
the operation following the run, if any. With the flag
enabled it negotiates at most four slots and up to 1 MiB of cached reply
per slot, subject to the client offer and global reservation limit. This
affects standard peers on the same test endpoint too. Replaying the same
session, slot, sequence and request returns the cached payload and retained
state. The high-level client surfaces ambiguous transport failures without
reopening the path. It may reconnect after a rejected initial SEQUENCE or
before dispatching a new call on a quarantined connection. Paths queued
locally for fallback do not count as dispatched groups.

With `--state-dir`, the server records a retained OPEN before returning
its stateid. The ordinary CLOSE removes that grant. Probes, misses and
inline reads that release their OPEN leave the recovery ledger unchanged.
The ledger distinguishes compact private group IDs from ordinary owner byte
arrays. On restart, the server discards private grouped opens because clients
cannot reclaim them. They neither start grace nor delay its completion for
ordinary clients. The server batches ledger writes across grouped opens and their
PUTFH/CLOSE operations while holding the export write lock. It persists the
successful prefix even when a later operation fails, before releasing that
lock or caching the reply.

Run `cargo test -p vnfs-test-server --test try_group` on Linux with Python 3
for real RPC tests, including dropped replies and name replacement.
See the [benchmark](../benchmarks/nfs-try-group/README.md).

## TRY_GROUP v2

The same private opcode now supports independent path metadata queries.
With the opt-in above, use the existing `Vfsi` methods. For example, after
connecting to the sample export, query both files and the missing path in
one call.

```rust
use vnfs::Vfsi;
let rows = fs.vattrs_each(&["a", "missing", "c"], Default::default())?;
assert_eq!(rows[0].as_ref().unwrap().len(), Some(1));
assert_eq!(rows[1].as_ref().unwrap_err().cause().kind(), std::io::ErrorKind::NotFound);
assert_eq!(rows[2].as_ref().unwrap().len(), Some(1));
```

After confirming v1, the client sends a second cached empty probe on each
connection. It uses version `0x564e0102` with empty root and path and a
zero recipe. A v1-only peer can decode this exact envelope and return
`NFS4ERR_NOTSUPP`. In that case reads still use v1 and metadata uses
standard NFS. Success must echo v2 with zero step, inner status and recipe.
Other probe failures reject the opt-in. Unconfigured peers never probe.

### Metadata wire format

The first four fields keep the v1 envelope layout. The last word now
selects a fixed terminal operation. The request ends there except for
GETATTR, which appends a standard attribute bitmap. Only probe (0),
GETATTR (9) and READLINK (27) are legal. There is no nested COMPOUND.

```text
request       version:u32, root:nfs_fh4, path:opaque<4096>, recipe:u32
              GETATTR only: request:bitmap4
outer error   status:nfsstat4
outer OK      OK, version:u32, step:u32, inner:nfsstat4, recipe:u32
              inner OK and GETATTR: returned:bitmap4, values:opaque<4096>
              inner OK and READLINK: target:opaque<4096>
```

A nonempty path uses the v1 component rules. A zero-length root means
PUTROOTFH. An explicit handle means PUTFH. LOOKUP runs for every component
including the leaf, followed by the selected operation. Steps are logical,
one-based positions, so a successful single-component query ends at 3.
A failed lookup or terminal operation reports its step and native status
with no payload. Later groups continue. Oversized attribute values return
inner `NFS4ERR_REP_TOO_BIG`.

Within a run, adjacent metadata requests starting at the same directory
and naming the same parent can share the resolved parent handle as in an
ordinary SAVEFH/RESTOREFH walk. An external rename may therefore leave
those siblings referring to the previously resolved directory. Each leaf
is looked up afresh. Failed parent walks are never shared. No group changes
the outer current or saved handle. No metadata operation creates an OPEN,
returns a stateid or writes a recovery grant.

The server reserves the entire contiguous run before execution, including
mixed v1 and v2 operations. Each v2 result includes an eight-byte operation
header and 16 fixed bytes. GETATTR reserves another 16 bytes for a
three-word bitmap. Both data recipes reserve four length bytes and 4096
payload bytes. Session, replay and outer failure rules follow v1.

### Client behavior

- `vattrs_each` preserves per-input masks and the final symlink policy.
  The existing decoder interprets the returned bitmap. The ordinary path
  handles descriptors, object handles, roots and paths that cannot fit.
- `vread_link_each` reads the link directly. `vfilesystem_stats_each` requests
  filesystem attributes and TYPE together so it can follow final links.
  The existing resolver handles symlink ancestors and unresolved inputs.
- Completed indices stay in their original slots during fallback and
  read-only session recovery. The server can replay a cached mixed reply
  even after a name changes. This gives no cross-path snapshot.
- The wire protocol supports heterogeneous compounds. Each portable call
  requests a single operation family. There is no portable vector ACCESS
  caller today. A future ACCESS recipe would need a requested permission
  mask and separate supported and allowed masks. GETATTR mode bits alone
  cannot provide those results.

See the [metadata measurements](../benchmarks/nfs-try-group/README.md#metadata).
