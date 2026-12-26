//! Persistent read-only client for test/vfsi/fault_matrix.py.
#[cfg(not(target_os = "linux"))]
fn main() {
    panic!("Requires Linux")
}

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::{
        io::{self, BufRead, ErrorKind, Write},
        time::Duration,
    };
    use vfsi_seaweedfs::{Metrics, ReadPolicy, ScalarExt, SeaweedFs, VfsiExt, api::*};

    if std::env::var_os("VFSI_STAGE_ID").is_none() {
        return Err("requires isolated staging cluster".into());
    }
    let expected = std::fs::read("data")?;
    let metrics = Metrics::default();
    let client = SeaweedFs::builder("127.0.0.1:28891")
        .root("/probe")
        .fallback_filer("127.0.0.1:28892")
        .read_only()
        .metrics(metrics.clone())
        .read_policy(ReadPolicy {
            timeout: Duration::from_secs(6),
            metadata_timeout: Duration::from_secs(25),
            max_refreshes: 0,
            ..Default::default()
        })
        .connect()?;
    let pinned = client.open("marker")?;
    for line in io::stdin().lock().lines() {
        let line = line?;
        let before = metrics.snapshot();
        match line.as_str() {
            "before" | "after" => {
                let bytes = client.vread_each(&["marker"])?;
                assert_eq!(bytes[0].as_ref().unwrap(), line.as_bytes());
                match client.vread_ops([ReadOp::range(&pinned, 0, 20)], Default::default()) {
                    Ok(rows) => assert_eq!(rows[0].data().unwrap(), b"before"),
                    Err(err)
                        if line == "after"
                            && err.cause().kind() == ErrorKind::StaleNetworkFileHandle => {}
                    Err(err) => return Err(err.into()),
                }
            }
            "healthy" | "no-data" | "no-filer" => match client.vread_each(&["data", "missing"]) {
                Err(err) if line == "no-filer" => assert_ne!(err.kind(), ErrorKind::NotFound),
                Err(err) => return Err(err.into()),
                Ok(rows) => {
                    assert_eq!(rows.len(), 2);
                    if line == "healthy" {
                        assert!(rows[0].as_ref().unwrap() == &expected);
                    } else {
                        assert_ne!(
                            rows[0].as_ref().unwrap_err().cause().kind(),
                            ErrorKind::NotFound
                        );
                    }
                    assert_eq!(
                        rows[1].as_ref().unwrap_err().cause().kind() == ErrorKind::NotFound,
                        line != "no-filer",
                        "unexpected lookup outcome {:?}",
                        rows[1].as_ref().err()
                    );
                }
            },
            _ => return Err("unexpected probe".into()),
        }
        let after = metrics.snapshot();
        println!(
            "{}",
            serde_json::json!({
                "filer": after.filer - before.filer,
                "volume": after.volume - before.volume,
                "volume_retries": after.volume_retries - before.volume_retries,
                "route_refreshes": after.route_refreshes - before.route_refreshes,
                "failovers": after.filer_failovers - before.filer_failovers,
            })
        );
        io::stdout().flush()?;
    }
    client.vclose([pinned])?;
    Ok(())
}
