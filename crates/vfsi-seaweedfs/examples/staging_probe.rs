//! Internal validation client for the disposable test/vfsi/staging.py cluster.
#[cfg(not(target_os = "linux"))]
fn main() {
    panic!("requires Linux");
}

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::{io::ErrorKind, num::NonZeroUsize};
    use vfsi_seaweedfs::{ScalarExt, SeaweedFs, VfsiExt, api::*};

    // Require the staging runner's isolated network and reference data.
    let devices = std::fs::read_to_string("/proc/net/dev")?;
    let interfaces = devices
        .lines()
        .skip(2)
        .filter_map(|s| s.split_once(':').map(|(name, _)| name.trim()))
        .collect::<Vec<_>>();
    if interfaces != ["lo"] || std::env::var_os("VFSI_STAGE_ID").is_none() {
        return Err("requires private loopback-only staging cluster".into());
    }
    let expected = std::fs::read("data")?;
    let large = std::fs::read("large")?;
    let offset = 101_u64 << 30;
    let writer = SeaweedFs::builder("127.0.0.1:28891")
        .root("/probe")
        .connect()?;
    let sparse = writer.open_with(
        "sparse",
        OpenOptions::new().with_create_new(true).with_write(true),
    )?;
    writer.vwrite_ops([WriteOp::at(&sparse, offset, b"end")], Default::default())?;
    writer.vclose([sparse])?;
    let reader = SeaweedFs::builder("127.0.0.1:28892")
        .read_only()
        .root("/probe")
        .connect()?;
    let names = ["large", "missing", "data", "large"];
    let rows = reader.vread_each(&names)?;
    assert_eq!(rows.len(), names.len());
    assert_eq!(
        rows[1].as_ref().unwrap_err().cause().kind(),
        ErrorKind::NotFound
    );
    for (i, want) in [(0, &large), (2, &expected), (3, &large)] {
        assert!(rows[i].as_ref().unwrap() == want);
    }
    let pages = reader.vlist_with(
        &["/"],
        ListDirOptions::new().with_page_size(NonZeroUsize::MIN),
    )?;
    let mut files = pages[0]
        .entries
        .iter()
        .map(|e| {
            (
                e.file_name().unwrap().to_str().unwrap(),
                e.attrs().len().unwrap(),
            )
        })
        .collect::<Vec<_>>();
    files.sort_unstable();
    assert_eq!(
        files,
        [
            ("data", expected.len() as u64),
            ("large", large.len() as u64),
            ("sparse", offset + 3)
        ]
    );
    let sparse = reader.open("sparse")?;
    let reads = reader.vread_ops(
        [
            ReadOp::range(&sparse, 0, 8),
            ReadOp::range(&sparse, offset - 2, 10),
            ReadOp::range(&sparse, offset + 3, 1),
        ],
        Default::default(),
    )?;
    assert_eq!(reads.len(), 3);
    assert_eq!(reads[0].data().unwrap(), &[0; 8]);
    assert!(!reads[0].eof());
    assert_eq!(reads[1].data().unwrap(), b"\0\0end");
    assert!(reads[1].eof());
    assert!(reads[2].data().unwrap().is_empty() && reads[2].eof());
    reader.vclose([sparse])?;
    Ok(())
}
