use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use vnfs::VfsiExt;
use vnfs::directory::{Attributes, WalkControl, WalkOptions};
use walkdir::WalkDir;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    if args.len() != 5 {
        return Err("usage: run.sh SERVER MOUNT EXPORT_RELATIVE_TREE ROUNDS".into());
    }
    let rounds: usize = args[4].parse()?;
    if rounds == 0 || rounds.is_multiple_of(2) {
        return Err("choose an odd, positive number of rounds".into());
    }
    let rel = Path::new(&args[3]);
    if rel.as_os_str().is_empty()
        || !rel
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
    {
        return Err("choose a nonempty tree relative to the export root".into());
    }
    let native = Path::new("/").join(rel);
    let mounted = Path::new(&args[2]).join(rel);
    let metrics = vnfs::nfs::Telemetry::default();
    let fs = vnfs::nfs::Nfs::builder(&args[1])
        .root("/")
        .telemetry(metrics.clone())
        .connect()?;
    for sizes in [false, true] {
        println!("{}", if sizes { "file sizes" } else { "entry types" });

        let options = WalkOptions::tree().with_fields(if sizes {
            Attributes::SIZE
        } else {
            Attributes::MODE
        });
        let run =
            |direct: bool, visit: &mut dyn FnMut(&Path, bool, bool, Option<u64>)| -> Result<()> {
                if direct {
                    fs.walk(&native, options, |event| {
                        visit(
                            event
                                .entry
                                .path()
                                .strip_prefix(&native)
                                .map_err(std::io::Error::other)?,
                            event.entry.attrs().is_dir(),
                            event.entry.attrs().is_symlink(),
                            if sizes && event.entry.attrs().is_file() {
                                Some(
                                    event
                                        .entry
                                        .attrs()
                                        .len()
                                        .ok_or(std::io::ErrorKind::Unsupported)?,
                                )
                            } else {
                                None
                            },
                        );
                        Ok(WalkControl::Continue)
                    })?;
                } else {
                    for item in WalkDir::new(&mounted).min_depth(1).follow_root_links(false) {
                        let item = item?;
                        visit(
                            item.path().strip_prefix(&mounted)?,
                            item.file_type().is_dir(),
                            item.file_type().is_symlink(),
                            if sizes && item.file_type().is_file() {
                                Some(item.metadata()?.len())
                            } else {
                                None
                            },
                        );
                    }
                }
                Ok(())
            };
        let snapshot = |direct| -> Result<Vec<(PathBuf, bool, bool, Option<u64>)>> {
            let mut entries = Vec::new();
            run(direct, &mut |path, dir, link, size| {
                entries.push((path.to_owned(), dir, link, size))
            })?;
            entries.sort_unstable();
            Ok(entries)
        };
        let expected = snapshot(false)?;
        if expected.is_empty() || snapshot(true)? != expected {
            return Err("empty or mismatched trees".into());
        }
        let baseline = metrics.snapshot();
        let mut times: [Vec<Duration>; 4] = std::array::from_fn(|_| Vec::with_capacity(rounds));
        for i in 0..rounds {
            for direct in [i % 2 == 0, i % 2 != 0] {
                let mut count = 0;
                let before = metrics.snapshot();
                let start = Instant::now();
                run(direct, &mut |path, dir, link, size| {
                    std::hint::black_box((path, dir, link, size));
                    count += 1;
                })?;
                let elapsed = start.elapsed();
                times[direct as usize].push(elapsed);
                if direct {
                    let rpc = Duration::from_nanos(metrics.snapshot().rpc_nanos - before.rpc_nanos);
                    times[2].push(rpc);
                    times[3].push(
                        elapsed
                            .checked_sub(rpc)
                            .ok_or("RPC time exceeds walk duration")?,
                    );
                }
                assert_eq!(count, expected.len());
            }
        }
        let current = metrics.snapshot();
        let calls = current.calls - baseline.calls;
        println!("vNFS RPCs per walk: {:.2}", calls as f64 / rounds as f64);
        if std::env::var_os("WALK_SAMPLES").is_some() {
            println!("round,walkdir_ns,vnfs_ns,rpc_ns,outside_rpc_ns");
            for i in 0..rounds {
                let [kernel, total, rpc, outside] = times.each_ref().map(|v| v[i].as_nanos());
                println!("{i},{kernel},{total},{rpc},{outside}");
            }
        }
        for (label, mut samples) in ["walkdir", "vnfs", "inside RPCs", "outside RPCs"]
            .into_iter()
            .zip(times)
        {
            samples.sort_unstable();
            println!(
                "{label}: {} entries, median {:.3} ms",
                expected.len(),
                samples[rounds / 2].as_secs_f64() * 1000.
            );
        }
    }
    Ok(())
}
