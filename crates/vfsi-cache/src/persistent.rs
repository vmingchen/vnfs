//! File operations for a persistent, externally indexed cache.
//!
//! The caller owns a private directory, serializes index changes, validates
//! source generations, and supplies a fresh file name for each replacement.
//! Never derive block validity from the file length or allocated extents.
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

fn options() -> OpenOptions {
    let mut opts = OpenOptions::new();
    opts.mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    opts
}

fn regular(file: &File) -> io::Result<std::fs::Metadata> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "expected a regular cache file",
        ));
    }
    Ok(metadata)
}

/// One pinned sparse generation. Replacing its name never redirects I/O.
pub struct Backing {
    file: File,
    size: u64,
}

impl Backing {
    /// Allocate a new file exclusively. Do not truncate an existing generation.
    pub fn create(path: &Path, size: u64) -> io::Result<Self> {
        let file = options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)?;
        if let Err(error) = file.set_len(size) {
            let _ = fs::remove_file(path);
            return Err(error);
        }
        Ok(Self { file, size })
    }

    /// Open a writable generation whose size must match its validated index.
    pub fn open(path: &Path, size: u64) -> io::Result<Self> {
        let file = options().read(true).write(true).open(path)?;
        let metadata = regular(&file)?;
        use std::os::unix::fs::MetadataExt;
        if metadata.len() != size || metadata.nlink() != 1 {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "unexpected cache backing length or link count",
            ));
        }
        Ok(Self { file, size })
    }

    fn check(&self, offset: u64, len: usize) -> io::Result<()> {
        if offset
            .checked_add(len as u64)
            .is_none_or(|end| end > self.size)
        {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "range outside cache backing",
            ));
        }
        Ok(())
    }

    /// Read a range already known valid. Truncation is an error.
    pub fn read(&self, offset: u64, data: &mut [u8]) -> io::Result<()> {
        self.check(offset, data.len())?;
        self.file.read_exact_at(data, offset)
    }

    /// Write a complete fill before advertising its validity in the index.
    pub fn fill(&self, offset: u64, data: &[u8]) -> io::Result<()> {
        self.check(offset, data.len())?;
        self.file.write_all_at(data, offset)
    }
}

/// Pin a complete read-only generation for a local file stream. Check the
/// open descriptor so a replacement between lookup and open cannot silently
/// change the expected file length.
pub fn open_complete(path: &Path, size: u64) -> io::Result<File> {
    let file = options().read(true).open(path)?;
    if regular(&file)?.len() != size {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "unexpected complete cache length",
        ));
    }
    Ok(file)
}

/// Read the contents and file identity of the same open index.
pub fn read_index(path: &Path) -> io::Result<(Vec<u8>, fs::Metadata)> {
    let mut file = options().read(true).open(path)?;
    let metadata = regular(&file)?;
    let mut data = Vec::new();
    file.read_to_end(&mut data)?;
    Ok((data, metadata))
}

/// Stream an index to a private sibling and atomically replace the previous
/// version on commit. This provides atomic visibility, not crash durability.
pub struct IndexWriter {
    file: File,
    temporary: PathBuf,
    target: PathBuf,
    published: bool,
}

impl IndexWriter {
    /// Start a new generation in the target directory.
    pub fn new(path: &Path) -> io::Result<Self> {
        // absolute() can turn "index/." into "index", changing the rename target.
        if vfsi_core::path::requires_directory(path) {
            return Err(ErrorKind::InvalidInput.into());
        }
        let name = path.file_name().ok_or(ErrorKind::InvalidInput)?;
        // Use distinct punctuation even on case-insensitive filesystems.
        let prefix = if name.as_encoded_bytes().starts_with(b".") {
            "_"
        } else {
            "."
        };
        let path = std::path::absolute(path)?;
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        for _ in 0..128 {
            let suffix = SERIAL.fetch_add(1, Ordering::Relaxed);
            let temporary = path.with_file_name(format!(
                "{prefix}vfsi-index-{}-{suffix}",
                std::process::id()
            ));
            match options().write(true).create_new(true).open(&temporary) {
                Ok(file) => {
                    return Ok(Self {
                        file,
                        temporary,
                        target: path,
                        published: false,
                    });
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(ErrorKind::AlreadyExists.into())
    }
    /// Publish only after all encoded chunks have been written.
    pub fn commit(mut self) -> io::Result<()> {
        self.file.flush()?;
        fs::rename(&self.temporary, &self.target)?;
        self.published = true;
        Ok(())
    }
}
impl Write for IndexWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.file.write(data)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}
impl Drop for IndexWriter {
    fn drop(&mut self) {
        if !self.published {
            let _ = fs::remove_file(&self.temporary);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    #[test]
    fn generations_remain_pinned_and_short_reads_fail() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let p = root.path().join("data");
        let first = Backing::create(&p, 4)?;
        first.fill(0, b"abcd")?;
        assert!(Backing::create(&p, 8).is_err());
        assert!(Backing::open(&p, 3).is_err());
        assert!(open_complete(&p, 3).is_err());
        let mut pinned = open_complete(&p, 4)?;
        assert!(first.fill(u64::MAX, b"x").is_err());
        fs::remove_file(&p)?;
        let other = Backing::create(&p, 4)?;
        other.fill(0, b"1234")?;
        let mut bytes = [0; 4];
        first.read(0, &mut bytes)?;
        assert_eq!(&bytes, b"abcd");
        pinned.read_exact(&mut bytes)?;
        assert_eq!(&bytes, b"abcd");
        other.file.set_len(2)?;
        assert_eq!(
            other.read(0, &mut bytes).unwrap_err().kind(),
            ErrorKind::UnexpectedEof
        );
        let alias = root.path().join("alias");
        symlink(&p, &alias)?;
        assert!(Backing::open(&alias, 2).is_err());
        fs::remove_file(&alias)?;
        fs::hard_link(&p, &alias)?;
        assert!(Backing::open(&alias, 2).is_err());
        Ok(())
    }

    #[test]
    fn index_rejects_directory_spellings_before_creating_a_temporary() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let target = root.path().join("index");
        fs::write(&target, b"old")?;
        for name in ["index/.", "index/", "index/.."] {
            let result = IndexWriter::new(&root.path().join(name));
            assert!(matches!(result, Err(e) if e.kind() == ErrorKind::InvalidInput));
            assert_eq!(fs::read(&target)?, b"old");
            assert_eq!(root.path().read_dir()?.count(), 1);
        }
        Ok(())
    }

    #[test]
    fn index_target_cannot_be_its_own_temporary() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let target = root
            .path()
            .join(format!(".vfsi-index-{}-0", std::process::id()));
        let mut writer = IndexWriter::new(&target)?;
        assert!(
            writer
                .temporary
                .file_name()
                .unwrap()
                .as_encoded_bytes()
                .starts_with(b"_")
        );
        writer.write_all(b"index")?;
        assert!(!target.try_exists()?);
        writer.commit()?;
        assert_eq!(fs::read(target)?, b"index");
        Ok(())
    }

    #[test]
    fn index_replacement_and_abandonment() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let p = root.path().join("cache");
        fs::write(&p, b"old")?;
        let mut abandoned = IndexWriter::new(&p)?;
        abandoned.write_all(b"partial")?;
        let mut next = IndexWriter::new(&p)?;
        next.write_all(b"next")?;
        assert_eq!(read_index(&p)?.0, b"old");
        next.commit()?;
        drop(abandoned);
        assert_eq!(read_index(&p)?.0, b"next");
        assert_eq!(root.path().read_dir()?.count(), 1);
        Ok(())
    }
}
