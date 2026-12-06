# vnfs-test-server

A standalone Linux test server for directory-backed NFSv4.1 and NFSv4.2
exports. The Rust server uses the bundled NTIRPC transport and XDR codecs.
It defaults to a read-only export on loopback TCP port 12049 and requires no
rpcbind service. Use `--rpcbind` with a dedicated local rpcbind fixture when
a client relies on RPC service discovery. The server registers NFS program
100003 version 4 and releases its registration on SIGTERM or SIGINT.

```sh
cargo run -p vnfs-test-server -- /absolute/path/to/export
cargo run -p vnfs-test-server -- --rw /absolute/path/to/export 127.0.0.1:12050
```

Run it as a dedicated unprivileged user with trusted local clients and a fixture
directory under your control. File access uses the daemon's effective
permissions. Sessions negotiate up to eight forechannel slots by default.
Use `--slots N` to set the server limit from 1 to 16. Each slot tracks its
own sequence and replay result, with at most 64 KiB of replay storage per
session. READ and GETATTR compounds using cached handles can run together.
Namespace changes and cold handle resolution take exclusive access.

The server keeps a bounded descriptor cache and evicts older inactive
handles. Live opens, cached ancestors, and cached handles below directories the
daemon cannot enumerate stay pinned. Resolving an evicted handle, including
after a daemon restart, requires a backing filesystem that exposes birth times
and a path the daemon can enumerate from the export root. An already evicted
handle can become stale if permission or namespace changes prevent that scan.
Filesystems without birth times still need pinned handles and are subject to the
descriptor limit. Live session and replay state are process-local.

The writable mode supports existing-file writes, WRITE stability levels,
COMMIT, and guarded, unchecked, and exclusive regular-file creation. It also
supports directory and symlink creation, hard links, renames, removal, and
updates to mode, size, numeric ownership, and timestamps. GETATTR exposes
filesystem capacity and free space. NFSv4.2 supports ALLOCATE and synchronous
server-side COPY within one export.

Exclusive creation stores the verifier in an extended attribute on the new inode
before exposing the name. The export filesystem must support Linux O_TMPFILE and
user extended attributes for this mode.

The server enforces OPEN share reservations and supports OPEN_DOWNGRADE,
advisory byte-range LOCK, LOCKT and LOCKU, and lock-state cleanup on CLOSE
and lease expiry. Conflicting blocking lock requests return a denial for the
client to retry. The fixture does not send lock notifications or issue
delegations, and its advisory locks coordinate NFS clients using this daemon.

By default leases last 60 seconds and a restart discards all live lock state.
Set `--lease-seconds N` from 1 to 600 to run shorter lease tests. To exercise
protocol reclaim across daemon restarts, pass `--state-dir DIRECTORY` on both
runs. The directory must already exist, have private permissions, and be
outside the export. The backing filesystem must expose birth times for durable
filehandles. The daemon enters grace when the ledger contains previous grants,
allows the prior client to reclaim its opens and locks, and blocks new
conflicting state until grace ends. A shorter configured lease cannot shorten
the prior server's grace window.

For a Kerberos-only fixture, build with `--features rpcsec-gss` and pass
`--gss nfs@hostname`. NTIRPC obtains the service credentials from the configured
Kerberos keytab. Use the same service identity when connecting a client.

## Fault rules

```sh
cargo run -p vnfs-test-server -- --fail-on READ:2:IO /absolute/path/to/export
cargo run -p vnfs-test-server -- --rw --drop-reply-on CREATE:1 /absolute/path/to/export
```

- `--fail-on OP:N:STATUS` returns the given NFS status before executing the
  Nth matching operation. Available statuses are `IO`, `ACCESS`, `NOSPC`,
  and `DELAY`.
- `--delay-on OP:N:MS` pauses before the Nth matching operation for 1 to
  10,000 milliseconds. Other slots can still process compatible requests.
- `--drop-reply-on OP:N` disconnects the client after executing and caching a
  matching compound. It counts successful matching operations within requests
  for which the client asks to cache the reply. A retry can retrieve the
  cached result.
- `--drop-uncached-reply-on OP:N` disconnects the client after executing the
  Nth successful matching operation among requests that did not ask to cache
  the reply. Use it to test how clients handle an unknown mutation outcome.
- Rules can be repeated. Occurrences are counted across sessions in server
  processing order. Replays do not advance the counters. Operation names are
  `LOOKUP`, `GETATTR`, `READDIR`, `OPEN`, `CLOSE`, `READ`, `WRITE`, `COMMIT`,
  `COPY`, `CREATE`, `REMOVE`, and `RENAME`.

## Live checks

Run on a Linux VM with the NFS client tools and passwordless sudo. The runner
uses private network and mount namespaces and runs the server unprivileged.

```sh
./scripts/test-vnfs-server.sh ro
./scripts/test-vnfs-server.sh rw
./scripts/test-vnfs-server.sh fault
./scripts/test-vnfs-server.sh replay
./scripts/test-vnfs-server.sh uncached
./scripts/test-vnfs-server.sh slots
./scripts/test-vnfs-server.sh large
./scripts/test-vnfs-server.sh locking
./scripts/test-vnfs-server.sh restart
./scripts/test-vnfs-server.sh python-restart
```

The first two modes exercise the Linux kernel and vNFS clients on both minor
versions. The fault mode checks one-shot READ errors through vNFS. The replay
mode checks that the Linux kernel retries CREATE after the server disconnects
before replying. It also sends cacheable WRITE, COMMIT, and RENAME compounds,
then reconnects and replays the same slot sequence. The checks verify the
write verifier, file contents, and renamed inode. The restart mode reuses the
same backing directory and verifies that the vNFS client reopens live file
descriptors and preserves their read positions. The uncached mode checks
lost CLOSE replies on both minor versions and lost COPY replies on NFSv4.2.
The slots mode checks concurrent READs across connections and on a single
connection, saturation and replay with eight and sixteen slots, and
competing RENAME requests across slots. The Rust session unit tests also
exercise sequence-number wraparound. The large mode
traverses 9,000 files with filehandle attributes, resumes a READDIR
continuation, and verifies old filehandles and live opens under cache pressure.
The locking mode exercises share conflicts, partial unlocks, Linux fcntl
contention, lease expiration, and OPEN and LOCK reclaim after restarting the
same export. It also verifies that a durable state failure drops the reply.
The Python restart mode runs the same nfs4fs reader-recovery test as the
Ganesha job. It uses `.venv/bin/python` by default. Set
`VFSI_NFS_TEST_PYTHON` to use another environment with nfs4fs and pytest.

To run the repository's local NFS job against this daemon, use
`./scripts/test-ci-local.sh --managed-test-nfs nfs` with a running local rpcbind
and an available TCP port 2049.
