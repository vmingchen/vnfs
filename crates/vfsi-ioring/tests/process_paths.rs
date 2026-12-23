#![cfg(windows)]
mod support;
use std::{env, fs, path::Path};
use vfsi_ioring::{Options, VfsiExt};

// Keep this in its own test process because chdir affects all threads.
#[test]
fn reusable_ring_resolves_process_paths_at_lookup() -> Result<(), Box<dyn std::error::Error>> {
    let original = env::current_dir()?;
    let root = support::tempdir()?;
    let child = root.path().join("child");
    fs::create_dir(&child)?;
    env::set_current_dir(root.path())?;
    let client = vfsi_ioring::new()?;
    client.vwrite(&[("data", "first"), ("child/data", "second")])?;
    let (measured, counters) = Options::default().build_with_telemetry()?;
    env::set_current_dir(&child)?;
    let absolute = root.path().join("data");
    let paths = [Path::new("data"), &absolute, Path::new("../data")];
    for fs in [&client, &measured] {
        assert_eq!(fs.vread_to_strings(&paths)?, ["second", "first", "first"]);
    }
    assert!(counters.snapshot().submissions > 0);
    env::set_current_dir(original)?;
    Ok(())
}
