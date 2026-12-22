//! Run with `cargo run -p vfsi-ioring --example ioring_batch`.
#[cfg(not(windows))]
fn main() {
    eprintln!("Run this example on Windows.");
}

#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::{env, fs, path::Path};
    use vfsi_ioring::{
        Options, VfsiExt,
        api::{OpenFlags, OpenOp, ReadOp, SyncMode, WriteOp},
        rooted_client,
    };

    fn round_trip(dir: &Path) -> Result<(), Box<dyn std::error::Error>> {
        let (client, counters) = rooted_client(dir, Options::default())?;
        let flags = OpenFlags::CREATE | OpenFlags::READ | OpenFlags::WRITE;
        let files = client.vopen_ops(&[
            OpenOp::new("first.txt", flags),
            OpenOp::new("second.txt", flags),
        ])?;
        let written = client.vwrite_ops(
            [
                WriteOp::at(&files[0], 0, b"hello"),
                WriteOp::at(&files[1], 0, b"world"),
            ],
            Default::default(),
        )?;
        assert!(written.iter().all(|result| result.bytes_written == 5));
        client.vfsync(&[&files[0], &files[1]], SyncMode::All)?;

        // The first read fills our array. The second returns owned bytes.
        let mut first = [0; 5];
        let results = client.vread_ops(
            [
                ReadOp::into(&files[0], 0, &mut first),
                ReadOp::range(&files[1], 0, 5),
            ],
            Default::default(),
        )?;
        assert_eq!(results[0].bytes_read(), 5);
        let second = results[1].data().expect("owned read");
        assert_eq!(&first, b"hello");
        assert_eq!(second, b"world");
        println!(
            "{} {}",
            std::str::from_utf8(&first)?,
            std::str::from_utf8(second)?
        );
        client.vclose(files)?;
        let stats = counters.snapshot();
        println!(
            "{} ring submissions, {} completions",
            stats.submissions, stats.completions
        );
        Ok(())
    }

    // Only clean up a directory this run successfully created.
    let dir = env::temp_dir().join(format!("vfsi-ioring-batch-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let result = round_trip(&dir);
    fs::remove_dir_all(dir)?;
    result
}
