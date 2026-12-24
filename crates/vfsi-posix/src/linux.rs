//! Linux descriptor operations shared by the POSIX backend and filesystem servers.
//!
//! Server callers supply their own trusted directory descriptors and retain
//! responsibility for export boundaries and permissions. Lookup never follows
//! the last symlink. Portable clients should use [`crate::VfsiExt`] instead.

pub use super::copy_linux::copy_range_at;
use super::{PosixBackend, fd_path};
use std::ffi::CStr;
use std::fs::{File, FileType, Metadata, OpenOptions};
use std::io::{Error, ErrorKind, Result};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use vfsi_core::{FsObjHandle, OpenFlags};

struct PinnedObject {
    owner: u64,
    file: File,
    kind: Option<FileType>,
}

/// A namespace of live object references. Each instance accepts only its own
/// handles. Creating a handle transfers ownership of one pinned descriptor.
/// Cloning a handle shares the pin. The last drop releases it.
pub struct ObjectHandles {
    pub(super) owner: u64,
}

impl Default for ObjectHandles {
    fn default() -> Self {
        Self {
            owner: super::removal::owner_id(),
        }
    }
}

impl ObjectHandles {
    /// Retain a descriptor and read its attributes once. Only the immutable file
    /// type is cached for reopen. Callers must recheck mutable attributes.
    pub fn observe(&self, file: File) -> Result<(FsObjHandle, Metadata)> {
        let metadata = file.metadata()?;
        Ok((self.retain(file, Some(metadata.file_type())), metadata))
    }

    pub(super) fn retain(&self, file: File, kind: Option<FileType>) -> FsObjHandle {
        FsObjHandle::from_backend(PinnedObject {
            owner: self.owner,
            file,
            kind,
        })
    }

    fn object<'a>(&self, handle: &'a FsObjHandle) -> Result<&'a PinnedObject> {
        handle
            .backend_ref::<PinnedObject>()
            .filter(|p| p.owner == self.owner)
            .ok_or_else(|| ErrorKind::InvalidInput.into())
    }

    /// Borrow the original pin for descriptor-relative operations.
    pub fn file<'a>(&self, handle: &'a FsObjHandle) -> Result<&'a File> {
        Ok(&self.object(handle)?.file)
    }

    /// Open an independent data descriptor. Directories, symlinks and special
    /// files are rejected before attempting content I/O.
    pub fn reopen(&self, handle: &FsObjHandle, flags: OpenFlags) -> Result<File> {
        let flags = vfsi_core::internal::reopen_flags(flags.into())?;
        let object = self.object(handle)?;
        let kind = match object.kind {
            Some(kind) => kind,
            None => object.file.metadata()?.file_type(),
        };
        reopen_file(&object.file, kind, flags)
    }
}

pub(super) fn reopen_file(pin: &File, md: FileType, flags: i32) -> Result<File> {
    if !md.is_file() {
        return Err(Error::from_raw_os_error(if md.is_dir() {
            libc::EISDIR
        } else if md.is_symlink() {
            libc::ELOOP
        } else {
            libc::ENODEV
        }));
    }
    // dup would share the original access mode and cursor.
    PosixBackend::open_options(flags).open(fd_path(pin))
}

/// Pin an existing directory without following a final symlink.
pub fn open_directory(path: &Path) -> Result<File> {
    // A trailing slash makes Linux resolve the previous component as an
    // intermediate directory, bypassing O_NOFOLLOW. Preserve "/" and "".
    let mut bytes = path.as_os_str().as_bytes();
    while bytes.len() > 1 && bytes.ends_with(b"/") {
        bytes = &bytes[..bytes.len() - 1];
    }
    let path = std::ffi::OsStr::from_bytes(bytes);
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

/// Pin the object behind an open file, even after its original name changes.
/// This does not keep the original open file description or its locks alive.
pub fn pin_open(file: &File) -> Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH)
        .open(fd_path(file))
}

/// Pin one child relative to a live parent, including a symlink itself.
pub fn open_component(directory: &File, name: &CStr) -> Result<File> {
    validate_component(name)?;
    // SAFETY: both arguments are live. O_PATH pins the final entry itself.
    let fd = unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            libc::O_PATH | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    };
    if fd < 0 {
        return Err(Error::last_os_error());
    }
    // SAFETY: openat returned a fresh descriptor, transferred exactly once.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn validate_component(name: &CStr) -> Result<()> {
    let bytes = name.to_bytes();
    if bytes.is_empty() || bytes == b"." || bytes == b".." || bytes.contains(&b'/') {
        return Err(Error::from_raw_os_error(libc::EINVAL));
    }

    Ok(())
}

fn checked(rc: i32) -> Result<()> {
    if rc < 0 {
        Err(Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Remove a non-directory entry or an empty directory without following links.
pub fn remove_component(parent: &File, name: &CStr) -> Result<()> {
    validate_component(name)?;
    let unlink = |flags| {
        // SAFETY: the directory descriptor and terminated component are live.
        checked(unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), flags) })
    };
    match unlink(0) {
        Err(e) if e.raw_os_error() == Some(libc::EISDIR) => unlink(libc::AT_REMOVEDIR),
        result => result,
    }
}

/// Rename two single components relative to pinned directories. Linux
/// RENAME_NOREPLACE and RENAME_EXCHANGE flags are passed through atomically.
pub fn rename_component(
    source: &File,
    old: &CStr,
    target: &File,
    new: &CStr,
    flags: u32,
) -> Result<()> {
    validate_component(old)?;
    validate_component(new)?;
    rename_at(source.as_raw_fd(), old, target.as_raw_fd(), new, flags)
}

pub(super) fn rename_at(
    source: i32,
    old: &CStr,
    target: i32,
    new: &CStr,
    flags: u32,
) -> Result<()> {
    // SAFETY: both names are terminated and borrowed for this synchronous call.
    checked(unsafe {
        if flags == 0 {
            libc::renameat(source, old.as_ptr(), target, new.as_ptr())
        } else {
            libc::syscall(
                libc::SYS_renameat2,
                source,
                old.as_ptr(),
                target,
                new.as_ptr(),
                flags,
            ) as i32
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn directory_pin_rejects_a_symlink_even_with_trailing_separators() {
        let root = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(".", root.path().join("link")).unwrap();
        for name in ["link", "link/", "link///"] {
            assert!(open_directory(&root.path().join(name)).is_err());
        }
        assert!(open_directory(&root.path().join("")).is_ok());
        assert!(open_directory(Path::new("/")).is_ok());
    }

    #[test]
    fn range_copy_does_not_move_shared_cursors() {
        use std::io::{Seek, Write};
        let mut src = tempfile::tempfile().unwrap();
        let mut dst = tempfile::tempfile().unwrap();
        src.write_all(b"abcd").unwrap();
        dst.write_all(b"keep").unwrap();
        if let Some(count) = copy_range_at(&src, 1, &dst, 2, 2).unwrap() {
            assert_eq!(count, 2);
            let mut result = Vec::new();
            assert_eq!(dst.stream_position().unwrap(), 4);
            dst.rewind().unwrap();
            dst.read_to_end(&mut result).unwrap();
            assert_eq!(result, b"kebc");
        }
        assert_eq!(src.stream_position().unwrap(), 4);
    }

    #[test]
    fn handles_are_owner_scoped_and_reopen_with_independent_offsets() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("file"), b"abc").unwrap();
        let parent = open_directory(root.path()).unwrap();
        let objects = ObjectHandles::default();
        let (handle, _) = objects
            .observe(open_component(&parent, c"file").unwrap())
            .unwrap();
        assert_eq!(
            ObjectHandles::default().file(&handle).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            objects
                .reopen(&handle, OpenFlags::WRITE | OpenFlags::TRUNCATE)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
        let mut a = objects.reopen(&handle, OpenFlags::READ).unwrap();
        let mut b = objects.reopen(&handle.clone(), OpenFlags::READ).unwrap();
        drop(handle);
        let mut byte = [0];
        a.read_exact(&mut byte).unwrap();
        assert_eq!(byte, *b"a");
        b.read_exact(&mut byte).unwrap();
        assert_eq!(byte, *b"a");
    }

    #[test]
    fn component_operations_reject_traversal_and_do_not_follow_links() {
        let root = tempfile::tempdir().unwrap();
        let parent = open_directory(root.path()).unwrap();
        std::fs::write(root.path().join("target"), b"keep").unwrap();
        std::os::unix::fs::symlink("target", root.path().join("link")).unwrap();
        for name in [c"", c"..", c".", c"../target", c"dir/file", c"/absolute"] {
            for error in [
                open_component(&parent, name).unwrap_err(),
                remove_component(&parent, name).unwrap_err(),
                rename_component(&parent, c"target", &parent, name, 0).unwrap_err(),
                rename_component(&parent, name, &parent, c"target", 0).unwrap_err(),
            ] {
                assert_eq!(error.raw_os_error(), Some(libc::EINVAL));
            }
        }
        let store = ObjectHandles::default();
        let (link, md) = store
            .observe(open_component(&parent, c"link").unwrap())
            .unwrap();
        assert!(md.is_symlink());
        assert_eq!(
            store
                .reopen(&link, OpenFlags::READ)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::ELOOP)
        );
        remove_component(&parent, c"link").unwrap();
        assert_eq!(std::fs::read(root.path().join("target")).unwrap(), b"keep");
    }
}
