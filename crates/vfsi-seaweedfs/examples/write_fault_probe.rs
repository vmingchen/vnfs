//! Persistent writer for the disposable, loopback-only fault fixture.
#[cfg(not(target_os = "linux"))]
fn main() {
    panic!("requires Linux");
}

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::io::{BufRead, Write};
    use vfsi_seaweedfs::{Metrics, ScalarExt, SeaweedFs, VfsiExt, api::*};
    if std::env::var_os("VFSI_WRITE_FIXTURE").is_none()
        || std::fs::read_to_string("/proc/net/dev")?
            .lines()
            .skip(2)
            .filter_map(|s| s.split_once(':'))
            .map(|(n, _)| n.trim())
            .collect::<Vec<_>>()
            != ["lo"]
    {
        return Err("requires private staging namespace".into());
    }
    let stats = Metrics::default();
    let fs = SeaweedFs::builder("127.0.0.1:28891")
        .root("/probe")
        .metrics(stats.clone())
        .connect()?;
    let file = fs.open_with(
        "write-fault",
        OpenOptions::new().with_write(true).with_create(true),
    )?;
    for (n, command) in std::io::stdin().lock().lines().enumerate() {
        let command = command?;
        let data = vec![n as u8; 256 << 10];
        let before = stats.snapshot();
        let result = fs.vwrite_ops([WriteOp::at(&file, 0, &data)], Default::default());
        let after = stats.snapshot();
        let publishes = after.publications - before.publications;
        let uploads = after.upload_attempts - before.upload_attempts;
        if publishes > 1 || uploads > 1 {
            return Err("unexpected replay".into());
        }
        match command.as_str() {
            "write" => {
                result.as_ref().map_err(|err| err.to_string())?;
                assert_eq!(fs.read("write-fault")?, data);
            }
            "reject" if result.is_err() => (),
            "attempt" => (),
            _ => return Err("unexpected successful write or invalid command".into()),
        }
        let (unknown, refresh_errors) = publication_failures(&before, &after);
        println!(
            "{}",
            serde_json::json!({
                "sequence": n, "committed": result.is_ok(), "uploads": uploads,
                "publications": publishes,
                "unknown": unknown,
                "refresh_errors": refresh_errors,
                "cleanup": after.discard_confirmed - before.discard_confirmed,
            })
        );
        std::io::stdout().flush()?;
    }
    fs.vclose([file])?;
    Ok(())
}

// Preserve the fixture's aggregate unknown outcome count. An acknowledged
// publication with an unverifiable result is unsafe to replay too.
#[cfg(target_os = "linux")]
fn publication_failures(
    before: &vfsi_seaweedfs::Snapshot,
    after: &vfsi_seaweedfs::Snapshot,
) -> (u64, u64) {
    let refresh = after.publication_refresh_errors - before.publication_refresh_errors;
    (
        after.publication_unknown - before.publication_unknown + refresh,
        refresh,
    )
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn distinguish_refresh_failure_from_missing_reply_per_command() {
    let mut before = vfsi_seaweedfs::Snapshot::default();
    before.publication_unknown = 3;
    before.publication_refresh_errors = 2;
    let mut after = before;
    assert_eq!(publication_failures(&before, &after), (0, 0));
    after.publication_refresh_errors += 1;
    assert_eq!(publication_failures(&before, &after), (1, 1));
    after = before;
    after.publication_unknown += 1;
    assert_eq!(publication_failures(&before, &after), (1, 0));
}
