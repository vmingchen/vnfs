# Removing directory trees over NFS

Compare `VfsiExt::remove_tree` over direct NFS with
[remove_dir_all 1.0.0](https://github.com/XAMPPRocky/remove_dir_all/tree/4bcc575a7fb92e6f0415b140caa737f511b59e22)
through a kernel NFS mount. The benchmark runs both serial and parallel
`RemoverBuilder` configurations. The comparison crate is only a benchmark
dependency.

Use a dedicated writable export with its root mounted locally. Supply the
server, mount point, and a positive odd number of measured rounds. The
script reads the comparison checkout from `~/gh/remove_dir_all` or the
absolute path in `REMOVE_DIR_ALL_SRC`.

```sh
RAYON_NUM_THREADS=4 benchmarks/remove-tree/run.sh 127.0.0.1 /mnt/test-nfs 9
```

The benchmark creates a private temporary directory on the mount and checks
a marker through the direct client before deleting any test tree. Each timed
call gets a fresh tree created through the mount. Setup, connection, and
verification of root disappearance are outside the timer. Order rotates
each round. One warmup per workload and client is discarded. Standard
output contains CSV samples. RPC columns measure the direct client only,
so zeros for kernel clients do not indicate zero network requests.

## Loopback measurements

Medians of nine rounds on Linux with a private NFSv4.2 mount backed by
`vnfs-test-server` and a tmpfs export. The four-thread Rayon pool was shared
across parallel calls. The baseline was `d0d9c7f9` with the same harness.
The kernel columns come from the optimized run. Each row excludes the
common root from its folder count. Files were empty.

| Shape | Serial | Parallel | vNFS before | vNFS after | vNFS RPCs before → after |
|---|---:|---:|---:|---:|---:|
| 128 files | 177.279 ms | 83.319 ms | 5.017 ms | 4.995 ms | 10 → 9 |
| 32 directories × 1 file | 71.217 ms | 27.657 ms | 32.936 ms | 15.663 ms | 106 → 45 |
| 8 directories × 16 files | 182.911 ms | 58.272 ms | 12.073 ms | 7.902 ms | 34 → 18 |

vNFS groups initial sibling READDIRs and relies on the final REMOVE to
check emptiness after single-page scans. Multi-page mutations and retained
roots still require verification. The flat timing difference is within
run variation. Server latency, negotiated compound limits and kernel
cache policy can all change the results.

## API comparison

| remove_dir_all operation | vNFS |
|---|---|
| Delete a directory tree | `remove_tree`, `remove_tree_with`, or `vremove_tree` |
| Remove contents by path | `empty_tree` or `vempty_tree` |
| Create a missing directory or clear it | `ensure_empty_tree` |
| Empty an open directory | `Vfsi::vopen_dirs_each` and `Vfsi::vempty_open_dirs_each` on POSIX and NFS |
| Serial or parallel deletion | `RemoveOptions::with_parallelism` limits POSIX workers or NFS sibling reads. NFS batches mutations separately. |

vNFS rejects a final symlink as a tree root and unlinks child symlinks
without following them. Path operations require trusted ancestors. Retain
a handle to empty a directory across a rename. A handle does not freeze
the contents. Concurrent additions can cause a nonempty-directory error.
Windows-specific read-only attribute handling, the standalone CLI and
Rayon's recursive scheduling are outside this comparison.
