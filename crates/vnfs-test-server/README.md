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
permissions. The server uses one slot per session. Filehandles survive daemon
restart on filesystems that expose a birth time, allowing clients to reopen
objects under a new session. Live session and replay state are process-local.

The writable mode supports existing-file writes, WRITE stability levels,
COMMIT, and guarded, unchecked, and exclusive regular-file creation. It also
supports directory and symlink creation, hard links, renames, removal, and
updates to mode, size, numeric ownership, and timestamps. GETATTR exposes
filesystem capacity and free space. NFSv4.2 supports ALLOCATE and synchronous
server-side COPY within one export.

Exclusive creation stores the verifier in an extended attribute on the new inode
before exposing the name. The export filesystem must support Linux O_TMPFILE and
user extended attributes for this mode.

Locking, delegations, and other optional v4.2 operations are outside the
current test coverage.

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
The Python restart mode runs the same nfs4fs reader-recovery test as the
Ganesha job. It uses `.venv/bin/python` by default. Set
`VFSI_NFS_TEST_PYTHON` to use another environment with nfs4fs and pytest.

To run the repository's local NFS job against this daemon, use
`./scripts/test-ci-local.sh --managed-test-nfs nfs` with a running local rpcbind
and an available TCP port 2049.
