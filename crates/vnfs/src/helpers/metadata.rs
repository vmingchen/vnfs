//! Read native and vectorized metadata through the same checked getters.

use crate::directory::{Attrs, FileType};
use crate::{IoError, IoResult};
use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Metadata retained from a native call or a vectorized listing on Unix.
///
/// Getters never access the filesystem. An omitted field returns
/// [`Unsupported`](std::io::ErrorKind::Unsupported), so consumers can choose
/// whether to request more fields, use a native lookup, or skip the value.
/// A vectorized filesystem ID and a kernel device number have different scopes.
///
/// ```
/// use vnfs::helpers::Metadata;
/// # fn example() -> std::io::Result<()> {
/// let metadata = Metadata::Std(std::fs::metadata(".")?);
/// println!("owner {} has {} blocks", metadata.uid()?, metadata.blocks()?);
/// # Ok(()) }
/// ```
#[derive(Debug, Clone)]
pub enum Metadata {
    /// Kernel metadata, including native device identity.
    Std(fs::Metadata),
    /// The original listing attributes, which may be sparse.
    Vfs(Attrs),
}

fn unsupported() -> IoError {
    std::io::ErrorKind::Unsupported.into()
}

macro_rules! field {
    ($name:ident, $ty:ty, $getter:ident, $doc:literal) => {
        #[doc = $doc]
        pub fn $name(&self) -> IoResult<$ty> {
            match self {
                Self::Std(m) => Ok(m.$name()),
                Self::Vfs(a) => a.$getter().map(Into::into).ok_or_else(unsupported),
            }
        }
    };
}

impl Metadata {
    field!(len, u64, len, "Logical length in bytes.");
    field!(blocks, u64, blocks, "Allocated space in 512-byte blocks.");
    field!(mode, u32, mode, "Unix mode including file type bits.");
    field!(uid, u32, uid, "Owner user ID.");
    field!(gid, u32, gid, "Owner group ID.");
    field!(nlink, u64, nlink, "Number of hard links.");
    field!(
        ino,
        u64,
        file_id,
        "File number within its source filesystem."
    );
    field!(
        rdev,
        u64,
        device_id,
        "Device number represented by a special file."
    );

    /// Whether the file has a logical length of zero.
    pub fn is_empty(&self) -> IoResult<bool> {
        self.len().map(|len| len == 0)
    }

    /// Kernel device number. Only available for native metadata.
    pub fn dev(&self) -> IoResult<u64> {
        match self {
            Self::Std(m) => Ok(m.dev()),
            Self::Vfs(_) => Err(unsupported()),
        }
    }

    /// Entry kind, including Unix special files.
    pub fn file_type(&self) -> FileType {
        match self {
            Self::Vfs(a) => a.file_type(),
            Self::Std(m) => {
                let t = m.file_type();
                if t.is_dir() {
                    FileType::Directory
                } else if t.is_file() {
                    FileType::Regular
                } else if t.is_symlink() {
                    FileType::Symlink
                } else if t.is_fifo() {
                    FileType::Fifo
                } else if t.is_socket() {
                    FileType::Socket
                } else if t.is_block_device() {
                    FileType::BlockDevice
                } else if t.is_char_device() {
                    FileType::CharDevice
                } else {
                    FileType::Other(0)
                }
            }
        }
    }

    /// Whether this entry is a directory.
    pub fn is_dir(&self) -> bool {
        self.file_type() == FileType::Directory
    }

    /// Whether this entry is a regular file.
    pub fn is_file(&self) -> bool {
        self.file_type() == FileType::Regular
    }

    /// Whether this entry is a symbolic link.
    pub fn is_symlink(&self) -> bool {
        self.file_type() == FileType::Symlink
    }

    /// Last modification of the file's contents.
    pub fn modified(&self) -> IoResult<SystemTime> {
        match self {
            Self::Std(m) => m.modified(),
            Self::Vfs(a) => a.modified().ok_or_else(unsupported),
        }
    }

    /// Last access, as observed at the time of the listing.
    pub fn accessed(&self) -> IoResult<SystemTime> {
        match self {
            Self::Std(m) => m.accessed(),
            Self::Vfs(a) => a.accessed().ok_or_else(unsupported),
        }
    }

    /// Creation time, where available in native metadata.
    pub fn created(&self) -> IoResult<SystemTime> {
        match self {
            Self::Std(m) => m.created(),
            Self::Vfs(_) => Err(unsupported()),
        }
    }

    /// Last metadata change (Unix ctime).
    pub fn changed(&self) -> IoResult<SystemTime> {
        match self {
            Self::Std(m) => change_time(m.ctime(), m.ctime_nsec()),
            Self::Vfs(a) => a.changed().ok_or_else(unsupported),
        }
    }
}

fn change_time(seconds: i64, nanos: i64) -> IoResult<SystemTime> {
    let delta = Duration::from_secs(seconds.unsigned_abs());
    let base = if seconds < 0 {
        UNIX_EPOCH.checked_sub(delta)
    } else {
        UNIX_EPOCH.checked_add(delta)
    };
    base.and_then(|t| t.checked_add(Duration::from_nanos(nanos as u64)))
        .ok_or_else(unsupported)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negative_change_time_uses_positive_fraction() {
        assert_eq!(
            change_time(-1, 250_000_000).unwrap(),
            UNIX_EPOCH - Duration::from_millis(750)
        );
    }

    #[cfg(feature = "posix")]
    #[test]
    fn sparse_metadata_distinguishes_unrequested_and_empty() {
        use crate::{ScalarExt, directory::Attributes, posix::Posix};
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("file");
        fs::write(&path, []).unwrap();
        let client = Posix::new(root.path()).unwrap();
        let fields = Attributes::MODE | Attributes::SIZE | Attributes::CTIME;
        let native = Metadata::Std(fs::metadata(&path).unwrap());
        let entry = Metadata::Vfs(client.attrs_with("/file", fields).unwrap());
        fs::remove_file(&path).unwrap();
        assert!(entry.is_empty().unwrap());
        assert_eq!(entry.changed().unwrap(), native.changed().unwrap());
        assert_eq!(entry.file_type(), native.file_type());
        assert_eq!(entry.mode().unwrap(), native.mode().unwrap());
        assert_eq!(
            entry.dev().unwrap_err().kind(),
            std::io::ErrorKind::Unsupported
        );
        assert_eq!(
            entry.uid().unwrap_err().kind(),
            std::io::ErrorKind::Unsupported
        );
    }
}
