# vNFS protocol extensions

Use these experimental operations only between explicitly configured peers.
The numbers below are private choices and may collide with future standards
or other implementations. Default clients send standard NFS operations only.
Keep the server options off on endpoints shared with unrelated clients.

| Operation | Decimal opcode | Protocol | Server option | Client builder |
| --- | ---: | --- | --- | --- |
| [RENAME2 v1](#rename2-v1) | 128 | NFSv4.2 | `--rename2` | `experimental_rename2(true)` |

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
