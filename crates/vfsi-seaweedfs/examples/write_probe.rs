//! Private protocol with the disposable SeaweedFS durability fixture.
#[cfg(not(target_os = "linux"))]
fn main() {
    panic!("requires Linux");
}

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::io::{BufRead, Write};
    use vfsi_seaweedfs::{ScalarExt, SeaweedFs, VfsiExt, api::*};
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
    if let Some(mode) = std::env::args().nth(1) {
        use vfsi_core::FailureState;
        let stats = vfsi_seaweedfs::Metrics::default();
        let fs = SeaweedFs::builder("127.0.0.1:28899")
            .metrics(stats.clone())
            .root("/probe")
            .connect()?;
        let file = fs.open_with(
            "journal",
            OpenOptions::new().with_write(true).with_append(true),
        )?;
        let errors = fs.vwrite_ops_each([WriteOp::at(&file, 0, b"!")], Default::default())?;
        assert_eq!(errors.len(), 1);
        let err = errors
            .into_iter()
            .next()
            .unwrap()
            .expect_err("injection ignored");
        if mode.starts_with("ttl-") {
            assert_eq!(err.state(), FailureState::Failed);
            assert_eq!(err.cause().kind(), std::io::ErrorKind::Unsupported);
        } else {
            assert_eq!(err.state(), FailureState::Unknown);
        }
        let counters = stats.snapshot();
        assert_eq!(counters.publications, u64::from(mode != "ttl-assign"));
        assert_eq!(
            counters.publication_unknown,
            u64::from(!mode.starts_with("ttl-"))
        );
        assert_eq!(counters.discard_attempts, u64::from(mode == "ttl-publish"));
        assert_eq!(counters.discard_confirmed, counters.discard_attempts);
        assert!(err.progress().is_none());
        fs.vclose([file])?;
        return Ok(());
    }
    let open = || {
        SeaweedFs::builder("127.0.0.1:28891")
            .root("/probe")
            .connect()
    };
    let mut fs = open()?;
    let mut other = open()?;
    let mut stale = None;
    let options = OpenOptions::new().with_read(true).with_write(true);
    for line in std::io::stdin().lock().lines() {
        let line = line?;
        let (action, n) = line.split_once(' ').ok_or("expected command and index")?;
        let n = n.parse::<u64>()?;
        let mut expected = format!("record-{n}:abcdefghijklmnop").into_bytes();
        match action {
            "commit" => {
                fs.write("journal", &expected)?;
                let file = fs.open_with("journal", options)?;
                let rival = other.open_with("journal", options)?;
                fs.vwrite_ops([WriteOp::at(&file, 2, b"XY")], Default::default())?;
                expected[2..4].copy_from_slice(b"XY");
                let conflict = other
                    .vwrite_ops([WriteOp::at(&rival, 1, b"z")], Default::default())
                    .expect_err("stale writer succeeded");
                if conflict.cause().kind() != std::io::ErrorKind::WouldBlock {
                    return Err(conflict.into());
                }
                fs.vclose([file])?;
                other.vclose([rival])?;
                assert_eq!(other.read("journal")?, expected);
            }
            "pin" => {
                stale = Some(fs.open_with("journal", options.with_append(true))?);
            }
            "reconnect" => {
                fs = open()?;
                other = open()?;
                expected[2..4].copy_from_slice(b"XY");
                assert_eq!(fs.read("journal")?, expected);
                stale = None;
            }
            "tree" => {
                fs.tree_builder("report")
                    .with_mode(TreeBuildMode::MergeReplace)
                    .add_copy("copy", "journal")
                    .add_writer("generated", |out| out.write_all(&expected))
                    .add_stream("stream", &expected[..])
                    .build()?;
                assert_eq!(other.read("report/generated")?, expected);
                assert_eq!(other.read("report/stream")?, expected);
                expected[2..4].copy_from_slice(b"XY");
                assert_eq!(other.read("report/copy")?, expected);
            }
            "append" => {
                let file = stale.take().ok_or("pin first")?;
                fs.vwrite_ops([WriteOp::at(&file, 0, b"!")], Default::default())?;
                fs.vclose([file])?;
                std::process::exit(75);
            }
            _ => return Err("unknown action".into()),
        }
        println!("{action} {n}");
        std::io::stdout().flush()?;
    }
    Ok(())
}
