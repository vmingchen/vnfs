# uutils `du` on vnfs 0.0.43

Measured December 6, 2026, with the
[published Coreutils port at `4221ae9d`](https://github.com/vfsi/vfsi-port-coreutils/commit/4221ae9d5fde840a62b74b3a553d66ec4e59b7eb).
Both modes used the same release binary and `du -B1 tree`. The port sends
`du -a` through the kernel walker, so the invocation from the
[frozen vnfs 0.0.27 benchmark](du-benchmark.md) would bypass VFSI today.

| Tree | Added RTT | Measured RTT | Kernel median | VFSI median | Speedup | Wire RPCs, kernel / VFSI |
|---|---:|---:|---:|---:|---:|---:|
| Branched | 0 ms | 0.072 ms | 986.951 ms | 62.908 ms | 15.69× | 4,667 / 81 |
| Branched | 1 ms | 1.150 ms | 5,747.221 ms | 157.424 ms | 36.51× | 4,668 / 81 |
| Flat | 0 ms | 0.057 ms | 4.581 ms | 9.217 ms | 0.50× | 5 / 14 |
| Flat | 1 ms | 1.060 ms | 9.943 ms | 22.094 ms | 0.45× | 5 / 14 |
| Narrow | 0 ms | 0.010 ms | 7.284 ms | 8.235 ms | 0.88× | 29 / 22 |
| Narrow | 1 ms | 1.110 ms | 36.981 ms | 32.114 ms | 1.15× | 29 / 22 |

The branched tree has 1,555 directories and 12,440 regular files, with six
children per non-leaf directory, four levels below the root, and eight
128-byte files per directory. The flat case has one directory and 128 files.
The narrow case has nine directories in a chain and nine files.

## What the counters show

On the branched tree, one capture shows **1,555 READDIR operations**, with
67 child-listing compounds carrying 1,554 descendant listings. The
24-child cohort policy is already close to full packing for this fixture.
None of the six VFSI captures on that tree contained an NFS error reply.
The batched path also retains parent-relative cursors, which avoid resolving
each directory from the export root.

The flat tree fits in one VFSI listing compound. Session setup and teardown,
mount discovery, and metadata requests still contribute to the total, leaving
the kernel path faster. The narrow tree offers little sibling work at each
depth. Reducing fixed session and metadata costs is a better target for flat
trees than enlarging sibling batches. The measurements cover one server and
three tree shapes.

## Method and evidence

The lab used NFSv4.2 AUTH_SYS with Ganesha 15.3 on a shared 4-vCPU ARM64 Linux
VM. Each trial used a fresh private client mount and a warm server. The
controlled runs added 500 μs in each direction over a private veth. Timings
include process and application connection setup and exclude mount creation,
server warming, and capture overhead.

Medians use seven capture-free pairs per shape and latency, with alternating
order. Wire RPC counts come from separate captures, three pairs per latency
for the branched tree and one for each smaller shape. All 116 invocations
matched sorted output within their fixture and passed the post-order check. Every VFSI invocation
reported positive RPC telemetry. Captures had matching requests and replies,
zero drops, and zero repeated XIDs. One delayed kernel capture on the
branched tree counted 4,691 RPCs, with 4,668 in each of the other two.

Build the pinned port with `cargo build --release --locked -p uu_du --features vnfs`.
Run the binary from the parent of the fixture’s `tree` directory with
`VNFS_IMPL=off du -B1 tree` and `VNFS_IMPL=nfs VNFS_STATS=1 du -B1 tree`.
Both modes should report one line per directory. Use the
[benchmark harness](../benchmarks/du/README.md) for the fixture geometry,
isolated latency setup, and wire accounting.

[Per-trial timings, RPC counts, and hashes](benchmarks/du-0.0.43-2026-12-06/samples.tsv)
are recorded here. The VM release records under
`~/Documents/vfsi-artifacts/du-vnfs-0.0.43-20261206T205524Z/` contain the
pinned lock, directory-only runner patch, calibration, raw outputs, original
packet captures, and verification log. The binary SHA-256 is
`2f0a61b2b06ab86568fc6b9f8286dab0da0b3c3d62154fb760b7b65c0478f3dd`.
