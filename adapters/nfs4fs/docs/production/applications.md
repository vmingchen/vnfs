# Application qualification and pilot decisions

**Both pilots remain blocked.** The [Milestone B gates](canary.md) still
apply. These are disposable rehearsals. No production traffic was routed.

## Framework reports

On 2026-12-22 UTC the integration fixture ran on Ubuntu AArch64, Python
3.14.4, fsspec 2026.9.0 and the [optimized candidate pair](comparison.md).
It used fresh local vnfs-test-server exports, TCP, AUTH_SYS and negotiated
both NFSv4.1 and 4.2. Results matched on both. The counts below measure
application integration. See the [comparison](comparison.md) for separate
microbenchmarks. None of the four framework checks establishes a speedup.

| Profile | Decision | Evidence and application changes |
|---|---|---|
| pandas 3.1.2 CSV and Parquet | Tested | Both formats returned the exact eight-row frame, including types, in three RPCs each. Pass a context-managed binary handle to the parser. Independent parser calls do not form a batch. |
| PyArrow 27.0.0 dataset | Limited | Discovery, row-group inspection and a projected scan used 14 RPCs. Only group 3 of four matched, with values 16 and 17. Missing dataset raised FileNotFoundError. This tiny file cannot establish wire byte savings. |
| PyTorch 2.16.0+cpu | Tested | Two spawned workers returned 32 ordered integers. Each group of eight took four RPCs. An absent input raised FileNotFoundError in iteration. Implement the batched dataset hook and pass connection settings to workers. |
| Dask and distributed 2026.11.0 | Tested | Two processes each received one serialized task with eight paths. Both used four RPCs and returned exact values. A missing input reached the caller as FileNotFoundError. Group work before scheduling. |

PyArrow can retain underlying file handles after a scan. The fixture releases
the dataset, fragments and result, collects cycles and verifies zero open
handles before shutdown. Scope the filesystem to the scan and materialize
results before closing it. Measure long-lived worker behavior separately.

The [executable examples](../../../../ci/nfs4fs-frameworks.py) create their own
small dataset. For example, give a PyTorch dataset a list of paths and a
dictionary of worker-safe options, with credentials managed outside that
dictionary. Use the same batch function inside a Dask task.

```python
from nfs4fs import Nfs4FileSystem

def read_batch(options, paths):
    with Nfs4FileSystem(**options, skip_instance_cache=True) as fs:
        data = fs.cat(paths)
        return [data[path] for path in paths]

class Samples:
    def __init__(self, options, paths):
        self.options, self.paths = options, paths

    def __len__(self):
        return len(self.paths)

    def __getitems__(self, indices):
        return read_batch(self.options, [self.paths[i] for i in indices])
```

Use a spawn context and a guarded main entry point. This example assumes
absolute paths within the remote root and constructs a pool per batch.
Reuse a worker-local pool only with explicit shutdown and measured session
headroom. Do not send an open descriptor or a live filesystem to a worker.

To reproduce, install the candidate pair in a virtual environment with
pytest, pandas, pyarrow, torch and dask[distributed]. From the repository
root run the following on a Linux CI host with private mount privileges.

```sh
python -m pip check
VFSI_NFS_TEST_PYTHON="$(command -v python)" ./scripts/test-vnfs-server.sh python-frameworks
```

An expected missing-input error is logged by Dask. A passing run must exit
zero after the recovery checks on both minors.

## Storage and additional integrations

Polars, Hugging Face Datasets, Ray, Xarray, Zarr and DuckDB are **untested** in
this matrix. Select the next profile based on pilot demand. Proposed first
external targets are AWS EFS for managed storage and NetApp ONTAP for an
independent appliance. Both are **untested**, as are Google Cloud Filestore,
Azure Files NFS and CephFS through Ganesha. Local Ganesha VFS tests do not
qualify CephFS. No external partner or failover evidence is available.

For each target, record provider and server version, supported minor and
security flavor, actual negotiated parameters, export policy, identity,
dataset and baseline. Repeat denial, credential, outage, failover, cleanup
and performance tests on that profile. Do not infer HA support.

## Read pilot decision

**Blocked.** The [local drill](../../../../ci/nfs4fs-pilots.py) served a
2 MiB sentinel from a read-only mount, shadowed one read, compared SHA-256
and size and checked a missing path on both clients. Direct shutdown through
a verified mounted read took 3.21 ms on 4.1 and 7.52 ms on 4.2 in the final
run. This excludes mount provisioning. The disposable server allowed writes.

Before live work require an immutable server-enforced read-only profile,
staging soak and signed [entry record](canary.md#rollback-and-entry-criteria).
Approve the shadow byte and request caps first. Run one representative cycle
including peak load at each stage. Require enough samples, cost and service
targets, owner approval and a verified fallback before moving to 1% and then
10% of workers. Use an explicitly capped cohort for small fleets. Reserve
50% and 100% for a verified release after Milestone D. Pause on any target
breach and revert after the agreed window. Stop immediately for integrity
or isolation errors. Drain, close, switch and verify the pinned manifest.

## Managed-write pilot decision

**Blocked separately.** The local parent retained two operation IDs, stage
and destination names, expected absence and output hashes. One child
published through a proxy that dropped the successful RENAME reply. The
worker observed an unknown outcome and exited abruptly. After the child
and proxy stopped, a fresh client verified every entry. The first output
matched and the second stage remained intact on both minors. No replay or
cleanup by name pattern occurred.

The parent survived. This does not prove coordinator recovery, fencing in a
cluster or durable storage. Require separate A and B write approvals, a
dedicated namespace, one fenced publisher, independently durable inputs and
manifest, and an approved cost and recovery envelope. Never shadow-write.
On uncertainty stop writers and follow [reconciliation](README.md#recover-a-lost-rename-reply).
If outstanding effects cannot be ruled out, keep publishing disabled.
