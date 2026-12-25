//! Direct synchronous access to a SeaweedFS filer and its volume servers.
//! Use [SeaweedFs::builder] and import [VfsiExt] for batched calls.
//! This experimental backend targets trusted Linux clusters. See the README
//! for the supported storage formats and consistency limitations.
//!
//! ```no_run
//! use vfsi_seaweedfs::{SeaweedFs, VfsiExt};
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let fs = SeaweedFs::builder("127.0.0.1:18888").read_only().connect()?;
//! let contents = fs.vread(&["docs/title", "docs/body"])?;
//! # Ok(())
//! # }
//! ```
#![cfg(target_os = "linux")]

#[allow(dead_code, clippy::all)]
mod pb {
    tonic::include_proto!("filer_pb");
}
mod backend;
mod cache;
use cache::{Cache, Use};
mod mutation;
mod plan;
mod remote;

use pb::{Entry, FuseAttributes};
use remote::{Object, Remote, check_file, server_error, size, split, status};
use std::{
    collections::HashMap,
    future::Future,
    io::{ErrorKind, SeekFrom as Seek},
    path::{Component, Path, PathBuf},
    sync::{Arc, OnceLock},
};
pub use vfsi_sync::{FsClient, ScalarExt, Vfsi, VfsiExt, api};
use vfsi_sync::{
    backend::{DirectorySymlinkPolicy, HandleBackend, VectorBackend, helpers},
    *,
};

/// Backend wrapped by [FsClient]. Each connection owns a distinct handle table.
pub struct SeaweedFs {
    read_only: bool,
    remote: Remote,
    driver: Driver,
    cache: Option<Cache>,
    root: PathBuf,
    handles: HashMap<i32, Handle>,
    next: i32,
}
/// A cloneable, synchronous client sharing one connection.
pub type Client = FsClient<SeaweedFs>;

struct Handle {
    path: Option<String>,
    object: Object,
    flags: i32,
    offset: u64,
}

/// Configure a filer connection. Absolute and relative paths start at the selected root.
pub struct Builder {
    read_only: bool,
    address: String,
    cache: Option<Cache>,
    root: PathBuf,
}
impl Builder {
    /// Reject write opens and filesystem mutations locally, including on clones.
    /// This client-side guard does not change the server's access controls.
    /// Read-only connections do not require rename support.
    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }

    /// Reuse path metadata, complete reads and single-page listings for up to
    /// `ttl`. The byte budget covers file payloads and estimated metadata.
    /// Zero for either argument disables caching (the default). Other clients'
    /// changes may be stale until expiry. Local mutations flush the cache.
    pub fn cache(mut self, bytes: usize, ttl: std::time::Duration) -> Self {
        self.cache = (bytes != 0 && !ttl.is_zero()).then(|| Cache::new(bytes, ttl));
        self
    }
    /// Choose an existing directory on the filer.
    pub fn root(mut self, path: impl AsRef<Path>) -> Self {
        self.root = path.as_ref().to_owned();
        self
    }
    /// Connect to a plaintext filer gRPC address and check the root directory.
    pub fn connect(self) -> IoResult<Client> {
        let root = normalize(Path::new("/"), &self.root)?;
        let driver = Driver::new()?;
        let remote = driver.run(Remote::connect(self.address, self.read_only))?;
        let directory = driver.run(remote.object(&root))?;
        if !directory.entry.is_directory {
            return Err(ErrorKind::NotADirectory.into());
        }
        Ok(FsClient::new(SeaweedFs {
            read_only: self.read_only,
            remote,
            driver,
            cache: self.cache,
            root: root.into(),
            handles: HashMap::new(),
            next: 1,
        }))
    }
}

// Each synchronous client drives its own control connection on the caller's
// thread. A client may move to another thread between operations.
struct Driver(Option<tokio::runtime::Runtime>);
impl Driver {
    fn new() -> IoResult<Self> {
        Ok(Self(Some(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?,
        )))
    }
    fn run<T>(&self, f: impl Future<Output = IoResult<T>>) -> IoResult<T> {
        if tokio::runtime::Handle::try_current().is_ok() {
            return Err(IoError::other(
                "use a dedicated OS thread for synchronous SeaweedFS calls",
            ));
        }
        self.0.as_ref().unwrap().block_on(f)
    }
}
impl Drop for Driver {
    fn drop(&mut self) {
        // The final client reference can also be dropped inside an async task.
        if tokio::runtime::Handle::try_current().is_ok() {
            self.0.take().unwrap().shutdown_background();
        }
    }
}

fn normalize(root: &Path, p: &Path) -> IoResult<String> {
    if p.as_os_str().is_empty() {
        return Err(ErrorKind::NotFound.into());
    }
    // Path::components drops final directory markers. Never turn a
    // directory-only spelling into a regular file mutation.
    let raw = p.as_os_str().as_encoded_bytes();
    if raw.ends_with(b"/.") || (raw.ends_with(b"/") && raw.iter().any(|&b| b != b'/')) {
        return Err(ErrorKind::InvalidInput.into());
    }
    let mut out = PathBuf::with_capacity(root.as_os_str().len() + raw.len() + 1);
    out.push(root);
    for c in p.components() {
        match c {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(name) => out.push(name),
            _ => return Err(ErrorKind::InvalidInput.into()),
        }
    }
    let s = out
        .into_os_string()
        .into_string()
        .map_err(|_| ErrorKind::InvalidInput)?;
    if s.contains('\0') {
        return Err(ErrorKind::InvalidInput.into());
    }
    Ok(s)
}
fn invalid_fd() -> IoError {
    IoError::from_raw_os_error(libc::EBADF)
}
fn failed(e: IoError) -> OpError {
    OpError::failed(e, None)
}
fn unsupported() -> IoError {
    ErrorKind::Unsupported.into()
}

impl SeaweedFs {
    /// Address is the filer gRPC endpoint, usually `host:18888`.
    pub fn builder(address: impl Into<String>) -> Builder {
        Builder {
            read_only: false,
            address: address.into(),
            cache: None,
            root: "/".into(),
        }
    }
    /// Connect with the filer root as the client's root.
    pub fn connect(address: impl Into<String>) -> IoResult<Client> {
        Self::builder(address).connect()
    }
    fn path(&self, path: &Path) -> IoResult<String> {
        normalize(&self.root, path)
    }
    fn operand(&self, file: &FileOperand) -> IoResult<String> {
        match file {
            FileOperand::Cwd => self.path(Path::new("/")),
            FileOperand::Fd(fd) => self
                .handles
                .get(fd)
                .ok_or_else(invalid_fd)?
                .path
                .clone()
                .ok_or(ErrorKind::NotFound.into()),
            _ => self.path(file.path().ok_or_else(unsupported)?),
        }
    }
    fn require_writable(&self) -> IoResult<()> {
        if self.read_only {
            return Err(IoError::from_raw_os_error(libc::EROFS));
        }
        Ok(())
    }
    fn mutable_path(&self, p: &Path) -> IoResult<String> {
        self.require_writable()?;
        let path = self.path(p)?;
        if Path::new(&path) == self.root {
            return Err(ErrorKind::PermissionDenied.into());
        }
        Ok(path)
    }

    // Preserve failed positions without submitting invalid names or handles to the filer.
    fn objects<'a>(
        &mut self,
        usage: Use,
        files: impl Iterator<Item = &'a FileOperand>,
    ) -> IoResult<Vec<IoResult<Object>>> {
        let mut paths = Vec::with_capacity(files.size_hint().0);
        // The common all-path batch already comes back in input order.
        // Allocate a position map only for handles, invalid paths or hits.
        let mut local = Vec::new();
        for (index, f) in files.enumerate() {
            let result = match f {
                FileOperand::Fd(fd) => self
                    .handles
                    .get(fd)
                    .map(|h| h.object.clone())
                    .ok_or_else(invalid_fd),
                _ => match self.operand(f) {
                    Err(e) => Err(e),
                    Ok(p) => {
                        if usage != Use::Fresh
                            && let Some(hit) = self.cache.as_mut().and_then(|c| c.file(&p, usage))
                        {
                            Ok(hit)
                        } else {
                            paths.push(p);
                            continue;
                        }
                    }
                },
            };
            local.push((index, result));
        }
        let results = if paths.is_empty() {
            Vec::new()
        } else {
            self.driver.run(self.remote.resolve(&paths, usage))?
        };
        if usage == Use::Attrs
            && let Some(cache) = &mut self.cache
        {
            for (path, result) in paths.into_iter().zip(&results) {
                if let Ok(o) = result {
                    cache.store(path, &o.entry, None)
                }
            }
        }
        if local.is_empty() {
            return Ok(results);
        }
        let total = results.len() + local.len();
        let mut local = local.into_iter().peekable();
        let mut found = results.into_iter();
        Ok((0..total)
            .map(|index| match local.next_if(|(i, _)| *i == index) {
                Some((_, item)) => item,
                None => found.next().unwrap(),
            })
            .collect())
    }
    fn attrs(&mut self, attrs: &mut [VfAttrs], follow: bool) -> EachResult<()> {
        let found = self.objects(Use::Attrs, attrs.iter().map(|a| &a.file))?;
        Ok(attrs
            .iter_mut()
            .zip(found)
            .map(|(a, o)| {
                let obj = o.map_err(failed)?;
                *a = attributes(a.file.clone(), a.masks, &obj.entry, follow).map_err(failed)?;
                Ok(())
            })
            .collect())
    }
}

fn attributes(file: FileOperand, masks: AttrMask, e: &Entry, follow: bool) -> IoResult<VfAttrs> {
    let a = e.attributes.as_ref().ok_or(ErrorKind::InvalidData)?;
    let (ftype, kind) = if e.is_directory {
        (VfType::Directory, libc::S_IFDIR)
    } else if !a.symlink_target.is_empty() || a.file_mode & (1 << 27) != 0 {
        if follow {
            return Err(unsupported());
        }
        (VfType::Symlink, libc::S_IFLNK)
    } else if a.file_mode & (1 << 25 | 1 << 24 | 1 << 26 | 1 << 19) != 0 {
        return Err(unsupported());
    } else {
        (VfType::Regular, libc::S_IFREG)
    };
    let mut available = AttrMask::MODE
        | AttrMask::SIZE
        | AttrMask::UID
        | AttrMask::GID
        | AttrMask::MTIME
        | AttrMask::CTIME
        | AttrMask::ATIME;
    if a.inode != 0 {
        available |= AttrMask::FILEID
    }
    Ok(VfAttrs {
        file,
        masks,
        returned: masks & available,
        ftype,
        mode: kind | (a.file_mode & 0o777),
        size: size(e),
        uid: a.uid,
        gid: a.gid,
        fileid: a.inode,
        mtime_sec: a.mtime,
        mtime_nsec: a.mtime_ns as u32,
        atime_sec: a.atime,
        atime_nsec: a.atime_ns as u32,
        ctime_sec: a.ctime,
        ctime_nsec: a.ctime_ns as u32,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rooted_names() {
        let root = Path::new("/base");
        for p in ["name", "/name", "./name"] {
            assert_eq!(normalize(root, Path::new(p)).unwrap(), "/base/name");
        }
        for p in ["", "..", "a/../b", "/../other", "x\0y", "x/.", "x/"] {
            assert!(normalize(root, Path::new(p)).is_err());
        }
    }

    #[test]
    fn canonical_chunk_ids() {
        let mut c = pb::FileChunk {
            fid: Some(pb::FileId {
                volume_id: 9,
                file_key: 0x123,
                cookie: 15,
            }),
            ..Default::default()
        };
        assert_eq!(remote::fid(&c).unwrap(), "9,01230000000f");
        for id in ["12", "9,123", "9,deadbeef00/..", "a,0123456789"] {
            c.file_id = id.into();
            assert!(remote::fid(&c).is_err());
        }
    }

    #[test]
    fn reject_unreadable_chunks() {
        let mut e = Entry {
            attributes: Some(Default::default()),
            ..Default::default()
        };
        assert!(check_file(&e).is_ok());
        for chunk in [
            pb::FileChunk {
                is_compressed: true,
                ..Default::default()
            },
            pb::FileChunk {
                cipher_key: vec![1],
                ..Default::default()
            },
            pb::FileChunk {
                is_chunk_manifest: true,
                ..Default::default()
            },
        ] {
            e.chunks = vec![chunk];
            assert_eq!(check_file(&e).unwrap_err().kind(), ErrorKind::Unsupported);
        }
    }
}
