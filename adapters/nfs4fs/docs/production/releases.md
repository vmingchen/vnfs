# Release qualification index

**Patch 0.3.25 published. Production rollout blocked. 1.0 deferred.**

[PyPI 0.3.25](https://pypi.org/project/nfs4fs/0.3.25/) was built from
`a79efe6475ab47daf8232d800f3922fe7aa7a48e` with vfsi-fsspec 0.1.24.
The [rehearsal](https://github.com/vmingchen/vnfs/actions/runs/51119716651),
[tag CI](https://github.com/vmingchen/vnfs/actions/runs/51128131175) and
[release checks](https://github.com/vmingchen/vnfs/actions/runs/51128131067)
passed. The three indexed wheels and source archive matched the tag build
byte for byte. The approved release manifest SHA-256 was
`733eb7e6f5949ab8a3f0dc6861fc8d00f292143f6bbdf5cbd1a2e39f49f08497`.
[Software inventories](https://github.com/vmingchen/vnfs/releases/tag/nfs4fs-v0.3.25)
cover Rust and Python dependencies.

A one-release exception allowed patch publication without independent
environment review, signed A–C decisions or a completed 72-hour soak.
Those requirements remain open for production. The exception does not
apply to future releases.

| Gate | Current evidence and missing approvals | Required sign-off |
|---|---|---|
| Integrity and recovery | [Operation contracts and mutation drills](qualification.md). Repeat on frozen artifacts. | Client maintainer and reviewer |
| Security | [Export controls and privacy limits](README.md). No signed threat review, bundled-library clearance or provider isolation decision. | Security reviewer |
| Interoperability | [Server tests](qualification.md). Recheck both minors on independent servers for the candidate. | Integration lead |
| Operations | [Resource tests and native allocation risk](canary.md). Staging and frozen 72-hour runs pending. | Operations lead |
| Performance | [Paired results](comparison.md). Representative service targets, costs and tail samples pending. | Performance engineer |
| Adoption | [Four applications, two blocked pilots](applications.md). Real rollback, owners and production cycles pending. | Pilot leads |
| Publication | [Support policy](support.md). [Engine 0.1.24 published and verified](https://github.com/vmingchen/vnfs/actions/runs/51085308212). Patch exception recorded above. | Release maintainer |
| Rollout | Installed-package checks passed. Pilot approval and staged rollout remain pending. | Operations and pilot leads |

Release owner and backup are **unassigned**. Record the two consenting
maintainers, contact path, handoff date and coverage before authorization.
No individual or organization has accepted these responsibilities here.
Review risks weekly. For each gate record approved, restricted to a named
scope, or blocked. Any required missing evidence blocks that scope.

## Local rehearsal on 2026-12-22 UTC

The integration maintainer is responsible for repeating these deterministic
checks. Library revision `b47addc4` used the unchanged Milestone C native
wheel and Milestone B engine. Native AArch64 Linux, glibc 2.43, CPython
3.14.4, loopback vnfs-test-server, TCP AUTH_SYS, writable disposable export,
both minors. Test names are random for isolation. No workload seed applies.

| File | SHA-256 |
|---|---|
| Optimized nfs4fs Linux wheel | `74477f34226ed07fc4e953119ae709d01fc65c7a829bb36f1263bb852e0b90b0` |
| Development engine | `569aef21b05fae3eaec83a11ad872db0817523de74efdba08250bc0ca2e1c07e` |
| Published engine | `c28aba95ddbe15dcdfd4b5152e28cb9ba9f02441b4880db4b41469b127e29530` |
| Local source distribution | `7ff9761f1071c333542850680f0722cc3424d3b73cf2687f5ade9ed5b33da925` |

All installations passed dependency and location checks, fresh nfs4 and
vfsi discovery, vector write, exact readback and cleanup. The wheel passed
with published 0.1.23 and fsspec 2024.12.0 and 2026.9.0. The development
engine passed with fsspec 2026.9.0, including diagnostics and a source
installation. The published engine **failed the required diagnostics probe**
as expected. The development engine also passed pip check and consumer
smoke tests with released nfs4fs 0.3.24, vsmbfs 0.1.17 and vsmb 0.1.18.

Reproduce from the repository root with absolute wheel paths and a Linux
build environment. The runner starts its own ephemeral loopback export.

```sh
set -eu
export ENGINE_WHEEL PUBLISHED_ENGINE
bash ci/run-nfs4fs-dist.sh "$NATIVE_WHEEL" floor latest candidate
bash ci/run-nfs4fs-dist.sh "$SOURCE_ARCHIVE" candidate
bash ci/run-nfs4fs-dist.sh "$NATIVE_WHEEL" published
```

Set ENGINE_WHEEL to the development engine and PUBLISHED_ENGINE to the
indexed floor wheel. The last command must pass before publication.
The local wheel is Linux-specific. Portable wheels, other runtimes, hardened
enterprise images and minimal containers require separate hosted evidence.

## Publication checklist

1. Freeze a revision and record dependency locks, builder versions, image
   digests, runtime, server profile, hashes, commands, expected and observed
   results, reviewer, date, CI links and exclusions. Keep raw evidence
   restricted. Compare the files to the pilot. Requalify affected checks
   after any change, including a new soak for runtime changes.
2. Rehearse [the engine workflow](../../../../.github/workflows/python-pure-release.yml)
   on a branch. Check both consumers before releasing the engine under a
   fresh version. Only after approval may the maintainer create its
   `vfsi-fsspec-v<version>` tag. Verify the indexed files before raising
   the nfs4fs metadata floor. Never reuse 0.1.23 for the new engine.
3. Rehearse [the native workflow](../../../../.github/workflows/python-release.yml)
   on a branch. Enable `require_published` for the final run. Three builds
   cover two abi3 architectures and free-threaded x86-64. Native runner
   jobs separately test 3.9–3.14 on both architectures, 3.14t on x86-64
   and installation from source. The build-container checks use glibc
   2.28 and QEMU for AArch64. Record emulation separately. Inspect bundled
   objects against both SBOMs, upstream fixes and vulnerability advisories.
   Unresolved exploitable high or critical findings block release.
4. Repeat fault, recovery, cost, performance and 72-hour tests for every
   claimed profile. Require green CI at the exact SHA and signed A–C
   decisions plus the support policy. Use a new Python version. Only an
   authorized maintainer may start the tag run with `nfs4fs-v<version>`.
5. Require independent reviewers on the GitHub `pypi` environment. Keep
   NFS4FS_APPROVED_SHA256 and VFSI_FSSPEC_APPROVED_SHA256 exclusively there.
   Before approving the waiting job, download its release-set artifact,
   compare its revision and hashes with qualified files, and independently
   compute `sha256sum release-set.json`. If rebuilds differ, withhold approval
   until the changed files are requalified. Set only the matching variable
   to that digest. Clear it after the decision. Never copy a digest from
   workflow output as a substitute for review. Without these environment
   protections, keep publishing disabled.
6. Verify PyPI file hashes, absence of yanks, installed dependencies,
   entry points and live tests. Repeat on each target platform. Only then
   record verified versions and source revisions in
   [the ecosystem registry](../../../../ecosystem/versions.toml). On failure
   halt adoption, contact affected users through approved channels, recommend
   the last qualified pair or verified mount and assess a yank or patch.
7. Re-run the [canary](canary.md) with the published pair. Each increase
   requires an approved load cap, a representative cycle including peak,
   service and cost checks, sufficient samples and signed review. After
   the 1% and 10% stages, separately approve 50% and 100%. Expand writes
   only across independently owned namespaces. Retain fallback through the
   entire observation window.

## Emergency exercise

Before sign-off, the primary and backup must rehearse private vulnerability
intake and acknowledgement, map a bundled library to affected wheel hashes,
upgrade the pinned input, regenerate the inventory and SBOMs, and rehearse
an emergency patch on a non-tag ref. Inject a changed artifact to confirm
upload refusal. Practice stopping admission and restoring the pinned mounted
dataset. For writes require independent fencing and reconciliation. Record
response and restoration times and any missed steps. No completed owner
exercise is claimed by this local run.
