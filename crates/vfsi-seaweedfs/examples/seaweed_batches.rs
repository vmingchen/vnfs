//! Round-trip and latency probe for a disposable filer. See test/vfsi/batches.py.
#[cfg(not(target_os = "linux"))]
fn main() {}
#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::time::Instant;
    use vfsi_seaweedfs::{Metrics, ScalarExt, SeaweedFs, VfsiExt, api::ReadOp};
    let args: Vec<_> = std::env::args().collect();
    let [_, address, root, action] = args.as_slice() else {
        return Err("expected ADDRESS ROOT seed|list|ranges|tree".into());
    };
    let dirs: Vec<_> = (0..128).map(|i| format!("{root}/d{i:03}")).collect();
    let files: Vec<_> = dirs.iter().map(|d| format!("{d}/file")).collect();
    let pattern: Vec<_> = (0..65536).map(|i| (i * 31 + i / 1024) as u8).collect();
    if action == "seed" {
        let fs = SeaweedFs::connect(address)?;
        fs.mkdir(root)?;
        fs.vmkdir(&dirs)?;
        fs.vwrite(
            &files
                .iter()
                .map(|p| (p, pattern.as_slice()))
                .collect::<Vec<_>>(),
        )?;
        return Ok(());
    }
    let metrics = Metrics::default();
    let fs = SeaweedFs::builder(address)
        .read_only()
        .metrics(metrics.clone())
        .connect()?;
    let handle = if action == "ranges" {
        Some(fs.open(&files[0])?)
    } else {
        None
    };
    for sample in 0..6 {
        let calls = metrics.filer_calls();
        let gets = metrics.volume_gets();
        let now = Instant::now();
        let elapsed = match action.as_str() {
            "list" | "tree" => {
                let rows = if action == "list" {
                    fs.vlist(&dirs)?
                } else {
                    fs.tree(root)?
                };
                let elapsed = now.elapsed();
                assert_eq!(rows.len(), dirs.len() + usize::from(action == "tree"));
                let mut paths: Vec<_> = rows
                    .iter()
                    .flat_map(|listing| listing.entries.iter().map(|e| e.path()))
                    .collect();
                paths.sort();
                let mut expected: Vec<_> = files.iter().map(std::path::Path::new).collect();
                if action == "tree" {
                    expected.extend(dirs.iter().map(std::path::Path::new));
                    expected.sort();
                }
                assert_eq!(paths, expected);
                elapsed
            }
            "ranges" => {
                let h = handle.as_ref().unwrap();
                let reads = fs.vread_ops(
                    (0..64).map(|i| ReadOp::range(h, (i % 16) * 1024, 4096)),
                    Default::default(),
                )?;
                let elapsed = now.elapsed();
                assert_eq!(reads.len(), 64);
                for (i, r) in reads.iter().enumerate() {
                    let off = (i % 16) * 1024;
                    assert_eq!(r.data().unwrap(), &pattern[off..off + 4096]);
                }
                elapsed
            }
            _ => return Err("unknown action".into()),
        };
        if sample > 0 {
            println!(
                "{},{},{}",
                elapsed.as_micros(),
                metrics.filer_calls() - calls,
                metrics.volume_gets() - gets
            );
        }
    }
    Ok(())
}
