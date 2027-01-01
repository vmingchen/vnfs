# TRY_GROUP v1 for independent NFS reads

**Original design proposal.** The [implemented wire contract](NFS_EXTENSIONS.md#try_group-v1) uses a fixed whole-file recipe and compact prefix results. See the [benchmark results](../benchmarks/nfs-try-group/README.md).

Read a list of optional files through
`VfsiExt::vread_each`. Return bytes or an error at each original index.
Do no existence check before opening. Keep the current `vread` error
contract and leave other backends and the portable API unchanged.

[Standard COMPOUND evaluation](https://www.rfc-editor.org/rfc/rfc8881.html#section-2.3)
stops on a failed operation. A client can recover the unexecuted suffix,
but repeated misses can cost repeated round trips. The experiment moves
the failure boundary to one path. It gives no snapshot across paths,
rollback, parallel execution or guarantee that file contents stay constant.

## 1. Freeze the wire contract and baseline

First record the actual RPC trace for the current merged and phased paths
on the same test server. Add a golden case with three paths requested
and the middle one absent. The proposed trace, assuming all groups fit, is

```text
SEQUENCE
TRY_GROUP(PUTFH(root), OPEN("a"), READ(0,n), CLOSE_IF_DONE)
TRY_GROUP(PUTFH(root), OPEN("b"), READ(0,n), CLOSE_IF_DONE)
TRY_GROUP(PUTFH(root), OPEN("c"), READ(0,n), CLOSE_IF_DONE)

COMPOUND OK
  SEQUENCE OK
  TRY_GROUP OK  [OK, OK, OK("A", eof), OK]
  TRY_GROUP OK  [OK, NOENT]
  TRY_GROUP OK  [OK, OK, OK("C", eof), OK]
```

Follow [RENAME2](NFS_EXTENSIONS.md) for opt-in. Reserve **129 provisionally**
for explicitly paired NFSv4.2 peers only. This is a private extension to
[RFC 7862](https://www.rfc-editor.org/rfc/rfc7862.html), with collision risk.
Default clients never send it. Add server flag `--try-group` and client
builder `experimental_try_group(true)`. Require minor 2 and probe on connect
and reconnect with SEQUENCE plus a versioned empty group. Require an exact
magic/version echo and zero results. Disabled or older servers return
OP_ILLEGAL, unknown versions return NOTSUPP. Fail explicit opt-in on an
unconfirmed probe. Never probe arbitrary endpoints or resend an ambiguous
request through the ordinary path.

Proposed XDR sketch, with a dedicated nonrecursive step union in each
direction. Do not embed unrestricted nfs_argop4 or nfs_resop4 arrays.

```text
TRY_GROUP4args    { uint32_t version; try_arg4 steps<32>; }
TRY_GROUP4resok  { uint32_t version; try_res4 results<32>;
                   nfsstat4 cleanup; optional_open4 retained; }
TRY_GROUP4res    switch (nfsstat4 status) {
                   case NFS4_OK: TRY_GROUP4resok ok;
                   default: void;
                 }
```

Use 0x564e0101 for the v1 version word. Each step carries its tag, each
result echoes the tag and has an NFS status. Permit only the following
grammar, validating the entire group before execution.

* PUTFH with an explicit starting handle, then zero or more LOOKUP components.
* OPEN with final name and distinct temporary owner, fixed to read-only,
  no-create, deny-none, no delegation. Use ordinary export and share checks.
* READ with offset, bounded count and whole-file or range mode. Use the
  group's open stateid. Return counted bytes and EOF on success.
* CLOSE_IF_DONE is a private step. Close on EOF or completed range. Otherwise
  return a retained handle and stateid for ordinary descriptor continuation
  and eventual CLOSE. OPEN itself exports no usable stateid. An absent
  retained value is mandatory on probe, failure or completed read.

Execute in order with fresh current/saved filehandle and stateid context.
Discard that context on exit. Stop at the first failed step and return only
the executed prefix. A normal path error such as NOENT, ACCESS or ISDIR is
an inner error. Outer OK lets the next group run. After failed READ, release
the temporary open even though CLOSE_IF_DONE was skipped. Record cleanup
separately, preserving the primary failure. A failed close must be visible
and ownership must remain with server cleanup until released. Never close
another group's or an existing client's open, including hard-link aliases.

Malformed envelopes, invalid grammar, resource limits, session errors and
unrecoverable server faults follow ordinary outer failure rules. Preserve
completed groups and distinguish unexecuted suffixes from unknown outcomes.
Reject malformed XDR at decode. Never treat transport failure as NOENT.

## 2. Implement in dependency order

1. **Wire.** Document the final unions in NFS_EXTENSIONS.md. Extend
   `crates/nfsv41-sys/src/nfsv41.h`, refresh generated documentation bindings
   and add bounded encode, decode and free tests. Keep the standard XDR
   reference separate. Test truncated arrays, excessive counts, invalid
   tags, padding, unknown versions and golden request/reply bytes.
2. **Server.** Gate dispatch in `vnfs-test-server/src/main.rs` inside
   `sequence_compound`. Reuse `operations.rs` permission, lookup, open,
   read and release logic with a scoped owner guard. Do not recursively
   dispatch COMPOUND. Charge wrapper and steps against a work limit and
   count wrappers against the negotiated outer operation limit. Preflight
   aggregate request, maximum padded reply, retained handles, descriptor
   budget and cached reply size before opening anything. Reserve response
   storage before transferring ownership. Use the outer session slot,
   fingerprint and cached reply for replay. A duplicate must return identical
   bytes and retained state without a second open. Require cachethis for
   execution. Reject oversized requests before side effects.
3. **Client.** Follow `vfsi-core/src/api/extensions/reads.rs` through
   `vfsi-nfs/src/nfs/io.rs` to `client.rs::readv_path_compound`. Add an
   eligible path-read planner in `planner.rs` and encoding in `compound.rs`.
   Split on worst-case reply and replay limits even when misses are likely.
   Keep index maps, shared byte budgets and existing symlink handling.
   Preserve standard routing for descriptors, dependent cursors, unsupported
   shapes and phased mode. Validate tags, result counts, lengths, EOF and
   retained-state combinations. Continue short reads on the same open
   object, guard against zero progress and close on completion or cancellation.
   Reuse existing recovery and temporary-open cleanup. Never restart a
   confirmed partial read by pathname. If retained-state recovery cannot
   be made safe, ship bounded range reads only until it can.
4. **Qualification.** Add `vnfs-test-server/tests/try_group.rs` alongside
   rename2 and deterministic client fault tests. Exercise first, middle,
   last, consecutive and all misses, missing parents, duplicates, symlinks,
   empty files, denied access, short reads, byte limits and split boundaries.
   Pause after OPEN, rename the file and create a replacement. Assert every
   chunk comes from the original descriptor. Inject READ and CLOSE failures,
   drop a cached reply, replay it, expire a session and check open counts
   return to baseline. Assert exact RPC counts with a fixed planner budget.
   Verify disabled peers, minor 1, read-only exports and standard clients.

Run the focused server integration target with the real loopback fixture,
the affected vfsi-nfs planner and recovery tests with live fixtures enabled,
public vnfs read contracts, then `./scripts/test-rust.sh --fast`. Record
skips separately. Keep the experiment off by default pending review.

## 3. Benchmark the same application call

Add a release-mode harness under `benchmarks/nfs-try-group/` using one
server binary with support enabled. Compare the same ordered `vread_each`
call on two established sessions differing only in client opt-in. Include
the ordinary phased mode as a third control. Exclude setup and probing
from steady state and report their cost separately. No arm may pre-stat
the files. Validate every result against a seeded manifest outside timing.

| Variable | Values |
|---|---|
| Paths per call | 1, 8, 32, 128, 512 |
| Missing fraction | 0%, 1%, 10%, 50%, 90%, 100% with actual counts recorded |
| Placement | seeded random, leading cluster, trailing cluster, alternating at 50% |
| Present file size | 0, 4 KiB, 64 KiB, larger than one read chunk |
| RTT | measured loopback, 1, 10, 40 ms in isolated network namespaces |

Start with 128 sibling paths, 4 KiB, random placement, all miss rates
and loopback plus 10 ms. Sweep other factors one at a time. Fix session
limits, concurrency, cache policy, backing filesystem and server options.
Use warm data, disable client result caching, alternate arm order, warm up
each arm and collect at least 30 paired samples per case. Use at least
1,000 calls for reported p99. Report median paired speedup with a 95%
bootstrap interval, p50/p95/p99 batch latency, attempted paths/s, useful
bytes/s, CPU time, wire bytes, compounds/call, suffix retries and peak
open state. Count continuations and cleanup RPCs. Save seeds, raw samples,
versions and configuration under `~/Documents/vfsi-artifacts/`.

For one-chunk reads with capacity G and N paths, expect ceil(N/G) data
compounds regardless of miss position. Measure the actual standard count.
All-missing input is the clearest test of suffix retry cost. All-present
input exposes wrapper overhead and reduced packing. Report crossover
points and regressions even when grouping loses. Proposed go/no-go criteria
are identical outcomes, no leaked state, deterministic packing, a measurable
latency improvement at 50% misses and 10 ms RTT, and at most 5% median
all-present regression in the primary case. Revisit packing before wider
rollout if these targets fail.
