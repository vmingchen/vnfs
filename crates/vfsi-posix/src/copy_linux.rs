use std::fs::File;
use std::io::{self, Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::ptr;
use vfsi_core::IoResult;

pub(super) enum Method {
    Range,
    Sendfile,
    Buffered,
}

// Large warm copies on ext4 cost more through the kernel splice path
// than through the existing 1 MiB positioned I/O loop.
fn prefer_buffered(dst: &File, len: u64) -> bool {
    if len <= 1 << 20 {
        return false;
    }
    let mut stats = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: dst stays open and fstatfs initializes stats on success.
    unsafe {
        libc::fstatfs(dst.as_raw_fd(), stats.as_mut_ptr()) == 0
            && stats.assume_init().f_type == libc::EXT4_SUPER_MAGIC as _
    }
}

impl Method {
    // Both files are freshly opened and private to this copy. Kernel methods
    // share their cursors, even when a short copy precedes a fallback.
    pub(super) fn start(mut src: &File, mut dst: &File, from: u64, to: u64, len: u64) -> Self {
        if len == 0 || prefer_buffered(dst, len) {
            return Self::Buffered;
        }
        if (from != 0 && src.seek(SeekFrom::Start(from)).is_err())
            || (to != 0 && dst.seek(SeekFrom::Start(to)).is_err())
        {
            return Self::Buffered;
        }
        Self::Range
    }

    // None switches the caller to positioned I/O for the rest of the extent.
    pub(super) fn step(&mut self, src: &File, dst: &File, remaining: u64) -> IoResult<Option<u64>> {
        let count = remaining.min(1 << 30) as usize;
        if count == 0 {
            return Ok(None);
        }
        loop {
            let n = match self {
                Self::Range => range(src, dst, None, count),
                Self::Sendfile => {
                    // SAFETY: both descriptors remain open and use private file cursors.
                    unsafe {
                        libc::sendfile(dst.as_raw_fd(), src.as_raw_fd(), ptr::null_mut(), count)
                            as libc::c_long
                    }
                }
                Self::Buffered => return Ok(None),
            };
            if n >= 0 {
                return Ok(Some(n as u64));
            }
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::EINTR) => continue,
                _ if unsupported(&error) => {
                    *self = match self {
                        Self::Range => Self::Sendfile,
                        _ => Self::Buffered,
                    };
                }
                _ => return Err(error),
            }
        }
    }
}

fn unsupported(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(
            libc::ENOSYS
                | libc::EOPNOTSUPP
                | libc::EXDEV
                | libc::EINVAL
                | libc::EPERM
                | libc::EOVERFLOW
                | libc::EAGAIN,
        )
    )
}

fn range(src: &File, dst: &File, mut offsets: Option<(i64, i64)>, count: usize) -> libc::c_long {
    let (from, to) = match offsets.as_mut() {
        Some((from, to)) => (ptr::from_mut(from), ptr::from_mut(to)),
        None => (ptr::null_mut(), ptr::null_mut()),
    };
    // SAFETY: Both descriptors remain live. Non-null offsets point to distinct
    // writable loff_t values on the stack for the duration of the call.
    unsafe {
        libc::syscall(
            libc::SYS_copy_file_range,
            src.as_raw_fd(),
            from,
            dst.as_raw_fd(),
            to,
            count,
            0u32,
        )
    }
}

/// Try a single positioned kernel copy without changing either file cursor.
/// A successful copy may be short. `None` requests a buffered fallback at
/// the same offsets. The caller is responsible for durability.
pub fn copy_range_at(
    src: &File,
    from: u64,
    dst: &File,
    to: u64,
    count: usize,
) -> IoResult<Option<usize>> {
    let offsets = (
        i64::try_from(from).map_err(|_| io::ErrorKind::InvalidInput)?,
        i64::try_from(to).map_err(|_| io::ErrorKind::InvalidInput)?,
    );
    loop {
        let n = range(src, dst, Some(offsets), count);
        if n >= 0 {
            return Ok(Some(n as usize));
        }
        let err = io::Error::last_os_error();
        if unsupported(&err) {
            return Ok(None);
        }
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}
