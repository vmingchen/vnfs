# Milestone B decision record

**Blocked for live traffic.** The proposed first profile is a Linux reader of
an immutable, versioned dataset on a server-enforced read-only export. No
staging environment, pilot owner, service objectives or rollback owner have
been approved. Keep production traffic on the existing mount. Write drills
use disposable data. They confer no approval for production writes.

## Local observations, 2026-12-22 UTC

The client maintainer owns replication. The build is based on `32a548dc` plus
the changes in the commit introducing this record. The transport source has Git
blob prefix `18646046`. Development builds on Ubuntu 26.04 AArch64 used
CPython 3.14.4, fsspec 2026.9.0 and libntirpc-sys 0.3.9. Both wheels were
installed in an isolated virtual environment and passed `pip check`. The
versions overlap published versions. Use the hashes to distinguish the builds.

| Input | SHA-256 |
|---|---|
| nfs4fs 0.3.24, cp39-abi3-linux_aarch64 | `ce4dd1f99fa566a1cf2e7812048d7ba53252fd33cc415c0dbe405c005aa7d989` |
| vfsi-fsspec 0.1.23, py3-none-any | `569aef21b05fae3eaec83a11ad872db0817523de74efdba08250bc0ca2e1c07e` |
| adapters/nfs4fs/Cargo.lock | `f772a63ca2e6aa7e09d4fd5aeffbb7fa57b5b0a165bca847e049237c88568f18` |
| Cargo.lock | `488cacff7ef007e595005222e0d5e0eb284b6365a660e4d02a3b9128bd86cab9` |

The local server was vnfs-test-server on loopback with default slots, TCP
and AUTH_SYS. Only the disposable workload export enabled writes. The
[Milestone A record](qualification.md) describes earlier builds. Repeat all
profile-specific A checks on the eventual candidate, including mounted-client
comparisons. Require the matching observer-capable shared engine at release.

The final `./scripts/test-ci-local.sh --managed-smb full` run passed in
6 min 11 s, including Ganesha and vnfs-test-server. An earlier Ganesha run
counted four compounds instead of three in the stale-handle read test.
The original assertion passed ten isolated repetitions per minor and both
minors in the full rerun. The extra compound remains unexplained. Retain
the assertion and capture a trace if it recurs.

### Diagnosing failures

The [operational drill](../../../../ci/nfs4fs-operations.py) ran on both
minors. READ ACCESS raised a permission error and incremented the permission
counter. A 2.5 s delayed READ exceeded its 250 ms request timeout and raised
a transport error. Explicit shutdown reported the unusable session. A 1.5 s
delayed WRITE saturated the single slot. Cancelling the running future failed,
a 50 ms wait expired, and the confirmed bytes were readable after completion.
A timeout in the caller could not establish that the write was unattempted.

The [mutation matrix](../../../../ci/test-nfs-mutations.py) passed 11 cases on
4.1 and 13 on 4.2. A handled short write and a confirmed prefix followed by
a definitive failure each added zero uncertain dispatches. Every other case
added one. The installed pair passed seven live wheel checks on each minor,
restart, lease, ENOSPC and EDQUOT drills. The separate isolated Ganesha
Kerberos drill verified wrong-principal rejection, expiry, renewal and close
for krb5 and krb5i on both minors.

### Metrics cost

The [paired benchmark](../../../../ci/benchmark-nfs4fs-metrics.py) read eight
4 KiB files per `cat` with one session and file and listing caches disabled.
After ten warmups per client, 16 pairs alternated order with 75 calls per arm
per pair. The last column is the median of within-pair median ratios minus one.

| Minor | Median ms off / on | p99 ms off / on | Paired change |
|---|---|---|---|
| 4.1 | 15.700 / 15.739 | 20.909 / 20.628 | +0.12% |
| 4.2 | 15.485 / 15.500 | 22.312 / 24.521 | −0.18% |

This shared lab host was also running qualification traffic. The v4.2 tail
rose in this run. Recheck on an isolated representative host before assigning
an overhead budget. These values cannot establish a service objective.

### Capacity and endurance

For each of 1, 2 and 4 spawned workers, a separate 4.1 [session
probe](../../../../ci/nfs4fs-capacity.py) used two slots per worker and
observed successful CREATE_SESSION and DESTROY_SESSION replies. The reserved
budget was 12 sessions for these workers. Other lab traffic was outside
the proxy. The server limits are 128 clients and 16
sessions per client, also subject to replay memory limits.

| Workers | Steady | Observed peak | Created including warmup and replacements | Remaining |
|---|---|---|---|---|
| 1 | 2 | 3 | 7 | 0 |
| 2 | 4 | 6 | 14 | 0 |
| 4 | 8 | 10 | 28 | 0 |

Closing a client previously left TCP sockets live. A repeated replacement
test left 34 TCP sockets after shutdown. After making the client own its
private transport, zero remained. Two process-wide event sockets remained
in both runs. Monitor actual server leases independently in staging.

The installed 4.2 pair passed a 30 s warmup and 30 measured 30 s intervals.
Two spawned workers with two sessions each ran against a separate idle
control process. Each used seed 1729 plus its worker number, 25 ms pacing,
8 KiB and 4 KiB files, cached and refreshed listings, open/read/close,
vector reads and transactions with a 1 KiB spill threshold. Each transaction
changed the data and checked both files immediately. The workers replaced
all sessions every interval, 120 replacements in total. Across 40,613
measured operations the combined rate was about 45 operations/s.

| Worker | Operations | Worst interval p99 | RSS after warmup / peak / closed (MiB) | Peak threads / closed |
|---|---|---|---|---|
| Idle | 0 | — | 28.2 / 29.9 / 29.9 | 1 / 1 |
| 1 | 20,235 | 61.0 ms | 41.8 / 60.3 / 60.3 | 11 / 8 |
| 2 | 20,378 | 53.1 ms | 40.4 / 56.3 / 56.3 | 11 / 9 |

Budgets per worker were 192 MiB RSS, 32 MiB growth from warmup, 250 ms
interval p99 and at most eight additional threads at cleanup. RSS plateaued
by interval 10 and stayed elevated after close. Comparing the first and last
five intervals, mean traced Python allocations increased by under 6 KiB and
mean glibc allocated plus mapped bytes by under 67 KiB per active worker.
These measurements overlap. Descriptor counts returned from 13 to 11 per
worker, TCP sockets from two to zero and total sockets from four to two.
No open handles or spools remained at interval boundaries. These are
checkpoint observations. Staging still needs high-water and post-grace checks.

The pressure test exhausted descriptors under a soft limit of 64. The local
transfer raised EMFILE without leaking a handle. Reading resumed after
releasing descriptors. A 64 KiB result limit rejected a 2 MiB read with EFBIG.

**Open native allocation risk.** With just 64 MiB of additional virtual address
space and default glibc arenas, a worker crashed in libntirpc
`xdr_ioq_setup` during a read. Fresh Python processes reproduced the crash on attempt 77 and
again on attempt 93 in the debugger. The pinned dependency's `xdr_ioq_create` uses an
unchecked allocation. The pressure fixture now starts Python with
`MALLOC_ARENA_MAX=1` to bound allocator reservations. All 200 repetitions on 4.2 with that setting passed.
Another 15 processes ran under a 128 MiB cgroup memory ceiling without swap.
The cgroup peaked at 31,268,864 bytes with zero OOM events. This does not repair native out-of-memory handling.
Do not rely on catching Python exceptions under native memory exhaustion.
Require memory headroom, process supervision and a repeat under the actual
container limits. Block tight address-space profiles pending an upstream fix
and retest. Treat a lost writer as an uncertain outcome.

## Repeat the checks

Use a disposable writable **test** export with no other users for the benchmark
and workload. The examples assume the installed wheel environment and a fresh
local server from the same checkout. The server script manages separate
private fixtures and requires a Linux CI host with mount privileges.

```sh
set -eu
: "${EXPORT:?set the local scratch export directory}"
: "${WHEELS:?set the candidate wheel directory}"
: "${EVIDENCE:?set the private evidence directory}"
server=127.0.0.1:17249
export VFSI_NFS_TEST_PYTHON="$(command -v python)"
./scripts/test-vnfs-server.sh python-operations
./scripts/test-vnfs-server.sh python-restart
./scripts/test-vnfs-server.sh python-pressure
ci/run-nfs-gss-integration.sh --wheel-lifecycle "$VFSI_NFS_TEST_PYTHON"
for minor in 1 2; do
    python ci/benchmark-nfs4fs-metrics.py --server "$server" --minor "$minor" \
        --pairs 16 --iterations 75
    python ci/test-nfs-mutations.py --server "$server" --minor "$minor" \
        --export "$EXPORT" --output "$EVIDENCE/mutations-$minor.json"
    python -I ci/qualify-nfs4fs-wheels.py --server "$server" --minor "$minor" \
        --wheels "$WHEELS" --root qualify --output "$EVIDENCE/wheels-$minor"
done
for workers in 1 2 4; do
    timeout -k 5 75 python ci/nfs4fs-capacity.py --server "$server" --minor 1 \
        --workers "$workers" --pool 2 --limit 12 --rss-mib 192 --growth-mib 32 \
        --p99-ms 250 --retained-threads 8
done
timeout -k 10 1100 python ci/nfs4fs-soak.py --server "$server" --minor 2 \
    --workers 2 --pool 2 --seconds 900 --interval 30 --rss-mib 192 \
    --growth-mib 32 --p99-ms 250 --retained-threads 8
```

Set `EXPORT` to the server's local backing directory, `WHEELS` to the directory
containing the exact pair and `EVIDENCE` to a new private directory. Require
zero exit status for every command. Save stdout and stderr separately with
restricted access. Logs can contain paths. Inspect any leftover test roots
after interruptions. Do not rerun a failed mutation without reconciliation.

The [workload](../../../../ci/nfs4fs-soak.py) is a Linux AUTH_SYS lab driver.
Record host-specific budgets before running. Add server-side telemetry and
the target authentication and workload for staging. Collect equal intervals,
a separate idle control, and quiescent samples after shutdown and server lease
grace. Stop for sustained growth, timeouts, incorrect contents, leftover
handles or any integrity or isolation error.

| Gate | Additional evidence required |
|---|---|
| I/O or resource change, 15 minutes | Mixed transactions, cache churn, reads, reconnects, cleanup and descriptor counts |
| Nightly, 2 hours | Vary seeds and concurrency, inject interruptions on test storage, inspect every outcome |
| Before canary and weekly, 24 hours | Staging workers with the actual identity, credential renewal, server session peaks, resource ceilings and post-grace cleanup |
| Frozen release candidate, 72 hours | Representative sustained load, restarts, outage, recovery, reconciliation and rollback before publication |

## Rollback and entry criteria

The local rollback rehearsal used a 2 MiB repeating byte sequence on a
read-only export. A direct connection discovered from the mount and a kernel
read returned the exact expected bytes. Both paths denied writes with EROFS.
From stopping the direct client through the mounted read and denial check,
the final fixture took 4 ms on each minor. This excludes provisioning the mount.

For staging, keep the verified mount ready. Stop admission, drain outstanding
calls, fence any writers and preserve unknown outcomes. Close the direct pool,
switch the cohort to the existing mount, and compare the pinned manifest
digest, version, sentinel files and denied paths under the same identity.
Measure from the stop signal through a successful application read. If checks
differ, leave traffic stopped and page the owner. Resume only verified readers.

Copy this table per environment. A missing limit, alert, approval, owner or
evidence link blocks traffic. Tolerance for integrity and isolation errors is zero.

| Field | Pilot status |
|---|---|
| Candidate and security | Pending hashes, lock, provenance, vulnerability review, exact installed-wheel tests, A and B evidence and security sign-off |
| Scope | Pending server, export, authentication, cache policy, dataset version, approved operations and cohort. Zero live traffic authorized |
| Service targets | Pending throughput floor, p99 and error-rate ceilings, window, sample minimum, baseline, dashboard and tested alert routes |
| Resource limits | Pending worker and traffic caps, RSS, session, descriptor, spool and server-load ceilings |
| Recovery | Pending staging rehearsal, verification query and digest, stop and restore deadlines, named on-call and rollback owner |
| Decision | Blocked pending operations lead, security and pilot-owner approvals, start and expiry dates |
