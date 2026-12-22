//! A rooted namespace never passes a user path to a process-relative API.
//! Hold the root open and traverse one NT component at a time. Reparse
//! points are opened as leaves. Only relative symlinks are resolved in the client.
use crate::{FsClient, Local, WindowsBackend, WindowsIo, native};
use std::{
    ffi::OsString,
    fs::File,
    io::{self, ErrorKind},
    os::windows::fs::MetadataExt,
    path::{Component, Path, PathBuf},
};
use windows_sys::{
    Wdk::Storage::FileSystem::{
        FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_IF,
    },
    Win32::Storage::FileSystem::*,
};

/// Open a rooted [WindowsBackend] for low-level use. Most callers want [rooted_client].
pub fn backend(root: impl AsRef<Path>) -> io::Result<WindowsBackend> {
    WindowsBackend::new(root, WindowsIo)
}
/// Open a client anchored to an existing directory.
///
/// Both `/file` and `file` initially select a child of this directory.
/// Returns an error if the directory cannot be opened.
pub fn rooted_client(root: impl AsRef<Path>) -> io::Result<Local> {
    backend(root).map(FsClient::new)
}

pub(crate) struct Root {
    file: std::sync::Arc<File>,
    pub cwd: PathBuf,
}
fn checked(file: File) -> io::Result<File> {
    if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok(file)
}
impl Root {
    pub(crate) fn unresolved(&self, path: &Path) -> io::Result<PathBuf> {
        if path.as_os_str().is_empty() {
            return Err(ErrorKind::InvalidInput.into());
        }
        let mut resolved = self.cwd.clone();
        for part in path.components() {
            match part {
                Component::RootDir => resolved = PathBuf::from("/"),
                Component::CurDir => {}
                Component::ParentDir => {
                    resolved.push("..");
                }
                Component::Prefix(_) => return Err(ErrorKind::InvalidInput.into()),
                Component::Normal(name) => {
                    if name
                        .as_encoded_bytes()
                        .iter()
                        .any(|&b| matches!(b, 0 | b':'))
                    {
                        return Err(ErrorKind::InvalidInput.into());
                    }
                    resolved.push(name)
                }
            }
        }
        Ok(resolved)
    }
    // Strict (no-follow) users must still traverse every discarded prefix.
    pub fn resolve(&self, path: &Path) -> io::Result<PathBuf> {
        let input = self.unresolved(path)?;
        let mut result = PathBuf::from("/");
        for part in input.components() {
            match part {
                Component::Normal(name) => result.push(name),
                Component::ParentDir => {
                    self.walk(&result, false)?;
                    result.pop();
                }
                _ => {}
            }
        }
        Ok(result)
    }
    // Only interpret the substitute name of relative symlinks. The actual
    // operation reopens every component with OPEN_REPARSE_POINT, so swapping
    // a checked directory for a junction cannot redirect the operation.
    pub fn followed(&self, path: &Path, leaf: bool) -> io::Result<PathBuf> {
        let mut resolved = self.unresolved(path)?;
        let mut must_be_directory = false;
        'retry: for _ in 0..=40 {
            let mut current = self.file.try_clone()?;
            let mut parent = PathBuf::from("/");
            let mut parts = resolved.components().peekable();
            while let Some(part) = parts.next() {
                if part == Component::ParentDir {
                    // The preceding component has already been opened and checked.
                    parent.pop();
                    current = self.walk(&parent, false)?;
                    continue;
                }
                let Component::Normal(name) = part else {
                    continue;
                };
                if !leaf && parts.peek().is_none() {
                    parent.push(name);
                    break;
                }
                let file = match native::child(&current, name, 0) {
                    Ok(f) => f,
                    Err(e) if e.kind() == ErrorKind::NotFound && parts.peek().is_none() => {
                        parent.push(name);
                        break;
                    }
                    Err(e) => return Err(e),
                };
                if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    let target = native::relative_target(&file, false)?;
                    let mut next = parent.join(&target);
                    if parts.peek().is_none() && vfsi_core::path::requires_directory(&target) {
                        must_be_directory = true;
                    }
                    for tail in parts {
                        next.push(tail)
                    }
                    resolved = self.unresolved(&next)?;
                    continue 'retry;
                }
                if parts.peek().is_some() && !file.metadata()?.is_dir() {
                    return Err(ErrorKind::NotADirectory.into());
                }
                parent.push(name);
                current = file;
            }
            if must_be_directory {
                self.directory(&parent)?;
            }
            return Ok(parent);
        }
        Err(vfsi_core::internal::errors::from_errno(libc::ELOOP))
    }
    fn walk(&self, resolved: &Path, create: bool) -> io::Result<File> {
        let mut dir = self.file.try_clone()?;
        for part in resolved.components() {
            if let Component::Normal(name) = part {
                dir = checked(native::relative(
                    &dir,
                    name,
                    FILE_LIST_DIRECTORY | FILE_TRAVERSE,
                    if create { FILE_OPEN_IF } else { FILE_OPEN },
                    FILE_DIRECTORY_FILE,
                )?)?;
            }
        }
        Ok(dir)
    }
    pub fn directory(&self, path: &Path) -> io::Result<File> {
        let resolved = self.resolve(path)?;
        if resolved.file_name().is_none() {
            return native::reopen_directory(&self.file);
        }
        self.walk(&resolved, false)
    }
    pub fn ensure(&self, path: &Path) -> io::Result<()> {
        self.walk(&self.resolve(path)?, true).map(drop)
    }
    pub fn parent(&self, path: &Path) -> io::Result<(File, OsString)> {
        if vfsi_core::path::terminal_dot(path) {
            return Err(ErrorKind::InvalidInput.into());
        }
        let p = self.resolve(path)?;
        let leaf = p.file_name().ok_or(ErrorKind::InvalidInput)?;
        Ok((self.walk(p.parent().unwrap(), false)?, leaf.to_owned()))
    }
    pub fn name_operation(
        &self,
        from: &Path,
        to: &Path,
        link: bool,
        replace: bool,
    ) -> io::Result<()> {
        let (src, source_name) = self.parent(from)?;
        let (dst, dest_name) = self.parent(to)?;
        let file = native::child(&src, &source_name, if link { 0 } else { DELETE })?;
        // Taking the leaf name drops trailing separators. Preserve their
        // directory requirement before a rename can replace another entry.
        if vfsi_core::path::requires_directory(from) || vfsi_core::path::requires_directory(to) {
            let md = file.metadata()?;
            if link || !md.is_dir() || md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(ErrorKind::NotADirectory.into());
            }
        }
        native::name_operation(&file, &dst, &dest_name, link, replace)
    }
    pub fn mkdir(&self, path: &Path) -> io::Result<()> {
        let (dir, name) = self.parent(path)?;
        native::relative(
            &dir,
            &name,
            FILE_LIST_DIRECTORY,
            FILE_CREATE,
            FILE_DIRECTORY_FILE,
        )
        .map(drop)
    }
    pub fn open(&self, path: &Path, flags: i32) -> io::Result<File> {
        use libc::{O_APPEND, O_CREAT, O_EXCL, O_RDWR, O_TRUNC, O_WRONLY};
        if vfsi_core::path::requires_directory(path) {
            return Err(ErrorKind::NotADirectory.into());
        }
        let resolved = self.followed(path, flags & (O_CREAT | O_EXCL) != (O_CREAT | O_EXCL))?;
        let (dir, name) = self.parent(&resolved)?;
        let mut access = 0;
        if flags & O_WRONLY == 0 {
            access |= FILE_GENERIC_READ;
        }
        if flags & O_APPEND != 0 && flags & O_TRUNC == 0 {
            access |= FILE_APPEND_DATA;
        } else if flags & (O_WRONLY | O_RDWR) != 0 {
            access |= FILE_GENERIC_WRITE;
        }
        let disposition = if flags & O_CREAT == 0 {
            FILE_OPEN
        } else if flags & O_EXCL != 0 {
            FILE_CREATE
        } else {
            FILE_OPEN_IF
        };
        let file = checked(native::relative(
            &dir,
            &name,
            access,
            disposition,
            FILE_NON_DIRECTORY_FILE,
        )?)?;
        if flags & O_TRUNC != 0 {
            file.set_len(0)?;
        }
        Ok(file)
    }
    pub fn attrs(&self, path: &Path, follow: bool, write: bool, resize: bool) -> io::Result<File> {
        let resolved = self.followed(path, follow || vfsi_core::path::terminal_dot(path))?;
        if resolved.file_name().is_none() || vfsi_core::path::terminal_dot(path) {
            if write || resize {
                return Err(ErrorKind::Unsupported.into());
            }
            return self.directory(&resolved);
        }

        let (dir, name) = self.parent(&resolved)?;
        let mut access = 0;
        if write {
            access |= FILE_WRITE_ATTRIBUTES
        }
        if resize {
            access |= FILE_WRITE_DATA
        }
        let file = native::child(&dir, &name, access)?;
        if !follow
            && (resize || write)
            && file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        {
            return Err(ErrorKind::Unsupported.into());
        }
        if follow || resize || write {
            checked(file)
        } else {
            Ok(file)
        }
    }
    pub fn remove(&self, path: &Path, recursive: bool, keep: bool) -> io::Result<()> {
        let (parent, name) = self.parent(path)?;
        let mut access = if keep { 0 } else { DELETE };
        if recursive {
            access |= FILE_LIST_DIRECTORY
        }
        let file = native::child(&parent, &name, access)?;
        if recursive {
            let md = file.metadata()?;
            if !md.is_dir() || md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(ErrorKind::NotADirectory.into());
            }
            crate::removal::empty(&file)?;
        }
        if !keep {
            native::delete(&file)?
        }
        Ok(())
    }
}

impl<E> WindowsBackend<E> {
    /// Clone the retained root handle, or return `None` for process paths.
    pub fn root_anchor(&self) -> Option<std::sync::Arc<File>> {
        self.root.as_ref().map(|r| r.file.clone())
    }
    /// Anchor the backend at an existing directory, using the supplied engine.
    pub fn new(root: impl AsRef<Path>, io: E) -> io::Result<Self> {
        let mut backend = Self::process(io);
        backend.root = Some(Root {
            file: native::directory(root.as_ref(), true)?.into(),
            cwd: PathBuf::from("/"),
        });
        Ok(backend)
    }
}

/// Resolve an existing path relative to an open root, without crossing reparse points.
pub fn open_rooted_path(root: &File, path: &Path, directory: bool) -> io::Result<File> {
    let anchor = Root {
        file: root.try_clone()?.into(),
        cwd: PathBuf::from("/"),
    };
    if directory {
        anchor.directory(path)
    } else {
        anchor.open(path, libc::O_RDONLY)
    }
}

impl Root {
    pub fn symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        if vfsi_core::path::requires_directory(link) {
            return Err(ErrorKind::NotADirectory.into());
        }
        let (parent, name) = self.parent(link)?;
        let resolved = self.resolve(link)?;
        let base = resolved.parent().unwrap();
        let destination = base.join(target);
        self.unresolved(&destination)?;
        let mut substitute = PathBuf::new();
        if target.has_root() {
            for _ in base.components().skip(1) {
                substitute.push("..");
            }
            let absolute = self.resolve(target)?;
            substitute.push(
                absolute
                    .strip_prefix("/")
                    .map_err(|_| ErrorKind::InvalidInput)?,
            );
            if substitute.as_os_str().is_empty() || vfsi_core::path::requires_directory(target) {
                substitute.push(".")
            }
        } else {
            let mut depth = base.components().count() - 1;
            for part in target.components() {
                match part {
                    Component::Normal(_) => depth += 1,
                    Component::ParentDir => {
                        depth = depth.checked_sub(1).ok_or(ErrorKind::PermissionDenied)?
                    }
                    _ => {}
                }
            }
            substitute.push(target)
        }
        let directory =
            vfsi_core::path::requires_directory(target) || self.directory(&destination).is_ok();
        let file = native::relative(
            &parent,
            &name,
            FILE_GENERIC_WRITE | DELETE,
            FILE_CREATE,
            if directory {
                FILE_DIRECTORY_FILE
            } else {
                FILE_NON_DIRECTORY_FILE
            },
        )?;
        if let Err(error) = native::set_relative_target(&file, &substitute, target) {
            native::delete(&file)?;
            return Err(error);
        }
        Ok(())
    }
}
