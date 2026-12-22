# Milestone A qualification record

**Decision pending.** The candidate passes the lab checks below. The first
staging candidate is an immutable read-only dataset. Require a security
reviewer to sign off on the actual server, export isolation, denied paths,
identity mapping, credentials, integrity and confidentiality requirements,
local storage, and fallback mount. Record the approver, date, configuration
and evidence. No operator or security approval is implied by CI.

Keep writes out of the pilot until the operator demonstrates writer fencing
and [manifest reconciliation](README.md#recover-a-lost-rename-reply) on that
export. Exclude uncoordinated append, automatic multi-target recovery, atomic
multi-file publication, HA failover, unqualified storage durability and
native privacy. Advance only profiles whose required checks pass.

## Builds compared

Lab run on 2026-12-22 UTC. The client maintainer owns repeat qualification.
The shuffled read test uses seed 1729. Fault cases use fixed injection
points. Concurrent append outcomes depend on scheduling.

Both release tags point to [38db574d](https://github.com/vmingchen/vnfs/tree/38db574d).
The candidate is [b56f19a9](https://github.com/vmingchen/vnfs/tree/b56f19a9)
plus the guarded OPEN fix in this change. Its three changed library sources
under `crates/vfsi-nfs/src` have Git blob prefixes `377575c2` (client.rs),
`08843a64` (client/open.rs) and `8a47a9fe` (compound.rs). The candidate uses
a locked development build on Ubuntu 26.04 AArch64. It retains the release
version numbers and is **not published**. Identify builds by hash.

| Package | Published wheel SHA-256, verified against PyPI | Candidate wheel SHA-256 |
|---|---|---|
| nfs4fs 0.3.24 | `f9eb08945b36da02f47aebece5b4bba6d773764b8c080639a11215f07c17cc25` | `105370a2af15658406c53c92aa21ba08116361b4b632248d2efc54275270a7e1` |
| vfsi-fsspec 0.1.23 | `c28aba95ddbe15dcdfd4b5152e28cb9ba9f02441b4880db4b41469b127e29530` | `3fe4d2517df9546d5235ccf2c389f3517250e80233cfee441ba489bac4c80c7a` |

Both matched pairs passed with CPython 3.14.4 and fsspec 2026.9.0.
Metadata requires Python ≥3.9, fsspec ≥2024.12.0 and <2027.0.0, and
vfsi-fsspec ≥0.1.23 and <0.2. Outside those ranges is unsupported. Mixing
release and development builds is unqualified. Missing native recovery
control prevents safe recovery configuration. Missing private-create
support blocks transaction writes. Upgrade the pair together.

Published Linux wheels target glibc ≥2.28 on standard CPython 3.9+ for
x86-64 and AArch64, plus free-threaded 3.14 on x86-64. This comparison covers
only standard AArch64. The local Linux build uses system libraries. Repeat
qualification on release-built, repaired wheels and the deployment runtime.

### Changes since both tags

| Component | Relevant differences |
|---|---|
| nfs4fs | Pipelined reads cap readers by in-flight work, reject oversized chunks and invalid file sizes, and retain more partial-read context. |
| vfsi-fsspec | Changes to buffer and block cache validation, path checks, grouped failure and cleanup reporting, staging and transfer handling. |
| vfsi-python-native 0.1.14 | Revised per-input validation, copy progress, pooled reply tracking, descriptor identity and explicit shutdown errors despite unchanged binding version. |
| Rust dependencies | VFSI core, sync, NFS and POSIX 0.5.6 → 0.8.4, local backend consolidated into POSIX, nfsv41-sys 0.1.20 → 0.1.27 and libntirpc-sys 0.3.8 → 0.3.9. Includes session limits and recovery, directory reply validation, mutation outcome and copy fixes. |

The seven common public tests showed no differences. The native fault
runner exposed one difference on **both** minors. The release reported the
lost WRITE as unknown but hid the unusable session at shutdown. The runner
stopped there, leaving the remaining release fault cases unqualified. The
candidate propagates the shutdown failure once and passed all six native
cases per minor. Do not rely on closing an older client to detect uncertainty.

A second defect reproduced on both the release and pre-fix candidate with Linux nfsd. Above
the small-file threshold, v4.1 copied the bytes but omitted the creation
mode in guarded OPEN. The owner could not reopen the mode `000` result.
The fix sends `0644` on guarded path creation and preserves the existing
file's mode on overwrite. Both minors now passed fresh readback and a
second copy with different contents over an existing `0600` file.
This test is separate from the common wheel comparison.

## Server and consistency matrix

All rows used loopback TCP, explicit AUTH_SYS, NFSv4.1 and 4.2 separately.
The [wheel runner](../../../../ci/qualify-nfs4fs-wheels.py) passed 7 tests
× 2 builds × 2 minors × 3 servers, **84 executions**, with no skips.

| Server | Isolated lab configuration | Additional candidate checks |
|---|---|---|
| Linux nfsd 7.0.0-28-generic | Wheel comparison under a unique subdirectory of the local sync export. Private repeat on ext4, fsid 0, rw, sync, insecure, root_squash, no_subtree_check, 4 threads, 10 s grace and lease. | 11 consistency cases per minor and restart recovery. |
| NFS-Ganesha 15.3 | VFS on ext4, export 777, pseudo /, rw, squash None, numeric owners, graceless, TCP v4 only. | Same consistency and restart checks. Separate GSS-only read-only fixture. |
| vnfs-test-server 0.1.0 | Development build, dedicated writable directory, TCP loopback, no fault rules for the contract run. | Mutation traces, lease expiry, restart and real tmpfs limits. |

The permissive lab exports are for disposable data only. The Linux **server**
is independent of the mounted Linux **client**. Consistency tests use two
direct instances with one connection each, instance reuse disabled, plus a
kernel mount of the same root (`sec=sys`, `nosharecache`). A random marker
checks the mapping before mutations. Client A uses a 60 s listing TTL and
a 1 MiB whole-file budget. B has no listing cache and the default 16 MiB
budget. Both servers passed these checks on both minors.

- Fresh opens saw closed writes in both directions. Linux sometimes returned
  NFS4ERR_DELAY after a mounted write. The probe permits five 50 ms retries
  for these reads only. This observation is conditional on that wait.
- Rename preserved the open object. After reconnect, the renamed reader
  reported ESTALE while the unchanged reader resumed at its old offset.
  Replacing an entry left its old open reader on the original bytes.
- Uncached reads saw truncation. A four-byte cached block retained old
  bytes. Listings required refresh or invalidation. Reopened persistent
  block caches with `check_files=True` detected same-size changes and replacement.
- Hard links shared contents. Removing the target left the alias readable
  and a dangling relative symlink. All 1,025 entries matched. Linux split
  two small reads into two compounds. Ganesha handled 129 in 13 compounds.
  An unlimited READ count is capped by the probe before allocating inputs.
- Two independent appenders sometimes lost a byte. Both Ganesha runs
  overlapped in the final matrix. Even a run where both bytes survived
  establishes no coordination guarantee.
- The 2,259,004-byte copy exceeded A's fast path. v4.1 used client copy.
  v4.2 exposed COPY capability. Only a wire trace establishes that a
  particular request used COPY.

## Fault and security results

- The [native matrix](../../../../docs/io-failure-matrix.md) checks preflight
  rejection, offsets, skipped inputs, and failures after partial execution.
  The [public runner](../../../../ci/test-nfs-mutations.py) passed 11 cases
  on v4.1 and 13 on v4.2. An interrupted WRITE before forwarding and a
  suppressed successful WRITE both reported unknown without a confirmed
  prefix. Both omitted `bytes_written`. Independent reads found an empty
  file and a complete file,
  respectively. A short WRITE resumed at offset 4. Synthetic NOSPC after
  that prefix retained four confirmed bytes. Affected writers rejected reuse.
- Lost replies to RENAME, REMOVE, buffered flush and close produced no unsafe
  replay. A grouped write and a transaction both reported index 0 even
  though **both** destinations changed. Every case compares the trace,
  public result, fresh direct inventory and server files. Outcome fields
  alone cannot reconcile these groups.
- The v4.2 proxy weakens a successful COPY acknowledgment to elicit a real
  COMMIT. Losing its reply or changing its verifier left the result uncertain.
  A weak ordinary WRITE reply was rejected. No unstable WRITE persistence,
  disk power loss or clustered failover claim follows from these experiments.
- Real per-user quota and space exhaustion returned EDQUOT and ENOSPC after
  128 KiB on tmpfs. A fresh client verified the prefix. SIGKILL after staging
  two files and after explicitly publishing one left only complete versions
  and the expected unpublished stages. Lost in-flight publication is covered
  separately by the proxy.
- Each server restart retained acknowledged data for fresh readers. Open
  readers resumed the original stream or failed stale after replacement.
  The Rust fixture also observed an expired session on READ after a
  two-second lease. No mixed stream was accepted.
- [Ganesha and MIT Kerberos](../../../../ci/nfs-gss/README.md) passed
  explicit krb5 and krb5i on both minors. A 30 s renewable TGT, one-second
  clock skew on each peer and one squashed identity bound this result.
  No fallback was observed on denial, expiry or reconnect. A second request
  while expired retried for over 90 s in an exploratory trial. Applications
  requiring bounded failure need separate qualification.

### Native privacy proposal

Estimate **4–6 engineer-weeks**, assuming access to compatible servers.
Budget one week to verify transport and credential lifetimes and expose a
strict privacy selection, one to two for GSS wrapping, reply validation,
size budgets and reconnect behavior, and two to three for independent
review, packaging and interoperability. Require privacy on every connection,
including recovery. Reject unavailable or weaker services. Check Ganesha,
Linux nfsd and the Rust server on both minors with invalid credentials,
renewal and corrupted replies. Verify payload confidentiality separately
from integrity. Compare throughput, CPU, memory and p95 latency with
`krb5i` on matched small-file, streaming and compound workloads. Keep
confidential workloads on their approved transport until review passes.

## Reproduce on disposable Linux runners

Run from the repository root at the revision containing this record. Record the revision, dirty
diff, interpreter, wheel hashes, server settings and test logs. Use separate
directories for the two wheel pairs. These commands assume the
[build prerequisites](../../README.md#install) and maturin are installed.

```bash
set -eu
out=$(mktemp -d)
mkdir "$out/released" "$out/candidate"
python -m pip download --only-binary=:all: --no-deps -d "$out/released" nfs4fs==0.3.24 vfsi-fsspec==0.1.23
python -m pip wheel --no-deps -w "$out/candidate" adapters/vfsi-fsspec
maturin build --locked --compatibility linux --manifest-path adapters/nfs4fs/Cargo.toml --out "$out/candidate"
for pair in released candidate; do
    python -m venv "$out/env-$pair"
    py="$out/env-$pair/bin/python"
    "$py" -m pip install "$out/$pair/"*.whl fsspec==2026.9.0 pytest hypothesis
done
```

For each server set `server` to its dedicated test host and port, `label`
to a unique run name, and `scratch` to a writable relative directory.
The runner compares installed modules and files with wheel contents and
runs entry-point checks and tests from outside the checkout.

```bash
for pair in released candidate; do
    for minor in 1 2; do
        "$out/env-$pair/bin/python" -I ci/qualify-nfs4fs-wheels.py \
            --wheels "$out/$pair" --server "$server" --root "$scratch" \
            --minor "$minor" --output "$out/$label-$pair-$minor"
    done
done
```

Run the following against **only** a disposable writable Rust server.
Set `rust_server` to its host and port and `export_dir` to its local backing
directory. Use a unique output directory per run. No fault traffic may reach production.

```bash
py="$out/env-candidate/bin/python"
for minor in 1 2; do
    "$py" ci/test-io-outcomes.py --adapter python --consumer ci/python-outcome-consumer.py \
        --server "$rust_server" --minor "$minor" --output "$out/native-$minor.json"
    "$py" ci/test-nfs-mutations.py --server "$rust_server" --minor "$minor" \
        --export "$export_dir" --output "$out/public-$minor.json"
done
VFSI_NFS_TEST_PYTHON="$py" scripts/test-vnfs-server.sh python-pressure
VFSI_NFS_TEST_PYTHON="$py" scripts/test-vnfs-server.sh python-restart
```

The last two commands start their own servers. They need passwordless sudo,
Linux namespaces and tmpfs quota support. For Ganesha, set `ganesha_server`
to its host and port. Set `ganesha_root` to a writable relative directory,
or the empty string for the export root. Mount that same directory twice
with the corresponding protocol minors. Set `mount41` and `mount42` to
their absolute mount points. Repeat the coordinated restart in the
[repository workflow](../../../../.github/workflows/ci.yml).

```bash
for minor in 1 2; do
    if [ "$minor" = 1 ]; then mount=$mount41; else mount=$mount42; fi
    "$py" ci/qualify-nfs4fs-consistency.py --server "$ganesha_server" --minor "$minor" \
        --root "$ganesha_root" --mount "$mount" --output "$out/consistency-$minor.json"
done
```

The following are **separate manual gates**. Use a disposable VM with no
existing NFS service, a kernel with NFS server support, nfs-kernel-server,
rpcbind, iproute2, mount tools, ext4 under /var/tmp, and the
[Kerberos prerequisites](../../../../ci/nfs-gss/README.md). The nfsd
runner starts and stops kernel server threads in private namespaces.

```bash
ci/run-nfs4fs-nfsd.sh "$py"
ci/run-nfs-gss-integration.sh --wheel-lifecycle "$py"
```
