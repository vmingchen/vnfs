# vnfs-test-server

Test an NFS client against a local directory on Linux. Inject delays,
operation failures or lost replies to exercise recovery paths on demand.
The server supports NFSv4.0, NFSv4.1 and NFSv4.2. It starts read-only on
loopback port 12049 without rpcbind.

```sh
cargo run -p vnfs-test-server -- /absolute/path/to/export
cargo run -p vnfs-test-server -- --rw /absolute/path/to/export 127.0.0.1:12050
```

Use `--rpcbind` with a dedicated local rpcbind fixture when
a client relies on RPC service discovery. The server registers NFS program
100003 version 4 and releases its registration on SIGTERM or SIGINT.

Use `--rw --rename2` for [experimental NFSv4.2 RENAME2](../../docs/NFS_EXTENSIONS.md).
Enable it explicitly on the client too. For conditional updates, route all
namespace changes through this one server. Failure and delay rules for `RENAME2`
count the connection probe. Reply-drop rules count successful operations.

See the [v4.1 and v4.2 operation matrix and Ganesha differences](PARITY.md).
This example enables only session-based minor versions and injects one
callback control failure.

```sh
cargo run -p vnfs-test-server -- --minor-versions 1,2 --rw --delegations --pnfs \
    --fail-on BACKCHANNEL_CTL:1:DELAY /absolute/path/to/export
```

Run it as a dedicated unprivileged user with trusted local clients and a fixture
directory under your control. File access uses the daemon's effective
permissions. Sessions negotiate up to 64 forechannel slots by default.
Use `--slots N` to set the server limit from 1 to 1,024, matching Ganesha's
`slot_table_size` range. Each slot tracks its own sequence and replay result.
The server reserves the negotiated reply cache for every slot and returns
NFS4ERR_RESOURCE if a new session would exceed the shared 128 MiB replay
budget. READ and GETATTR compounds using cached handles can run together.
Namespace changes and cold handle resolution take exclusive access.
NFSv4.1 and NFSv4.2 can establish and destroy sessions within a compound.
Destruction requires a bound connection. When a compound destroys its own
session, destruction is the final operation and discards the session's slot
replies. CREATE_SESSION retains its latest reply per client independently of
those slots. Its sequence counter wraps at 32 bits, and session IDs stay
distinct across wraparound. A client can supply callback credentials when
creating a forechannel-only session, then activate its backchannel with
BIND_CONN_TO_SESSION.
A successful bind renews the client lease. A compound that exceeds the
negotiated operation limit executes through the last permitted operation and
returns TOO_MANY_OPS at the next one.
A cacheable retry replays that result without repeating any mutations.
An uncached retry preserves an illegal or unsupported second operation's
original error, even with a negotiated reply cache size of zero.
BACKCHANNEL_CTL installs or updates the callback program and AUTH_NONE or
AUTH_SYS credentials for the specified session. It preserves callback slot
state and the bound transport. A forechannel-only session can install
credentials before BIND_CONN_TO_SESSION. Unregistered callback GSS handles
return NOENT. EXCHANGE_ID supports SP4_NONE. Requests for SP4_MACH_CRED
return INVAL and SP4_SSV returns ENCR_ALG_UNSUPP. RPC authentication and
privacy are configured independently. The bound address and port identify the server owner and scope
across restarts. Each daemon start still assigns fresh client and session IDs.
Use `--minor-versions 0,1,2` to select the enabled minor versions. The
default enables all three. A request for a disabled or unknown minor
version returns NFS4ERR_MINOR_VERS_MISMATCH before executing any operation.
NFSv4.0 uses sessionless compounds, client registration and renewal, and
separate open-owner and lock-owner replay state. Its duplicate request
cache also handles retransmissions after a TCP reconnect.

Each export uses the Linux descriptor operations in `vfsi-posix`. A cached
node holds an export-scoped `FsObjHandle` backed by an `O_PATH` descriptor.
LOOKUP pins the final component itself, including symlinks. Regular-file
creation pins the inode returned by the kernel, so replacing its name cannot
redirect an OPEN.
Reopening a regular file uses `/proc/self/fd` and checks access again.
RENAME and REMOVE operate relative to pinned parent directories.
COPY uses positioned Linux `copy_file_range` through `vfsi-posix` where
available, falling back to buffered I/O at the first uncopied byte. Both paths
preserve shared file offsets, cancellation checks and the final data sync.

The server maintains its own NFS wire handles, OPEN state, locks and replay
records. It never sends a process-local `FsObjHandle` to a client.

The server keeps a bounded descriptor cache and evicts older inactive
handles. Live opens, cached ancestors, and cached handles below directories the
daemon cannot enumerate stay pinned. Resolving an evicted handle, including
after a daemon restart, requires a backing filesystem that exposes birth times
and a path the daemon can enumerate from the export root. An already evicted
handle can become stale if permission or namespace changes prevent that scan.
Filesystems without birth times still need pinned handles and are subject to the
descriptor limit. Live session and replay state are process-local.
When an object is unlinked locally while its handle is pinned, GETATTR,
VERIFY, and NVERIFY can use its last observed metadata for up to 60 seconds
from the observation. Attribute requests return STALE once that snapshot
expires. A stateful WRITE or successful SETATTR refreshes the snapshot.
SETATTR can change an unlinked inode while it has live open or delegation
state. Otherwise it reports STALE and invalidates the cached handle.
When REMOVE or an overwriting RENAME removes an open file's last name, the
open state still allows I/O and attributes reflect the unlinked inode until
the last state closes. When unlink happens directly on the backing
filesystem, previous anonymous data I/O can keep the inode usable until its
filehandle is evicted. COMMIT can flush an unlinked inode using live state
or that cache entry. Without either, COMMIT reports STALE and invalidates the
cached handle. When data I/O confirms an inode has gone stale, subsequent
PUTFH calls also return STALE. READDIR retires removed directory handles
the same way. Live objects report current filesystem metadata.
An attempt to create through a locally removed directory returns STALE and
invalidates the directory's cached handle. LINK and RENAME also report STALE
when the target directory has been removed and the source still exists.

Use `--cross-mounts` to traverse nested local filesystems that provide Linux
exportable filehandles. The fixture rejects tmpfs and network mount boundaries.
Each nested filesystem reports its own FSID and capacity, and filehandles can
resolve after daemon restart while the filesystem remains mounted. At a nested
mount root, MOUNTED_ON_FILEID identifies the covered directory while FILEID
identifies the mounted root. GETATTR falls back to FILEID if it cannot read
the covering directory's parent. Removing or renaming a mount point returns
NOTEMPTY, and renaming another entry over it returns XDEV. Rename and hard
links across devices also return XDEV.

READDIR uses Linux directory offsets. Use `--readdir-reply-bytes N` and
`--readdir-max-entries N` to set the page byte and entry caps, matching
Ganesha's `Readdir_Res_Size` and `Readdir_Max_Count`. The defaults are
32 KiB and 1,048,576 entries. Client and RPC reply limits can make pages
smaller. The default `--readdir-verifier boot` scopes continuation cookies
to one server instance.
Use `--readdir-verifier none` to return zero verifiers and accept any verifier
on continuation, matching the default Ganesha VFS export. Use
`--readdir-verifier change` to reject older verifiers when the backing
directory's change time changes, matching a Ganesha VFS export with
`UseCookieVerifier = true` and uncached directory attributes.
MAXNAME reports the backing filesystem's component limit, capped at
Linux NAME_MAX (255 bytes).
Names-only requests need directory read permission.
When a client requests RDATTR_ERROR, an entry whose attributes cannot be
read can report its error alongside the other directory entries.

Use `--referrals` to test Ganesha VFS-style referrals. On NFSv4.1 and
NFSv4.2, this advertises SUPP_MOVED_REFER in EXCHANGE_ID. Set the sticky bit and
clear all execute bits on a backing directory, then set its
`user.fs_location` extended attribute to `server:/path`. GETFH reports
NFS4ERR_MOVED at that directory. GETATTR and READDIR report the destination
when the client requests FS_LOCATIONS, or report MOVED directly or through
RDATTR_ERROR. VERIFY and NVERIFY can compare a configured referral's full
location and filesystem ID. For a marker with a missing or invalid
destination, the fixture omits FS_LOCATIONS and returns ATTRNOTSUPP when
asked to compare it.

The writable mode supports existing-file writes, WRITE stability levels,
COMMIT, and guarded, unchecked, and exclusive regular-file creation. It also
supports directory, symlink, FIFO, and socket creation, hard links, renames,
removal, and updates to mode, size, numeric ownership, and timestamps.
CREATE and regular-file OPEN creation accept numeric ownership and timestamps
with the requested mode. EXCLUSIVE4_1 accepts mode, size, and ownership.
Use SETATTR to set timestamps after an exclusive create.

For repeated exclusive creates in one directory, the server can prepare up
to 32 unnamed files at a time. This lets the filesystem combine journal
writes. Only OPENs with no explicit creation attributes that restore the same
saved directory qualify. Persistent recovery, setgid directories and default
ACLs disable preparation. Each OPEN still checks the destination name and
verifier in order. If the parent change time differs across preparation, the
server discards the prepared files. It also releases them before retrying a
lookup, pin or link that failed for lack of descriptors, space or quota.
Aborting a compound drops any unused unnamed files.

The server syncs the exclusive-create verifier and initial attributes before
linking each file. In NFSv4.1 and v4.2 compounds, consecutive exclusive
creates can share a parent directory sync across handle navigation and
GETATTR. The server drains pending syncs before other OPENs and mutations,
before releasing the export lock and before caching or sending a reply,
including on a later operation error. With persistent recovery enabled, it
syncs each publication before recording OPEN state. If a deferred directory
sync fails, the server stops without acknowledging the ambiguous result,
as it does for recovery failures.
COPY still syncs each destination before reporting FILE_SYNC.

Repeated LOOKUPs can reuse a pinned descriptor. A per-directory hint only
selects when to try this shortcut. The server checks the current name without
following the final symlink and matches the device and inode to a live pin.
A miss falls back to descriptor-relative lookup.

Creating character and block devices requires the daemon's OS credentials
to have permission to create device nodes. GETATTR exposes
filesystem capacity and free space. NFSv4.2 supports ALLOCATE, DEALLOCATE,
SEEK, READ_PLUS, IO_ADVISE, and server-side COPY.

To test inter-server COPY, run two processes with separate export directories.
Start each command in its own terminal.

```sh
vnfs-test-server --copy-peer 127.0.0.1:12050 /tmp/source 127.0.0.1:12049
vnfs-test-server --rw --copy-peer 127.0.0.1:12049 /tmp/target 127.0.0.1:12050
```

For paired test processes, `--listen-stdin` accepts a prebound TCP socket on
standard input. Its address must match the supplied loopback address. This
keeps both ports reserved while the peers start.

The repeatable `--copy-peer` option allows exact loopback TCP endpoints.
Without it, COPY_NOTIFY and inter-server COPY are disabled. The source
issues a file-specific grant. Reads must begin within 60 seconds and check
the peer IP, grant and original open state. The owner can revoke the grant
with OFFLOAD_CANCEL. The destination pulls consecutive ranges using READ
and syncs the file before replying. This trusted AUTH_SYS fixture supports
synchronous transfers using PUTFH, SAVEFH, PUTFH, COPY. It does not
authenticate separate processes sharing a loopback IP. Use isolated test
exports. Run `scripts/test-vnfs-server.sh offload` for the two-server tests.

For intra-export and inter-server copies, the following controls apply.
Use `--no-copy-offload` to reject COPY with NFS4ERR_NOTSUPP and exercise
client-side fallback, matching Ganesha's `Copy_Offload = false`.
Use `--max-copy-workers N` to cap active COPY jobs from 1 to 256
(default 8, matching `Max_Copy_Workers`). A full worker pool returns
NFS4ERR_OFFLOAD_DENIED. Completed copies waiting for callback
acknowledgment and zero-byte copies use no worker slots.
Use `--short-copy BYTES` to limit each synchronous or asynchronous COPY
to one range of at most that size, starting at 1 MiB. This combines
Ganesha's `Short_Copy = true` with `Copy_Offload_Chunk_Size`. The server
validates the full requested range before applying the limit. By default,
synchronous COPY transfers the full range while other compounds can proceed.
IO_ADVISE accepts open, lock, and delegation state IDs. CLONE and WRITE_SAME
return NFS4ERR_NOTSUPP. A client can use open, lock, delegation, or
anonymous state IDs for intra-export COPY. Anonymous
COPY observes share reservations and can use an unlinked endpoint while live
open or delegation state retains it. COPY refreshes destination attributes
when it writes data, including when an asynchronous worker completes.
A session can request an asynchronous COPY before a backchannel is available.
While the job is running, the client can poll its progress. If there is still
no usable backchannel at completion, the fixture retires the offload stateid.
A zero count copies through the source EOF.
If no source bytes remain, COPY returns immediately with a zero count.
OFFLOAD_STATUS reports its progress, OFFLOAD_CANCEL signals the worker to
stop, and CB_OFFLOAD reports completion. An explicit CB_OFFLOAD error
allows up to two retries at new callback slot sequences. A lost reply is
replayed at the original sequence before the error retry count advances.
A compound can poll or cancel an
asynchronous COPY using the current stateid returned by COPY.
ALLOCATE and DEALLOCATE accept writable state IDs or anonymous requests
subject to share reservations. Anonymous READ, WRITE, READ_PLUS, SEEK,
ALLOCATE, and DEALLOCATE can still use an unlinked file while live open or
delegation state retains it. SEEK accepts write-only open and lock state IDs.
A SEEK for data in a trailing hole returns EOF with the requested offset.
Anonymous SEEK can inspect a pinned inode without retaining it for later data
I/O.
Use `--force-sync-writes` to match Ganesha VFS with `NFS_Commit = true`.
It makes every nonempty WRITE synchronous and reports FILE_SYNC.
DATA_SYNC requests and zero-byte writes report FILE_SYNC in either mode.
Like Ganesha VFS, COMMIT flushes the file without recalling delegations.

For readable directories without search permission, READDIR can return
file types and inode IDs available from the directory entries. Requests for
attributes that require a child lookup still report access errors.

Use `--filesystem-id MAJOR.MINOR` to match Ganesha's `Filesystem_id` export
option. GETATTR and READDIR report the configured ID for the backing
filesystem at the export root. VERIFY and NVERIFY compare against that
same ID. Both components are unsigned 64-bit integers. Mounted filesystems
and referral targets report their own IDs.

Use `--max-read-offset BYTES` to clip READ and READ_PLUS requests that
cross the configured limit. The default is 2⁶³ − 1 bytes. Requests starting
above it report EOF. A zero-count READ at or below the limit reports no
bytes with EOF clear. READ_PLUS returns no segments at EOF. A zero-count
request before EOF returns an empty data segment at the requested offset. Anonymous reads with no bytes to
return still require permission to read the file. Reads through a write-only
open or lock state ID require read permission and observe deny-read reservations.
`--max-write-offset BYTES` rejects WRITE, ALLOCATE, DEALLOCATE, and
nonempty COPY ranges that exceed the limit with NFS4ERR_FBIG. The default
write limit is 2⁶³ − 1 bytes. An explicit limit can be as high as 2⁶⁴ − 1.
Zero-length WRITE, ALLOCATE, and DEALLOCATE can reach that configured limit.
Nonempty I/O must also fit the backing filesystem's signed offsets. Both
options take byte counts of at least 512.
Use `--max-read BYTES` and `--max-write BYTES` to set the advertised
MAXREAD and MAXWRITE. READ and READ_PLUS also cap data at MAXREAD.
Raw WRITE accepts larger payloads up to the transport limit, as in the
pinned Ganesha VFS build. Values start at 512 bytes and are clamped to the
fixture's transport payload budget.
Zero-length WRITE, ALLOCATE, and DEALLOCATE requests leave the file intact.
Anonymous zero-length requests still require write permission and observe
the export's write offset limit. Share reservations apply when the request
changes a nonempty range. A share conflict on ALLOCATE or DEALLOCATE returns
NFS4ERR_SHARE_DENIED.
DEALLOCATE uses the backing filesystem's hole-punching support and preserves
file size. SEEK returns NXIO for offsets at or beyond EOF. READ_PLUS can
return a short reply at the end of an extent.
On backing filesystems with user extended attributes, NFSv4.2 supports
GETXATTR, SETXATTR, LISTXATTR, and REMOVEXATTR on files and directories.
ACCESS reports advisory read, write, and list rights for those attributes.
FATTR4_NAMED_ATTR reports whether the object has visible user extended
attributes. The fixture's private exclusive-create marker is hidden.
Linux user attributes apply to regular files and directories. For special
files and symlinks, GETXATTR returns NOXATTR, LISTXATTR returns an empty
list, and mutations on writable exports return PERM. No symlink is followed.
Xattr requests on an unlinked inode require live state or cached data.
Without either, the xattr request reports STALE and PUTFH still accepts the
cached handle.
SETXATTR and REMOVEXATTR return non-atomic change info and refresh
metadata immediately. Use `--attribute-cache-seconds 0` to disable the
metadata snapshot retained after local unlink.
The fixture enforces read-only export policy for all attribute mutations.

Across NFSv4.0, NFSv4.1, and NFSv4.2, ACL attribute requests through GETATTR
and READDIR return entries derived from mode bits by default, matching the
standard Ganesha VFS build. Use `--posix-acl` to read Linux access ACLs and
directory default ACLs as NFSv4 entries, with numeric principals for named
users and groups. This option also exposes ACLs to VERIFY and NVERIFY.
Combine it with `--rw` to set access and directory default ACLs through
SETATTR, and to supply ACLs on directory and FIFO CREATE and regular-file
OPEN creation, including EXCLUSIVE4_1. Linux applies the resulting access ACL
to permission bits and inherits directory default ACLs onto new children.

Use `--pnfs` to enable NFSv4.1 file layouts on NFSv4.1 and NFSv4.2.
The fixture advertises one file-layout data device at its loopback listener.
It supports device discovery, layout grants, partial and bulk returns,
layout commits, and NFSv4.2 layout reports. An active write layout can commit
size and modification time after a local unlink. GETATTR reports the updates.
With `--cross-mounts`, an FSID
layout return affects only the filesystem of the current filehandle. File
removal and truncation recall
outstanding layouts. The operation retries after the client returns its layouts
or the server revokes them. With `--state-dir`, clients can reclaim
commits and per-file returns for pre-restart layouts. New layout grants wait
until restart grace ends.

Exclusive creation stores the verifier in a private extended attribute before
exposing the new inode. The OPEN reply reports the creation attributes applied
to the file. The export filesystem must support Linux O_TMPFILE and user
extended attributes for this mode.

Use `--metadata-only` for a read-only metadata export or combine it with
`--rw` to allow namespace and attribute changes. This exercises Ganesha's
MDONLY_RO and MDONLY policies. Standard READ returns NFS4ERR_ACCESS and
WRITE and write-mode OPEN return NFS4ERR_ROFS. The fixture also blocks
data transfers, extent changes, and truncation through NFSv4.2 operations
and size attributes. Data delegations and pNFS layouts are disabled in
this mode.

Use `--umask OCTAL` to apply the Ganesha VFS permission mask to CREATE,
OPEN creation, and SETATTR of MODE. The default is `000`. OPEN of an
existing file preserves its mode, and symlinks retain mode `0777`.

Use `--no-set-client-time` to match Ganesha VFS with `cansettime = false`.
It advertises CANSETTIME as false and rejects SETATTR requests with
client-specified timestamps. Server-selected timestamps in SETATTR and
initial timestamps in CREATE remain supported.

Use `--no-link-support` to advertise LINK_SUPPORT as false and return
NFS4ERR_NOTSUPP for LINK. Use `--no-symlink-support` to advertise
SYMLINK_SUPPORT as false. As in Ganesha VFS, CREATE and READLINK still
work with symlinks in that mode. MAXLINK reports the VFS value of 8.

Use `--enforce-utf8-validation` to match Ganesha's optional
`Enforce_UTF8_Validation` setting. Pathname components and COMPOUND tags
with malformed UTF-8, U+FFFE, or U+FFFF return NFS4ERR_INVAL. Tags longer
than 255 bytes are rejected in either mode before any operation executes.
The default accepts byte names and tags. Symlink targets remain byte
strings in both modes.

Use `--max-open-states-per-client N` to exercise Ganesha's
`Max_Open_States_Per_Client` behavior. A new share state at the limit
returns NFS4ERR_IO. Reopening the same file with the same OPEN owner
reuses its state, and CLOSE frees capacity. A create can reach the
limit after the file has been created. Zero disables the limit and
is the default.

Use `--max-client-ids N` to reproduce Ganesha's `Max_Client_Ids` admission
threshold. Once the number of confirmed IDs across NFSv4 minor versions
exceeds N, new SETCLIENTID and EXCHANGE_ID registrations return
NFS4ERR_RESOURCE. Pending IDs can still be confirmed. Zero disables this
threshold and is the default. The fixture holds at most 128 client records
in total, including pending records.

The server enforces OPEN share reservations and supports OPEN_DOWNGRADE,
advisory byte-range LOCK, LOCKT and LOCKU, and lock-state cleanup on CLOSE
and lease expiry. Conflicting blocking lock requests return DENIED. On
NFSv4.1 and v4.2, a client with a backchannel can receive CB_NOTIFY_LOCK
when the range becomes available and then retry LOCK. A notified range is
provisionally reserved against conflicting NFS lock requests until the retry
or reservation expiry. The server watches NFS and local POSIX lock holders.
CLOSE, lease expiry, and a nonblocking retry before notification cancel a
queued request. Lock ranges that reach Linux's maximum signed offset extend
through EOF, including when reclaimed from a saved ledger. Use
`--no-blocking-locks` to treat blocking requests as
nonblocking or `--fail-on CB_NOTIFY_LOCK:N:IO` to test client polling.
Granted byte-range locks use Linux open-file-description
locks and contend with local POSIX locks on the backing filesystem.
LOCKT checks NFS owners and local locks, excluding the requesting owner's
own locks. LOCK and LOCKT denials encode through-EOF ranges with UINT64_MAX.
Local conflicts have a zero client ID and empty owner. NFS conflicts preserve
the actual client ID and opaque owner bytes.
LOCKT returns STALE when an unlinked inode has neither live state
nor cached data.

Use `--delegations` to grant read and write delegations to clients with a
callback channel. NFSv4.1 and NFSv4.2 clients request delegations over sessions.
NFSv4.0 clients register a TCP callback listener on their loopback address
using AUTH_SYS or AUTH_NONE. The server asks a write-delegation holder for
attributes via CB_GETATTR when another client issues GETATTR. GETATTR returns
NFS4ERR_DELAY while the callback is pending, then reports the delegated size
and change if the file was modified. A failed callback or conflicting I/O
triggers CB_RECALL. Access then waits for DELEGRETURN or revocation after the
lease interval. If an NFSv4.0 client changes its callback registration,
GETATTR retries on the new path and a conflicting request can reissue
an outstanding recall within its original lease window. Combine `--delegations` with
`--state-dir` to reclaim grants after restart, including delegations whose
associated open has already closed.

Use `--read-delegations` to match Ganesha's `Delegations = Read` policy.
Read opens can obtain delegations, and write opens can proceed without
a delegation. `--delegations` enables both types.

On a writable export with delegations enabled, NFSv4.2 OPEN_ARGUMENTS
advertises timestamp delegations. A client can request one when opening a file
and return its cached access and modification times through SETATTR before
DELEGRETURN. A read delegation proxies access time.
The server ignores older timestamps and clamps future timestamps to its clock.
Reported metadata time is kept with the cached filehandle and falls back to
the backing filesystem's metadata time after eviction or restart.

By default leases last 60 seconds and a restart discards all live lock state.
NFSv4.0 operations that require a confirmed client ID return EXPIRED for an
inactive ID from the current boot and STALE_CLIENTID for an ID from an older
boot.
Set `--lease-seconds N` from 1 to 600 to run shorter lease tests. To exercise
protocol reclaim across daemon restarts, pass `--state-dir DIRECTORY` on both
runs. The directory must already exist, have private permissions, and be
outside the export. The backing filesystem must expose birth times for durable
filehandles. The daemon enters grace when the ledger contains previous grants,
allows the prior client to reclaim its opens and locks, and blocks new
conflicting state until grace ends. It tracks sessionless and session-based
client registrations independently, including when their opaque owner IDs
and verifiers match. During grace, RENAME, REMOVE, and SETATTR
return NFS4ERR_GRACE. When all prior clients with saved grants send an
all-filesystems RECLAIM_COMPLETE, the server ends grace early. NFSv4.0 has
no RECLAIM_COMPLETE, so saved NFSv4.0 grants can keep grace active until the
timeout. Set `--grace-seconds N` from 0 to 600 to extend restart grace
independently of the advertised lease. The timeout is the longest of the
configured grace period, the current lease, and the lease saved with the
previous grants. Zero uses the lease durations.

By default SECINFO and SECINFO_NO_NAME advertise AUTH_SYS and AUTH_NONE in
that order. Use `--sec-type sys` or `--sec-type none` to require and
advertise a single flavor. A request using the other flavor receives
NFS4ERR_WRONGSEC when selecting the export root. Parent security queries
follow LOOKUPP and require a directory handle.

For a Kerberos-only fixture, build with `--features rpcsec-gss` and pass
`--gss nfs@hostname`. NTIRPC obtains the service credentials from the configured
Kerberos keytab. Use `--gss-protection krb5`, `krb5i`, or `krb5p` to
require and advertise authentication, integrity, or privacy respectively.
By default security discovery advertises privacy, integrity, and
authentication in that order. Combine `--gss` with `--sec-type sys`,
`--sec-type none`, or `--sec-type sys,none` to allow the specified UNIX
flavors alongside Kerberos. SECINFO and SECINFO_NO_NAME list those flavors
after the Kerberos entries. Use the same service identity when connecting
a client. Run `ci/run-nfs-gss-integration.sh --test-server-mixed` to verify
AUTH_SYS and Kerberos integrity against the same export with injected read
errors. Run `ci/run-nfs-gss-integration.sh --test-server-privacy` to
check encrypted Linux client reads and writes on NFSv4.1 and NFSv4.2 inside
private network and mount namespaces. Each minor version also checks that
an injected REMOVE error leaves the file intact and the retry succeeds even
when the server drops the success reply.

## Fault rules

```sh
cargo run -p vnfs-test-server -- --fail-on READ:2:IO /absolute/path/to/export
cargo run -p vnfs-test-server -- --rw --drop-reply-on CREATE:1 /absolute/path/to/export
```

- `--fail-on OP:N:STATUS` returns the given NFS error before executing the Nth
  matching operation. Use a standard NFSv4 error name, with or without the
  `NFS4ERR_` prefix. `LOCK:1:DENIED` and `LOCKT:1:DENIED` report a simulated
  external exclusive lock over the requested range. With `--pnfs`,
  `GETDEVICEINFO:1:TOOSMALL` reports the configured device reply size.
  `SETCLIENTID:1:CLID_INUSE` uses the request's callback address for the
  synthetic conflict.
  `COPY:1:OFFLOAD_NO_REQS` reports that neither consecutive nor synchronous
  copying is available.
  `LAYOUTGET:1:LAYOUTTRYLATER` asks the client to retry without waiting for a
  notification.
- `--delay-on OP:N:MS` pauses before the Nth matching operation for 1 to
  10,000 milliseconds. Other slots can still process compatible requests.
- `--drop-reply-on OP:N` disconnects the client after executing and caching a
  matching compound. It counts successful matching operations within requests
  for which the client asks to cache the reply. A retry can retrieve the
  cached result.
- `--drop-uncached-reply-on OP:N` disconnects the client after executing the
  Nth successful matching operation among requests that did not ask to cache
  the reply. Use it to test how clients handle an unknown mutation outcome.
  In NFSv4.0, this rule omits the compound reply from the RPC duplicate cache.
  Owner-sequenced operations such as OPEN still use their protocol replay state.
- Rules can be repeated. Occurrences are counted across sessions in server
  processing order. Replays do not advance the counters. Operation names are
  `ACCESS`, `ALLOCATE`, `CLOSE`, `COMMIT`, `COPY`, `CREATE`, `DEALLOCATE`,
  `DELEGRETURN`, `FREE_STATEID`, `GETATTR`, `GETDEVICEINFO`, `GETDEVICELIST`,
  `GETFH`, `GETXATTR`, `IO_ADVISE`, `LAYOUTCOMMIT`, `LAYOUTERROR`, `LAYOUTGET`,
  `LAYOUTRETURN`, `LAYOUTSTATS`, `LINK`, `LISTXATTR`, `LOCK`, `LOCKT`, `LOCKU`,
  `LOOKUP`, `LOOKUPP`, `NVERIFY`, `OFFLOAD_CANCEL`, `OFFLOAD_STATUS`, `OPEN`,
  `OPEN_CONFIRM`, `OPEN_DOWNGRADE`, `PUTFH`, `PUTPUBFH`, `PUTROOTFH`, `READ`,
  `READ_PLUS`, `READDIR`, `READLINK`, `RECLAIM_COMPLETE`, `RELEASE_LOCKOWNER`,
  `REMOVE`, `REMOVEXATTR`, `RENAME`, `RENEW`, `RESTOREFH`, `SAVEFH`, `SECINFO`,
  `SECINFO_NO_NAME`, `SEEK`, `SEQUENCE`, `SETATTR`, `SETCLIENTID`,
  `SETCLIENTID_CONFIRM`, `SETXATTR`, `TEST_STATEID`, `VERIFY`, and `WRITE`.
  `LISTXATTRS` is also accepted for `LISTXATTR`. Failure and delay rules can
  target recognized optional operations including `COPY_NOTIFY`, `CLONE`,
  `DELEGPURGE`, `GET_DIR_DELEGATION`, `OPENATTR`, `SET_SSV`, `WANT_DELEGATION`, and
  `WRITE_SAME`.
  Session lifecycle rules can target `BACKCHANNEL_CTL`, `EXCHANGE_ID`, `CREATE_SESSION`,
  `BIND_CONN_TO_SESSION`, `DESTROY_SESSION`, and `DESTROY_CLIENTID`.
  Standalone CREATE_SESSION replies use their own cache. A DESTROY_SESSION
  that destroys the current compound's session uses the uncached rule.
  Failure and delay rules can target `COPY_WORKER` for asynchronous
  requests and `COPY_SYNC_WORKER` for synchronous requests after COPY admission,
  `CB_NULL` before an NFSv4.0 callback probe,
  `CB_GETATTR` before a delegated attribute query, `CB_RECALL` before a
  delegation recall, `CB_LAYOUTRECALL` before a layout recall, and
  `CB_OFFLOAD` before delivering COPY completion. Suppressing `CB_OFFLOAD`
  leaves the result available through OFFLOAD_STATUS.

To run existing client tests against a faulted fixture, pass the same fault
options to `scripts/test-ci-local.sh --managed-test-nfs nfs`. For a targeted
client test, start the CI fixture directly with
`ci/manage-vnfs-test-server.sh start STATE_DIR EXPORT_DIR` followed by the
fault options, then run the client test on port 2049. The fixture uses
rpcbind and expects a writable export with a `git` subdirectory.

## Live checks

Run on a Linux VM with the NFS client tools and passwordless sudo. The runner
uses private network and mount namespaces and runs the server unprivileged.

```sh
./scripts/test-vnfs-server.sh ro
./scripts/test-vnfs-server.sh rw
./scripts/test-vnfs-server.sh native-mount
./scripts/test-vnfs-server.sh client-suites
./scripts/test-vnfs-server.sh cross-mounts
./scripts/test-vnfs-server.sh fault
./scripts/test-vnfs-server.sh replay
./scripts/test-vnfs-server.sh uncached
./scripts/test-vnfs-server.sh slots
./scripts/test-vnfs-server.sh large
./scripts/test-vnfs-server.sh sparse
./scripts/test-vnfs-server.sh xattr
./scripts/test-vnfs-server.sh posix-acl
./scripts/test-vnfs-server.sh offload
./scripts/test-vnfs-server.sh delegation
./scripts/test-vnfs-server.sh pnfs
./scripts/test-vnfs-server.sh legacy
./scripts/test-vnfs-server.sh protocol
./scripts/test-vnfs-server.sh locking
./scripts/test-vnfs-server.sh restart
./scripts/test-vnfs-server.sh python-restart
./scripts/test-vnfs-server.sh copy-clients
```

The copy-clients mode requires server-side COPY through the C ABI and nfs4fs
on NFSv4.2. It also checks ordered pipelined reads through nfs4fs. Like
python-restart, it uses `VFSI_NFS_TEST_PYTHON` or the workspace's `.venv`.

The ro and rw modes exercise the Linux kernel and vNFS clients on NFSv4.1
and NFSv4.2. The native-mount mode runs existing client regressions for mount
discovery, subdirectory roots, reconnect, read-only enforcement, and no-follow
SETATTR through separate writable and read-only mounts. It also verifies
transfer safety across separately mounted NFS subtrees and bind aliases.
The fault mode checks one-shot READ errors through vNFS. The replay
mode checks that the Linux kernel retries CREATE after the server disconnects
before replying. It also sends cacheable WRITE, COMMIT, and RENAME compounds,
then reconnects and replays the same slot sequence. The checks verify the
write verifier, file contents, and renamed inode. The restart mode reuses the
same backing directory and verifies that the vNFS client reopens live file
descriptors and preserves their read positions. The uncached mode checks
lost CLOSE replies on NFSv4.1 and NFSv4.2 and lost COPY replies on NFSv4.2.
The slots mode checks concurrent READs across connections and on a single
connection, saturation and replay with eight and sixteen slots, and
competing RENAME requests across slots. It also checks that SEQUENCE faults
preserve replay and let other slots progress. The Rust session unit tests also
exercise sequence-number wraparound. The large mode
traverses 9,000 files with filehandle attributes, resumes a READDIR
continuation, and verifies old filehandles and live opens under cache pressure.
The sparse mode checks hole punching, sparse seeks, short READ_PLUS replies,
and DEALLOCATE fault injection. The xattr mode covers the four operations over
raw RPC and a Linux mount, including pagination, read-only exports, and replay
after SETXATTR reply loss. It checks FATTR4_NAMED_ATTR in GETATTR, READDIR,
and VERIFY on NFSv4.1 and NFSv4.2. The posix-acl mode checks mode-only and
unsupported ACL behavior, ACL mapping, writes, and creation on NFSv4.0,
NFSv4.1, and NFSv4.2. The offload mode checks COPY state IDs, replay, status,
cancellation, and immediate completion callback replay after reconnecting the
backchannel. If the callback session is destroyed, the fixture can send an
unacknowledged completion on another session for the same client.
The pNFS mode checks protocol responses with file layouts disabled and enabled,
device discovery, Linux reads and writes through file layouts,
layout recall and revocation, and LAYOUTCOMMIT and LAYOUTRETURN reclaim after
restart. The delegation mode checks delegated attributes, recall, revocation
after callback failure, and reclaim of a delegation without an open. On
NFSv4.1 and NFSv4.2, a pending delegated GETATTR can recover within one lease
interval by rebinding the backchannel or by using another session after the
original is destroyed. After that interval, the fixture recalls the delegation.
When the callback session is destroyed, outstanding delegation and layout
recalls can be sent on another session for the same client.
The legacy mode checks NFSv4.0 registration, owner-sequence and RPC replay,
lease expiry, delegated attributes, callback recall and failure,
restart reclaim, and read/write and file locking on a Linux mount. It verifies
that reclaim distinguishes opaque client owners that differ after a NUL byte.
It also keeps a Linux file descriptor open across restart and uses a separate
client to verify that the server reclaimed and later released its byte-range
lock.
The protocol
mode checks special-file creation, creation attributes, rollback when applying
attributes fails, and rejection of unavailable optional
operations across NFSv4.0, NFSv4.1, and NFSv4.2. It also checks current
state IDs across filehandle changes, compound session establishment and
destruction, bound connections, reply loss, and replay in NFSv4.1 and NFSv4.2. The locking mode exercises share conflicts,
partial unlocks, cached LOCK and LOCKU reply loss, Linux fcntl contention,
lease expiration, and OPEN and LOCK reclaim after restarting the same export.
It also checks named and parent security queries, TEST_STATEID and FREE_STATEID
results for open and lock state, and dropped replies after a durable state
failure.
The Python restart mode runs the same nfs4fs reader-recovery test as the
Ganesha job. It uses `.venv/bin/python` by default. Set
`VFSI_NFS_TEST_PYTHON` to use another environment with nfs4fs and pytest.

To run the repository's local NFS job against this daemon, use
`./scripts/test-ci-local.sh --managed-test-nfs nfs` with a running local rpcbind
and an available TCP port 2049.

To check the built coreutils, findutils, Git, and rsync ports against the
standalone fixture, set `VFSI_PORTS_ROOT` to the directory containing all four
port repositories and run `./scripts/test-vnfs-server.sh ports`. It starts its
own isolated export and runs the same subdirectory-mount parity checks for
NFSv4.1 and NFSv4.2. Set `VFSI_LIBRARY` to use an existing C adapter.
Append fault rules to the command, for example `ports --delay-on READ:1:5`.

Pushes, pull requests and default manual CI runs test both Ganesha and
`vnfs-test-server`. Each server runs NFSv4.1 and NFSv4.2 integration checks,
a server-side COPY job and a Kerberos job. Each combination runs independently.
For a focused manual run, set `nfs_backend` to `ganesha` or `vnfs-test-server`.
The standalone server regression job always runs.

Run `ci/run-nfs-gss-integration.sh --test-server` to exercise the server
with the repository's Kerberos realm, Rust client tests, and Python smoke checks.
Run `ci/run-nfs-gss-integration.sh --test-server-faults` to check that a
Kerberos-integrity client receives an injected READ error and can retry
successfully on NFSv4.1 and NFSv4.2.
