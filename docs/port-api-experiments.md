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
1 ms per server response chunk. Compare within a column only. Git fell back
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
