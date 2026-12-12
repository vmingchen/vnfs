use std::ffi::OsStr;
use std::fs::{File, Metadata};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use crate::export::proc_fd_path;
use crate::operations::Words;

pub fn is_marker(metadata: &Metadata) -> bool {
    metadata.is_dir() && metadata.mode() & (libc::S_ISVTX | 0o111) == libc::S_ISVTX
}

pub struct Location {
    fs_root: PathBuf,
    server: Vec<u8>,
    target: PathBuf,
}

impl Location {
    pub fn read(root: &File, directory: &File) -> Option<Self> {
        let path = proc_fd_path(directory);
        let mut value = [0u8; 4096];
        // SAFETY: Both names are terminated and the live buffer holds value.len() bytes.
        let len = unsafe {
            libc::getxattr(
                path.as_ptr(),
                c"user.fs_location".as_ptr(),
                value.as_mut_ptr().cast(),
                value.len(),
            )
        };
        let value = value.get(..usize::try_from(len).ok()?)?;
        if value.contains(&0) || std::str::from_utf8(value).is_err() {
            return None;
        }
        let colon = value.iter().position(|&byte| byte == b':')?;
        let server = &value[..colon];
        let target = Path::new(OsStr::from_bytes(&value[colon + 1..]));
        if server.is_empty()
            || !target.is_absolute()
            || target
                .components()
                .any(|component| component == Component::ParentDir)
        {
            return None;
        }
        let directory = std::fs::read_link(Path::new(OsStr::from_bytes(path.to_bytes()))).ok()?;
        let root = proc_fd_path(root);
        let root = std::fs::read_link(Path::new(OsStr::from_bytes(root.to_bytes()))).ok()?;
        let fs_root = directory.strip_prefix(root).ok()?;
        Some(Self {
            fs_root: fs_root.to_path_buf(),
            server: server.to_vec(),
            target: target.to_path_buf(),
        })
    }

    pub fn fsid(&self) -> u64 {
        let mut hash = DefaultHasher::new();
        self.server.hash(&mut hash);
        self.target.hash(&mut hash);
        hash.finish()
    }

    pub fn encode(&self, out: &mut Words) {
        fn pathname(path: &Path, out: &mut Words) {
            let names = path.components().filter_map(|component| match component {
                Component::Normal(name) => Some(name.as_bytes()),
                _ => None,
            });
            out.word(names.clone().count() as u32);
            for name in names {
                out.opaque(name);
            }
        }
        pathname(&self.fs_root, out);
        out.word(1); // One location.
        out.word(1); // One server for this location.
        out.opaque(&self.server);
        pathname(&self.target, out);
    }
}
