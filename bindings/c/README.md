# vfsi-c

Use `vfsi-c` to batch file operations from C across local filesystems,
NFS and SMB. The same API accepts Unix paths as bytes, so applications
such as Git can pass filenames without converting them to UTF-8.

The public header is checked in at `include/vfsi.h`. A build generates the
same header under Cargo's `OUT_DIR`; it never modifies the source tree. Build
with:

```sh
cargo build -p vfsi-c
```

Use `vfsi_vread_each` to read independently under shared and per-file limits.
The callback receives the original index and borrowed bytes for each success.
Check the batch status first, then each input status. A missing path leaves
successful siblings available, including repeated paths.

Run `ci/ports/check-c-headers.sh` for native C99, C11, and C++ header checks,
optional-symbol loader checks, and POSIX field projection on Linux or macOS.
This check uses the checked-in headers and does not build a backend library.

The optional `include/vfsi_posix.h` helpers project SDK attributes into
native `struct stat` fields. When compiling in strict C mode, enable the
POSIX.1-2008 declarations before any system header, for example with
`cc -std=c11 -D_POSIX_C_SOURCE=200809L -I path/to/include -c consumer.c`.

Applications that keep VFSI optional at runtime can include
`include/vfsi_dynamic.h` after the library is installed. After a successful `vfsi_vvisit`,
call `vfsi_validate_listing(&results[i], received[i])` for each input before
publishing buffered rows. Even an empty directory must report completion.

For shallow listings, put mandatory fields in `attributes` and best-effort
fields in `optional_attributes`. Check `attrs->returned` before using a
best-effort field. Missing optional values leave the rest of the listing usable.
MODE and any requested scoped identity are mandatory.

Use `vfsi_dynamic_open(&api, path, vfsi_has_directory_cursors, &error)` to
open a library and require cursor support in one call. Pass a null predicate
to require only the base ABI. Failure closes any new handle and leaves the
output table untouched. On success keep the handle until all SDK objects
have been released, then call `dlclose(api.handle)`.

For a handle you already own, `vfsi_dynamic_load()` resolves the common optional port-facing symbols and
checks the ABI once, so each application does not need to maintain its own
`dlsym` declarations. The caller still owns the `dlopen` handle, decides which
optional operations it requires, and keeps the library loaded until all calls
finish. This header does not change the C ABI; consumers that need the helper
should require a `vfsi-c` version that packages it.
On Linux, link applications that use this loader with `-ldl`; this is required
on glibc versions before 2.34, where `dlsym` is provided by a separate library.

## Open a mounted path

Include `vfsi_mount.h` with POSIX.1-2008 declarations enabled.
Ports can use `vfsi_selected_backend(getenv("VFSI_IMPL"))` to select `local`
(including the `dummy` alias) or `nfs`. A null result means native fallback.
`vfsi_mount_options_from_env(whole_mount)` borrows `VFSI_HOST`, `VFSI_EXPORT`
and `VFSI_MOUNT` for an immediate open. Keep the environment stable until
the call returns.

Call
`vfsi_nfs_open_path(&api, path, NULL, &fs, &scope)` to inherit the kernel
mount settings. For explicit overrides pass a `vfsi_mount_options` pointer
and a canonical absolute path. Set `whole_mount` when traversal can leave
the initial subtree. Explicit mappings return an owned root in `scope`.
Recheck it with `vfsi_validate_mount` before reuse and free it with `free`.
An automatic connection returns a null scope.

## Query multiple paths

Given an open filesystem handle, pass both paths to `vfsi_statv` in one call.
Check each result before reading its attributes, even if the batch failed.

```c
#include <stdio.h>
#include <vfsi.h>

vfsi_result report_sizes(struct vfsi_fs *fs)
{
    vfsi_stat_op files[] = {{.path = "/a"}, {.path = "/b"}};
    vfsi_result items[2];
    vfsi_result batch = vfsi_statv(fs, files, 2, items);
    for (size_t i = 0; i < 2; ++i) {
        if (items[i].category == VFSI_ERROR_NONE)
            printf("%s: %llu bytes\n", files[i].path,
                   (unsigned long long)files[i].attrs.size);
        else
            fprintf(stderr, "%s: error %u\n", files[i].path, (unsigned)items[i].err_no);
    }
    return batch;
}
```

## ABI compatibility and batch results

Consumers that load the library dynamically must call `vfsi_abi_version()`
and require `VFSI_ABI_VERSION` before resolving or invoking the rest of the
API. Attribute structures also carry their size and ABI version.

ABI v4 requires matching headers and library. Rebuild consumers after upgrading.
Use `vfsi_vread_each` for bounded whole-file reads and
`vfsi_nfs_open_mount_export` for explicit mount mappings. The dynamic loader
leaves unavailable operations null. Check the functions needed for the chosen
operation before opening files or publishing callbacks.

Vector operations include `vfsi_openv`,
`vfsi_closev`, `vfsi_statv`, `vfsi_setattrv`, `vfsi_preadv`, `vfsi_pwritev`,
`vfsi_mkdirv`, `vfsi_removev`, `vfsi_renamev`, and `vfsi_copyv` calls. They
return a uniform `vfsi_result`. The overall `index` is the completed count on
success, the failing element when known, or `VFSI_INDEX_UNKNOWN`. The
`category` is protocol-independent, `err_no` retains the backend status, and
`message` carries transport diagnostics.

Provide one `vfsi_result` per element and inspect every slot, including after
an overall failure. A request rejected before submission marks the failing
element when known and leaves the rest not attempted. Close, attribute updates,
mkdir, remove, rename, and copy preserve independently confirmed outcomes
after submission. Their item results use `VFSI_ERROR_NOT_ATTEMPTED` for work
that was skipped and retain the cause in `err_no` and `message`. The overall
result keeps the selected failure's diagnostic category. Some other calls
mark sibling outcomes indeterminate when their completion cannot be established.

A trailing slash or final `/.` requires a directory. Omit the trailing slash
for removal and rename on remote backends and for attribute updates on all
backends. Linux local removal and rename can also enforce a trailing slash
at mutation time. Removal, rename, and raw mkdir reject final `/.` operands.

## Scoped object identity

`vfsi_attrs.fileid` alone is not an object
identity: unrelated filesystems or servers can report the same number. Use the
separate versioned `vfsi_object_id` and these optional exports:

- `vfsi_get_object_id(fs, path, flags, &id)` follows the final symlink by default;
  `VFSI_OBJECT_ID_NOFOLLOW` queries the link itself.
- `vfsi_fget_object_id(fs, fd, &id)` identifies the object pinned by an open C
  descriptor, even after rename or a supported backend reconnect.
- `vfsi_get_object_idv(fs, ops, count, results)` batches paths and retained
  descriptors. Set a path operation's `fd` to -1, or a descriptor operation's
  `path` to NULL. Follow/no-follow changes partition the vector into runs.
  If the count exceeds the planning entry limit, the call returns `EFBIG`
  with `VFSI_INDEX_UNKNOWN` and leaves both arrays untouched.

All three return `vfsi_result`. Initialize each output header before calling:

```c
struct vfsi_object_id id = {
    .struct_size = sizeof(id), .version = VFSI_OBJECT_ID_VERSION
};
struct vfsi_result result = vfsi_get_object_id(fs, "/file", 0, &id);
if (result.category == VFSI_ERROR_NONE) {
    /* Compare namespace_id, fs_id[0], fs_id[1], and fileid together. */
}
```

`fs_id` preserves the complete 128-bit backend value, high word first.
`namespace_id` is a nonzero comparison token within this process and loaded
library instance, not a persistent identifier. Local roots/mount views share
the local namespace. NFS views using the same configured endpoint share a
namespace regardless of export root, mountpoint or minor version; different
endpoint spellings remain conservatively distinct. Different servers/unknown
backend namespaces cannot alias just because their numeric IDs match. Do not
compare IDs across processes/library reloads, and do not assume durability:
servers can reuse IDs after deletion or reconfiguration.

The query requires both ID components; missing fields return Unsupported, never
fabricated zero values (real zero values remain valid). A vector operation may
also supply optional `vfsi_attrs *attrs` output: attributes and identity then
come from the same GETATTR response. Git uses this to refresh cached stat data
coherently and projects complete namespace/filesystem pairs to collision-free
process-local `st_dev` values, preserving `fileid` as `st_ino`. These projected
device values are not persistent kernel mount/device numbers.

Only successful outputs may be used. All headers/targets are preflighted before
I/O; a preflight rejection leaves payloads untouched. Before dispatch, valid
payloads are cleared; backend failures therefore cannot expose stale IDs.
The output header permits rejecting older/smaller layouts without an overrun
and writing only the supported prefix of larger v1 storage. Future layouts
must use a new version, not change the stride of existing C structures.

Git uses the cursor listing with inline identities so a second metadata
query cannot race the original directory scan.

## Streaming reads

`vfsi_read_streamv()` reads multiple paths in bounded chunks. `chunk_size`
limits each read and `memory_limit` bounds the aggregate bytes requested per
batch. Each wave completes before callbacks run outside backend locks.
Callbacks can query the same handle and return `false` to stop successfully
before the next wave. Callbacks identify each file by its input index.
On success, the result's `index` counts files whose EOF was delivered,
including an EOF callback that stopped the stream. Keep the handle and
inputs live for the entire call.

## Connecting to NFS and SMB

For an NFS mount whose source is `server:/exports/repos` and whose local
mountpoint is `/mnt/repos`, use:

```c
vfsi_nfs_open_mount_export("server", "/exports/repos", "/mnt/repos", &fs);
```

Use `"/"` as the export root for the NFSv4 pseudo-root. Supply absolute
mountpoints and export roots without `..` components. Invalid paths return
`EINVAL` before a connection is attempted.

`vfsi_nfs_open()` negotiates NFSv4.2 and falls back to v4.1.
`vfsi_nfs_open_minor()` pins either minor version. Use
`vfsi_nfs_minorversion()` and `vfsi_capabilities()` to inspect the resulting
connection; `vfsi_copy()` uses server COPY when advertised and otherwise
falls back to client-side copying.

For a Samba or other SMB2/3 share, use:

```c
vfsi_smb_open("server", "share", "username", "password", "domain", &fs);
```

The username, password, and domain may be empty strings for guest access.
`vfsi_smb_dialect()` reports the negotiated dialect (`0x0202` through
`0x0311`). Small path I/O and metadata operations use related SMB compounds;
independent vector elements are multiplexed concurrently while dependent
mutations remain ordered. Large transfers honor the negotiated read/write
limits. `vfsi_copy()` uses
SMB server-side copy when supported and switches that connection to client-side
copying after an unsupported response that confirms no progress.

SMB paths must be valid UTF-8. Unix permission modes and symlink/hard-link
operations require SMB POSIX extensions, which this backend does not yet
expose; chmod and link operations therefore report `ENOTSUP`.
Use `vfsi_capabilities()` and the granular `VFSI_CAP_*` bits to distinguish
these optional semantics from portable file, directory, and I/O operations.

Example C smoke test (creates its local test root if missing; the backend
itself requires an existing directory):

```sh
cc -I bindings/c/include bindings/c/tests/smoke.c \
   -L target/debug -Wl,-rpath,"$PWD/target/debug" -lvfsi_c -ldl \
   -o /tmp/vfsi_smoke
/tmp/vfsi_smoke /tmp/vfsi_root
```

Run the same smoke test against a guest-accessible SMB share with:

```sh
/tmp/vfsi_smoke --smb 127.0.0.1 vfsi-test
```

Normal builds statically include the packaged ntirpc archive from
`libntirpc-sys`; no system ntirpc or adjacent ntirpc shared library is needed.
The dynamic library still depends on platform libraries such as liburcu and,
when enabled, Kerberos. The build retains an origin-relative RUNPATH to
`target/<profile>/vfsi-libs` for shared ntirpc objects from compatible dependency
overrides; deploy that directory only if your override requires it.
Static-library consumers must link the remaining platform dependencies.
Use `cargo rustc -p vfsi-c --lib -- --print native-static-libs` to inspect them.

## Building an SDK

The current SDK build requires Rust 1.90 or later.

Run `python3 build-sdk.py --registry-only --prefix /path/to/sdk` from a
published `vfsi-c` crate checkout. The recipe uses the locked dependency graph,
rejects non-registry dependencies, installs headers and the shared library with
its optional native runtime directory, and copies the project license notices
when present in the crate. It writes `versions.json` with actual dependency
versions. `--profile dev` selects a development build. For a workspace
checkout omit `--registry-only`; `--target-dir` can reuse an existing build cache.
Ports can use `VFSI_SDK_SOURCE` to opt into this local recipe while retaining their
published SDK pin for default builds.

The optional identity-listing export returns filesystem-scoped identity with
the attributes from the same directory observation, without a subsequent
GETATTR pass. The optional mount-info callback shares discovery validation with
the mount constructor, so port adapters do not need to parse mount tables.
The native POSIX header contains checked scalar field projection only; callers
still supply scoped identity separately and must not confuse synthetic device
values with kernel device IDs.

## Retained directory cohorts

Use `vfsi_vvisit` for a bounded shallow scan. Pass null cursors and zero flags
for ordinary paths. Supply a cursor array and `VFSI_LIST_CHILDREN` to retain
selected subdirectories for later descent. Free unused children with
`vfsi_dir_cursor_free`. Add `VFSI_LIST_IDENTITIES` when rows need borrowed
identities from the same listing. Both flags are independent. A listing error
before delivery lets applications fall back to a native scan.

### Keep directory entries after a listing

Call `vfsi_vlist` with a writable cursor array for a complete, owned listing
per operand. Start with null cursor slots. Read `list.entries[i].name` and
`name_len` while the listing lives. Each directory has its own name buffer
and optional identity array. Release even empty listings with
`vfsi_listing_free(&list)`. Release any seeds left after preflight rejection.

The `vfsi_snapshot.h` helpers move child cursors out with
`vfsi_listing_take_cursor` and scatter a bounded group to separate slots
with `vfsi_vsnapshot`. They validate original path lengths before exposing
any directory. For cursor-based `vfsi_vvisit`, rows for each operand arrive
together in input order.

### Prefetch from existing metadata

Pass an array of `vfsi_prefetch_op` to `vfsi_vprefetch_entries`. Set each
path and its listing attributes, leaving unwanted slots zeroed. Reuse the
remaining byte counter across groups. Each successful slot owns a buffer
compatible with `free()`, even for an empty file. Free every non-null buffer
even after a batch error. A null pointer indicates a skip or an individual
error (see `err_no`). Files may change between listing and reading.

## Independent I/O outcomes (optional symbols)

Use `vfsi_preadv_ex` and `vfsi_pwritev_ex` for independent outcomes and
confirmed byte counts. Choose native fallback before dispatch. Replaying
a failed write can duplicate data.

A successful batch return means the item array contains accepted execution
outcomes, not that all inputs succeeded. Inspect each `vfsi_io_result.status`
and `failure_state` (`VFSI_IO_*`). The operation's `got`/`wrote` field is
the sole confirmed byte count, including failed prefixes. Only `offset_known`
authorizes using the returned actual offset. Failed append prefixes do not
invent a position, and `Unknown` never authorizes mutation replay.

### Optional Linux NFS read cache

Call `vfsi_nfs_enable_read_cache(fs, directory, max_bytes, 4096)` once on a
new, exclusively owned NFS client before opening any files. Check its errno
return value. The private local disk directory must be owned by the caller
with mode 0700. Use `vfsi_pread`, `vfsi_preadv` or `vfsi_preadv_ex` on
read-only descriptors. Each open checks access and validates persistent
filehandle and version evidence. Stream and path reads bypass this cache.
Concurrent external writes can yield mixed data until reopen. The store
starts cold on every session, trusts local storage and has no checksums.
See [vfsi-cache](https://github.com/vmingchen/vnfs/tree/main/crates/vfsi-cache).
