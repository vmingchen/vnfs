# VFSI documentation

Start with the [Rust crate README](../crates/vnfs/README.md), its
[canonical examples](../crates/vnfs/examples), or the
[nfs4fs README](../adapters/nfs4fs/README.md) to try the libraries.

## Current guides

| Guide | Purpose |
|---|---|
| [Build a directory tree](../crates/vnfs/src/guides/create_tree.md) | Combine files, copies and streams, select a build mode and handle errors. |
| [Cache repeated reads](RUST_API.md#reuse-positional-reads-on-linux) | Choose a cache for immutable local files or direct NFS. |
| [Python on NFS](../adapters/nfs4fs/README.md) | Batch files with fsspec and tune read buffering. |
| [Python on SMB](../adapters/vsmbfs/README.md) | Read batches with fsspec or use the [direct client](../adapters/vsmb/README.md). |
| [C SDK](../bindings/c/README.md) | Build the SDK, use the ABI and keep the library optional at runtime. |
| [NFS protocol extensions](NFS_EXTENSIONS.md) | Private opcodes, opt-in, wire formats and interoperability limits |
| [TRY_GROUP proposal](nfs-try-group.md) | Independent NFS reads, test server design and benchmark plan |
| [Rust API architecture](RUST_API.md) | `Vfsi`/`VfsiExt`, object-reference mappings, ownership, errors, recovery, and resource budgets. |
| [Backend implementation](BACKENDS.md) | Native execution traits, adapter responsibilities, and fault-testing requirements. |
| [Project organization](PROJECT_ORGANIZATION.md) | Package/repository ownership, platform boundaries, port registration, and publication policy. |

For local test selection and port checks, use [scripts/README.md](../scripts/README.md).
NFS authentication, failure recovery, and standard-I/O examples are maintained
with the [Rust crate guides](../crates/vnfs/src/guides) and compiled into rustdoc.

## NFS read planning

- [Verified read plans for NFSv4](nfs-verified-storage.md) measures standard read batching,
  considers optional parallel groups, and defines a separate verified footer plan.

## Performance records

| Record | Scope |
|---|---|
| [Prunable traversal release candidate](traversal-release-candidate.md) | November 2 conformance coverage, directory-cohort tuning, release gates and raw benchmark links. |
| [Published rsync sender-scan benchmarks](rsync-benchmark.md) | vnfs 0.0.28/vfsi-c 0.3.12; November 2 baseline and November 3 adoption rerun with parity, fallback, wall-time and wire-RPC evidence. |
| [Port API experiments](port-api-experiments.md) | Paired NFS measurements and decisions for the four application ports. |
| [Published `du` port on vnfs 0.0.43](du-benchmark-0.0.43.md) | December 6 paired timings and wire RPC counts for branched, flat, and narrow NFS trees. |
| [Frozen du traversal baseline](du-benchmark.md) | vnfs 0.0.27; kernel/VFSI output parity, paired timings, actual RPC captures, and controlled delay on one metadata-heavy NFS tree. |
| [Rust performance notes and audits](RUST_PERFORMANCE.md) | Current implementation notes, dated allocation/scheduler audits, and follow-up candidates. |
| [io_uring versus POSIX](uring-benchmark.md) | October 10–11, 2026 experiments; distinguish borrowed/owned reads and ring/adaptive execution. |
| [Complete-write scheduler benchmark](write-scheduler-benchmark.md) | October 11, 2026 paired comparisons, checked-in raw samples, and build-verification evidence. |
| [Release build times](RELEASE_BUILD_TIMES.md) | Append-only observed release costs, with source revisions and measurement-method caveats. |
