#[cfg(not(target_os = "linux"))]
fn main() {}
#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::time::Instant;
    use vfsi_seaweedfs::{ScalarExt, SeaweedFs, VfsiExt};
    let args: Vec<_> = std::env::args().collect();
    let [_, action, address, dir, n, size, repeats] = args.as_slice() else {
        return Err("seed|bench|cached ADDRESS DIR COUNT SIZE REPEATS".into());
    };
    let n = n.parse::<usize>()?;
    let size = size.parse::<usize>()?;
    let repeats = repeats.parse::<usize>()?;
    if n == 0 || size == 0 || repeats == 0 || repeats.checked_add(3).is_none() {
        return Err("expected positive count, size, and repeat count with room for warmups".into());
    }
    let (fs, method) = if action == "cached" {
        (
            SeaweedFs::builder(address)
                .cache(64 << 20, std::time::Duration::from_secs(30))
                .connect()?,
            "cached",
        )
    } else {
        (SeaweedFs::connect(address)?, "rust")
    };
    let paths: Vec<_> = (0..n).map(|i| format!("{dir}/f{i:05}")).collect();
    let data: Vec<Vec<u8>> = (0..n)
        .map(|i| (0..size).map(|j| (i * 17 + j * 31) as u8).collect())
        .collect();
    if action == "seed" {
        fs.mkdir(dir)?;
        fs.vwrite(&paths.iter().zip(&data).collect::<Vec<_>>())?;
        return Ok(());
    }
    assert!(action == "bench" || action == "cached");
    for op in ["attrs", "list", "read"] {
        for r in 0..repeats + 3 {
            let now = Instant::now();
            let elapsed = match op {
                "attrs" => {
                    let a = fs.vattrs(&paths)?;
                    let t = now.elapsed();
                    assert_eq!(a.len(), n);
                    assert!(a.iter().all(|v| v.len() == Some(size as u64)));
                    t
                }
                "list" => {
                    let d = fs.vlist(&[dir])?;
                    let t = now.elapsed();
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
                    let t = now.elapsed();
                    assert_eq!(result, data);
                    t
                }
            };
            if r >= 3 {
                println!("{method},{op},{n},{size},{},{}", r - 3, elapsed.as_micros());
            }
        }
    }
    Ok(())
}
