//! Private Linux store. Anonymous sparse inodes are the session namespace:
//! a crash releases them automatically and no other open can bind by name.
use std::ffi::CString;
use std::fs::File;
use std::io::{self, ErrorKind, Result};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

pub(crate) struct Store {
    directory: File,
    local: std::sync::Mutex<std::collections::HashSet<vfsi_core::FsObjId>>,
    pub(crate) pid: u32,
    uid: u32,
    gid: u32,
    pub(crate) bytes: AtomicU64,
    pub(crate) files: AtomicU64,
    pub(crate) memory: AtomicU64,
    pub(crate) inflight: AtomicU64,
    pub(crate) limit: u64,
    free: u64,
    pub(crate) unit: u64,
    pub(crate) enabled: bool,
}

fn descriptor(fd: i32) -> Result<File> {
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: Each caller passes the fresh result of openat exactly once.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn private_directory(path: &Path) -> Result<File> {
    let mut dir = File::open(if path.is_absolute() { "/" } else { "." })?;
    let mut parts = path.components().peekable();
    while let Some(part) = parts.next() {
        let name = match part {
            Component::RootDir | Component::CurDir => continue,
            Component::Normal(name) => CString::new(name.as_bytes())?,
            _ => return Err(ErrorKind::InvalidInput.into()),
        };
        let open = || {
            // SAFETY: Live parent and terminated single path component.
            descriptor(unsafe {
                libc::openat(
                    dir.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_RDONLY,
                )
            })
        };
        dir = match open() {
            Err(e) if e.kind() == ErrorKind::NotFound && parts.peek().is_none() => {
                // SAFETY: Live parent and single component as above.
                if unsafe { libc::mkdirat(dir.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
                    // Another opener can create the final component first.
                    // Reopen it with O_NOFOLLOW and validate it as usual.
                    let error = io::Error::last_os_error();
                    if error.kind() != ErrorKind::AlreadyExists {
                        return Err(error);
                    }
                }
                open()?
            }
            other => other?,
        };
    }
    let meta = dir.metadata()?;
    // SAFETY: geteuid does not take pointers.
    if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "cache directory must be private and owned by the current user",
        ));
    }
    Ok(dir)
}

impl Store {
    pub(crate) fn open(path: &Path, config: &crate::Builder) -> Result<Arc<Self>> {
        let directory = private_directory(path)?;
        let mut stat = std::mem::MaybeUninit::uninit();
        // SAFETY: fstatfs fills the supplied buffer for a live descriptor.
        let fs = unsafe {
            if libc::fstatfs(directory.as_raw_fd(), stat.as_mut_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            stat.assume_init()
        };
        // Linux uapi linux/magic.h. statfs.f_type is signed on some ABIs.
        const RAMFS: u32 = 0x858458f6;
        const CIFS: u32 = 0xff534d42;
        const SMB2: u32 = 0xfe534d42;
        if (!config.testing && fs.f_type == libc::TMPFS_MAGIC)
            || fs.f_type == libc::NFS_SUPER_MAGIC
            || matches!(fs.f_type as u32, RAMFS | CIFS | SMB2)
        {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "cache requires disk storage",
            ));
        }
        // SAFETY: The directory stays open throughout the store lifetime.
        let enabled =
            unsafe { libc::flock(directory.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
        // SAFETY: These queries have no pointer arguments.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        Ok(Arc::new(Self {
            directory,
            local: Default::default(),
            pid: std::process::id(),
            uid,
            gid,
            bytes: 0.into(),
            files: 0.into(),
            memory: 0.into(),
            inflight: 0.into(),
            limit: config.disk,
            free: config.free,
            unit: u64::try_from(fs.f_bsize)
                .ok()
                .filter(|&n| n > 0)
                .unwrap_or(config.block),
            enabled,
        }))
    }

    pub(crate) fn is_local(&self, id: vfsi_core::FsObjId) -> bool {
        self.local.lock().unwrap().contains(&id)
    }
    pub(crate) fn usable(&self) -> bool {
        // SAFETY: No pointer arguments. Never take inherited mutexes in a child.
        self.enabled
            && self.pid == std::process::id()
            && unsafe { self.uid == libc::geteuid() && self.gid == libc::getegid() }
    }

    pub(crate) fn create(self: &Arc<Self>, size: u64, max: usize) -> Result<Sparse> {
        let count = reserve(&self.files, 1, max as u64).ok_or(ErrorKind::WouldBlock)?;
        // SAFETY: O_TMPFILE takes a directory and a creation mode. O_EXCL
        // also prevents linking the inode back into the source namespace.
        let file = descriptor(unsafe {
            libc::openat(
                self.directory.as_raw_fd(),
                c".".as_ptr(),
                libc::O_TMPFILE | libc::O_EXCL | libc::O_CLOEXEC | libc::O_RDWR,
                0o600 as libc::c_uint,
            )
        })?;
        file.set_len(size)?;
        let meta = file.metadata()?;
        let id = vfsi_core::api::FsObjId::new(meta.dev().into(), meta.ino());
        let bytes = meta.blocks().saturating_mul(512);
        let charged = reserve(&self.bytes, bytes, self.limit).ok_or(ErrorKind::WouldBlock)?;
        self.local.lock().unwrap().insert(id);
        count.commit();
        charged.commit();
        Ok(Sparse {
            file,
            store: self.clone(),
            id,
            charge: bytes.into(),
            metadata: 0.into(),
        })
    }

    pub(crate) fn room(&self, n: u64) -> bool {
        let mut stat = std::mem::MaybeUninit::uninit();
        // SAFETY: On success fstatvfs initialized stat for our live directory.
        unsafe {
            if libc::fstatvfs(self.directory.as_raw_fd(), stat.as_mut_ptr()) != 0 {
                return false;
            }
            let stat = stat.assume_init();
            stat.f_bavail.saturating_mul(stat.f_frsize) >= self.free.saturating_add(n)
        }
    }
}

pub(crate) struct Sparse {
    pub(crate) file: File,
    pub(crate) store: Arc<Store>,
    pub(crate) id: vfsi_core::api::FsObjId,
    pub(crate) charge: AtomicU64,
    pub(crate) metadata: AtomicU64,
}
impl Drop for Sparse {
    fn drop(&mut self) {
        if self.store.pid == std::process::id() {
            self.store.local.lock().unwrap().remove(&self.id);
        }
        self.store
            .bytes
            .fetch_sub(self.charge.load(Relaxed), Relaxed);
        self.store
            .memory
            .fetch_sub(self.metadata.load(Relaxed), Relaxed);
        self.store.files.fetch_sub(1, Relaxed);
    }
}

pub(crate) struct Reservation<'a>(&'a AtomicU64, u64);
#[allow(deprecated)] // try_update is newer than our minimum Rust version.
pub(crate) fn reserve(counter: &AtomicU64, amount: u64, max: u64) -> Option<Reservation<'_>> {
    counter
        .fetch_update(Relaxed, Relaxed, |n| {
            n.checked_add(amount).filter(|&n| n <= max)
        })
        .ok()?;
    Some(Reservation(counter, amount))
}
impl Reservation<'_> {
    pub(crate) fn commit(mut self) {
        self.1 = 0
    }
}
impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if self.1 != 0 {
            self.0.fetch_sub(self.1, Relaxed);
        }
    }
}
