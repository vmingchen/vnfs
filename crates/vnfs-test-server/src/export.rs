use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::fs::{File, FileType, Metadata};
use std::io::Result as IoResult;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::callback::{CallbackDelivery, Route};
use crate::locking::{
    ClientIdentity, DelegationGrant, Grant, LayoutGrant, OpenOwner, Range, Recovery, StateKey,
    backing_conflict, check_state_sequence, query_backing_lock, replace_range, set_backing_lock,
    wake_lock_notifier,
};
use nfsv41_sys::*;
use vfsi_posix::{
    api::{FsObjHandle, OpenFlags},
    linux::{ObjectHandles, open_component, open_directory, pin_open},
};

use crate::recall::{Callback, CallbackStatus, Getattr, GetattrResult, Recall};

pub(crate) const XATTR_PREFIX: &[u8] = b"user.";
pub(crate) const XATTR_MAX_SIZE: usize = 65536;
pub(crate) const EXCLUSIVE_VERIFIER: &CStr = c"user.vnfs_test_server.exclusive_create";
const MAX_HANDLES: usize = 8192;
pub const ATTRIBUTE_CACHE_SECONDS: u32 = 60;
const TRIM_AT: usize = MAX_HANDLES * 3 / 4;
const TRIM_TO: usize = MAX_HANDLES / 2;
pub const FD_BUDGET: libc::rlim_t = (4 * MAX_HANDLES + 512) as libc::rlim_t;

pub type Handle = u64;
pub const ROOT: Handle = 1;
const ID_SIZE: usize = 28;
pub const READDIR_REPLY_BYTES: usize = 32 * 1024;
pub const READDIR_MAX_ENTRIES: usize = 1024 * 1024;
pub const WIRE_HANDLE_SIZE: usize = 2 * ID_SIZE;
pub type WireHandle = [u8; WIRE_HANDLE_SIZE];
type FileIdentity = [u8; ID_SIZE];

/// Parent directory barriers shared only by exclusive creates within one
/// session compound. Never defer verifier writes or cross a recovery checkpoint.
#[derive(Default)]
pub(crate) struct CreateSync {
    pub batch: bool,
    // Only plan empty-attribute creates that restore the same parent.
    pub future: Vec<[u8; 8]>,
    prepared: std::collections::VecDeque<(Handle, [u8; 8], File)>,
    parents: HashMap<Handle, File>,
}

impl CreateSync {
    pub fn can_prepare(&self) -> bool {
        self.prepared.is_empty()
    }

    fn discard_prepared(&mut self) {
        self.prepared.clear();
        self.future.clear();
    }

    // Only retry operations that have no side effects on these errors.
    // Never retry a failed sync or a successful publication.
    fn with_headroom<T>(&mut self, mut op: impl FnMut() -> IoResult<T>) -> IoResult<T> {
        match op() {
            Err(error)
                if !self.prepared.is_empty()
                    && matches!(
                        error.raw_os_error(),
                        Some(libc::EMFILE | libc::ENFILE | libc::ENOSPC | libc::EDQUOT)
                    ) =>
            {
                self.discard_prepared();
                op()
            }
            result => result,
        }
    }

    pub fn finish(&mut self) -> IoResult<()> {
        self.discard_prepared();
        for (_, directory) in self.parents.drain() {
            directory.sync_all()?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Default)]
pub struct CreationAttrs<'a> {
    pub acl: Option<&'a crate::posix_acl::Acl>,
    pub mode: u32,
    pub size: Option<u64>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub atime: Option<libc::timespec>,
    pub mtime: Option<libc::timespec>,
}

impl CreationAttrs<'_> {
    fn apply(&self, file: &File, symlink: bool) -> IoResult<()> {
        if let Some(size) = self.size {
            file.set_len(size)?;
        }
        if self.uid.is_some() || self.gid.is_some() {
            set_pinned_owner(file, self.uid, self.gid)?;
        }
        if !symlink {
            set_pinned_mode(file, self.mode)?;
        }
        if self.atime.is_some() || self.mtime.is_some() {
            let omit = libc::timespec {
                tv_sec: 0,
                tv_nsec: libc::UTIME_OMIT,
            };
            set_pinned_times(
                file,
                [self.atime.unwrap_or(omit), self.mtime.unwrap_or(omit)],
            )?;
        }
        if let Some(acl) = self.acl {
            acl.apply(file, &mut false)?;
        }
        Ok(())
    }
}

pub type FileTime = (i64, i64);

struct ReportedCtime {
    physical: FileTime,
    logical: FileTime,
}

pub(crate) struct FileCache {
    last_attrs: Mutex<Option<(Instant, Metadata)>>,
    anonymous_data: AtomicBool,
}

impl FileCache {
    fn new(observed: Instant, metadata: Metadata) -> Self {
        Self {
            last_attrs: Mutex::new(Some((observed, metadata))),
            anonymous_data: AtomicBool::new(false),
        }
    }

    pub(crate) fn observe_attributes(&self, file: &File) {
        let mut last = self.last_attrs.lock().unwrap();
        if let Ok(metadata) = file.metadata() {
            *last = Some((Instant::now(), metadata));
        }
    }

    pub(crate) fn remember_anonymous_data(&self) {
        self.anonymous_data.store(true, Ordering::Relaxed);
    }
}

struct Node {
    // Performance hint only. Never trust it without rechecking the name.
    lookup_hints: u64,
    stale: AtomicBool,
    cache: Arc<FileCache>,
    server_unlinked: bool,
    ctime: Option<ReportedCtime>,
    link_target: Option<Box<[u8]>>,
    object: FsObjHandle,
    kind: FileType,
    parent: Handle,
    identity: FileIdentity,
}

impl Node {
    fn has_cached_data(&self) -> bool {
        // Ganesha retains data opened by anonymous I/O across a local unlink.
        // The existing O_PATH pin lets us model that cache without another fd.
        !self.server_unlinked && self.cache.anonymous_data.load(Ordering::Relaxed)
    }

    fn reported_ctime(&self, metadata: &Metadata) -> FileTime {
        let physical = (metadata.ctime(), metadata.ctime_nsec());
        self.ctime
            .as_ref()
            .filter(|time| time.physical == physical)
            .map_or(physical, |time| time.logical)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DirectoryHandles {
    Omit,
    Recoverable,
    Pin,
}

pub struct OpenFile {
    client: u64,
    pub owner: OpenOwner,
    handle: Handle,
    pub sequence: u32,
    shares: u16,
    pub read: Option<Arc<File>>,
    pub write: Option<Arc<File>>,
}

impl OpenFile {
    pub(crate) fn denies_read(&self) -> bool {
        Share::combined(self.shares).deny & OPEN4_SHARE_DENY_READ != 0
    }
}

struct Delegation {
    client: u64,
    key: StateKey,
    read: Arc<File>,
    write: Option<Arc<File>>,
    callback: Callback,
    timestamps: bool,
    recall: Option<DelegationRecall>,
    getattr: Option<DelegatedGetattr>,
    change: u64,
    modified: bool,
}

#[derive(Clone, Copy)]
struct DelegationRecall {
    deadline: std::time::Instant,
    generation: Option<u64>,
}

struct DelegatedGetattr {
    generation: u64,
    deadline: Instant,
    result: Arc<Mutex<GetattrResult>>,
}

#[derive(Clone, Copy)]
pub struct DelegatedAttrs {
    pub change: u64,
    pub size: u64,
    pub modified_at: Option<Duration>,
    pub metadata_time: FileTime,
    pub times: Option<[libc::timespec; 2]>,
}

struct LockState {
    backing: Arc<File>,
    client: u64,
    handle: Handle,
    open: StateKey,
    owner: Vec<u8>,
    sequence: u32,
    ranges: Vec<Range>,
}

const MAX_LOCK_WAITERS: usize = 128;

struct LockWaiter {
    client: u64,
    open: StateKey,
    handle: Handle,
    owner: Arc<[u8]>,
    range: Range,
    route: Route,
    active: Arc<AtomicBool>,
    deadline: Instant,
    notified: bool,
}

impl LockWaiter {
    fn matches(&self, open: StateKey, owner: &[u8], range: Range) -> bool {
        self.open == open && self.owner.as_ref() == owner && self.range == range
    }

    fn conflict(
        &self,
        client: u64,
        handle: Handle,
        owner: &[u8],
        range: Range,
    ) -> Option<Conflict<'_>> {
        (self.handle == handle
            && (self.client != client || self.owner.as_ref() != owner)
            && self.range.overlaps(range)
            && (self.range.write || range.write))
            .then_some(Conflict {
                client: self.client,
                owner: &self.owner,
                range: self.range,
            })
    }
}

impl Drop for LockWaiter {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
    }
}

pub enum AcquireLockError {
    Status(nfsstat4),
    BackingConflict(Range),
}

impl From<nfsstat4> for AcquireLockError {
    fn from(status: nfsstat4) -> Self {
        Self::Status(status)
    }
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

pub(crate) struct Dirent<'a> {
    pub offset: u64,
    pub inode: u64,
    pub kind: u8,
    pub name: &'a CStr,
}

pub struct DirectoryStream {
    stream: NonNull<libc::DIR>,
    // Owned by libc until the next readdir or closedir. A page can end
    // before we have space to return the entry we just examined.
    pending: Option<NonNull<libc::dirent>>,
}

// SAFETY: The stream owns its DIR, has no thread affinity on Linux and
// requires exclusive access for readdir. No borrowed dirent can outlive it.
unsafe impl Send for DirectoryStream {}

// One continuation per export bounds descriptor and buffer use. A miss
// always resumes from the client's cookie using a fresh directory stream.
pub(crate) struct Continuation {
    pub handle: Handle,
    pub cookie: u64,
    pub change: FileTime,
    pub stream: DirectoryStream,
}

impl DirectoryStream {
    pub fn open(directory: &File, offset: libc::off_t) -> IoResult<Self> {
        // Reopen the pinned directory itself, so reading names does not need
        // search permission on the directory. The new fd has its own position.
        let path = proc_fd_path(directory);
        // SAFETY: The path points at the live directory descriptor.
        let file = owned(unsafe {
            libc::open(
                path.as_ptr(),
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
            Ok(Self {
                stream,
                pending: None,
            })
        }
    }

    pub(crate) fn next(&mut self) -> IoResult<Option<Dirent<'_>>> {
        self.read_entry(false)
    }

    pub(crate) fn advance(&mut self) {
        self.pending = None;
    }

    pub(crate) fn peek(&mut self) -> IoResult<Option<Dirent<'_>>> {
        self.read_entry(true)
    }

    fn read_entry(&mut self, keep_pending: bool) -> IoResult<Option<Dirent<'_>>> {
        // SAFETY: The stream is uniquely owned and never repositioned.
        // A pending pointer stays valid until the next readdir, which
        // cannot run while the returned name borrows this stream.
        unsafe {
            loop {
                let raw = if let Some(entry) = self.pending.take() {
                    entry
                } else {
                    let errno = libc::__errno_location();
                    *errno = 0;
                    let Some(entry) = NonNull::new(libc::readdir(self.stream.as_ptr())) else {
                        return if *errno == 0 {
                            Ok(None)
                        } else {
                            Err(io::Error::last_os_error())
                        };
                    };
                    entry
                };
                // d_reclen may be smaller than sizeof(dirent). Read only
                // the fixed header and the actual NUL-terminated name.
                let entry = raw.as_ptr();
                let name = CStr::from_ptr((&raw const (*entry).d_name).cast());
                if name == c"." || name == c".." {
                    continue;
                }
                if name.is_empty() || name.to_bytes().contains(&b'/') {
                    return Err(io::Error::from_raw_os_error(libc::EINVAL));
                }
                let offset = u64::try_from((*entry).d_off).map_err(io::Error::other)?;
                self.pending = keep_pending.then_some(raw);
                return Ok(Some(Dirent {
                    offset,
                    inode: (*entry).d_ino,
                    kind: (*entry).d_type,
                    name,
                }));
            }
        }
    }
}

impl Drop for DirectoryStream {
    fn drop(&mut self) {
        // SAFETY: This is the unique owner of the directory stream.
        unsafe { libc::closedir(self.stream.as_ptr()) };
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub enum ReaddirVerifier {
    #[default]
    Boot,
    Change,
    None,
}

pub struct DirectoryEntry {
    pub crossed_mount: bool,
    pub metadata: Metadata,
    pub wire: WireHandle,
    pub named_attr: bool,
    pub acl: Option<Vec<u8>>,
    pub referral: Option<crate::referral::Location>,
    pub filesystem: Option<libc::statvfs>,
}

#[derive(Clone, Copy)]
pub enum DelegationPolicy {
    Disabled,
    ReadOnly,
    ReadWrite,
}

impl DelegationPolicy {
    pub fn allows(self, write: bool) -> bool {
        match self {
            Self::Disabled => false,
            Self::ReadOnly => !write,
            Self::ReadWrite => true,
        }
    }
}

pub struct Export {
    objects: ObjectHandles,
    root_device: u64,
    pub filesystem_id_override: Option<(u64, u64)>,
    nodes: HashMap<Handle, Node>,
    stale_handles: Mutex<Vec<Handle>>,
    next_handle: Handle,
    identities: HashMap<(u64, u64), Handle>,
    opens: HashMap<StateKey, OpenFile>,
    // Share reservations and owner upgrades only interact on the same file.
    // Keep keys here so downgrades and reopens update one authoritative state.
    open_keys: HashMap<Handle, Vec<StateKey>>,
    locks: HashMap<StateKey, LockState>,
    lock_waiters: Vec<LockWaiter>,
    pub layouts: crate::pnfs::Layouts,
    delegations: HashMap<Handle, Delegation>,
    revoked_delegations: HashMap<StateKey, (u64, Handle)>,
    pub delegation_policy: DelegationPolicy,
    pub blocking_locks: bool,
    pub copy_offload: bool,
    pub max_copy_workers: usize,
    pub short_copy_limit: Option<u64>,
    pub max_read_size: u32,
    pub force_sync_writes: bool,
    pub advertised_max_write: u32,
    pub max_read_offset: u64,
    pub max_write_offset: u64,
    pub max_open_states_per_client: u32,
    pub enforce_utf8_validation: bool,
    pub link_support: bool,
    pub symlink_support: bool,
    pub can_set_client_time: bool,
    pub umask: u32,
    pub referrals: bool,
    pub posix_acl: bool,
    pub cross_mounts: bool,
    legacy_confirmed: HashMap<u64, HashSet<Box<[u8]>>>,
    clients: HashMap<u64, ClientIdentity>,
    completed: HashSet<u64>,
    recovery: Option<Recovery>,
    pub writable: bool,
    pub metadata_only: bool,
    pub xattrs_supported: bool,
    pub write_verifier: [u8; 8],
    pub readdir_verifier: ReaddirVerifier,
    pub(crate) continuation: Mutex<Option<Continuation>>,
    pub readdir_reply_bytes: usize,
    pub readdir_max_entries: usize,
    pub attribute_cache_ttl: Duration,
    open_counter: u32,
}

impl Export {
    pub fn open(path: &Path, writable: bool) -> IoResult<Self> {
        let objects = ObjectHandles::default();
        let root = open_directory(path)?;
        let (root_handle, metadata) = objects.observe(root)?;
        let root = objects.file(&root_handle)?;
        let root_path = proc_fd_path(root);
        // SAFETY: The path and attribute name are terminated. A zero size
        // probes the attribute without a buffer or a filesystem mutation.
        let probe = unsafe {
            libc::getxattr(
                root_path.as_ptr(),
                EXCLUSIVE_VERIFIER.as_ptr(),
                std::ptr::null_mut(),
                0,
            )
        };
        let xattrs_supported = probe >= 0
            || matches!(
                io::Error::last_os_error().raw_os_error(),
                Some(libc::ENODATA | libc::EACCES | libc::EPERM)
            );
        let mut write_verifier = [0; 8];
        File::open("/dev/urandom")?.read_exact(&mut write_verifier)?;
        let identity = file_identity(&metadata, write_verifier);
        Ok(Self {
            root_device: metadata.dev(),
            filesystem_id_override: None,
            nodes: HashMap::from([(
                ROOT,
                Node {
                    lookup_hints: 0,
                    ctime: None,
                    link_target: None,
                    cache: Arc::new(FileCache::new(Instant::now(), metadata.clone())),
                    stale: AtomicBool::new(false),
                    server_unlinked: false,
                    object: root_handle,
                    kind: metadata.file_type(),
                    parent: ROOT,
                    identity,
                },
            )]),
            stale_handles: Mutex::new(Vec::new()),
            next_handle: ROOT + 1,
            objects,
            identities: HashMap::from([((metadata.dev(), metadata.ino()), ROOT)]),
            opens: HashMap::new(),
            open_keys: HashMap::new(),
            locks: HashMap::new(),
            lock_waiters: Vec::new(),
            layouts: crate::pnfs::Layouts::default(),
            delegations: HashMap::new(),
            revoked_delegations: HashMap::new(),
            delegation_policy: DelegationPolicy::Disabled,
            blocking_locks: true,
            copy_offload: true,
            max_copy_workers: crate::offload::DEFAULT_COPY_WORKERS,
            short_copy_limit: None,
            max_read_size: crate::session::MAX_IO,
            force_sync_writes: false,
            advertised_max_write: crate::session::MAX_IO,
            max_read_offset: i64::MAX as u64,
            max_write_offset: i64::MAX as u64,
            max_open_states_per_client: 0,
            enforce_utf8_validation: false,
            link_support: true,
            symlink_support: true,
            can_set_client_time: true,
            umask: 0,
            legacy_confirmed: HashMap::new(),
            clients: HashMap::new(),
            completed: HashSet::new(),
            recovery: None,
            writable,
            metadata_only: false,
            xattrs_supported,
            write_verifier,
            readdir_verifier: ReaddirVerifier::default(),
            continuation: Mutex::new(None),
            readdir_reply_bytes: READDIR_REPLY_BYTES,
            readdir_max_entries: READDIR_MAX_ENTRIES,
            attribute_cache_ttl: Duration::from_secs(ATTRIBUTE_CACHE_SECONDS.into()),
            referrals: false,
            posix_acl: false,
            cross_mounts: false,
            open_counter: 0,
        })
    }

    pub fn enable_recovery(&mut self, path: &Path, lease: u32, grace: u32) -> IoResult<()> {
        let root = self.wire_handle(ROOT)?;
        if root[root.len() - 4..] == [0xff; 4] {
            return Err(io::Error::other(
                "recovery requires export file birth times",
            ));
        }
        self.recovery = Some(Recovery::open(path, &root, lease, grace)?);
        Ok(())
    }

    pub fn remember_client(&mut self, client: u64, identity: ClientIdentity) {
        if self.recovery.is_some() {
            self.clients.insert(client, identity);
        }
    }

    pub fn remember_legacy_client(&mut self, client: u64, identity: ClientIdentity) {
        self.legacy_confirmed.entry(client).or_default();
        self.remember_client(client, identity);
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
        let revoked = if self
            .revoked_delegations
            .values()
            .any(|(owner, _)| *owner == client)
            || self.layouts.has_revoked(client)
        {
            SEQ4_STATUS_RECALLABLE_STATE_REVOKED
        } else {
            0
        };
        revoked
            | if !self.completed.contains(&client)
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
            recovery
                .awaiting_completion
                .retain(|prior| !identity.supersedes(prior));
            let count = recovery.previous.len()
                + recovery.previous_delegations.len()
                + recovery.previous_layouts.len();
            recovery
                .previous
                .retain(|grant| !identity.supersedes(&grant.client));
            recovery
                .previous_delegations
                .retain(|grant| !identity.supersedes(&grant.client));
            recovery
                .previous_layouts
                .retain(|grant| !identity.supersedes(&grant.client));
            return count
                != recovery.previous.len()
                    + recovery.previous_delegations.len()
                    + recovery.previous_layouts.len()
                || !retired.is_empty();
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
            let completed_previous_client = recovery.awaiting_completion.remove(identity);
            recovery.previous.retain(|grant| grant.client != *identity);
            recovery
                .previous_delegations
                .retain(|grant| grant.client != *identity);
            recovery
                .previous_layouts
                .retain(|grant| grant.client != *identity);
            if completed_previous_client && recovery.awaiting_completion.is_empty() {
                recovery.end_grace();
            }
        }
        Ok(())
    }

    pub fn save_recovery(&mut self) -> IoResult<()> {
        if self.recovery.is_none() {
            return Ok(());
        }
        let mut grants = Vec::new();
        for (key, open) in &self.opens {
            if self
                .legacy_confirmed
                .get(&open.client)
                .is_some_and(|owners| open.owner.wire().is_none_or(|name| !owners.contains(name)))
            {
                continue;
            }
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
                owner: open.owner.clone(),
                share: open.shares,
                locks,
            });
        }
        let mut delegations = Vec::new();
        for (handle, delegation) in &self.delegations {
            let Some(client) = self.clients.get(&delegation.client) else {
                continue;
            };
            let file = self.wire_handle(*handle)?;
            if file[file.len() - 4..] != [0xff; 4] {
                delegations.push(DelegationGrant {
                    client: client.clone(),
                    file: file.to_vec(),
                    write: delegation.write.is_some(),
                    timestamps: delegation.timestamps,
                });
            }
        }
        let mut layouts = Vec::new();
        for (client, handle, layout) in self.layouts.live() {
            let Some(client) = self.clients.get(&client) else {
                continue;
            };
            let file = self.wire_handle(handle)?;
            if file[file.len() - 4..] != [0xff; 4] {
                layouts.push(LayoutGrant {
                    client: client.clone(),
                    file: file.to_vec(),
                    key: layout.key,
                    sequence: layout.sequence,
                    ranges: layout.ranges.clone(),
                });
            }
        }
        self.recovery
            .as_mut()
            .unwrap()
            .save(grants, delegations, layouts)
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
                    && grant.owner.wire() == Some(owner)
                    && (previous.access, previous.deny) == (share.access, share.deny)
            })
            .ok_or(nfsstat4_NFS4ERR_RECLAIM_BAD)?;
        Ok(std::mem::take(&mut grant.share))
    }

    fn node(&self, handle: Handle) -> IoResult<&Node> {
        self.nodes
            .get(&handle)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ESTALE))
    }

    pub fn file(&self, handle: Handle) -> IoResult<&File> {
        self.objects.file(&self.node(handle)?.object)
    }

    pub fn return_layouts(
        &mut self,
        client: u64,
        mode: Option<bool>,
        filesystem: Option<Handle>,
    ) -> IoResult<()> {
        let device: Option<[u8; 8]> = filesystem
            .map(|handle| {
                self.node(handle)
                    .map(|node| node.identity[..8].try_into().unwrap())
            })
            .transpose()?;
        let nodes = &self.nodes;
        self.layouts.return_matching(client, mode, |handle| {
            device.is_none_or(|device| {
                nodes
                    .get(&handle)
                    .is_some_and(|node| node.identity[..8] == device)
            })
        });
        Ok(())
    }

    pub fn directory_parent(&self, handle: Handle) -> IoResult<Handle> {
        self.directory(handle)?;
        if handle == ROOT {
            return Err(io::Error::from_raw_os_error(libc::ENOENT));
        }
        // An external rename can change ".." without invalidating the handle.
        // Only return parents already known to this export.
        self.child_info(handle, c"..")?
            .0
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ESTALE))
    }

    pub fn mounted_on_fileid(&self, handle: Handle) -> Option<u64> {
        if handle == ROOT || !self.cross_mounts {
            return None;
        }
        let node = self.node(handle).ok()?;
        let parent = self.node(node.parent).ok()?;
        if node.identity[..8] == parent.identity[..8] {
            return None;
        }

        // Reading the parent returns the covered directory inode. Statting
        // the pinned node would instead return the mounted filesystem root.
        let path = proc_fd_path(self.objects.file(&node.object).ok()?);
        let path =
            std::fs::read_link(Path::new(std::ffi::OsStr::from_bytes(path.to_bytes()))).ok()?;
        let name = path.file_name()?.as_bytes();
        let mut entries = DirectoryStream::open(self.objects.file(&parent.object).ok()?, 0).ok()?;
        while let Some(entry) = entries.next().ok()? {
            if entry.name.to_bytes() == name {
                return Some(entry.inode);
            }
        }
        None
    }

    pub fn check_same_filesystem(&self, source: Handle, target: Handle) -> IoResult<()> {
        if self.node(source)?.identity[..8] != self.node(target)?.identity[..8] {
            return Err(io::Error::from_raw_os_error(libc::EXDEV));
        }
        Ok(())
    }

    pub fn file_type(&self, handle: Handle) -> IoResult<FileType> {
        Ok(self.node(handle)?.kind)
    }

    pub fn directory(&self, handle: Handle) -> IoResult<&File> {
        let node = self.node(handle)?;
        if node.kind.is_dir() {
            self.objects.file(&node.object)
        } else if node.kind.is_symlink() {
            Err(io::Error::from_raw_os_error(libc::ELOOP))
        } else {
            Err(io::Error::from_raw_os_error(libc::ENOTDIR))
        }
    }

    pub fn lookup(&mut self, parent: Handle, name: &[u8]) -> IoResult<Handle> {
        let name = component(name)?;
        let directory = self.directory(parent)?;
        // A one-word filter avoids probing every cold name twice. Collisions,
        // evictions and external renames can only cause an extra stat. The
        // lookup itself always checks the live name without following symlinks.
        let hint = 1u64
            << (name
                .to_bytes()
                .iter()
                .fold(0u8, |h, b| h.wrapping_mul(31).wrapping_add(*b))
                % 64);
        let node = self.node(parent)?;
        if node.lookup_hints & hint != 0 {
            let mut path = format!("/proc/self/fd/{}/", directory.as_raw_fd()).into_bytes();
            path.extend_from_slice(name.to_bytes());
            let observed = Instant::now();
            if let Ok(metadata) = std::fs::symlink_metadata(std::ffi::OsStr::from_bytes(&path))
                && metadata.nlink() != 0
                && metadata.dev().to_be_bytes() == node.identity[..8]
                && let Some(&handle) = self.identities.get(&(metadata.dev(), metadata.ino()))
            {
                // The existing pin prevents inode reuse. Cross-device and cold
                // entries still need a descriptor and its own mount validation.
                self.refresh_observed(handle, parent, observed, metadata);
                return Ok(handle);
            }
        }
        let file = open_component(directory, &name)?;
        let handle = self.register_file(parent, file)?;
        self.nodes.get_mut(&parent).unwrap().lookup_hints |= hint;
        Ok(handle)
    }

    fn register_file(&mut self, parent: Handle, file: File) -> IoResult<Handle> {
        let observed = Instant::now();
        let (object, metadata) = self.objects.observe(file)?;
        let file = self.objects.file(&object)?;
        let device = u64::from_be_bytes(self.node(parent)?.identity[..8].try_into().unwrap());
        self.check_filesystem(device, file, &metadata)?;
        let identity = file_identity(&metadata, self.write_verifier);
        self.register_observed(parent, object, observed, metadata, identity)
    }

    fn refresh_observed(
        &mut self,
        handle: Handle,
        parent: Handle,
        observed: Instant,
        metadata: Metadata,
    ) {
        let node = self.nodes.get_mut(&handle).unwrap();
        if node.kind.is_dir() && handle != ROOT {
            node.parent = parent;
        }
        let mut last = node.cache.last_attrs.lock().unwrap();
        if last.as_ref().is_none_or(|(time, _)| *time <= observed) {
            *last = Some((observed, metadata));
        }
    }

    fn register_observed(
        &mut self,
        parent: Handle,
        object: FsObjHandle,
        observed: Instant,
        metadata: Metadata,
        identity: FileIdentity,
    ) -> IoResult<Handle> {
        let key = (metadata.dev(), metadata.ino());
        if metadata.nlink() == 0 {
            return Err(io::Error::from_raw_os_error(libc::ESTALE));
        }
        if let Some(handle) = self.identities.get(&key).copied() {
            self.refresh_observed(handle, parent, observed, metadata);
            return Ok(handle);
        }
        self.ensure_handle_capacity()?;
        let handle = self.next_handle;
        self.next_handle += 1;
        self.nodes.insert(
            handle,
            Node {
                lookup_hints: 0,
                ctime: None,
                link_target: None,
                object,
                kind: metadata.file_type(),
                parent,
                identity,
                cache: Arc::new(FileCache::new(observed, metadata)),
                stale: AtomicBool::new(false),
                server_unlinked: false,
            },
        );
        self.identities.insert(key, handle);
        Ok(handle)
    }

    pub(crate) fn filesystem_id(&self, device: u64) -> (u64, u64) {
        if device == self.root_device
            && let Some(id) = self.filesystem_id_override
        {
            return id;
        }
        (device, 0)
    }

    fn check_filesystem(
        &self,
        parent_device: u64,
        file: &File,
        metadata: &Metadata,
    ) -> IoResult<()> {
        if metadata.dev() == parent_device
            || (self.cross_mounts && has_exportable_mount(file, metadata)?)
        {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(libc::EXDEV))
        }
    }

    // LOOKUP always refreshed last_attrs from the live name or a newly
    // pinned descriptor. Only its immediate GETATTR may reuse that observation
    // under the same exclusive export lock.
    pub fn lookup_attributes(&self, handle: Handle) -> Option<(&File, Metadata)> {
        let node = self.nodes.get(&handle)?;
        let last = node.cache.last_attrs.lock().unwrap();
        let (_, metadata) = last.as_ref()?;
        Some((self.objects.file(&node.object).ok()?, metadata.clone()))
    }

    pub fn attributes(&self, handle: Handle) -> IoResult<(&File, Metadata)> {
        let node = self.node(handle)?;
        let mut last = node.cache.last_attrs.lock().unwrap();
        let file = self.objects.file(&node.object)?;
        let metadata = file.metadata()?;
        if metadata.nlink() == 0 && !node.server_unlinked {
            if let Some((observed, cached)) = last.as_ref()
                && observed.elapsed() < self.attribute_cache_ttl
            {
                return Ok((file, cached.clone()));
            }
            // O_PATH retains the inode even when VFS could only load new
            // attributes through live open or delegation state.
            if !self.has_data_reference(handle) {
                return Err(io::Error::from_raw_os_error(libc::ESTALE));
            }
        }
        *last = Some((Instant::now(), metadata.clone()));
        Ok((file, metadata))
    }

    pub fn reported_ctime(&self, handle: Handle, metadata: &Metadata) -> FileTime {
        self.nodes[&handle].reported_ctime(metadata)
    }

    pub fn wire_handle(&self, handle: Handle) -> IoResult<WireHandle> {
        Ok(self.encode_handle(&self.node(handle)?.identity))
    }

    /// Compare against the entry on disk without consuming a handle-cache slot.
    /// Callers hold the export write lock until rename completes.
    pub fn rename_destination(&self, parent: Handle, name: &[u8]) -> IoResult<WireHandle> {
        let file = open_component(self.directory(parent)?, &component(name)?)?;
        let metadata = file.metadata()?;
        let identity = file_identity(&metadata, self.write_verifier);
        // The boot-scoped fallback cannot distinguish a recycled inode.
        if identity[24..] == NO_BIRTH_TIME {
            return Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP));
        }
        Ok(self.encode_handle(&identity))
    }

    fn encode_handle(&self, identity: &FileIdentity) -> WireHandle {
        let mut wire = [0; WIRE_HANDLE_SIZE];
        wire[..ID_SIZE].copy_from_slice(&self.nodes[&ROOT].identity);
        wire[ID_SIZE..].copy_from_slice(identity);
        wire
    }

    pub fn referral_location(&self, file: &File) -> Option<crate::referral::Location> {
        crate::referral::Location::read(self.file(ROOT).ok()?, file)
    }

    pub fn directory_entry(
        &mut self,
        parent: Handle,
        name: &[u8],
        handles: DirectoryHandles,
        requested: bitmap4,
        locate_referrals: bool,
        filesystem_attrs: bool,
    ) -> IoResult<DirectoryEntry> {
        let file = open_component(self.directory(parent)?, &component(name)?)?;
        let observed = Instant::now();
        let (object, metadata) = self.objects.observe(file)?;
        let file = self.objects.file(&object)?;
        let device = u64::from_be_bytes(self.node(parent)?.identity[..8].try_into().unwrap());
        self.check_filesystem(device, file, &metadata)?;
        let filesystem = (filesystem_attrs && metadata.dev() != device)
            .then(|| filesystem_info(file))
            .transpose()?;
        let identity = file_identity(&metadata, self.write_verifier);
        let wire = self.encode_handle(&identity);
        let has_named_attrs = self.xattrs_supported
            && crate::operations::requests(requested, FATTR4_NAMED_ATTR)
            && has_named_xattrs(file, &metadata);
        let acl = crate::posix_acl::read_requested(file, &metadata, requested, self.posix_acl)?;
        let referral = if locate_referrals && crate::referral::is_marker(&metadata) {
            self.referral_location(file)
        } else {
            None
        };
        // Durable wire handles can be resolved later without pinning every
        // entry when one READDIR page reaches the cache trim threshold.
        if handles == DirectoryHandles::Pin
            || (handles == DirectoryHandles::Recoverable
                && (self.nodes.len() < TRIM_AT || identity[24..] == [0xff; 4]))
        {
            self.register_observed(parent, object, observed, metadata.clone(), identity)?;
        }
        Ok(DirectoryEntry {
            crossed_mount: metadata.dev() != device,
            metadata,
            wire,
            named_attr: has_named_attrs,
            acl,
            referral,
            filesystem,
        })
    }

    pub fn can_scan_directory(&self, mut directory: Handle) -> bool {
        // Out-of-band moves can leave a cycle in the cached ancestry. Pin
        // handles until we observe the new parent instead of looping forever.
        for _ in 0..self.nodes.len() {
            let Ok(node) = self.node(directory) else {
                return false;
            };
            if !self
                .objects
                .file(&node.object)
                .and_then(|file| allows_access(file, libc::R_OK | libc::X_OK))
                .unwrap_or(false)
            {
                return false;
            }
            if directory == ROOT {
                return true;
            }
            directory = node.parent;
        }
        false
    }

    pub fn cached_handle(&self, wire: &WireHandle) -> IoResult<Option<Handle>> {
        let (root, object) = wire.split_at(ID_SIZE);
        if root != self.nodes[&ROOT].identity || (!self.cross_mounts && root[..8] != object[..8]) {
            return Err(io::Error::from_raw_os_error(libc::ESTALE));
        }
        let device = u64::from_be_bytes(object[..8].try_into().unwrap());
        let inode = u64::from_be_bytes(object[8..16].try_into().unwrap());
        match self.identities.get(&(device, inode)).copied() {
            Some(handle) => {
                let node = &self.nodes[&handle];
                if node.identity != object || node.stale.load(Ordering::Relaxed) {
                    return Err(io::Error::from_raw_os_error(libc::ESTALE));
                }
                Ok(Some(handle))
            }
            None if object[24..] == [0xff; 4] => Err(io::Error::from_raw_os_error(libc::ESTALE)),
            None => Ok(None),
        }
    }

    pub fn resolve_handle(&mut self, wire: WireHandle) -> IoResult<Handle> {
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

    pub fn mark_stale(&self, handle: Handle) {
        // Shared compounds retire the handle immediately. Only an exclusive
        // compound can release its descriptor and remove the inode index.
        if !self.nodes[&handle].stale.swap(true, Ordering::Relaxed) {
            self.stale_handles.lock().unwrap().push(handle);
        }
    }

    /// Run only when no compound holds handles into this export. Ancestors of
    /// cached objects and live OPEN state retain their original handle IDs.
    pub fn trim_handle_cache(&mut self) {
        for handle in std::mem::take(self.stale_handles.get_mut().unwrap()) {
            if self.nodes.contains_key(&handle) {
                self.evict_handle(handle);
            }
        }
        if self.nodes.len() < TRIM_AT {
            return;
        }
        let mut pinned = HashSet::from([ROOT]);
        pinned.extend(self.nodes.values().map(|node| node.parent));
        pinned.extend(self.open_keys.keys().copied());
        pinned.extend(self.delegations.keys().copied());
        pinned.extend(self.layouts.pinned());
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
            self.evict_handle(handle);
        }
    }

    fn evict_handle(&mut self, handle: Handle) {
        let continuation = self.continuation.get_mut().unwrap();
        if continuation.as_ref().is_some_and(|c| c.handle == handle) {
            *continuation = None;
        }
        let node = self.nodes.remove(&handle).unwrap();
        let device = u64::from_be_bytes(node.identity[..8].try_into().unwrap());
        let inode = u64::from_be_bytes(node.identity[8..16].try_into().unwrap());
        self.identities.remove(&(device, inode));
    }

    fn find_handle(&mut self, device: u64, inode: u64, identity: &[u8]) -> IoResult<Handle> {
        let root = self.directory(ROOT)?.try_clone()?;
        let root_metadata = root.metadata()?;
        let mut visited = HashSet::from([(root_metadata.dev(), root_metadata.ino())]);
        let mut path = vec![(DirectoryStream::open(&root, 0)?, root, root_metadata.dev())];
        while let Some((entries, directory, parent_device)) = path.last_mut() {
            let Some(Dirent { name, .. }) = entries.next()? else {
                path.pop();
                continue;
            };
            let file = match open_component(directory, name) {
                Ok(file) => file,
                Err(error) if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::EACCES)) => {
                    continue;
                }
                Err(error) => return Err(error),
            };
            let metadata = file.metadata()?;
            match self.check_filesystem(*parent_device, &file, &metadata) {
                Ok(()) => {}
                Err(error) if error.raw_os_error() == Some(libc::EXDEV) => continue,
                Err(error) => return Err(error),
            }
            let key = (metadata.dev(), metadata.ino());
            if key == (device, inode) && file_identity(&metadata, self.write_verifier) == identity {
                let mut parent = ROOT;
                for (_, directory, _) in path.into_iter().skip(1) {
                    parent = self.register_file(parent, directory)?;
                }
                return self.register_file(parent, file);
            }
            if metadata.is_dir() && visited.insert(key) {
                match DirectoryStream::open(&file, 0) {
                    Ok(entries) => path.push((entries, file, metadata.dev())),
                    Err(error) if error.raw_os_error() == Some(libc::EACCES) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        Err(io::Error::from_raw_os_error(libc::ESTALE))
    }

    // Pin the created inode, even if another process has since replaced its name.
    // An open data descriptor must not keep locks alive in the handle cache.
    fn register_created(&mut self, parent: Handle, file: &File) -> IoResult<Handle> {
        self.register_file(parent, pin_open(file)?)
    }

    pub fn create_file(
        &mut self,
        parent: Handle,
        name: &[u8],
        attrs: CreationAttrs<'_>,
    ) -> IoResult<(Handle, File)> {
        self.ensure_handle_capacity()?;
        let component = component(name)?;
        let directory = self.directory(parent)?.as_raw_fd();
        // SAFETY: The directory descriptor and terminated component remain live.
        let file = owned(unsafe {
            libc::openat(
                directory,
                component.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC,
                attrs.mode,
            )
        })
        .map_err(|error| self.creation_error(parent, error))?;
        if let Err(error) = attrs.apply(&file, false) {
            discard_created(self.directory(parent)?, &component, &file, 0);
            return Err(error);
        }
        Ok((self.register_created(parent, &file)?, file))
    }

    pub fn create_exclusive(
        &mut self,
        parent: Handle,
        name: &[u8],
        attrs: CreationAttrs<'_>,
        verifier: [u8; 8],
        requested: [u32; 3],
        sync: &mut CreateSync,
    ) -> IoResult<(Handle, Option<File>, [u32; 3])> {
        let name_c = component(name)?;
        let existing = |export: &mut Self| -> IoResult<(Handle, Option<File>, [u32; 3])> {
            // A fresh exclusive create normally misses. Avoid speculative stat.
            let pin = open_component(export.directory(parent)?, &name_c)?;
            let handle = export.register_file(parent, pin)?;
            let node = export.node(handle)?;
            if node.kind.is_dir() {
                return Err(io::Error::from_raw_os_error(libc::EISDIR));
            }
            if !node.kind.is_file() {
                return Err(io::Error::from_raw_os_error(libc::ELOOP));
            }
            let path = proc_fd_path(export.objects.file(&node.object)?);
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
        match sync.with_headroom(|| existing(self)) {
            result @ Ok(_) => {
                // A replay consumes an OPEN without consuming an inode.
                sync.discard_prepared();
                return result;
            }
            Err(error) if error.raw_os_error() == Some(libc::ENOENT) => {}
            Err(error) => return Err(error),
        }
        self.ensure_handle_capacity()?;
        // Both O_TMPFILE and linkat route failures through creation_error,
        // which checks for a removed parent only on the error path.
        let parent_file = self.directory(parent)?;
        let directory = parent_file.as_raw_fd();
        let defer = sync.batch && self.recovery.is_none();
        let parent_change = if (!sync.future.is_empty() || !sync.prepared.is_empty())
            && requested == [0; 3]
            && attrs.mode == (0o600 & !self.umask)
        {
            plain_parent_change(parent_file)
        } else {
            None
        };
        if parent_change.is_none() {
            sync.discard_prepared();
        }
        let prepared = sync
            .prepared
            .pop_front()
            .filter(|(dir, v, _)| *dir == parent && *v == verifier);
        let file = if let Some((_, _, file)) = prepared {
            file
        } else {
            sync.prepared.clear();
            prepare_exclusive(directory, attrs, verifier, requested)
                .map_err(|error| self.creation_error(parent, error))?
        };
        // Reserve the pin and sync descriptor for this OPEN before using
        // any spare descriptors to prepare later operations.
        let pin = sync.with_headroom(|| pin_open(&file))?;
        // Open before publication so failure cannot leave an unsynced name.
        // The final create can share a pending barrier even without a successor.
        let barrier = if sync.parents.contains_key(&parent) {
            None
        } else {
            // SAFETY: The pinned directory and constant path remain live.
            Some(owned(unsafe {
                libc::openat(
                    directory,
                    c".".as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                )
            })?)
        };
        // The inodes remain anonymous. Give the filesystem an opportunity
        // to commit several verifier writes together, but still sync and
        // publish each file in order. On resource pressure, free the whole
        // speculative group and leave later operations to run normally.
        if defer && !sync.future.is_empty() {
            let plain = CreationAttrs {
                mode: attrs.mode,
                ..CreationAttrs::default()
            };
            for &next in &sync.future {
                let Ok(next_file) = prepare_exclusive(directory, plain, next, [0; 3]) else {
                    sync.prepared.clear();
                    break;
                };
                sync.prepared.push_back((parent, next, next_file));
            }
            // A transient setgid or default ACL change during preparation
            // can affect a future inode even if removed before its OPEN.
            if plain_parent_change(self.directory(parent)?) != parent_change {
                sync.prepared.clear();
            }
        }
        sync.future.clear();
        file.sync_all()?;
        match sync.with_headroom(|| link_file(&file, directory, &name_c)) {
            Ok(()) => {
                if let Some(barrier) = barrier {
                    if defer {
                        sync.parents.insert(parent, barrier);
                    } else {
                        barrier.sync_all()?;
                    }
                }
                Ok((self.register_file(parent, pin)?, Some(file), requested))
            }
            Err(error) if error.raw_os_error() == Some(libc::EEXIST) => {
                // Release the losing inode and its descriptors before replay.
                sync.discard_prepared();
                drop((file, pin, barrier));
                existing(self)
            }
            Err(error) => Err(self.creation_error(parent, error)),
        }
    }

    pub fn validate_setattr_target(&mut self, handle: Handle) -> IoResult<()> {
        let node = self.node(handle)?;
        if !node.has_cached_data()
            && self.objects.file(&node.object)?.metadata()?.nlink() == 0
            && !self.has_file_state(handle)
        {
            self.evict_handle(handle);
            return Err(io::Error::from_raw_os_error(libc::ESTALE));
        }
        Ok(())
    }

    pub fn truncate_anonymous(&mut self, handle: Handle, size: u64) -> IoResult<()> {
        self.validate_setattr_target(handle)?;
        self.open_pinned_data(handle, false, true)?.set_len(size)?;
        self.remember_anonymous_data(handle);
        Ok(())
    }

    pub fn set_owner(&self, handle: Handle, uid: Option<u32>, gid: Option<u32>) -> IoResult<()> {
        set_pinned_owner(self.file(handle)?, uid, gid)
    }

    pub fn set_times(&self, handle: Handle, times: [libc::timespec; 2]) -> IoResult<()> {
        set_pinned_times(self.file(handle)?, times)
    }

    pub fn set_mode(&self, handle: Handle, mode: u32) -> IoResult<()> {
        let file = self.file(handle)?;
        if self.file_type(handle)?.is_symlink() {
            return Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP));
        }
        set_pinned_mode(file, mode & !self.umask)
    }

    fn finish_node_creation(
        &mut self,
        parent: Handle,
        name: &CStr,
        attrs: CreationAttrs<'_>,
        symlink: bool,
        remove_flags: libc::c_int,
    ) -> IoResult<Handle> {
        let file = open_component(self.directory(parent)?, name)?;
        let result = attrs
            .apply(&file, symlink)
            .and_then(|()| self.register_file(parent, file.try_clone()?));
        if result.is_err()
            && let Ok(directory) = self.directory(parent)
        {
            discard_created(directory, name, &file, remove_flags);
        }
        result
    }

    pub fn create_directory(
        &mut self,
        parent: Handle,
        name: &[u8],
        attrs: CreationAttrs<'_>,
    ) -> IoResult<Handle> {
        self.ensure_handle_capacity()?;
        let component = component(name)?;
        // SAFETY: The directory descriptor and terminated component remain live.
        checked(unsafe {
            libc::mkdirat(
                self.directory(parent)?.as_raw_fd(),
                component.as_ptr(),
                attrs.mode,
            )
        })
        .map_err(|error| self.creation_error(parent, error))?;
        self.finish_node_creation(parent, &component, attrs, false, libc::AT_REMOVEDIR)
    }

    pub fn create_special(
        &mut self,
        parent: Handle,
        name: &[u8],
        kind: u32,
        device: libc::dev_t,
        attrs: CreationAttrs<'_>,
    ) -> IoResult<Handle> {
        self.ensure_handle_capacity()?;
        let component = component(name)?;
        // SAFETY: The directory descriptor and terminated component remain live.
        checked(unsafe {
            libc::mknodat(
                self.directory(parent)?.as_raw_fd(),
                component.as_ptr(),
                kind | attrs.mode,
                device,
            )
        })
        .map_err(|error| self.creation_error(parent, error))?;
        self.finish_node_creation(parent, &component, attrs, false, 0)
    }

    pub fn create_symlink(
        &mut self,
        parent: Handle,
        name: &[u8],
        target: &[u8],
        attrs: CreationAttrs<'_>,
    ) -> IoResult<Handle> {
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
        })
        .map_err(|error| self.creation_error(parent, error))?;
        self.finish_node_creation(parent, &component, attrs, true, 0)
    }

    fn creation_error(&mut self, parent: Handle, error: io::Error) -> io::Error {
        // A failed create through a removed directory invalidates its cached handle.
        if self.directory(parent).is_ok_and(is_unlinked) {
            self.evict_handle(parent);
            io::Error::from_raw_os_error(libc::ESTALE)
        } else {
            error
        }
    }

    pub fn read_link(&mut self, handle: Handle) -> IoResult<&[u8]> {
        let node = self
            .nodes
            .get_mut(&handle)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ESTALE))?;
        if !node.kind.is_symlink() {
            return Err(io::Error::from_raw_os_error(libc::EINVAL));
        }
        if node.link_target.is_none() {
            node.link_target = Some(read_link_target(self.objects.file(&node.object)?)?);
        }
        Ok(node.link_target.as_deref().unwrap())
    }

    pub fn link(&self, source: Handle, parent: Handle, name: &[u8]) -> IoResult<()> {
        if !self.link_support {
            return Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP));
        }
        let name = component(name)?;
        let source = self.node(source)?;
        let directory = self.directory(parent)?;
        let file = self.objects.file(&source.object)?;
        link_file(file, directory.as_raw_fd(), &name).map_err(|error| {
            if error.raw_os_error() == Some(libc::ENOENT)
                && (is_unlinked(directory) || (!source.has_cached_data() && is_unlinked(file)))
            {
                io::Error::from_raw_os_error(libc::ESTALE)
            } else {
                error
            }
        })
    }

    pub fn remove(&mut self, parent: Handle, name: &[u8]) -> IoResult<()> {
        let name = component(name)?;
        let (cached, crosses_mount) = self.child_info(parent, &name)?;
        if crosses_mount {
            return Err(io::Error::from_raw_os_error(libc::ENOTEMPTY));
        }
        vfsi_posix::linux::remove_component(self.directory(parent)?, &name)?;
        if let Some(handle) = cached {
            self.note_server_unlink(handle);
        }
        Ok(())
    }

    pub fn rename(
        &mut self,
        source: Handle,
        old: &[u8],
        destination: Handle,
        new: &[u8],
        flags: u32,
    ) -> IoResult<()> {
        let old_name = component(old)?;
        let new_name = component(new)?;
        let (moved, crosses_mount) = self.child_info(source, &old_name)?;
        if crosses_mount {
            return Err(io::Error::from_raw_os_error(libc::ENOTEMPTY));
        }
        let (replaced, crosses_mount) = self.child_info(destination, &new_name)?;
        if crosses_mount {
            return Err(io::Error::from_raw_os_error(libc::EXDEV));
        }
        let source_dir = self.directory(source)?;
        let target_dir = self.directory(destination)?;
        let result = vfsi_posix::linux::rename_component(
            source_dir, &old_name, target_dir, &new_name, flags,
        );
        result.map_err(|error| {
            if flags != 0 && error.raw_os_error() == Some(libc::ENOSYS) {
                io::Error::from_raw_os_error(libc::EOPNOTSUPP)
            } else if error.raw_os_error() == Some(libc::ENOENT)
                && is_unlinked(target_dir)
                && open_component(source_dir, &old_name).is_ok()
            {
                io::Error::from_raw_os_error(libc::ESTALE)
            } else {
                error
            }
        })?;
        if let Some(handle) = moved
            && let Some(node) = self.nodes.get_mut(&handle)
        {
            node.parent = destination;
        }
        if let Some(handle) = replaced {
            if flags == libc::RENAME_EXCHANGE {
                if let Some(node) = self.nodes.get_mut(&handle) {
                    node.parent = source;
                }
            } else if moved != replaced {
                self.note_server_unlink(handle);
            }
        }
        Ok(())
    }

    fn child_info(
        &self,
        directory: Handle,
        name: &std::ffi::CStr,
    ) -> IoResult<(Option<Handle>, bool)> {
        let parent_fd = self.directory(directory)?.as_raw_fd();
        let mut metadata = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: The directory is pinned, the name is terminated and fstatat initializes metadata.
        let stat = unsafe {
            if libc::fstatat(
                parent_fd,
                name.as_ptr(),
                metadata.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            ) == -1
            {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::ENOENT) {
                    return Ok((None, false));
                }
                return Err(error);
            }
            metadata.assume_init()
        };
        let crosses_mount =
            self.cross_mounts && self.node(directory)?.identity[..8] != stat.st_dev.to_be_bytes();
        let cached = self.identities.get(&(stat.st_dev, stat.st_ino)).copied();
        Ok((cached, crosses_mount))
    }

    fn note_server_unlink(&mut self, handle: Handle) {
        if let Some(node) = self.nodes.get_mut(&handle)
            && self
                .objects
                .file(&node.object)
                .and_then(File::metadata)
                .is_ok_and(|metadata| metadata.nlink() == 0)
        {
            node.server_unlinked = true;
            self.forget_unlinked(handle);
        }
    }

    pub(crate) fn has_data_reference(&self, handle: Handle) -> bool {
        self.nodes[&handle].has_cached_data() || self.has_file_state(handle)
    }

    fn has_file_state(&self, handle: Handle) -> bool {
        self.delegations.contains_key(&handle) || self.open_keys.contains_key(&handle)
    }

    fn opens_for(&self, handle: Handle) -> impl Iterator<Item = (StateKey, &OpenFile)> {
        self.open_keys
            .get(&handle)
            .into_iter()
            .flatten()
            .map(|key| (*key, &self.opens[key]))
    }

    fn forget_unlinked(&mut self, handle: Handle) {
        let Some(node) = self.nodes.get(&handle) else {
            return;
        };
        if !node.server_unlinked || self.has_file_state(handle) {
            return;
        }
        self.evict_handle(handle);
    }

    pub fn refresh_attributes(&self, handle: Handle) {
        if let Some(node) = self.nodes.get(&handle)
            && !node.server_unlinked
            && let Ok(file) = self.objects.file(&node.object)
        {
            node.cache.observe_attributes(file);
        }
    }

    pub(crate) fn file_cache(&self, handle: Handle) -> IoResult<Arc<FileCache>> {
        Ok(Arc::clone(&self.node(handle)?.cache))
    }

    pub fn remember_anonymous_data(&self, handle: Handle) {
        self.nodes[&handle].cache.remember_anonymous_data();
    }

    fn ensure_handle_capacity(&self) -> IoResult<()> {
        if self.nodes.len() == MAX_HANDLES || self.next_handle == Handle::MAX {
            return Err(io::Error::from_raw_os_error(libc::EMFILE));
        }
        Ok(())
    }

    pub fn client_open_limit_reached(&self, client: u64) -> bool {
        let limit = self.max_open_states_per_client as usize;
        limit != 0
            && self
                .opens
                .values()
                .filter(|state| state.client == client)
                .count()
                >= limit
    }

    pub fn ensure_open_capacity(&self) -> IoResult<()> {
        if self.opens.len() >= MAX_HANDLES || self.open_counter == u32::MAX {
            return Err(io::Error::from_raw_os_error(libc::EMFILE));
        }
        Ok(())
    }

    pub fn register_open(
        &mut self,
        client: u64,
        owner: OpenOwner,
        handle: Handle,
        share: Share,
        file: File,
        reclaim_history: Option<u16>,
    ) -> Result<(StateKey, u32), nfsstat4> {
        let shares = reclaim_history.unwrap_or_else(|| share.bit());
        let file = Arc::new(file);
        let read = (share.access & 1 != 0).then(|| Arc::clone(&file));
        let write = (share.access & 2 != 0).then_some(file);
        let existing = self.opens_for(handle).find_map(|(key, state)| {
            (state.client == client && state.owner == owner).then_some(key)
        });
        if let Some(key) = existing {
            let state = self.opens.get_mut(&key).unwrap();
            if read.is_some() {
                state.read = read;
            }
            if write.is_some() {
                state.write = write;
            }
            state.shares |= shares;
            state.sequence = state.sequence.wrapping_add(1).max(1);
            return Ok((key, state.sequence));
        }

        if self.client_open_limit_reached(client) {
            return Err(nfsstat4_NFS4ERR_IO);
        }

        // OPEN checks capacity while holding the export lock.
        self.open_counter += 1;
        let mut key = [0; 12];
        key[..8].copy_from_slice(&client.to_be_bytes());
        key[8..].copy_from_slice(&self.open_counter.to_be_bytes());
        self.open_keys.entry(handle).or_default().push(key);
        self.opens.insert(
            key,
            OpenFile {
                client,
                owner,
                handle,
                sequence: 1,
                shares,
                read,
                write,
            },
        );
        Ok((key, 1))
    }

    pub fn recall_layouts(
        &mut self,
        handle: Handle,
        pending: &mut Vec<Recall>,
    ) -> Result<(), nfsstat4> {
        if !self.layouts.has_file(handle) {
            return Ok(());
        }
        let wire = self
            .wire_handle(handle)
            .map_err(crate::operations::status)?;
        let (blocked, changed) = self.layouts.recall_file(handle, wire, pending);
        if changed {
            crate::save_recovery_or_stop(self);
        }
        if blocked {
            Err(nfsstat4_NFS4ERR_DELAY)
        } else {
            Ok(())
        }
    }

    pub fn reclaim_layout_commit(
        &self,
        client: u64,
        handle: Handle,
        state: (StateKey, u32),
        range: Range,
    ) -> Result<(), nfsstat4> {
        self.check_grace(true)?;
        let file = self
            .wire_handle(handle)
            .map_err(crate::operations::status)?;
        let identity = self
            .clients
            .get(&client)
            .ok_or(nfsstat4_NFS4ERR_RECLAIM_BAD)?;
        let found = self
            .recovery
            .as_ref()
            .unwrap()
            .previous_layouts
            .iter()
            .any(|grant| {
                grant.matches_reclaim(identity, &file, state)
                    && grant.ranges.iter().any(|held| held.contains(range))
            });
        if found {
            Ok(())
        } else {
            Err(nfsstat4_NFS4ERR_RECLAIM_BAD)
        }
    }

    pub fn reclaim_layout_return(
        &mut self,
        client: u64,
        handle: Handle,
        state: (StateKey, u32),
        range: Range,
        mode: Option<bool>,
    ) -> Result<(), nfsstat4> {
        self.check_grace(true)?;
        let file = self
            .wire_handle(handle)
            .map_err(crate::operations::status)?;
        let identity = self
            .clients
            .get(&client)
            .ok_or(nfsstat4_NFS4ERR_RECLAIM_BAD)?;
        let recovery = self.recovery.as_mut().unwrap();
        recovery.previous_layouts.retain_mut(|grant| {
            if grant.matches_reclaim(identity, &file, state) {
                let mut retained = Vec::new();
                for &held in &grant.ranges {
                    if mode.is_none_or(|write| held.write == write) {
                        held.subtract(range, &mut retained);
                    } else {
                        retained.push(held);
                    }
                }
                grant.ranges = retained;
            }
            !grant.ranges.is_empty()
        });
        Ok(())
    }

    pub fn allow_layout_io(&self, client: u64, handle: Handle, write: bool) -> bool {
        self.opens_for(handle).any(|(_, open)| {
            open.client == client
                && if write {
                    open.write.is_some()
                } else {
                    open.read.is_some()
                }
        }) || self.delegations.get(&handle).is_some_and(|delegation| {
            delegation.client == client && (!write || delegation.write.is_some())
        })
    }

    pub fn next_layout_key(&mut self, client: u64, handle: Handle) -> Option<StateKey> {
        if self.layouts.get(client, handle).is_some() {
            return None;
        }
        self.open_counter = self.open_counter.checked_add(1)?;
        let mut key = [0; 12];
        key[..8].copy_from_slice(&client.to_be_bytes());
        key[8..].copy_from_slice(&self.open_counter.to_be_bytes());
        Some(key)
    }

    pub fn check_share(&self, handle: Handle, share: Share) -> Result<(), nfsstat4> {
        let conflict = self.opens_for(handle).any(|(_, open)| {
            let held = Share::combined(open.shares);
            share.access & held.deny != 0 || share.deny & held.access != 0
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
        // Access and deny can come from different subsets of prior opens.
        // Store their retained combinations in the existing recovery bitmap.
        let mut access_modes = 0;
        let mut deny_modes = 0;
        for bit in 4..16 {
            if open.shares & (1 << bit) == 0 {
                continue;
            }
            let access = bit / 4;
            let deny = bit % 4;
            if access & !share.access == 0 {
                access_modes |= 1 << access;
            }
            if deny & !share.deny == 0 {
                deny_modes |= 1 << deny;
            }
        }
        let mut remaining = 0;
        for bit in 4..16 {
            if access_modes & (1 << (bit / 4)) != 0 && deny_modes & (1 << (bit % 4)) != 0 {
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
        if seq != 0 {
            check_state_sequence(seq, lock.sequence)?;
        }
        Ok(lock.open)
    }

    pub fn lock_owner(&self, key: StateKey) -> &[u8] {
        &self.locks[&key].owner
    }

    fn held_lock_conflict(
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

    pub fn conflict(
        &self,
        client: u64,
        handle: Handle,
        owner: &[u8],
        range: Range,
    ) -> Option<Conflict<'_>> {
        self.held_lock_conflict(client, handle, owner, range)
            .or_else(|| {
                let now = Instant::now();
                self.lock_waiters
                    .iter()
                    .filter(|waiter| waiter.notified && waiter.deadline > now)
                    .find_map(|waiter| waiter.conflict(client, handle, owner, range))
            })
    }

    pub(crate) fn test_lock(
        &self,
        client: u64,
        handle: Handle,
        owner: &[u8],
        range: Range,
    ) -> IoResult<Option<Conflict<'_>>> {
        if let Some(conflict) = self.conflict(client, handle, owner, range) {
            return Ok(Some(conflict));
        }
        // F_OFD_GETLK skips locks held on the querying open file description.
        // Use this owner's existing descriptor so it cannot conflict with itself.
        let temporary;
        let file = if let Some(lock) = self
            .locks
            .values()
            .find(|lock| lock.client == client && lock.handle == handle && lock.owner == owner)
        {
            &*lock.backing
        } else {
            temporary = self
                .open_pinned_data(handle, true, false)
                .or_else(|error| {
                    if self.writable && error.kind() == io::ErrorKind::PermissionDenied {
                        self.open_pinned_data(handle, false, true)
                    } else {
                        Err(error)
                    }
                })?;
            &temporary
        };
        Ok(query_backing_lock(file, range)?.map(|range| Conflict {
            range,
            client: 0,
            owner: &[],
        }))
    }

    pub(crate) fn lock_acquisition_conflict(
        &self,
        client: u64,
        handle: Handle,
        open: StateKey,
        owner: &[u8],
        range: Range,
    ) -> Option<Conflict<'_>> {
        self.conflict(client, handle, owner, range).or_else(|| {
            let now = Instant::now();
            self.lock_waiters
                .iter()
                .take_while(|waiter| !waiter.matches(open, owner, range))
                .filter(|waiter| waiter.deadline > now)
                .find_map(|waiter| waiter.conflict(client, handle, owner, range))
        })
    }

    pub(crate) fn cancel_waiting_lock(&mut self, open: StateKey, owner: &[u8], range: Range) {
        let previous = self.lock_waiters.len();
        // A nonblocking retry cancels a pending request, but an already
        // notified waiter can still claim the range on an exact retry.
        self.lock_waiters
            .retain(|waiter| waiter.notified || !waiter.matches(open, owner, range));
        if self.lock_waiters.len() != previous {
            wake_lock_notifier();
        }
    }

    pub(crate) fn wait_for_lock(
        &mut self,
        client: u64,
        handle: Handle,
        open: StateKey,
        owner: &[u8],
        range: Range,
        route: Route,
    ) {
        let deadline =
            Instant::now() + Duration::from_secs(2 * u64::from(crate::session::lease_seconds()));
        if let Some(waiter) = self
            .lock_waiters
            .iter_mut()
            .find(|waiter| waiter.matches(open, owner, range))
        {
            waiter.route = route;
            waiter.deadline = deadline;
            if waiter.notified {
                waiter.active.store(false, Ordering::Release);
                waiter.active = Arc::new(AtomicBool::new(true));
                waiter.notified = false;
            }
        } else if self.lock_waiters.len() < MAX_LOCK_WAITERS {
            self.lock_waiters.push(LockWaiter {
                client,
                handle,
                open,
                owner: owner.into(),
                range,
                route,
                active: Arc::new(AtomicBool::new(true)),
                deadline,
                notified: false,
            });
        }
        wake_lock_notifier();
    }

    pub(crate) fn poll_lock_waiters(&mut self) -> (Option<Duration>, Vec<CallbackDelivery>) {
        let now = Instant::now();
        self.lock_waiters
            .retain(|waiter| waiter.deadline > now && self.opens.contains_key(&waiter.open));
        let mut deliveries = Vec::new();
        for index in 0..self.lock_waiters.len() {
            let waiter = &self.lock_waiters[index];
            let open = &self.opens[&waiter.open];
            if waiter.notified
                || self
                    .conflict(waiter.client, waiter.handle, &waiter.owner, waiter.range)
                    .is_some()
            {
                continue;
            }
            // Ignore the requester's own backing locks, just like the logical check.
            let backing = self.locks.values().find(|lock| {
                lock.client == waiter.client
                    && lock.handle == waiter.handle
                    && lock.owner.as_slice() == waiter.owner.as_ref()
            });
            let file = backing
                .map(|lock| &*lock.backing)
                .or(open.read.as_deref())
                .or(open.write.as_deref());
            if !file.is_some_and(|file| matches!(query_backing_lock(file, waiter.range), Ok(None)))
            {
                continue;
            }
            if !waiter.route.usable() {
                continue;
            }
            let Ok(wire) = self.wire_handle(waiter.handle) else {
                continue;
            };
            let waiter = &mut self.lock_waiters[index];
            waiter.notified = true;
            waiter.deadline =
                now + Duration::from_secs(u64::from(crate::session::lease_seconds()) + 5);
            deliveries.push(CallbackDelivery::lock_available(
                waiter.route.clone(),
                wire,
                waiter.client,
                Arc::clone(&waiter.owner),
                Arc::clone(&waiter.active),
            ));
        }
        let next_check = self
            .lock_waiters
            .iter()
            .map(|waiter| {
                if waiter.notified {
                    waiter.deadline.saturating_duration_since(now)
                } else {
                    // Native POSIX unlocks do not enter the compound dispatcher.
                    Duration::from_millis(100)
                }
            })
            .min();
        (next_check, deliveries)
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
    ) -> Result<(StateKey, u32), AcquireLockError> {
        let existing = self
            .locks
            .iter()
            .find_map(|(&key, lock)| (lock.open == open && lock.owner == owner).then_some(key));
        if existing.is_none() && (self.locks.len() >= MAX_HANDLES || self.open_counter == u32::MAX)
        {
            return Err(nfsstat4_NFS4ERR_RESOURCE.into());
        }
        let key = existing.unwrap_or_else(|| {
            let mut key = [0; 12];
            key[..8].copy_from_slice(&client.to_be_bytes());
            key[8..].copy_from_slice(&(self.open_counter + 1).to_be_bytes());
            key
        });
        let updates = self.update_lock_ranges(client, handle, owner, key, range, true)?;
        let backing = match self
            .locks
            .values()
            .find(|lock| lock.client == client && lock.handle == handle && lock.owner == owner)
        {
            Some(lock) => Arc::clone(&lock.backing),
            None => Arc::new(
                self.open_pinned_data(handle, true, self.writable)
                    .or_else(|error| {
                        if error.kind() == io::ErrorKind::PermissionDenied
                            || (!range.write && error.raw_os_error() == Some(libc::EROFS))
                        {
                            self.open_pinned_data(handle, !range.write, range.write)
                        } else {
                            Err(error)
                        }
                    })
                    .map_err(crate::operations::status)?,
            ),
        };
        let reclaimed = if reclaim {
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
                        && grant.owner == *open_owner
                        && grant
                            .locks
                            .iter()
                            .any(|(name, old)| name == owner && old.contains(range))
                })
                .ok_or(nfsstat4_NFS4ERR_RECLAIM_BAD)?;
            Some(grant)
        } else {
            None
        };
        if let Err(error) = set_backing_lock(&backing, range, false) {
            if matches!(error.raw_os_error(), Some(libc::EACCES | libc::EAGAIN)) {
                return Err(AcquireLockError::BackingConflict(backing_conflict(
                    &backing, range,
                )));
            }
            return Err(crate::operations::status(error).into());
        }
        if let Some(grant) = reclaimed {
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
                    backing,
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
        self.lock_waiters
            .retain(|waiter| !waiter.matches(open, owner, range));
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
        set_backing_lock(&unlocking.backing, range, true).map_err(crate::operations::status)?;
        self.lock_waiters.retain(|waiter| {
            waiter.client != unlocking.client
                || waiter.handle != unlocking.handle
                || waiter.owner.as_ref() != unlocking.owner.as_slice()
                || !waiter.range.overlaps(range)
        });
        for (updated, ranges) in updates {
            self.locks.get_mut(&updated).unwrap().ranges = ranges;
        }
        let state = self.locks.get_mut(&key).unwrap();
        state.sequence = state.sequence.wrapping_add(1).max(1);
        wake_lock_notifier();
        Ok(state.sequence)
    }

    pub fn release_lock_owner(&mut self, client: u64, owner: &[u8]) -> Result<(), nfsstat4> {
        if self
            .locks
            .values()
            .any(|lock| lock.client == client && lock.owner == owner && !lock.ranges.is_empty())
        {
            return Err(nfsstat4_NFS4ERR_LOCKS_HELD);
        }
        self.locks
            .retain(|_, lock| lock.client != client || lock.owner != owner);
        Ok(())
    }

    pub fn legacy_open_confirmed(&self, client: u64, owner: &[u8]) -> bool {
        self.legacy_confirmed
            .get(&client)
            .is_some_and(|owners| owners.contains(owner))
    }

    pub fn confirm_legacy_open(
        &mut self,
        client: u64,
        handle: Handle,
        key: StateKey,
        sequence: u32,
    ) -> Result<u32, nfsstat4> {
        let state = self
            .opens
            .get_mut(&key)
            .filter(|state| state.client == client && state.handle == handle)
            .ok_or(nfsstat4_NFS4ERR_BAD_STATEID)?;
        if sequence != state.sequence {
            return Err(nfsstat4_NFS4ERR_BAD_STATEID);
        }
        let owners = self.legacy_confirmed.entry(client).or_default();
        if owners.len() >= MAX_HANDLES {
            return Err(nfsstat4_NFS4ERR_RESOURCE);
        }
        let OpenOwner::Wire(name) = &state.owner else {
            return Err(nfsstat4_NFS4ERR_BAD_STATEID);
        };
        if !owners.insert(name.clone()) {
            return Err(nfsstat4_NFS4ERR_BAD_STATEID);
        }
        state.sequence = state.sequence.wrapping_add(1).max(1);
        Ok(state.sequence)
    }

    pub fn state_file(&self, client: u64, handle: Handle, key: [u8; 12]) -> Option<&OpenFile> {
        self.opens
            .get(&key)
            .filter(|state| state.client == client && state.handle == handle)
    }

    pub fn delegation_path_down(&self, client: u64) -> bool {
        self.delegations
            .values()
            .any(|grant| grant.client == client && !grant.callback.usable())
    }

    pub fn has_delegations(&self) -> bool {
        !self.delegations.is_empty()
    }

    pub fn grant_delegation(
        &mut self,
        handle: Handle,
        client: u64,
        open: StateKey,
        write: bool,
        timestamps: bool,
        callback: Callback,
    ) -> Option<StateKey> {
        if !self.delegation_policy.allows(write)
            || !callback.usable()
            || self.delegations.contains_key(&handle)
            || self.delegations.len() + self.revoked_delegations.len() >= MAX_HANDLES
            || self
                .opens_for(handle)
                .any(|(_, state)| state.client != client)
        {
            return None;
        }
        let state = self.opens.get(&open)?;
        let read = state.read.clone()?;
        let write = if write {
            Some(state.write.clone()?)
        } else {
            None
        };
        if write.is_none()
            && self
                .opens_for(handle)
                .any(|(_, other)| other.write.is_some())
        {
            return None;
        }
        let change = if write.is_some() {
            crate::operations::change_time(self.reported_ctime(handle, &read.metadata().ok()?))
        } else {
            0
        };
        self.open_counter = self.open_counter.checked_add(1)?;
        let mut key = [0; 12];
        key[..8].copy_from_slice(&client.to_be_bytes());
        key[8..].copy_from_slice(&self.open_counter.to_be_bytes());
        self.delegations.insert(
            handle,
            Delegation {
                client,
                key,
                read,
                write,
                callback,
                timestamps,
                recall: None,
                getattr: None,
                change,
                modified: false,
            },
        );
        Some(key)
    }

    pub fn previous_delegation(
        &self,
        client: u64,
        handle: Handle,
        write: bool,
        timestamps: bool,
    ) -> Option<usize> {
        if !self.delegation_policy.allows(write) {
            return None;
        }
        let recovery = self.recovery.as_ref()?;
        let identity = self.clients.get(&client)?;
        let file = self.wire_handle(handle).ok()?;
        recovery.previous_delegations.iter().position(|grant| {
            grant.client == *identity
                && grant.file == file
                && grant.write == write
                && grant.timestamps == timestamps
        })
    }

    pub fn take_previous_delegation(&mut self, index: usize) {
        self.recovery
            .as_mut()
            .unwrap()
            .previous_delegations
            .swap_remove(index);
    }

    pub fn delegated_attrs(
        &mut self,
        handle: Handle,
        client: u64,
        pending_getattr: &mut Option<Getattr>,
        pending_recalls: &mut Vec<Recall>,
    ) -> Result<Option<DelegatedAttrs>, nfsstat4> {
        let Some(delegation) = self.delegations.get_mut(&handle).filter(|delegation| {
            delegation.client != client && (delegation.write.is_some() || delegation.timestamps)
        }) else {
            return Ok(None);
        };
        let generation = delegation.callback.generation();
        if delegation
            .getattr
            .as_ref()
            .is_some_and(|query| query.generation != generation)
        {
            delegation.getattr = None;
        }
        if delegation.recall.is_some() {
            self.delegation_conflict(handle, client, true, pending_recalls)?;
            return Ok(None);
        }
        let now = Instant::now();
        let query = delegation
            .getattr
            .as_ref()
            .map(|query| (query.deadline, *query.result.lock().unwrap()));
        let retry_deadline = match query {
            Some((deadline, GetattrResult::Retry)) if now < deadline => Some(deadline),
            _ => None,
        };
        if let Some((deadline, outcome)) = query.filter(|_| retry_deadline.is_none()) {
            let values = match outcome {
                GetattrResult::Pending if now < deadline => return Err(nfsstat4_NFS4ERR_DELAY),
                GetattrResult::Pending | GetattrResult::Retry => None,
                GetattrResult::Complete(values) => values,
            };
            let Some(values) = values else {
                self.delegation_conflict(handle, client, true, pending_recalls)?;
                return Ok(None);
            };
            delegation.getattr = None;
            let metadata = delegation
                .read
                .metadata()
                .map_err(crate::operations::status)?;
            let ctime = self.nodes[&handle].reported_ctime(&metadata);
            let local_change = crate::operations::change_time(ctime);
            let write = delegation.write.is_some();
            delegation.modified |=
                write && (values.change != delegation.change || values.size != metadata.len());
            if !delegation.modified && values.times.is_none() {
                return Ok(None);
            }
            if delegation.modified {
                delegation.change = delegation.change.max(local_change).saturating_add(1);
            }
            let times = values.times.map(|[atime, mtime]| {
                let (atime, mtime) =
                    sane_delegation_times(&metadata, Some(atime), write.then_some(mtime));
                [
                    atime.unwrap_or(libc::timespec {
                        tv_sec: metadata.atime(),
                        tv_nsec: metadata.atime_nsec(),
                    }),
                    mtime.unwrap_or(libc::timespec {
                        tv_sec: metadata.mtime(),
                        tv_nsec: metadata.mtime_nsec(),
                    }),
                ]
            });
            let modified_at = (delegation.modified && times.is_none()).then(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
            });
            let metadata_time = if let Some(time) = modified_at {
                (time.as_secs() as i64, i64::from(time.subsec_nanos()))
            } else if let Some([_, mtime]) = times.filter(|_| write) {
                ctime.max((mtime.tv_sec, mtime.tv_nsec))
            } else {
                ctime
            };
            return Ok(Some(DelegatedAttrs {
                change: if delegation.modified {
                    delegation.change
                } else {
                    crate::operations::change_time(metadata_time)
                },
                size: if write { values.size } else { metadata.len() },
                times,
                modified_at,
                metadata_time,
            }));
        }
        match delegation.callback.status() {
            CallbackStatus::Ready => {}
            CallbackStatus::Probing => return Err(nfsstat4_NFS4ERR_DELAY),
            CallbackStatus::Unavailable if retry_deadline.is_some() => {
                return Err(nfsstat4_NFS4ERR_DELAY);
            }
            CallbackStatus::Unavailable => {
                self.delegation_conflict(handle, client, true, pending_recalls)?;
                return Ok(None);
            }
        }
        let callback = delegation.callback.clone();
        let timestamps = delegation.timestamps;
        let file = self
            .wire_handle(handle)
            .map_err(crate::operations::status)?;
        let result = Arc::new(Mutex::new(GetattrResult::Pending));
        self.delegations.get_mut(&handle).unwrap().getattr = Some(DelegatedGetattr {
            generation,
            deadline: retry_deadline.unwrap_or_else(|| {
                now + Duration::from_secs(crate::session::lease_seconds().into())
            }),
            result: Arc::clone(&result),
        });
        *pending_getattr = Some(Getattr {
            callback,
            generation,
            file,
            result,
            timestamps,
        });
        Err(nfsstat4_NFS4ERR_DELAY)
    }

    pub fn has_delegation_recall(&self, state: stateid4) -> bool {
        let key = state.other.map(|byte| byte.to_ne_bytes()[0]);
        let now = Instant::now();
        self.delegations.values().any(|delegation| {
            delegation.key == key
                && delegation
                    .recall
                    .is_some_and(|recall| recall.deadline > now)
        })
    }

    pub fn delegation_conflict(
        &mut self,
        handle: Handle,
        client: u64,
        write: bool,
        pending: &mut Vec<Recall>,
    ) -> Result<(), nfsstat4> {
        let Some(delegation) = self.delegations.get(&handle) else {
            return Ok(());
        };
        if delegation.client == client || (!write && delegation.write.is_none()) {
            return Ok(());
        }
        let now = std::time::Instant::now();
        let mut recall = delegation.recall.unwrap_or_else(|| DelegationRecall {
            deadline: now + Duration::from_secs(crate::session::lease_seconds().into()),
            generation: None,
        });
        if recall.deadline <= now {
            let delegation = self.delegations.remove(&handle).unwrap();
            self.revoked_delegations
                .insert(delegation.key, (delegation.client, handle));
            crate::save_recovery_or_stop(self);
            return Ok(());
        }
        let generation = delegation.callback.generation();
        if recall.generation != Some(generation) && delegation.callback.usable() {
            pending.push(Recall {
                callback: delegation.callback.clone(),
                generation,
                file: self
                    .wire_handle(handle)
                    .map_err(crate::operations::status)?,
                state: delegation.key,
                sequence: 1,
                kind: crate::recall::Kind::Delegation,
            });
            recall.generation = Some(generation);
        }
        self.delegations.get_mut(&handle).unwrap().recall = Some(recall);
        Err(nfsstat4_NFS4ERR_DELAY)
    }

    pub fn delegation_file(
        &self,
        handle: Handle,
        client: u64,
        key: StateKey,
        sequence: u32,
        write: bool,
    ) -> Result<Option<&Arc<File>>, nfsstat4> {
        if self.revoked_delegations.get(&key) == Some(&(client, handle)) {
            return Err(nfsstat4_NFS4ERR_DELEG_REVOKED);
        }
        let Some(delegation) = self
            .delegations
            .get(&handle)
            .filter(|delegation| delegation.key == key)
        else {
            return Ok(None);
        };
        if delegation.client != client {
            return Err(nfsstat4_NFS4ERR_BAD_STATEID);
        }
        if sequence != 0 {
            check_state_sequence(sequence, 1)?;
        }
        if write {
            delegation
                .write
                .as_ref()
                .map(Some)
                .ok_or(nfsstat4_NFS4ERR_OPENMODE)
        } else {
            Ok(Some(&delegation.read))
        }
    }

    pub fn set_delegation_times(
        &mut self,
        handle: Handle,
        client: u64,
        state: (StateKey, u32),
        atime: Option<libc::timespec>,
        mtime: Option<libc::timespec>,
    ) -> Result<(), nfsstat4> {
        let (key, sequence) = state;
        let file = self
            .delegation_file(handle, client, key, sequence, mtime.is_some())?
            .filter(|_| self.delegations[&handle].timestamps)
            .ok_or(nfsstat4_NFS4ERR_BAD_STATEID)?;
        let meta = file.metadata().map_err(crate::operations::status)?;
        let (atime, mtime) = sane_delegation_times(&meta, atime, mtime);
        if atime.is_some() || mtime.is_some() {
            const OMIT: libc::timespec = libc::timespec {
                tv_sec: 0,
                tv_nsec: libc::UTIME_OMIT,
            };
            let logical = self.reported_ctime(handle, &meta);
            let logical = mtime.map_or(logical, |time| logical.max((time.tv_sec, time.tv_nsec)));
            self.set_times(handle, [atime.unwrap_or(OMIT), mtime.unwrap_or(OMIT)])
                .map_err(crate::operations::status)?;
            let updated = self
                .file(handle)
                .and_then(File::metadata)
                .map_err(crate::operations::status)?;
            self.nodes.get_mut(&handle).unwrap().ctime = Some(ReportedCtime {
                physical: (updated.ctime(), updated.ctime_nsec()),
                logical,
            });
        }
        Ok(())
    }

    pub fn return_delegation(
        &mut self,
        handle: Handle,
        client: u64,
        key: StateKey,
        sequence: u32,
    ) -> Result<(), nfsstat4> {
        if self
            .delegation_file(handle, client, key, sequence, false)?
            .is_none()
        {
            return Err(nfsstat4_NFS4ERR_BAD_STATEID);
        }
        self.delegations.remove(&handle);
        self.forget_unlinked(handle);
        Ok(())
    }

    pub fn free_stateid(
        &mut self,
        client: u64,
        key: StateKey,
        seq: Option<u32>,
    ) -> Result<(), nfsstat4> {
        if self.layouts.free_revoked(client, key) {
            return Ok(());
        }
        if self
            .revoked_delegations
            .get(&key)
            .is_some_and(|(owner, _)| *owner == client)
        {
            self.revoked_delegations.remove(&key);
            return Ok(());
        }
        let status = self.live_stateid_status(client, key, seq);
        if status != nfsstat4_NFS4_OK {
            return Err(status);
        }
        if !self
            .locks
            .get(&key)
            .is_some_and(|lock| lock.ranges.is_empty())
        {
            return Err(nfsstat4_NFS4ERR_LOCKS_HELD);
        }
        self.locks.remove(&key);
        Ok(())
    }

    pub fn test_stateid(&self, client: u64, id: stateid4) -> nfsstat4 {
        let key = id.other.map(|byte| byte.to_ne_bytes()[0]);
        if self
            .revoked_delegations
            .get(&key)
            .is_some_and(|(owner, _)| *owner == client)
        {
            return nfsstat4_NFS4ERR_DELEG_REVOKED;
        }
        if self.layouts.is_revoked(client, key) {
            return nfsstat4_NFS4ERR_ADMIN_REVOKED;
        }
        self.live_stateid_status(client, key, Some(id.seqid))
    }

    fn live_stateid_status(&self, client: u64, key: StateKey, seq: Option<u32>) -> nfsstat4 {
        let sequence = self
            .opens
            .get(&key)
            .filter(|state| state.client == client)
            .map(|state| state.sequence)
            .or_else(|| {
                self.locks
                    .get(&key)
                    .filter(|state| state.client == client)
                    .map(|state| state.sequence)
            })
            .or_else(|| {
                self.delegations
                    .values()
                    .any(|delegation| delegation.client == client && delegation.key == key)
                    .then_some(1)
            });
        let current = match sequence {
            Some(current) => current,
            // An explicit zero sequence is valid for open, lock and delegation state.
            // Layout state permits only an actual sequence or the compound's current stateid.
            None if seq != Some(0) => match self.layouts.sequence(client, key) {
                Some(current) => current,
                None => return nfsstat4_NFS4ERR_BAD_STATEID,
            },
            None => return nfsstat4_NFS4ERR_BAD_STATEID,
        };
        match seq {
            None | Some(0) => nfsstat4_NFS4_OK,
            Some(seq) => check_state_sequence(seq, current)
                .err()
                .unwrap_or(nfsstat4_NFS4_OK),
        }
    }

    pub fn has_opens(&self, client: u64) -> bool {
        self.opens.values().any(|state| state.client == client)
            || self
                .delegations
                .values()
                .any(|delegation| delegation.client == client)
    }

    pub fn expire_clients(&mut self, clients: &[u64]) {
        if clients.is_empty() {
            return;
        }
        for &client in clients {
            self.forget_client(client);
        }
        self.locks.retain(|_, lock| !clients.contains(&lock.client));
        self.lock_waiters
            .retain(|waiter| !clients.contains(&waiter.client));
        wake_lock_notifier();
        self.layouts.expire_clients(clients);
        self.legacy_confirmed.retain(|id, _| !clients.contains(id));
        let mut handles = HashSet::new();
        self.delegations.retain(|handle, delegation| {
            if clients.contains(&delegation.client) {
                handles.insert(*handle);
                false
            } else {
                true
            }
        });
        self.revoked_delegations
            .retain(|_, (client, _)| !clients.contains(client));
        self.opens.retain(|_, state| {
            if clients.contains(&state.client) {
                handles.insert(state.handle);
                return false;
            }
            true
        });
        for handle in handles {
            self.prune_open_keys(handle);
            self.forget_unlinked(handle);
        }
    }

    fn prune_open_keys(&mut self, handle: Handle) {
        if let Some(keys) = self.open_keys.get_mut(&handle) {
            keys.retain(|key| self.opens.contains_key(key));
            if keys.is_empty() {
                self.open_keys.remove(&handle);
            } else if keys.capacity() > 4 * keys.len() {
                // Avoid retaining the peak owner count on every long-lived file.
                keys.shrink_to_fit();
            }
        }
    }

    pub fn close_state(&mut self, handle: Handle, key: [u8; 12]) -> Result<(), nfsstat4> {
        // Other OPENs can share the same backing descriptor with this owner.
        // Release only the ranges that belong to the closing state.
        for lock in self.locks.values_mut().filter(|lock| lock.open == key) {
            while let Some(&range) = lock.ranges.last() {
                set_backing_lock(&lock.backing, range, true).map_err(crate::operations::status)?;
                lock.ranges.pop();
            }
        }
        self.locks.retain(|_, lock| lock.open != key);
        self.lock_waiters.retain(|waiter| waiter.open != key);
        if !self.lock_waiters.is_empty() {
            wake_lock_notifier();
        }
        if let Some(open) = self.opens.remove(&key) {
            self.prune_open_keys(open.handle);
            if !self
                .opens_for(open.handle)
                .any(|(_, other)| other.client == open.client)
            {
                self.layouts.close(open.client, open.handle);
            }
        }
        self.forget_unlinked(handle);
        Ok(())
    }

    pub fn commit(&mut self, handle: Handle) -> IoResult<()> {
        let file = self.open_data(handle, true, false).or_else(|error| {
            if error.kind() == io::ErrorKind::PermissionDenied {
                self.open_data(handle, false, true)
            } else {
                Err(error)
            }
        });
        match file {
            Ok(file) => file.sync_all()?,
            Err(error)
                if error.raw_os_error() == Some(libc::ESTALE)
                    || (error.kind() == io::ErrorKind::PermissionDenied
                        && self.file(handle).is_ok_and(is_unlinked)) =>
            {
                // COMMIT does not carry a stateid. A live descriptor can
                // still flush data even when a new OPEN would be stale.
                let live = self
                    .opens_for(handle)
                    .find_map(|(_, open)| open.write.as_deref().or(open.read.as_deref()))
                    .or_else(|| {
                        self.delegations.get(&handle).map(|delegation| {
                            delegation.write.as_deref().unwrap_or(&delegation.read)
                        })
                    });
                if let Some(file) = live {
                    file.sync_all()?;
                } else {
                    self.evict_handle(handle);
                    return Err(io::Error::from_raw_os_error(libc::ESTALE));
                }
            }
            Err(error) => return Err(error),
        }
        *self.node(handle)?.cache.last_attrs.lock().unwrap() = None;
        Ok(())
    }

    pub fn open_data(&self, handle: Handle, read: bool, write: bool) -> IoResult<File> {
        let file = self.open_pinned_data(handle, read, write)?;
        if !self.node(handle)?.has_cached_data() && file.metadata()?.nlink() == 0 {
            if !self.has_file_state(handle) {
                self.mark_stale(handle);
            }
            return Err(io::Error::from_raw_os_error(libc::ESTALE));
        }
        Ok(file)
    }

    pub fn open_anonymous_data(&self, handle: Handle, write: bool) -> IoResult<File> {
        let file = self.open_pinned_data(handle, !write, write)?;
        if file.metadata()?.nlink() == 0 && !self.has_data_reference(handle) {
            self.mark_stale(handle);
            return Err(io::Error::from_raw_os_error(libc::ESTALE));
        }
        Ok(file)
    }

    pub(crate) fn open_pinned_data(
        &self,
        handle: Handle,
        read: bool,
        write: bool,
    ) -> IoResult<File> {
        if write && !self.writable {
            return Err(io::Error::from_raw_os_error(libc::EROFS));
        }
        let node = self.node(handle)?;
        let mut flags = OpenFlags::empty();
        flags.set(OpenFlags::READ, read);
        flags.set(OpenFlags::WRITE, write);
        self.objects.reopen(&node.object, flags)
    }
}

// Do not prepare or consume speculative inodes when the directory has
// group or ACL inheritance. Any uncertainty falls back to ordinary create.
fn plain_parent_change(parent: &File) -> Option<FileTime> {
    let md = parent.metadata().ok()?;
    if md.mode() & libc::S_ISGID != 0 {
        return None;
    }
    let path = proc_fd_path(parent);
    // SAFETY: Both strings are terminated. A zero-size query needs no buffer.
    let size = unsafe {
        libc::getxattr(
            path.as_ptr(),
            c"system.posix_acl_default".as_ptr(),
            std::ptr::null_mut(),
            0,
        )
    };
    (size < 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ENODATA))
        .then_some((md.ctime(), md.ctime_nsec()))
}

fn prepare_exclusive(
    directory: i32,
    attrs: CreationAttrs<'_>,
    verifier: [u8; 8],
    requested: [u32; 3],
) -> IoResult<File> {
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
    let mut stored = [0; 20];
    stored[..8].copy_from_slice(&verifier);
    for (bytes, word) in stored[8..].as_chunks_mut::<4>().0.iter_mut().zip(requested) {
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
    attrs.apply(&file, false)?;
    Ok(file)
}

fn is_unlinked(file: &File) -> bool {
    file.metadata().is_ok_and(|metadata| metadata.nlink() == 0)
}

fn read_link_target(file: &File) -> IoResult<Box<[u8]>> {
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
    // A pinned Linux symlink is still readable after its last link is removed.
    if file.metadata()?.nlink() == 0 {
        return Err(io::Error::from_raw_os_error(libc::ESTALE));
    }
    bytes.truncate(length as usize);
    Ok(bytes.into_boxed_slice())
}

fn discard_created(directory: &File, name: &CStr, file: &File, flags: libc::c_int) {
    if let Ok(created) = file.metadata()
        && let Ok(entry) = open_component(directory, name).and_then(|entry| entry.metadata())
        && (created.dev(), created.ino()) == (entry.dev(), entry.ino())
    {
        // SAFETY: The directory descriptor and terminated name are live.
        // The identity check avoids removing an entry already replaced.
        unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), flags) };
    }
}

fn set_pinned_owner(file: &File, uid: Option<u32>, gid: Option<u32>) -> IoResult<()> {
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

fn set_pinned_times(file: &File, times: [libc::timespec; 2]) -> IoResult<()> {
    // SAFETY: The empty path selects the live descriptor itself. Both times
    // remain initialized across the call.
    checked(unsafe {
        libc::utimensat(
            file.as_raw_fd(),
            c"".as_ptr(),
            times.as_ptr(),
            libc::AT_EMPTY_PATH,
        )
    })
}

fn set_pinned_mode(file: &File, mode: u32) -> IoResult<()> {
    std::fs::set_permissions(
        format!("/proc/self/fd/{}", file.as_raw_fd()),
        std::fs::Permissions::from_mode(mode),
    )
}

fn sane_delegation_times(
    meta: &Metadata,
    atime: Option<libc::timespec>,
    mtime: Option<libc::timespec>,
) -> (Option<libc::timespec>, Option<libc::timespec>) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let now = (now.as_secs() as i64, i64::from(now.subsec_nanos()));
    let clamp = |requested: libc::timespec, old: (i64, i64)| {
        let (tv_sec, tv_nsec) = (requested.tv_sec, requested.tv_nsec).min(now);
        ((tv_sec, tv_nsec) > old).then_some(libc::timespec { tv_sec, tv_nsec })
    };
    (
        atime.and_then(|value| clamp(value, (meta.atime(), meta.atime_nsec()))),
        mtime.and_then(|value| clamp(value, (meta.mtime(), meta.mtime_nsec()))),
    )
}

pub fn filesystem_info(file: &File) -> IoResult<libc::statvfs> {
    let mut stats = std::mem::MaybeUninit::uninit();
    // SAFETY: The descriptor is pinned and a successful fstatvfs initializes stats.
    unsafe {
        checked(libc::fstatvfs(file.as_raw_fd(), stats.as_mut_ptr()))?;
        Ok(stats.assume_init())
    }
}

fn has_exportable_mount(file: &File, metadata: &Metadata) -> IoResult<bool> {
    if !metadata.is_dir() {
        return Ok(false);
    }
    let mut stats = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: The descriptor is pinned and success initializes stats.
    let fs_type = unsafe {
        checked(libc::fstatfs(file.as_raw_fd(), stats.as_mut_ptr()))?;
        stats.assume_init().f_type
    };
    // Ganesha VFS skips virtual and NFS mounts. Some kernels provide a
    // handle for tmpfs, so exclude these even if the handle probe succeeds.
    if matches!(
        fs_type,
        libc::TMPFS_MAGIC
            | libc::NFS_SUPER_MAGIC
            | libc::AUTOFS_SUPER_MAGIC
            | libc::PROC_SUPER_MAGIC
            | libc::SYSFS_MAGIC
    ) {
        return Ok(false);
    }
    let path = proc_fd_path(file);
    let mut handle = libc::file_handle {
        handle_bytes: 0,
        handle_type: 0,
        f_handle: [],
    };
    let mut mount = 0;
    // SAFETY: The path and out parameters are live. A zero-length file
    // handle requests only its required size.
    let result = unsafe {
        libc::name_to_handle_at(
            libc::AT_FDCWD,
            path.as_ptr(),
            &mut handle,
            &mut mount,
            libc::AT_SYMLINK_FOLLOW,
        )
    };
    Ok(result == -1
        && io::Error::last_os_error().raw_os_error() == Some(libc::EOVERFLOW)
        && handle.handle_bytes != 0)
}

pub fn allows_access(file: &File, mode: libc::c_int) -> IoResult<bool> {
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

const NO_BIRTH_TIME: [u8; 4] = [0xff; 4];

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
        identity[24..].copy_from_slice(&NO_BIRTH_TIME);
    }
    identity
}

fn owned(fd: i32) -> IoResult<File> {
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: callers pass the fresh result of open or openat.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn component(name: &[u8]) -> IoResult<CString> {
    if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    CString::new(name).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
}

fn checked(result: libc::c_int) -> IoResult<()> {
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub(crate) fn read_xattr_names<'a>(path: &CStr, buffer: &'a mut [u8]) -> IoResult<&'a [u8]> {
    // SAFETY: The path is terminated and the buffer is writable for its length.
    let size = unsafe { libc::listxattr(path.as_ptr(), buffer.as_mut_ptr().cast(), buffer.len()) };
    if size < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(&buffer[..size as usize])
    }
}

pub(crate) fn visible_xattr_names(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes
        .split(|&byte| byte == 0)
        .filter(|&name| name != EXCLUSIVE_VERIFIER.to_bytes())
        .filter_map(|name| name.strip_prefix(XATTR_PREFIX))
}

pub(crate) fn has_named_xattrs(file: &File, metadata: &Metadata) -> bool {
    if !metadata.is_file() && !metadata.is_dir() {
        return false;
    }
    let path = proc_fd_path(file);
    let mut small = [0u8; 1024];
    match read_xattr_names(&path, &mut small) {
        Ok(bytes) => visible_xattr_names(bytes).next().is_some(),
        Err(error) if error.raw_os_error() == Some(libc::ERANGE) => {
            read_xattr_names(&path, &mut vec![0; XATTR_MAX_SIZE])
                .is_ok_and(|bytes| visible_xattr_names(bytes).next().is_some())
        }
        Err(_) => false,
    }
}

pub(crate) fn proc_fd_path(file: &File) -> CString {
    CString::new(format!("/proc/self/fd/{}", file.as_raw_fd())).unwrap()
}

fn link_file(source: &File, target: libc::c_int, name: &std::ffi::CStr) -> IoResult<()> {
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
pub(crate) mod tests {
    use super::*;

    pub(crate) struct Fixture(pub(crate) std::path::PathBuf);

    impl Fixture {
        pub(crate) fn new() -> Self {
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
    fn next_consumes_the_peeked_directory_entry_once() {
        let fixture = Fixture::new();
        std::fs::write(fixture.0.join("only"), b"").unwrap();
        let directory = File::open(&fixture.0).unwrap();
        let mut stream = DirectoryStream::open(&directory, 0).unwrap();
        let offset = stream.peek().unwrap().unwrap().offset;
        assert_eq!(stream.peek().unwrap().unwrap().offset, offset);
        let entry = stream.next().unwrap().unwrap();
        assert_eq!(entry.name, c"only");
        assert_eq!(entry.offset, offset);
        assert!(stream.next().unwrap().is_none());
    }

    #[test]
    fn registration_after_create_cannot_capture_a_replacement() {
        let fixture = Fixture::new();
        let mut export = Export::open(&fixture.0, true).unwrap();
        let name = fixture.0.join("created");
        let moved = fixture.0.join("moved");
        let file = File::create_new(&name).unwrap();
        file.set_len(7).unwrap();
        // Model an external rename between successful openat and registration.
        std::fs::rename(&name, &moved).unwrap();
        std::fs::write(&name, b"replacement").unwrap();
        let handle = export.register_created(ROOT, &file).unwrap();
        drop(file);
        assert_eq!(export.lookup(ROOT, b"moved").unwrap(), handle);
        assert_ne!(export.lookup(ROOT, b"created").unwrap(), handle);
        let wire = export.wire_handle(handle).unwrap();
        export
            .open_data(handle, false, true)
            .unwrap()
            .set_len(3)
            .unwrap();
        assert_eq!(std::fs::metadata(&moved).unwrap().len(), 3);
        assert_eq!(std::fs::read(&name).unwrap(), b"replacement");
        drop(export);
        let mut reopened = Export::open(&fixture.0, true).unwrap();
        if wire[WIRE_HANDLE_SIZE - 4..] != NO_BIRTH_TIME {
            let recovered = reopened.resolve_handle(wire).unwrap();
            assert_eq!(reopened.lookup(ROOT, b"moved").unwrap(), recovered);
        }
    }

    #[test]
    fn unlinked_create_never_adopts_a_new_occupant() {
        let fixture = Fixture::new();
        let mut export = Export::open(&fixture.0, true).unwrap();
        let name = fixture.0.join("file");
        let file = File::create_new(&name).unwrap();
        std::fs::remove_file(&name).unwrap();
        std::fs::write(&name, b"replacement").unwrap();
        assert_eq!(
            export
                .register_created(ROOT, &file)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::ESTALE)
        );
        assert_eq!(export.nodes.len(), 1);
    }

    #[test]
    fn moved_directory_keeps_its_handle_and_tracks_the_new_parent() {
        let fixture = Fixture::new();
        std::fs::create_dir_all(fixture.0.join("a/b")).unwrap();
        let mut export = Export::open(&fixture.0, true).unwrap();
        let a = export.lookup(ROOT, b"a").unwrap();
        let b = export.lookup(a, b"b").unwrap();

        // Move b behind the server's back, then use its retained handle.
        std::fs::rename(fixture.0.join("a/b"), fixture.0.join("b")).unwrap();
        assert_eq!(export.directory_parent(b).unwrap(), ROOT);
        export.rename(ROOT, b"a", b, b"a", 0).unwrap();
        assert_eq!(export.directory_parent(a).unwrap(), b);
        // Until b is looked up again the cached ancestry can contain a cycle.
        assert!(!export.can_scan_directory(a));
        assert_eq!(export.lookup(ROOT, b"b").unwrap(), b);
        assert!(export.can_scan_directory(a));
    }

    #[test]
    fn stale_anonymous_io_retires_the_handle_before_descriptor_cleanup() {
        let fixture = Fixture::new();
        let path = fixture.0.join("file");
        std::fs::write(&path, b"original").unwrap();
        let mut export = Export::open(&fixture.0, true).unwrap();
        let handle = export.lookup(ROOT, b"file").unwrap();
        let wire = export.wire_handle(handle).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            export
                .open_anonymous_data(handle, false)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::ESTALE)
        );
        assert_eq!(
            export.cached_handle(&wire).unwrap_err().raw_os_error(),
            Some(libc::ESTALE)
        );
        assert!(export.nodes.contains_key(&handle));
        export.trim_handle_cache();
        assert!(!export.nodes.contains_key(&handle));
        assert_eq!(
            export.resolve_handle(wire).unwrap_err().raw_os_error(),
            Some(libc::ESTALE)
        );
    }

    #[test]
    fn unlinked_attributes_expire_without_extending_their_lifetime() {
        let fixture = Fixture::new();
        let path = fixture.0.join("file");
        std::fs::write(&path, b"before").unwrap();
        let mut export = Export::open(&fixture.0, true).unwrap();
        let handle = export.lookup(ROOT, b"file").unwrap();
        std::fs::write(&path, b"updated size").unwrap();
        assert_eq!(export.attributes(handle).unwrap().1.len(), 12);
        let last_seen = export.nodes[&handle]
            .cache
            .last_attrs
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .0;
        std::fs::remove_file(&path).unwrap();

        let (_, metadata) = export.attributes(handle).unwrap();
        assert_eq!((metadata.len(), metadata.nlink()), (12, 1));
        let mut last = export.nodes[&handle].cache.last_attrs.lock().unwrap();
        assert_eq!(last.as_ref().unwrap().0, last_seen);
        last.as_mut().unwrap().0 -= export.attribute_cache_ttl;
        drop(last);
        assert_eq!(
            export.attributes(handle).unwrap_err().raw_os_error(),
            Some(libc::ESTALE)
        );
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
                backing: Arc::new(File::open(&fixture.0).unwrap()),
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
                .create_file(
                    ROOT,
                    b"file",
                    CreationAttrs {
                        mode: 0o600,
                        size: Some(u64::MAX),
                        ..CreationAttrs::default()
                    }
                )
                .is_err()
        );
        assert!(!fixture.0.join("file").exists());
        export
            .create_file(
                ROOT,
                b"file",
                CreationAttrs {
                    mode: 0o600,
                    size: Some(4),
                    ..CreationAttrs::default()
                },
            )
            .unwrap();
    }

    #[test]
    fn open_index_tracks_upgrades_downgrades_expiry_and_last_close() {
        let fixture = Fixture::new();
        for name in ["file", "other"] {
            std::fs::write(fixture.0.join(name), b"payload").unwrap();
        }
        let mut export = Export::open(&fixture.0, true).unwrap();
        let file = export.lookup(ROOT, b"file").unwrap();
        let other = export.lookup(ROOT, b"other").unwrap();
        let read = Share { access: 1, deny: 0 };
        let write = Share { access: 2, deny: 0 };
        let deny_write = Share { access: 1, deny: 2 };
        let register = |export: &mut Export, client, share: Share| {
            let fd = export.open_data(file, true, false).unwrap();
            export
                .register_open(
                    client,
                    OpenOwner::Wire(b"owner".as_slice().into()),
                    file,
                    share,
                    fd,
                    None,
                )
                .unwrap()
        };
        let (first, _) = register(&mut export, 1, read);
        assert_eq!(register(&mut export, 1, deny_write), (first, 2));
        assert_eq!(export.opens_for(file).count(), 1);
        assert_eq!(
            export.check_share(file, write),
            Err(nfsstat4_NFS4ERR_SHARE_DENIED)
        );
        export.check_share(other, write).unwrap();
        export.downgrade(first, read).unwrap();
        export.check_share(file, write).unwrap();

        let (second, _) = register(&mut export, 2, deny_write);
        export.remove(ROOT, b"file").unwrap();
        export.expire_clients(&[1]);
        assert_eq!(export.opens_for(file).count(), 1);
        assert_eq!(
            export.check_share(file, write),
            Err(nfsstat4_NFS4ERR_SHARE_DENIED)
        );
        assert!(export.nodes.contains_key(&file));
        export.close_state(file, second).unwrap();
        assert!(!export.has_file_state(file));
        assert!(!export.nodes.contains_key(&file));
    }

    #[test]
    fn metadata_listing_and_expired_open_release_descriptors() {
        let fixture = Fixture::new();
        std::fs::write(fixture.0.join("file"), b"payload").unwrap();
        let mut export = Export::open(&fixture.0, true).unwrap();
        let requested = bitmap4 {
            bitmap4_len: 0,
            map: [0; 3],
        };
        let entry = export
            .directory_entry(
                ROOT,
                b"file",
                DirectoryHandles::Omit,
                requested,
                false,
                false,
            )
            .unwrap();
        assert_eq!(entry.metadata.len(), 7);
        assert_eq!(export.nodes.len(), 1);

        let wire = export
            .directory_entry(
                ROOT,
                b"file",
                DirectoryHandles::Recoverable,
                requested,
                false,
                false,
            )
            .unwrap()
            .wire;
        let handle = export.resolve_handle(wire).unwrap();
        let opened = export.open_data(handle, true, false).unwrap();
        export
            .register_open(
                42,
                OpenOwner::Wire(b"owner".as_slice().into()),
                handle,
                Share { access: 1, deny: 0 },
                opened,
                None,
            )
            .unwrap();
        export.remove(ROOT, b"file").unwrap();
        assert_eq!(
            export
                .open_data(handle, true, false)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::ESTALE)
        );
        let data = export.opens.values().next().unwrap().read.as_ref().unwrap();
        assert_eq!(data.metadata().unwrap().len(), 7);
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
    fn lookup_rechecks_cached_names_without_following_replacements() {
        let fixture = Fixture::new();
        let mut export = Export::open(&fixture.0, true).unwrap();
        let path = fixture.0.join("file");
        std::fs::write(&path, b"original").unwrap();
        let original = export.lookup(ROOT, b"file").unwrap();
        assert_eq!(export.lookup(ROOT, b"file").unwrap(), original);
        std::fs::rename(&path, fixture.0.join("old")).unwrap();
        assert_eq!(
            export.lookup(ROOT, b"file").unwrap_err().raw_os_error(),
            Some(libc::ENOENT)
        );
        std::os::unix::fs::symlink("old", &path).unwrap();
        let link = export.lookup(ROOT, b"file").unwrap();
        assert_ne!(link, original);
        assert_eq!(export.lookup(ROOT, b"file").unwrap(), link);
        assert_eq!(export.read_link(link).unwrap(), b"old");
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"new").unwrap();
        let new = export.lookup(ROOT, b"file").unwrap();
        assert_ne!(new, original);
        assert_eq!(export.lookup(ROOT, b"old").unwrap(), original);
        export.evict_handle(new);
        let repinned = export.lookup(ROOT, b"file").unwrap();
        assert_ne!(repinned, new);
        assert_eq!(export.attributes(repinned).unwrap().1.len(), 3);
    }

    #[test]
    fn exclusive_create_shares_only_parent_barriers_and_preserves_successful_prefix() {
        let fixture = Fixture::new();
        std::fs::create_dir(fixture.0.join("sub")).unwrap();
        let mut export = Export::open(&fixture.0, true).unwrap();
        let sub = export.lookup(ROOT, b"sub").unwrap();
        let mut sync = CreateSync {
            batch: true,
            ..CreateSync::default()
        };
        let attrs = CreationAttrs {
            mode: 0o600,
            ..CreationAttrs::default()
        };
        for (parent, name) in [(ROOT, b"a"), (ROOT, b"b"), (sub, b"c")] {
            let (_, created, _) = export
                .create_exclusive(parent, name, attrs, *b"verifier", [0; 3], &mut sync)
                .unwrap();
            assert!(created.is_some());
        }
        sync.batch = false;
        let first_fd = sync.parents[&ROOT].as_raw_fd();
        export
            .create_exclusive(ROOT, b"last", attrs, *b"verifier", [0; 3], &mut sync)
            .unwrap();
        assert_eq!(sync.parents[&ROOT].as_raw_fd(), first_fd);
        assert_eq!(sync.parents.len(), 2);
        assert_eq!(
            export
                .create_exclusive(ROOT, b"a", attrs, *b"conflict", [0; 3], &mut sync,)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EEXIST)
        );
        assert_eq!(sync.parents.len(), 2);
        sync.finish().unwrap();
        assert!(sync.parents.is_empty());
        let mut reopened = Export::open(&fixture.0, true).unwrap();
        let (_, created, _) = reopened
            .create_exclusive(ROOT, b"a", attrs, *b"verifier", [0; 3], &mut sync)
            .unwrap();
        assert!(created.is_none());
        assert!(sync.parents.is_empty());
    }

    #[test]
    fn resource_pressure_releases_prepared_files_before_retry() {
        let fixture = Fixture::new();
        let mut sync = CreateSync::default();
        for code in [
            libc::EMFILE,
            libc::ENFILE,
            libc::ENOSPC,
            libc::EDQUOT,
            libc::EIO,
        ] {
            let file = File::open(&fixture.0).unwrap();
            let fd = file.as_raw_fd();
            sync.prepared.push_back((ROOT, *b"verifier", file));
            let mut attempts = 0;
            let result = sync.with_headroom(|| {
                attempts += 1;
                Err::<(), _>(io::Error::from_raw_os_error(code))
            });
            assert_eq!(result.unwrap_err().raw_os_error(), Some(code));
            if code == libc::EIO {
                assert_eq!(attempts, 1);
                assert_eq!(sync.prepared[0].2.as_raw_fd(), fd);
            } else {
                assert_eq!(attempts, 2);
                assert!(sync.prepared.is_empty());
            }
        }
    }

    #[test]
    fn prepared_verifiers_stay_private_until_their_open() {
        let fixture = Fixture::new();
        let mut export = Export::open(&fixture.0, true).unwrap();
        let mut sync = CreateSync {
            batch: true,
            future: vec![*b"verifier", *b"unused!!"],
            ..CreateSync::default()
        };
        let attrs = CreationAttrs {
            mode: 0o600,
            ..CreationAttrs::default()
        };
        export
            .create_exclusive(ROOT, b"a", attrs, *b"original", [0; 3], &mut sync)
            .unwrap();
        assert_eq!(sync.prepared.len(), 2);
        let inode = sync.prepared[0].2.metadata().unwrap();
        assert_eq!(inode.nlink(), 0);
        assert_eq!(std::fs::read_dir(&fixture.0).unwrap().count(), 1);
        let (_, created, _) = export
            .create_exclusive(ROOT, b"b", attrs, *b"verifier", [0; 3], &mut sync)
            .unwrap();
        assert_eq!(created.unwrap().metadata().unwrap().ino(), inode.ino());
        assert_eq!(sync.prepared.len(), 1);
        // Simulate an error before the next OPEN. Only the successful prefix
        // can be visible, and its verifier must survive a restart.
        sync.finish().unwrap();
        assert!(sync.prepared.is_empty());
        assert_eq!(std::fs::read_dir(&fixture.0).unwrap().count(), 2);
        let mut reopened = Export::open(&fixture.0, true).unwrap();
        let (_, created, _) = reopened
            .create_exclusive(ROOT, b"b", attrs, *b"verifier", [0; 3], &mut sync)
            .unwrap();
        assert!(created.is_none());
    }

    #[test]
    fn prepared_create_respects_replacement_and_inheritance_changes() {
        let fixture = Fixture::new();
        let mut export = Export::open(&fixture.0, true).unwrap();
        let mut sync = CreateSync {
            batch: true,
            future: vec![*b"verifier", *b"lastfile"],
            ..CreateSync::default()
        };
        let attrs = CreationAttrs {
            mode: 0o600,
            ..CreationAttrs::default()
        };
        export
            .create_exclusive(ROOT, b"a", attrs, *b"original", [0; 3], &mut sync)
            .unwrap();
        let pin = sync.prepared[0].2.try_clone().unwrap();
        std::fs::set_permissions(&fixture.0, std::fs::Permissions::from_mode(0o2700)).unwrap();
        export
            .create_exclusive(ROOT, b"b", attrs, *b"verifier", [0; 3], &mut sync)
            .unwrap();
        assert_eq!(pin.metadata().unwrap().nlink(), 0);
        assert!(sync.prepared.is_empty());
        sync.finish().unwrap();

        std::fs::set_permissions(&fixture.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        sync.future.push(*b"lastfile");
        export
            .create_exclusive(ROOT, b"c", attrs, *b"another!", [0; 3], &mut sync)
            .unwrap();
        assert_eq!(sync.prepared.len(), 1);
        std::fs::write(fixture.0.join("d"), b"winner").unwrap();
        assert_eq!(
            export
                .create_exclusive(ROOT, b"d", attrs, *b"lastfile", [0; 3], &mut sync)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EEXIST)
        );
        sync.finish().unwrap();
        assert_eq!(std::fs::read(fixture.0.join("d")).unwrap(), b"winner");
    }

    #[test]
    fn failed_directory_barrier_is_reported() {
        let fixture = Fixture::new();
        let mut sync = CreateSync::default();
        // O_PATH pins support lookup but deliberately cannot be synced.
        sync.parents
            .insert(ROOT, open_directory(&fixture.0).unwrap());
        assert_eq!(sync.finish().unwrap_err().raw_os_error(), Some(libc::EBADF));
    }

    #[test]
    fn exclusive_create_rejects_removed_parent() {
        let fixture = Fixture::new();
        std::fs::create_dir(fixture.0.join("sub")).unwrap();
        let mut export = Export::open(&fixture.0, true).unwrap();
        let sub = export.lookup(ROOT, b"sub").unwrap();
        std::fs::remove_dir(fixture.0.join("sub")).unwrap();
        let mut sync = CreateSync {
            batch: true,
            ..CreateSync::default()
        };
        let error = export
            .create_exclusive(
                sub,
                b"file",
                CreationAttrs::default(),
                *b"verifier",
                [0; 3],
                &mut sync,
            )
            .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ESTALE));
        assert!(sync.parents.is_empty());
    }

    #[test]
    fn exclusive_verifier_survives_reopening_the_export() {
        let fixture = Fixture::new();
        let verifier = *b"verifier";
        let requested = [1 << 4, 1 << 1, 0];
        let (original_inode, stored) = {
            let mut export = Export::open(&fixture.0, true).unwrap();
            let (handle, file, attrs) = export
                .create_exclusive(
                    ROOT,
                    b"file",
                    CreationAttrs {
                        mode: 0o440,
                        size: Some(4),
                        ..CreationAttrs::default()
                    },
                    verifier,
                    requested,
                    &mut CreateSync::default(),
                )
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
            .create_exclusive(
                ROOT,
                b"file",
                CreationAttrs {
                    mode: 0o777,
                    size: Some(0),
                    ..CreationAttrs::default()
                },
                verifier,
                [0; 3],
                &mut CreateSync::default(),
            )
            .unwrap();
        assert!(file.is_none());
        assert_eq!(attrs, requested);
        let metadata = export.file(handle).unwrap().metadata().unwrap();
        assert_eq!(metadata.ino(), original_inode);
        assert_eq!(metadata.mode() & 0o777, 0o440);
        assert_eq!(metadata.len(), 4);
        let error = export
            .create_exclusive(
                ROOT,
                b"file",
                CreationAttrs {
                    mode: 0o600,
                    ..CreationAttrs::default()
                },
                *b"newverif",
                [0; 3],
                &mut CreateSync::default(),
            )
            .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EEXIST));
    }
}
