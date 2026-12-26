# SeaweedFS qualification

A passing loopback run establishes compatibility for the tested fixture.
Production approval belongs to the deployment owner. Keep read, cache,
secure transport, write and individual tree mode decisions separate.

## G — Freeze the candidate

From the vNFS checkout run the following commands. The checked-in matrix
describes local trials. Copy it to the evidence directory and expand it
for the actual hosts, runtimes, server releases, stores and policies.
Declare unsupported formats explicitly and require a negative test for each.
Retain the digest separately before testing. Use the same digest when
evaluating the results. Never remove a failed row to make a run pass.

```sh
cd crates/vfsi-seaweedfs/qualification
python3 -B support.py matrix.json
python3 -B -m unittest discover
```

Record both repository revisions, wheel and binary digests and lockfiles.
The pinned workflow builds each server with SQLite once on amd64 and arm64.
All fixtures use that binary. Dispatch with stress enabled for extended
coverage. A push alone only runs the basic checks. Save raw evidence
privately, including stderr, sanitized failure logs and missing results.
Requalify affected rows after changing the candidate. The release process
requires separate authorization for pushes and publication.

## H through M — Gather evidence

Use the companion checkout pinned in the [workflow](../../.github/workflows/seaweedfs.yml).
The commands below assume both checkouts are available and the operator has
frozen the candidate, independent reference bytes and budgets. Keep workloads
off each other's hosts when collecting decision-grade measurements.

| Gate | Instructions | What to retain |
| --- | --- | --- |
| H | Companion `test/vfsi/STAGING.md` and differential tests | Both creations, source hashes, real replica checks, limitations by storage layout |
| I | Companion `test/vfsi/FAULTS.md` | All 100 seeds, including failures, confirmed disruptions, amplification and recovery |
| J | Companion `test/vfsi/tls_fixture.py` and Rust live tests | Policy, access denials, credential lifetimes and retirement time |
| K | Companion `test/vfsi/PERFORMANCE.md` | Raw paired rounds, confidence intervals and inconclusive or excluded configurations |
| L | [Application checks](../../adapters/vseaweedfs/qualification/README.md) | Installed versions, output hashes, peak memory and service latency |
| M | Companion `test/vfsi/ENDURANCE.md` | Worker samples, fault receipts, post-close resources and stage results |

A cached client is a session. On a revocation signal, stop admission, discard
outstanding results, close all files and clients, evict plaintext and shared
caches, then verify a new identity on a fresh session. Deny requests while
renewal fails. The mTLS fixture checks pre-expiry handoff, closed handles,
post-expiry denial on reconnect, another scope and a fresh authorized reader.
The measured close time starts at the local retirement signal. It excludes
authority propagation. A retained volume token or a warm cache may outlive a
filer credential. Exclude immediate revocation, external caches and untested
identities unless independently proven. Use uncached reads for strict freshness.

Full M requires 300, 600 and 1,200 seconds in order on one frozen candidate.
The weekly workflow runs M1 and a separate 600-second Python smoke check.
For loopback mTLS with real expiry and replacement on every reader, see
`test/vfsi/secure_stage.py` in the companion checkout. This still requires
deployment-specific validation of isolation and authorization.

A companion credential rotation on a separate endpoint exercises the session
contract in isolation. It cannot establish that workers on another endpoint
rotated their own credentials.

### Controlling resident memory

On Linux, an allocator can retain free pages after closing a session. When
transparent huge pages back the heap, a small allocation can keep an entire
large page resident. Compare RSS, `AnonHugePages` in `/proc/PID/smaps_rollup`,
live allocations and cache occupancy before and after reconnects. Confirm
that closing the client also releases its descriptors and sockets.

For a dedicated reader affected by this pattern, launch it using base pages.
Build from the vNFS checkout and pass the application and its arguments
directly. For example, to start a Python process, run

```sh
cargo build --locked --release -p vfsi-seaweedfs --example seaweed_base_pages
target/release/examples/seaweed_base_pages python3 reader.py
```

The launcher disables transparent huge pages for itself and replaces itself
with the program. The program keeps the PID and inherits the setting, as do
its descendants. The launcher fails if Linux rejects the request. A normal
library connection leaves the process policy unchanged. Keep large unrelated
workloads in a separate process, since smaller pages can increase address
translation overhead.

### Rust readers that reconnect frequently

Base pages alone may still leave a growing heap between connections. In
local failover tests, glibc retained pages even with the data cache disabled.
Trimming at session close freed pages temporarily, but the next session
grew again. For dedicated, dynamically linked Rust readers using the system
allocator, we tested jemalloc 5.3 with one arena, a smaller thread cache
and immediate purging of unused pages. This can increase CPU use, page
faults and contention, especially in a multi-threaded service. Measure
throughput and absolute RSS as well as growth before adopting the profile.

Allocator settings alone don't limit the live volume connections. A burst
of requests during recovery can leave idle HTTP sockets and their buffers
on several replicas. The local profile bounds the Rust transfer window to
16, now the default for Rust and Python. This limits concurrent reads in a batch,
not the number of idle sockets across all endpoints. Test the tradeoff
on your network, since smaller windows can reduce throughput at high RTT.

```rust
use vfsi_seaweedfs::{ReadPolicy, SeaweedFs};

let reader = SeaweedFs::builder("127.0.0.1:18888")
    .read_only()
    .read_policy(ReadPolicy { concurrency: 16, ..ReadPolicy::default() })
    .connect()?;
```

Use a trusted system installation of jemalloc. This example assumes Debian
on arm64. Adjust the library path for your system. Keep these settings
local to the reader and its children. Do not preload a second allocator
in a program that already supplies its own.

```sh
target/release/examples/seaweed_base_pages env \
    LD_PRELOAD=/usr/lib/aarch64-linux-gnu/libjemalloc.so.2 \
    MALLOC_CONF=narenas:1,tcache_max:1024,lg_extent_max_active_fit:3,dirty_decay_ms:0,muzzy_decay_ms:0,thp:never,metadata_thp:disabled \
    /path/to/rust-reader
```

For the companion staging command, insert the absolute path to
`seaweed_base_pages` between the staging delimiter `--` and the Python
interpreter that runs `endurance.py`. Both reader languages inherit the
page policy. The harness filters the worker environment, so pass an
executable script like this to `--rust` to apply jemalloc to Rust alone.
Replace the paths with absolute paths to the frozen binaries.

```sh
#!/bin/sh
export LD_PRELOAD=/usr/lib/aarch64-linux-gnu/libjemalloc.so.2
export MALLOC_CONF=narenas:1,tcache_max:1024,lg_extent_max_active_fit:3,dirty_decay_ms:0,muzzy_decay_ms:0,thp:never,metadata_thp:disabled
exec /path/to/seaweed_endurance --concurrency 16
```

The dynamic loader can ignore a preload failure. Verify the expected library
in each Rust reader's `/proc/PID/maps` and `THP_enabled: 0` in every reader's
`/proc/PID/status`. Freeze the script, library and launcher digests with the
deployment configuration and repeat all stages with unchanged thresholds.
Results apply only to the measured configuration. Investigate growth in
live allocations separately.

## N — Audit a read-only rollout

Keep the default matrix experimental. To propose a deployment, add a
multi-host row for every approved policy and its uncached predecessor.
Use authenticated TLS, immutable data and caching off for the first rollout.
Treat each cache policy as its own rollout. Never use a test identity in
production. The audit rejects the fixture identity `disposable`. The owner
must independently verify that the named identity is approved for the service.
Each observation starts at the previous phase's stop time. Include time spent
waiting for approval in the current phase's continuous observations.

The [record rehearsal](qualification/test_rollout.py) shows the input fields.
Replace all synthetic values with evidence reviewed by the owner. Use UTC
Unix seconds, SHA-256 of exact artifact bytes and the canonical matrix digest
from `support.py`. The signed record must cover the candidate manifest,
policy, owner, on-call and rollback authority, dashboard snapshots, rollback
drill and every applicable G–M report. Bind prior rollout approvals to the
same candidate and configuration. Verify each referenced artifact, the
owner's identity, signature, scope, freshness and latest decision independently.
Obtain the reviewed record digest from that trusted approval channel.

```sh
cd crates/vfsi-seaweedfs/qualification
python3 -B rollout.py matrix.json candidate.json record.json \
  --reviewed-sha256 "$REVIEWED_DIGEST"
```

This offline check validates the record and reports the next phase for human
review. It never authenticates signatures, fetches evidence, routes traffic or
issues approval. A missing, failed or stale decision blocks promotion.
An unrelated optional failure need not block an independent path. Mark every
affected path failed for a shared defect.

| Phase | Traffic served | Minimum continuous observation |
| --- | ---: | ---: |
| Shadow against incumbent | 0% | 24 h |
| Canary | 1% | 24 h |
| Limited | 10% | 48 h |
| Expanded | 50% | 72 h |
| General | 100% | Continuous |

### Dashboard and rollback

Group measurements by candidate, policy, service and phase. Graph requests,
verified bytes, mismatches, unauthorized results, p99 latency in milliseconds,
error fraction, retries per request, maximum freshness lag in milliseconds,
RSS in MiB, open descriptors and sockets. Record worst observed window values
against pre-agreed budgets. Page the on-call immediately on any mismatch,
unauthorized result, budget breach or sustained resource growth. Treat a gap
in telemetry as a stop signal. Investigate sustained RSS growth above 10%
of warmed baseline. Continue monitoring after promotion.

1. Freeze promotion and stop admitting candidate traffic. Route reads to the
   incumbent, discard pending candidate results and confirm incumbent health
   and traffic counters independently.
2. Drain workers, close clients and handles, clear caches and retire credentials.
   Confirm descriptors return to baseline and no candidate traffic remains.
3. Preserve redacted traces, timestamps and the exact deployment record.
   Mark affected decisions failed and notify the rollback authority.
4. Reproduce on disposable infrastructure, fix, repeat affected gates and
   obtain a new signed decision before resuming at shadow. Rehearse this
   procedure in staging before serving traffic.

## O — Keep writes separate

Follow the companion `test/vfsi/DURABILITY.md` only in isolated disposable
staging. Require paired Rust and Python read probes and a persistent
writer in the fault campaign. Run the authenticated Python endurance
sequence with native encryption, the separate Rust durability sequence,
and the interruption and orphan checks. Preserve ambiguous outcomes and
operator-assisted recoveries separately from automatic successes. In the
writer's receipt, `unknown` includes both lost publication replies and
acknowledged publications whose resulting object could not be verified.
The `refresh_errors` count identifies the latter subset. Never infer rejection
from `committed=false` alone.

For shared SQLite staging, record the locking configuration and verify that
all filers loaded the same nonzero store ID before the sparse-file probe.
Follow the companion `test/vfsi/FAULTS.md` to exhaust metadata and volume
storage separately. Require a new commit and readback through both filers
within 60 seconds of freeing space, without restarting volume servers.

Requalify on the intended metadata store with independent hosts, access
controls and backups. Production writes and tree builds remain blocked.
A passing read rollout cannot authorize writes.
