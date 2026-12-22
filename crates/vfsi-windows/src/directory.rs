//! Enumerate an open directory. Each continuation owns the original handle
//! and the unconsumed part of a single Windows enumeration buffer.
use crate::native;
use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, ErrorKind},
    mem::offset_of,
    os::windows::ffi::OsStringExt,
    path::{Component, Path, PathBuf, Prefix},
};
use vfsi_sync::{backend::DirectorySymlinkPolicy as Policy, *};
use windows_sys::Win32::Storage::FileSystem::*;

pub(crate) fn open(path: &Path, policy: Policy) -> io::Result<File> {
    if path.as_os_str().is_empty() {
        return Err(ErrorKind::InvalidInput.into());
    }
    if policy == Policy::Follow {
        return native::directory(path, true);
    }
    if policy == Policy::FollowParents && !vfsi_core::path::terminal_dot(path) {
        return check(native::directory(path, false)?);
    }
    // Anchor traversal before looking up any names. Reject ambiguous drive-relative
    // paths and parents instead of normalizing through a possible junction.
    let mut components = path.components().peekable();
    let mut current = match components.peek().copied() {
        Some(Component::Prefix(p))
            if path.is_absolute()
                && matches!(
                    p.kind(),
                    Prefix::Disk(_)
                        | Prefix::VerbatimDisk(_)
                        | Prefix::UNC(..)
                        | Prefix::VerbatimUNC(..)
                ) =>
        {
            components.next();
            if components.peek() == Some(&Component::RootDir) {
                components.next();
            }
            let mut base = p.as_os_str().to_owned();
            base.push(r"\");
            native::directory(Path::new(&base), false)?
        }
        Some(Component::RootDir) => {
            components.next();
            native::directory(Path::new(r"\"), false)?
        }
        Some(Component::Prefix(_)) => return Err(ErrorKind::Unsupported.into()),
        _ => native::directory(Path::new("."), false)?,
    };
    for component in components {
        match component {
            Component::CurDir => continue,
            Component::Normal(name) => {
                current = check(native::child(
                    &current,
                    name,
                    FILE_LIST_DIRECTORY | FILE_TRAVERSE,
                )?)?
            }
            _ => return Err(ErrorKind::Unsupported.into()),
        }
    }
    check(current)
}

pub(crate) fn check(file: File) -> io::Result<File> {
    use std::os::windows::fs::MetadataExt;
    let md = file.metadata()?;
    if md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(vfsi_core::internal::errors::from_errno(libc::ELOOP));
    }
    if !md.is_dir() {
        return Err(ErrorKind::NotADirectory.into());
    }
    Ok(file)
}

pub(crate) struct Listing {
    root: PathBuf,
    pub(crate) file: File,
    volume: u128,
    buffer: Vec<u8>,
    next: Option<usize>,
    restart: bool,
    finished: bool,
}

impl Listing {
    pub fn new(root: &Path, file: File) -> io::Result<Self> {
        let (volume, _, _) = native::identity(&file)?;
        Ok(Self {
            root: root.into(),
            file,
            volume,
            buffer: vec![0; 16384],
            next: None,
            restart: true,
            finished: false,
        })
    }
    pub fn read(&mut self, masks: AttrMask) -> io::Result<Option<VfAttrs>> {
        use FILE_ID_BOTH_DIR_INFO as Record;
        loop {
            if self.finished {
                return Ok(None);
            }
            if self.next.is_none() {
                if !native::read_directory(
                    &self.file,
                    &mut self.buffer,
                    std::mem::take(&mut self.restart),
                )? {
                    self.finished = true;
                    return Ok(None);
                }
                self.next = Some(0);
            }
            let index = self.next.take().unwrap();
            let bytes = self.buffer.get(index..).ok_or(ErrorKind::InvalidData)?;
            const NAME: usize = offset_of!(Record, FileName);
            if bytes.len() < NAME {
                return Err(ErrorKind::InvalidData.into());
            }
            // Decode only the fixed fields we need. The variable UTF-16 name
            // may be shorter than the padded C struct.
            macro_rules! field {
                ($name:ident,$ty:ty) => {{
                    let start = offset_of!(Record, $name);
                    <$ty>::from_le_bytes(bytes[start..start + size_of::<$ty>()].try_into().unwrap())
                }};
            }
            let next = field!(NextEntryOffset, u32) as usize;
            let len = field!(FileNameLength, u32) as usize;
            if len == 0 || !len.is_multiple_of(2) || len > bytes.len() - NAME {
                return Err(ErrorKind::InvalidData.into());
            }
            if next != 0 {
                if next < NAME + len || next >= bytes.len() {
                    return Err(ErrorKind::InvalidData.into());
                }
                self.next = Some(index + next);
            }
            let name = OsString::from_wide(
                &bytes[NAME..NAME + len]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|b| u16::from_le_bytes([b[0], b[1]]))
                    .collect::<Vec<_>>(),
            );
            if name == "." || name == ".." {
                continue;
            }
            if Path::new(&name).file_name() != Some(OsStr::new(&name)) {
                return Err(ErrorKind::InvalidData.into());
            }
            let flags = field!(FileAttributes, u32);
            let (ftype, mode) = if flags & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                (VfType::Symlink, 0o120000)
            } else if flags & FILE_ATTRIBUTE_DIRECTORY != 0 {
                (VfType::Directory, 0o040111)
            } else {
                (VfType::Regular, 0o100000)
            };
            let (atime_sec, atime_nsec) = parts(field!(LastAccessTime, i64));
            let (mtime_sec, mtime_nsec) = parts(field!(LastWriteTime, i64));
            let (ctime_sec, ctime_nsec) = parts(field!(ChangeTime, i64));
            return Ok(Some(VfAttrs {
                file: FileOperand::from_path_buf(self.root.join(name)),
                masks,
                returned: masks
                    & (AttrMask::MODE
                        | AttrMask::SIZE
                        | AttrMask::identity()
                        | AttrMask::ATIME
                        | AttrMask::MTIME
                        | AttrMask::BLOCKS
                        | AttrMask::CTIME),
                ftype,
                mode: mode
                    | if flags & FILE_ATTRIBUTE_READONLY != 0 {
                        0o444
                    } else {
                        0o666
                    },
                size: field!(EndOfFile, u64),
                blocks: field!(AllocationSize, u64).div_ceil(512),
                fileid: field!(FileId, u64),
                fs_id: self.volume,
                atime_sec,
                atime_nsec,
                mtime_sec,
                mtime_nsec,
                ctime_sec,
                ctime_nsec,
                ..Default::default()
            }));
        }
    }
}

pub(crate) fn parts(ticks: i64) -> (i64, u32) {
    (
        ticks.div_euclid(10_000_000) - 11_644_473_600,
        ticks.rem_euclid(10_000_000) as u32 * 100,
    )
}

struct Cursor {
    owner: u64,
    listing: Listing,
    pending: VfAttrs,
    policy: Policy,
    masks: AttrMask,
}
pub fn page(
    owner: u64,
    dir: &Path,
    masks: AttrMask,
    cursor: Option<DirPageCursor>,
    size: usize,
    policy: Policy,
    open_dir: impl FnOnce() -> io::Result<File>,
) -> IoResult<(Vec<VfAttrs>, Option<DirPageCursor>)> {
    if size == 0 {
        return Err(ErrorKind::InvalidInput.into());
    }
    let mut out = Vec::new();
    let mut listing = if let Some(cursor) = cursor {
        let state = cursor.into_state::<Cursor>()?;
        if state.owner != owner
            || state.listing.root != dir
            || state.policy != policy
            || !state.masks.contains(masks)
        {
            return Err(ErrorKind::InvalidInput.into());
        }
        let mut pending = state.pending;
        pending.masks = masks;
        pending.returned &= masks;
        out.push(pending);
        state.listing
    } else {
        Listing::new(dir, open_dir()?)?
    };
    while out.len() < size.min(ListDirOptions::new().page_size()) {
        let Some(entry) = listing.read(masks)? else {
            return Ok((out, None));
        };
        out.push(entry)
    }
    let next = listing.read(masks)?.map(|pending| {
        DirPageCursor::new(Cursor {
            owner,
            listing,
            pending,
            policy,
            masks,
        })
    });
    Ok((out, next))
}
