#[cfg(not(target_os = "linux"))]
fn main() {}
#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::time::Instant;
    use vfsi_seaweedfs::{ScalarExt, SeaweedFs, VfsiExt};
    let args: Vec<_> = std::env::args().collect();
    let [_, action, address, dir, n, size, repeats] = args.as_slice() else {
        return Err("seed|bench|cached|watched ADDRESS DIR COUNT SIZE REPEATS".into());
    };
    let n = n.parse::<usize>()?;
    let size = size.parse::<usize>()?;
    let repeats = repeats.parse::<usize>()?;
    if n == 0 || size == 0 || repeats == 0 || repeats.checked_add(3).is_none() {
        return Err("expected positive count, size, and repeat count with room for warmups".into());
    }
    let width = std::env::var("VFSI_WIDTH").map_or(Ok(32), |v| v.parse::<usize>())?;
    let builder = if std::env::var_os("VFSI_WIDTH").is_some() {
        SeaweedFs::builder(address).read_policy(vfsi_seaweedfs::ReadPolicy {
            concurrency: width,
            ..Default::default()
        })
    } else {
        SeaweedFs::builder(address)
    };
    let metrics = vfsi_seaweedfs::Metrics::default();
    let counts = std::env::var("VFSI_COUNTS").as_deref() == Ok("1");
    let builder = if counts {
        builder.metrics(metrics.clone())
    } else {
        builder
    };
    let snapshot = || (metrics.filer_calls(), metrics.volume_gets());
    let suffix = |(f, v)| {
        if counts {
            format!(
                ",{},{}",
                metrics.filer_calls() - f,
                metrics.volume_gets() - v
            )
        } else {
            String::new()
        }
    };
    let (fs, method) = match action.as_str() {
        "seed" => (builder.connect()?, "rust"),
        "bench" => (builder.read_only().connect()?, "rust"),
        "cached" => (
            builder
                .read_only()
                .cache(64 << 20, std::time::Duration::from_secs(30))
                .connect()?,
            "cached",
        ),
        "watched" => (
            builder
                .read_only()
                .cache(64 << 20, std::time::Duration::from_secs(30))
                .watch_metadata()
                .connect()?,
            "watched",
        ),
        _ => return Err("expected seed, bench, cached or watched".into()),
    };
    let paths: Vec<_> = (0..n).map(|i| format!("{dir}/f{i:05}")).collect();
    let data: Vec<Vec<u8>> = (0..n)
        .map(|i| {
            (0..size)
                .map(|j| {
                    (i * 17
                        + j * 31
                        + if size == 16 << 20 {
                            (j >> 12) + (j >> 20)
                        } else {
                            0
                        }) as u8
                })
                .collect()
        })
        .collect();
    if action == "seed" {
        fs.mkdir(dir)?;
        fs.vwrite(&paths.iter().zip(&data).collect::<Vec<_>>())?;
        return Ok(());
    }
    let case = std::env::var("VFSI_CASE").unwrap_or_default();
    if matches!(case.as_str(), "random" | "sequential" | "hot") {
        use vfsi_seaweedfs::api::ReadOp;
        if n != 1 || size != 16 << 20 {
            return Err("range fixture requires a single 16 MiB file".into());
        }
        let file = fs.open(&paths[0])?;
        let len = if case != "sequential" {
            4096
        } else {
            128 << 10
        };
        for r in 0..repeats + 3 {
            let offsets: Vec<_> = (0..16)
                .map(|j| {
                    let index = if case == "hot" {
                        j
                    } else {
                        (16 * r + j) % (size / len)
                    };
                    len * if case != "sequential" {
                        (index * 1367 + 37) % (size / len)
                    } else {
                        index
                    }
                })
                .collect();
            let before = snapshot();
            let now = Instant::now();
            let result = fs.vread_ops(
                offsets
                    .iter()
                    .map(|&off| ReadOp::range(&file, off as u64, len)),
                Default::default(),
            )?;
            let (elapsed, counts_text) = (now.elapsed(), suffix(before));
            assert_eq!(result.len(), offsets.len());
            for (part, off) in result.iter().zip(offsets) {
                assert_eq!(part.data().unwrap(), &data[0][off..off + len]);
            }
            if r >= 3 {
                println!(
                    "{method},{case},{n},{size},{},{}{}",
                    r - 3,
                    elapsed.as_micros(),
                    counts_text
                );
            }
        }
        return Ok(());
    }
    if !matches!(case.as_str(), "" | "attrs" | "list" | "read") {
        return Err("unknown VFSI_CASE".into());
    }
    for op in ["attrs", "list", "read"] {
        if !case.is_empty() && op != case {
            continue;
        }
        for r in 0..repeats + 3 {
            let before = snapshot();
            let now = Instant::now();
            let (elapsed, counts_text) = match op {
                "attrs" => {
                    let a = fs.vattrs(&paths)?;
                    let t = (now.elapsed(), suffix(before));
                    assert_eq!(a.len(), n);
                    assert!(a.iter().all(|v| v.len() == Some(size as u64)));
                    t
                }
                "list" => {
                    let d = fs.vlist(&[dir])?;
                    let t = (now.elapsed(), suffix(before));
                    assert_eq!(d[0].entries.len(), n);
                    for (i, e) in d[0].entries.iter().enumerate() {
                        assert_eq!(
                            e.path().file_name(),
                            std::path::Path::new(&paths[i]).file_name()
                        );
                    }
                    t
                }
                _ => {
                    let result = fs.vread(&paths)?;
                    let t = (now.elapsed(), suffix(before));
                    assert_eq!(result, data);
                    t
                }
            };
            if r >= 3 {
                println!(
                    "{method},{op},{n},{size},{},{}{}",
                    r - 3,
                    elapsed.as_micros(),
                    counts_text
                );
            }
        }
    }
    Ok(())
}
