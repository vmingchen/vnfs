# Four-client NFSv4.2 comparison

On this host, batching helped most with many small files. The kernel mount
won the single-file read, random range and tiny filtered Parquet workloads.
The mounted fsspec client also beat the candidate for directory traversal.
Use these as lab observations. None is a production service objective.

## Build and workload

Run on 2026-12-22 UTC, Ubuntu AArch64, Python 3.14.4, fsspec 2026.9.0,
PyArrow 27.0.0. The client maintainer owns reproduction. The candidate
used the library sources at `3dee02b1`, built with maturin release and locked
dependencies, and the [Milestone B shared wheel](canary.md). The published
baseline used nfs4fs 0.3.24 with vfsi-fsspec 0.1.23. Both candidate wheels
keep those version numbers. The candidate native wheel SHA-256 was
`74477f34226ed07fc4e953119ae709d01fc65c7a829bb36f1263bb852e0b90b0`.
The runner also records hashes of the imported extension and shared module.

All clients used one private TCP AUTH_SYS export from a development build
of vnfs-test-server. The Linux mount used vers=4.2, soft, timeo=10,
retrans=2 and nosharecache. These short timeouts are for disposable tests.
Direct clients used two sessions. Kernel means ordinary Python file calls.
Local means fsspec LocalFileSystem on that mount. Release and candidate used
separate Python processes and installations. Each checked a unique export
marker before timing. Files were seeded through the mount. Both paths kept
normal cache behavior. No system caches were dropped. These are repeated,
warm-access trials. Client setup excludes kernel mount provisioning.

| Job | Verified result per invocation |
|---|---|
| small | 16 × 4 KiB files, one vector read or mounted equivalents |
| write | Replace 16 × 4 KiB payloads with a new trial marker. Mounted handles flush and fsync each file. Direct writes request stable storage. Check every payload through the mount outside timing. |
| stream | Read one 1,028,096-byte file |
| ranges | Four 1 KiB seeks in nonsequential order with direct readahead disabled |
| list | Find all 16 leaves under four child directories |
| parquet | Filter 64 rows to four, project one column. This tests results, not bytes pruned. |
| training | Two shuffled batches of eight files, seed 1729 |
| mixed | A small-file batch concurrent with a sequential read in two threads per client |

Primary metric is median elapsed time per verified job. Each client had an
untimed-for-summary first invocation followed by 30 measured invocations
in alternating forward and reverse order. CPU is median process time.
RSS is the worker's Linux VmHWM through that workload. Jobs/s is reciprocal
median latency. RPC/file divides median mount transmissions or direct calls
by inputs or leaves. The protocols can perform different work. Setup plus
first adds a single constructor observation to the first job for that case.
It does not represent 30 independent cold starts.

Each ratio uses the median of paired latency ratios, with a percentile
interval from 2,000 paired resamples, seed 1729. This describes variation
within one run. Shared CPU, server and cache activity remain confounders.
Below 10,000 observations per cell, p99 is inconclusive. A production tail
decision requires more samples and independent runs on representative hosts.

## Reproduce

Use a disposable mount of the export root. Install the released pair and
the optimized candidate pair in separate virtual environments with matching
Python, fsspec and PyArrow. Activate the candidate environment. The driver
creates and removes a private subtree. Use a private network namespace for
delay injection and never change a shared host's loopback interface.

```sh
set -eu
python adapters/nfs4fs/benchmarks/paired.py --server "$SERVER" \
  --mount "$MOUNT" --release-python "$RELEASE_PYTHON" --rounds 30 >samples.jsonl
python adapters/nfs4fs/benchmarks/report_paired.py <samples.jsonl
```

Setup for the loopback run was 8.98 ms for the release and 6.29 ms for
the candidate. With 500 µs netem delay per direction it was 21.85 and
26.74 ms respectively. The dedicated server consumed 2.58 and 2.99 CPU
seconds across the respective runs, including setup and verification.
Other local CI jobs were active. The results below do not establish
provider cost, server saturation, cold-cache behavior, multi-process
throughput scaling or server COPY benefits. No job requests COPY.

## Worker startup and file sizes

A supplemental [training run](../../benchmarks/training_batches.py) used
64 files of 4–64 KiB, shuffled with seed 1729, batches of 16, prefetch 2,
three rounds of two epochs and the same loopback server settings. Invoke
with `--files 64 --min-kib 4 --max-kib 64 --batch-size 16 --batch-api cat
--rounds 3 --epochs 2` and either `--workers 0` or `--workers 2`. Values
are samples/s for first and repeat epochs. Worker startup and first access
can dominate a short job. This small exploratory check is excluded from
the paired decision thresholds.

| Spawned workers | Kernel | Candidate scalar | Candidate cat |
|---|---|---|---|
| 0 | 759 / 1,510 | 617 / 696 | 4,189 / 4,461 |
| 2 | 455 / 2,728 | 451 / 1,441 | 745 / 6,894 |

## Loopback

### small

Candidate / release paired latency ratio 0.957 (95% interval 0.849–1.059).

| Client | p50 ms | p95 ms | p99 ms | jobs/s | CPU ms | RSS MiB | RPC/file | Setup + first ms |
|---|---|---|---|---|---|---|---|---|
| kernel | 11.725 | 16.232 | inconclusive | 85.3 | 1.544 | 79.1 | 2.00 | 15.417 |
| local | 12.077 | 16.455 | inconclusive | 82.8 | 1.791 | 79.1 | 2.00 | 10.737 |
| release | 2.625 | 3.564 | inconclusive | 381.0 | 1.123 | 85.8 | 0.25 | 15.639 |
| candidate | 2.558 | 3.940 | inconclusive | 391.0 | 0.984 | 84.7 | 0.25 | 11.579 |

### write

Candidate / release paired latency ratio 1.039 (95% interval 0.965–1.125).

| Client | p50 ms | p95 ms | p99 ms | jobs/s | CPU ms | RSS MiB | RPC/file | Setup + first ms |
|---|---|---|---|---|---|---|---|---|
| kernel | 26.970 | 35.403 | inconclusive | 37.1 | 7.542 | 79.1 | 4.00 | 20.842 |
| local | 25.677 | 30.999 | inconclusive | 38.9 | 6.403 | 79.2 | 4.00 | 22.701 |
| release | 1.046 | 1.483 | inconclusive | 955.7 | 0.398 | 85.8 | 0.06 | 10.116 |
| candidate | 1.110 | 1.841 | inconclusive | 901.0 | 0.407 | 84.7 | 0.06 | 7.270 |

### stream

Candidate / release paired latency ratio 0.857 (95% interval 0.754–0.989).

| Client | p50 ms | p95 ms | p99 ms | jobs/s | CPU ms | RSS MiB | RPC/file | Setup + first ms |
|---|---|---|---|---|---|---|---|---|
| kernel | 1.102 | 1.495 | inconclusive | 907.7 | 0.441 | 81.1 | 2.00 | 1.786 |
| local | 1.144 | 1.930 | inconclusive | 874.0 | 0.505 | 81.1 | 2.00 | 0.980 |
| release | 2.209 | 3.526 | inconclusive | 452.7 | 1.187 | 91.1 | 3.00 | 11.693 |
| candidate | 1.854 | 2.570 | inconclusive | 539.5 | 1.075 | 90.0 | 3.00 | 8.656 |

### ranges

Candidate / release paired latency ratio 0.997 (95% interval 0.930–1.225).

| Client | p50 ms | p95 ms | p99 ms | jobs/s | CPU ms | RSS MiB | RPC/file | Setup + first ms |
|---|---|---|---|---|---|---|---|---|
| kernel | 1.069 | 4.048 | inconclusive | 935.4 | 0.395 | 81.4 | 2.00 | 1.498 |
| local | 1.065 | 1.629 | inconclusive | 938.7 | 0.470 | 81.3 | 2.00 | 1.101 |
| release | 2.064 | 3.118 | inconclusive | 484.5 | 0.969 | 91.1 | 6.00 | 11.251 |
| candidate | 2.161 | 3.274 | inconclusive | 462.8 | 1.015 | 90.0 | 6.00 | 7.914 |

### list

Candidate / release paired latency ratio 0.957 (95% interval 0.851–1.112).

| Client | p50 ms | p95 ms | p99 ms | jobs/s | CPU ms | RSS MiB | RPC/file | Setup + first ms |
|---|---|---|---|---|---|---|---|---|
| kernel | 4.945 | 7.719 | inconclusive | 202.2 | 1.958 | 81.5 | 0.62 | 7.077 |
| local | 2.189 | 4.989 | inconclusive | 456.8 | 0.924 | 81.5 | 0.31 | 1.577 |
| release | 2.270 | 3.692 | inconclusive | 440.5 | 1.083 | 91.1 | 0.31 | 12.736 |
| candidate | 2.386 | 3.386 | inconclusive | 419.1 | 1.140 | 90.1 | 0.31 | 9.394 |

### parquet

Candidate / release paired latency ratio 0.910 (95% interval 0.842–1.081).

| Client | p50 ms | p95 ms | p99 ms | jobs/s | CPU ms | RSS MiB | RPC/file | Setup + first ms |
|---|---|---|---|---|---|---|---|---|
| kernel | 1.657 | 2.909 | inconclusive | 603.6 | 0.900 | 135.3 | 2.00 | 159.273 |
| local | 1.820 | 2.465 | inconclusive | 549.6 | 0.991 | 135.3 | 2.00 | 134.010 |
| release | 2.396 | 3.560 | inconclusive | 417.4 | 1.663 | 147.3 | 3.00 | 136.263 |
| candidate | 2.399 | 3.464 | inconclusive | 416.9 | 1.557 | 142.5 | 3.00 | 143.074 |

### training

Candidate / release paired latency ratio 1.120 (95% interval 1.009–1.351).

| Client | p50 ms | p95 ms | p99 ms | jobs/s | CPU ms | RSS MiB | RPC/file | Setup + first ms |
|---|---|---|---|---|---|---|---|---|
| kernel | 11.452 | 13.655 | inconclusive | 87.3 | 1.492 | 135.3 | 2.00 | 18.024 |
| local | 11.283 | 15.976 | inconclusive | 88.6 | 1.798 | 135.3 | 2.00 | 12.532 |
| release | 3.586 | 5.799 | inconclusive | 278.9 | 1.628 | 152.1 | 0.50 | 13.684 |
| candidate | 4.042 | 6.663 | inconclusive | 247.4 | 1.653 | 147.2 | 0.50 | 11.345 |

### mixed

Candidate / release paired latency ratio 0.963 (95% interval 0.828–1.078).

| Client | p50 ms | p95 ms | p99 ms | jobs/s | CPU ms | RSS MiB | RPC/file | Setup + first ms |
|---|---|---|---|---|---|---|---|---|
| kernel | 12.063 | 19.782 | inconclusive | 82.9 | 2.555 | 141.2 | 2.00 | 16.449 |
| local | 12.183 | 20.032 | inconclusive | 82.1 | 2.772 | 141.0 | 2.00 | 15.054 |
| release | 3.730 | 7.088 | inconclusive | 268.1 | 2.858 | 157.4 | 0.41 | 12.611 |
| candidate | 3.630 | 8.658 | inconclusive | 275.5 | 2.757 | 156.5 | 0.41 | 10.387 |

## Added delay

### small

Candidate / release paired latency ratio 0.994 (95% interval 0.944–1.050).

| Client | p50 ms | p95 ms | p99 ms | jobs/s | CPU ms | RSS MiB | RPC/file | Setup + first ms |
|---|---|---|---|---|---|---|---|---|
| kernel | 46.953 | 63.534 | inconclusive | 21.3 | 2.055 | 81.2 | 2.00 | 74.624 |
| local | 49.434 | 56.775 | inconclusive | 20.2 | 2.438 | 81.7 | 2.00 | 48.484 |
| release | 7.156 | 10.940 | inconclusive | 139.8 | 0.860 | 96.6 | 0.25 | 36.267 |
| candidate | 7.126 | 12.361 | inconclusive | 140.3 | 0.889 | 96.9 | 0.25 | 33.624 |

### write

Candidate / release paired latency ratio 1.054 (95% interval 0.973–1.175).

| Client | p50 ms | p95 ms | p99 ms | jobs/s | CPU ms | RSS MiB | RPC/file | Setup + first ms |
|---|---|---|---|---|---|---|---|---|
| kernel | 103.953 | 124.310 | inconclusive | 9.6 | 3.875 | 81.2 | 4.00 | 85.031 |
| local | 106.136 | 158.302 | inconclusive | 9.4 | 6.451 | 81.6 | 4.00 | 114.853 |
| release | 2.497 | 3.507 | inconclusive | 400.5 | 0.406 | 96.6 | 0.06 | 27.003 |
| candidate | 2.552 | 5.073 | inconclusive | 391.9 | 0.433 | 96.9 | 0.06 | 31.247 |

### stream

Candidate / release paired latency ratio 0.985 (95% interval 0.902–1.042).

| Client | p50 ms | p95 ms | p99 ms | jobs/s | CPU ms | RSS MiB | RPC/file | Setup + first ms |
|---|---|---|---|---|---|---|---|---|
| kernel | 3.309 | 4.308 | inconclusive | 302.2 | 0.429 | 83.2 | 2.00 | 11.784 |
| local | 3.495 | 4.390 | inconclusive | 286.1 | 0.563 | 83.7 | 2.00 | 4.537 |
| release | 5.534 | 7.508 | inconclusive | 180.7 | 1.203 | 96.6 | 3.00 | 34.213 |
| candidate | 5.451 | 7.837 | inconclusive | 183.5 | 1.139 | 96.9 | 3.00 | 39.053 |

### ranges

Candidate / release paired latency ratio 0.973 (95% interval 0.956–1.034).

| Client | p50 ms | p95 ms | p99 ms | jobs/s | CPU ms | RSS MiB | RPC/file | Setup + first ms |
|---|---|---|---|---|---|---|---|---|
| kernel | 3.327 | 6.711 | inconclusive | 300.6 | 0.440 | 83.1 | 2.00 | 3.501 |
| local | 3.509 | 5.840 | inconclusive | 285.0 | 0.591 | 83.6 | 2.00 | 3.441 |
| release | 8.692 | 11.442 | inconclusive | 115.0 | 0.987 | 96.6 | 6.00 | 30.271 |
| candidate | 8.479 | 12.137 | inconclusive | 117.9 | 1.007 | 96.9 | 6.00 | 35.130 |

### list

Candidate / release paired latency ratio 0.968 (95% interval 0.931–1.022).

| Client | p50 ms | p95 ms | p99 ms | jobs/s | CPU ms | RSS MiB | RPC/file | Setup + first ms |
|---|---|---|---|---|---|---|---|---|
| kernel | 15.085 | 28.360 | inconclusive | 66.3 | 1.341 | 83.1 | 0.62 | 35.918 |
| local | 7.474 | 27.557 | inconclusive | 133.8 | 0.920 | 83.6 | 0.31 | 8.850 |
| release | 7.977 | 10.940 | inconclusive | 125.4 | 1.203 | 96.6 | 0.31 | 29.824 |
| candidate | 7.997 | 9.456 | inconclusive | 125.0 | 1.243 | 96.9 | 0.31 | 34.270 |

### parquet

Candidate / release paired latency ratio 1.007 (95% interval 0.936–1.077).

| Client | p50 ms | p95 ms | p99 ms | jobs/s | CPU ms | RSS MiB | RPC/file | Setup + first ms |
|---|---|---|---|---|---|---|---|---|
| kernel | 4.052 | 4.665 | inconclusive | 246.8 | 0.958 | 143.7 | 2.00 | 160.060 |
| local | 4.233 | 5.125 | inconclusive | 236.3 | 1.168 | 145.4 | 2.00 | 147.926 |
| release | 5.879 | 7.791 | inconclusive | 170.1 | 1.666 | 149.4 | 3.00 | 173.416 |
| candidate | 5.899 | 7.173 | inconclusive | 169.5 | 1.703 | 146.8 | 3.00 | 214.815 |

### training

Candidate / release paired latency ratio 0.993 (95% interval 0.959–1.024).

| Client | p50 ms | p95 ms | p99 ms | jobs/s | CPU ms | RSS MiB | RPC/file | Setup + first ms |
|---|---|---|---|---|---|---|---|---|
| kernel | 56.079 | 65.027 | inconclusive | 17.8 | 2.908 | 143.7 | 2.00 | 73.366 |
| local | 56.281 | 63.804 | inconclusive | 17.8 | 2.993 | 145.4 | 2.00 | 49.122 |
| release | 15.037 | 16.558 | inconclusive | 66.5 | 2.299 | 150.6 | 0.50 | 36.423 |
| candidate | 14.907 | 17.460 | inconclusive | 67.1 | 2.076 | 149.8 | 0.50 | 41.822 |

### mixed

Candidate / release paired latency ratio 0.988 (95% interval 0.959–1.033).

| Client | p50 ms | p95 ms | p99 ms | jobs/s | CPU ms | RSS MiB | RPC/file | Setup + first ms |
|---|---|---|---|---|---|---|---|---|
| kernel | 49.143 | 54.129 | inconclusive | 20.3 | 3.337 | 145.7 | 2.00 | 56.542 |
| local | 49.865 | 68.951 | inconclusive | 20.1 | 3.541 | 145.7 | 2.00 | 48.955 |
| release | 7.873 | 8.748 | inconclusive | 127.0 | 2.538 | 157.1 | 0.41 | 30.021 |
| candidate | 7.729 | 8.845 | inconclusive | 129.4 | 2.421 | 156.3 | 0.41 | 36.325 |

## Regression check

The first loopback training result crossed the 10% investigation threshold
during concurrent CI. After CI ended, two fresh private server and mount
runs repeated all eight jobs with the same wheels and parameters. Each
included 30 measured pairs. The slowdown did not reproduce. The host is
shared, so a dedicated pilot-host check is still required.

| Candidate / release paired p50 ratio | Repeat 1 | Repeat 2 |
|---|---|---|
| Small reads | 1.012 | 0.981 |
| Writes | 0.946 | 0.986 |
| Sequential | 0.968 | 1.015 |
| Ranges | 0.970 | 1.029 |
| Traversal | 0.994 | 0.992 |
| Parquet | 0.976 | 0.963 |
| Training | 1.016 | 0.996 |
| Mixed | 0.949 | 0.999 |

Training intervals were 0.982–1.036 and 0.958–1.021. Neither excludes parity.
Keep the workload blocked until the owner approves representative results.
