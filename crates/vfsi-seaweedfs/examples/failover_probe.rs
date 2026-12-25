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
    for line in io::stdin().lock().lines() {
        let cmd = line?;
        match cmd.as_str() {
            "healthy" | "degraded" => {
                assert_eq!(fs.read("data")?, expected);
                assert_eq!(fs.list("/")?.len(), 1);
                let parts = fs.vread_ops(
                    [ReadOp::range(&file, 23, expected.len())],
                    Default::default(),
                )?;
                assert_eq!(parts[0].data().unwrap(), &expected[23..]);
                assert!(parts[0].eof());
            }
            "no-data" => {
                let error = fs
                    .vread_ops([ReadOp::range(&file, 0, 128)], Default::default())
                    .unwrap_err();
                assert_ne!(error.cause().kind(), io::ErrorKind::NotFound);
            }
            "no-filer" => {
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
