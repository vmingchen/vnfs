# Using nfs4fs in production

See the [release qualification index](releases.md) and [Python support policy](support.md).

Start with immutable, versioned data and a server-enforced read-only export.
Keep a known-good mount available for rollback. Before switching, compare
the same dataset manifest, contents and access denials through both paths.

See [application reports and pilot decisions](applications.md) and the
[four-client benchmark](comparison.md) for Milestone C.

See [operations](operations.md) for diagnostics and capacity planning and the
[canary decision](canary.md) for Milestone B evidence and open gates.

This guide covers the **Milestone A candidate** for NFSv4.1 and 4.2.
The [qualification record](qualification.md) identifies the exact builds,
observations, open gates and commands. The published 0.3.24 wheel lacks
the candidate's Linux copy fix. Neither build has deployment approval.

## What success means

A successful buffered write can mean that only the client has the data.
Ordinary NFS WRITEs request `FILE_SYNC4`. For those bytes the client requires
the server's stable-storage acknowledgment. It rejects weaker replies.
A server-side COPY can instead require a COMMIT with a matching verifier.
These guarantees depend on the server and storage honoring the protocol.
A successful readback, flush or close cannot certify survival of power loss.

A timeout, disconnect or failed close can follow a successful mutation.
Inspect `failure_state`, `bytes_written`, `index` and
`bytes_written_by_index` when available. A confirmed prefix is a lower bound.
A `not_attempted` result covers only that input in that call. For example,
a poisoned writer can reject a new write after an earlier write took effect.
Missing fields, zero confirmed bytes and the first reported error say
nothing about other effects. Preserve the first exception
and all cleanup errors. Retire a failed writer and its session.

For buffered groups, `commit_many` can finish writing some files before a
sibling or the final close fails. The byte counts describe the bytes confirmed
during that drain. Retrying cleanup never resubmits the writes. If the drain
itself failed, the group normally reports the original write error again
with its original counts. Count that progress once. Cancellation during
close (for example, `KeyboardInterrupt`) takes priority over an ordinary
write error. Check the exception chain for that earlier failure. If only
close failed, a new close error on retry carries no additional write progress.

| Operation | Visibility and identity | Failure and recovery | Evidence |
|---|---|---|---|
| `open` | Outside a transaction, `wb` can truncate at open. `xb` requires a new entry. An open handle identifies an object, a path identifies its current name. | Never reopen a failed update handle with creation or truncation flags. Check the entry first. | [Contract](../../tests/test_production_contract.py), [restart](../../tests/test_nfs_integration.py) |
| `read`, `cat`, `cat_ranges` | No snapshot across calls or related files. Cached bytes can outlive truncation. | A recovered handle may report `ESTALE`. Discard a partial stream and restart against a verified dataset version. Retried path lookups can find a replacement. | [Identity and cache checks](../../../../ci/qualify-nfs4fs-consistency.py) |
| `write` | Buffered data may still be local. Flushed prefixes can be visible before the remainder. | A short acknowledgment permits completing only the suffix. On failure reconcile the full object before resuming. | [WRITE cases](../../../../docs/io-failure-matrix.md) |
| `flush` | Drains an ordinary writer's pending bytes. Transaction data may still be staged. | A dropped reply leaves the write uncertain. Do not retry the buffer. | [Flush and disconnect](../../../../ci/test-nfs-mutations.py) |
| File and filesystem `close` | File close can flush and fail. Session shutdown releases resources. Neither adds a storage barrier. | Check both errors even after successful writes. Do not use finalizers as a commit signal. | [Close](../../../../ci/test-nfs-mutations.py), [shutdown](../../../../ci/python-outcome-consumer.py) |
| Append | Independent writers can select the same end offset and overwrite each other. | Fence writers externally. Exclude shared append and blind retries. | [Concurrent append](../../../../ci/qualify-nfs4fs-consistency.py) |
| `pipe` and grouped writes | Each target can change independently, including later inputs after a reported failure. | Inspect every destination. No automatic group replay. | [Contract](../../tests/test_production_contract.py), [group](../../../../ci/test-nfs-mutations.py) |
| `put`, `put_file` | Uploads can create parents and expose partial files. The local source must remain stable. | Verify source version, length and digest for every target. Quarantine mismatches. | [Upload](../../tests/test_production_contract.py), [limits](../../../../ci/nfs4fs-pressure.py) |
| `cp_file`, `copy` | Data can travel through the client or use NFSv4.2 COPY. The destination can be partial. | On a lost COMMIT reply or verifier mismatch, treat persistence as unknown. Check both endpoints. | [Fallback](../../../../ci/qualify-nfs4fs-consistency.py), [COMMIT](../../../../ci/test-nfs-mutations.py) |
| Rename via `mv` | A single same-filesystem RENAME changes the directory entries atomically. Old open handles may still refer to displaced data. | Fence writers and inspect both names as described below. | [Lost RENAME](../../../../ci/test-nfs-mutations.py) |
| `rm_file`, `rm` | REMOVE selects a name. Recursive deletes can stop partway. A replacement at the same name is a different target. | Inventory the tree. Repeating a delete could remove someone else's replacement. | [Lost REMOVE](../../../../ci/test-nfs-mutations.py) |
| Transaction commit | Staging delays publication. A subset of final names may become visible. Replacement changes inode and can change owner and ACLs. | Recover per file, including orphans and entries after the first failure. No rollback of already published files. | [Killed publisher](../../tests/test_production_contract.py), [lost publication](../../../../ci/test-nfs-mutations.py) |

For normal transaction writes, new files start private (`0600`) and
replacement preserves ordinary permission bits. Exclusive publication uses
a link to avoid overwriting another creator. See the [transaction limits](../../README.md#production-notes)
before choosing a staging strategy. Multi-file atomic publication and
automatic recovery of ambiguous grouped writes are outside this profile.

## Recover a lost rename reply

Suppose a job publishes `stage/run-42.part` as `out/part-1` and loses the
reply. Before submitting, persist the unique stage name, expected digest,
length and identity, previous destination identity or absence, and all
other job outputs in a durable manifest outside the affected export.

1. Stop publication and fence **all** writers, including the disconnected
   worker. Wait for in-flight operations to settle. Keep the original errors.
2. Use a fresh direct client with `skip_instance_cache=True`,
   `use_listings_cache=False` and `cache_type="none"`. Bypass any persistent
   cache. Inspect both names, their identities and contents. Check server-side
   state when possible. Access errors never count as absence.
3. If the stage is gone and the destination matches the staged object and
   digest, record publication. If the stage is intact and the destination
   still matches its prior state, authorize one fresh rename only while the
   fence holds. Reconcile again on any new uncertainty.
4. For both names missing, conflicting identities, or an unprovable fence,
   stop and escalate. Keep evidence and quarantine conflicting files. Never
   delete an orphan on name pattern alone. Verify **every** manifest entry
   before allowing readers or releasing the fence.

This procedure establishes current contents. After storage failure, require
independent persistence evidence before declaring the job durable.

## Caches and trust boundaries

- Prefer immutable paths. Use `ls(refresh=True)` or `invalidate_cache(path)`
  for external directory changes. Reopen for fresh bytes. Per-handle blocks
  can survive an external truncate. Persistent `blockcache` with
  `check_files=True` revalidates at open and still depends on server metadata.
- Use a private directory per identity and dataset for caches and transaction
  spools. Restrict the directory to its owner, limit disk use, protect local
  storage and clean up after reconciliation. Keep tickets, keytabs, raw traces
  and sensitive paths out of shared logs.
- Require the server to enforce export boundaries, read-only policy and
  identity mapping. A client `root` prefix cannot confine symlinks or other
  clients. Test denied paths with the actual service identity.
- AUTH_SYS trusts client-supplied IDs. Use it only on a trusted, isolated
  network. Linux `mount=` discovers supported TCP `sec=sys` mounts and honors
  their read-only flag. It opens independent sessions and caches. Do not
  infer the mount's security policy from a matching pathname.
- Configure Kerberos directly. `krb5` authenticates, `krb5i` also protects
  message integrity. Neither provides data confidentiality. Keep the
  protected mount if native privacy (`krb5p`) is required. Renew credentials
  early and stop dispatch on expiry. An RPC timeout does not bound recovery.
  See the [lifecycle test and limits](../../../../ci/nfs-gss/README.md).
