//! Run with cargo run --release -p vfsi-cache --example posix -- <disk directory>.
#[cfg(not(target_os = "linux"))]
fn main() {}
#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::{path::PathBuf, time::Instant};
    use vfsi_cache::{Cache, Consistency, Stats};
    use vfsi_core::api::*;

    fn cpu() -> (i64, i64) {
        let mut r = std::mem::MaybeUninit::uninit();
        // SAFETY: getrusage fills this buffer on success.
        let r = unsafe {
            assert_eq!(libc::getrusage(libc::RUSAGE_SELF, r.as_mut_ptr()), 0);
            r.assume_init()
        };
        (
            (r.ru_utime.tv_sec + r.ru_stime.tv_sec) * 1_000_000
                + r.ru_utime.tv_usec
                + r.ru_stime.tv_usec,
            r.ru_maxrss,
        )
    }
    fn bench<F: Vfsi>(
        fs: &F,
        paths: &[PathBuf],
        name: &str,
        offset: u64,
        len: usize,
        stats: impl Fn() -> Stats,
    ) {
        let mut files = Vec::new();
        for phase in 0..10 {
            if phase == 5 {
                fs.vclose(&mut files).unwrap();
                files.clear()
            }
            let before = stats();
            let cpu0 = cpu().0;
            let start = Instant::now();
            if files.is_empty() {
                files = fs.vopen(paths).unwrap();
            }
            let open = start.elapsed().as_nanos();
            let time = Instant::now();
            let rows = fs
                .vread_ops(
                    files.iter().map(|f| ReadOp::range(f, offset, len)),
                    ReadOptions::new(),
                )
                .unwrap();
            let elapsed = time.elapsed().as_nanos();
            let (usage, rss) = cpu();
            let after = stats();
            for (i, r) in rows.iter().enumerate() {
                assert_eq!(r.bytes_read(), len);
                assert!(
                    r.data()
                        .unwrap()
                        .iter()
                        .enumerate()
                        .all(|(j, b)| *b == ((i + j + offset as usize) % 251) as u8)
                );
            }
            let raw = matches!(name, "raw" | "bypass");
            let source = if raw {
                paths.len() as u64
            } else {
                after.source_reads - before.source_reads
            };
            let bytes = if raw {
                (paths.len() * len) as u64
            } else {
                after.source_bytes - before.source_bytes
            };
            println!(
                "{name},{offset},{len},{phase},{open},{elapsed},{},{rss},{source},{bytes},{},{},{},{},{},{},{}",
                usage - cpu0,
                after.validations - before.validations,
                after.hits - before.hits,
                after.local_read_bytes - before.local_read_bytes,
                after.stored_bytes - before.stored_bytes,
                after.disk_bytes,
                after.peak_metadata_bytes,
                after.source_batches - before.source_batches
            );
        }
        fs.vclose(files).unwrap();
    }
    let base = std::env::args_os()
        .nth(1)
        .expect("provide a private directory on local disk");
    let dir = tempfile::tempdir_in(base)?;
    let paths = (0..16)
        .map(|i| {
            let path = dir.path().join(i.to_string());
            std::fs::write(
                &path,
                (0..(1 << 20))
                    .map(|j| ((i + j) % 251) as u8)
                    .collect::<Vec<_>>(),
            )
            .unwrap();
            path
        })
        .collect::<Vec<_>>();
    println!(
        "mode,offset,length,pass,open_ns,read_ns,cpu_us,maxrss_kib,source_reads,source_bytes,probes,hits,local_bytes,fill_bytes,disk_bytes,peak_bitmap_bytes,miss_batches"
    );
    for (off, len) in [(0, 1024), (539, 1024), (0, 4096), (539, 4096), (0, 1 << 20)] {
        bench(
            &vfsi_posix::local(),
            &paths,
            "raw",
            off,
            len,
            Stats::default,
        );
        for (name, unit, extra) in [
            ("bypass", 4096, 0),
            ("exact4", 4096, 0),
            ("aligned4", 4096, 1 << 22),
            ("exact64", 65536, 0),
            ("aligned64", 65536, 1 << 22),
        ] {
            let cache = Cache::builder()
                .directory(dir.path().join("store"))
                .consistency(Consistency::Immutable)
                .max_disk_bytes(64 << 20)
                .block_size(unit)
                .max_speculative_bytes(extra)
                .build(vfsi_posix::local())?
                .bypass(name == "bypass");
            bench(&cache, &paths, name, off, len, || cache.stats());
        }
    }
    Ok(())
}
