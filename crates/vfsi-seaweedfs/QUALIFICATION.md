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
A companion credential rotation on a separate endpoint exercises the session
contract in isolation. It cannot establish that workers on another endpoint
rotated their own credentials.

## N — Audit a read-only rollout

Keep the default matrix experimental. To propose a deployment, add a
multi-host row for every approved policy and its uncached predecessor.
Use authenticated TLS, immutable data and caching off for the first rollout.
Treat each cache policy as its own rollout. Never use a test identity in
production.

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
staging. Writes over authenticated TLS and production tree builds remain
blocked. A passing read rollout cannot authorize writes.
