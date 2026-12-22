#![cfg(windows)]
mod support;
use std::{fs, io};
use vfsi_sync::{Adb, ExtentPair, backend::VectorBackend};
use vfsi_windows::{WindowsBackend, WindowsIo, api::CopyOptions, vcopy, vcopy_each};

#[test]
fn truncate_alias_and_siblings() -> io::Result<()> {
    let tmp = support::TempDir::new()?;
    let src = tmp.0.join("source");
    let dst = tmp.0.join("destination");
    let alias = tmp.0.join("alias");
    fs::write(&src, b"0123456789")?;
    fs::hard_link(&src, &alias)?;
    fs::write(&dst, b"stale tail data")?;
    let mut fs = WindowsBackend::process(WindowsIo);
    let results = fs.copy_data_with_counts(&[
        ExtentPair::from_os_paths(&src, 0, &alias, 1, Some(8)),
        ExtentPair::from_os_paths(&src, 4, &dst, 2, Some(3)),
    ])?;
    assert_eq!(
        results[0].as_ref().unwrap_err().cause().kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(fs::read(&src)?, b"0123456789");
    assert_eq!(results[1].as_ref().unwrap(), &3);
    assert_eq!(fs::read(&dst)?, b"st456");
    let slots = vcopy_each(
        &[(&tmp.0.join("missing"), &dst), (&src, &dst)],
        CopyOptions::default(),
    )?;
    assert!(slots[0].is_err());
    assert!(slots[1].is_ok());
    assert_eq!(fs::read(&dst)?, b"0123456789");
    fs::write(&src, [])?;
    vcopy(&[(&src, &dst)]).unwrap();
    assert!(fs::read(&dst)?.is_empty());
    Ok(())
}
#[test]
fn patterned_blocks() -> io::Result<()> {
    let tmp = support::TempDir::new()?;
    let path = tmp.0.join("blocks");
    let mut pattern = Adb::blocknum_only(path.to_str().unwrap(), 0, 16, 2, 0, 7);
    pattern.adb_reloff_pattern = Some(8);
    pattern.adb_pattern_data = b"data".to_vec();
    let mut fs = WindowsBackend::process(WindowsIo);
    assert_eq!(fs.vwrite_adb_impl(&[pattern])?, [2]);
    let bytes = fs::read(path)?;
    assert_eq!(&bytes[..8], &7u64.to_be_bytes());
    assert_eq!(&bytes[16..24], &8u64.to_be_bytes());
    assert_eq!(&bytes[24..], b"data");
    Ok(())
}
