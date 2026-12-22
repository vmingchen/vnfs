//! Remove children by single-component opens relative to retained directories.
//! Never reconstruct a deletion path from a previously enumerated parent name.
use crate::{
    directory::{self, Listing},
    native,
};
use std::{
    collections::HashMap,
    fs::File,
    io::{self, ErrorKind},
    os::windows::fs::MetadataExt,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
};
use vfsi_sync::{AttrMask, RemoveOptions, VfDir, backend::DirectorySymlinkPolicy};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ATTRIBUTE_REPARSE_POINT, FILE_LIST_DIRECTORY,
};

pub struct Directories {
    pub(crate) owner: u64,
    next: i32,
    files: HashMap<i32, File>,
}
impl Directories {
    pub fn new() -> Self {
        static OWNER: AtomicU64 = AtomicU64::new(1);
        Self {
            owner: OWNER.fetch_add(1, Ordering::Relaxed),
            next: 0,
            files: HashMap::new(),
        }
    }
    #[cfg(feature = "test-faults")]
    pub fn len(&self) -> usize {
        self.files.len()
    }
    pub fn open(&mut self, path: &Path) -> io::Result<VfDir> {
        validate_root(path)?;
        let file = directory::open(path, DirectorySymlinkPolicy::NoFollow)?;
        self.insert(file)
    }
    pub fn insert(&mut self, file: File) -> io::Result<VfDir> {
        self.next = self.next.checked_add(1).ok_or(ErrorKind::OutOfMemory)?;
        self.files.insert(self.next, file);
        Ok(VfDir::Descriptor {
            fd: self.next,
            owner: self.owner,
        })
    }
    fn id(&self, dir: &VfDir) -> io::Result<i32> {
        match dir {
            VfDir::Descriptor { fd, owner }
                if *owner == self.owner && self.files.contains_key(fd) =>
            {
                Ok(*fd)
            }
            _ => Err(ErrorKind::InvalidInput.into()),
        }
    }
    pub fn close(&mut self, dir: &VfDir) -> io::Result<()> {
        let id = self.id(dir)?;
        self.files.remove(&id);
        Ok(())
    }
    pub fn empty(&self, dir: &VfDir) -> io::Result<()> {
        let file = &self.files[&self.id(dir)?];
        empty(file)
    }
}

pub fn validate(options: RemoveOptions) -> io::Result<()> {
    let supported = options
        .parallelism()
        .map_or_else(RemoveOptions::default, |n| {
            RemoveOptions::new().with_parallelism(n)
        });
    if supported != options {
        return Err(ErrorKind::Unsupported.into());
    }
    Ok(())
}
pub fn validate_root(path: &Path) -> io::Result<()> {
    if path.file_name().is_none() || vfsi_core::path::terminal_dot(path) {
        return Err(ErrorKind::InvalidInput.into());
    }
    Ok(())
}
fn ordinary_dir(file: &File) -> io::Result<bool> {
    let md = file.metadata()?;
    Ok(md.is_dir() && md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0)
}
pub fn tree(path: &Path, keep: bool) -> io::Result<()> {
    validate_root(path)?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let base = directory::open(parent, DirectorySymlinkPolicy::NoFollow)?;
    let access = FILE_LIST_DIRECTORY | if keep { 0 } else { DELETE };
    let dir = native::child(&base, path.file_name().unwrap(), access)?;
    if !ordinary_dir(&dir)? {
        return Err(ErrorKind::NotADirectory.into());
    }
    empty(&dir)?;
    if !keep {
        native::delete(&dir)?
    }
    Ok(())
}

fn scan(file: &File) -> io::Result<Listing> {
    Listing::new(Path::new(""), file.try_clone()?)
}

pub fn empty(file: &File) -> io::Result<()> {
    // Keep the delete handle alive until the independent enumeration closes.
    let mut stack: Vec<(Option<File>, Listing)> = vec![(None, scan(file)?)];
    while let Some((_, parent)) = stack.last_mut() {
        if let Some(item) = parent.read(AttrMask::MODE)? {
            let name = item
                .file
                .path()
                .and_then(Path::file_name)
                .ok_or(ErrorKind::InvalidData)?;
            let child = native::child(
                &parent.file,
                name,
                DELETE
                    | if item.ftype == vfsi_sync::VfType::Directory {
                        FILE_LIST_DIRECTORY
                    } else {
                        0
                    },
            )?;
            if ordinary_dir(&child)? {
                let listing = scan(&child)?;
                stack.push((Some(child), listing));
            } else {
                native::delete(&child)?
            }
        } else {
            let (child, listing) = stack.pop().unwrap();
            drop(listing);
            if let Some(child) = child {
                native::delete(&child)?;
            }
        }
    }
    if scan(file)?.read(AttrMask::MODE)?.is_some() {
        return Err(ErrorKind::DirectoryNotEmpty.into());
    }
    Ok(())
}
