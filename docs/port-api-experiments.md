# Port API experiments on vNFS 0.0.59

The starting point was vNFS `654ba3ba` and the four port revisions recorded
in its `ecosystem/ports.toml`. Each comparison alternated saved before and
after binaries, discarded a warm-up pair, checked matching output or copied
contents, and measured median wall time in milliseconds. The Rust clients
and C adapter used Cargo's development profile. Git and rsync used their
configured optimized C builds. These are warm, single-host engineering
measurements. Small differences need confirmation on release builds.

Both servers exported matching read-only fixtures on loopback. Native used
NFSv4.2. Delayed used separate NFSv4.1 mounts through a TCP proxy sleeping
1 ms per server response chunk. Compare within a column only. Git fsck fell back
to native enumeration on Ganesha with errno 95, so those runs are excluded.
The harness required vector listing traces for Git and rsync, the completion
marker for find, and prefetch traces for cp. The du timings include CLI
overhead and use the full output in round 8.

The main tree contained 60 directories with 40 small files each and a
shared hard link in 59 directories. Workloads used 40 files copied to a
fresh local directory, 25 directory operands for ls -l, du -s, sorted find,
rsync -rni and Git fsck --full --no-dangling with prefetch enabled on 2,400
loose blobs. Rows compare each change to the previous relevant build.
The first four columns of timings show before → after.

| Round and workload | Test server | Ganesha | Delayed test server | Delayed Ganesha | Pairs |
|---|---:|---:|---:|---:|---:|
| 1 local selector, cp | 43.72 → 39.71 | 43.62 → 36.98 | 57.60 → 54.89 | 56.59 → 54.83 | 6 native, 3 delayed |
| 1 ls | 24.76 → 25.11 | 53.54 → 51.19 | 48.44 → 41.92 | 161.78 → 158.52 | 6, 3 |
| 1 du | 20.27 → 20.75 | 17.82 → 18.47 | 37.47 → 37.77 | 34.56 → 34.86 | 6, 3 |
| 1 find | 33.42 → 33.28 | 34.03 → 33.84 | 117.87 → 115.66 | 115.95 → 116.17 | 6, 3 |
| 1 rsync | 68.53 → 73.44 | 53.26 → 55.07 | 84.40 → 96.85 | 59.45 → 59.17 | 6, 3 |
| 1 Git | 1476 → 1474 | — | — | — | 6 |
| 2 independent cp reads | 37.40 → 35.95 | 37.75 → 37.43 | 54.66 → 54.48 | 61.11 → 54.20 | 6 |
| 3 listing validation, Git | 1536 → 1566 | — | 1808 → 1891 | — | 3 |
| 3 rsync | 64.79 → 46.59 | 42.08 → 43.04 | 68.63 → 65.87 | 78.26 → 59.95 | 12 |
| 4 mount groups, ls | 24.76 → 24.32 | 49.57 → 49.10 | 41.85 → 41.49 | 158.50 → 156.69 | 6 |
| 4 cp | 37.63 → 37.99 | 43.37 → 40.62 | 55.86 → 54.61 | 55.62 → 59.11 | 6 |
| 5 bounded find | 32.30 → 33.40 | 33.16 → 33.36 | 119.19 → 120.07 | 117.30 → 119.40 | 10 |
| 6 metadata prefetch, cp | 37.55 → 38.03 | 38.58 → 40.22 | 55.87 → 55.07 | 59.19 → 57.27 | 10 |
| 7 indexed Git reads | 1525 → 1514 | — | 1888 → 1725 | — | 5 |
| 8 du, 60 directories | 20.43 → 20.80 | 17.95 → 17.98 | 37.02 → 37.44 | 34.49 → 34.23 | 10 |
| 8 du, 400 directories | 32.92 → 36.04 | 28.06 → 29.00 | 67.26 → 66.68 | 62.92 → 62.13 | 10 |
| 8 du, 50 levels | 24.58 → 24.76 | 23.90 → 24.26 | 96.29 → 98.19 | 95.22 → 96.42 | 10 |

Rsync elapsed times varied substantially between runs. The first three-pair
round 3 sample moved from 45 to 65 ms on the test server. The larger rerun
reversed direction. No speedup is inferred. Round 7 used the same rebuilt
library on both sides to isolate the indexed Git path. The original comparison
including the library rebuild was 1456 → 1532 ms native and 1818 → 1781 ms delayed.

## Round 8 decision

Keep the existing du accumulator. The experimental traversal index assigned
dense IDs as the visitor admitted child directories and tracked parents,
depths, page offsets and DFS order. It removed 28 net lines in du while
adding 117 in vNFS. The adapter still hashed directory paths, introduced
another lookup at admission and duplicated parent and depth storage.

The wider fixture had 16 branches, each with 24 subdirectories containing
six files and one shared hard link. A 24-pair rerun on this fixture measured
32.96 → 33.85 ms and 28.12 → 28.85 ms on the test server and Ganesha.
Separate 24-pair client CPU medians increased from 22.21 to 22.87 ms and
22.14 to 22.80 ms. The 50-level fixture had 12 files per level.
All 14 du traversal tests passed. Reconsider numbering if a backend can
supply IDs directly and eliminate the application's path lookup.

A further 12-pair run requiring the direct-client RPC counter on every du
invocation confirmed the decision. Client CPU times on the wide fixture were
21.71 → 22.55 ms and 22.11 → 23.05 ms. Wall times were 32.45 → 33.04 ms
and 27.95 → 28.50 ms.

## Round 9 decision

Keep the two application-specific queues. The experimental C SDK queue
borrowed paths, cursor slots and row counters, staged up to 24 directories
per group, rejected duplicate cursor owners and submitted one bounded
listing per group. The applications owned the resulting rows. This preserved
independent consumption without a second copy. It saved 13 lines in rsync
and 18 in Git but added 63 lines to the header. The application still had
to own its byte accounting, child selection, eviction and fallback.

The first version classified incomplete delivery as a connection failure
in Git. Separating dispatch errors from local validation failures restored
group-only retry. The corrected prototype passed both ports' parity tests.
Git's queue measurements use count-objects -v to isolate enumeration.
The table shows medians of 12 pairs in milliseconds.

| Workload | Test server | Ganesha | Delayed test server | Delayed Ganesha |
|---|---:|---:|---:|---:|
| rsync, 60 directories | 46.31 → 48.63 | 42.35 → 51.13 | 63.26 → 81.59 | 59.80 → 60.61 |
| rsync, 400 directories | 61.39 → 62.38 | 57.44 → 66.24 | 109.52 → 104.58 | 106.71 → 100.30 |
| Git, 256 fanouts | 28.36 → 28.98 | — | 63.50 → 63.81 | — |

Client CPU on the wide rsync fixture was 29.33 → 30.28 ms and
29.43 → 29.53 ms. Neither port showed a consistent benefit. The shared
completion check from round 3 remains useful without coupling retry policy
to callback selection or fixing queue capacity in the SDK.

## Port size and compatibility

Across rounds 1–7, the upstream-relative production source diffs shrank
by 86 net lines in coreutils and 97 in findutils. Git grew by 69 and rsync
by 13. These counts cover Rust and C source and headers, excluding separate
test, support and contrib trees. Inline Rust tests are included. The C ports
retain compatibility with the older headers and runtime. Git gains
independent per-file outcomes and direct indexing while supporting the
previous path-based callback. Temporary Rust dependency paths must be
replaced when the crates are published.

## Final comparison

The retained builds were compared with the original binaries. The first
five rows use ten pairs after compilation finished, with direct-client
RPC diagnostics enabled. The Git fsck row uses three pairs, with prefetch
enabled and the indexed callback confirmed in the final build. The Git
measurements came from a separate pass that began during port testing.

| Workload | Test server | Ganesha | Delayed test server | Delayed Ganesha |
|---|---:|---:|---:|---:|
| cp | 36.96 → 37.60 | 38.47 → 38.60 | 54.00 → 57.12 | 54.58 → 55.10 |
| ls | 24.84 → 24.33 | 52.38 → 51.00 | 41.36 → 41.02 | 157.33 → 155.44 |
| find | 32.66 → 33.55 | 32.28 → 32.56 | 118.07 → 118.12 | 116.26 → 118.61 |
| du | 20.69 → 20.62 | 17.22 → 17.73 | 37.38 → 38.17 | 35.52 → 34.87 |
| rsync | 45.82 → 56.16 | 44.13 → 42.49 | 72.10 → 62.63 | 80.63 → 79.68 |
| Git fsck | 1674 → 1433 | — | 1850 → 1761 | — |

A separate 40-pair rsync run gave native medians of 52.13 → 47.18 ms
and 42.56 → 43.06 ms. Client CPU medians over 20 pairs were
19.66 → 19.62 ms and 19.84 → 19.80 ms. The variability limits conclusions
about rsync wall time. The Rust changes primarily simplify application code.
In particular, the small increases for find and cp merit release-profile
testing before drawing performance conclusions.

Both original and final Git fsck runs on Ganesha retried all 11 fanout
groups through the native filesystem. The names-only prune-packed -n
workload did use direct listing. Its round 9 queue comparison over eight
pairs was 19.29 → 19.25 ms native and 54.65 → 55.69 ms delayed.
It does not exercise whole-file prefetch.
