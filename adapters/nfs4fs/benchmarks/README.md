# nfs4fs benchmarks

## Compare read cache engines

Run `python adapters/nfs4fs/benchmarks/cache_engines.py --host 127.0.0.1:2049 --repeat 100`
against a writable private export with matching Linux builds. Use `--root` to
select a pre-existing subdirectory and `--minor 1` to test NFSv4.1. Each
engine reads the same eight files. The driver alternates engine order,
discards two warmups, verifies returned data and prints median wall times
and RPC counts as JSON lines. Negative changes mean lower native latency.
The in-memory cases include repeated header reads, sliding and adaptive
scans, grouped whole-file opens, random reads of supplied parts, block reads
and directory listings. Adaptive scans run when fsspec provides that cache.
Use `--case readahead/scan --case blockcache/random` to select individual workloads.
Use `--persistent-only` for cold and warm grouped and scalar reads plus a
complete local hit. Cold trials clear the private cache outside the timed
interval. Warm trials reopen the previous generation with source validation
enabled. Timings and RPC counts include opening and closing handles.
The benchmark uses a unique temporary directory and removes it afterward.

## Compare with a kernel mount

These drivers compare nfs4fs's direct NFSv4 client with fsspec's
`LocalFileSystem` on a Linux kernel NFS mount of the **same export**. They
report JSON timings and nfs4fs's reset-on-read compound/RPC counters; they do
not assert a speedup or modify network latency.

Run on a dedicated benchmark host with an NFSv4.1 or NFSv4.2 server, a mounted
copy of its export, and `nfs4fs` plus `fsspec` installed. The examples below
use a server-local export at `/srv/vnfs-ci`, mounted at `/mnt/nfs`. Replace
those paths with your own. Use `host:port` if your server has no rpcbind
registration. A unique temporary directory is created for each run and
removed afterward. The scripts first write a probe and verify that both
clients see the same export; an incorrect mapping fails before measurement.

```sh
python adapters/nfs4fs/benchmarks/small_files.py \
  --host 127.0.0.1:2049 --direct-root /srv/vnfs-ci --mount-root /mnt/nfs \
  --files 128 --bytes 4096 --rounds 10

python adapters/nfs4fs/benchmarks/directories.py \
  --host 127.0.0.1:2049 --fixture-root /srv/vnfs-ci --mount-root /mnt/nfs \
  --directories 64 --files-per-dir 8 --rounds 10

python adapters/nfs4fs/benchmarks/large_file.py \
  --host 127.0.0.1:2049 --fixture-root /srv/vnfs-ci --mount-root /mnt/nfs \
  --size-mib 256 --chunk-kib 1024 --rounds 5 --warmups 1 \
  --pipeline-workers 3 --in-flight 8
```

`--remote-root` applies the same subdirectory prefix to the direct client and
both filesystem paths. The `--fixture-root` option is optional for the new
drivers; without it, fixtures are made through `--mount-root`. Using a
server-local fixture root avoids priming the kernel NFS client's data cache
during setup, when that path is available.

| Driver | Timed operations | Validation |
| --- | --- | --- |
| `small_files.py` | Bulk `pipe` and `cat` across many small files | Every returned payload and each written file on the backing export |
| `directories.py` | `find(withdirs=True)` and recursive `rm` across a multi-directory tree | Directory and file names, individual sizes, and removal |
| `large_file.py` | One sequential open/read/close using bounded chunks (`cache_type="none"` for nfs4fs) | Byte count and BLAKE2b digest |

With `--reuse-paths`, the small-file driver changes the first byte of each
write payload between rounds to detect stale files. It checks both clients’
writes through the backing export after each round, outside the timers.

`small_files.py --batch-size` varies the maximum files sent to one nfs4fs
batch; its default remains the package default (128). The large-file driver's
optional `--pipeline-workers` adds a third measurement using
`Nfs4FileSystem.read_stream_pipelined()` and independent native sessions.
`--in-flight` bounds outstanding chunks, further capped at one per worker; the
driver enforces a 16 MiB read-ahead budget. Its ordinary nfs4fs and kernel
measurements remain in the report for comparison. Pipelining is opt-in and
does not change `fs.open()`.

Setup, export checks, and optional warm-ups are excluded from timing. Each
driver alternates client order across rounds and reports medians. The
small-file driver uses fresh paths by default; `--reuse-paths` adds an untimed
warm-up over the same paths. The directory driver makes fresh trees per round
and checks visibility of the final kernel test file before timing. Fixture
writes and this metadata probe can warm cache entries. Each client's timed
`find` also precedes its recursive removal of the same tree.
The large-file driver reads one identical file through both clients each
round. `--warmups 0` skips application warm-up but does **not** guarantee cold
kernel or server caches. These numbers describe the specified workload and
cache state, not an intrinsic protocol speedup. Record the server, mount
options, client versions, RTT, and CPU configuration alongside published
results.

## Reproducing the latency sweep

On a **dedicated Linux VM only**, `tc netem` can add one-way delay to the
loopback interface. It affects all loopback traffic while active, including
unrelated services. Verify `tc qdisc show dev lo` is unmodified first, and
use a shell trap so the qdisc is removed even if a benchmark fails:

```sh
set -e
sudo tc qdisc add dev lo root netem delay 2.5ms # approximately 5 ms RTT
trap 'sudo tc qdisc del dev lo root' EXIT
# Run the commands above with your workload parameters.
```

Use `delay 0.5ms` for approximately 1 ms RTT, and run without a qdisc for the
baseline. Do not apply this to a production interface or overwrite an
existing qdisc. Record cache state: repeated reads of the same large file
warm the kernel page cache, so the kernel result may involve no network I/O.
The direct nfs4fs reads still issue RPCs. The large-file comparison therefore
measures warm-file application behavior, not equal amounts of wire traffic.

On the development VM (local NFSv4.2 export, 64 MiB file, 1 MiB chunks,
three rounds and one warm-up), the observed median times were:

| Approx. RTT | nfs4fs sequential | nfs4fs pipelined | Kernel NFS, warm |
| --- | ---: | ---: | ---: |
| Baseline loopback | 200 ms | 109 ms (3 workers) | 88 ms |
| 1 ms | 250 ms | 103 ms (3 workers) | 84 ms |
| 5 ms | 607 ms | 262 ms (3 workers) | 99 ms |

More workers were not always better: at 5 ms, 8 and 16 workers took 512 and
875 ms respectively, largely because each extra worker opens and closes its
own NFS descriptor. For 128 fresh 4 KiB files at 5 ms, setting
`--batch-size 16` used 8 write RPCs and a 294 ms median, versus about 47 RPCs
and 812 ms with batches of 32. The larger batches hit this server's resource
limit and fell back to extra work. These are tuning observations for this
server, **not** general defaults or guaranteed speedups; rerun on the target
server before changing application settings.

## Facade and persistent-cache benchmark

The facade driver exercises bulk cat, scalar and grouped opens, scalar
readinto, and complete and partial persistent cache hits. The cache-fill case
starts from empty persistent storage and measures a grouped read. It verifies every
payload, excludes fixture setup and warm-ups from the reports, and records raw
samples plus median elapsed and process CPU times. No speed threshold is
asserted.

```sh
python adapters/nfs4fs/benchmarks/facade.py --files 64 --rounds 21 --warmups 4

python adapters/nfs4fs/benchmarks/facade.py --host 127.0.0.1:2049 \
  --remote-root git --files 64 --rounds 15 --warmups 3 \
  --cases cached-scalar cached-checked cached-grouped cached-partial
```

The default uses the dummy backend to isolate Python, native binding, and
local cache overhead. With a live server, use a writable fixture parent
appropriate for temporary files. The driver creates its own child directory
and also reports native data-path RPCs per sample. Complete unchecked hits
should serve local files, while checked hits compare the source identity.
Partial hits reuse the cached first block while leaving the rest incomplete.
Use the same inputs and native extension for source-only comparisons, and
alternate process order to estimate run-to-run noise.


## Shuffled training batches

Run this driver on Linux with a server-local fixture directory and a kernel
NFS mount of the same export. Existing clients may share the server, but use
an idle mount for clean mountstats deltas.

```sh
for workers in 0 2 8; do
  python adapters/nfs4fs/benchmarks/training_batches.py \
    --host 127.0.0.1:2049 --fixture-root /export --remote-root du-bench \
    --mount-root /mnt/nfs --workers "$workers" > "training-${workers}.json"
done
```

Each round generates the same seeded, variable-size payloads under fresh
paths. All three cases consume the same shuffled batches in the same order.
The kernel and nfs4fs scalar cases open and read each file. The nfs4fs batch
case groups opens and closes with open_many and commit_many, and reads
each handle without a Python data cache. To exercise bulk cat instead,
use --batch-api cat. A parity failure exits without producing a timing
report. Zero workers runs inline.
Multiprocess runs use one client per worker, permit up to two outstanding
batches per worker by default, and keep the worker pool across epochs. This
driver has no model compute, decoding, or PyTorch dependency.

Reports separate the first epoch on fresh paths from repeat epochs. They
include samples and MiB per second, time to first batch, batch wait and
read latency, individual samples, and RPC counts. Batch wait includes
ordered delivery and checksum validation, plus process startup where
applicable. Batch read latency covers the filesystem calls alone. Payloads
are SHA-256 checked in the worker; only timings and counters cross process
boundaries. A repeat epoch may use a warm kernel page cache. The benchmark
does not clear server caches.

Kernel RPC counts are per-mount transmissions from /proc/self/mountstats.
nfs4fs counts are accumulated from its reset-on-read native counters in
each worker, excluding client setup. The report includes epoch wall-clock
boundaries for correlating optional packet captures.


## Selective Parquet reads

Install PyArrow in the benchmark environment alongside nfs4fs and fsspec.
With a server-local fixture root and a kernel mount of the same export, run:

```sh
python adapters/nfs4fs/benchmarks/selective_parquet.py \
  --host 127.0.0.1:2049 --fixture-root /export --remote-root du-bench \
  --mount-root /mnt/nfs --rounds 8 > parquet.json
```

The driver creates four Zstandard Parquet files containing IDs, nullable scores,
and fixed-width binary embeddings. It compares a projection of ID and score
from row groups 1 and 5 with a full scan. Both clients use PyArrow record
batches, with Arrow prebuffering and nfs4fs caching disabled. Each case uses
fresh paths and the run order alternates. The server page cache can still be
warm. Fixture setup and exact Arrow table equality checks are outside the
timed window. The driver retains batches until validation to verify values,
types, nulls, and order.

The nfs4fs cases compare scalar open/close with grouped open/close and a
grouped variant that reuses the opened descriptor's size for Arrow's EOF
seeks. The captured size is used only in the benchmark's immutable fixture.
Ordinary uncached handles continue to obtain live EOF. All cases use the same
Arrow reads, and grouped opens are included in time to first batch. Eight
rounds rotate each client through each position twice.

The JSON includes rows per second, time to the first record batch, actual
bytes returned by file reads to PyArrow, client RPC counts, and Unix
nanosecond bounds for every scan. The Arrow byte count includes repeat
reads and excludes data fetched only by kernel read-ahead.

To compare grouped reads and the standard NFSv4 multi-READ pipeline, select
the three cases explicitly:

```
python adapters/nfs4fs/benchmarks/selective_parquet.py \
  --host 127.0.0.1:2049 --fixture-root /export --remote-root du-bench \
  --mount-root /mnt/nfs --rounds 9 --pipeline-workers 4 \
  --cases kernel nfs4fs-grouped-fixed-eof nfs4fs-pipelined
```

The pipeline opens each file on its own preconnected nfs4fs session,
reads and parses the footer inside the timed scan, then fetches its
selected column chunks with positioned vector reads. Each request is
bounded to eight ranges and 512 KiB of requested data before backend
limits. At most one file per worker is prepared in a cohort. Arrow decodes
the prepared file ranges in input order, and unexpected range reads fail
the benchmark. File opens, reads, closes, and batch delivery are timed.
Use a server verified to support multiple READ operations per compound.
The existing Linux nfsd compatibility guard still limits a compound to
one READ on affected servers.

For wire counts on an isolated Linux loopback fixture, capture both directions
on TCP/2049 with tcpdump, using an immediate capture and a full snap length.
Decode the capture as follows:

```sh
tshark -o tcp.analyze_sequence_numbers:FALSE -d tcp.port==2049,rpc -r parquet.pcap \
  -Y 'rpc.program == 100003 && rpc.programversion == 4' -T fields \
  -e frame.time_epoch -e tcp.stream -e rpc.xid -e rpc.msgtyp \
  -e nfs.read.data_length > parquet-wire.tsv
```

Count RPC calls within each recorded scan window on the corresponding client
stream. Join replies to those calls by stream and transaction ID, then sum
the decoded NFS READ response lengths. This measures file payload fetched
over NFS, including kernel read-ahead. Cross-check counts with the driver's
kernel mountstats or nfs4fs RPC counters, and check tcpdump for drops.

## Paired release comparison

Use [the four-client procedure](../docs/production/comparison.md) for
matched data, alternating client order, per-trial JSONL and uncertainty
intervals. The separate training and Parquet drivers above cover larger
data and additional access patterns.
