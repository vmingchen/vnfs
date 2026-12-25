//! Run against a disposable, writable filer only.
use std::time::Instant;
use vfsi_seaweedfs::{Metrics, ScalarExt, SeaweedFs, VfsiExt, api::*};
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let metrics = Metrics::default();
    let fs = SeaweedFs::builder(std::env::var("VFSI_SEAWEEDFS")?)
        .metrics(metrics.clone())
        .connect()?;
    let root = format!("/vfsi-write-{}", std::process::id());
    fs.mkdir(&root)?;
    let path = format!("{root}/file");
    let mut expected = vec![42u8; 8 << 20];

    println!("operation,us,volume_gets");
    for round in 0..6 {
        let patch = vec![77 + round; 4096];
        expected.truncate(8 << 20);
        expected.fill(42 + round);
        let before = metrics.volume_gets();
        let now = Instant::now();
        fs.write(&path, &expected)?;
        let elapsed = now.elapsed().as_micros();
        let reads = metrics.volume_gets() - before;
        assert!(fs.read(&path)? == expected);
        println!("replace,{elapsed},{reads}");
        let files = fs.vopen_with(
            &[&path],
            OpenOptions::new().with_read(true).with_write(true),
        )?;
        for (name, at) in [("overwrite", (4 << 20) - 2048), ("append", 8 << 20)] {
            let gets = metrics.volume_gets();
            let now = Instant::now();
            fs.vwrite_ops([WriteOp::at(&files[0], at, &patch)], Default::default())?;
            let elapsed = now.elapsed().as_micros();
            let reads = metrics.volume_gets() - gets;
            let start = at as usize;
            expected.resize(expected.len().max(start + patch.len()), 0);
            expected[start..start + patch.len()].copy_from_slice(&patch);
            assert!(fs.read(&path)? == expected);
            println!("{name},{elapsed},{reads}");
        }
        fs.vclose(files)?;
    }
    fs.remove_tree(root)?;
    Ok(())
}
