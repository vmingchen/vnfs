//! Batch local filesystem operations using ordered POSIX syscalls.
//!
//! Assemble a tree with [`VfsiExt::tree_builder`] and execute the plan with
//! [`api::TreeBuilder::build`]. Select [`api::TreeBuildMode::Fresh`] to
//! create an absent root under an existing parent without staging.
//!
//! Call [`vread`], [`vwrite`] or [`vlist`] directly. Relative paths use the
//! process working directory. Absolute paths start at the system root.
//! The OS resolves symlinks and parent components in traversal order.
//!
//! For generic [`Vfsi`] code, retained handles or custom limits, use
//! [`local()`]. The [`api`] module provides request and result types.
//!
//! Backend implementers can use [`backend()`] for a rooted namespace.
//!
//! A positive short read is progress, not proof of EOF. Local reads report EOF
//! only after a nonempty request returns no bytes, without extra metadata probes.
//! Writes are buffered and report `stable = false`; request durability explicitly
//! with `Vfsi::vfsync_each`.
//!
//! # Write a directory tree
//!
//! Use [`api::TreeBuilder::add_stream`] for short-lived readers and
//! [`api::TreeBuilder::add_writer`] for generated chunks. Both run immediately.
//! The example needs atomic no-replace rename support.
//!
//! ```no_run
//! use vfsi_posix::api::TreeBuildMode;
//! fn unpack(input: impl std::io::Read) -> Result<(), Box<dyn std::error::Error>> {
//!     vfsi_posix::tree_builder("out")
//!         .with_mode(TreeBuildMode::Atomic)
//!         .add_stream("docs/data.bin", input)
//!         .add_writer("index", |file| writeln!(file, "docs/data.bin"))
//!         .build()?;
//!     Ok(())
//! }
//! ```
//!
//! [`api::TreeOptions`] defaults to [`api::TreeBuildMode::MergeStrict`], which
//! publishes files individually. On Linux, [`api::TreeBuildMode::Replace`]
//! stages the entire tree and exchanges it with an existing directory.
//!
//! On other Unix systems, starting I/O in `Replace` mode clears the destination
//! immediately. `MergeStrict` and `MergeSkip` use hard links for completed writes
//! and copies. `Atomic` roots require no-replace rename.

pub use vfsi_core::{ScalarExt, Vfsi, VfsiExt, api, native_status, transport_kind};
pub use vfsi_sync::FsClient;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::{File, FileTimes, OpenOptions};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{
    DirBuilderExt, FileExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt, symlink,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};
use vfsi_sync::backend::{HandleBackend, VectorBackend};
use vfsi_sync::*;

#[cfg(feature = "test-faults")]
use vfsi_core::internal::faults::{FaultInjector, OpenFaultPoint};
use vfsi_core::path::{cstring_from_bytes, normalize_bytes, path_bytes};

#[cfg(test)]
std::thread_local! {
    static XATTR_QUERY_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static XATTR_QUERY_ERROR: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) };
}

pub mod io;
mod posix;
mod removal;
pub use posix::{PosixIo, backend};
mod standalone;
#[doc(hidden)]
pub use posix::rooted_client;
pub use standalone::*;

fn checked_offset(base: u64, delta: u64, _index: usize) -> IoResult<u64> {
    base.checked_add(delta)
        .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EOVERFLOW))
}

// Sort by object identity and start offset, so aliases are checked together
// without comparing every pair of unrelated writes. Empty writes cannot race.
fn writes_overlap(ranges: &mut Vec<((u64, u64), u64, u64)>) -> bool {
    ranges.retain(|&(_, start, end)| start < end);
    ranges.sort_unstable();
    ranges
        .windows(2)
        .any(|pair| pair[0].0 == pair[1].0 && pair[1].1 < pair[0].2)
}

#[cfg(test)]
mod io_range_tests {
    use super::writes_overlap;

    #[test]
    fn sorted_overlap_checks_preserve_alias_empty_and_adjacent_semantics() {
        for (mut ranges, expected) in [
            (vec![((1, 1), 8, 12), ((1, 1), 0, 8)], false),
            (vec![((1, 1), 8, 12), ((1, 1), 0, 9)], true),
            (vec![((1, 1), 0, 20), ((1, 1), 2, 3)], true),
            (vec![((1, 1), 0, 20), ((1, 1), 2, 2)], false),
            (vec![((1, 1), 0, 8), ((2, 1), 0, 8)], false),
            (vec![((1, 1), 0, 8), ((1, 2), 0, 8)], false),
        ] {
            assert_eq!(writes_overlap(&mut ranges), expected);
        }
        // Large/reversed vectors exercise the scalable sorted path without
        // brittle wall-clock assertions.
        let mut ranges: Vec<_> = (0..32_768)
            .rev()
            .map(|i| ((1, 1), i * 2, i * 2 + 1))
            .collect();
        assert!(!writes_overlap(&mut ranges));
        ranges.push(((1, 1), 100, 102));
        assert!(writes_overlap(&mut ranges));
    }
}

#[cfg(target_os = "linux")]
fn rename_error(
    error: std::io::Error,
    _index: usize,
    source_is_directory: bool,
    destination_is_directory: bool,
    source: &Path,
    destination: &Path,
) -> std::io::Error {
    match error.raw_os_error() {
        Some(libc::EOPNOTSUPP | libc::ENOSYS) => {
            std::io::Error::from(std::io::ErrorKind::Unsupported)
        }
        // Both renameat2 flags are known-valid constants. EINVAL identifies
        // missing support except when a directory would contain itself.
        Some(libc::EINVAL)
            if !(source_is_directory && destination.starts_with(source)
                || destination_is_directory && source.starts_with(destination)) =>
        {
            std::io::Error::from(std::io::ErrorKind::Unsupported)
        }
        _ => error,
    }
}

/// Open state for a descriptor on the local filesystem.
struct LocalOpen {
    file: Arc<File>,
    // Device/inode identity cannot change while this descriptor pins the object.
    // Cache only identity, never size/timestamps or pathname-based metadata.
    identity: std::cell::Cell<Option<(u64, u64)>>,
    path: PathBuf,
    cur_offset: u64,
    append: bool,
}

impl LocalOpen {
    fn identity(&self) -> IoResult<(u64, u64)> {
        if let Some(identity) = self.identity.get() {
            return Ok(identity);
        }
        let metadata = self.file.metadata()?;
        let identity = (metadata.dev(), metadata.ino());
        self.identity.set(Some(identity));
        Ok(identity)
    }
}

/// Owned iterator retained while application callbacks run without the lock.
struct LocalDirectoryCursor {
    entries: std::fs::ReadDir,
    virtual_dir: PathBuf,
    // DirEntry::path() may refer through this held /proc/self/fd anchor.
    _anchor: AnchoredPath,
}

/// A syscall path, optionally backed by a held object or parent descriptor.
struct AnchoredPath {
    path: PathBuf,
    #[allow(dead_code)]
    anchor: Option<File>,
    /// A missing final component must be opened with O_NOFOLLOW so it cannot
    /// be swapped for an escaping symlink after its parent was anchored.
    nofollow_on_open: bool,
}

impl AnchoredPath {
    fn directory(anchor: File) -> Self {
        let path = if cfg!(target_os = "linux") {
            PathBuf::from(format!("/proc/self/fd/{}/.", anchor.as_raw_fd()))
        } else {
            PathBuf::from(format!("/dev/fd/{}/.", anchor.as_raw_fd()))
        };
        Self {
            path,
            anchor: Some(anchor),
            nofollow_on_open: false,
        }
    }
}

impl AsRef<Path> for AnchoredPath {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl std::ops::Deref for AnchoredPath {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.path
    }
}

/// Open a Linux O_PATH handle within an already opened root directory.
#[cfg(target_os = "linux")]
#[doc(hidden)]
pub fn open_rooted_path(root: &File, path: &Path, directory: bool) -> IoResult<File> {
    open_rooted_path_with_flags(root, path, if directory { libc::O_DIRECTORY } else { 0 })
}

#[cfg(target_os = "linux")]
fn open_rooted_path_with_flags(root: &File, path: &Path, flags: i32) -> IoResult<File> {
    #[repr(C)]
    struct OpenHow {
        flags: u64,
        mode: u64,
        resolve: u64,
    }

    const RESOLVE_NO_MAGICLINKS: u64 = 0x02;
    const RESOLVE_IN_ROOT: u64 = 0x10;

    let path = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    };
    let path = cstring_from_bytes(path_bytes(path))
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let flags = libc::O_PATH | libc::O_CLOEXEC | flags;
    let how = OpenHow {
        flags: flags as u64,
        mode: 0,
        resolve: RESOLVE_IN_ROOT | RESOLVE_NO_MAGICLINKS,
    };
    // SAFETY: root owns the borrowed descriptor, and the C string and OpenHow
    // remain live for the synchronous openat2 call.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            root.as_raw_fd(),
            path.as_ptr(),
            &how as *const OpenHow,
            std::mem::size_of::<OpenHow>(),
        ) as i32
    };
    if fd < 0 {
        let error = std::io::Error::last_os_error();
        return Err(if error.raw_os_error() == Some(libc::EXDEV) {
            std::io::Error::from_raw_os_error(libc::EACCES)
        } else {
            error
        });
    }
    // SAFETY: openat2 returned a new descriptor and ownership is transferred once.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Local filesystem backend with process paths or an explicit resolution root.
pub struct PosixBackend {
    io: Box<dyn io::DescriptorIo>,
    /// Empty for native process paths, canonical host path for rooted clients.
    root: PathBuf,
    root_dir: Option<Arc<File>>,
    cwd: PathBuf,
    next_fd: i32,
    open_files: HashMap<i32, LocalOpen>,
    open_dirs: HashMap<Fd, AnchoredPath>,
    dir_owner: u64,
    // A failed OS close consumes the fd. Retain only a logical receipt
    // until the caller acknowledges it via retry or Drop.
    closed_after_error: std::collections::HashSet<Fd>,
    #[cfg(test)]
    directory_page_sizes: Vec<usize>,
    #[cfg(feature = "test-faults")]
    fault_injector: Option<Arc<dyn FaultInjector>>,
}

/// Pin temporary pathname handles through EOF and clean up unfinished reads.
struct PinnedStreamReads<'a> {
    backend: &'a mut PosixBackend,
    live: Vec<bool>,
    opened: Vec<Option<FileOperand>>,
}

impl PinnedStreamReads<'_> {
    fn read(
        &mut self,
        indices: &[usize],
        reads: &mut [ReadOp],
    ) -> vfsi_core::VResult<Vec<ReadOutput>> {
        use vfsi_core::{IndexedError, internal::collect_vec_result};
        for (slot, (&index, read)) in indices.iter().zip(reads.iter_mut()).enumerate() {
            let prepared = if !self.live[index] {
                Err(std::io::Error::from_raw_os_error(libc::EBADF))
            } else if PosixBackend::is_path_read(&read.file) {
                let opened = &mut self.opened[index];
                if let Some(file) = opened {
                    read.file = file.clone();
                    Ok(())
                } else {
                    self.backend
                        .pin_read_path(&read.file)
                        .map_err(vfsi_core::OpError::into_cause)
                        .map(|file| {
                            read.file = file.clone();
                            *opened = Some(file);
                        })
                }
            } else {
                Ok(())
            };
            if let Err(cause) = prepared {
                // A previous slot may fail its READ. Keep first-error order
                // while leaving the suffix of this strict operation untouched.
                if slot != 0 {
                    collect_vec_result(self.backend.vread_impl(&reads[..slot]), slot)?;
                }
                return Err(IndexedError::at(slot, cause));
            }
        }
        let results = collect_vec_result(self.backend.vread_impl(reads), reads.len())?;
        for (&index, result) in indices.iter().zip(&results) {
            if result.eof
                && let Some(file) = self.opened[index].take()
            {
                let _ = self.backend.close_impl(&file);
            }
        }
        Ok(results)
    }
}

impl Drop for PinnedStreamReads<'_> {
    fn drop(&mut self) {
        for file in self.opened.iter().flatten() {
            // The registry is the sole owner of temporary descriptors.
            let _ = self.backend.close_impl(file);
        }
    }
}

impl PosixBackend {
    /// Inspect the casefold flag on a rooted directory when Linux reports it.
    #[doc(hidden)]
    pub fn directory_ignores_case(&self, path: &Path) -> IoResult<bool> {
        #[cfg(target_os = "linux")]
        {
            const FS_CASEFOLD_FL: libc::c_int = 0x40000000;
            let dir = self.open_listing_directory(&self.resolve(path), true)?;
            let fd = dir
                .anchor
                .as_ref()
                .expect("listing directory is anchored")
                .as_raw_fd();
            let mut flags = [0 as libc::c_int; 2];
            // SAFETY: the live directory descriptor and writable ioctl
            // output storage are valid for the full call.
            let result = unsafe { libc::ioctl(fd, libc::FS_IOC_GETFLAGS, flags.as_mut_ptr()) };
            if result < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(flags[0] & FS_CASEFOLD_FL != 0)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = path;
            Ok(false)
        }
    }

    /// Remove names with an optional directory constraint at dispatch.
    #[doc(hidden)]
    pub fn remove_entries(
        &mut self,
        files: &[FileOperand],
        directories: Option<bool>,
    ) -> vfsi_core::EachResult<()> {
        use vfsi_core::OpError;
        Ok(files
            .iter()
            .map(|file| {
                vfsi_core::path::validate_entry_operand(file).map_err(OpError::not_attempted)?;
                let relative = self.vf_path(file).map_err(OpError::not_attempted)?;
                if relative.as_os_str().is_empty() {
                    return Err(OpError::not_attempted(std::io::Error::from_raw_os_error(
                        libc::EBUSY,
                    )));
                }
                let trailing_slash = file
                    .path()
                    .is_some_and(|path| path_bytes(path).ends_with(b"/"));
                if trailing_slash && directories == Some(false) {
                    return Err(OpError::not_attempted(std::io::Error::from_raw_os_error(
                        libc::ENOTDIR,
                    )));
                }
                let path = self
                    .no_follow_path(&self.root.join(relative))
                    .map_err(OpError::not_attempted)?;
                let directory = match directories {
                    Some(expect_directory) => expect_directory,
                    None if trailing_slash => true,
                    None => std::fs::symlink_metadata(&path)
                        .map_err(|error| OpError::failed(error, None))?
                        .is_dir(),
                };
                let result = if directory {
                    std::fs::remove_dir(path)
                } else {
                    std::fs::remove_file(path)
                };
                result.map_err(|error| OpError::failed(error, None))
            })
            .collect())
    }

    /// Hold the entire directory, resolving every component in one no-symlink
    /// openat2. Reading through its procfs descriptor closes validation races.
    fn strict_directory_path(&self, dir: &Path) -> IoResult<AnchoredPath> {
        #[cfg(target_os = "linux")]
        {
            #[repr(C)]
            struct OpenHow {
                flags: u64,
                mode: u64,
                resolve: u64,
            }
            let resolved = self.resolve(dir);
            let relative = resolved
                .strip_prefix(&self.root)
                .map_err(|_| std::io::Error::from_raw_os_error((ERR_ACCES) as i32))?;
            let relative = if self.root_dir.is_some() && relative.as_os_str().is_empty() {
                Path::new(".")
            } else {
                relative
            };
            let path = cstring_from_bytes(path_bytes(relative))
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
            let how = OpenHow {
                flags: (libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC) as u64,
                mode: 0,
                resolve: if self.root_dir.is_some() {
                    0x10 | 0x04
                } else {
                    0x04
                }, // NO_SYMLINKS, optionally IN_ROOT
            };
            // SAFETY: the CString and repr(C) OpenHow remain live for synchronous
            // openat2; root_dir owns the borrowed descriptor.
            let fd = unsafe {
                libc::syscall(
                    libc::SYS_openat2,
                    self.root_dir
                        .as_ref()
                        .map_or(libc::AT_FDCWD, |dir| dir.as_raw_fd()),
                    path.as_ptr(),
                    &how as *const OpenHow,
                    std::mem::size_of::<OpenHow>(),
                ) as i32
            };
            if fd < 0 {
                let error = std::io::Error::last_os_error();
                return Err(match error.raw_os_error() {
                    Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP) => {
                        std::io::Error::from(std::io::ErrorKind::Unsupported)
                    }
                    _ => error,
                });
            }
            Ok(AnchoredPath {
                path: PathBuf::from(format!("/proc/self/fd/{fd}/.")),
                // SAFETY: the preceding open succeeded and returned a new descriptor,
                // transferred exactly once to this owning File.
                anchor: Some(unsafe { File::from_raw_fd(fd) }),
                nofollow_on_open: false,
            })
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = dir;
            Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
        }
    }
    fn system_time(
        seconds: i64,
        nanoseconds: u32,
        _index: usize,
    ) -> IoResult<std::time::SystemTime> {
        if nanoseconds >= 1_000_000_000 {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        let seconds_only = if seconds >= 0 {
            UNIX_EPOCH.checked_add(Duration::from_secs(seconds as u64))
        } else {
            UNIX_EPOCH.checked_sub(Duration::from_secs(seconds.unsigned_abs()))
        }
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        seconds_only
            .checked_add(Duration::from_nanos(u64::from(nanoseconds)))
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))
    }

    fn getattr_one_impl(&mut self, a: &mut VfAttrs, _i: usize, follow: bool) -> IoResult<()> {
        if let FileOperand::Fd(fd) = &a.file {
            let open = self
                .open_files
                .get(fd)
                .ok_or_else(|| std::io::Error::from_raw_os_error((ERR_EBADF) as i32))?;
            let md = open.file.metadata()?;
            self.fill_attrs(a, None, &md)?;
            if a.masks.contains(AttrMask::NAMED_ATTR) {
                use std::os::fd::AsRawFd;
                a.has_named_attr = Self::has_xattr_fd(open.file.as_raw_fd())?;
                a.returned.insert(AttrMask::NAMED_ATTR);
            }
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        if let FileOperand::Object(h) = &a.file {
            let file = self.pinned(h)?;
            let md = file.metadata()?;
            let path = a
                .masks
                .contains(AttrMask::NAMED_ATTR)
                .then(|| AnchoredPath {
                    path: fd_path(file),
                    anchor: None,
                    nofollow_on_open: false,
                });
            return self.fill_attrs(a, path.as_ref(), &md);
        }
        let lexical = self.tcfile_path(&a.file)?;
        if follow {
            let p = self.real_path(lexical)?;
            let md = std::fs::metadata(&p)?;
            self.fill_attrs(a, Some(&p), &md)?;
        } else {
            let p = self.no_follow_path(&lexical)?;
            let md = std::fs::symlink_metadata(&p)?;
            self.fill_attrs(a, Some(&p), &md)?;
        }
        vfsi_core::internal::validate_attr_path(a)
    }

    // Shared native outcome iterators. New vector dispatch must collect all
    // slots; the legacy collector below deliberately retains its stop-on-error
    // contract. No singleton frontend calls or additional outcome allocation.
    fn check_object_owner(&self, operand: &FileOperand) -> vfsi_core::OpResult<()> {
        if let FileOperand::Object(handle) = operand {
            #[cfg(target_os = "linux")]
            self.pinned(handle)
                .map_err(vfsi_core::OpError::not_attempted)?;
            #[cfg(not(target_os = "linux"))]
            {
                let _ = handle;
                return Err(vfsi_core::OpError::not_attempted(
                    std::io::ErrorKind::Unsupported.into(),
                ));
            }
        }
        Ok(())
    }

    fn getattr_results<'a>(
        &'a mut self,
        attrs: &'a mut [VfAttrs],
        follow: bool,
    ) -> impl Iterator<Item = vfsi_core::OpResult<()>> + 'a {
        attrs.iter_mut().enumerate().map(move |(index, attr)| {
            self.check_object_owner(&attr.file)?;
            self.getattr_one_impl(attr, index, follow)
                .map_err(|error| vfsi_core::OpError::failed(error, None))
        })
    }

    #[cfg(target_os = "linux")]
    fn statfs_results<'a>(
        &'a self,
        files: &'a [FileOperand],
    ) -> impl Iterator<Item = vfsi_core::OpResult<FilesystemStats>> + 'a {
        files.iter().enumerate().map(move |(index, file)| {
            self.check_object_owner(file)?;
            self.statfs_one_impl(file, index)
                .map_err(|error| vfsi_core::OpError::failed(error, None))
        })
    }

    #[cfg(target_os = "linux")]
    fn statfs_one_impl(&self, file: &FileOperand, index: usize) -> IoResult<FilesystemStats> {
        use std::os::fd::AsRawFd;
        let anchored;
        let process_file;
        let fd = if let FileOperand::Object(h) = file {
            self.pinned(h)?.as_raw_fd()
        } else if let FileOperand::Fd(fd) = file {
            self.open_files
                .get(fd)
                .ok_or_else(|| std::io::Error::from_raw_os_error((ERR_EBADF) as i32))?
                .file
                .as_raw_fd()
        } else {
            anchored = self.real_path(self.tcfile_path(file)?)?;
            if anchored.nofollow_on_open {
                return Err(std::io::Error::from_raw_os_error((ERR_NOENT) as i32));
            }
            let target = if let Some(target) = &anchored.anchor {
                target
            } else {
                process_file = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_PATH)
                    .open(&anchored)?;
                &process_file
            };
            if file.path().is_some_and(vfsi_core::path::requires_directory)
                && !target.metadata()?.is_dir()
            {
                return Err(std::io::Error::from_raw_os_error(libc::ENOTDIR));
            }
            target.as_raw_fd()
        };
        local_filesystem_stats(fd, index)
    }

    /// Share the pinned resolution anchor with the Linux mount router.
    #[cfg(target_os = "linux")]
    #[doc(hidden)]
    pub fn root_anchor(&self) -> Option<Arc<File>> {
        self.root_dir.clone()
    }

    /// Open an existing directory with an explicit synchronous executor.
    pub fn new(root: PathBuf, engine: impl io::DescriptorIo + 'static) -> IoResult<Self> {
        let root_error = |error: std::io::Error| {
            vfsi_core::internal::errors::with_context(error, "connect", &root)
        };
        let root_canon = std::fs::canonicalize(&root).map_err(root_error)?;
        // The root is a resolution anchor, not an enumeration descriptor.
        // O_PATH preserves access to known children in search-only directories.
        #[cfg(target_os = "linux")]
        let root_flags = libc::O_DIRECTORY | libc::O_PATH;
        #[cfg(not(target_os = "linux"))]
        let root_flags = libc::O_DIRECTORY;
        let root_dir = OpenOptions::new()
            .read(true)
            .custom_flags(root_flags)
            .open(&root_canon)
            .map_err(root_error)?;
        Ok(Self::with_namespace(
            engine,
            root_canon,
            Some(Arc::new(root_dir)),
        ))
    }

    /// Use process paths with a custom descriptor executor.
    #[doc(hidden)]
    pub fn process(engine: impl io::DescriptorIo + 'static) -> Self {
        Self::with_namespace(engine, PathBuf::new(), None)
    }

    fn with_namespace(
        engine: impl io::DescriptorIo + 'static,
        root: PathBuf,
        root_dir: Option<Arc<File>>,
    ) -> Self {
        Self {
            io: Box::new(engine),
            root,
            root_dir,
            cwd: PathBuf::new(),
            next_fd: 0,
            open_files: HashMap::new(),
            open_dirs: HashMap::new(),
            dir_owner: removal::owner_id(),
            closed_after_error: Default::default(),
            #[cfg(test)]
            directory_page_sizes: Vec::new(),
            #[cfg(feature = "test-faults")]
            fault_injector: None,
        }
    }

    #[cfg(feature = "test-faults")]
    #[doc(hidden)]
    pub fn set_fault_injector(&mut self, injector: Arc<dyn FaultInjector>) {
        self.fault_injector = Some(injector);
    }

    #[cfg(feature = "test-faults")]
    #[doc(hidden)]
    pub fn test_open_handle_count(&self) -> usize {
        self.open_files.len() + self.open_dirs.len()
    }

    #[cfg(feature = "test-faults")]
    fn inject_open_fault(&self, point: OpenFaultPoint) -> IoResult<()> {
        self.fault_injector
            .as_ref()
            .map_or(Ok(()), |injector| injector.check(&point))
    }

    fn insert_open_file(&mut self, open: LocalOpen) -> IoResult<Fd> {
        vfsi_core::insert_fd_unreserved(&mut self.next_fd, &mut self.open_files, open, |fd| {
            self.closed_after_error.contains(&fd)
        })
    }

    fn close_file(file: File) -> IoResult<()> {
        let fd = file.into_raw_fd();
        // SAFETY: into_raw_fd transferred sole ownership. Never retry close,
        // even on EINTR, since another thread can already have reused fd.
        if unsafe { libc::close(fd) } == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    fn close_one(&mut self, file: &FileOperand, receipt: Option<usize>) -> vfsi_core::OpResult<()> {
        use vfsi_core::OpError;
        let fd = file
            .fd()
            .ok_or_else(|| OpError::not_attempted(std::io::ErrorKind::InvalidInput.into()))?;
        if self.closed_after_error.remove(&fd) {
            return Ok(());
        }
        let open = self.open_files.remove(&fd).ok_or_else(|| {
            OpError::not_attempted(std::io::Error::from_raw_os_error(libc::EBADF))
        })?;
        let result = Arc::try_unwrap(open.file)
            .map_err(|_| std::io::Error::from_raw_os_error(libc::EBUSY))
            .and_then(Self::close_file);
        #[cfg(feature = "test-faults")]
        let result = result.and_then(|()| match receipt {
            Some(index) => self.inject_open_fault(OpenFaultPoint::AfterCloseReply { index }),
            None => Ok(()),
        });
        result.map_err(|cause| {
            if receipt.is_some() {
                self.closed_after_error.insert(fd);
            }
            OpError::failed(cause, None)
        })
    }

    /// Map a (possibly cwd-relative) path onto the real filesystem.
    /// Only rooted clients lexically clamp parent components.
    fn resolve(&self, path: &Path) -> PathBuf {
        self.map_to_root(self.abs_path(path))
    }

    fn map_to_root(&self, path: PathBuf) -> PathBuf {
        if self.root_dir.is_some() {
            self.root.join(path)
        } else {
            path
        }
    }

    /// Let ordinary syscalls follow process paths. For a rooted client,
    /// resolve existing targets and pin the parent of a missing leaf.
    fn real_path(&self, p: impl AsRef<Path> + Into<PathBuf>) -> IoResult<AnchoredPath> {
        if self.root_dir.is_none() {
            return Ok(AnchoredPath {
                path: p.into(),
                anchor: None,
                nofollow_on_open: false,
            });
        }
        self.real_path_depth(p.as_ref(), 0)
    }

    /// Resolve every parent component while deliberately leaving the final
    /// component untouched. This is used by lstat/unlink/readlink/rename so a
    /// final symlink is operated on, while a symlink in a parent directory
    /// can never redirect the operation outside the configured root.
    fn no_follow_path(&self, p: &Path) -> IoResult<AnchoredPath> {
        if self.root_dir.is_none() {
            // Keep the last named component separate even for "link/.".
            // Opening the whole path as a directory would follow the link.
            // For ".", ".." and "/" there is no leaf name to append.
            if p.as_os_str().is_empty() {
                return Err(std::io::ErrorKind::NotFound.into());
            }
            let name = p.file_name();
            let parent = if name.is_some() {
                p.parent().unwrap_or(p)
            } else {
                p
            };
            let parent = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            let flags = libc::O_DIRECTORY;
            #[cfg(target_os = "linux")]
            let flags = flags | libc::O_PATH;
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(flags)
                .open(parent)?;
            let mut held = AnchoredPath::directory(file);
            if let Some(name) = name {
                held.path.push(name);
            }
            held.nofollow_on_open = true;
            return Ok(held);
        }
        #[cfg(target_os = "linux")]
        {
            self.no_follow_path_linux(p)
        }
        #[cfg(not(target_os = "linux"))]
        {
            self.no_follow_path_fallback(p)
        }
    }

    #[cfg(any(not(target_os = "linux"), test))]
    fn no_follow_path_fallback(&self, p: &Path) -> IoResult<AnchoredPath> {
        let relative = p
            .strip_prefix(&self.root)
            .map_err(|_| std::io::Error::from_raw_os_error((ERR_ACCES) as i32))?;
        let parent = relative.parent().unwrap_or(Path::new(""));
        let parent_path = if parent.as_os_str().is_empty() {
            self.root.clone()
        } else {
            self.root.join(parent)
        };
        let canonical = std::fs::canonicalize(parent_path)?;
        let canonical_relative = canonical
            .strip_prefix(&self.root)
            .map_err(|_| std::io::Error::from_raw_os_error((ERR_ACCES) as i32))?;

        // Walk the canonical in-root parent from the held root descriptor.
        // Each component is opened without following symlinks, so a later
        // rename or symlink swap cannot redirect the final path.
        let mut anchor = self.root_dir.as_ref().unwrap().try_clone()?;
        for component in canonical_relative.components() {
            let std::path::Component::Normal(name) = component else {
                continue;
            };
            let name = cstring_from_bytes(path_bytes(Path::new(name)))
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
            // SAFETY: anchor owns the live directory descriptor and name is NUL-
            // terminated for this synchronous openat.
            let next = unsafe {
                libc::openat(
                    anchor.as_raw_fd(),
                    name.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                )
            };
            if next < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: the preceding open succeeded and returned a new descriptor,
            // transferred exactly once to this owning File.
            anchor = unsafe { File::from_raw_fd(next) };
        }
        let mut path = PathBuf::from(format!("/dev/fd/{}", anchor.as_raw_fd()));
        if let Some(name) = relative.file_name() {
            path.push(name);
        } else {
            path.push(".");
        }
        Ok(AnchoredPath {
            path,
            anchor: Some(anchor),
            nofollow_on_open: true,
        })
    }

    fn read_directory_page(
        &mut self,
        dir: &Path,
        masks: AttrMask,
        cursor: Option<DirPageCursor>,
        page_size: usize,
        symlinks: vfsi_sync::backend::DirectorySymlinkPolicy,
    ) -> IoResult<(Vec<VfAttrs>, Option<DirPageCursor>)> {
        #[cfg(test)]
        self.directory_page_sizes.push(page_size);
        if page_size == 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        let mut state = match cursor {
            Some(cursor) => cursor.into_state::<LocalDirectoryCursor>()?,
            None => {
                use vfsi_sync::backend::DirectorySymlinkPolicy;
                let p = match symlinks {
                    DirectorySymlinkPolicy::Follow => {
                        self.open_listing_directory(&self.resolve(dir), true)?
                    }
                    DirectorySymlinkPolicy::FollowParents => {
                        self.open_listing_directory(&self.resolve(dir), false)?
                    }
                    DirectorySymlinkPolicy::NoFollow => self.strict_directory_path(dir)?,
                };
                let entries = std::fs::read_dir(&p)?;
                LocalDirectoryCursor {
                    entries,
                    virtual_dir: dir.to_path_buf(),
                    _anchor: p,
                }
            }
        };
        // A page limit can be much larger than the directory itself.
        let mut page = Vec::with_capacity(page_size.min(256));
        while page.len() < page_size {
            let Some(entry) = state.entries.next() else {
                return Ok((page, None));
            };
            let entry = entry?;
            let name = entry.file_name();
            let path = state.virtual_dir.join(&name);
            let attrs = self.directory_entry_attrs(&state._anchor, &path, &name, masks)?;
            page.push(attrs);
        }
        Ok((page, Some(DirPageCursor::new(state))))
    }

    /// Pin a directory for enumeration and entry metadata. Parents may
    /// resolve within the root, with an explicit final-component policy.
    fn open_listing_directory(&self, p: &Path, follow_final: bool) -> IoResult<AnchoredPath> {
        if self.root_dir.is_none() {
            // A trailing slash or "/." would make a symlink an intermediate
            // component, bypassing O_NOFOLLOW. Preserve every parent lookup.
            let p = if follow_final {
                p
            } else {
                p.components().as_path()
            };
            let flags = libc::O_DIRECTORY | if follow_final { 0 } else { libc::O_NOFOLLOW };
            return OpenOptions::new()
                .read(true)
                .custom_flags(flags)
                .open(p)
                .map(AnchoredPath::directory);
        }
        #[cfg(target_os = "linux")]
        let fd = {
            #[repr(C)]
            struct OpenHow {
                flags: u64,
                mode: u64,
                resolve: u64,
            }
            let relative = p
                .strip_prefix(&self.root)
                .map_err(|_| std::io::Error::from_raw_os_error((ERR_ACCES) as i32))?;
            let relative = if relative.as_os_str().is_empty() {
                Path::new(".")
            } else {
                relative
            };
            let c_path = cstring_from_bytes(path_bytes(relative))
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
            let mut flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
            if !follow_final {
                flags |= libc::O_NOFOLLOW;
            }
            let how = OpenHow {
                flags: flags as u64,
                mode: 0,
                resolve: 0x10 | 0x02, // RESOLVE_IN_ROOT | RESOLVE_NO_MAGICLINKS
            };
            // SAFETY: the CString, live root descriptor and initialized syscall
            // arguments remain valid until this synchronous directory open returns.
            let fd = unsafe {
                libc::syscall(
                    libc::SYS_openat2,
                    self.root_dir.as_ref().unwrap().as_raw_fd(),
                    c_path.as_ptr(),
                    &how as *const OpenHow,
                    std::mem::size_of::<OpenHow>(),
                ) as i32
            };
            if fd < 0 {
                let error = std::io::Error::last_os_error();
                let error = if matches!(error.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR))
                    && !follow_final
                    && self.no_follow_path(p).ok().is_some_and(|path| {
                        std::fs::symlink_metadata(path)
                            .is_ok_and(|metadata| metadata.file_type().is_symlink())
                    }) {
                    std::io::Error::from_raw_os_error(libc::EACCES)
                } else {
                    error
                };
                return Err(error);
            }
            fd
        };
        #[cfg(not(target_os = "linux"))]
        let fd = {
            let parent_anchored = if follow_final {
                let resolved = self.real_path(p)?;
                if resolved.nofollow_on_open {
                    return Err(std::io::Error::from_raw_os_error(libc::ENOENT));
                }
                self.no_follow_path(resolved.as_ref())?
            } else {
                self.no_follow_path(p)?
            };
            let path = cstring_from_bytes(path_bytes(parent_anchored.as_ref()))
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
            // SAFETY: the CString, live root descriptor and initialized syscall
            // arguments remain valid until this synchronous directory open returns.
            let fd = unsafe {
                libc::open(
                    path.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                )
            };
            if fd < 0 {
                let error = std::io::Error::last_os_error();
                let error = if matches!(error.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR))
                    && std::fs::symlink_metadata(&parent_anchored)
                        .is_ok_and(|metadata| metadata.file_type().is_symlink())
                {
                    std::io::Error::from_raw_os_error(libc::EACCES)
                } else {
                    error
                };
                return Err(error);
            }
            fd
        };
        // SAFETY: the preceding open succeeded and returned a new descriptor,
        // transferred exactly once to this owning File.
        let anchor = unsafe { File::from_raw_fd(fd) };
        Ok(AnchoredPath::directory(anchor))
    }

    #[cfg(target_os = "linux")]
    fn no_follow_path_linux(&self, p: &Path) -> IoResult<AnchoredPath> {
        let relative = p
            .strip_prefix(&self.root)
            .map_err(|_| std::io::Error::from_raw_os_error((ERR_ACCES) as i32))?;
        let parent = relative.parent().unwrap_or(Path::new(""));
        let name = relative.file_name();
        let anchor = open_rooted_path(self.root_dir.as_ref().unwrap(), parent, true)?;
        let mut path = PathBuf::from(format!("/proc/self/fd/{}", anchor.as_raw_fd()));
        if let Some(name) = name {
            path.push(name);
        } else {
            // Force normal path traversal through the procfs descriptor;
            // attrs_nofollow on the bare fd entry would describe procfs's
            // magic link rather than the directory it anchors.
            path.push(".");
        }
        Ok(AnchoredPath {
            path,
            anchor: Some(anchor),
            nofollow_on_open: true,
        })
    }

    fn real_path_depth(&self, p: &Path, depth: usize) -> IoResult<AnchoredPath> {
        if depth > 40 {
            return Err(std::io::Error::from_raw_os_error(libc::ELOOP));
        }
        // Resolve the final symlink manually so absolute targets retain the
        // backend's chroot-relative semantics. The parent is held open while
        // it is inspected and read, eliminating parent-component swap races.
        let no_follow = self.no_follow_path(p)?;
        if let Ok(md) = std::fs::symlink_metadata(&no_follow)
            && md.file_type().is_symlink()
        {
            let target = std::fs::read_link(&no_follow)?;
            let directory_only = vfsi_core::path::requires_directory(&target);
            let target_path = if target.is_absolute() {
                let stripped = target.strip_prefix("/").unwrap_or(&target);
                // Linux openat2 clamps parents at the root and follows each
                // intermediate symlink *before* processing a subsequent "..".
                #[cfg(not(target_os = "linux"))]
                let stripped = OsString::from_vec(normalize_bytes(path_bytes(stripped)));
                self.root.join(stripped)
            } else {
                p.parent().unwrap_or(Path::new("")).join(target)
            };
            let resolved = self.real_path_depth(&target_path, depth + 1)?;
            // The recursive walk can return a missing leaf for O_CREAT.
            // A directory-only link target must already be a directory.
            if directory_only && !std::fs::metadata(&resolved)?.is_dir() {
                return Err(std::io::Error::from_raw_os_error(libc::ENOTDIR));
            }
            return Ok(resolved);
        }

        #[cfg(target_os = "linux")]
        {
            let relative = p
                .strip_prefix(&self.root)
                .map_err(|_| std::io::Error::from_raw_os_error((ERR_ACCES) as i32))?;
            match open_rooted_path(self.root_dir.as_ref().unwrap(), relative, false) {
                Ok(anchor) => Ok(AnchoredPath {
                    path: PathBuf::from(format!("/proc/self/fd/{}", anchor.as_raw_fd())),
                    anchor: Some(anchor),
                    nofollow_on_open: false,
                }),
                // Keep the verified parent alive. Creation adds O_NOFOLLOW.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(no_follow),
                Err(error) => Err(error),
            }
        }

        #[cfg(not(target_os = "linux"))]
        {
            if let Ok(canonical) = std::fs::canonicalize(p) {
                if canonical.starts_with(&self.root) {
                    return Ok(AnchoredPath {
                        path: canonical,
                        anchor: None,
                        nofollow_on_open: false,
                    });
                }
                return Err(std::io::Error::from_raw_os_error((ERR_ACCES) as i32));
            }
            Ok(no_follow)
        }
    }

    fn set_positioned_write_flags(path: &AnchoredPath, options: &mut OpenOptions) {
        // A pathname used for positional writes cannot wait for a FIFO reader.
        let mut flags = libc::O_NONBLOCK;
        if path.nofollow_on_open {
            flags |= libc::O_NOFOLLOW;
        }
        options.custom_flags(flags);
    }

    /// Change permissions through a pinned object without following the leaf.
    fn set_permissions_no_follow(
        path: &AnchoredPath,
        mode: u32,
        directory_only: bool,
        _index: usize,
    ) -> IoResult<()> {
        #[cfg(target_os = "linux")]
        {
            // O_PATH allows chmod of files that grant no read access. With
            // O_NOFOLLOW it pins the leaf itself, including a concurrently
            // inserted symlink, which is rejected below.
            let name = cstring_from_bytes(path_bytes(path))
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
            let mut flags = libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC;
            if directory_only {
                flags |= libc::O_DIRECTORY;
            }
            // SAFETY: the owned path and NUL-terminated name remain live for this syscall.
            let fd = unsafe { libc::open(name.as_ptr(), flags) };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: open succeeded and transferred a new descriptor exactly once.
            let file = unsafe { File::from_raw_fd(fd) };
            let metadata = file.metadata()?;
            if metadata.file_type().is_symlink() {
                return Err(std::io::Error::from(std::io::ErrorKind::Unsupported));
            }
            let descriptor_path = PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
            std::fs::set_permissions(
                descriptor_path,
                std::fs::Permissions::from_mode(mode & 0o7777),
            )
        }

        #[cfg(not(target_os = "linux"))]
        {
            if directory_only {
                // Use the held parent descriptor and reject symlink traversal.
                // fchmodat changes the entry without opening a mode-restricted
                // directory for reading.
                let parent = path
                    .anchor
                    .as_ref()
                    .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::Unsupported))?;
                let name = path
                    .file_name()
                    .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
                let name = cstring_from_bytes(path_bytes(Path::new(name)))
                    .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
                // SAFETY: the owned parent/path and NUL-terminated name remain live for the
                // synchronous syscall; metadata output storage is writable when used.
                let result = unsafe {
                    libc::fchmodat(
                        parent.as_raw_fd(),
                        name.as_ptr(),
                        (mode & 0o7777) as libc::mode_t,
                        libc::AT_SYMLINK_NOFOLLOW,
                    )
                };
                if result != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                // Some systems accept AT_SYMLINK_NOFOLLOW but treat chmod on a
                // symlink as a successful no-op. Verify the anchored leaf itself
                // is still a directory before reporting that mkdir's mode applied.
                // SAFETY: this libc output structure contains C integer fields and is valid
                // when zero-initialized.
                let mut metadata: libc::stat = unsafe { std::mem::zeroed() };
                // SAFETY: the owned parent/path and NUL-terminated name remain live for the
                // synchronous syscall; metadata output storage is writable when used.
                let result = unsafe {
                    libc::fstatat(
                        parent.as_raw_fd(),
                        name.as_ptr(),
                        &mut metadata,
                        libc::AT_SYMLINK_NOFOLLOW,
                    )
                };
                if result != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if metadata.st_mode & libc::S_IFMT != libc::S_IFDIR {
                    return Err(std::io::Error::from_raw_os_error((ERR_ACCES) as i32));
                }
                return Ok(());
            }

            use std::os::unix::fs::OpenOptionsExt;
            let mut options = OpenOptions::new();
            options.read(true);
            let mut flags = libc::O_NOFOLLOW | libc::O_NONBLOCK;
            if directory_only {
                flags |= libc::O_DIRECTORY;
            }
            options.custom_flags(flags);
            let file = options.open(path).map_err(|error| (error))?;
            file.set_permissions(std::fs::Permissions::from_mode(mode & 0o7777))
                .map_err(|error| (error))
        }
    }

    fn overflow(_index: usize) -> std::io::Error {
        std::io::Error::from_raw_os_error(libc::EOVERFLOW)
    }

    /// Build `OpenOptions` from fcntl-style flags.
    fn open_options(flags: i32) -> OpenOptions {
        use libc::{O_RDWR, O_WRONLY};
        let mut options = OpenOptions::new();
        let read = (flags & (O_RDWR | O_WRONLY)) == 0 || (flags & O_RDWR) != 0;
        let write = (flags & (O_RDWR | O_WRONLY)) != 0;
        options.read(read).write(write);
        // Preserve raw creation/truncation/append bits. Builder setters reject
        // read-only creation and append+truncate; append(true) also enables writes.
        options.custom_flags(flags);
        options
    }

    /// The real path a `FileOperand` refers to.
    fn tcfile_path(&self, f: &FileOperand) -> IoResult<PathBuf> {
        match f {
            FileOperand::Fd(fd) => {
                let open = self
                    .open_files
                    .get(fd)
                    .ok_or_else(|| std::io::Error::from_raw_os_error((ERR_EBADF) as i32))?;
                Ok(self.resolve(&open.path))
            }
            FileOperand::Path { .. } | FileOperand::Cwd | FileOperand::CwdPath(_) => {
                let path = self.vf_path(f)?;
                Ok(self.map_to_root(path))
            }
            FileOperand::Saved => Err(std::io::Error::from(std::io::ErrorKind::Unsupported)),
            _ => Err(std::io::Error::from(std::io::ErrorKind::Unsupported)),
        }
    }

    fn resolve_offset(&self, file: &FileOperand, off: VfOffset, len: u64) -> IoResult<u64> {
        match off {
            VfOffset::At(offset) => Ok(offset),
            VfOffset::Cur => match file.fd() {
                Some(fd) => Ok(self.open_files.get(&fd).map(|o| o.cur_offset).unwrap_or(0)),
                None => Err(std::io::Error::from(std::io::ErrorKind::InvalidInput)),
            },
            VfOffset::End => Ok(len),
            _ => Err(std::io::Error::from(std::io::ErrorKind::InvalidInput)),
        }
    }

    fn advance_offset(&mut self, file: &FileOperand, new: u64) {
        if let Some(fd) = file.fd()
            && let Some(o) = self.open_files.get_mut(&fd)
        {
            o.cur_offset = new;
        }
    }

    fn xattr_result(result: libc::ssize_t) -> IoResult<bool> {
        #[cfg(test)]
        if let Some(errno) = XATTR_QUERY_ERROR.with(std::cell::Cell::take) {
            return Err(std::io::Error::from_raw_os_error(errno));
        }
        if result >= 0 {
            Ok(result > 0)
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    /// Whether the anchored object has at least one extended attribute.
    fn has_xattr(path: &AnchoredPath) -> IoResult<bool> {
        #[cfg(test)]
        XATTR_QUERY_COUNT.with(|count| count.set(count.get() + 1));
        let cpath = cstring_from_bytes(path_bytes(path.as_ref()))
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        // SAFETY: the path/descriptor is live; a null buffer with size zero requests
        // the xattr list size without writing memory.
        let result = unsafe {
            if path.nofollow_on_open {
                libc::llistxattr(cpath.as_ptr(), std::ptr::null_mut(), 0)
            } else {
                libc::listxattr(cpath.as_ptr(), std::ptr::null_mut(), 0)
            }
        };
        Self::xattr_result(result)
    }

    fn has_xattr_fd(fd: std::os::fd::RawFd) -> IoResult<bool> {
        // SAFETY: the path/descriptor is live; a null buffer with size zero requests
        // the xattr list size without writing memory.
        let result = unsafe { libc::flistxattr(fd, std::ptr::null_mut(), 0) };
        Self::xattr_result(result)
    }

    fn fill_attrs(
        &self,
        a: &mut VfAttrs,
        path: Option<&AnchoredPath>,
        md: &std::fs::Metadata,
    ) -> IoResult<()> {
        let ft = md.file_type();
        a.ftype = if ft.is_dir() {
            VfType::Directory
        } else if ft.is_symlink() {
            VfType::Symlink
        } else if ft.is_fifo() {
            VfType::Fifo
        } else if ft.is_socket() {
            VfType::Socket
        } else if ft.is_block_device() {
            VfType::BlockDevice
        } else if ft.is_char_device() {
            VfType::CharDevice
        } else {
            VfType::Regular
        };
        a.has_named_attr = false;
        a.returned = AttrMask::empty();
        if a.masks.contains(AttrMask::MODE) {
            a.mode = md.mode();
            a.returned.insert(AttrMask::MODE);
        }
        if a.masks.contains(AttrMask::SIZE) {
            a.size = md.len();
            a.returned.insert(AttrMask::SIZE);
        }
        if a.masks.contains(AttrMask::NLINK) {
            a.nlink = md.nlink() as u32;
            a.returned.insert(AttrMask::NLINK);
        }
        if a.masks.contains(AttrMask::FILEID) {
            a.fileid = md.ino();
            a.returned.insert(AttrMask::FILEID);
        }
        if a.masks.contains(AttrMask::FS_ID) {
            a.fs_id = u128::from(md.dev());
            a.returned.insert(AttrMask::FS_ID);
        }
        if a.masks.contains(AttrMask::UID) {
            a.uid = md.uid();
            a.returned.insert(AttrMask::UID);
        }
        if a.masks.contains(AttrMask::GID) {
            a.gid = md.gid();
            a.returned.insert(AttrMask::GID);
        }
        if a.masks.contains(AttrMask::RDEV) {
            a.rdev = md.rdev();
            a.returned.insert(AttrMask::RDEV);
        }
        if a.masks.contains(AttrMask::BLOCKS) {
            a.blocks = md.blocks();
            a.returned.insert(AttrMask::BLOCKS);
        }
        if a.masks.contains(AttrMask::MTIME) {
            a.mtime_sec = md.mtime();
            a.mtime_nsec = md.mtime_nsec() as u32;
            a.returned.insert(AttrMask::MTIME);
        }
        if a.masks.contains(AttrMask::ATIME) {
            a.atime_sec = md.atime();
            a.atime_nsec = md.atime_nsec() as u32;
            a.returned.insert(AttrMask::ATIME);
        }
        if a.masks.contains(AttrMask::CTIME) {
            a.ctime_sec = md.ctime();
            a.ctime_nsec = md.ctime_nsec() as u32;
            a.returned.insert(AttrMask::CTIME);
        }
        if a.masks.contains(AttrMask::NAMED_ATTR)
            && let Some(path) = path
        {
            a.has_named_attr = Self::has_xattr(path)?;
            a.returned.insert(AttrMask::NAMED_ATTR);
        }
        Ok(())
    }

    /// Keep every attribute on the directory identity already held by the
    /// listing, including named attributes after its diagnostic path changes.
    fn directory_entry_attrs(
        &self,
        parent: &AnchoredPath,
        path: &Path,
        name: &std::ffi::OsStr,
        masks: AttrMask,
    ) -> IoResult<VfAttrs> {
        let real = AnchoredPath {
            path: parent.join(name),
            anchor: None, // the borrowed parent owns the live directory anchor
            nofollow_on_open: true,
        };
        let metadata = std::fs::symlink_metadata(&real)?;
        let mut attrs = VfAttrs {
            file: FileOperand::from_os_path(path),
            masks,
            ..VfAttrs::default()
        };
        self.fill_attrs(&mut attrs, Some(&real), &metadata)?;
        Ok(attrs)
    }

    fn ownership_ids(a: &VfAttrs, _index: usize) -> IoResult<(Option<u32>, Option<u32>)> {
        let uid = a.masks.contains(AttrMask::UID).then_some(a.uid);
        let gid = a.masks.contains(AttrMask::GID).then_some(a.gid);
        if uid == Some(u32::MAX) || gid == Some(u32::MAX) {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        Ok((uid, gid))
    }

    fn chown_path(a: &VfAttrs, path: &AnchoredPath, follow: bool, index: usize) -> IoResult<()> {
        if !a.masks.intersects(AttrMask::UID | AttrMask::GID) {
            return Ok(());
        }
        // A following ownership change requires an existing, resolved target.
        // The missing-leaf fallback only pins its parent; following that leaf
        // would permit a concurrently inserted symlink to escape the root.
        if follow && path.nofollow_on_open {
            return Err(std::io::Error::from_raw_os_error((ERR_NOENT) as i32));
        }
        let (uid, gid) = Self::ownership_ids(a, index)?;
        if follow {
            std::os::unix::fs::chown(path.as_ref(), uid, gid)
        } else {
            std::os::unix::fs::lchown(path.as_ref(), uid, gid)
        }
    }

    fn setattr_file(
        file: &File,
        a: &VfAttrs,
        i: usize,
        before_permissions: impl FnOnce() -> IoResult<()>,
    ) -> IoResult<()> {
        if a.masks.contains(AttrMask::SIZE) {
            file.set_len(a.size)?;
        }
        if a.masks.intersects(AttrMask::UID | AttrMask::GID) {
            let (uid, gid) = Self::ownership_ids(a, i)?;
            std::os::unix::fs::fchown(file, uid, gid)?;
        }
        if a.masks.contains(AttrMask::MODE) {
            before_permissions()?;
            file.set_permissions(std::fs::Permissions::from_mode(a.mode & 0o7777))?;
        }
        if a.masks.intersects(AttrMask::ATIME | AttrMask::MTIME) {
            let mut times = FileTimes::new();
            if a.masks.contains(AttrMask::ATIME) {
                times = times.set_accessed(Self::system_time(a.atime_sec, a.atime_nsec, i)?);
            }
            if a.masks.contains(AttrMask::MTIME) {
                times = times.set_modified(Self::system_time(a.mtime_sec, a.mtime_nsec, i)?);
            }
            file.set_times(times)?;
        }
        Ok(())
    }

    fn check_setattr_admission(&self, masks: AttrMask) -> vfsi_core::OpResult<()> {
        const SETTABLE: AttrMask = AttrMask::MODE
            .union(AttrMask::SIZE)
            .union(AttrMask::ATIME)
            .union(AttrMask::MTIME)
            .union(AttrMask::UID)
            .union(AttrMask::GID);
        if !SETTABLE.contains(masks) {
            return Err(vfsi_core::OpError::not_attempted(std::io::Error::from(
                std::io::ErrorKind::Unsupported,
            )));
        }
        if masks.contains(AttrMask::SIZE) {
            self.io
                .check_write_admission()
                .map_err(vfsi_core::OpError::not_attempted)?;
        }
        Ok(())
    }

    fn setattr_one(&mut self, a: &VfAttrs, i: usize) -> IoResult<()> {
        if let FileOperand::Fd(fd) = &a.file {
            let open = self
                .open_files
                .get(fd)
                .ok_or_else(|| std::io::Error::from_raw_os_error((ERR_EBADF) as i32))?;
            return Self::setattr_file(open.file.as_ref(), a, i, || Ok(()));
        }
        #[cfg(target_os = "linux")]
        if let FileOperand::Object(h) = &a.file {
            let file = self.pinned(h)?;
            let path = AnchoredPath {
                path: fd_path(file),
                anchor: None,
                nofollow_on_open: false,
            };
            return self.setattr_path(a, i, &path, true);
        }
        let p = self.real_path(self.tcfile_path(&a.file)?)?;
        if a.file
            .path()
            .is_some_and(vfsi_core::path::requires_directory)
            && !std::fs::metadata(&p)?.is_dir()
        {
            return Err(std::io::Error::from_raw_os_error(libc::ENOTDIR));
        }
        self.setattr_path(a, i, &p, true)
    }

    #[cfg(target_os = "linux")]
    fn pin_setattr_leaf(path: &AnchoredPath, follow: bool) -> IoResult<AnchoredPath> {
        // O_PATH needs no read access and never waits for a FIFO peer.
        let anchor = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | if follow { 0 } else { libc::O_NOFOLLOW })
            .open(path)?;
        if !follow && anchor.metadata()?.file_type().is_symlink() {
            return Err(std::io::Error::from(std::io::ErrorKind::Unsupported));
        }
        Ok(AnchoredPath {
            path: PathBuf::from(format!("/proc/self/fd/{}", anchor.as_raw_fd())),
            anchor: Some(anchor),
            nofollow_on_open: false,
        })
    }

    #[cfg(target_os = "linux")]
    fn set_times_path(a: &VfAttrs, path: &AnchoredPath, index: usize) -> IoResult<()> {
        let leaf = path
            .nofollow_on_open
            .then(|| Self::pin_setattr_leaf(path, false))
            .transpose()?;
        let path = leaf.as_ref().unwrap_or(path).as_ref();
        let name = cstring_from_bytes(path_bytes(path))
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        let mut times = [libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        }; 2];
        for (slot, mask, seconds, nanoseconds) in [
            (0, AttrMask::ATIME, a.atime_sec, a.atime_nsec),
            (1, AttrMask::MTIME, a.mtime_sec, a.mtime_nsec),
        ] {
            if a.masks.contains(mask) {
                Self::system_time(seconds, nanoseconds, index)?;
                // time_t is narrower on some Linux targets.
                #[allow(clippy::useless_conversion)]
                let tv_sec = seconds
                    .try_into()
                    .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
                times[slot] = libc::timespec {
                    tv_sec,
                    tv_nsec: nanoseconds as libc::c_long,
                };
            }
        }
        // Follow only the procfs link to the pinned object. Unlike opening
        // for content I/O, utimensat needs ownership but no read permission.
        // This uses no AT_EMPTY_PATH extension and works on Linux 5.6.
        // SAFETY: the owned anchors, NUL-terminated path and two timespecs
        // stay live for the synchronous syscall.
        if unsafe { libc::utimensat(libc::AT_FDCWD, name.as_ptr(), times.as_ptr(), 0) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    fn setattr_path(
        &mut self,
        a: &VfAttrs,
        i: usize,
        path: &AnchoredPath,
        follow: bool,
    ) -> IoResult<()> {
        if a.masks.contains(AttrMask::SIZE) {
            let mut options = OpenOptions::new();
            // Metadata updates must not wait for a FIFO peer. Retain the
            // no-follow protection when only the parent directory is pinned.
            let flags = libc::O_NONBLOCK
                | if path.nofollow_on_open {
                    libc::O_NOFOLLOW
                } else {
                    0
                };
            options.write(true).custom_flags(flags);
            let file = options.open(path)?;
            // Keep this descriptor for the whole update so a rename cannot
            // separate the size change from the other requested attributes.
            return Self::setattr_file(&file, a, i, || {
                #[cfg(feature = "test-faults")]
                self.inject_open_fault(OpenFaultPoint::BeforeSetPermissions { index: i })?;
                Ok(())
            });
        }
        // Pin the leaf for no-follow updates and multi-field process-path
        // updates. A concurrent rename must not split metadata changes
        // across two objects. Rooted following lookups already pin the leaf.
        #[cfg(target_os = "linux")]
        let leaf;
        #[cfg(target_os = "linux")]
        let (path, follow) = if (!follow && !a.masks.is_empty())
            || (path.anchor.is_none() && a.masks.bits().count_ones() > 1)
        {
            leaf = Self::pin_setattr_leaf(path, follow)?;
            (&leaf, true)
        } else {
            (path, follow)
        };
        if a.masks.intersects(AttrMask::UID | AttrMask::GID) {
            Self::chown_path(a, path, follow, i)?;
        }
        if a.masks.contains(AttrMask::MODE) {
            #[cfg(feature = "test-faults")]
            self.inject_open_fault(OpenFaultPoint::BeforeSetPermissions { index: i })?;
            if !follow || path.nofollow_on_open {
                Self::set_permissions_no_follow(path, a.mode, false, i)?;
            } else {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(a.mode & 0o7777))?;
            }
        }
        if a.masks.intersects(AttrMask::ATIME | AttrMask::MTIME) {
            #[cfg(feature = "test-faults")]
            if a.masks.contains(AttrMask::MODE) {
                self.inject_open_fault(OpenFaultPoint::AfterSetPermissions { index: i })?;
            }
            #[cfg(target_os = "linux")]
            Self::set_times_path(a, path, i)?;
            #[cfg(not(target_os = "linux"))]
            {
                let mut options = OpenOptions::new();
                // This descriptor only updates metadata: a FIFO must not wait
                // for a writer before its timestamps can be changed.
                let flags = libc::O_NONBLOCK
                    | if path.nofollow_on_open {
                        libc::O_NOFOLLOW
                    } else {
                        0
                    };
                options.read(true).custom_flags(flags);
                let file = options.open(path).map_err(|error| (error))?;
                let mut times = FileTimes::new();
                if a.masks.contains(AttrMask::ATIME) {
                    times = times.set_accessed(Self::system_time(a.atime_sec, a.atime_nsec, i)?);
                }
                if a.masks.contains(AttrMask::MTIME) {
                    times = times.set_modified(Self::system_time(a.mtime_sec, a.mtime_nsec, i)?);
                }
                file.set_times(times).map_err(|error| (error))?;
            }
        }
        Ok(())
    }

    fn is_path_read(file: &FileOperand) -> bool {
        matches!(
            file,
            FileOperand::Path { .. } | FileOperand::Cwd | FileOperand::CwdPath(_)
        )
    }

    fn read_cohort_live_handles(&self, files: &[FileOperand]) -> Vec<bool> {
        // Validate borrowed handles before any temporary OPEN can claim their numbers.
        files
            .iter()
            .map(|file| file.fd().is_none_or(|fd| self.open_files.contains_key(&fd)))
            .collect()
    }

    fn regular_io_path(&self, file: &FileOperand) -> IoResult<PathBuf> {
        let path = self.vf_path(file)?;
        if file.path().is_some_and(vfsi_core::path::requires_directory) {
            let errno = if path.as_os_str().is_empty() || path == Path::new("/") {
                libc::EISDIR
            } else {
                libc::ENOTDIR
            };
            return Err(std::io::Error::from_raw_os_error(errno));
        }
        Ok(path)
    }

    fn pin_read_path(&mut self, file: &FileOperand) -> vfsi_core::OpResult<FileOperand> {
        let path = self
            .regular_io_path(file)
            .map_err(vfsi_core::OpError::not_attempted)?;
        let base = if self.root_dir.is_some() {
            VfPathBase::Abs
        } else {
            VfPathBase::Cwd
        };
        self.open_path_impl(base, &path, libc::O_RDONLY | libc::O_NONBLOCK, 0)
            .map_err(|error| vfsi_core::OpError::failed(error, None))
    }

    fn pin_read_cohort(
        &mut self,
        files: &[FileOperand],
    ) -> Vec<vfsi_core::OpResult<(FileOperand, bool)>> {
        use vfsi_core::OpError;
        files
            .iter()
            .zip(self.read_cohort_live_handles(files))
            .map(|(file, live)| {
                if !live {
                    return Err(OpError::not_attempted(std::io::Error::from_raw_os_error(
                        libc::EBADF,
                    )));
                }
                if !Self::is_path_read(file) {
                    return Ok((file.clone(), false));
                }
                self.pin_read_path(file).map(|file| (file, true))
            })
            .collect()
    }

    fn readv_one(&mut self, op: &ReadOp) -> vfsi_core::OpResult<ReadOutput> {
        use vfsi_core::OpError;
        let mut data =
            vfsi_core::internal::zeroed_read_buffer(op.length).map_err(OpError::not_attempted)?;
        let result = self
            .readv_one_into(op, &mut data)
            .map_err(|error| OpError::failed(error, None))?;
        data.truncate(result.bytes_read);
        Ok(ReadOutput {
            file: result.file,
            offset: result.offset,
            data,
            eof: result.eof,
        })
    }

    fn preflight_mixed_read(&self, op: &ReadOp) -> vfsi_core::OpResult<()> {
        if let Some(fd) = op.file.fd()
            && !self.open_files.contains_key(&fd)
        {
            return Err(vfsi_core::OpError::not_attempted(
                std::io::Error::from_raw_os_error((ERR_EBADF) as i32),
            ));
        }
        if op
            .file
            .path()
            .is_some_and(vfsi_core::path::requires_directory)
        {
            self.regular_io_path(&op.file)
                .map_err(vfsi_core::OpError::not_attempted)?;
        }
        if let VfOffset::At(offset) = op.offset {
            checked_offset(offset, op.length as u64, 0)
                .map_err(vfsi_core::OpError::not_attempted)?;
        }
        Ok(())
    }

    /// Execute reads while retaining each input's outcome.
    fn read_results(&mut self, reads: &[ReadOp]) -> vfsi_core::EachResult<ReadOutput> {
        use vfsi_core::{OpError, OpResult};
        if reads.is_empty() {
            return Ok(Vec::new());
        }
        if let Some(_index) = reads.iter().position(|op| op.length > isize::MAX as usize) {
            return Err(std::io::Error::from_raw_os_error(libc::EFBIG));
        }
        let owned = self.io.owned_read_window().is_some_and(|limit| {
            reads
                .iter()
                .try_fold(0usize, |total, op| total.checked_add(op.length))
                .is_some_and(|total| total <= limit)
        });
        if owned && Self::independent_reads(reads) {
            // Dense valid cohorts need neither placeholder outcomes nor an index map.
            let mut out: Vec<Option<OpResult<ReadOutput>>> = Vec::new();
            let mut operations = Vec::with_capacity(reads.len());
            let mut indices = Vec::new();
            let mut offsets = if reads.iter().all(|op| matches!(op.offset, VfOffset::At(_))) {
                Vec::new()
            } else {
                vec![0; reads.len()]
            };
            for (index, op) in reads.iter().enumerate() {
                let prepared =
                    Self::prepare_read(&self.open_files, op, index).and_then(|(file, offset)| {
                        let buffer = vfsi_core::internal::zeroed_read_buffer(op.length)?;
                        Ok((file, offset, buffer))
                    });
                match prepared {
                    Ok((file, offset, buffer)) => {
                        if !offsets.is_empty() {
                            offsets[index] = offset;
                        }
                        if !out.is_empty() {
                            indices.push(index);
                        }
                        operations.push(io::OwnedRead {
                            file: Arc::clone(file),
                            offset,
                            buffer,
                        });
                    }
                    Err(error) => {
                        if out.is_empty() {
                            out.resize_with(reads.len(), || None);
                            indices.extend(0..index);
                        }
                        out[index] = Some(Err(OpError::not_attempted(error)));
                    }
                }
            }
            let sparse = !out.is_empty();
            let count = operations.len();
            let results = if count == 0 {
                Vec::new()
            } else {
                self.io.read_owned(operations)
            };
            if results.len() != count {
                let invalid = || {
                    Err(OpError::unknown(
                        vfsi_core::internal::errors::invalid_reply(
                            "owned read returned wrong result count",
                        ),
                        None,
                    ))
                };
                if !sparse {
                    return Ok((0..reads.len()).map(|_| invalid()).collect());
                }
                for index in indices {
                    out[index] = Some(invalid());
                }
            } else {
                if !sparse {
                    return Ok(results
                        .into_iter()
                        .enumerate()
                        .map(|(index, result)| {
                            let op = &reads[index];
                            let offset = match op.offset {
                                VfOffset::At(offset) => offset,
                                _ => offsets[index],
                            };
                            self.finish_owned_read(op, offset, result)
                        })
                        .collect());
                }
                for (index, result) in indices.into_iter().zip(results) {
                    let op = &reads[index];
                    let offset = match op.offset {
                        VfOffset::At(offset) => offset,
                        _ => offsets[index],
                    };
                    out[index] = Some(self.finish_owned_read(op, offset, result));
                }
            }
            return Ok(out
                .into_iter()
                .map(|slot| slot.expect("every read resolved"))
                .collect());
        }
        if reads.iter().all(|op| op.file.is_fd()) {
            return vfsi_core::internal::read_with_owned_buffers(reads, |reads, buffers| {
                self.read_into_results(reads, buffers)
            });
        }
        Ok(reads
            .iter()
            .map(|op| {
                self.preflight_mixed_read(op)?;
                self.readv_one(op)
            })
            .collect())
    }

    fn finish_owned_read(
        &mut self,
        op: &ReadOp,
        offset: u64,
        result: vfsi_core::OpResult<Vec<u8>>,
    ) -> vfsi_core::OpResult<ReadOutput> {
        let result = result
            .map_err(|error| Self::check_read_error(error, offset, op.length, true))
            .and_then(|data| {
                if data.len() > op.length {
                    return Err(vfsi_core::OpError::unknown(
                        vfsi_core::internal::errors::invalid_reply(
                            "owned read exceeds requested length",
                        ),
                        None,
                    ));
                }
                Ok(ReadOutput {
                    file: op.file.clone(),
                    offset,
                    eof: data.is_empty() && op.length != 0,
                    data,
                })
            });
        self.advance_read_progress(op, offset, result.as_ref().map(|read| read.data.len()));
        result
    }

    fn check_read_error(
        error: vfsi_core::OpError,
        offset: u64,
        length: usize,
        owned: bool,
    ) -> vfsi_core::OpError {
        match error.progress() {
            None => error,
            Some(vfsi_core::IoProgress::Read(read))
                if vfsi_core::internal::valid_read_prefix(VfOffset::At(offset), length, read)
                    && read.is_buffered() != owned =>
            {
                error
            }
            _ => vfsi_core::OpError::unknown(
                vfsi_core::internal::errors::invalid_reply("invalid descriptor read progress"),
                None,
            ),
        }
    }

    /// Publish only confirmed contiguous cursor progress, including failed reads.
    fn advance_read_progress(
        &mut self,
        op: &ReadOp,
        offset: u64,
        result: Result<usize, &vfsi_core::OpError>,
    ) {
        if !matches!(op.offset, VfOffset::Cur) {
            return;
        }
        let count = match result {
            Ok(count) => count,
            Err(error) => match error.progress() {
                Some(vfsi_core::IoProgress::Read(read)) => read.bytes_read(),
                _ => 0,
            },
        };
        if count <= op.length {
            // prepare_read preflights offset + requested length.
            self.advance_offset(&op.file, offset + count as u64);
        }
    }

    fn read_into_results(
        &mut self,
        reads: &[ReadOp],
        buffers: &mut [&mut [u8]],
    ) -> vfsi_core::EachResult<ReadIntoResult> {
        use vfsi_core::{OpError, OpResult};
        if reads.len() != buffers.len() {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        if reads.is_empty() {
            return Ok(Vec::new());
        }
        for (op, buffer) in reads.iter().zip(buffers.iter()) {
            if op.length != buffer.len() {
                return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
            }
        }
        if Self::independent_reads(reads) {
            let mut out: Vec<Option<OpResult<ReadIntoResult>>> =
                (0..reads.len()).map(|_| None).collect();
            let mut operations = Vec::with_capacity(reads.len());
            let mut indices = Vec::with_capacity(reads.len());
            let mut offsets = if reads.iter().all(|op| matches!(op.offset, VfOffset::At(_))) {
                Vec::new()
            } else {
                vec![0; reads.len()]
            };
            for (index, (op, buffer)) in reads.iter().zip(buffers.iter_mut()).enumerate() {
                match Self::prepare_read(&self.open_files, op, index) {
                    Ok((file, offset)) => {
                        if !offsets.is_empty() {
                            offsets[index] = offset;
                        }
                        operations.push(io::Read {
                            file,
                            offset,
                            buffer,
                        });
                        indices.push(index);
                    }
                    Err(error) => out[index] = Some(Err(OpError::not_attempted(error))),
                }
            }
            let results = if operations.is_empty() {
                Vec::new()
            } else {
                self.io.read(&mut operations)
            };
            drop(operations);
            if results.len() != indices.len() {
                for index in indices {
                    out[index] = Some(Err(OpError::unknown(
                        vfsi_core::internal::errors::invalid_reply(
                            "read returned wrong result count",
                        ),
                        None,
                    )));
                }
            } else {
                for (index, result) in indices.into_iter().zip(results) {
                    let op = &reads[index];
                    let offset = match op.offset {
                        VfOffset::At(offset) => offset,
                        _ => offsets[index],
                    };
                    let result = result
                        .map_err(|error| Self::check_read_error(error, offset, op.length, false))
                        .and_then(|read| {
                            if read > op.length {
                                return Err(OpError::unknown(
                                    vfsi_core::internal::errors::invalid_reply(
                                        "read exceeds destination length",
                                    ),
                                    None,
                                ));
                            }
                            Ok(ReadIntoResult {
                                file: op.file.clone(),
                                offset,
                                bytes_read: read,
                                eof: read == 0 && op.length != 0,
                            })
                        });
                    self.advance_read_progress(
                        op,
                        offset,
                        result.as_ref().map(|read| read.bytes_read),
                    );
                    out[index] = Some(result);
                }
            }
            return Ok(out
                .into_iter()
                .map(|slot| slot.expect("every read resolved"))
                .collect());
        }
        // Shared cursors retain sequential offset resolution, but a failed
        // logical input does not suppress later independent operations.
        Ok(reads
            .iter()
            .zip(buffers.iter_mut())
            .map(|(op, buffer)| {
                self.preflight_mixed_read(op)?;
                self.readv_one_into(op, buffer)
                    .map_err(|error| OpError::failed(error, None))
            })
            .collect())
    }

    // Duplicate cursor requests need sequential offset resolution. Independent
    // borrowed and owned reads share the same descriptor/offset preflight.
    fn independent_reads(reads: &[ReadOp]) -> bool {
        let mut cursors = std::collections::HashSet::new();
        reads.iter().all(|op| {
            op.file.is_fd() && (!matches!(op.offset, VfOffset::Cur) || cursors.insert(op.file.fd()))
        })
    }

    fn prepare_read<'a>(
        open_files: &'a HashMap<i32, LocalOpen>,
        op: &ReadOp,
        index: usize,
    ) -> IoResult<(&'a Arc<File>, u64)> {
        let open = open_files
            .get(&op.file.fd().unwrap())
            .ok_or_else(|| std::io::Error::from_raw_os_error((ERR_EBADF) as i32))?;
        let file = &open.file;
        let offset = match op.offset {
            VfOffset::At(offset) => offset,
            VfOffset::Cur => open.cur_offset,
            VfOffset::End => file.metadata()?.len(),
            _ => return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput)),
        };
        checked_offset(offset, op.length as u64, index)?;
        Ok((file, offset))
    }

    fn readv_one_into(&mut self, op: &ReadOp, buffer: &mut [u8]) -> IoResult<ReadIntoResult> {
        if op.length != buffer.len() {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        let opened;
        let (file, off, descriptor) = match &op.file {
            FileOperand::Fd(fd) => {
                let o = self
                    .open_files
                    .get(fd)
                    .ok_or_else(|| std::io::Error::from_raw_os_error((ERR_EBADF) as i32))?;
                let len = if op.offset == VfOffset::End {
                    o.file.metadata()?.len()
                } else {
                    0
                };
                let off = self.resolve_offset(&op.file, op.offset, len)?;
                (o.file.as_ref(), off, true)
            }
            FileOperand::Path { .. } | FileOperand::Cwd | FileOperand::CwdPath(_) => {
                let p = self.real_path(self.map_to_root(self.regular_io_path(&op.file)?))?;
                // Implicit positional reads must never wait in OPEN for a
                // FIFO writer. The positional syscall reports ESPIPE.
                let flags = libc::O_NONBLOCK
                    | if p.nofollow_on_open {
                        libc::O_NOFOLLOW
                    } else {
                        0
                    };
                opened = Self::open_options(flags).open(&p)?;
                let len = if op.offset == VfOffset::End {
                    opened.metadata()?.len()
                } else {
                    0
                };
                let off = self.resolve_offset(&op.file, op.offset, len)?;
                (&opened, off, false)
            }
            FileOperand::Saved => {
                return Err(std::io::Error::from(std::io::ErrorKind::Unsupported));
            }
            _ => return Err(std::io::Error::from(std::io::ErrorKind::Unsupported)),
        };
        let requested = u64::try_from(op.length).map_err(|_| Self::overflow(0))?;
        checked_offset(off, requested, 0)?;
        let n = file.read_at(buffer, off)?;
        if descriptor && matches!(op.offset, VfOffset::Cur) {
            let next = checked_offset(off, n as u64, 0)?;
            self.advance_offset(&op.file, next);
        }
        Ok(ReadIntoResult {
            file: op.file.clone(),
            offset: off,
            bytes_read: n,
            eof: n == 0 && op.length != 0,
        })
    }

    fn writev_one(&mut self, op: WriteOp<&FileOperand, &[u8]>) -> vfsi_core::OpResult<WriteOutput> {
        use vfsi_core::{FailureState, OpError};
        let (off, descriptor, result) = match op.file() {
            FileOperand::Fd(fd) => {
                let open = self.open_files.get(fd).ok_or_else(|| {
                    OpError::not_attempted(std::io::Error::from_raw_os_error((ERR_EBADF) as i32))
                })?;
                let metadata = if open.append || op.offset() == VfOffset::End {
                    Some(open.file.metadata().map_err(OpError::not_attempted)?)
                } else {
                    None
                };
                if open.append
                    && !op.data().is_empty()
                    && metadata.as_ref().is_some_and(std::fs::Metadata::is_file)
                {
                    let (off, result) = io::append_complete(&open.file, op.data());
                    (off, true, result)
                } else {
                    let len = metadata.map_or(0, |attrs| attrs.len());
                    let off = if open.append {
                        len
                    } else {
                        self.resolve_offset(op.file(), op.offset(), len)
                            .map_err(OpError::not_attempted)?
                    };
                    let result = io::write_complete(off, op.data(), |data, offset| {
                        open.file.write_at(data, offset)
                    });
                    (Some(off), true, result)
                }
            }
            FileOperand::Path { .. } | FileOperand::Cwd | FileOperand::CwdPath(_) => {
                // Validate positional arithmetic and reject cursor-only modes
                // before CREATE/TRUNCATE can mutate the target.
                match op.offset() {
                    VfOffset::At(offset) => {
                        let end = checked_offset(offset, op.data().len() as u64, 0)
                            .map_err(OpError::not_attempted)?;
                        // A nonempty write must fit in a signed native file size
                        // before OPEN creates or truncates the path.
                        if !op.data().is_empty() {
                            i64::try_from(end)
                                .map_err(|_| OpError::not_attempted(Self::overflow(0)))?;
                        }
                    }
                    VfOffset::End => {}
                    _ => {
                        return Err(OpError::not_attempted(std::io::Error::from(
                            std::io::ErrorKind::InvalidInput,
                        )));
                    }
                }
                let path = self
                    .regular_io_path(op.file())
                    .and_then(|path| self.real_path(self.map_to_root(path)))
                    .map_err(OpError::not_attempted)?;
                let mut options = OpenOptions::new();
                options
                    .write(true)
                    .create(op.creates())
                    .truncate(op.truncates());
                Self::set_positioned_write_flags(&path, &mut options);
                let file = options
                    .open(&path)
                    .map_err(|error| OpError::failed(error, None))?;
                let off = match op.offset() {
                    VfOffset::At(offset) => offset,
                    VfOffset::End => file
                        .metadata()
                        .map_err(|error| OpError::failed(error, None))?
                        .len(),
                    _ => unreachable!("path offset preflight completed"),
                };
                let result =
                    io::write_complete(off, op.data(), |data, offset| file.write_at(data, offset))
                        .map_err(|error| {
                            // The path OPEN has already executed; a later local
                            // rejection cannot claim the whole input was untouched.
                            let (cause, state, progress) = error.into_parts();
                            if state == FailureState::Unknown {
                                OpError::unknown(cause, progress)
                            } else {
                                OpError::failed(cause, progress)
                            }
                        });
                let close = Self::close_file(file);
                #[cfg(feature = "test-faults")]
                let close =
                    close.and_then(|()| self.inject_open_fault(OpenFaultPoint::BeforePathClose));
                let result = result.and_then(|bytes_written| {
                    close.map(|()| bytes_written).map_err(|cause| {
                        OpError::failed(cause, Some(vfsi_core::IoProgress::Write { bytes_written }))
                    })
                });
                (Some(off), false, result)
            }
            _ => {
                return Err(OpError::not_attempted(std::io::Error::from(
                    std::io::ErrorKind::Unsupported,
                )));
            }
        };
        let confirmed = io::confirmed_write_bytes(&result);
        // Like reads, End selects a position independently of the cursor.
        if let Some(off) = off
            && descriptor
            && op.offset() == VfOffset::Cur
            && confirmed != 0
        {
            self.advance_offset(op.file(), off + confirmed as u64);
        }
        result.map(|bytes_written| WriteOutput {
            file: op.file().clone(),
            offset: off.expect("successful write has a known position"),
            bytes_written,
            stable: false,
        })
    }

    fn write_results(
        &mut self,
        writes: &[WriteOp<&FileOperand, &[u8]>],
    ) -> vfsi_core::EachResult<WriteOutput> {
        use vfsi_core::{IoProgress, OpError, OpResult};
        if writes.is_empty() {
            return Ok(Vec::new());
        }
        if writes
            .iter()
            .all(|op| op.file().is_fd() && matches!(op.offset(), VfOffset::At(_)))
        {
            let ordered = self.io.ordered();
            let mut operations = Vec::with_capacity(writes.len());
            let mut ranges = Vec::with_capacity(if ordered { 0 } else { writes.len() });
            let mut output: Vec<Option<OpResult<WriteOutput>>> =
                (0..writes.len()).map(|_| None).collect();
            let mut independent = true;
            for (index, op) in writes.iter().enumerate() {
                let fd = op.file().fd().expect("descriptor eligibility checked");
                let Some(open) = self.open_files.get(&fd) else {
                    output[index] = Some(Err(OpError::not_attempted(
                        std::io::Error::from_raw_os_error((ERR_EBADF) as i32),
                    )));
                    continue;
                };
                if open.append {
                    independent = false;
                    break;
                }
                let VfOffset::At(offset) = op.offset() else {
                    unreachable!()
                };
                let end = match checked_offset(offset, op.data().len() as u64, index) {
                    Ok(end) => end,
                    Err(cause) => {
                        output[index] = Some(Err(OpError::not_attempted(cause)));
                        continue;
                    }
                };
                if !ordered {
                    match open.identity() {
                        Ok(identity) => ranges.push((identity, offset, end)),
                        Err(error) => {
                            output[index] = Some(Err(OpError::not_attempted(error)));
                            continue;
                        }
                    }
                }
                operations.push(io::Write {
                    file: &open.file,
                    offset,
                    data: op.data(),
                });
            }
            if independent && (ordered || !writes_overlap(&mut ranges)) {
                let expected = operations.len();
                let results = if expected == 0 {
                    Vec::new()
                } else {
                    self.io.write(&operations)
                };
                let extra = results.len() > expected;
                let mut results = results.into_iter();
                for (index, slot) in output.iter_mut().enumerate() {
                    if slot.is_some() {
                        continue;
                    }
                    let invalid = || {
                        OpError::unknown(
                            vfsi_core::internal::errors::invalid_reply(
                                "invalid descriptor WRITE completion",
                            ),
                            None,
                        )
                    };
                    let result = if extra {
                        Err(invalid())
                    } else {
                        results.next().unwrap_or_else(|| Err(invalid()))
                    };
                    let request = &writes[index];
                    let result = match result {
                        Ok(count) if count > request.data().len() => Err(invalid()),
                        Err(error) if error.progress().is_some_and(|progress| {
                            !matches!(progress, IoProgress::Write { bytes_written } if *bytes_written <= request.data().len())
                        }) => Err(invalid()),
                        result => result,
                    };
                    let VfOffset::At(offset) = request.offset() else {
                        unreachable!()
                    };
                    *slot = Some(result.map(|bytes_written| WriteOutput {
                        file: request.file().clone(),
                        offset,
                        bytes_written,
                        stable: false,
                    }));
                }
                return Ok(output
                    .into_iter()
                    .map(|slot| slot.expect("every WRITE assigned"))
                    .collect());
            }
        }
        // Aliases, append/cursor modes and path mutations retain syscall order.
        // An ordinary input failure does not suppress independent later inputs.
        self.io.check_write_admission()?;
        Ok(writes.iter().map(|write| self.writev_one(*write)).collect())
    }

    fn check_mutating_open(&self, flags: i32) -> IoResult<()> {
        let mutates = flags & (libc::O_CREAT | libc::O_TRUNC) != 0;
        #[cfg(target_os = "linux")]
        let mutates = mutates || flags & libc::O_TMPFILE == libc::O_TMPFILE;
        if mutates {
            self.io.check_write_admission()?;
        }
        Ok(())
    }

    fn listdir_rec(
        &mut self,
        dir: &Path,
        masks: AttrMask,
        max_count: usize,
        recursive: bool,
        out: &mut Vec<VfAttrs>,
    ) -> IoResult<()> {
        if max_count != 0 && out.len() >= max_count {
            return Ok(());
        }
        let mut pending = vec![dir.to_path_buf()];
        while let Some(current) = pending.pop() {
            let p = self.open_listing_directory(&self.resolve(&current), false)?;
            let rd = std::fs::read_dir(&p)?;
            let mut children = Vec::new();
            for entry in rd {
                let entry = entry?;
                let name = entry.file_name();
                let path = current.join(&name);
                let attrs = self.directory_entry_attrs(&p, &path, &name, masks)?;
                if recursive && attrs.ftype == VfType::Directory {
                    children.push(path);
                }
                out.push(attrs);
                if max_count != 0 && out.len() == max_count {
                    return Ok(());
                }
            }
            for child in children.into_iter().rev() {
                pending.push(child);
            }
        }
        Ok(())
    }

    /// List an explicitly supplied path, including its final symlink.
    #[doc(hidden)]
    pub fn listdir_following_path(
        &self,
        dir: &Path,
        masks: AttrMask,
        budget: &mut vfsi_core::internal::TraversalBudget,
    ) -> IoResult<Vec<VfAttrs>> {
        vfsi_sync::backend::helpers::collect_streamed_directory_entries_with(
            dir,
            budget,
            None,
            |limit, visit| self.visit_listing_directory(dir, masks, limit, true, visit),
        )
    }

    fn visit_listing_directory(
        &self,
        dir: &Path,
        masks: AttrMask,
        max_entries: usize,
        follow_final: bool,
        cb: &mut dyn FnMut(&VfAttrs) -> bool,
    ) -> IoResult<()> {
        let p = self.open_listing_directory(&self.resolve(dir), follow_final)?;
        let entries = std::fs::read_dir(&p)?;
        let limit = if max_entries == 0 {
            usize::MAX
        } else {
            max_entries
        };
        for entry in entries.take(limit) {
            let entry = entry?;
            let name = entry.file_name();
            let path = dir.join(&name);
            let attrs = self.directory_entry_attrs(&p, &path, &name, masks)?;
            if !cb(&attrs) {
                return Ok(());
            }
        }
        Ok(())
    }

    /// Copy extents and retain the actual byte count for each file.
    #[doc(hidden)]
    pub fn copy_data_with_counts(&mut self, pairs: &[ExtentPair]) -> vfsi_core::EachResult<u64> {
        Ok(pairs.iter().map(|pair| self.copy_extent(pair)).collect())
    }

    fn copy_extent(&self, p: &ExtentPair) -> vfsi_core::OpResult<u64> {
        vfsi_core::internal::validate_copy_paths(p)?;
        let source = self
            .real_path(self.resolve(&p.src_path))
            .map_err(|cause| vfsi_core::OpError::failed(cause, None))?;
        self.copy_extent_from(&source, p)
    }

    fn copy_extent_from(&self, source: &AnchoredPath, p: &ExtentPair) -> vfsi_core::OpResult<u64> {
        self.io
            .check_write_admission()
            .map_err(vfsi_core::OpError::not_attempted)?;
        let (src, dst, length, _kernel_len) = (|| -> IoResult<_> {
            let dp = self.real_path(self.resolve(&p.dst_path))?;
            // A FIFO must not stall the whole copy vector waiting for a peer.
            let open_flags = |path: &AnchoredPath| {
                libc::O_NONBLOCK
                    | if path.nofollow_on_open {
                        libc::O_NOFOLLOW
                    } else {
                        0
                    }
            };
            let src = OpenOptions::new()
                .read(true)
                .custom_flags(open_flags(source))
                .open(source)?;
            let src_metadata = src.metadata()?;
            if !src_metadata.is_file() {
                let errno = if src_metadata.is_dir() {
                    libc::EISDIR
                } else {
                    libc::EINVAL
                };
                return Err(std::io::Error::from_raw_os_error(errno));
            }
            if i64::try_from(p.dst_offset).is_err()
                || (p.length != Some(0) && i64::try_from(p.src_offset).is_err())
            {
                // FileExt and set_len use signed offsets. A zero-count copy
                // never reads the source, but still sets the destination length.
                return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
            }
            let available = src_metadata.len().saturating_sub(p.src_offset);
            let copy_len = p.length.unwrap_or(available).min(available);
            if copy_len > i64::MAX as u64 - p.dst_offset {
                return Err(std::io::Error::from_raw_os_error(libc::EOVERFLOW));
            }
            let dst = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(false)
                .custom_flags(open_flags(&dp))
                .open(&dp)?;
            let dst_metadata = dst.metadata()?;
            if !dst_metadata.is_file() {
                return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
            }
            let mut length = p.length;
            let same_file = src_metadata.dev() == dst_metadata.dev()
                && src_metadata.ino() == dst_metadata.ino();
            if same_file && p.dst_offset > p.src_offset && length != Some(0) {
                let Some(requested) = length else {
                    // A forward to-EOF alias copy can extend its own source.
                    return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
                };
                let actual = requested.min(available);
                if p.dst_offset - p.src_offset < actual {
                    // Do not overwrite bytes that a later chunk still needs.
                    return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
                }
                // A finite alias copy must not consume data or holes created
                // by its own writes beyond the original source EOF.
                length = Some(actual);
            }
            // Some virtual files report zero size despite returning data on read.
            let kernel_len = if same_file { 0 } else { copy_len };
            Ok((src, dst, length, kernel_len))
        })()
        .map_err(|cause| vfsi_core::OpError::failed(cause, None))?;
        #[cfg(target_os = "linux")]
        let mut method =
            copy_linux::Method::start(&src, &dst, p.src_offset, p.dst_offset, _kernel_len);
        let mut so = p.src_offset;
        let mut doff = p.dst_offset;
        let mut copied: u64 = 0;
        let mut buf = Vec::new();
        loop {
            if let Some(length) = length
                && copied >= length
            {
                break;
            }
            let remaining = length.map_or(u64::MAX, |l| l - copied);
            let failure = |cause| {
                vfsi_core::internal::add_copy_write_prefix(
                    vfsi_core::OpError::failed(cause, None),
                    copied,
                )
            };
            #[cfg(target_os = "linux")]
            if let Some(n) = method
                .step(&src, &dst, remaining.min(i64::MAX as u64 - so.max(doff)))
                .map_err(failure)?
            {
                // A virtual file can report a positive size but return a
                // spurious initial EOF from copy_file_range. Verify by read.
                if n == 0 && copied == 0 {
                    method = copy_linux::Method::Buffered;
                    continue;
                }
                if n == 0 {
                    break;
                }
                so += n;
                doff += n;
                copied += n;
                continue;
            }
            let chunk_len = remaining.min(1 << 20) as usize;
            buf.resize(chunk_len, 0);
            let n = src.read_at(&mut buf, so).map_err(failure)?;
            if n == 0 {
                break; // EOF
            }
            // The source may have grown after admission.
            if n as u64 > i64::MAX as u64 - doff {
                return Err(vfsi_core::internal::add_copy_write_prefix(
                    vfsi_core::OpError::failed(
                        std::io::Error::from_raw_os_error(libc::EOVERFLOW),
                        None,
                    ),
                    copied,
                ));
            }
            let written =
                io::write_complete(doff, &buf[..n], |data, offset| dst.write_at(data, offset))
                    .map_err(|error| vfsi_core::internal::add_copy_write_prefix(error, copied))?
                    as u64;
            copied += written;
            let overflow = || {
                vfsi_core::internal::add_copy_write_prefix(
                    vfsi_core::OpError::failed(Self::overflow(0), None),
                    copied,
                )
            };
            so = so.checked_add(written).ok_or_else(overflow)?;
            doff = doff.checked_add(written).ok_or_else(overflow)?;
        }
        // Truncate any stale tail beyond what was copied (cp semantics).
        dst.set_len(doff).map_err(|cause| {
            vfsi_core::internal::add_copy_write_prefix(
                vfsi_core::OpError::failed(cause, None),
                copied,
            )
        })?;
        let destination_close = Self::close_file(dst);
        #[cfg(feature = "test-faults")]
        let destination_close = destination_close
            .and_then(|()| self.inject_open_fault(OpenFaultPoint::AfterCloseReply { index: 0 }));
        let source_close = Self::close_file(src);
        destination_close.and(source_close).map_err(|cause| {
            vfsi_core::internal::add_copy_write_prefix(
                vfsi_core::OpError::failed(cause, None),
                copied,
            )
        })?;
        Ok(copied)
    }
}

#[cfg(target_os = "linux")]
mod copy_linux;
#[cfg(target_os = "linux")]
mod transfer_mounts;

impl HandleBackend for PosixBackend {
    #[cfg(target_os = "linux")]
    fn check_transfer_mounts(
        &self,
        roots: &[vfsi_core::internal::TransferRoot<'_>],
        max_path_bytes: usize,
    ) -> vfsi_core::VResult<()> {
        transfer_mounts::check(self.root_dir.as_deref(), roots, max_path_bytes)
    }

    fn open_object_ref(
        &self,
        file: &FileOperand,
    ) -> IoResult<Option<vfsi_sync::backend::OpenObjectRef<'_>>> {
        let fd = file
            .fd()
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        let (device, inode) = self
            .open_files
            .get(&fd)
            .ok_or_else(|| std::io::Error::from_raw_os_error((ERR_EBADF) as i32))?
            .identity()?;
        Ok(Some(vfsi_sync::backend::OpenObjectRef::Id(FsObjId::new(
            u128::from(device),
            inode,
        ))))
    }

    fn vfsync_impl(
        &mut self,
        files: &[FileOperand],
        mode: vfsi_core::api::SyncMode,
    ) -> vfsi_core::EachResult<()> {
        use vfsi_core::OpError;
        let mut prepared = Vec::with_capacity(files.len());
        let mut rejected = Vec::new();
        for (index, file) in files.iter().enumerate() {
            let open = file
                .fd()
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))
                .and_then(|fd| {
                    self.open_files
                        .get(&fd)
                        .ok_or_else(|| std::io::Error::from_raw_os_error((ERR_EBADF) as i32))
                });
            match open {
                Ok(open) => {
                    prepared.push(&open.file);
                }
                Err(error) => {
                    rejected.push((index, OpError::not_attempted(error)));
                }
            }
        }
        let results = if prepared.is_empty() {
            Vec::new()
        } else {
            self.io
                .sync(&prepared, matches!(mode, vfsi_core::api::SyncMode::Data))
        };
        Ok(vfsi_core::internal::sync_result_slots(
            Ok(results),
            prepared.len(),
            rejected,
            |_, error| error,
        ))
    }

    #[cfg(target_os = "linux")]
    fn vstatfs_impl(&mut self, files: &[FileOperand]) -> vfsi_core::EachResult<FilesystemStats> {
        Ok(self.statfs_results(files).collect())
    }

    fn capabilities(&self) -> Capabilities {
        let caps = Capabilities::UNIX_SEMANTICS
            | Capabilities::DIRECTORY_HANDLES
            | Capabilities::ANCHORED_REMOVAL;
        #[cfg(target_os = "linux")]
        let caps = caps
            | Capabilities::OBJECT_HANDLES
            | Capabilities::RENAME_NOREPLACE
            | Capabilities::RENAME_EXCHANGE;
        caps
    }

    fn abs_path(&self, path: &Path) -> PathBuf {
        if self.root_dir.is_none() {
            return self.cwd.join(path);
        }
        let joined;
        let root_relative = if path.is_absolute() {
            path.strip_prefix("/").unwrap_or(path)
        } else if self.cwd.as_os_str().is_empty() {
            path
        } else {
            joined = self.cwd.join(path);
            &joined
        };
        // abs_path is infallible. Preserve an invalid component so the
        // syscall rejects the path even if ".." would remove that component.
        if path_bytes(root_relative).contains(&0) {
            return PathBuf::from("\0");
        }
        OsString::from_vec(normalize_bytes(path_bytes(root_relative))).into()
    }

    fn open_path_impl(
        &mut self,
        base: VfPathBase,
        pathname: &Path,
        flags: i32,
        mode: u32,
    ) -> IoResult<FileOperand> {
        use libc::O_CREAT;
        self.check_mutating_open(flags)?;
        if path_bytes(pathname).contains(&0) {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        // `VfPathBase::Abs` treats the path as root-relative (like NFS);
        // `Cwd` resolves against the current directory.
        let resolved = match base {
            VfPathBase::Abs if self.root_dir.is_none() => Path::new("/").join(pathname),
            VfPathBase::Abs => self
                .root
                .join(OsStr::from_bytes(&normalize_bytes(path_bytes(pathname)))),
            VfPathBase::Cwd => self.resolve(pathname),
        };
        // Enforce directory intent at the kernel even after normalization.
        // O_CREAT | O_DIRECTORY has inconsistent semantics across kernels.
        let flags =
            if pathname.as_os_str().is_empty() || vfsi_core::path::requires_directory(pathname) {
                if flags & O_CREAT != 0 {
                    let errno = if resolved == self.root
                        || resolved == Path::new("/")
                        || pathname.as_os_str().is_empty()
                    {
                        libc::EISDIR
                    } else {
                        libc::ENOTDIR
                    };
                    return Err(std::io::Error::from_raw_os_error(errno));
                }
                flags | libc::O_DIRECTORY
            } else {
                flags
            };
        let p =
            if flags & libc::O_NOFOLLOW != 0 || flags & O_CREAT != 0 && flags & libc::O_EXCL != 0 {
                // Preserve the final entry for exclusive creation and O_NOFOLLOW.
                // Resolving it to a procfs target first would erase a symlink.
                self.no_follow_path(&resolved)?
            } else {
                self.real_path(resolved)?
            };
        let flags = flags
            | if p.nofollow_on_open {
                libc::O_NOFOLLOW
            } else {
                0
            };
        // Existing files retain their permissions. For O_CREAT, try
        // exclusive creation to detect new files, then fall back on EEXIST.
        let file = if flags & O_CREAT != 0 {
            let mut opts = Self::open_options(flags);
            opts.custom_flags(flags | libc::O_EXCL);
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(mode & 0o7777);
            match opts.open(&p) {
                Ok(f) => {
                    // The creation mode is now applied atomically by OPEN.
                    // Retain the fault boundary before registering the handle.
                    #[cfg(feature = "test-faults")]
                    self.inject_open_fault(OpenFaultPoint::BeforeSetPermissions { index: 0 })?;
                    f
                }
                Err(e)
                    if flags & libc::O_EXCL == 0
                        && e.kind() == std::io::ErrorKind::AlreadyExists =>
                {
                    let mut fallback = Self::open_options(flags);
                    use std::os::unix::fs::OpenOptionsExt;
                    fallback.mode(mode & 0o7777);
                    fallback.open(&p)?
                }
                Err(e) => return Err(e),
            }
        } else {
            let mut options = Self::open_options(flags);
            // O_TMPFILE also consumes a creation mode without O_CREAT.
            options.mode(mode & 0o7777);
            options.open(&p)?
        };
        let fd = self.insert_open_file(LocalOpen {
            file: Arc::new(file),
            identity: std::cell::Cell::new(None),
            path: pathname.to_path_buf(),
            cur_offset: 0,
            append: flags & libc::O_APPEND != 0,
        })?;
        Ok(FileOperand::from_fd(fd))
    }

    fn vclose_impl(&mut self, files: &[FileOperand]) -> vfsi_core::EachResult<()> {
        Ok(files
            .iter()
            .enumerate()
            .map(|(index, file)| self.close_one(file, Some(index)))
            .collect())
    }

    fn close_deferred(&mut self, file: &FileOperand) -> IoResult<()> {
        // The shared cleanup queue retains failed requests for another drain.
        self.close_one(file, Some(0))
            .map_err(vfsi_core::OpError::into_cause)
    }

    fn close_impl(&mut self, file: &FileOperand) -> IoResult<()> {
        self.close_one(file, None)
            .map_err(vfsi_core::OpError::into_cause)
    }

    fn chdir(&mut self, path: &Path) -> IoResult<()> {
        let p = self.real_path(self.resolve(path))?;
        // Looking up "." requires search access to the directory itself,
        // without requiring permission to read its entries.
        p.join(".").metadata()?;
        self.cwd = if self.root_dir.is_none() {
            std::fs::canonicalize(&p)?
        } else {
            self.abs_path(path)
        };
        Ok(())
    }

    fn getcwd(&self) -> PathBuf {
        if self.root_dir.is_none() && self.cwd.as_os_str().is_empty() {
            return std::env::current_dir().unwrap_or_default();
        }
        Path::new("/").join(&self.cwd)
    }

    fn seek_raw_impl(&mut self, tcf: &FileOperand, offset: i64, whence: SeekFrom) -> IoResult<i64> {
        let fd = tcf
            .fd()
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        let open = self
            .open_files
            .get_mut(&fd)
            .ok_or_else(|| std::io::Error::from_raw_os_error(ERR_EBADF as i32))?;
        let base = match whence {
            SeekFrom::Set => 0,
            SeekFrom::Cur => open.cur_offset,
            SeekFrom::End => open.file.metadata()?.len(),
            _ => return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput)),
        };
        let new = vfsi_sync::backend::helpers::checked_seek_offset(base, offset)?;
        open.cur_offset = new as u64;
        Ok(new)
    }
    fn read_file_impl(&mut self, file: &FileOperand, max_bytes: usize) -> IoResult<Vec<u8>> {
        vfsi_sync::backend::helpers::native_read_file_impl_default(self, file, max_bytes)
    }
    fn open_impl(&mut self, request: &OpenOp) -> IoResult<FileOperand> {
        vfsi_sync::backend::helpers::native_open_impl_default(self, request)
    }
    fn read_impl(&mut self, request: &ReadOp) -> IoResult<ReadOutput> {
        vfsi_sync::backend::helpers::native_read_impl_default(self, request)
    }
    fn read_into_impl(&mut self, request: &ReadOp, buffer: &mut [u8]) -> IoResult<ReadIntoResult> {
        vfsi_sync::backend::helpers::native_read_into_impl_default(self, request, buffer)
    }
    fn write_impl(&mut self, request: WriteOp<&FileOperand, &[u8]>) -> IoResult<WriteOutput> {
        vfsi_sync::backend::helpers::native_write_impl_default(self, request)
    }
    fn seek_impl(&mut self, file: &FileOperand, position: std::io::SeekFrom) -> IoResult<u64> {
        vfsi_sync::backend::helpers::native_seek_impl_default(self, file, position)
    }
    fn metadata_impl(
        &mut self,
        target: Target<'_, FileOperand>,
        options: vfsi_core::api::AttrsOptions,
    ) -> IoResult<VfAttrs> {
        vfsi_sync::backend::helpers::native_metadata_impl_default(self, target, options)
    }
    fn set_attributes_impl(
        &mut self,
        update: &SetAttrsOp<Target<'_, FileOperand>>,
    ) -> IoResult<()> {
        vfsi_sync::backend::helpers::native_set_attributes_impl_default(self, update)
    }
    fn vsetattrs_impl(
        &mut self,
        updates: &[SetAttrsOp<Target<'_, FileOperand>>],
    ) -> vfsi_core::EachResult<()> {
        vfsi_sync::backend::helpers::vsetattrs_typed_default(self, updates)
    }
}

#[cfg(target_os = "linux")]
struct PinnedObject {
    owner: u64,
    file: File,
}

#[cfg(target_os = "linux")]
impl PosixBackend {
    fn pinned<'a>(&self, handle: &'a vfsi_core::FsObjHandle) -> IoResult<&'a File> {
        handle
            .backend_ref::<PinnedObject>()
            .filter(|p| p.owner == self.dir_owner)
            .map(|p| &p.file)
            .ok_or_else(|| std::io::ErrorKind::InvalidInput.into())
    }

    fn capture_object(&self, operand: &FileOperand) -> IoResult<vfsi_core::FsObjHandle> {
        let pin = |path: &Path| {
            OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_PATH)
                .open(path)
        };
        let file = match operand {
            FileOperand::Object(h) => {
                self.pinned(h)?;
                return Ok(h.clone());
            }
            FileOperand::Fd(fd) => {
                let open = self
                    .open_files
                    .get(fd)
                    .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EBADF))?;
                pin(&fd_path(&open.file))?
            }
            _ => {
                let path = self.real_path(self.tcfile_path(operand)?)?;
                if path.nofollow_on_open {
                    return Err(std::io::ErrorKind::NotFound.into());
                }
                let file = match path.anchor {
                    Some(file) => file,
                    None => pin(&path.path)?,
                };
                if operand
                    .path()
                    .is_some_and(vfsi_core::path::requires_directory)
                    && !file.metadata()?.is_dir()
                {
                    return Err(std::io::Error::from_raw_os_error(libc::ENOTDIR));
                }
                file
            }
        };
        Ok(vfsi_core::FsObjHandle::from_backend(PinnedObject {
            owner: self.dir_owner,
            file,
        }))
    }
}

#[cfg(target_os = "linux")]
fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

impl VectorBackend for PosixBackend {
    #[cfg(target_os = "linux")]
    fn vobject_handles_impl(
        &mut self,
        files: &[FileOperand],
    ) -> vfsi_core::EachResult<vfsi_core::FsObjHandle> {
        Ok(files
            .iter()
            .map(|f| {
                self.check_object_owner(f)?;
                self.capture_object(f)
                    .map_err(|e| vfsi_core::OpError::failed(e, None))
            })
            .collect())
    }

    #[cfg(target_os = "linux")]
    fn vopen_handles_impl(
        &mut self,
        handles: &[vfsi_core::FsObjHandle],
        flags: i32,
    ) -> vfsi_core::EachResult<FileOperand> {
        if flags & (libc::O_CREAT | libc::O_TRUNC | libc::O_EXCL) != 0 {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        Ok(handles
            .iter()
            .map(|handle| {
                use vfsi_core::OpError;
                let pin = self.pinned(handle).map_err(OpError::not_attempted)?;
                let md = pin.metadata().map_err(|e| OpError::failed(e, None))?;
                if !md.is_file() {
                    return Err(OpError::not_attempted(
                        if md.is_dir() {
                            std::io::ErrorKind::IsADirectory
                        } else {
                            std::io::ErrorKind::Unsupported
                        }
                        .into(),
                    ));
                }
                // Reopen the pin, never the original name. dup would share the
                // original access flags and file position.
                let file = Self::open_options(flags)
                    .open(fd_path(pin))
                    .map_err(|e| OpError::failed(e, None))?;
                self.insert_open_file(LocalOpen {
                    file: Arc::new(file),
                    identity: std::cell::Cell::new(Some((md.dev(), md.ino()))),
                    path: PathBuf::new(),
                    cur_offset: 0,
                    append: flags & libc::O_APPEND != 0,
                })
                .map(FileOperand::from_fd)
                .map_err(|e| OpError::failed(e, None))
            })
            .collect())
    }

    fn positioned_io_open_flags(&self) -> i32 {
        libc::O_NONBLOCK
    }

    fn before_open_cleanup(&mut self, _index: usize, _file: &FileOperand) -> IoResult<()> {
        #[cfg(feature = "test-faults")]
        self.inject_open_fault(OpenFaultPoint::BeforeCleanup { index: _index })?;
        Ok(())
    }

    fn vopen_raw_impl(
        &mut self,
        paths: &[&Path],
        flags: &[i32],
        modes: &[u32],
    ) -> vfsi_core::EachResult<FileOperand> {
        use vfsi_core::OpError;
        if paths.len() != flags.len() || paths.len() != modes.len() {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        #[cfg(feature = "test-faults")]
        self.inject_open_fault(OpenFaultPoint::BeforeDispatch { chunk: 0 })?;
        Ok(paths
            .iter()
            .zip(flags)
            .zip(modes)
            .enumerate()
            .map(|(index, ((path, flags), mode))| {
                self.check_mutating_open(*flags)
                    .map_err(OpError::not_attempted)?;
                #[cfg(not(feature = "test-faults"))]
                let _ = index;
                #[cfg(feature = "test-faults")]
                self.inject_open_fault(OpenFaultPoint::BeforeRegister { index })
                    .map_err(OpError::not_attempted)?;
                let file = self
                    .open_raw_impl(path, *flags, *mode)
                    .map_err(|cause| OpError::failed(cause, None))?;
                #[cfg(feature = "test-faults")]
                if let Err(error) = self.inject_open_fault(OpenFaultPoint::AfterRegister { index })
                {
                    let _ = self.close_impl(&file);
                    return Err(OpError::failed(error, None));
                }
                Ok(file)
            })
            .collect())
    }

    fn vstream_impl(
        &mut self,
        files: &[FileOperand],
        chunk_size: usize,
        memory_limit: usize,
        cb: &mut ReadStreamCallback<'_>,
    ) -> vfsi_core::VResult<()> {
        let batch = self.io.path_read_batch_size();
        let chunk = |pending: usize| match batch {
            Some(batch) => {
                let siblings = pending.clamp(1, batch.get());
                chunk_size.min((memory_limit / siblings).max(4096))
            }
            None => chunk_size,
        };
        if !files.iter().any(Self::is_path_read) || chunk_size == 0 || memory_limit == 0 {
            return vfsi_sync::backend::helpers::vstream_impl_default(
                self,
                files,
                chunk,
                memory_limit,
                cb,
            );
        }

        let batch_size = batch.unwrap_or(std::num::NonZeroUsize::MIN).get();
        // The adaptive chunk plan can leave fewer requests per wave than
        // the ring has slots. Keep the retained cohort within both limits.
        let cohort_size = batch_size.min(memory_limit.div_ceil(chunk(batch_size)));
        for (cohort, files) in files.chunks(cohort_size).enumerate() {
            let base = cohort * cohort_size;
            let live = self.read_cohort_live_handles(files);
            let mut pinned = PinnedStreamReads {
                backend: self,
                live,
                opened: (0..files.len()).map(|_| None).collect(),
            };
            let mut stopped = false;
            vfsi_sync::backend::helpers::stream_read_chunks_indexed(
                files,
                chunk,
                memory_limit,
                |indices, reads| pinned.read(indices, reads),
                |index, read| {
                    let more = cb(base + index, read.offset, &read.data, read.eof);
                    stopped = !more;
                    more
                },
            )
            .map_err(|error| error.map_index(|index| base + index))?;
            if stopped {
                break;
            }
        }
        Ok(())
    }

    fn vread_all_with_options_impl(
        &mut self,
        files: &[FileOperand],
        options: ReadAllOptions,
    ) -> vfsi_core::EachResult<Vec<u8>> {
        use vfsi_core::{FailureState, IoProgress, OpError};
        if !files.iter().any(Self::is_path_read) {
            return vfsi_sync::backend::helpers::vread_all_with_options_impl_default(
                self, files, options,
            );
        }
        // Retain each path's identity through every chunk; an invalid sibling
        // does not prevent the rest of this bounded cohort from being opened.
        let batch_size = self
            .io
            .path_read_batch_size()
            .unwrap_or(std::num::NonZeroUsize::MIN);
        let mut output = Vec::with_capacity(files.len());
        let mut remaining = options.max_total_bytes();
        for cohort in files.chunks(batch_size.get()) {
            let mut submitted = Vec::with_capacity(cohort.len());
            let mut indices = Vec::with_capacity(cohort.len());
            let mut outcomes: Vec<_> = (0..cohort.len()).map(|_| None).collect();
            for (index, input) in self.pin_read_cohort(cohort).into_iter().enumerate() {
                match input {
                    Ok((file, temporary)) => {
                        submitted.push(file);
                        indices.push((index, temporary));
                    }
                    Err(error) => outcomes[index] = Some(Err(error)),
                }
            }
            let reads = vfsi_sync::backend::helpers::vread_all_owned_impl_default(
                self,
                &submitted,
                options.with_max_total_bytes(remaining),
                batch_size,
            );
            let reads = match reads {
                Ok(reads) => reads,
                Err(error) => vfsi_core::internal::errors::fanout(error, submitted.len())
                    .map(|error| Err(OpError::not_attempted(error)))
                    .collect(),
            };
            // Each successful OPEN keeps exactly one close owner, even when
            // another OPEN or READ failed. The local close removes its owner.
            for ((file, (index, temporary)), result) in submitted.iter().zip(indices).zip(reads) {
                let result = if temporary {
                    match (result, self.close_impl(file)) {
                        (Err(error), _) if error.state() == FailureState::NotAttempted => {
                            Err(OpError::failed(error.into_cause(), None))
                        }
                        (Ok(data), Err(error)) => Err(OpError::failed(
                            error,
                            Some(IoProgress::Read(vfsi_core::api::ReadOutput::owned(
                                0, data, true,
                            ))),
                        )),
                        (result, _) => result,
                    }
                } else {
                    result
                };
                let bytes = match &result {
                    Ok(data) => data.len(),
                    Err(error) => match error.progress() {
                        Some(IoProgress::Read(prefix)) => prefix.bytes_read(),
                        _ => 0,
                    },
                };
                remaining -= bytes;
                outcomes[index] = Some(result);
            }
            output.extend(
                outcomes
                    .into_iter()
                    .map(|slot| slot.expect("every retained input assigned")),
            );
        }
        Ok(output)
    }

    fn vread_impl(&mut self, reads: &[ReadOp]) -> vfsi_core::EachResult<ReadOutput> {
        self.read_results(reads)
    }

    fn vread_into_impl(
        &mut self,
        reads: &[ReadOp],
        buffers: &mut [&mut [u8]],
    ) -> vfsi_core::EachResult<ReadIntoResult> {
        self.read_into_results(reads, buffers)
    }

    fn vwrite_impl(
        &mut self,
        writes: &[WriteOp<&FileOperand, &[u8]>],
    ) -> vfsi_core::EachResult<WriteOutput> {
        self.write_results(writes)
    }

    fn vgetattrs_impl(&mut self, attrs: &mut [VfAttrs]) -> vfsi_core::EachResult<()> {
        Ok(self.getattr_results(attrs, true).collect())
    }

    fn strict_child_attrs_impl(
        &mut self,
        parent: &Path,
        name: &std::ffi::OsStr,
        fields: AttrMask,
    ) -> IoResult<Option<VfAttrs>> {
        let anchor = self.strict_directory_path(parent)?;
        self.directory_entry_attrs(&anchor, &parent.join(name), name, fields)
            .map(Some)
    }

    fn vgetattrs_nofollow_impl(&mut self, attrs: &mut [VfAttrs]) -> vfsi_core::EachResult<()> {
        Ok(self.getattr_results(attrs, false).collect())
    }

    fn vsetattrs_raw_impl(&mut self, attrs: &[VfAttrs]) -> vfsi_core::EachResult<()> {
        Ok(attrs
            .iter()
            .enumerate()
            .map(|(i, a)| {
                self.check_object_owner(&a.file)?;
                self.check_setattr_admission(a.masks)?;
                self.setattr_one(a, i)
                    .map_err(|cause| vfsi_core::OpError::failed(cause, None))
            })
            .collect())
    }

    fn vsetattrs_raw_nofollow_impl(&mut self, attrs: &[VfAttrs]) -> vfsi_core::EachResult<()> {
        Ok(attrs
            .iter()
            .enumerate()
            .map(|(i, a)| {
                self.check_object_owner(&a.file)?;
                self.check_setattr_admission(a.masks)?;
                let mut applying = false;
                (|| {
                    if a.file.is_fd() || matches!(a.file, FileOperand::Object(_)) {
                        applying = true;
                        self.setattr_one(a, i)?;
                        return Ok(());
                    }
                    let p = self.no_follow_path(&self.tcfile_path(&a.file)?)?;
                    if a.file
                        .path()
                        .is_some_and(vfsi_core::path::requires_directory)
                        && !std::fs::symlink_metadata(&p)?.is_dir()
                    {
                        return Err(std::io::Error::from_raw_os_error(libc::ENOTDIR));
                    }
                    if a.masks.intersects(AttrMask::UID | AttrMask::GID)
                        && a.masks.difference(AttrMask::UID | AttrMask::GID).is_empty()
                    {
                        applying = true;
                        Self::chown_path(a, &p, false, i)?;
                        return Ok(());
                    }
                    let md = std::fs::symlink_metadata(&p)?;
                    if md.file_type().is_symlink() {
                        // No portable lchmod/ltruncate: refuse rather than follow.
                        return Err(std::io::Error::from(std::io::ErrorKind::Unsupported));
                    }
                    #[cfg(feature = "test-faults")]
                    self.inject_open_fault(OpenFaultPoint::AfterNoFollowSetattrTypeCheck {
                        index: i,
                    })?;
                    applying = true;
                    self.setattr_path(a, i, &p, false)?;
                    Ok(())
                })()
                .map_err(|cause: std::io::Error| {
                    if !applying && cause.kind() == std::io::ErrorKind::Unsupported {
                        vfsi_core::OpError::not_attempted(cause)
                    } else {
                        vfsi_core::OpError::failed(cause, None)
                    }
                })
            })
            .collect())
    }

    fn listdir_impl(
        &mut self,
        dir: &Path,
        masks: AttrMask,
        max_count: usize,
        recursive: bool,
    ) -> IoResult<Vec<VfAttrs>> {
        let mut out = Vec::new();
        self.listdir_rec(dir, masks, max_count, recursive, &mut out)?;
        Ok(out)
    }

    fn listdir_page_impl(
        &mut self,
        dir: &Path,
        masks: AttrMask,
        cursor: Option<DirPageCursor>,
        page_size: usize,
        _max_entries: usize,
        follow_symlinks: bool,
    ) -> IoResult<(Vec<VfAttrs>, Option<DirPageCursor>)> {
        self.read_directory_page(dir, masks, cursor, page_size, follow_symlinks.into())
    }

    fn vlistdir_pages_with_policy_impl(
        &mut self,
        dirs: &[&Path],
        masks: AttrMask,
        cursors: Vec<Option<DirPageCursor>>,
        page_size: usize,
        _max_entries: usize,
        symlinks: vfsi_sync::backend::DirectorySymlinkPolicy,
    ) -> vfsi_core::EachResult<BackendDirectoryPage> {
        vfsi_sync::backend::helpers::collect_directory_pages(
            dirs,
            cursors,
            page_size,
            |dir, cursor| self.read_directory_page(dir, masks, cursor, page_size, symlinks),
        )
    }

    fn listdir_budgeted_impl(
        &mut self,
        dir: &Path,
        masks: AttrMask,
        budget: &mut vfsi_core::internal::TraversalBudget,
        budget_operation: Option<&'static str>,
    ) -> IoResult<Vec<VfAttrs>> {
        vfsi_sync::backend::helpers::collect_streamed_directory_entries(
            self,
            dir,
            masks,
            budget,
            budget_operation,
        )
    }

    fn visit_dir_impl(
        &mut self,
        dir: &Path,
        masks: AttrMask,
        max_entries: usize,
        cb: &mut dyn FnMut(&VfAttrs) -> bool,
    ) -> IoResult<()> {
        self.visit_listing_directory(dir, masks, max_entries, false, cb)
    }

    fn vrename_impl(&mut self, pairs: &[(FileOperand, FileOperand)]) -> vfsi_core::EachResult<()> {
        self.vrename_with_options_impl(pairs, vfsi_core::api::RenameMode::Replace)
    }

    fn vrename_with_options_impl(
        &mut self,
        pairs: &[(FileOperand, FileOperand)],
        options: vfsi_core::api::RenameMode,
    ) -> vfsi_core::EachResult<()> {
        use vfsi_core::OpError;
        #[cfg(not(target_os = "linux"))]
        if options != vfsi_core::api::RenameMode::Replace && !pairs.is_empty() {
            return Err(std::io::Error::from(std::io::ErrorKind::Unsupported));
        }
        Ok(pairs
            .iter()
            .enumerate()
            .map(|(index, (src, dst))| {
                let paths = (|| {
                    vfsi_core::path::validate_entry_operand(src)?;
                    vfsi_core::path::validate_entry_operand(dst)?;
                    let source_path = self.vf_path(src)?;
                    let destination_path = self.vf_path(dst)?;
                    let mut source = self.no_follow_path(&self.root.join(&source_path))?;
                    let mut destination =
                        self.no_follow_path(&self.root.join(&destination_path))?;
                    // Keep directory intent until the kernel executes the rename.
                    if src
                        .path()
                        .is_some_and(|path| path_bytes(path).ends_with(b"/"))
                    {
                        source.path.as_mut_os_string().push("/");
                    }
                    if dst
                        .path()
                        .is_some_and(|path| path_bytes(path).ends_with(b"/"))
                    {
                        destination.path.as_mut_os_string().push("/");
                    }
                    Ok((source_path, destination_path, source, destination))
                })()
                .map_err(OpError::not_attempted)?;
                let (source_path, destination_path, source, destination) = paths;
                if options == vfsi_core::api::RenameMode::Replace {
                    return std::fs::rename(source, destination)
                        .map_err(|error| OpError::failed(error, None));
                }
                #[cfg(target_os = "linux")]
                {
                    let source_name = cstring_from_bytes(path_bytes(&source)).ok_or_else(|| {
                        OpError::not_attempted(std::io::Error::from(
                            std::io::ErrorKind::InvalidInput,
                        ))
                    })?;
                    let destination_name = cstring_from_bytes(path_bytes(&destination))
                        .ok_or_else(|| {
                            OpError::not_attempted(std::io::Error::from(
                                std::io::ErrorKind::InvalidInput,
                            ))
                        })?;
                    (|| {
                        let flags = match options {
                            vfsi_core::api::RenameMode::NoReplace => libc::RENAME_NOREPLACE,
                            vfsi_core::api::RenameMode::Exchange => libc::RENAME_EXCHANGE,
                            vfsi_core::api::RenameMode::Replace => unreachable!(),
                            _ => return Err(std::io::ErrorKind::Unsupported.into()),
                        };
                        // SAFETY: both NUL-terminated path buffers and their directory anchors
                        // stay live; flags are supported renameat2 constants.
                        let result = unsafe {
                            libc::syscall(
                                libc::SYS_renameat2,
                                libc::AT_FDCWD,
                                source_name.as_ptr(),
                                libc::AT_FDCWD,
                                destination_name.as_ptr(),
                                flags,
                            )
                        };
                        if result < 0 {
                            let error = std::io::Error::last_os_error();
                            let source_is_directory = std::fs::symlink_metadata(&source)
                                .map(|metadata| metadata.is_dir())
                                .unwrap_or(false);
                            let destination_is_directory = std::fs::symlink_metadata(&destination)
                                .map(|metadata| metadata.is_dir())
                                .unwrap_or(false);
                            return Err(rename_error(
                                error,
                                index,
                                source_is_directory,
                                options == vfsi_core::api::RenameMode::Exchange
                                    && destination_is_directory,
                                &source_path,
                                &destination_path,
                            ));
                        }
                        Ok(())
                    })()
                    .map_err(|cause| OpError::failed(cause, None))
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let _ = (index, source_path, destination_path);
                    unreachable!("unsupported atomic policy rejected before dispatch")
                }
            })
            .collect())
    }

    fn vopen_dirs_impl(&mut self, paths: &[&Path]) -> vfsi_core::EachResult<VfDir> {
        Ok(paths
            .iter()
            .map(|path| {
                self.open_removal_dir(path)
                    .map_err(|err| vfsi_core::OpError::failed(err, None))
            })
            .collect())
    }

    fn close_dir_impl(&mut self, dir: &VfDir) -> IoResult<()> {
        let fd = self.removal_fd(dir)?;
        self.open_dirs.remove(&fd);
        Ok(())
    }

    fn remove_dir_contents_handles_with_options_impl(
        &mut self,
        dirs: &[&VfDir],
        options: RemoveOptions,
    ) -> vfsi_core::EachResult<()> {
        if dirs.is_empty() {
            return Ok(Vec::new());
        }
        let workers = removal::workers(options)?;
        Ok(dirs
            .iter()
            .map(|dir| {
                let fd = self
                    .removal_fd(dir)
                    .map_err(vfsi_core::OpError::not_attempted)?;
                let directory = &self.open_dirs[&fd];
                self.check_removal_dir(directory)
                    .map_err(vfsi_core::OpError::not_attempted)?;
                removal::empty(directory, workers)
                    .map_err(|err| vfsi_core::OpError::failed(err, None))
            })
            .collect())
    }

    fn remove_paths_with_options_impl(
        &mut self,
        paths: &[&Path],
        mode: vfsi_core::api::RemoveMode,
        options: vfsi_core::RemoveOptions,
    ) -> vfsi_core::EachResult<()> {
        use vfsi_core::api::RemoveMode;
        if matches!(mode, RemoveMode::File | RemoveMode::Directory) && options == Default::default()
        {
            // Let unlink/rmdir enforce the type at the actual mutation.
            let files: Vec<_> = paths
                .iter()
                .map(|path| FileOperand::from_os_path(path))
                .collect();
            return self.remove_entries(&files, Some(mode == RemoveMode::Directory));
        }
        if !paths.is_empty()
            && matches!(
                mode,
                RemoveMode::Tree | RemoveMode::Contents | RemoveMode::EntryOrTree
            )
        {
            let workers = removal::workers(options)?;
            return vfsi_sync::backend::helpers::remove_paths_using(
                self,
                paths,
                mode,
                RemoveOptions::default(),
                |backend, path, keep| backend.remove_local_tree(path, keep, workers),
            );
        }
        vfsi_sync::backend::helpers::remove_paths_with_options_impl_default(
            self, paths, mode, options,
        )
    }

    fn vremove_impl(&mut self, files: &[FileOperand]) -> vfsi_core::EachResult<()> {
        self.remove_entries(files, None)
    }

    fn ensure_dir_impl(&mut self, dir: &Path, mode: u32) -> IoResult<()> {
        if self.root_dir.is_some() {
            return vfsi_sync::backend::helpers::ensure_dir_impl_default(self, dir, mode);
        }
        // The rooted helper prefixes "/" and skips parent components.
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(mode)
            .create(self.resolve(dir))
    }

    fn vmkdir_impl(&mut self, dirs: &[VfAttrs]) -> vfsi_core::EachResult<()> {
        use vfsi_core::OpError;
        Ok(dirs
            .iter()
            .enumerate()
            .map(|(index, attrs)| {
                if attrs.file.path().is_some_and(vfsi_core::path::terminal_dot) {
                    return Err(OpError::not_attempted(
                        std::io::ErrorKind::InvalidInput.into(),
                    ));
                }
                let path = self
                    .vf_path(&attrs.file)
                    .and_then(|path| self.no_follow_path(&self.root.join(path)))
                    .map_err(OpError::not_attempted)?;
                let mode = if attrs.masks.contains(AttrMask::MODE) {
                    attrs.mode & 0o7777
                } else {
                    0o777
                };
                std::fs::DirBuilder::new()
                    .mode(mode)
                    .create(&path)
                    .map_err(|error| OpError::failed(error, None))?;
                if attrs.masks.contains(AttrMask::MODE) {
                    #[cfg(feature = "test-faults")]
                    self.inject_open_fault(OpenFaultPoint::BeforeSetPermissions { index })
                        .map_err(|error| OpError::failed(error, None))?;
                    Self::set_permissions_no_follow(&path, attrs.mode, true, index)
                        .map_err(|error| OpError::failed(error, None))?;
                }
                Ok(())
            })
            .collect())
    }

    fn vsymlink_impl(
        &mut self,
        oldpaths: &[&Path],
        newpaths: &[&Path],
    ) -> vfsi_core::EachResult<()> {
        if oldpaths.len() != newpaths.len() {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        Ok(oldpaths
            .iter()
            .zip(newpaths)
            .map(|(old, new)| {
                if vfsi_core::path::requires_directory(new) {
                    return Err(vfsi_core::OpError::not_attempted(
                        std::io::Error::from_raw_os_error(libc::ENOTDIR),
                    ));
                }
                let new = self
                    .no_follow_path(&self.resolve(new))
                    .map_err(vfsi_core::OpError::not_attempted)?;
                symlink(old, new).map_err(|error| vfsi_core::OpError::failed(error, None))
            })
            .collect())
    }

    fn vreadlink_impl(&mut self, paths: &[&Path]) -> vfsi_core::EachResult<Vec<u8>> {
        Ok(paths
            .iter()
            .map(|path| {
                if vfsi_core::path::requires_directory(path) {
                    return Err(vfsi_core::OpError::not_attempted(
                        std::io::Error::from_raw_os_error(libc::ENOTDIR),
                    ));
                }
                let path = self
                    .no_follow_path(&self.resolve(path))
                    .map_err(vfsi_core::OpError::not_attempted)?;
                std::fs::read_link(path)
                    .map(|target| path_bytes(&target).to_vec())
                    .map_err(|error| vfsi_core::OpError::failed(error, None))
            })
            .collect())
    }

    fn vhardlink_impl(
        &mut self,
        oldpaths: &[&Path],
        newpaths: &[&Path],
    ) -> vfsi_core::EachResult<()> {
        if oldpaths.len() != newpaths.len() {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        }
        Ok(oldpaths
            .iter()
            .zip(newpaths)
            .map(|(old, new)| {
                if vfsi_core::path::requires_directory(new)
                    || vfsi_core::path::requires_directory(old)
                {
                    return Err(vfsi_core::OpError::not_attempted(
                        std::io::Error::from_raw_os_error(libc::ENOTDIR),
                    ));
                }
                let new = self
                    .no_follow_path(&self.resolve(new))
                    .map_err(vfsi_core::OpError::not_attempted)?;
                let old = self
                    .no_follow_path(&self.resolve(old))
                    .map_err(vfsi_core::OpError::not_attempted)?;
                std::fs::hard_link(old, new)
                    .map_err(|error| vfsi_core::OpError::failed(error, None))
            })
            .collect())
    }

    fn vcopy_data_impl(&mut self, pairs: &[ExtentPair]) -> vfsi_core::EachResult<()> {
        self.copy_data_with_counts(pairs).map(|results| {
            results
                .into_iter()
                .map(|result| result.map(|_| ()))
                .collect()
        })
    }

    fn vcopy_impl(
        &mut self,
        pairs: &[ExtentPair],
        options: CopyOptions,
    ) -> vfsi_core::EachResult<()> {
        if options.follow_source_symlinks() {
            return self.vcopy_data_impl(pairs);
        }
        let mut outcomes = Vec::with_capacity(pairs.len());
        for pair in pairs {
            let result = (|| {
                vfsi_core::internal::validate_copy_paths(pair)?;
                let from_io = |cause| vfsi_core::OpError::failed(cause, None);
                let source = self
                    .no_follow_path(&self.resolve(&pair.src_path))
                    .map_err(from_io)?;
                let metadata = std::fs::symlink_metadata(&source).map_err(from_io)?;
                #[cfg(feature = "test-faults")]
                self.inject_open_fault(OpenFaultPoint::AfterCopySourceAttrs {
                    index: outcomes.len(),
                })
                .map_err(from_io)?;
                if metadata.file_type().is_symlink() {
                    let target = std::fs::read_link(&source).map_err(from_io)?;
                    let destination = self
                        .no_follow_path(&self.resolve(&pair.dst_path))
                        .map_err(from_io)?;
                    symlink(&target, destination).map_err(from_io)
                } else {
                    // Keep the observed parent and refuse a replacement
                    // final symlink when opening the source.
                    self.copy_extent_from(&source, pair).map(|_| ())
                }
            })();
            outcomes.push(result);
        }
        Ok(outcomes)
    }

    fn copy_tree_impl(
        &mut self,
        src_dir: &Path,
        dst: &Path,
        symlinks: bool,
        _use_server_side_copy: bool,
    ) -> IoResult<()> {
        vfsi_sync::backend::helpers::copy_tree_batches_with(
            self,
            src_dir,
            dst,
            symlinks,
            AttrMask::MODE | AttrMask::SIZE | AttrMask::FILEID,
            |backend, pairs| {
                vfsi_core::internal::collect_vec_result(backend.vcopy_data_impl(pairs), pairs.len())
                    .map_err(vfsi_core::IndexedError::into_cause)
                    .map(|_| ())
            },
            |error| error,
        )
    }
    fn remove_tree_preflight(&self, path: &Path) -> IoResult<()> {
        if self.abs_path(path).as_os_str().is_empty()
            || path == Path::new("/")
            || vfsi_core::path::terminal_dot(path)
        {
            Err(std::io::Error::from_raw_os_error(libc::EBUSY))
        } else {
            Ok(())
        }
    }

    fn before_remove_type(&mut self, _index: usize) -> IoResult<()> {
        #[cfg(feature = "test-faults")]
        self.inject_open_fault(OpenFaultPoint::BeforeRemoveType { index: _index })?;
        Ok(())
    }

    fn vwrite_adb_impl(&mut self, patterns: &[Adb]) -> IoResult<Vec<usize>> {
        if !patterns.is_empty() {
            self.io.check_write_admission()?;
        }
        let mut counts = Vec::with_capacity(patterns.len());
        for p in patterns {
            let mut layout = vfsi_core::internal::adb_layout(p)?;
            let last = layout.next_back();
            if let Some((_, number, pattern)) = last {
                // The layout already checked unsigned arithmetic. The final
                // nonempty fields also bound every earlier signed file offset.
                let fields = [(number, 8), (pattern, p.adb_pattern_data.len() as u64)];
                if fields.into_iter().any(|(offset, len)| {
                    len != 0 && offset.is_some_and(|offset| i64::try_from(offset + len).is_err())
                }) {
                    return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
                }
            }
            let path = self.real_path(self.resolve(&p.path))?;
            let mut options = OpenOptions::new();
            options.write(true).create(true).truncate(false);
            Self::set_positioned_write_flags(&path, &mut options);
            let file = options.open(&path)?;
            let mut written = 0usize;
            for (block_number, number_offset, pattern_offset) in layout.chain(last) {
                if let Some(offset) = number_offset {
                    let adbn = block_number.to_be_bytes();
                    file.write_all_at(&adbn, offset)?;
                }
                if let Some(offset) = pattern_offset
                    && !p.adb_pattern_data.is_empty()
                {
                    file.write_all_at(&p.adb_pattern_data, offset)?;
                }
                written += 1;
            }
            Self::close_file(file)?;
            counts.push(written);
        }
        Ok(counts)
    }
}

#[cfg(test)]
#[allow(clippy::undocumented_unsafe_blocks, unsafe_op_in_unsafe_fn)]
mod contract_tests;

#[cfg(target_os = "linux")]
fn local_filesystem_stats(fd: std::os::fd::RawFd, _index: usize) -> IoResult<FilesystemStats> {
    // SAFETY: this libc output structure contains C integer fields and is valid when
    // zero-initialized.
    let mut raw: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: fd is borrowed from a live File and raw provides writable statvfs output
    // storage.
    if unsafe { libc::fstatvfs(fd, &mut raw) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let bytes = |blocks: u64| {
        blocks
            .checked_mul(raw.f_frsize)
            .map(Some)
            .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EOVERFLOW))
    };
    let conf = |name| -> IoResult<Option<u64>> {
        // SAFETY: libc supplies the calling thread's live errno cell; no reference
        // escapes this operation.
        unsafe {
            *libc::__errno_location() = 0;
        }
        // SAFETY: fd is borrowed from a live File and name is a supported _PC_*
        // selector.
        let value = unsafe { libc::fpathconf(fd, name) };
        if value >= 0 {
            return Ok(Some(value as u64));
        }
        // SAFETY: libc supplies the calling thread's live errno cell; no reference
        // escapes this operation.
        let errno = unsafe { *libc::__errno_location() };
        if errno == 0 || errno == libc::EINVAL {
            Ok(None)
        } else {
            Err(std::io::Error::from_raw_os_error(errno))
        }
    };
    Ok(FilesystemStats::default()
        .with_total_bytes(bytes(raw.f_blocks)?)
        .with_free_bytes(bytes(raw.f_bfree)?)
        .with_available_bytes(bytes(raw.f_bavail)?)
        .with_total_files(Some(raw.f_files))
        .with_free_files(Some(raw.f_ffree))
        .with_available_files(Some(raw.f_favail))
        .with_block_size(Some(raw.f_bsize))
        .with_fragment_size(Some(raw.f_frsize))
        .with_max_name_len(conf(libc::_PC_NAME_MAX)?)
        .with_max_path_len(conf(libc::_PC_PATH_MAX)?)
        .with_max_links(conf(libc::_PC_LINK_MAX)?)
        .with_file_size_bits(
            conf(libc::_PC_FILESIZEBITS)?
                .map(|value| {
                    u32::try_from(value)
                        .map_err(|_| std::io::Error::from_raw_os_error(libc::EOVERFLOW))
                })
                .transpose()?,
        )
        .with_read_only(Some(raw.f_flag & libc::ST_RDONLY != 0))
        .with_no_set_id(Some(raw.f_flag & libc::ST_NOSUID != 0)))
}
