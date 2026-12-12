# Verified read plans for NFSv4

Status: design proposal

## Decision

Start with **standard NFSv4 READ compounds**. Benchmark multiple READs in one
compound and multiple compounds in flight, independently and together. Keep
ordinary NFS as the path for known offsets unless the measurements justify
an optional parallel group. Develop the **verified footer plan** separately.
It addresses data-dependent reads and can use ordinary NFS for subsequent
column reads, whether or not a parallel group extension exists.
Use the measured end-to-end multi-READ pipeline as the standard comparison
and isolate footer acquisition before attributing any gain to pushdown.

In the existing nfs4fs four-file Parquet scan, grouped open with captured EOF
and compound attributes used 22 RPCs, including 20 that carried read data.
That motivates reducing the data round trips independently of path resolution
and the open or close phases.
[Parquet benchmark](../adapters/nfs4fs/benchmarks/README.md)

## Phase 1 — Standard READ compounds

Given opened filehandles and stateids, vNFS can send
*SEQUENCE → PUTFH → READ → READ* for one file and add *PUTFH* when the selected
file changes. The server evaluates operations in order and stops at the first
failing operation. Keep the successful prefix, report the failing input, and
resubmit only the known unattempted suffix when appropriate. A lost reply
requires separate session recovery and does not establish which inputs ran.
Keep these distinctions in the existing vector result model.
[RFC 8881 §2.3](https://www.rfc-editor.org/rfc/rfc8881.html#section-2.3) ·
[Vector results](RUST_API.md#durability-and-failure-rules)

Pipelining sends independent compounds concurrently under a bounded
in-flight budget. A full session implementation can use multiple forechannel
slots. A prototype can use independently opened sessions, as long as it
measures that choice explicitly and keeps descriptors bound to their
owning sessions. Benchmark a single READ per compound and bounded multi-READ
compounds, with one and several requests in flight. Respect negotiated
operation and response sizes. The Linux kernel NFS server used in earlier
runs needed the existing one-READ compatibility guard after a data-parity
failure. Use a server that passes multi-READ parity for the comparison.
[RFC 8881 §2.10](https://www.rfc-editor.org/rfc/rfc8881.html#section-2.10)

## Optional — Parallel read groups

Revisit a protocol extension only if the best standard path leaves a
measurable problem that a group can solve, such as extra round trips after
one independent read fails or insufficient server-side concurrency at a fixed
in-flight byte budget. Do not add a separate *READ_RANGES* operation as a
prerequisite for read plans.

If justified, define one optional group operation inside NFSv4.2 *COMPOUND*.
An initial group contains bounded independent lanes, each with its own
*PUTFH* and positional READs on explicitly opened state. Each lane carries
its own current filehandle and authorization context under the request's
authenticated principal. Preserve order and stop on failure within a lane.
The server may run eligible lanes concurrently and returns one result per
lane in input order, with each lane's successful prefix, failing result,
and any unattempted suffix. Invalid structure or excessive aggregate cost
rejects the group before dispatch. The enclosing compound retains its
normal ordering and error semantics. Start with read-only lanes.

Put any new flags inside the group's arguments. The standard *COMPOUND*
header carries a tag, minor version, and operation array. It has no request
flags word, and *SEQUENCE* has a cache-reply boolean rather than a general
flags word. RFC 8178 allows extending an existing flags word and adding
optional operations to the latest extensible minor version. It does not
provide a way to append a flags word to the existing compound header under
the same wire format. Negotiate support explicitly before sending the group.
The baseline remains standard reads when the group is unavailable.
[RFC 8178 §§4.2 and 6](https://www.rfc-editor.org/rfc/rfc8178.html#section-4.2) ·
[RFC 8881 COMPOUND and SEQUENCE](https://www.rfc-editor.org/rfc/rfc8881.html#section-16.2) ·
[NFSv4.2 extension precedent](https://www.rfc-editor.org/rfc/rfc8276.html)

A group must preserve baseline authorization, range and reply bounds, and
per-lane failure attribution. The initial design can allow scheduling-policy
hints while defining independent lane completion as part of the operation.
Keep coalescing a separately measured policy, with any read across gaps
charged against the read budget. Account for the fact that the group adds a
server-side scheduler and still needs a reply bounded by session limits.

## Separate proposal — Verified storage language

*EXEC_READ_PLAN* is a proposed optional operation independent of parallel
read groups. It sends a versioned, bounded program and one or more independent
invocations. Each invocation binds typed arguments and a file table, runs with
its own scratch storage, and produces one success or failure slot in request
order. The same program can fetch the footer for several files in one
operation. Each invocation retains its own validated references and budget.
Batch limits cap aggregate cost in addition to per-invocation limits.

Negotiate the operation and language version explicitly. Use the standard
NFS checks to admit each file reference, binding credentials, export,
filehandle, and read-capable stateid to the pinned object. Validate array
lengths before allocating and bound the complete encoded reply by the
session limits. The initial design requests cacheable replies and splits
invocation batches to fit the negotiated cached-response cap. Return a
session replay result when available. If replay is unavailable, a retry
is a new read and needs a stable input view for consistency.
[RFC 8881 §2.10.6](https://www.rfc-editor.org/rfc/rfc8881.html#section-2.10.6)

Use a typed register language with unsigned integers, booleans, byte slices,
and opaque *ReadRef* values referencing admitted file-table entries. Registers
carry values or read references with a fixed type. The instruction set starts
with the following operations.

| Family | Meaning |
| --- | --- |
| Constants and checked arithmetic | Construct offsets and lengths with checked addition and subtraction. |
| Comparison and forward branches | Guard bounds, select one of two forward paths, or reject a format. |
| Size and exact read | Obtain the size of a pinned input view and read an explicitly bounded range. A short read fails the exact-read instruction. |
| Byte inspection | Compare a bounded slice with a literal and decode a little-endian 32-bit integer after a bounds check. |
| Return | Return a bounded byte slice, optionally with its offset, or a defined error. |

The encoding accepts forward branch targets at instruction boundaries. Version
one has finite instruction and register counts, no loops or calls, and a closed
set of storage helpers. Read references can originate only from the validated
operand table. Bytes and integers cannot be converted to read references.
The runtime charges each read and output, and allocates within a reservation
made before execution. The first implementation interprets the bytecode and
verifies it on admission. A future verifier cache can reuse the static check
by exact program and language version. Every invocation still undergoes
current authority and resource admission.

### Parquet footer plan

For a stable plaintext Parquet fixture, obtain the size of the pinned file.
Require space for the leading magic and the eight-byte trailer, read that
trailer, and check the final magic *PAR1*. Decode the little-endian metadata
length. Require a positive length within both the configured footer cap and the
remaining file bytes after the header and trailer. Read the footer exactly and
return its original offset and bytes.

```text
size = FILE_SIZE(file)
require size >= 12
trailer_offset = size - 8
trailer = READ_EXACT(file, trailer_offset, 8)
require trailer[4..8] == "PAR1"
length = U32_LE(trailer, 0)
require 0 < length <= footer_cap
require length <= trailer_offset - 4
footer_offset = trailer_offset - length
return (footer_offset, READ_EXACT(file, footer_offset, length))
```

The snippet describes a bounded metadata fetch. Arrow still validates the
format, decodes the Thrift metadata, plans column ranges, and decodes the
batches. The benchmark fixes the fixture contents for the duration of each
scan. Production uses a server-provided stable view where available or an
explicit immutable-input contract with ordinary NFS consistency guarantees.
A filehandle pins object identity. Snapshot consistency requires a separate
filesystem guarantee. Unsupported footer formats use the ordinary reader.
[Parquet file format](https://parquet.apache.org/docs/file-format/) ·
[Parquet encryption](https://parquet.apache.org/docs/file-format/data-pages/encryption/)

### What to borrow from BPF-oF

BPF-oF executes a chain of dependent reads at the NVMe-oF target. Its B-tree
example derives the next file offset from the previous read. The client
declares the files up front, and the target carries intermediate state in
scratch space and returns the final result. Parquet has a shorter dependency.
The trailer gives the length required to locate the footer.
[BPF-oF §4.2, Fig. 3](https://arxiv.org/pdf/2312.06808#page=5)

| BPF-oF mechanism | Verified NFS footer plan |
| --- | --- |
| Resolve dependent offsets next to storage | Read the trailer, validate the length, and fetch the footer within one invocation. Keep the trailer in bounded scratch space and return the offset and exact footer bytes. |
| Declare possible files before dispatch | Bind one already-open file per footer invocation. The server admits and retains its file reference under the caller's NFS credentials and stateid. An independent invocation handles each additional file. |
| Split the query around local caching and remote I/O | Reuse client metadata when it is valid under the same file-view rules. On a miss, push down only footer acquisition. Keep Arrow metadata decoding, projection, and column planning on the client. Use ordinary pipelined multi-READ for the resulting known column ranges. |

BPF-oF runs eBPF at NVMe read completion and replicates versioned
file-to-block mappings because the NVMe-oF host owns the filesystem. The
NFS server already owns that mapping. The proposed userspace interpreter
reads at file offsets through the server's ordinary NFS authorization and
filesystem helpers. It needs no client-supplied block addresses, extent
synchronization, kernel hook, or JIT. Forward-only control flow and explicit
read, scratch, and reply budgets are part of this design's proof. BPF-oF's
mapping-version checks address extent remapping. For NFS, a pinned reference
preserves identity, while a stable view or immutable input is what lets the
client use the footer to read matching column data.
[BPF-oF §§4.2.1 and 4.3](https://arxiv.org/pdf/2312.06808#page=6) ·
[BPF-oF §5.2.1](https://arxiv.org/pdf/2312.06808#page=8)

## Verifier and proof obligations

Specify a reference interpreter and the trusted read helper's contract before
choosing a proof toolchain. The central theorem is that every accepted program,
for every valid invocation and every possible helper result, either returns a
well-typed result or terminates with a defined error while respecting the
following invariants. Proof obligations cover error exits as well as
successful execution.

| Property | Required invariant |
| --- | --- |
| Type and memory safety | Every reachable instruction uses initialized registers of the declared type. Every slice access and numeric conversion is checked. Replies contain only initialized bytes. |
| Authority | Every storage effect is a read through a validated *ReadRef*. A plan cannot forge a reference or resolve a replacement path. The helper enforces normal NFS authorization and state validity, including invalidation or revocation. |
| Integrity | The instruction set preserves stored contents and namespace. Incidental access-time effects follow the backing filesystem's read policy. |
| Termination | Every branch moves forward. An invocation eventually returns an outcome after a finite number of interpreter steps, assuming helpers complete or reach their cancellation boundary. |
| Resource bounds | A verifier pass derives worst-case instruction, helper-call, memory, and output bounds over all paths. Use checked aggregate accounting for all invocations. Dynamic checks debit reserves before each data-dependent read, allocation, or returned slice. |

A verifier can propagate types and integer intervals through the acyclic
control-flow graph. At joins, merge facts conservatively. Runtime guards
refine data-derived lengths and cap operations the verifier cannot bound
tightly from constants alone. Independently define a small-step semantics and
prove that one accepted step preserves the invariants and decreases the
remaining instruction budget. For the storage effects, prove against a helper
model and test that the implementation refines that model.

The trusted base includes the XDR decoder, verifier, interpreter, authenticated
NFS state and permission checks, and the server filesystem helpers. Keep the
prototype workers isolated from format parsers and unrelated privileges. Runtime
admission enforces per-principal and server-wide quotas and bounds queued and
in-flight work. A deadline can stop new submissions and return a timeout.
Keep any uncancellable I/O charged until completion and retain or release its
file reference accordingly. Instruction termination is distinct from storage
latency, and timing or cache side channels are outside this proof.

Exercise the implementation with verifier/interpreter conformance tests,
decoder fuzzing, and deterministic authorization and resource-failure tests.
Include invalid stateids, cross-export references, rename and replacement,
revocation, truncated data, overflowing offsets, branch joins, over-budget
requests, short reads, and lost or uncached replies. Standard conformance
tests should check bounded slot count and known/unattempted results after
deadline or partial failure.

## Parquet benchmark plan

Use [selective_parquet.py](../adapters/nfs4fs/benchmarks/selective_parquet.py)
to generate identical fixtures and collect an exact trace of the PyArrow
reads. Keep the existing kernel mount and nfs4fs cases as end-to-end
references. Separate transport replay from full Arrow scan measurements.

| Case | What it isolates |
| --- | --- |
| Known-range transport replay | Replay identical ranges in a 2 × 2 comparison of one READ versus multiple READs per compound and one versus multiple outstanding compounds. Keep session setup and opens outside replay timing. |
| Optional group, if warranted | Compare against the best standard replay at the same byte and concurrency limits. Include an independent-range failure case to measure the extra recovery work avoided. |
| Independent footer experiment | Change only how the existing pipelined scan acquires footers. Compare the current PyArrow reader, exact client-side reads, a bounded tail read, and the verified plan. |

For every replay, check the exact bytes at their original offsets and feed
them to Arrow to verify table equality, including schema, values, nulls, and
order. Capture wire RPCs and reconcile them with native counts. Record
elapsed replay time, requested and returned bytes, batching policy, and
cache conditions. Run a warm-up and balanced repetitions at loopback RTT
and at a controlled added RTT.

For an end-to-end comparison, time open, footer acquisition, range retrieval,
Arrow batch delivery, and close. Report rows/s, time to first record batch,
wire RPCs, and bytes fetched. Where possible, record server I/O bytes,
client/server CPU, peak scratch bytes, and verifier time separately. Use the
four-file projection and its full-scan control, then add a many-shard case.

### Footer pushdown against pipelined multi-READ

Run a footer-only test and an end-to-end scan on the same extension-capable
server build. Use the benchmark's current four-worker pipeline as the
reference. In the controlled cases below, hold the descriptor/size path,
worker and outstanding-byte limits, column compounds, and decode order
fixed. Begin with one invocation per file request and the same number of
outstanding requests as the standard cases. Measure multi-file invocation
packing separately so it cannot account for the initial pushdown delta.

| Footer acquisition | How to run it |
| --- | --- |
| Existing PyArrow path | Keep the current `pq.read_metadata` over the open NFS stream. Record its actual tail read sizes and whether each file needs a second request. |
| Exact standard reads | Pipeline trailer READs across open files, then issue each exact footer READ as soon as its trailer arrives. Derive offsets and validate lengths on the client. This exposes the dependent round trip without speculative extra bytes. |
| Tuned standard tail | Pipeline bounded first tail READs across files and fetch only any missing footer prefix. Choose the tail size on a separate calibration trace and freeze it for the comparison. Keep the same metadata cap and outstanding-byte budget as the plan. |
| Verified footer | Send one `EXEC_READ_PLAN` per file, then pass the returned footer to the same Arrow decoder and use the same standard column pipeline. Time first-use verification and warm reuse separately if a verifier cache is present. |

For the controlled cases, feed the exact metadata bytes to the same Arrow
decoder in a synthetic plaintext Parquet stream with a leading magic and a
reconstructed trailer. The column planner still reads offsets from the
metadata and uses those offsets against the original file. Check the footer
offset and bytes against the fixture, then check column ranges, schema, and
rows outside the timed interval. Include footers
below, near, and above the frozen tail size while keeping them within the
plan cap. Cover the four-file selective and full scans and a many-shard
scan. Measure native and added RTT with counterbalanced repetitions. Run
uncached-client trials and a separate warm metadata-cache case using
identical validity rules. Record the server cache conditions.

Time footer availability from the open descriptor to metadata bytes and
to decoded metadata. Also report end-to-end rows/s, first-batch and scan
latency, and client and server CPU. Report median and tail latency with
sample counts. Count wire RPCs by phase and logical READs inside each
compound. Extend capture accounting to include plan payload as file bytes,
track total protocol bytes separately, and reconcile the capture with
client counters. Record server bytes read, verification time, and scratch
high-water mark. Measure unsupported-operation and over-cap fallback
separately, and verify that fallback returns the same rows on supported
files. Include malformed and short-read fixtures as correctness tests.

For a footer that fits in the first tail read, both standard and verified
paths may use one footer RPC. The plan can still avoid speculative bytes,
with interpreter cost on the other side of that tradeoff. For a footer
that misses the tail window, the hypothesis is one fewer serial footer
round trip on that file's critical path. Parallel files can hide part of
that saving. Judge the extension against the faster correct standard path
for each workload. Require a repeatable end-to-end gain on the target
workload with parity and bounded server cost before pursuing deployment.

### Initial standard-READ replay

On the existing VM's storage, an isolated NFS-Ganesha 15.3 server passed
multi-READ parity. The replay used NFSv4.2, the four-file Parquet fixture,
one warm-up and eight measured repetitions per case, and either one or four
independently opened sessions. Multi-READ packed up to eight ranges and
512 KiB of requested bytes per compound. Loopback ping averaged 0.058 ms
at baseline and 1.123 ms with network delay added.

| Standard path | Selective RPCs | Selective median ms, native / added | Full RPCs | Full median ms, native / added |
| --- | ---: | ---: | ---: | ---: |
| One READ, serial | 20 | 4.99 / 25.13 | 100 | 31.47 / 132.15 |
| Multi-READ, serial | 3 | 0.99 / 3.99 | 32 | 15.86 / 45.25 |
| One READ, pipelined | 20 | 1.57 / 7.01 | 100 | 8.51 / 35.93 |
| Multi-READ, pipelined | 3 | 0.64 / 1.69 | 32 | 5.56 / 13.70 |

All 128 measured replays passed exact bytes and decoded row checks. Each
selective replay returned 363,839 bytes across 20 ranges and reproduced
32,768 rows. Each full replay returned 9,064,038 bytes across 100 ranges
and reproduced 131,072 rows. Packet capture matched the native RPC counters
for every replay, with zero reported drops. These are transport replay
times. Session setup, open and close, and Arrow decoding and validation
were outside timing. The strongest standard path was pipelined multi-READ.
Use it as the comparison if a group prototype is warranted. The VM records
under *~/Documents/vfsi-artifacts/nfs-standard-read-20261206T131338-0500/*
include raw samples, decoded packet counts, the replay and verification
scripts, and build and fixture provenance.

### Measured end-to-end standard baseline

The Parquet benchmark ran nine measured scans per case, selection, and RTT
with preconnected sessions. The pipeline used four workers on NFS-Ganesha
15.3 at 0.049 ms native and 1.329 ms added RTT. It passed exact row parity
with the kernel and grouped nfs4fs cases in all 108 scans, and packet
counts matched client counters. The following medians are for the standard
pipeline, with throughput and first batch shown as native / added RTT.

| Scan | Million rows/s | First batch (ms) | Wire file bytes | Wire RPCs |
| --- | ---: | ---: | ---: | ---: |
| Selective | 10.91 / 4.53 | 2.40 / 6.62 | 363,839 | 16 |
| Full | 12.31 / 5.95 | 7.18 / 18.00 | 9,064,038 | 44 |

The pipeline fetches all selected ranges for a file before delivering its
first batch. The grouped nfs4fs path delivered its first full-scan batch
in 2.76 / 7.57 ms while sustaining 3.32 / 0.91 million rows/s. Keep the
pipeline's fetch and delivery policy fixed in the initial comparison to
isolate footer savings. The VM records under
*~/Documents/vfsi-artifacts/nfs-parquet-e2e-pipeline-20261206T132327-0500/*
include per-scan metrics, wire counts, and the benchmark sources. These
measurements cover standard reads. The verified plan still needs a
prototype and measurements.

## Implementation order

1. Use the completed transport and end-to-end measurements to anchor the
   pipelined standard path. Add exact and tuned-tail footer controls to the
   same harness before measuring a prototype.
2. Specify the verified footer language and reference semantics. Run the
   proof and conformance work, then compare the prototype against the
   strongest standard strategy before considering it for production.
3. Revisit an optional parallel group independently if the baseline exposes
   a material gap. Evaluate failure handling as well as successful reads.

The Linux verifier is a reference for checking a constrained instruction set.
XRP is a precedent for programmable storage reads near the device. This
proposal uses the NFS authorization boundary and a userspace interpreter.
[Linux eBPF verifier](https://docs.kernel.org/bpf/verifier.html) ·
[XRP](https://www.usenix.org/conference/osdi22/presentation/zhong)
