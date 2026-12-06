use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::ptr::NonNull;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use crate::locking::{ClientIdentity, Grant, Range, Recovery, StateKey, replace_range};
use nfsv41_sys::*;

const EXCLUSIVE_VERIFIER: &std::ffi::CStr = c"user.vnfs_test_server.exclusive_create";
const MAX_HANDLES: usize = 8192;
const TRIM_AT: usize = MAX_HANDLES * 3 / 4;
const TRIM_TO: usize = MAX_HANDLES / 2;
pub const FD_BUDGET: libc::rlim_t = (2 * MAX_HANDLES + 512) as libc::rlim_t;

pub type Handle = u64;
pub const ROOT: Handle = 1;
const ID_SIZE: usize = 28;
pub const WIRE_HANDLE_SIZE: usize = 2 * ID_SIZE;
pub type WireHandle = [u8; WIRE_HANDLE_SIZE];
type FileIdentity = [u8; ID_SIZE];

struct Node {
    file: File,
    parent: Handle,
    identity: FileIdentity,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DirectoryHandles {
    Omit,
    Recoverable,
    Pin,
}

pub struct OpenFile {
    client: u64,
    owner: Box<[u8]>,
    handle: Handle,
    pub sequence: u32,
    shares: u16,
    pub read: Option<Arc<File>>,
    pub write: Option<Arc<File>>,
}

struct LockState {
    client: u64,
    handle: Handle,
    open: StateKey,
    owner: Vec<u8>,
    sequence: u32,
    ranges: Vec<Range>,
}

pub struct Conflict<'a> {
    pub client: u64,
    pub owner: &'a [u8],
    pub range: Range,
}

#[derive(Clone, Copy)]
pub struct Share {
    pub access: u32,
    pub deny: u32,
}

impl Share {
    fn bit(self) -> u16 {
        1 << (self.access * 4 + self.deny)
    }

    fn combined(bits: u16) -> Self {
        let mut share = Self { access: 0, deny: 0 };
        for bit in 4..16 {
            if bits & (1 << bit) != 0 {
                share.access |= bit / 4;
                share.deny |= bit % 4;
            }
        }
        share
    }
}

pub struct DirectoryStream(NonNull<libc::DIR>);

impl DirectoryStream {
    pub fn open(directory: &File, offset: libc::off_t) -> io::Result<Self> {
        // SAFETY: directory remains live. The new fd has its own file position.
        let file = owned(unsafe {
            libc::openat(
                directory.as_raw_fd(),
                c".".as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        })?;
        // SAFETY: Both calls use a live owned descriptor. On success fdopendir
        // takes ownership of that descriptor.
        unsafe {
            if offset != 0 && libc::lseek(file.as_raw_fd(), offset, libc::SEEK_SET) == -1 {
                return Err(io::Error::last_os_error());
            }
            let stream = NonNull::new(libc::fdopendir(file.as_raw_fd()))
                .ok_or_else(io::Error::last_os_error)?;
            let _ = file.into_raw_fd();
            Ok(Self(stream))
        }
    }

    pub fn next(&mut self) -> io::Result<Option<(u64, &[u8])>> {
        // SAFETY: We own the stream. readdir supplies a terminated name valid
        // until the next call, so the returned borrow is tied to &mut self.
        unsafe {
            loop {
                let errno = libc::__errno_location();
                *errno = 0;
                let Some(entry) = libc::readdir(self.0.as_ptr()).as_ref() else {
                    return if *errno == 0 {
                        Ok(None)
                    } else {
                        Err(io::Error::last_os_error())
                    };
                };
                let name = std::ffi::CStr::from_ptr(entry.d_name.as_ptr()).to_bytes();
                if name == b"." || name == b".." {
                    continue;
                }
                let offset = u64::try_from(entry.d_off).map_err(io::Error::other)?;
                return Ok(Some((offset, name)));
            }
        }
    }
}

impl Drop for DirectoryStream {
    fn drop(&mut self) {
        // SAFETY: This is the unique owner of the directory stream.
        unsafe { libc::closedir(self.0.as_ptr()) };
    }
}

pub struct Export {
    nodes: HashMap<Handle, Node>,
    next_handle: Handle,
    identities: HashMap<(u64, u64), Handle>,
    opens: HashMap<StateKey, OpenFile>,
    locks: HashMap<StateKey, LockState>,
    clients: HashMap<u64, ClientIdentity>,
    completed: HashSet<u64>,
    recovery: Option<Recovery>,
    pub writable: bool,
    pub write_verifier: [u8; 8],
    open_counter: u32,
}

impl Export {
    pub fn open(path: &Path, writable: bool) -> io::Result<Self> {
        let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: path is terminated. On success open returns a new owned
        // directory descriptor. The final component cannot be a symlink.
        let root = owned(unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        })?;
        let metadata = root.metadata()?;
        let mut write_verifier = [0; 8];
        File::open("/dev/urandom")?.read_exact(&mut write_verifier)?;
        let identity = file_identity(&metadata, write_verifier);
        Ok(Self {
            nodes: HashMap::from([(
                ROOT,
                Node {
                    file: root,
                    parent: ROOT,
                    identity,
                },
            )]),
            next_handle: ROOT + 1,
            identities: HashMap::from([((metadata.dev(), metadata.ino()), ROOT)]),
            opens: HashMap::new(),
            locks: HashMap::new(),
            clients: HashMap::new(),
            completed: HashSet::new(),
            recovery: None,
            writable,
            write_verifier,
            open_counter: 0,
        })
    }

    pub fn enable_recovery(&mut self, path: &Path, grace: Duration) -> io::Result<()> {
        let root = self.wire_handle(ROOT)?;
        if root[root.len() - 4..] == [0xff; 4] {
            return Err(io::Error::other(
                "recovery requires export file birth times",
            ));
        }
        self.recovery = Some(Recovery::open(path, &root, grace)?);
        Ok(())
    }

    pub fn remember_client(&mut self, client: u64, identity: ClientIdentity) {
        if self.recovery.is_some() {
            self.clients.insert(client, identity);
        }
    }

    pub fn forget_client(&mut self, client: u64) {
        self.clients.remove(&client);
        self.completed.remove(&client);
    }

    pub fn grace_expired(&self) -> bool {
        self.recovery.as_ref().is_some_and(Recovery::grace_expired)
    }

    pub fn end_grace_if_due(&mut self) -> bool {
        if let Some(recovery) = &mut self.recovery
            && recovery.grace_expired()
        {
            recovery.end_grace();
            true
        } else {
            false
        }
    }

    pub fn check_grace(&self, reclaim: bool) -> Result<(), nfsstat4> {
        let grace = self.recovery.as_ref().is_some_and(Recovery::in_grace);
        match (reclaim, grace) {
            (true, false) => Err(nfsstat4_NFS4ERR_NO_GRACE),
            (false, true) => Err(nfsstat4_NFS4ERR_GRACE),
            _ => Ok(()),
        }
    }

    pub fn check_locking(&self, client: u64, reclaim: bool) -> Result<(), nfsstat4> {
        self.check_grace(reclaim)?;
        match (reclaim, self.completed.contains(&client)) {
            (true, true) => Err(nfsstat4_NFS4ERR_NO_GRACE),
            (false, false) => Err(nfsstat4_NFS4ERR_GRACE),
            _ => Ok(()),
        }
    }

    pub fn sequence_flags(&self, client: u64) -> u32 {
        if !self.completed.contains(&client)
            && let Some(identity) = self.clients.get(&client)
            && let Some(recovery) = &self.recovery
            && recovery.awaiting_completion.contains(identity)
        {
            SEQ4_STATUS_RESTART_RECLAIM_NEEDED
        } else {
            0
        }
    }

    pub fn confirm_client(&mut self, client: u64, retired: &[u64]) -> bool {
        self.expire_clients(retired);
        if let Some(recovery) = &mut self.recovery
            && let Some(identity) = self.clients.get(&client)
        {
            recovery.awaiting_completion.retain(|prior| {
                prior.owner != identity.owner || prior.verifier == identity.verifier
            });
            let count = recovery.previous.len();
            recovery.previous.retain(|grant| {
                grant.client.owner != identity.owner || grant.client.verifier == identity.verifier
            });
            return count != recovery.previous.len() || !retired.is_empty();
        }
        !retired.is_empty()
    }

    pub fn finish_reclaim(&mut self, client: u64, one_fs: bool) -> Result<(), nfsstat4> {
        // A single-filesystem completion applies to filesystem migration.
        if one_fs {
            return Ok(());
        }
        if !self.completed.insert(client) {
            return Err(nfsstat4_NFS4ERR_COMPLETE_ALREADY);
        }
        if let Some(recovery) = &mut self.recovery
            && let Some(identity) = self.clients.get(&client)
        {
            recovery.awaiting_completion.remove(identity);
            recovery.previous.retain(|grant| grant.client != *identity);
        }
        Ok(())
    }

    pub fn save_recovery(&mut self) -> io::Result<()> {
        if self.recovery.is_none() {
            return Ok(());
        }
        let mut grants = Vec::new();
        for (key, open) in &self.opens {
            let Some(client) = self.clients.get(&open.client) else {
                continue;
            };
            let file = self.wire_handle(open.handle)?;
            if file[file.len() - 4..] == [0xff; 4] {
                continue;
            }
            let locks = self
                .locks
                .values()
                .filter(|lock| lock.open == *key)
                .flat_map(|lock| lock.ranges.iter().map(|range| (lock.owner.clone(), *range)))
                .collect();
            grants.push(Grant {
                client: client.clone(),
                file: file.to_vec(),
                owner: open.owner.to_vec(),
                share: open.shares,
                locks,
            });
        }
        self.recovery.as_mut().unwrap().save(grants)
    }

    pub fn reclaim_share(
        &mut self,
        client: u64,
        handle: Handle,
        owner: &[u8],
        share: Share,
    ) -> Result<u16, nfsstat4> {
        let file = self
            .wire_handle(handle)
            .map_err(|_| nfsstat4_NFS4ERR_STALE)?;
        let identity = self
            .clients
            .get(&client)
            .ok_or(nfsstat4_NFS4ERR_RECLAIM_BAD)?;
        let recovery = self.recovery.as_mut().ok_or(nfsstat4_NFS4ERR_NO_GRACE)?;
        let grant = recovery
            .previous
            .iter_mut()
            .find(|grant| {
                let previous = Share::combined(grant.share);
                grant.client == *identity
                    && grant.file == file
                    && grant.owner == owner
                    && (previous.access, previous.deny) == (share.access, share.deny)
            })
            .ok_or(nfsstat4_NFS4ERR_RECLAIM_BAD)?;
        Ok(std::mem::take(&mut grant.share))
    }

    fn node(&self, handle: Handle) -> io::Result<&Node> {
        self.nodes
            .get(&handle)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ESTALE))
    }

    pub fn file(&self, handle: Handle) -> io::Result<&File> {
        Ok(&self.node(handle)?.file)
    }

    pub fn parent(&self, handle: Handle) -> io::Result<Handle> {
        Ok(self.node(handle)?.parent)
    }

    pub fn directory(&self, handle: Handle) -> io::Result<&File> {
        let file = self.file(handle)?;
        let kind = file.metadata()?.file_type();
        if kind.is_dir() {
            Ok(file)
        } else if kind.is_symlink() {
            Err(io::Error::from_raw_os_error(libc::ELOOP))
        } else {
            Err(io::Error::from_raw_os_error(libc::ENOTDIR))
        }
    }

    pub fn lookup(&mut self, parent: Handle, name: &[u8]) -> io::Result<Handle> {
        let name = component(name)?;
        let file = open_component(self.directory(parent)?, &name)?;
        self.register_file(parent, file)
    }

    fn register_file(&mut self, parent: Handle, file: File) -> io::Result<Handle> {
        let metadata = file.metadata()?;
        let identity = file_identity(&metadata, self.write_verifier);
        if identity[..8] != self.nodes[&ROOT].identity[..8] {
            return Err(io::Error::from_raw_os_error(libc::EXDEV));
        }
        let key = (metadata.dev(), metadata.ino());
        if let Some(handle) = self.identities.get(&key) {
            return Ok(*handle);
        }
        self.ensure_handle_capacity()?;
        let handle = self.next_handle;
        self.next_handle += 1;
        self.nodes.insert(
            handle,
            Node {
                file,
                parent,
                identity,
            },
        );
        self.identities.insert(key, handle);
        Ok(handle)
    }

    pub fn wire_handle(&self, handle: Handle) -> io::Result<WireHandle> {
        Ok(self.encode_handle(&self.node(handle)?.identity))
    }

    fn encode_handle(&self, identity: &FileIdentity) -> WireHandle {
        let mut wire = [0; WIRE_HANDLE_SIZE];
        wire[..ID_SIZE].copy_from_slice(&self.nodes[&ROOT].identity);
        wire[ID_SIZE..].copy_from_slice(identity);
        wire
    }

    pub fn directory_entry(
        &mut self,
        parent: Handle,
        name: &[u8],
        handles: DirectoryHandles,
    ) -> io::Result<(Metadata, WireHandle)> {
        let file = open_component(self.directory(parent)?, &component(name)?)?;
        let metadata = file.metadata()?;
        let identity = file_identity(&metadata, self.write_verifier);
        if identity[..8] != self.nodes[&ROOT].identity[..8] {
            return Err(io::Error::from_raw_os_error(libc::EXDEV));
        }
        let wire = self.encode_handle(&identity);
        // Durable wire handles can be resolved later without pinning every
        // entry when one READDIR page reaches the cache trim threshold.
        if handles == DirectoryHandles::Pin
            || (handles == DirectoryHandles::Recoverable
                && (self.nodes.len() < TRIM_AT || identity[24..] == [0xff; 4]))
        {
            self.register_file(parent, file)?;
        }
        Ok((metadata, wire))
    }

    pub fn can_scan_directory(&self, mut directory: Handle) -> bool {
        loop {
            let Ok(node) = self.node(directory) else {
                return false;
            };
            if !allows_access(&node.file, libc::R_OK | libc::X_OK).unwrap_or(false) {
                return false;
            }
            if directory == ROOT {
                return true;
            }
            directory = node.parent;
        }
    }

    pub fn cached_handle(&self, wire: &WireHandle) -> io::Result<Option<Handle>> {
        let (root, object) = wire.split_at(ID_SIZE);
        if root != self.nodes[&ROOT].identity || root[..8] != object[..8] {
            return Err(io::Error::from_raw_os_error(libc::ESTALE));
        }
        let device = u64::from_be_bytes(object[..8].try_into().unwrap());
        let inode = u64::from_be_bytes(object[8..16].try_into().unwrap());
        match self.identities.get(&(device, inode)).copied() {
            Some(handle) if self.nodes[&handle].identity == object => Ok(Some(handle)),
            Some(_) => Err(io::Error::from_raw_os_error(libc::ESTALE)),
            None if object[24..] == [0xff; 4] => Err(io::Error::from_raw_os_error(libc::ESTALE)),
            None => Ok(None),
        }
    }

    pub fn resolve_handle(&mut self, wire: WireHandle) -> io::Result<Handle> {
        if let Some(handle) = self.cached_handle(&wire)? {
            return Ok(handle);
        }
        let object = &wire[ID_SIZE..];
        let device = u64::from_be_bytes(object[..8].try_into().unwrap());
        let inode = u64::from_be_bytes(object[8..16].try_into().unwrap());
        // A cold handle resolves to the exact object under the pinned export.
        // The birth time prevents aliasing a reused inode.
        self.find_handle(device, inode, object)
    }

    /// Run only when no compound holds handles into this export. Ancestors of
    /// cached objects and live OPEN state retain their original handle IDs.
    pub fn trim_handle_cache(&mut self) {
        if self.nodes.len() < TRIM_AT {
            return;
        }
        let mut pinned = HashSet::from([ROOT]);
        pinned.extend(self.nodes.values().map(|node| node.parent));
        pinned.extend(self.opens.values().map(|state| state.handle));
        let mut scannable = HashMap::new();
        let mut to_remove: Vec<_> = self
            .nodes
            .iter()
            .filter(|(handle, node)| {
                !pinned.contains(handle)
                    && node.identity[24..] != [0xff; 4]
                    && *scannable
                        .entry(node.parent)
                        .or_insert_with(|| self.can_scan_directory(node.parent))
            })
            .map(|(&handle, _)| handle)
            .collect();
        to_remove.sort_unstable();
        for handle in to_remove.into_iter().take(self.nodes.len() - TRIM_TO) {
            let node = self.nodes.remove(&handle).unwrap();
            let device = u64::from_be_bytes(node.identity[..8].try_into().unwrap());
            let inode = u64::from_be_bytes(node.identity[8..16].try_into().unwrap());
            self.identities.remove(&(device, inode));
        }
    }

    fn find_handle(&mut self, device: u64, inode: u64, identity: &[u8]) -> io::Result<Handle> {
        let root = self.directory(ROOT)?.try_clone()?;
        let root_metadata = root.metadata()?;
        let mut visited = HashSet::from([root_metadata.ino()]);
        let mut path = vec![(DirectoryStream::open(&root, 0)?, root)];
        while let Some((entries, directory)) = path.last_mut() {
            let Some((_, name)) = entries.next()? else {
                path.pop();
                continue;
            };
            let name = component(name)?;
            let file = match open_component(directory, &name) {
                Ok(file) => file,
                Err(error) if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::EACCES)) => {
                    continue;
                }
                Err(error) => return Err(error),
            };
            let metadata = file.metadata()?;
            if metadata.dev() != device {
                continue;
            }
            if metadata.ino() == inode && file_identity(&metadata, self.write_verifier) == identity
            {
                let mut parent = ROOT;
                for (_, directory) in path.into_iter().skip(1) {
                    parent = self.register_file(parent, directory)?;
                }
                return self.register_file(parent, file);
            }
            if metadata.is_dir() && visited.insert(metadata.ino()) {
                match DirectoryStream::open(&file, 0) {
                    Ok(entries) => path.push((entries, file)),
                    Err(error) if error.raw_os_error() == Some(libc::EACCES) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        Err(io::Error::from_raw_os_error(libc::ESTALE))
    }

    pub fn create_file(
        &mut self,
        parent: Handle,
        name: &[u8],
        mode: u32,
        size: Option<u64>,
    ) -> io::Result<(Handle, File)> {
        self.ensure_handle_capacity()?;
        let component = component(name)?;
        let directory = self.directory(parent)?;
        // SAFETY: The directory descriptor and terminated component remain live.
        let file = owned(unsafe {
            libc::openat(
                directory.as_raw_fd(),
                component.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC,
                mode,
            )
        })?;
        let prepare = || {
            if let Some(size) = size {
                file.set_len(size)?;
            }
            file.set_permissions(std::fs::Permissions::from_mode(mode))
        };
        if let Err(error) = prepare() {
            if let Ok(created) = file.metadata()
                && let Ok(entry) =
                    open_component(directory, &component).and_then(|file| file.metadata())
                && (created.dev(), created.ino()) == (entry.dev(), entry.ino())
            {
                // SAFETY: The directory and component are live, and the entry
                // still identifies the inode created by this request.
                unsafe { libc::unlinkat(directory.as_raw_fd(), component.as_ptr(), 0) };
            }
            return Err(error);
        }
        Ok((self.lookup(parent, name)?, file))
    }

    pub fn create_exclusive(
        &mut self,
        parent: Handle,
        name: &[u8],
        mode: u32,
        size: Option<u64>,
        verifier: [u8; 8],
        attrs: [u32; 3],
    ) -> io::Result<(Handle, Option<File>, [u32; 3])> {
        let existing = |export: &mut Self| -> io::Result<(Handle, Option<File>, [u32; 3])> {
            let handle = export.lookup(parent, name)?;
            let pinned = export.file(handle)?;
            if !pinned.metadata()?.is_file() {
                return Err(io::Error::from_raw_os_error(libc::EEXIST));
            }
            let path = proc_fd_path(pinned);
            let mut stored = [0u8; 20];
            // SAFETY: The proc path refers to a live file. The buffer is writable.
            let length = unsafe {
                libc::getxattr(
                    path.as_ptr(),
                    EXCLUSIVE_VERIFIER.as_ptr(),
                    stored.as_mut_ptr().cast(),
                    stored.len(),
                )
            };
            if length < 0 {
                let error = io::Error::last_os_error();
                if !matches!(error.raw_os_error(), Some(libc::ENODATA | libc::ERANGE)) {
                    return Err(error);
                }
            }
            if length != stored.len() as isize || stored[..8] != verifier {
                return Err(io::Error::from_raw_os_error(libc::EEXIST));
            }
            let mut applied = [0; 3];
            for (word, bytes) in applied.iter_mut().zip(stored[8..].as_chunks::<4>().0) {
                *word = u32::from_be_bytes(*bytes);
            }
            Ok((handle, None, applied))
        };
        match existing(self) {
            result @ Ok(_) => return result,
            Err(error) if error.raw_os_error() == Some(libc::ENOENT) => {}
            Err(error) => return Err(error),
        }
        self.ensure_handle_capacity()?;
        let name_c = component(name)?;
        let directory = self.directory(parent)?.as_raw_fd();
        // Owner write permission lets us set the verifier before applying the
        // requested mode and publishing the name.
        // SAFETY: O_TMPFILE creates an unnamed inode in the pinned directory.
        let file = owned(unsafe {
            libc::openat(
                directory,
                c".".as_ptr(),
                libc::O_TMPFILE | libc::O_RDWR | libc::O_CLOEXEC,
                0o600,
            )
        })?;
        if let Some(size) = size {
            file.set_len(size)?;
        }
        let mut stored = [0; 20];
        stored[..8].copy_from_slice(&verifier);
        for (bytes, word) in stored[8..].as_chunks_mut::<4>().0.iter_mut().zip(attrs) {
            bytes.copy_from_slice(&word.to_be_bytes());
        }
        // SAFETY: The file and xattr name are live and stored is an initialized buffer.
        checked(unsafe {
            libc::fsetxattr(
                file.as_raw_fd(),
                EXCLUSIVE_VERIFIER.as_ptr(),
                stored.as_ptr().cast(),
                stored.len(),
                0,
            )
        })?;
        file.set_permissions(std::fs::Permissions::from_mode(mode))?;
        file.sync_all()?;
        match link_file(&file, directory, &name_c) {
            Ok(()) => {
                // SAFETY: Open the pinned directory for fsync after publishing the inode.
                owned(unsafe {
                    libc::openat(
                        directory,
                        c".".as_ptr(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                    )
                })?
                .sync_all()?;
                Ok((self.lookup(parent, name)?, Some(file), attrs))
            }
            Err(error) if error.raw_os_error() == Some(libc::EEXIST) => existing(self),
            Err(error) => Err(error),
        }
    }

    pub fn set_owner(&self, handle: Handle, uid: Option<u32>, gid: Option<u32>) -> io::Result<()> {
        let file = self.file(handle)?;
        // SAFETY: The empty path selects the live descriptor, including a pinned symlink.
        checked(unsafe {
            libc::fchownat(
                file.as_raw_fd(),
                c"".as_ptr(),
                uid.unwrap_or(u32::MAX),
                gid.unwrap_or(u32::MAX),
                libc::AT_EMPTY_PATH | libc::AT_SYMLINK_NOFOLLOW,
            )
        })
    }

    pub fn set_times(&self, handle: Handle, times: [libc::timespec; 2]) -> io::Result<()> {
        let file = self.file(handle)?;
        // SAFETY: The empty path selects the live descriptor itself, including
        // a pinned symlink. Both timestamps remain initialized across the call.
        checked(unsafe {
            libc::utimensat(
                file.as_raw_fd(),
                c"".as_ptr(),
                times.as_ptr(),
                libc::AT_EMPTY_PATH,
            )
        })
    }

    pub fn set_mode(&self, handle: Handle, mode: u32) -> io::Result<()> {
        let file = self.file(handle)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() && !metadata.is_dir() {
            return Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP));
        }
        std::fs::set_permissions(
            format!("/proc/self/fd/{}", file.as_raw_fd()),
            std::fs::Permissions::from_mode(mode),
        )
    }

    pub fn create_directory(
        &mut self,
        parent: Handle,
        name: &[u8],
        mode: u32,
    ) -> io::Result<Handle> {
        self.ensure_handle_capacity()?;
        let component = component(name)?;
        // SAFETY: The directory descriptor and terminated component remain live.
        checked(unsafe {
            libc::mkdirat(
                self.directory(parent)?.as_raw_fd(),
                component.as_ptr(),
                mode,
            )
        })?;
        let handle = self.lookup(parent, name)?;
        self.set_mode(handle, mode)?;
        Ok(handle)
    }

    pub fn create_symlink(
        &mut self,
        parent: Handle,
        name: &[u8],
        target: &[u8],
    ) -> io::Result<Handle> {
        self.ensure_handle_capacity()?;
        let component = component(name)?;
        let target =
            CString::new(target).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
        // SAFETY: Both strings are terminated and the parent fd stays open.
        checked(unsafe {
            libc::symlinkat(
                target.as_ptr(),
                self.directory(parent)?.as_raw_fd(),
                component.as_ptr(),
            )
        })?;
        self.lookup(parent, name)
    }

    pub fn read_link(&self, handle: Handle) -> io::Result<Vec<u8>> {
        let file = self.file(handle)?;
        if !file.metadata()?.is_symlink() {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        let mut bytes = vec![0; 4096];
        // SAFETY: Linux accepts an empty path for a pinned O_PATH symlink.
        let length = unsafe {
            libc::readlinkat(
                file.as_raw_fd(),
                c"".as_ptr(),
                bytes.as_mut_ptr().cast(),
                bytes.len(),
            )
        };
        if length < 0 {
            return Err(io::Error::last_os_error());
        }
        if length as usize == bytes.len() {
            return Err(io::Error::from_raw_os_error(libc::ENAMETOOLONG));
        }
        bytes.truncate(length as usize);
        Ok(bytes)
    }

    pub fn link(&self, source: Handle, parent: Handle, name: &[u8]) -> io::Result<()> {
        let source = self.file(source)?;
        if source.metadata()?.is_dir() {
            return Err(io::Error::from_raw_os_error(libc::EISDIR));
        }
        let name = component(name)?;
        link_file(source, self.directory(parent)?.as_raw_fd(), &name)
    }

    pub fn remove(&mut self, parent: Handle, name: &[u8]) -> io::Result<()> {
        let name = component(name)?;
        let parent = self.directory(parent)?.as_raw_fd();
        let cached = self.cached_child(parent, &name)?;
        // SAFETY: The name is terminated and the descriptor remains open.
        let result = checked(unsafe { libc::unlinkat(parent, name.as_ptr(), 0) });
        if result
            .as_ref()
            .is_err_and(|err| err.raw_os_error() == Some(libc::EISDIR))
        {
            // SAFETY: Same inputs as above, this time removing an empty directory.
            checked(unsafe { libc::unlinkat(parent, name.as_ptr(), libc::AT_REMOVEDIR) })?;
        } else {
            result?;
        }
        if let Some(handle) = cached {
            self.forget_unlinked(handle);
        }
        Ok(())
    }

    pub fn rename(
        &mut self,
        source: Handle,
        old: &[u8],
        destination: Handle,
        new: &[u8],
    ) -> io::Result<()> {
        let old_name = component(old)?;
        let new_name = component(new)?;
        let source = self.directory(source)?.as_raw_fd();
        let target = self.directory(destination)?.as_raw_fd();
        let moved = self.cached_child(source, &old_name)?;
        let replaced = self.cached_child(target, &new_name)?;
        // SAFETY: Both directory descriptors and terminated components are live.
        checked(unsafe { libc::renameat(source, old_name.as_ptr(), target, new_name.as_ptr()) })?;
        if let Some(handle) = moved
            && let Some(node) = self.nodes.get_mut(&handle)
        {
            node.parent = destination;
        }
        if let Some(handle) = replaced {
            self.forget_unlinked(handle);
        }
        Ok(())
    }

    fn cached_child(
        &self,
        directory: libc::c_int,
        name: &std::ffi::CStr,
    ) -> io::Result<Option<Handle>> {
        let mut metadata = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: The directory is pinned, the name is terminated and fstatat initializes metadata.
        let stat = unsafe {
            if libc::fstatat(
                directory,
                name.as_ptr(),
                metadata.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            ) == -1
            {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::ENOENT) {
                    return Ok(None);
                }
                return Err(error);
            }
            metadata.assume_init()
        };
        Ok(self.identities.get(&(stat.st_dev, stat.st_ino)).copied())
    }

    fn forget_unlinked(&mut self, handle: Handle) {
        if self.opens.values().any(|state| state.handle == handle) {
            return;
        }
        if let Ok(metadata) = self.file(handle).and_then(File::metadata)
            && metadata.nlink() == 0
        {
            self.nodes.remove(&handle);
            self.identities.remove(&(metadata.dev(), metadata.ino()));
        }
    }

    fn ensure_handle_capacity(&self) -> io::Result<()> {
        if self.nodes.len() == MAX_HANDLES || self.next_handle == Handle::MAX {
            return Err(io::Error::from_raw_os_error(libc::EMFILE));
        }
        Ok(())
    }

    pub fn ensure_open_capacity(&self) -> io::Result<()> {
        if self.opens.len() >= MAX_HANDLES || self.open_counter == u32::MAX {
            return Err(io::Error::from_raw_os_error(libc::EMFILE));
        }
        Ok(())
    }

    pub fn register_open(
        &mut self,
        client: u64,
        owner: &[u8],
        handle: Handle,
        share: Share,
        file: File,
        reclaim_history: Option<u16>,
    ) -> (StateKey, u32) {
        let shares = reclaim_history.unwrap_or_else(|| share.bit());
        let file = Arc::new(file);
        let read = (share.access & 1 != 0).then(|| Arc::clone(&file));
        let write = (share.access & 2 != 0).then_some(file);
        if let Some((key, state)) = self.opens.iter_mut().find(|(_, state)| {
            state.client == client && state.handle == handle && state.owner.as_ref() == owner
        }) {
            if read.is_some() {
                state.read = read;
            }
            if write.is_some() {
                state.write = write;
            }
            state.shares |= shares;
            state.sequence = state.sequence.wrapping_add(1).max(1);
            return (*key, state.sequence);
        }

        // OPEN checks capacity while holding the export lock.
        self.open_counter += 1;
        let mut key = [0; 12];
        key[..8].copy_from_slice(&client.to_be_bytes());
        key[8..].copy_from_slice(&self.open_counter.to_be_bytes());
        self.opens.insert(
            key,
            OpenFile {
                client,
                owner: owner.into(),
                handle,
                sequence: 1,
                shares,
                read,
                write,
            },
        );
        (key, 1)
    }

    pub fn check_share(&self, handle: Handle, share: Share) -> Result<(), nfsstat4> {
        let conflict = self.opens.values().any(|open| {
            let held = Share::combined(open.shares);
            open.handle == handle
                && (share.access & held.deny != 0 || share.deny & held.access != 0)
        });
        if conflict {
            Err(nfsstat4_NFS4ERR_SHARE_DENIED)
        } else {
            Ok(())
        }
    }

    pub fn check_anonymous_io(&self, handle: Handle, access: u32) -> Result<(), nfsstat4> {
        self.check_share(handle, Share { access, deny: 0 })
            .map_err(|_| nfsstat4_NFS4ERR_LOCKED)
    }

    pub fn downgrade(&mut self, key: StateKey, share: Share) -> Result<u32, nfsstat4> {
        let open = self
            .opens
            .get_mut(&key)
            .ok_or(nfsstat4_NFS4ERR_BAD_STATEID)?;
        let mut remaining = 0;
        for bit in 4..16 {
            if open.shares & (1 << bit) != 0
                && (bit / 4) & !share.access == 0
                && (bit % 4) & !share.deny == 0
            {
                remaining |= 1 << bit;
            }
        }
        let combined = Share::combined(remaining);
        if (combined.access, combined.deny) != (share.access, share.deny) {
            return Err(nfsstat4_NFS4ERR_INVAL);
        }
        if self
            .locks
            .values()
            .filter(|lock| lock.open == key)
            .any(|lock| {
                lock.ranges
                    .iter()
                    .any(|range| share.access & if range.write { 2 } else { 1 } == 0)
            })
        {
            return Err(nfsstat4_NFS4ERR_LOCKS_HELD);
        }
        open.shares = remaining;
        if share.access & 1 == 0 {
            open.read = None;
        }
        if share.access & 2 == 0 {
            open.write = None;
        }
        open.sequence = open.sequence.wrapping_add(1).max(1);
        Ok(open.sequence)
    }

    pub fn lock_open(
        &self,
        client: u64,
        handle: Handle,
        key: StateKey,
        seq: u32,
    ) -> Result<StateKey, nfsstat4> {
        let lock = self
            .locks
            .get(&key)
            .filter(|state| state.client == client && state.handle == handle)
            .ok_or(nfsstat4_NFS4ERR_BAD_STATEID)?;
        if seq != 0 && seq != lock.sequence {
            return Err(if seq < lock.sequence {
                nfsstat4_NFS4ERR_OLD_STATEID
            } else {
                nfsstat4_NFS4ERR_BAD_STATEID
            });
        }
        Ok(lock.open)
    }

    pub fn lock_owner(&self, key: StateKey) -> &[u8] {
        &self.locks[&key].owner
    }

    pub fn conflict(
        &self,
        client: u64,
        handle: Handle,
        owner: &[u8],
        range: Range,
    ) -> Option<Conflict<'_>> {
        self.locks
            .values()
            .filter(|lock| lock.handle == handle && (lock.client != client || lock.owner != owner))
            .find_map(|lock| {
                lock.ranges
                    .iter()
                    .find(|held| held.overlaps(range) && (held.write || range.write))
                    .map(|&range| Conflict {
                        client: lock.client,
                        owner: &lock.owner,
                        range,
                    })
            })
    }

    fn update_lock_ranges(
        &self,
        client: u64,
        handle: Handle,
        owner: &[u8],
        key: StateKey,
        range: Range,
        acquire: bool,
    ) -> Result<Vec<(StateKey, Vec<Range>)>, nfsstat4> {
        let mut total: usize = self.locks.values().map(|lock| lock.ranges.len()).sum();
        let mut updates = Vec::new();
        for (&id, lock) in &self.locks {
            if lock.client == client && lock.handle == handle && lock.owner == owner {
                let mut ranges = lock.ranges.clone();
                replace_range(&mut ranges, range, acquire && id == key);
                total = total - lock.ranges.len() + ranges.len();
                updates.push((id, ranges));
            }
        }
        if !self.locks.contains_key(&key) && acquire {
            total += 1;
            updates.push((key, vec![range]));
        }
        if total > MAX_HANDLES {
            return Err(nfsstat4_NFS4ERR_RESOURCE);
        }
        Ok(updates)
    }

    pub fn acquire_lock(
        &mut self,
        client: u64,
        handle: Handle,
        open: StateKey,
        owner: &[u8],
        range: Range,
        reclaim: bool,
    ) -> Result<(StateKey, u32), nfsstat4> {
        let existing = self
            .locks
            .iter()
            .find_map(|(&key, lock)| (lock.open == open && lock.owner == owner).then_some(key));
        if existing.is_none() && (self.locks.len() >= MAX_HANDLES || self.open_counter == u32::MAX)
        {
            return Err(nfsstat4_NFS4ERR_RESOURCE);
        }
        let key = existing.unwrap_or_else(|| {
            let mut key = [0; 12];
            key[..8].copy_from_slice(&client.to_be_bytes());
            key[8..].copy_from_slice(&(self.open_counter + 1).to_be_bytes());
            key
        });
        let updates = self.update_lock_ranges(client, handle, owner, key, range, true)?;
        if reclaim {
            let file = self
                .wire_handle(handle)
                .map_err(|_| nfsstat4_NFS4ERR_STALE)?;
            let identity = self
                .clients
                .get(&client)
                .ok_or(nfsstat4_NFS4ERR_RECLAIM_BAD)?;
            let open_owner = &self.opens[&open].owner;
            let grant = self
                .recovery
                .as_mut()
                .ok_or(nfsstat4_NFS4ERR_NO_GRACE)?
                .previous
                .iter_mut()
                .find(|grant| {
                    grant.client == *identity
                        && grant.file == file
                        && grant.owner == open_owner.as_ref()
                        && grant
                            .locks
                            .iter()
                            .any(|(name, old)| name == owner && old.contains(range))
                })
                .ok_or(nfsstat4_NFS4ERR_RECLAIM_BAD)?;
            let mut pending = Vec::new();
            grant.locks.retain(|(name, old)| {
                if name == owner && old.contains(range) {
                    old.subtract(range, &mut pending);
                    false
                } else {
                    true
                }
            });
            grant
                .locks
                .extend(pending.into_iter().map(|range| (owner.to_vec(), range)));
        }

        if existing.is_none() {
            self.open_counter += 1;
            self.locks.insert(
                key,
                LockState {
                    client,
                    handle,
                    open,
                    owner: owner.into(),
                    sequence: 0,
                    ranges: Vec::new(),
                },
            );
        }
        for (updated, ranges) in updates {
            self.locks.get_mut(&updated).unwrap().ranges = ranges;
        }
        let lock = self.locks.get_mut(&key).unwrap();
        lock.sequence = lock.sequence.wrapping_add(1).max(1);
        Ok((key, lock.sequence))
    }

    pub fn unlock(&mut self, key: StateKey, range: Range) -> Result<u32, nfsstat4> {
        let unlocking = &self.locks[&key];
        let updates = self.update_lock_ranges(
            unlocking.client,
            unlocking.handle,
            &unlocking.owner,
            key,
            range,
            false,
        )?;
        for (updated, ranges) in updates {
            self.locks.get_mut(&updated).unwrap().ranges = ranges;
        }
        let state = self.locks.get_mut(&key).unwrap();
        state.sequence = state.sequence.wrapping_add(1).max(1);
        Ok(state.sequence)
    }

    pub fn free_lock(&mut self, client: u64, key: StateKey, seq: u32) -> Result<(), nfsstat4> {
        let handle = self
            .locks
            .get(&key)
            .ok_or(nfsstat4_NFS4ERR_BAD_STATEID)?
            .handle;
        self.lock_open(client, handle, key, seq)?;
        if !self.locks[&key].ranges.is_empty() {
            return Err(nfsstat4_NFS4ERR_LOCKS_HELD);
        }
        self.locks.remove(&key);
        Ok(())
    }

    pub fn state_file(&self, client: u64, handle: Handle, key: [u8; 12]) -> Option<&OpenFile> {
        self.opens
            .get(&key)
            .filter(|state| state.client == client && state.handle == handle)
    }

    pub fn has_opens(&self, client: u64) -> bool {
        self.opens.values().any(|state| state.client == client)
    }

    pub fn expire_clients(&mut self, clients: &[u64]) {
        if clients.is_empty() {
            return;
        }
        for &client in clients {
            self.forget_client(client);
        }
        self.locks.retain(|_, lock| !clients.contains(&lock.client));
        let mut handles = HashSet::new();
        self.opens.retain(|_, state| {
            if clients.contains(&state.client) {
                handles.insert(state.handle);
                return false;
            }
            true
        });
        for handle in handles {
            self.forget_unlinked(handle);
        }
    }

    pub fn close_state(&mut self, handle: Handle, key: [u8; 12]) {
        self.locks.retain(|_, lock| lock.open != key);
        self.opens.remove(&key);
        self.forget_unlinked(handle);
    }

    pub fn open_data(&self, handle: Handle, read: bool, write: bool) -> io::Result<File> {
        if write && !self.writable {
            return Err(io::Error::from_raw_os_error(libc::EROFS));
        }
        let file = self.file(handle)?;
        let metadata = file.metadata()?;
        if metadata.is_dir() {
            return Err(io::Error::from_raw_os_error(libc::EISDIR));
        }
        if metadata.is_symlink() {
            return Err(io::Error::from_raw_os_error(libc::ELOOP));
        }
        if !metadata.is_file() {
            return Err(io::Error::from_raw_os_error(libc::ENODEV));
        }
        // The live O_PATH descriptor pins the inode. Opening its proc fd
        // produces a readable descriptor without resolving the export name again.
        OpenOptions::new()
            .read(read)
            .write(write)
            .open(format!("/proc/self/fd/{}", file.as_raw_fd()))
    }
}

fn open_component(directory: &File, name: &std::ffi::CStr) -> io::Result<File> {
    // SAFETY: The name is a terminated single component and the parent is live.
    // O_NOFOLLOW pins links themselves and does not traverse their target.
    owned(unsafe {
        libc::openat(
            directory.as_raw_fd(),
            name.as_ptr(),
            libc::O_PATH | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    })
}

pub fn allows_access(file: &File, mode: libc::c_int) -> io::Result<bool> {
    // SAFETY: The empty path refers to the live O_PATH descriptor.
    let result = unsafe {
        libc::faccessat(
            file.as_raw_fd(),
            c"".as_ptr(),
            mode,
            libc::AT_EMPTY_PATH | libc::AT_EACCESS,
        )
    };
    if result == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::EACCES | libc::EROFS) => Ok(false),
        _ => Err(error),
    }
}

fn file_identity(metadata: &Metadata, boot: [u8; 8]) -> FileIdentity {
    let mut identity = [0; ID_SIZE];
    identity[..8].copy_from_slice(&metadata.dev().to_be_bytes());
    identity[8..16].copy_from_slice(&metadata.ino().to_be_bytes());
    if let Some(birth) = metadata
        .created()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
    {
        identity[16..24].copy_from_slice(&birth.as_secs().to_be_bytes());
        identity[24..].copy_from_slice(&birth.subsec_nanos().to_be_bytes());
    } else {
        identity[16..24].copy_from_slice(&boot);
        identity[24..].fill(0xff);
    }
    identity
}

fn owned(fd: i32) -> io::Result<File> {
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: callers pass the fresh result of open or openat.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn component(name: &[u8]) -> io::Result<CString> {
    if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    CString::new(name).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
}

fn checked(result: libc::c_int) -> io::Result<()> {
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn proc_fd_path(file: &File) -> CString {
    CString::new(format!("/proc/self/fd/{}", file.as_raw_fd())).unwrap()
}

fn link_file(source: &File, target: libc::c_int, name: &std::ffi::CStr) -> io::Result<()> {
    let path = proc_fd_path(source);
    // SAFETY: Both strings remain terminated and the descriptors stay open.
    checked(unsafe {
        libc::linkat(
            libc::AT_FDCWD,
            path.as_ptr(),
            target,
            name.as_ptr(),
            libc::AT_SYMLINK_FOLLOW,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(std::path::PathBuf);

    impl Fixture {
        fn new() -> Self {
            let mut path = *b"/tmp/vnfs-export-test.XXXXXX\0";
            // SAFETY: mkdtemp has a mutable, terminated template with six placeholders.
            let result = unsafe { libc::mkdtemp(path.as_mut_ptr().cast()) };
            assert!(!result.is_null(), "{}", io::Error::last_os_error());
            Self(Path::new(std::ffi::OsStr::from_bytes(&path[..path.len() - 1])).into())
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn partial_unlock_respects_range_budget() {
        let fixture = Fixture::new();
        let mut export = Export::open(&fixture.0, true).unwrap();
        let key = [1; 12];
        let ranges: Vec<_> = (0..MAX_HANDLES)
            .map(|index| Range::new(index as u64 * 4, 3, true).unwrap())
            .collect();
        export.locks.insert(
            key,
            LockState {
                client: 0,
                handle: ROOT,
                open: [0; 12],
                owner: vec![],
                sequence: 1,
                ranges: ranges.clone(),
            },
        );
        assert_eq!(
            export.unlock(key, Range::new(1, 1, true).unwrap()),
            Err(nfsstat4_NFS4ERR_RESOURCE)
        );
        assert_eq!(export.locks[&key].ranges, ranges);
        assert_eq!(export.locks[&key].sequence, 1);
    }

    #[test]
    fn failed_create_does_not_leave_a_directory_entry() {
        let fixture = Fixture::new();
        let mut export = Export::open(&fixture.0, true).unwrap();
        assert!(
            export
                .create_file(ROOT, b"file", 0o600, Some(u64::MAX))
                .is_err()
        );
        assert!(!fixture.0.join("file").exists());
        export.create_file(ROOT, b"file", 0o600, Some(4)).unwrap();
    }

    #[test]
    fn metadata_listing_and_expired_open_release_descriptors() {
        let fixture = Fixture::new();
        std::fs::write(fixture.0.join("file"), b"payload").unwrap();
        let mut export = Export::open(&fixture.0, true).unwrap();
        let (metadata, _) = export
            .directory_entry(ROOT, b"file", DirectoryHandles::Omit)
            .unwrap();
        assert_eq!(metadata.len(), 7);
        assert_eq!(export.nodes.len(), 1);

        let (_, wire) = export
            .directory_entry(ROOT, b"file", DirectoryHandles::Recoverable)
            .unwrap();
        let handle = export.resolve_handle(wire).unwrap();
        let opened = export.open_data(handle, true, false).unwrap();
        export.register_open(
            42,
            b"owner",
            handle,
            Share { access: 1, deny: 0 },
            opened,
            None,
        );
        std::fs::remove_file(fixture.0.join("file")).unwrap();
        export.expire_clients(&[41]);
        assert!(export.has_opens(42));
        export.expire_clients(&[42]);
        assert!(!export.has_opens(42));
        assert_eq!(export.nodes.len(), 1);
        assert_eq!(
            export.resolve_handle(wire).unwrap_err().raw_os_error(),
            Some(libc::ESTALE)
        );
    }

    #[test]
    fn setattr_reports_applied_attributes_after_partial_failure() {
        use crate::operations::{Current, Words, execute};
        use nfsv41_sys::*;

        let fixture = Fixture::new();
        std::os::unix::fs::symlink("target", fixture.0.join("link")).unwrap();
        let mut export = Export::open(&fixture.0, true).unwrap();
        let handle = export.lookup(ROOT, b"link").unwrap();
        let gid = export.file(handle).unwrap().metadata().unwrap().gid();
        let mut current = Current::default();
        current.handle = Some(handle);

        let group_bit = 1 << (FATTR4_OWNER_GROUP % 32);
        let mode_bit = 1 << (FATTR4_MODE % 32);
        let mut requested = Words::default();
        requested.word(0o600);
        requested.opaque(gid.to_string().as_bytes());
        let op = nfs_argop4 {
            argop: nfs_opnum4_NFS4_OP_SETATTR,
            nfs_argop4_u: nfs_argop4__bindgen_ty_1 {
                opsetattr: SETATTR4args {
                    stateid: stateid4 {
                        seqid: 0,
                        other: [0; 12],
                    },
                    obj_attributes: fattr4 {
                        attrmask: bitmap4 {
                            bitmap4_len: 2,
                            map: [0, mode_bit | group_bit, 0],
                        },
                        attr_vals: attrlist4 {
                            attrlist4_len: requested.0.len() as u32,
                            attrlist4_val: requested.0.as_mut_ptr().cast(),
                        },
                    },
                },
            },
        };
        let mut result = Words::default();
        // SAFETY: The SETATTR argument matches its discriminant and its
        // attribute buffer remains live until execute returns.
        let status = unsafe { execute(&op, &mut export, &mut current, &mut result, 512, 1) };
        assert_eq!(status, Err(nfsstat4_NFS4ERR_NOTSUPP));
        assert_eq!(result.0, [2, 0, group_bit].map(u32::to_be_bytes).concat());
    }

    #[test]
    fn exclusive_verifier_survives_reopening_the_export() {
        let fixture = Fixture::new();
        let verifier = *b"verifier";
        let requested = [1 << 4, 1 << 1, 0];
        let (original_inode, stored) = {
            let mut export = Export::open(&fixture.0, true).unwrap();
            let (handle, file, attrs) = export
                .create_exclusive(ROOT, b"file", 0o440, Some(4), verifier, requested)
                .unwrap();
            assert!(file.is_some());
            (
                export.file(handle).unwrap().metadata().unwrap().ino(),
                attrs,
            )
        };
        assert_eq!(stored, requested);

        let mut export = Export::open(&fixture.0, true).unwrap();
        let (handle, file, attrs) = export
            .create_exclusive(ROOT, b"file", 0o777, Some(0), verifier, [0; 3])
            .unwrap();
        assert!(file.is_none());
        assert_eq!(attrs, requested);
        let metadata = export.file(handle).unwrap().metadata().unwrap();
        assert_eq!(metadata.ino(), original_inode);
        assert_eq!(metadata.mode() & 0o777, 0o440);
        assert_eq!(metadata.len(), 4);
        let error = export
            .create_exclusive(ROOT, b"file", 0o600, None, *b"newverif", [0; 3])
            .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EEXIST));
    }
}
