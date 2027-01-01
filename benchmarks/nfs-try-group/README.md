# Independent whole-file reads over NFSv4.2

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

Each case uses three established sessions and the same warm files, ordered
paths, server options and read limits. The standard client uses the default
whole-file implementation. The phased control explicitly disables merged
I/O. Both pin ordinary whole-file opens. The grouped client enables
`experimental_try_group(true)`. The harness rotates arm order, discards
two warmups per arm, times the synchronous call, then verifies every byte
and missing-file error. Connection times go to stderr. `VNFS_STATS=1`
counts encoded COMPOUND argument bytes. CPU time is client process time.
The harness does not measure total network bytes, server CPU or peak state.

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
