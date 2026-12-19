# Comparing VfsiExt::walk with walkdir on NFS

The benchmark reads the same tree through the vNFS client and through
[walkdir 3.1.1](https://github.com/BurntSushi/walkdir/tree/b060d3a17dc1cae51281120a711aa24c55487899)
on a kernel NFS mount. It does not create or modify files in the tree.

## Running the comparison

Use a stable, nonempty directory. The mount must correspond to the server's
export root `/`. Pass the server, mount point, export-relative directory,
and a positive odd number of rounds. The script builds in release mode
using a temporary Cargo manifest. It reads walkdir from `~/gh/walkdir`
or the absolute path in `WALKDIR_SRC`.

```sh
benchmarks/walk/run.sh 127.0.0.1 /mnt/nfs du-bench 19
```

Both clients exclude the root, skip symlink targets, and visit all descendants.
The first pass checks sorted relative paths, directory and symlink flags,
and, in the second workload, regular file sizes. Timed passes consume the
same values without sorting and verify entry counts. The first client
alternates each round. Setup and connection time are excluded. Set
`WALK_SAMPLES=1` to print per-round times in nanoseconds. The benchmark
subtracts the direct client's RPC time (encode, wait and decode) from
each timed walk before taking the median. The remainder includes the
visitor and scheduling delays. It measures elapsed time, not CPU time.
Neither setup nor validation contributes to RPC counts.

## Measurements

The loopback NFS-Ganesha fixture contained 48 directories, each with 48 files
and a subdirectory containing 16 files. Each file was 256 bytes. The walk
visited 3,072 files and 96 directories. The kernel mount used NFSv4.2.

The baseline already included the traversal feature changes. Both builds
used the same timing harness. We alternated build order across ten runs
of 21 rounds and took the median of all 210 samples per workload per build.
The walkdir column comes from runs paired with the optimized build.

| Warm workload | walkdir | vNFS before | vNFS after | Time saved |
|---|---:|---:|---:|---:|
| Entry types | 0.983 ms | 5.892 ms | 5.310 ms | 9.9% |
| Types and file sizes | 3.688 ms | 6.226 ms | 5.584 ms | 10.3% |

| Warm workload | Outside RPCs before | Outside RPCs after | Time saved | Inside RPCs after |
|---|---:|---:|---:|---:|
| Entry types | 1.578 ms | 1.092 ms | 30.8% | 4.195 ms |
| Types and file sizes | 1.588 ms | 1.116 ms | 29.7% | 4.444 ms |

Both clients benefit from a warm server. The kernel can also reuse directory
and attribute data across walks. vNFS still sends seven RPCs on every walk
and requests sizes in READDIR. RPC timings vary between runs, so total
savings include some variation in RPC time. Medians need not add up.

CPU sampling pointed to path parsing and allocation. The optimized client
checks ordinary child paths by byte prefix and component boundary, stores
short names and attributes inline in each page, and reserves space for the
known number of entries. It retains no new data between walks.

An isolated read-only mount with `nosharecache,actimeo=0,lookupcache=none`
forced frequent kernel metadata revalidation. These five-round medians
illustrate a different cache policy. Server caches were left intact.

| Revalidation workload | walkdir | vNFS before | vNFS after |
|---|---:|---:|---:|
| Entry types | 111.170 ms | 5.813 ms | 4.713 ms |
| Types and file sizes | 4,841.353 ms | 6.452 ms | 5.567 ms |

## Traversal feature comparison

| walkdir behavior | vNFS equivalent or difference |
|---|---|
| Recursive, root first | `WalkOptions::tree().with_include_root(true)`. Plain `tree()` excludes the root and retains batched backend order. |
| Minimum and maximum yielded depth | `with_min_depth` and `with_max_entry_depth`. The independent `with_max_depth` resource limit can fail a walk. |
| Contents first | `with_contents_first(true)`. Use `with_enter_leave(true)` for both events. |
| Filename, comparator or key sorting | `with_sort_by_name(true)` or `walk_by` using a comparator. Custom comparisons see links before resolution. |
| Filter and skip | Return `SkipSubtree` before processing an excluded directory. `SkipSiblings` needs depth-first traversal. `Stop` ends the walk. |
| Root and descendant links | `with_follow_root_links` and `with_follow_links` are independent. Both default to false in vNFS. |
| Cycle and error handling | Ancestor identities detect cycles. `walk_with_errors` can skip ordinary descendant lookup failures. Transport, budget, stale identity and visitor errors are terminal. |
| Filesystem boundary | `with_same_file_system(true)` checks filesystem IDs in the backend's identity namespace. |
| Open resource limit | `with_max_open` caps retained child cursors between pages. Transient backend handles and kernel descriptors are managed separately. |
| Entry inspection | `entry.path()`, `entry.file_name()`, `entry.attrs()`, `depth`, `relative_path()`, `is_hidden()` and `path_is_symlink`. Hidden means a Unix dot name. |
| Parent-relative access | Native child cursors can preserve parent identity. The callback API does not expose walkdir's OS-specific parent handles, handle-relative mutation, or a resumable iterator. |

By default, recursive opens reject substituted symlinks. Opting into link
following can leave the starting directory. For followed paths without an
anchored cursor the walker checks filesystem and file IDs before listing
and before delivering the buffered children. A replacement detected here
returns `ESTALE`. These checks cannot detect a change reversed between
observations. Use the default no-follow behavior for untrusted trees.
