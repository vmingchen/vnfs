# SeaweedFS read-only pilot

Start with one immutable dataset and a single reader. Keep the existing
FUSE, HTTP or native Go path available for comparison and rollback. The
Rust client speaks directly to a filer and its volume servers. It requires
no changes to the storage servers.

## Choosing an interface

| Existing work | Pilot equivalent | What to compare |
| --- | --- | --- |
| Open many files via FUSE | Rust `vread` or Python `fs.cat(paths)` | Total bytes, order, missing paths and latency per batch |
| Go chunk reads | Rust `vread_ops` or Python `fs.cat_ranges` | Every returned byte, short reads and EOF |
| Filer directory listing | Rust `vlist` or Python `fs.ls` | Names, types, sizes and traversal limits |
| Shell glob and many opens | Python `fsspec.open_files` | Matching names, seek offsets and opened descriptor lifetime |

Use [the Rust guide](README.md) for examples and limits. Both the stock
4.59 server and the [tested source revision](https://github.com/seaweedfs/seaweedfs/commit/8eb6bf603492d81c787660841faf3802811eb7c5)
passed local plaintext integration on Linux arm64. The separate encrypted
and scoped tests used the source revision. Rerun them against the exact
deployment. No other versions or storage layouts are implied.

## Establish a baseline

1. Issue a narrowly scoped read-only identity. Confirm the server denies
   reads beyond the root and denies mutations in a disposable clone.
   Verify certificate names and permitted volume endpoints. Configure
   separate filer and volume credentials as described in the Rust guide.
2. Capture a trusted local reference from an immutable generation. Use a
   private, symlink-free directory of ordinary files. Include empty,
   multi-chunk, sparse, compressed and encrypted samples where applicable.
   For nested manifests use the source data as the oracle. The tested
   native FUSE mount can fail on nesting.
3. Build the verifier from the vNFS checkout. It uses an uncached reader,
   compares sizes and complete bytes, and exits nonzero on any mismatch.
   It prints names and sizes. Keep the output private. Split samples into
   batches of at most 64 MiB. For larger files verify bounded ranges with
   `vread_ops` and a trusted reference.

```sh
cargo run --locked -p vfsi-seaweedfs --example verify_reads -- \
  --mtls ca.crt reader.crt reader.key reader.token \
  filer.example.org:18888 /datasets /mnt/reference train/a train/b
```

4. Compare with existing traffic at the same concurrency. Use read-only
   sampling, including failures. Record exact revisions, dataset generation,
   policy, host architecture, batch width, per-item mismatches, p50/p95/p99,
   throughput, CPU, RSS, descriptors and retries. Test cold and warm reads
   separately. Never run the companion seed or fault scripts on a real
   deployment. They create and destroy test data and processes.

## Roll out and roll back

Keep caching disabled first. Agree on a latency and error budget with the
service owner, then route one reader to the new client. Compare against
the incumbent before widening traffic. If stale reads are acceptable,
repeat with a bounded TTL, then with notifications. Test out-of-band
edits and lost subscriptions. A subscription gap disables caching during
recovery. It cannot guarantee immediate visibility. Reopen handles to
observe replacements. Discard all sessions and plaintext caches when
revoking credentials.

Stop on a byte mismatch, an authorization discrepancy, unbounded resource
growth, persistent retries or an exceeded service budget. Switch new reads
back to the incumbent, drain open clients, and retain redacted telemetry
and immutable fixture IDs. Investigate failures before enabling traffic
again. Never retry an entire batch blindly when some inputs succeeded.

## Qualification checklist

- Run the full local CI and the pinned workflows on both Linux architectures.
  The companion branch needs its exact vNFS revision available first.
  Make that object reachable, then the companion commit, then the main
  qualification workflow. Check both pins before publishing.
- Require successful plaintext, TLS, format, authorization, failover,
  mixed-error and recovery tests. Validate a healthy secondary server
  version. Check the deployment's exact schema and storage modes.
- Run the [qualification stages](QUALIFICATION.md) for 5, 10 and 20 minutes
  on the same candidate. Preserve watchdog samples, failure evidence and
  recovery measurements. The existing ten-minute smoke test alone cannot
  qualify a release. Monitor longer trends during rollout.
- Review [the benchmark methodology](BENCHMARK.md) and retain raw samples.
  The local pilot target is median sequential latency within 5% and random
  latency within 10% of Go, with a clear benefit on repeated cached reads.
  Review p99 separately against the workload's budget.
- Obtain owner sign-off before production use. Record rollback and on-call
  owners, permission expiry and the refresh procedure. Local results alone
  do not establish production approval.
- For a coordinated release verify the backend archive before packaging
  `vnfs` for registry consumers. Publish the shared Python engine before
  requiring it from the adapter. Use explicit release approval for each.
