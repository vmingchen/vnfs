//! Direct synchronous access to a SeaweedFS filer and its volume servers.
//! Use [SeaweedFs::builder] and import [VfsiExt] for batched calls.
//! For verified read-only connections use [Builder::tls] with [Tls::mutual].
//! TLS clients support native encrypted chunks. Experimental authenticated
//! writes require [Tls::with_write_access]. S3 server-side
//! encryption is unsupported.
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
mod gzip;
mod metrics;
pub use metrics::{Metrics, ReadEvent, Snapshot};
mod mutation;
pub use mutation::WriteSnapshot;
mod plan;
mod remote;
mod tls;
pub use tls::Tls;

use pb::{Entry, FuseAttributes};
#[cfg(test)]
use remote::check_file;
use remote::{Object, Remote, server_error, size, split, status};
use std::{
    collections::HashMap,
    future::Future,
    io::{ErrorKind, SeekFrom as Seek},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};
pub use vfsi_sync::{FsClient, ScalarExt, Vfsi, VfsiExt, api};
use vfsi_sync::{
    backend::{DirectorySymlinkPolicy, HandleBackend, VectorBackend, helpers},
    *,
};

/// Backend wrapped by [FsClient]. Each connection owns a distinct handle table.
pub struct SeaweedFs {
    watch: Option<remote::Watch>,
    removing: bool,
    read_only: bool,
    remote: Remote,
    driver: Driver,
    cache: Option<Cache>,
    root: PathBuf,
    handles: HashMap<i32, Handle>,
    next_fd: i32,
}
/// A cloneable, synchronous client sharing one connection.
pub type Client = FsClient<SeaweedFs>;

struct Handle {
    path: Option<String>,
    object: Object,
    flags: i32,
    offset: u64,
}

/// Resource and retry limits for reads. Use struct update syntax with
/// [Default] to override only the settings your workload needs.
#[derive(Clone, Copy, Debug)]
pub struct ReadPolicy {
    /// Deadline per file after initial lookup, including retries. Positive, at most one hour. Default 90 s.
    pub timeout: std::time::Duration,
    /// Deadline per endpoint setup or metadata operation including failover. From 10 ms to 30 s (default).
    pub metadata_timeout: std::time::Duration,
    /// Number of fresh route lookups per failed file read, from 0 to 4.
    pub max_refreshes: u8,
    /// Delay before the first refresh, at most 30 s. Doubles for each subsequent attempt.
    pub backoff: std::time::Duration,
    /// Maximum concurrent data requests in a batch, from 1 to 64. Defaults to 16.
    pub concurrency: usize,
    /// Maximum bytes returned per read, from 1 to 64 MiB.
    pub max_bytes: usize,
}
impl Default for ReadPolicy {
    fn default() -> Self {
        Self {
            timeout: std::time::Duration::from_secs(90),
            metadata_timeout: std::time::Duration::from_secs(30),
            max_refreshes: 1,
            backoff: std::time::Duration::from_millis(20),
            concurrency: 16,
            max_bytes: remote::MAX_READ,
        }
    }
}

impl ReadPolicy {
    fn validate(self) -> IoResult<Self> {
        use std::time::Duration;
        if !(1..=64).contains(&self.concurrency)
            || !(1..=remote::MAX_READ).contains(&self.max_bytes)
            || self.max_refreshes > 4
            || self.timeout.is_zero()
            || self.timeout > Duration::from_secs(3600)
            || !(Duration::from_millis(10)..=Duration::from_secs(30))
                .contains(&self.metadata_timeout)
            || self.backoff > Duration::from_secs(30)
        {
            return Err(IoError::new(
                ErrorKind::InvalidInput,
                "invalid SeaweedFS read policy",
            ));
        }
        Ok(self)
    }
}

/// Configure a filer connection. Absolute and relative paths start at the selected root.
pub struct Builder {
    metrics: Option<Metrics>,
    watch: bool,
    tls: Option<Tls>,
    read_only: bool,
    address: String,
    fallbacks: Vec<String>,
    policy: ReadPolicy,
    cache: Option<(usize, std::time::Duration)>,
    root: PathBuf,
}
impl Builder {
    /// Count outgoing requests. Pass a clone to aggregate multiple clients.
    pub fn metrics(mut self, metrics: Metrics) -> Self {
        self.metrics = Some(metrics);
        self
    }
    /// Reject write opens and filesystem mutations locally, including on clones.
    /// This client-side guard does not change the server's access controls.
    /// Read-only connections do not require rename support.
    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }

    /// Reuse metadata, complete reads, and single-page listings. Read-only
    /// clients also cache manifests and small partial reads for up to
    /// `ttl`. The byte budget covers file payloads and estimated metadata.
    /// Zero for either argument disables caching (the default). Other clients'
    /// changes may be stale until expiry. Local mutations flush the cache.
    /// Writable clients bypass cached paths for no-follow attribute checks.
    pub fn cache(mut self, bytes: usize, ttl: std::time::Duration) -> Self {
        self.cache = (bytes != 0 && !ttl.is_zero()).then_some((bytes, ttl));
        self
    }
    /// Invalidate cached data on filer metadata notifications.
    ///
    /// Requires [Self::read_only], a nonzero [Self::cache], and access to
    /// Ping and SubscribeMetadata. A background worker discards cached data
    /// after changes and bypasses the cache while reconnecting. Delivery is
    /// asynchronous. Keep a short TTL and disable caching for strict freshness.
    pub fn watch_metadata(mut self) -> Self {
        self.watch = true;
        self
    }

    /// Bound reads and metadata requests. Invalid limits fail at connect time.
    pub fn read_policy(mut self, policy: ReadPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Add a read-only failover endpoint. Repeat for up to seven backups.
    ///
    /// All filers must be online during connection and share a metadata store,
    /// master set and namespace configuration. Transient transport failures
    /// retry the current lookup or complete page on a verified peer. A successful
    /// fallback becomes preferred. Path errors never trigger failover.
    pub fn fallback_filer(mut self, address: impl Into<String>) -> Self {
        self.fallbacks.push(address.into());
        self
    }

    /// Choose an existing directory on the filer.
    pub fn root(mut self, path: impl AsRef<Path>) -> Self {
        self.root = path.as_ref().to_owned();
        self
    }
    /// Verify the filer over TLS and require HTTPS for all volume transfers.
    /// Use [Self::read_only] or explicitly enable [Tls::with_write_access].
    /// The default uses plaintext on both transports.
    pub fn tls(mut self, config: Tls) -> Self {
        self.tls = Some(config);
        self
    }
    /// Connect to a filer gRPC address and check the root directory.
    pub fn connect(self) -> IoResult<Client> {
        let root = normalize(Path::new("/"), &self.root)?;
        if self.watch && (!self.read_only || self.cache.is_none()) {
            return Err(IoError::new(
                ErrorKind::InvalidInput,
                "watch_metadata requires read_only and a nonzero cache",
            ));
        }
        let driver = if self.watch {
            Driver(Some(
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .enable_all()
                    .build()?,
            ))
        } else {
            Driver::new()?
        };
        let policy = self.policy.validate()?;
        let mut remote = driver.run(Remote::connect(
            self.address,
            self.read_only,
            self.fallbacks,
            policy,
            self.tls.as_ref(),
            self.metrics.as_ref(),
        ))?;
        let directory = driver.run(remote.object(&root))?;
        if !directory.entry.is_directory {
            return Err(ErrorKind::NotADirectory.into());
        }
        let watch = if self.watch {
            Some(driver.run(remote.watch(root.clone(), self.cache.unwrap()))?)
        } else {
            None
        };
        let cache = self.cache.map(|(bytes, ttl)| Cache::new(bytes, ttl));
        if let (Some(metrics), Some(cache)) = (&remote.metrics, &cache) {
            metrics.observe_cache(cache);
        }
        if self.read_only {
            remote.cache = cache.clone();
        }
        Ok(FsClient::new(SeaweedFs {
            watch,
            removing: false,
            read_only: self.read_only,
            remote,
            driver,
            cache,
            root: root.into(),
            handles: HashMap::new(),
            next_fd: 0,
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
    let raw = p.to_str().ok_or(ErrorKind::InvalidInput)?;
    if raw.is_empty() {
        return Err(ErrorKind::NotFound.into());
    }
    // A trailing directory marker must never become a regular file mutation.
    if raw.contains('\0')
        || raw.ends_with("/.")
        || (raw.ends_with('/') && !raw.trim_matches('/').is_empty())
    {
        return Err(ErrorKind::InvalidInput.into());
    }
    // Root is already normalized. Both absolute and relative names start there.
    let root = root.to_str().ok_or(ErrorKind::InvalidInput)?;
    let mut out = String::with_capacity(root.len() + raw.len() + 1);
    out.push_str(root);
    for part in raw.split('/') {
        match part {
            "" | "." => continue,
            ".." => return Err(ErrorKind::InvalidInput.into()),
            name => {
                if out.len() != 1 {
                    out.push('/');
                }
                out.push_str(name);
            }
        }
    }
    Ok(out)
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
            watch: false,
            metrics: None,
            read_only: false,
            address: address.into(),
            tls: None,
            fallbacks: Vec::new(),
            policy: ReadPolicy::default(),
            cache: None,
            root: "/".into(),
        }
    }
    /// Connect with the filer root as the client's root.
    pub fn connect(address: impl Into<String>) -> IoResult<Client> {
        Self::builder(address).connect()
    }
    fn sync_cache(&mut self) {
        if let Some(watch) = &mut self.watch
            && let Some(replacement) = watch.poll()
        {
            // Switch generations. A late completion on the previous cache
            // cannot repopulate the replacement.
            if let (Some(metrics), Some(cache)) = (&self.remote.metrics, &replacement) {
                metrics.observe_cache(cache);
            }
            self.remote.cache = replacement.clone();
            self.cache = replacement;
        }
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
        self.sync_cache();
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
                        if matches!(usage, Use::Attrs | Use::Read)
                            && let Some(hit) = self.cache.as_mut().and_then(|c| c.file(&p, usage))
                        {
                            metrics::count(&self.remote.metrics, |c| &c.path_hits);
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
        // Removal preflight must abort as a whole if one lookup group fails.
        let usage = if self.removing {
            Use::Fresh
        } else if !follow && !self.read_only {
            // TreeBuilder uses no-follow metadata to budget copies and
            // decide MergeSkip. Match the fresh lookups used by mutations.
            Use::UncachedAttrs
        } else {
            Use::Attrs
        };
        let found = self.objects(usage, attrs.iter().map(|a| &a.file))?;
        Ok(attrs
            .iter_mut()
            .zip(found)
            .map(|(a, o)| {
                let obj = o.map_err(failed)?;
                let mut result =
                    attributes(FileOperand::Cwd, a.masks, &obj.entry, follow).map_err(failed)?;
                result.file = std::mem::take(&mut a.file);
                *a = result;
                Ok(())
            })
            .collect())
    }
}

// Filer FileMode uses Go os.FileMode high type bits. Mounts also
// persist the low Unix special permission bits directly.
fn file_type(is_directory: bool, a: &FuseAttributes) -> IoResult<(VfType, u32)> {
    let mode = a.file_mode;
    if is_directory {
        return Ok((VfType::Directory, libc::S_IFDIR));
    }
    if !a.symlink_target.is_empty() || mode & (1 << 27) != 0 {
        return Ok((VfType::Symlink, libc::S_IFLNK));
    }
    let kind = match mode & (1 << 31 | 1 << 26 | 1 << 25 | 1 << 24 | 1 << 21 | 1 << 19) {
        0 => (VfType::Regular, libc::S_IFREG),
        m if m == 1 << 25 => (VfType::Fifo, libc::S_IFIFO),
        m if m == 1 << 24 => (VfType::Socket, libc::S_IFSOCK),
        m if m == 1 << 26 => (VfType::BlockDevice, libc::S_IFBLK),
        m if m == 1 << 21 || m == (1 << 26 | 1 << 21) => (VfType::CharDevice, libc::S_IFCHR),
        _ => return Err(unsupported()),
    };
    Ok(kind)
}

fn metadata(e: &Entry) -> IoResult<(&FuseAttributes, VfType, u32)> {
    let a = e.attributes.as_ref().ok_or(ErrorKind::InvalidData)?;
    let (ftype, kind) = file_type(e.is_directory, a)?;
    if ftype == VfType::Symlink && (a.symlink_target.is_empty() || a.symlink_target.contains('\0'))
    {
        return Err(ErrorKind::InvalidData.into());
    }
    if [a.mtime_ns, a.ctime_ns, a.atime_ns]
        .iter()
        .any(|ns| !(0..1_000_000_000).contains(ns))
        || e.hard_link_counter < 0
    {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok((a, ftype, kind))
}

fn attributes(file: FileOperand, masks: AttrMask, e: &Entry, follow: bool) -> IoResult<VfAttrs> {
    let (a, ftype, kind) = metadata(e)?;
    if follow && ftype == VfType::Symlink {
        return Err(unsupported());
    }
    let mut permissions = a.file_mode & 0o7777;
    for (flag, bit) in [(1 << 23, 0o4000), (1 << 22, 0o2000), (1 << 20, 0o1000)] {
        if a.file_mode & flag != 0 {
            permissions |= bit;
        }
    }
    let mut available = AttrMask::MODE
        | AttrMask::SIZE
        | AttrMask::UID
        | AttrMask::GID
        | AttrMask::MTIME
        | AttrMask::CTIME
        | AttrMask::ATIME;
    if !e.is_directory {
        available |= AttrMask::NLINK;
    }
    if a.inode != 0 {
        available |= AttrMask::FILEID
    }
    Ok(VfAttrs {
        file,
        masks,
        returned: masks & available,
        ftype,
        mode: kind | permissions,
        size: if ftype == VfType::Symlink {
            a.symlink_target.len() as u64
        } else {
            size(e)
        },
        nlink: e.hard_link_counter.max(1) as u32,
        uid: a.uid,
        gid: a.gid,
        fileid: a.inode,
        mtime_sec: a.mtime,
        mtime_nsec: a.mtime_ns as u32,
        atime_sec: a.atime,
        atime_nsec: a.atime_ns as u32,
        ctime_sec: if a.ctime == 0 && a.ctime_ns == 0 {
            a.mtime
        } else {
            a.ctime
        },
        ctime_nsec: if a.ctime == 0 && a.ctime_ns == 0 {
            a.mtime_ns
        } else {
            a.ctime_ns
        } as u32,
        ..Default::default()
    })
}

/// Exercise untrusted endpoint, file identifier and manifest parsing without I/O.
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub fn fuzz_metadata(data: &[u8]) {
    if data.len() <= 65536 {
        remote::fuzz_input(data);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn special_metadata_survives_projection_without_permitting_data_reads() {
        for (mode, kind) in [
            (1 << 25, VfType::Fifo),
            (1 << 24, VfType::Socket),
            (1 << 26, VfType::BlockDevice),
            (1 << 21, VfType::CharDevice),
            (1 << 21 | 1 << 26, VfType::CharDevice),
            (1 << 27, VfType::Symlink),
        ] {
            let e = Entry {
                hard_link_counter: 2,
                attributes: Some(FuseAttributes {
                    file_mode: mode | 0o1750 | (1 << 23) | (1 << 22),
                    mtime: 3,
                    mtime_ns: 5,
                    symlink_target: if kind == VfType::Symlink {
                        "../é".into()
                    } else {
                        String::new()
                    },
                    ..Default::default()
                }),
                ..Default::default()
            };
            assert!(check_file(&e).is_err());
            let a = attributes(
                FileOperand::Cwd,
                AttrMask::all(),
                &cache::project(&e),
                false,
            )
            .unwrap();
            assert_eq!(a.ftype, kind);
            assert_eq!(a.mode & 0o7777, 0o7750);
            assert_eq!(a.nlink, 2);
            assert_eq!((a.ctime_sec, a.ctime_nsec), (3, 5));
            if kind == VfType::Symlink {
                assert_eq!(a.size, 5);
            }
        }
        let e = Entry {
            attributes: Some(FuseAttributes {
                mtime_ns: -1,
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(attributes(FileOperand::Cwd, AttrMask::all(), &e, false).is_err());
    }

    #[test]
    fn read_policy_rejects_invalid_limits_before_connecting() {
        for policy in [
            ReadPolicy {
                timeout: std::time::Duration::ZERO,
                ..Default::default()
            },
            ReadPolicy {
                metadata_timeout: std::time::Duration::ZERO,
                ..Default::default()
            },
            ReadPolicy {
                concurrency: 0,
                ..Default::default()
            },
            ReadPolicy {
                max_bytes: remote::MAX_READ + 1,
                ..Default::default()
            },
            ReadPolicy {
                max_refreshes: 5,
                ..Default::default()
            },
            ReadPolicy {
                backoff: std::time::Duration::MAX,
                ..Default::default()
            },
        ] {
            assert_eq!(
                SeaweedFs::builder("unused")
                    .read_policy(policy)
                    .connect()
                    .err()
                    .unwrap()
                    .kind(),
                ErrorKind::InvalidInput
            );
        }
    }
    #[test]
    fn rooted_names() {
        let root = Path::new("/base");
        assert_eq!(
            normalize(Path::new("/"), Path::new("///a//./b")).unwrap(),
            "/a/b"
        );
        assert_eq!(normalize(root, Path::new("///")).unwrap(), "/base");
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
        for id in [
            "+1,0123456789",
            "1,0123456789012345678901234",
            "12",
            "9,123",
            "9,deadbeef00/..",
            "a,0123456789",
        ] {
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
                sse_type: 1,
                ..Default::default()
            },
            pb::FileChunk {
                cipher_key: vec![1],
                ..Default::default()
            },
        ] {
            e.chunks = vec![chunk];
            assert_eq!(check_file(&e).unwrap_err().kind(), ErrorKind::Unsupported);
        }
    }
}
