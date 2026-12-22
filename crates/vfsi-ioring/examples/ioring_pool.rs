//! A single registered page, reused for a write and a read.
#[cfg(not(windows))]
fn main() {
    eprintln!("Run this example on Windows.");
}

#[cfg(windows)]
fn main() -> std::io::Result<()> {
    use std::{
        env,
        fs::{self, File},
        sync::Arc,
    };
    use vfsi_ioring::Options;
    let path = env::temp_dir().join(format!("vfsi-ioring-page-{}", std::process::id()));
    let file = File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)?;
    let result = (move || -> std::io::Result<()> {
        let (mut pool, counters) = Options::default()
            .with_queue_depth(1.try_into().unwrap())
            .build_pool()?;
        let requests = [(Arc::new(file), 0)];
        // Always initialize the entire page before writing it.
        pool.pages_mut()[0].fill(42);
        let written = pool
            .write(&requests)?
            .remove(0)
            .map_err(|error| error.into_parts().0)?;
        assert_eq!(written, 4096);
        pool.pages_mut()[0].fill(0);
        let count = pool
            .read(&requests)?
            .remove(0)
            .map_err(|error| error.into_parts().0)?;
        let bytes = &pool.pages_mut()[0][..count];
        assert_eq!(bytes, &[42; 4096]);
        let stats = counters.snapshot();
        println!(
            "Read {count} bytes, staged {} bytes",
            stats.copied_read_bytes + stats.copied_write_bytes
        );
        Ok(())
    })();
    fs::remove_file(path)?;
    result
}
