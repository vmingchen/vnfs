# Operate nfs4fs

Start with a **read-only** check using the same identity, container and network as
the affected worker. Install the nfs4fs build from this checkout with
vfsi-fsspec 0.1.24 or a compatible later release. Version 0.1.23 lacks the
observer required by `metrics=True` and the doctor. Record both hashes, even when versions match.

```sh
python -m pip check
python -m nfs4fs doctor --host storage.example.org --minor 2 --auth krb5i \
  --root datasets/v1 --read /manifest
python -m nfs4fs doctor --mount /mnt/datasets/v1 --read /manifest
```

Use a known regular file. The second command discovers a direct connection
from a supported Linux mount. It still uses the native client. Compare the
actual mounted file separately. Never downgrade authentication to pass a probe.

The doctor checks distribution versions, configures a fresh session, negotiates
authentication and capabilities, reads up to 4 KiB and closes. Exit 0 means all
selected stages passed, 1 indicates a runtime failure and 2 indicates invalid
arguments. Check the JSON `stage` and `error`. The successful snapshot precedes
shutdown. `--timeout` sets both connection and individual RPC limits in seconds.
A short or empty read can pass. Validate expected contents independently.

The JSON omits endpoint, principal, arguments, paths, server identity and raw
exceptions. Keep command lines private and never pass credentials on them.
Treat stderr as sensitive, especially for installation or native loader errors
before the command starts. Inspect those locally. Send only reviewed JSON to
support.

### Optional write check

Only on an isolated test export with writer fencing, add **both** `--write`
and `--scratch /probes`. Precreate a dedicated 0700 directory. Prevent other
writers from changing it, its parents or their ACLs. The doctor checks for
symlinks along the native directory path, refuses group or other permissions
on the final directory, exclusively creates a random file, writes 32 random
bytes, reopens and verifies them, checks object identity and removes the file.
These checks cannot prevent replacement between lookup and removal. Never use
a shared directory. On `inspect_scratch=true`, stop, inventory the directory
and verify ownership before cleanup. Neither a timeout nor successful readback
proves durability.

## Instrument one filesystem

```python
from nfs4fs import Nfs4FileSystem

with Nfs4FileSystem(
    host="storage.example.org", auth="krb5i", metrics=True,
    root="datasets/v1", connection_pool_size=2, skip_instance_cache=True,
) as fs:
    files = fs.cat(["/manifest", "/checksums"])
    counters = fs.stats()
    detail = fs.diagnostics()
```

Both calls return fresh dictionaries without network I/O. Sample from another
thread during a stall. They read counters and locks independently, so concurrent
activity can span snapshots. Owner locks are sampled without waiting. A
reentrant owner can see its own lock as available. Use successive observations
and application queue depth for alerts.

| Signals | Interpretation |
|---|---|
| `pool_size`, `sessions`, `busy_sessions`, `closing_sessions`, `open_handles`, `closed` | Configured slots, available pool membership including busy owners, observed occupied slots, slots draining, registered descriptors and completion of pool shutdown. Server lease state must be measured separately. |
| `metrics_enabled` | Off by default. Pool gauges remain available. The following counters require opt-in at construction. |
| `rpc_calls`, `compounds`, `operations`, `max_operations`, `operations_per_rpc` | Completed COMPOUND attempts including errors, the same count, operations submitted, largest submitted batch and cumulative ratio (null before traffic). Includes protocol overhead such as SEQUENCE. |
| `request_bytes`, `rpc_nanos` | Encoded compound argument bytes and cumulative elapsed RPC nanoseconds. Measure returned bytes, useful throughput and end-to-end latency in the application. |
| `transport_errors`, `nfs_errors`, `permission_errors` | RPC failures without a usable NFS status, failed compounds, and the PERM, ACCESS or WRONGSEC subset. Expected negative lookups can also increase NFS errors. |
| `reconnect_attempts`, `replacement_attempts`, `session_replacements` | Native recovery attempts, Python session replacement attempts and published replacements. Includes explicit reconnects. A reconnect can serve several callers. These counters cannot identify how often a specific operation ran. |
| `uncertain_mutations` | Native mutation dispatches reporting at least one ambiguous outcome. A vector counts once. A worker crash or an exception outside dispatch can leave effects without a counter increment. Preserve per-input error details. |
| `listing_hits`, `listing_misses` | Directory listing cache lookups when enabled. Bypasses and file data caches are separate. |

`diagnostics()` adds `inherited`, `pool_saturated`, `listing_cache`, the local
`read_only` setting and `slots`. Each enabled slot shows its attached session's
`minor_version`, `max_reads_per_compound` (null for no reported bound) and
`server_copy_at_connect`. COPY can subsequently fall back. A writable client
setting says nothing about server permissions.

Counters start at attachment after connection setup. Slot counters include
teardown and persist through replacement. Instance totals sum slots except for
maxima, derived ratios and instance-level cache counters. Snapshots never
reset them. Closing retains totals. Use a fresh independent instance to reset,
and avoid accidental reuse through fsspec's instance cache. Spawn workers
before connecting. In a forked child inherited slots are hidden until rebuilt,
then counters start fresh. Never transfer open handles between processes.

### Export selected measurements

Keep a single registration per process for a long-lived filesystem. Aggregate
across independent instances explicitly. Use fixed metric names and bounded
labels. Never label metrics by path, host, principal, session ID or error text.

With the optional Prometheus client, let the existing metrics endpoint scrape
pool occupancy. With an OpenTelemetry SDK and exporter configured by the
application, record a histogram around the complete operation, including failures.

```python
from time import monotonic

from opentelemetry import metrics
from prometheus_client import Gauge

busy = Gauge("nfs4fs_busy_sessions", "Occupied pool slots")
busy.set_function(lambda: fs.stats()["busy_sessions"])
latency = metrics.get_meter("dataset").create_histogram("dataset.read", unit="s")

def read_batch(paths):
    start = monotonic()
    try:
        return fs.cat(paths)
    finally:
        latency.record(monotonic() - start)
```

## Triage and recovery

Set the window, sample minimum and thresholds from a measured baseline before
rollout. Page immediately on any integrity or isolation failure.

| Signal | Check and act |
|---|---|
| p99 above target | Compare application time with delta RPC nanoseconds divided by delta calls. Check queueing, server latency and storage saturation. Reduce admission or switch to the fallback. A mean cannot establish a percentile. |
| Falling operations per RPC | Compare deltas for the same workload. Check for scalar loops, smaller batch limits, cache changes or server limits. Use vector calls such as `fs.cat(paths)` and remeasure. |
| All slots busy across samples with queued work | Inspect outstanding readers and draining sessions. Stop admitting work, drain, close leaked handles and check descriptor and server headroom before resizing. |
| Transport errors and repeated reconnects | Run the doctor from a fresh process. Verify endpoint, DNS, route and server health. Back off with jitter, limit concurrent replacements, and resume gradually after a successful read. |
| Authentication failure or expired tickets | Check clock, service principal, ticket lifetime and key permissions. Renew through the approved credential manager, retire failed sessions, reconnect and verify required denials. |
| Permission errors without transport failures | Check export security flavor, UID/GID mapping, ACLs and mount policy. Compare with a known allowed read and known denial. Do not retry unchanged credentials in a loop. |
| Any uncertain mutation or interrupted writer | Fence writers and stop retries. Preserve the operation log and follow [manifest reconciliation](README.md#recover-a-lost-rename-reply). Resume only after verifying every target and stage through a fresh client. |

### Deadlines and cancellation

For an explicit host and port, DNS resolution can precede the TCP connect
timeout. A request timeout limits one RPC.
A vector can wait for a pool slot and issue several RPCs, retries and cleanup
calls. Neither option bounds the whole operation. Set a monotonic deadline at
admission and check the remaining time before submitting each batch. Bound queue
depth. For a hard caller deadline, isolate work in a supervised worker. Keep an
independent reconciliation log before dispatching mutations.

A timed-out wait leaves the worker running. Only a successful cancellation of a
still-queued future can establish that its callable did not start. Otherwise
track it until completion, or fence and classify the outcome as unknown if the
worker is lost. Surface close errors even after a timeout. Avoid asynchronous
thread interruption and automatic mutation retries.

## Size the deployment

Start with workers × independent instances per worker × pool size. At 100 × 1 × 4,
reserve 400 steady sessions plus reconnect overlap and other clients. Track
actual server sessions through shutdown and lease expiry. File descriptors
also include event-loop sockets, spools and local transfers.

| Example starting budget | Small container | Training job |
|---|---|---|
| Memory and concurrency | 512 MiB, one worker, one two-slot pool | 8 GiB, eight workers, one four-slot pool each |
| Sessions with one overlapping replacement per worker | 3 | 40 |
| Per worker | 64 descriptors, 4 open handles, 1 active batch | 256 descriptors, 16 open handles, 2 active batches |
| Batch count and bytes, whole-result cap | 32 inputs, 4 MiB, 8 MiB | 128 inputs, 16 MiB, 32 MiB |
| Read-ahead and pipeline | 256 KiB blocks, two 512 KiB chunks | 1 MiB blocks, four 1 MiB chunks |
| Staging | 1 MiB per spool before spill, 64 MiB private disk quota | 2 MiB per spool before spill, 512 MiB private disk quota per worker |
| Application-retained data | 64 MiB | 256 MiB per worker |

These are planning examples. Measure RSS and cgroup memory peaks with the
actual allocator, server and dataset. Leave headroom for copies, directory
metadata, Python objects, thread stacks, native buffers and page cache.
`batch_size` and `max_batch_bytes` shape dispatch. `read_all_max_total_bytes`
limits individual materializations. Count simultaneous calls and retained
results separately. Bound listing entries, path bytes and cache lifetime.
Multiply per-handle buffers and `transaction_spool_threshold` by concurrent
handles. A rolled spool needs room for its complete contents. Bound in-flight
chunks, callback retention and transfer buffers separately.

Avoid tight virtual address caps. A glibc thread arena can consume 64 MiB of
address space. The [lab record](canary.md) includes a native allocation crash
and a tested single-arena configuration. Leave unqualified profiles blocked.
