//! Read-only probe driven by test/vfsi/failover.py in the companion checkout.
#[cfg(not(target_os = "linux"))]
fn main() {
    panic!("Linux required")
}
#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::{
        io::{self, BufRead, Write},
        time::Duration,
    };
    use vfsi_seaweedfs::{ReadPolicy, ScalarExt, SeaweedFs, VfsiExt, api::ReadOp};
    let expected = std::fs::read("expected.bin")?;
    let fs = SeaweedFs::builder("127.0.0.1:28891")
        .fallback_filer("127.0.0.1:28892")
        .read_only()
        .root("/probe")
        .read_policy(ReadPolicy {
            timeout: Duration::from_secs(6),
            metadata_timeout: Duration::from_secs(6),
            ..Default::default()
        })
        .connect()?;
    let file = fs.open("data")?;
    let cached = SeaweedFs::builder("127.0.0.1:28891")
        .read_only()
        .cache(16 << 20, Duration::from_secs(180))
        .connect()?;
    assert_eq!(cached.read("/probe/data")?, expected);
    let pinned = cached.open("/probe/data")?;
    let hot = || cached.vread_ops([ReadOp::range(&pinned, 73, 128)], Default::default());
    assert_eq!(hot()?[0].data().unwrap(), &expected[73..201]);
    let watched = SeaweedFs::builder("127.0.0.1:28891")
        .fallback_filer("127.0.0.1:28892")
        .read_only()
        .root("/probe")
        .cache(1 << 20, Duration::from_secs(300))
        .watch_metadata()
        .connect()?;
    assert_eq!(watched.read("marker")?, b"before");
    for line in io::stdin().lock().lines() {
        let cmd = line?;
        match cmd.as_str() {
            "healthy" | "degraded" => {
                assert_eq!(fs.read("data")?, expected);
                assert_eq!(fs.list("/")?.len(), 2);
                let parts = fs.vread_ops(
                    [ReadOp::range(&file, 23, expected.len())],
                    Default::default(),
                )?;
                assert_eq!(parts[0].data().unwrap(), &expected[23..]);
                assert!(parts[0].eof());
            }
            "changed" | "again" => {
                let until = std::time::Instant::now() + Duration::from_secs(23);
                while watched.read("marker")? != cmd.as_bytes() {
                    assert!(std::time::Instant::now() < until, "stale after failover");
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
            "no-data" => {
                assert_eq!(hot()?[0].data().unwrap(), &expected[73..201]);
                assert!(
                    cached
                        .vread_ops([ReadOp::range(&pinned, 701, 128)], Default::default())
                        .is_err()
                );
                let error = fs
                    .vread_ops([ReadOp::range(&file, 0, 128)], Default::default())
                    .unwrap_err();
                assert_ne!(error.cause().kind(), io::ErrorKind::NotFound);
            }
            "no-filer" => {
                use vfsi_seaweedfs::{Vfsi, api::Target};
                let rows = fs.vattrs_each(
                    &[
                        Target::Path("data".as_ref()),
                        Target::Opened(&file),
                        Target::Path("../invalid".as_ref()),
                    ],
                    Default::default(),
                )?;
                assert_eq!(rows.len(), 3);
                assert_ne!(
                    rows[0].as_ref().unwrap_err().cause().kind(),
                    io::ErrorKind::NotFound
                );
                assert_eq!(rows[1].as_ref().unwrap().len(), Some(expected.len() as u64));
                assert_eq!(
                    rows[2].as_ref().unwrap_err().cause().kind(),
                    io::ErrorKind::InvalidInput
                );
                // A failed first RPC cannot erase a later local root,
                // a cached entry, or an independently validated failure.
                let mut paths = vec!["/not-cached"; 256];
                paths.extend(["/", "/probe/data", "../bad"]);
                let attrs = cached.vattrs_each(&paths, Default::default())?;
                assert_eq!(attrs.len(), paths.len());
                assert!(attrs[..256].iter().all(Result::is_err));
                assert!(attrs[256].as_ref().unwrap().is_dir());
                assert_eq!(
                    attrs[257].as_ref().unwrap().len(),
                    Some(expected.len() as u64)
                );
                assert_eq!(
                    attrs[258].as_ref().unwrap_err().cause().kind(),
                    io::ErrorKind::InvalidInput
                );
                let reads = cached.vread_each(&["/not-cached", "/probe/data"])?;
                assert!(reads[0].is_err());
                assert_eq!(reads[1].as_ref().unwrap(), &expected);
                let error = fs.list("/").unwrap_err();
                assert_ne!(error.kind(), io::ErrorKind::NotFound);
                fs.vclose([file])?;
                println!("ok {cmd}");
                return Ok(());
            }
            _ => return Err("unknown probe command".into()),
        }
        println!("ok {cmd}");
        io::stdout().flush()?;
    }
    Err("probe stopped early".into())
}
