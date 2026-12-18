use std::fs::File;
use std::io::{self, Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::ptr;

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
    pub(super) fn step(
        &mut self,
        src: &File,
        dst: &File,
        remaining: u64,
    ) -> io::Result<Option<u64>> {
        let count = remaining.min(1 << 30) as usize;
        if count == 0 {
            return Ok(None);
        }
        let input = src.as_raw_fd();
        let output = dst.as_raw_fd();
        loop {
            // SAFETY: both descriptors remain open. Null offsets use the
            // private file cursors and no userspace buffer is accessed.
            let n = unsafe {
                match self {
                    Self::Range => libc::syscall(
                        libc::SYS_copy_file_range,
                        input,
                        ptr::null_mut::<i64>(),
                        output,
                        ptr::null_mut::<i64>(),
                        count,
                        0u32,
                    ),
                    Self::Sendfile => {
                        libc::sendfile(output, input, ptr::null_mut(), count) as libc::c_long
                    }
                    Self::Buffered => return Ok(None),
                }
            };
            if n >= 0 {
                return Ok(Some(n as u64));
            }
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(
                    libc::ENOSYS
                    | libc::EOPNOTSUPP
                    | libc::EXDEV
                    | libc::EINVAL
                    | libc::EPERM
                    | libc::EOVERFLOW
                    | libc::EAGAIN,
                ) => {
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
