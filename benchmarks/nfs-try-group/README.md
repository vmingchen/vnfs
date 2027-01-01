# Independent reads and metadata over NFSv4.2

Measure `vread_each` on a disposable export served by `vnfs-test-server --try-group`.
See the [private protocol](../../docs/NFS_EXTENSIONS.md#try_group-v1) for compatibility
and replay limits. Run from the workspace root on Linux with Python 3.

```sh
cargo build --locked --release -p vnfs-test-server --bin vnfs-test-server --example try_group
out=$(mktemp -d /tmp/vnfs-read.XXXXXX)
python3 benchmarks/nfs-try-group/run.py > "$out/direct.csv"
python3 benchmarks/nfs-try-group/run.py --state-dir > "$out/state.csv"
python3 benchmarks/nfs-try-group/summarize.py < "$out/direct.csv"
python3 benchmarks/nfs-try-group/run.py --percent 50 --samples 1000 > "$out/tail.csv"
python3 benchmarks/nfs-try-group/run.py --paths 8 --size 1200000 --percent 0 50 > "$out/large.csv"
python3 benchmarks/nfs-try-group/run.py --delay 10 > "$out/relay.csv"
```

Each whole-file case uses three established sessions and the same warm files, ordered
paths, server options and read limits. The standard client uses the default
whole-file implementation. The phased control explicitly disables merged
I/O. Both pin ordinary whole-file opens. The grouped client enables
`experimental_try_group(true)`. The harness rotates arm order, discards
two warmups per arm, times the synchronous call, then verifies every byte
and missing-file error. Connection times go to stderr. `VNFS_STATS=1`
counts encoded COMPOUND argument bytes. The current Linux driver measures client and server process CPU time.
It samples Linux TCP_INFO bytes acknowledged and received outside the timed call. These include RPC framing and exclude network headers. It does not measure peak state.

## Loopback results

Linux AArch64 VM, Rust 1.101.0 release build, 128 sibling paths, 4 KiB per
present file, seed 63, 30 paired samples per row. Values are median batch
latencies. Speedup is the median of paired ratios with a 95% percentile
bootstrap interval (2,000 resamples).

| Missing | Standard RPCs | Group RPCs | Standard ms | Group ms | Paired speedup |
|---:|---:|---:|---:|---:|---:|
| 0 | 12 | 1 | 2.282 | 0.677 | 3.44× (3.15–3.55) |
| 1 | 13 | 1 | 2.458 | 0.674 | 3.60× (3.51–3.71) |
| 13 | 24 | 1 | 3.862 | 0.634 | 6.03× (5.78–6.31) |
| 64 | 74 | 1 | 9.614 | 0.547 | 17.96× (16.76–19.74) |
| 115 | 123 | 1 | 15.365 | 0.353 | 42.93× (40.45–46.11) |
| 128 | 128 | 1 | 15.684 | 0.275 | 57.39× (54.79–59.50) |

An independent 1,000-pair run at 50% misses measured standard p50/p95/p99
of 9.796/10.438/10.803 ms and grouped 0.518/0.693/0.755 ms. Median
client CPU fell from 4.339 to 0.117 ms per call. The phased control
used 74 compounds with 9.768 ms median latency.

At 50% misses, leading, trailing and alternating misses produced paired
speedups of 17.45×, 17.51× and 20.73×. Additional batch sizes were 1, 8,
32 and 512. At 512 paths the grouped client used three compounds across
0%, 50% and 100% misses. A single absent path showed no clear gain
(1.02×, interval 0.91–1.16). Empty files were also measured.

## Optimization history

* Using a 4 KiB minimum planning window in place of 8 KiB lets the
  128-path case fit in one cached reply. The actual count per READ
  shares the available space including worst-case handle and XDR overhead.
* The first implementation issued individual continuation READ and CLOSE
  calls. For 128 present 64 KiB files this cost 252 compounds. Vectorizing
  continuations and closes reduced it to six. The optimized median was
  3.956 ms against 4.881 ms for the standard client (12 compounds).
* A fixed 64 KiB continuation window still cost 19 compounds for eight
  present 1,200,000-byte files. Dividing the available reply space between
  active files and copying directly from the decoded reply reduced that to
  five, at 3.334 ms against 3.564 ms for standard reads (six compounds).
  At four misses the optimized client took four compounds and 1.773 ms,
  compared with eight and 2.337 ms.

## Regression check after recovery and cleanup fixes

On the same VM, the saved pre-fix and rebuilt release binaries each ran
1,000 pairs at 50% misses (128 paths, 4 KiB). Grouped p50/p95/p99 went
from 0.517/0.683/0.774 ms to 0.516/0.685/0.761 ms. The rebuilt standard
client took 9.821 ms at p50 and used 74 compounds, versus one grouped.

The six miss rates above and both larger file workloads retained identical
compound counts, operation counts and encoded request sizes. Two higher
medians in the 30-pair sweep prompted two more 100-pair runs per build
with reversed build order in the second run. Pooled grouped medians went
from 0.642 to 0.639 ms for 13 misses at 4 KiB and from 1.945 to 1.937 ms
for 64 misses at 64 KiB. These measurements use the default server limits.
When a configured open limit would otherwise fail a read, the client now
finishes earlier reads before sending the unexecuted suffix.

## Recovery ledger and reply-budget regression check

The benchmark's `--state-dir` flag gives each case a fresh private recovery
directory outside the export. The CSV records the setting so the summarizer
can separate the two modes. This VM backs `/tmp` with tmpfs, so the results
include ledger serialization and replacement but cannot predict disk flush
latency.

We compared saved pre-fix and rebuilt release binaries on loopback. Each
batch read 128 paths with 4 KiB per hit and 64 misses. Values are milliseconds
per batch. The last two columns use the rebuilt binaries.

| Recovery ledger | Samples per build | Group p50 before | Group p50 after | Standard p50 | Paired speedup |
|---|---:|---:|---:|---:|---:|
| Off | 1,000 | 0.514 | 0.520 | 9.848 | 18.81× |
| On | 100 | 1.027 | 0.510 | 11.554 | 22.83× |

The group used one compound versus 74 for standard reads. Without the
ledger, grouped p95/p99 moved from 0.665/0.736 to 0.684/0.760 ms. With the
ledger, grouped p95 fell from 1.392 to 0.657 ms. A separate syscall trace
of `--state-dir --samples 1 --percent 100` counted 776 fsync calls before
and six after, including setup and two warmups. The difference matches two
syncs per probe or missing path across one probe and three 128-path batches.

The 30-pair sweep covered all six miss rates and both larger file workloads
in each mode. Grouped RPC counts, operation counts and request sizes were
unchanged. Three initial latency increases above 5% prompted two additional
100-pair runs per build in opposite orders. Pooled medians without the
ledger went from 0.355 to 0.358 ms at 115 misses and 0.283 to 0.284 ms
at 128 misses. With the ledger, eight 1,200,000-byte paths at four misses
went from 1.970 to 1.865 ms. Retained OPENs still require persistence.
At 128 present 64 KiB files, grouped latency with the ledger remained high
at 85.961 ms versus 85.301 ms before. The next experiment addresses this case.

## Compact retained owners and batched recovery writes

Private OPEN owners now use a numeric ID distinct from ordinary byte-string
owners. The server saves the ledger once per uninterrupted group or close
batch under the export lock, including successful operations before a failure.
This avoids serializing an entire growing ledger for each file.

Median grouped latency on the same loopback VM, in milliseconds per batch.
Before and after refer to the release builds immediately surrounding this
change. Each row uses the same number of samples per build. The 150- and
200-sample results pool two runs with reversed build order.

| Paths × bytes | Missing | Ledger | Samples | Before | After | RPCs |
|---|---:|---|---:|---:|---:|---:|
| 128 × 4,096 | 64 | Off | 200 | 0.506 | 0.503 | 1 |
| 128 × 4,096 | 64 | On | 200 | 0.502 | 0.502 | 1 |
| 128 × 65,536 | 0 | Off | 150 | 3.709 | 3.582 | 6 |
| 128 × 65,536 | 64 | Off | 150 | 1.905 | 1.892 | 4 |
| 128 × 65,536 | 0 | On | 30 | 84.761 | 4.214 | 6 |
| 128 × 65,536 | 64 | On | 30 | 23.120 | 2.044 | 4 |
| 8 × 1,200,000 | 0 | Off | 200 | 3.497 | 3.529 | 5 |
| 8 × 1,200,000 | 4 | Off | 200 | 1.733 | 1.834 | 4 |
| 8 × 1,200,000 | 0 | On | 200 | 4.140 | 3.554 | 5 |
| 8 × 1,200,000 | 4 | On | 200 | 1.899 | 1.757 | 4 |

In a separate 100-pair confirmation with the ledger enabled, the 128
present 64 KiB files took 4.012 ms grouped and 9.499 ms standard. The
paired speedup was 2.38× (95% interval 2.29–2.46). A syscall trace with
`--state-dir --size 65536 --percent 0 --samples 1` counted 4,614 fsyncs
before and 3,096 after across all three arms, including two warmups. The
reduction matches 256 ledger writes becoming three per grouped batch
(one OPEN wave and two CLOSE waves), each requiring two fsyncs.

For the eight 1,200,000-byte paths with four misses and no ledger, a
1,000-sample repeat went from 1.708 to 1.765 ms (+3.3%). Alternating the
builds in ten shorter 100-sample blocks per build gave 1.740 and 1.658 ms
(−4.7%). The direction varied with run order. Grouped RPC counts,
operation counts and request bytes matched across all 4,100 comparisons.

## Delay experiment

`--delay` sleeps once before forwarding each request through a TCP record
relay. This VM could not create an isolated network namespace. The relay
adds copying and scheduler jitter, so its configured delay is not a
measured RTT. In a separate 30-pair sweep with a 10 ms sleep and 50%
misses, the standard and grouped medians were 2,386.117 ms and 17.288 ms
(74 and one compounds). The grouped p95 was 87.004 ms. Treat these as
evidence of sensitivity to extra round trips. Use direct loopback numbers
for comparisons on this VM. Results do not establish WAN performance.

## Metadata

Use the same release build as above. `--mode stat` benchmarks
`vattrs_each` with its normal stat mask. The other metadata modes are
`type` (only the mandatory object type), `size` (type and size) and
`full` (all portable fields). Two established clients alternate order.
Each sample verifies row count, missing errors, file type and size when
requested. The default `read` mode retains the phased comparison.
`--depth` includes the leaf, so depth 16 uses 15 shared directories.

```sh
out=$(mktemp -d /tmp/vnfs-metadata.XXXXXX)
for state in off on; do
    option=
    if [ "$state" = on ]; then option=--state-dir; fi
    python3 benchmarks/nfs-try-group/run.py --mode stat --paths 64 \
        --percent 0 10 50 90 100 --samples 30 $option > "$out/stat-$state.csv"
    python3 benchmarks/nfs-try-group/summarize.py < "$out/stat-$state.csv"
    python3 benchmarks/nfs-try-group/run.py --mode stat --depth 16 --paths 256 \
        --percent 0 50 --samples 20 $option > "$out/deep-$state.csv"
    python3 benchmarks/nfs-try-group/run.py --mode stat --paths 16 --delay 10 \
        --percent 0 10 50 90 100 --samples 16 $option > "$out/relay-$state.csv"
done
```

### GETATTR results

Linux loopback, 64 sibling paths, random misses with seed 63, 30 paired
samples per case. Times are p50 / p95 milliseconds per vector. Speedup is
the median of the paired latency ratios. RPC counts are standard / grouped.

| State dir | Missing | RPCs | Standard ms | Grouped ms | Speedup |
|---|---:|---:|---:|---:|---:|
| off | 0 | 3 / 1 | 0.451 / 0.557 | 0.214 / 0.379 | 2.09× |
| off | 6 | 7 / 1 | 0.968 / 1.165 | 0.234 / 0.323 | 4.17× |
| off | 32 | 33 / 1 | 4.100 / 4.628 | 0.221 / 0.367 | 18.88× |
| off | 58 | 58 / 1 | 6.998 / 7.519 | 0.204 / 0.317 | 34.13× |
| off | 64 | 64 / 1 | 7.661 / 8.281 | 0.189 / 0.256 | 39.70× |
| on | 0 | 3 / 1 | 0.416 / 0.563 | 0.209 / 0.318 | 2.06× |
| on | 6 | 7 / 1 | 0.967 / 1.133 | 0.217 / 0.287 | 4.30× |
| on | 32 | 33 / 1 | 4.078 / 4.552 | 0.213 / 0.299 | 18.44× |
| on | 58 | 58 / 1 | 7.080 / 7.388 | 0.191 / 0.293 | 36.52× |
| on | 64 | 64 / 1 | 7.633 / 8.180 | 0.188 / 0.305 | 40.82× |

At 50% misses without a state directory, throughput increased from about
15,600 to 290,000 paths/s. Median server CPU fell from 1,081 to 92 µs
and TCP payload from 35,540 to 6,256 bytes. With recovery enabled the
corresponding CPU times were 1,091 and 104 µs. TCP bytes were unchanged.
The type, size and full masks at 50% misses gave 18.54×, 17.75× and
15.84× without recovery and 19.88×, 17.90× and 17.31× with it (25 pairs).

The batch sweep covered 1, 16, 64, 256 and 1,024 paths. For all-present
singletons and 16-path calls both clients sent one RPC and paired ratios
ranged from 0.99× to 1.05× (150 pairs). At 1,024 paths and 50% misses,
RPCs fell from 513 to five with either configuration (10 pairs).
Separate sweeps varied depth (1, 4 and 16) and added 1 or 10 ms per RPC
through the loopback relay. At 16 paths and 50% misses, nine RPCs became
one. With 10 ms added, median times fell from 91.97 to 10.23 ms without
recovery and 91.94 to 10.24 ms with it. Both clients took about 10.2 ms
for 16 hits. The relay checks an absolute deadline at most 1 ms apart
because a single long sleep substantially overshot on this VM.

### Optimizations and read regression checks

- Repeating the entire parent walk made 256 hits at depth 16 take
  2.69 ms grouped versus 2.10 ms standard. Sharing an already resolved
  parent within adjacent groups brought the final grouped time to 0.59 ms
  without recovery and 0.61 ms with recovery. Leaf lookups stay independent.
- Encoding PUTROOTFH as an empty root saved 56 bytes per path on this
  export. A grouped 64-hit call fell from 11,760 to 8,176 TCP payload bytes.
- Compared with the preceding v1 implementation in separate 60-sample
  runs, median grouped read time changed by −5.0% to +4.4% over 128 ×
  4 KiB and 8 × 1,200,000 bytes, 0% and 50% misses, both state modes.
  All-present large reads took 3.525 ms versus 3.523 ms previously without
  recovery and 3.424 ms versus 3.587 ms with it. These local measurements
  exclude setup, including the additional v2 probe.
