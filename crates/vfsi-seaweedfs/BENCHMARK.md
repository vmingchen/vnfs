# SeaweedFS client comparison

## Replicated read-only pilot

Linux arm64, two volume servers with verified replicas, two filers sharing
SQLite, one active client endpoint. Each cell below is median microseconds
per batch across four rounds of 31 measured iterations, after three warmups
per process. The matrix alternates client order. Metadata uses one request
per batch. Reads use concurrency 32. Warm refers to the Rust client cache.

| Batch | Rust | Native Go | Warm Rust |
| --- | ---: | ---: | ---: |
| 128 file attributes | 622 | 4316 | 63 |
| 1024 directory entries | 2892 | 2952 | 120 |
| 128 × 4 KiB | 7180 | 7604 | 80 |
| 16 × 1 MiB | 6224 | 6411 | 1683 |
| 16 scattered 4 KiB windows | 640 | 774 | 656 |
| Same 16 windows repeatedly | 620 | 788 | 21 |
| 16 adjacent 128 KiB windows | 1425 | 1370 | 1344 |

With 1 ms of injected loopback RTT, the first sequential comparison was
2179 versus 2050.5 µs. A longer isolated repeat with 808 samples per
client measured 2034 versus 1967 µs. Rust p95 was 2468 versus 2695 µs
and p99 was 3875 versus 3124 µs. Treat the tail as an open tuning issue.
The delay affects server traffic as well. These are local fixtures, not
predictions for a distributed deployment.

Reproduce with [the companion matrix](https://github.com/vfsi/vfsi-infra-seaweedfs/tree/vfsi/test/vfsi)
using `--runs 31 --rounds 4 --widths 8 32`. For the longer run use
`--operations sequential --runs 101 --rounds 8 --widths 32 --rtt-us 1000`
after configuring the isolated delay. The RTT option labels the CSV.
Use `summarize.py` to compute throughput, percentiles, process CPU, peak RSS
and requests per batch.

## Write profile on a disposable filer

Build the release example and point it at a **disposable writable** gRPC
endpoint. It creates a process-specific tree, verifies every result outside
the timed interval and removes the tree on success.

```sh
VFSI_SEAWEEDFS=127.0.0.1:28888 cargo run --locked --release \
  -p vfsi-seaweedfs --example seaweed_write_bench
```

Compare the same example against the pre-write client (177148ac) and
the updated client in separate target directories. Alternate execution order
on a single warmed filer. Discard the first four rows of each process.
The table reports medians over 20 measured iterations per operation and
client, from four processes each. All timings and request counts exclude
verification, opening the patch handle and cleanup.

| Operation | Median ms before → after | Filer RPCs before → after | Volume GETs before → after |
| --- | ---: | ---: | ---: |
| Replace 8 MiB | 11.39 → 6.73 | 9 → 9 | 0 → 0 |
| Overwrite 4 KiB across two chunks | 16.64 → 2.52 | 5 → 4 | 2 → 0 |
| Extend at the known EOF by 4 KiB (positional) | 18.51 → 2.79 | 6 → 4 | 2 → 0 |
| Build a fresh tree with 16 files of 4 KiB | 47.65 → 45.69 | 115 → 115 | 0 → 0 |

The counts come from one Linux arm64 loopback server with direct volume
uploads. A separate `strace -f -c` run confirmed fewer receive calls across
the whole workload, including verification. Do not use traced runs for timing.
Batching small file creation is the remaining opportunity. A new server RPC
would have to preserve per-file errors, exclusive creation and durability.
No measured advantage over a client-side change yet justifies a protocol
dependency. All calls here use existing SeaweedFS APIs.

## Earlier single-server measurements

On a four-CPU Linux arm64 host, the biggest gains came from running
independent filer requests concurrently and reading disjoint chunks of
one file in parallel. The previous Rust build already beat Go on the
original six workloads. Both Rust builds used the default, uncached
client. Each iteration verified sizes, names or bytes outside the timer.

### Original workloads

Median / p95 microseconds per batch, lower is better. Ten rounds of 31
timed iterations per cell alternated current Rust and native Go after
measuring the previous Rust binary. Each process first ran three warmups.
The p95 is the 295th of 310 sorted observations.

| Files | Operation | Previous Rust | Current Rust | Native Go |
| --- | --- | ---: | ---: | ---: |
| 128 × 4 KiB | Attributes | 506.5 / 804 | 497 / 697 | 746.5 / 1167 |
| | List | 462 / 712 | 462 / 639 | 495 / 831 |
| | Read | 3239.5 / 4616 | 3096 / 4393 | 3524 / 5544 |
| 16 × 1 MiB | Attributes | 231 / 367 | 231.5 / 352 | 315.5 / 470 |
| | List | 224 / 340 | 224 / 335 | 239 / 389 |
| | Read | 5069 / 6021 | 5069.5 / 6072 | 5720.5 / 7257 |

Rust now permits 64 concurrent volume reads when every request is at
most 8 KiB. The previous build and Go used 32. The 128-file read took
4.4% less time than before. The 16-file read was essentially unchanged,
with a 0.8% increase in p95. The separate runs below use the same server
and warm OS caches. No data or metadata cache was enabled in the clients.

### Extended workloads

This run alternated the two Rust binaries over eight rounds of 21 timed
iterations each, with three warmups per case. Each cell is the median
before → after in **milliseconds** per batch, based on 168 observations.
The native Go control assumes single-chunk files, so this broader run
compares only the two Rust builds.

| Files | Attributes | List | Read |
| --- | ---: | ---: | ---: |
| 1,024 × 64 B | 4.818 → 1.929 | 3.897 → 2.731 | 19.344 → 16.235 |
| 512 × 256 B | 1.327 → 1.185 | 1.849 → 1.431 | 9.992 → 8.707 |
| 128 × 4 KiB | 0.508 → 0.480 | 0.449 → 0.440 | 3.254 → 3.104 |
| 64 × 32 KiB | 0.336 → 0.343 | 0.329 → 0.329 | 2.532 → 2.527 |
| 16 × 1 MiB | 0.225 → 0.214 | 0.228 → 0.229 | 5.555 → 5.514 |
| 4 × 4 MiB | 0.227 → 0.221 | 0.196 → 0.198 | 6.265 → 6.288 |
| 2 × 8 MiB | 0.207 → 0.218 | 0.185 → 0.189 | 6.789 → 5.735 |
| 1 × 16 MiB | 0.209 → 0.215 | 0.191 → 0.180 | 11.156 → 6.002 |

The 1,024-file workloads and both multi-chunk reads improved in all
eight rounds. The largest median slowdown was 5.1% (10.5 µs) on two
attribute lookups. Small changes varied between rounds. Extra worker
threads, larger HTTP buffers, shared metadata allocations and skipping
buffer initialization showed no consistent benefit. A 128-request
window increased tail latency. Further work should measure a particular
deployment before changing transport or server architecture.

### Reproduce

From the SeaweedFS worktree with the prerequisites below, set BASELINE_BIN
to an absolute path to the previous release example saved outside the
Cargo target directory. Run the two comparisons separately.

```sh
export GOMAXPROCS=4 VNFS="$HOME/vnfs"
PARITY_ROUNDS=10 RUNS=31 test/vfsi/run.sh > parity.csv
EXTENDED_ROUNDS=8 RUNS=21 test/vfsi/run.sh > extended.csv
```

## Historical comparison before the latest tuning

The next two sections record earlier development stages. Build labels
refer to the binaries at each stage.

### Uncached Rust versus native Go

On one four-CPU Linux arm64 machine, the new Rust client had lower median
and p95 batch latency than the native Go control in all six cases. The
smallest difference was 10 µs for a 16-entry listing. Some individual
rounds favored Go, so treat that case as close.

Each cell shows **median / p95 microseconds per batch**. Lower is better.
The final column gives the reduction in median latency against native Go.

| Files | Operation | Previous Rust | Current Rust | Native Go | Reduction |
| --- | --- | ---: | ---: | ---: | ---: |
| 128 × 4 KiB | Attributes | 883.5 / 1211 | 492.5 / 626 | 758 / 1075 | 35.0% |
| | List | 609.5 / 797 | 457.5 / 608 | 513.5 / 860 | 10.9% |
| | Read | 4038.5 / 5069 | 3207 / 4533 | 3519.5 / 5284 | 8.9% |
| 16 × 1 MiB | Attributes | 417 / 608 | 232.5 / 369 | 313 / 492 | 25.7% |
| | List | 363.5 / 542 | 235 / 384 | 245 / 396 | 4.1% |
| | Read | 5868 / 7413 | 5041.5 / 6145 | 5611.5 / 7635 | 10.2% |

Both Rust binaries used the default client with caching disabled. Every
iteration obtained fresh filer results and read payloads from volumes.
Connections and server-side OS caches were warm. Each client checked
sizes, ordered names or every returned byte outside the timer. The Go
control used the same operations as in the earlier comparison.

The test alternated the order of current Rust and native Go over ten
rounds on one loopback cluster, with the previous Rust binary first in
each round. Three warmups and 31 timed iterations per case per round
produced 310 samples per cell. The p95 is the 295th sorted observation.

The client drives gRPC and small reads directly on the calling thread.
For sorted sibling paths, an attribute scan can skip chunk and route
resolution. The client verifies every name and falls back to exact
lookups when necessary. Sparse batches can therefore incur an extra
request. Listings use the same native stream as Go and resolve the
parent separately for an empty response. Large reads use a separate
connection pool with larger receive buffers on two workers.

Run this from the SeaweedFS worktree described below. To include the
previous client, set BASELINE_BIN to the absolute path of its saved
release example before running the command.

```sh
GOMAXPROCS=4 VNFS="$HOME/vnfs" PARITY_ROUNDS=10 RUNS=31 test/vfsi/run.sh > parity.csv
```

### Earlier comparison with warm caching, HTTP and FUSE

The following results predate the uncached optimizations above. They
come from a separate run and use milliseconds.

Median / p95 milliseconds per batch, lower is better. Each cell combines
three rounds of 21 timed iterations after three warmups per round. The
p95 is the 60th of 63 sorted samples. The original release binary and
the new builds used the same files on the same server. Each method
checked file sizes, directory names or every byte of its read results.

| Files | Operation | Original Rust | Rust, cache off | Rust, warm | Native Go | Filer HTTP | FUSE |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 128 × 4 KiB | Attributes | 1.061 / 1.385 | 0.950 / 1.490 | 0.085 / 0.103 | 0.766 / 1.012 | — | 0.095 / 0.155 |
| | List | 1.235 / 1.685 | 0.633 / 1.343 | 0.026 / 0.034 | 0.547 / 0.760 | — | 0.037 / 0.148 |
| | Read | 4.281 / 6.221 | 4.120 / 4.916 | 0.121 / 0.154 | 3.704 / 5.594 | 5.209 / 6.526 | 5.258 / 6.843 |
| 16 × 1 MiB | Attributes | 0.410 / 0.625 | 0.407 / 0.697 | 0.010 / 0.015 | 0.352 / 0.646 | — | 0.018 / 0.056 |
| | List | 0.906 / 1.196 | 0.397 / 0.596 | 0.004 / 0.008 | 0.252 / 0.429 | — | 0.020 / 0.189 |
| | Read | 6.459 / 7.702 | 6.078 / 7.153 | 1.675 / 2.017 | 5.964 / 7.404 | 6.749 / 8.100 | 2.840 / 4.063 |

With caching off, listing time fell 49–56%. The client overlaps directory
validation with the first filer page and buffers rows for subsequent
requests, including the visitor's initial one-entry probe. Go collects
names directly. Rust also checks the parent and builds portable attributes.
Concurrent reads now refill slots as requests finish and restore input
order before returning. Median read time fell 4–6%. Native Go remained
faster on both uncached reads. Attribute p95 increased by 8–12% despite
slightly lower medians. These are local observations, not guarantees.

The warm client used a 64 MiB in-memory cache and 30-second TTL. Both
datasets fit. Timed hits include copying the output into owned buffers,
while population happened during warmup. FUSE retained its default mount
and OS caches. The clients have different consistency semantics. See the
[cache guidance](README.md#cache-repeated-reads) before comparing them.

### Reproduce the broader comparison

Run on Linux with working FUSE 3, Go 1.27.4, Rust, Python 3 and curl. In the
SeaweedFS `vfsi` worktree based on 8eb6bf603, run

```sh
GOMAXPROCS=4 VNFS="$HOME/vnfs" LIVE_TESTS=1 test/vfsi/run.sh > results.csv
```

The command runs one round. Repeat for additional samples. Set
`BASELINE_BIN` to the absolute path of a saved pre-change release
`seaweed_bench` executable to include the original client. The comparison
above ran three rounds on a single cluster, reversing the uncached Rust
client order in the middle round.

The runner builds a release Rust example and the Go controls, starts one
local master, volume server and filer, seeds the same two directories for
all clients and mounts them read-only. The measured host was Linux arm64
with four CPUs. Connections are reused, clients run in sequence and reads
use at most 32 concurrent files. Inputs are deterministic, single-chunk,
uncompressed files. Native Go combines LookupDirectoryEntries with direct
volume GETs. Filer HTTP uses one GET per path. FUSE uses the standard Go
file APIs. Timing excludes setup, fixture writes and final data comparisons.
No cold-cache, multi-node, write-speed or WAN conclusions follow from this run.
