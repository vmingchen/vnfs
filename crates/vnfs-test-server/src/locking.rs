//! Advisory NFS byte-range locks and the durable recovery ledger.
use std::cmp::Ordering;
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::Result as IoResult;
use std::io::{self, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread::{self, Thread};
use std::time::{Duration, Instant};

use nfsv41_sys::{nfsstat4, nfsstat4_NFS4ERR_BAD_STATEID, nfsstat4_NFS4ERR_OLD_STATEID};
use serde::{Deserialize, Serialize};

pub type StateKey = [u8; 12];

fn compare_state_sequences(received: u32, current: u32) -> Ordering {
    // Stateid sequence numbers are compared in wrapping 32-bit order.
    received.wrapping_sub(current).cast_signed().cmp(&0)
}

pub fn check_state_sequence(received: u32, current: u32) -> Result<(), nfsstat4> {
    match compare_state_sequences(received, current) {
        Ordering::Less => Err(nfsstat4_NFS4ERR_OLD_STATEID),
        Ordering::Equal => Ok(()),
        Ordering::Greater => Err(nfsstat4_NFS4ERR_BAD_STATEID),
    }
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct ClientIdentity {
    pub owner: Vec<u8>,
    pub verifier: [u8; 8],
    // Ledgers written before NFSv4.0 support contain only session clients.
    #[serde(default)]
    pub legacy: bool,
}

impl ClientIdentity {
    pub fn supersedes(&self, prior: &Self) -> bool {
        self.legacy == prior.legacy && self.owner == prior.owner && self.verifier != prior.verifier
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Range {
    pub first: u64,
    pub last: u64,
    pub write: bool,
}

impl Range {
    pub fn new(first: u64, length: u64, write: bool) -> Option<Self> {
        let last = match length {
            0 => return None,
            u64::MAX => u64::MAX,
            _ => first.checked_add(length)? - 1,
        };
        Some(Self { first, last, write })
    }

    pub(crate) fn for_backing_lock(mut self) -> Option<Self> {
        let maximum = libc::off_t::MAX as u64;
        if self.first > maximum || self.first > self.last {
            return None;
        }
        // A zero-length Linux flock covers the signed offset space through EOF.
        // Keep its logical range unbounded so LOCKU cannot leave an unreachable tail.
        if self.last >= maximum {
            self.last = u64::MAX;
        }
        Some(self)
    }

    pub fn overlaps(self, other: Self) -> bool {
        self.first <= other.last && other.first <= self.last
    }

    pub fn contains(self, other: Self) -> bool {
        self.write == other.write && self.first <= other.first && self.last >= other.last
    }

    pub fn length(self) -> u64 {
        if self.last == u64::MAX {
            u64::MAX
        } else {
            self.last - self.first + 1
        }
    }

    pub fn subtract(self, removed: Self, out: &mut Vec<Self>) {
        if !self.overlaps(removed) {
            out.push(self);
            return;
        }
        if self.first < removed.first {
            out.push(Self {
                last: removed.first - 1,
                ..self
            });
        }
        if self.last > removed.last {
            out.push(Self {
                first: removed.last + 1,
                ..self
            });
        }
    }
}

fn backing_range(range: Range, unlock: bool) -> libc::flock {
    libc::flock {
        l_type: if unlock {
            libc::F_UNLCK
        } else if range.write {
            libc::F_WRLCK
        } else {
            libc::F_RDLCK
        } as _,
        l_whence: libc::SEEK_SET as _,
        l_start: range.first as libc::off_t,
        // Linux represents the rest of the signed offset space as length zero.
        l_len: if range.last >= libc::off_t::MAX as u64 {
            0
        } else {
            range.length() as libc::off_t
        },
        l_pid: 0,
    }
}

fn backing_fcntl(file: &File, command: libc::c_int, range: &mut libc::flock) -> IoResult<()> {
    loop {
        // SAFETY: The descriptor and initialized flock are live. Both OFD
        // commands take a pointer to flock as the third argument.
        if unsafe { libc::fcntl(file.as_raw_fd(), command, &raw mut *range) } != -1 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

pub(crate) fn set_backing_lock(file: &File, range: Range, unlock: bool) -> IoResult<()> {
    backing_fcntl(file, libc::F_OFD_SETLK, &mut backing_range(range, unlock))
}

pub(crate) fn query_backing_lock(file: &File, range: Range) -> IoResult<Option<Range>> {
    let mut held = backing_range(range, false);
    backing_fcntl(file, libc::F_OFD_GETLK, &mut held)?;
    if libc::c_int::from(held.l_type) == libc::F_UNLCK {
        return Ok(None);
    }
    let length = if held.l_len == 0 {
        u64::MAX
    } else {
        held.l_len as u64
    };
    Ok(Some(
        Range::new(
            held.l_start as u64,
            length,
            libc::c_int::from(held.l_type) == libc::F_WRLCK,
        )
        .unwrap_or(range),
    ))
}

pub(crate) fn backing_conflict(file: &File, range: Range) -> Range {
    // A local owner can release its lock between SETLK and GETLK.
    query_backing_lock(file, range)
        .ok()
        .flatten()
        .unwrap_or(range)
}

static LOCK_NOTIFIER: OnceLock<Thread> = OnceLock::new();

pub(crate) fn start_lock_notifier() -> IoResult<()> {
    let worker = thread::Builder::new()
        .name("nfs-lock-notifier".into())
        .spawn(|| {
            loop {
                thread::park();
                loop {
                    drop(crate::sessions_and_reap());
                    let (next_check, deliveries) = crate::EXPORT
                        .get()
                        .unwrap()
                        .write()
                        .unwrap()
                        .poll_lock_waiters();
                    for delivery in deliveries {
                        delivery.start();
                    }
                    let Some(delay) = next_check else {
                        break;
                    };
                    thread::park_timeout(delay);
                }
            }
        })?;
    LOCK_NOTIFIER.set(worker.thread().clone()).unwrap();
    wake_lock_notifier();
    Ok(())
}

pub(crate) fn wake_lock_notifier() {
    if let Some(worker) = LOCK_NOTIFIER.get() {
        worker.unpark();
    }
}

pub fn replace_range(ranges: &mut Vec<Range>, range: Range, acquire: bool) {
    let mut updated = Vec::with_capacity(ranges.len() + 1);
    for &old in ranges.iter() {
        old.subtract(range, &mut updated);
    }
    if acquire {
        updated.push(range);
    }
    updated.sort_unstable_by_key(|range| range.first);
    ranges.clear();
    for range in updated {
        if let Some(previous) = ranges.last_mut()
            && previous.write == range.write
            && previous.last.checked_add(1) == Some(range.first)
        {
            previous.last = range.last;
        } else {
            ranges.push(range);
        }
    }
}

// Keep existing wire owners as byte arrays in the ledger. A group owner
// has a distinct representation even when a client sends the same serial.
#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum OpenOwner {
    Wire(Box<[u8]>),
    Group { group: u64 },
}

impl OpenOwner {
    pub fn wire(&self) -> Option<&[u8]> {
        match self {
            Self::Wire(bytes) => Some(bytes),
            Self::Group { .. } => None,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Grant {
    pub client: ClientIdentity,
    pub file: Vec<u8>,
    pub owner: OpenOwner,
    pub share: u16,
    pub locks: Vec<(Vec<u8>, Range)>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct DelegationGrant {
    pub client: ClientIdentity,
    pub file: Vec<u8>,
    pub write: bool,
    #[serde(default)]
    pub timestamps: bool,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct LayoutGrant {
    pub client: ClientIdentity,
    pub file: Vec<u8>,
    pub key: StateKey,
    pub sequence: u32,
    pub ranges: Vec<Range>,
}

impl LayoutGrant {
    pub fn matches_reclaim(
        &self,
        client: &ClientIdentity,
        file: &[u8],
        (key, sequence): (StateKey, u32),
    ) -> bool {
        self.client == *client
            && self.file == file
            && self.key == key
            && sequence != 0
            && !compare_state_sequences(sequence, self.sequence).is_gt()
    }
}

#[derive(Deserialize, Serialize)]
struct Ledger {
    version: u32,
    root: Vec<u8>,
    grants: Vec<Grant>,
    #[serde(default)]
    delegations: Vec<DelegationGrant>,
    #[serde(default)]
    layouts: Vec<LayoutGrant>,
    lease_seconds: u32,
}

pub struct Recovery {
    directory: PathBuf,
    _lock: File,
    root: Vec<u8>,
    pub previous: Vec<Grant>,
    pub previous_delegations: Vec<DelegationGrant>,
    pub previous_layouts: Vec<LayoutGrant>,
    pub awaiting_completion: HashSet<ClientIdentity>,
    deadline: Option<Instant>,
    lease_seconds: u32,
    previous_lease: u32,
}

impl Recovery {
    pub fn open(
        directory: &Path,
        root: &[u8],
        lease_seconds: u32,
        grace_seconds: u32,
    ) -> IoResult<Self> {
        let metadata = fs::symlink_metadata(directory)?;
        if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::other(
                "recovery state requires a private directory",
            ));
        }
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(directory.join("state.lock"))?;
        // SAFETY: The nonblocking flock is held by the owned descriptor until shutdown.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == -1 {
            return Err(io::Error::last_os_error());
        }
        let (previous, previous_delegations, previous_layouts, previous_lease) =
            match OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW)
                .open(directory.join("state.json"))
            {
                Ok(file) => {
                    if file.metadata()?.len() > 64 * 1024 * 1024 {
                        return Err(io::Error::other("recovery ledger exceeds 64 MiB"));
                    }
                    let mut ledger: Ledger = serde_json::from_reader(BufReader::new(file))?;
                    if ledger.version != 1 || ledger.root != root {
                        return Err(io::Error::other(
                            "recovery ledger belongs to another export or version",
                        ));
                    }
                    if !(1..=600).contains(&ledger.lease_seconds) {
                        return Err(io::Error::other("invalid recovery ledger lease"));
                    }
                    // Private group owners cannot issue CLAIM_PREVIOUS. Exclude
                    // both compact IDs and older oversized names before computing
                    // grace and the clients expected to complete reclaim.
                    ledger.grants.retain(|grant| {
                        grant.owner.wire().is_some_and(|name| {
                            name.len() <= nfsv41_sys::NFS4_OPAQUE_LIMIT as usize
                        })
                    });
                    for grant in &mut ledger.grants {
                        grant.locks.retain_mut(|(_, range)| {
                            if let Some(normalized) = range.for_backing_lock() {
                                *range = normalized;
                                true
                            } else {
                                false
                            }
                        });
                    }
                    (
                        ledger.grants,
                        ledger.delegations,
                        ledger.layouts,
                        ledger.lease_seconds,
                    )
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    (Vec::new(), Vec::new(), Vec::new(), lease_seconds)
                }
                Err(error) => return Err(error),
            };
        let deadline = (!previous.is_empty()
            || !previous_delegations.is_empty()
            || !previous_layouts.is_empty())
        .then(|| {
            let seconds = grace_seconds.max(lease_seconds).max(previous_lease);
            Instant::now() + Duration::from_secs(seconds.into())
        });
        let awaiting_completion = previous
            .iter()
            .map(|grant| grant.client.clone())
            .chain(
                previous_delegations
                    .iter()
                    .map(|grant| grant.client.clone()),
            )
            .chain(previous_layouts.iter().map(|grant| grant.client.clone()))
            .collect();
        Ok(Self {
            directory: directory.into(),
            _lock: lock,
            root: root.into(),
            previous,
            previous_delegations,
            previous_layouts,
            awaiting_completion,
            deadline,
            lease_seconds,
            previous_lease,
        })
    }

    pub fn in_grace(&self) -> bool {
        self.deadline.is_some()
    }

    pub fn grace_expired(&self) -> bool {
        self.deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
    }

    pub fn end_grace(&mut self) {
        self.deadline = None;
        self.previous.clear();
        self.previous_delegations.clear();
        self.previous_layouts.clear();
    }

    pub fn save(
        &mut self,
        mut grants: Vec<Grant>,
        mut delegations: Vec<DelegationGrant>,
        mut layouts: Vec<LayoutGrant>,
    ) -> IoResult<()> {
        let in_grace = self.in_grace();
        if in_grace {
            grants.extend(
                self.previous
                    .iter()
                    .filter(|grant| grant.share != 0 || !grant.locks.is_empty())
                    .cloned(),
            );
            delegations.extend(self.previous_delegations.iter().cloned());
            layouts.extend(self.previous_layouts.iter().cloned());
        } else {
            self.previous.clear();
            self.previous_delegations.clear();
            self.previous_layouts.clear();
        }
        let lease_seconds = if in_grace {
            self.lease_seconds.max(self.previous_lease)
        } else {
            self.lease_seconds
        };
        self.write(grants, delegations, layouts, lease_seconds)
    }

    fn write(
        &self,
        grants: Vec<Grant>,
        delegations: Vec<DelegationGrant>,
        layouts: Vec<LayoutGrant>,
        lease_seconds: u32,
    ) -> IoResult<()> {
        let contents = serde_json::to_vec(&Ledger {
            version: 1,
            root: self.root.clone(),
            grants,
            delegations,
            layouts,
            lease_seconds,
        })?;
        if contents.len() > 64 * 1024 * 1024 {
            return Err(io::Error::other("recovery ledger exceeds 64 MiB"));
        }
        let temporary = self.directory.join("state.next");
        let mut file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&temporary)?;
        file.write_all(&contents)?;
        file.sync_all()?;
        fs::rename(temporary, self.directory.join("state.json"))?;
        File::open(&self.directory)?.sync_all()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_distinguishes_group_ids_from_existing_wire_owners() {
        let group = OpenOwner::Group { group: 42 };
        let encoded = serde_json::to_string(&group).unwrap();
        assert_eq!(encoded, r#"{"group":42}"#);
        assert!(serde_json::from_str::<OpenOwner>(&encoded).unwrap() == group);
        for bytes in ["[]", "[42]", "[0,0,0,0,0,0,0,42]"] {
            let wire: OpenOwner = serde_json::from_str(bytes).unwrap();
            assert!(wire != group && wire.wire().is_some());
            assert_eq!(serde_json::to_string(&wire).unwrap(), bytes);
        }
    }

    #[test]
    fn old_recovery_identity_defaults_to_a_session_client() {
        let old: ClientIdentity =
            serde_json::from_str(r#"{"owner":[97],"verifier":[0,0,0,0,0,0,0,0]}"#).unwrap();
        assert!(!old.legacy);
        let replacement = ClientIdentity {
            verifier: [1; 8],
            ..old.clone()
        };
        assert!(replacement.supersedes(&old));
        let legacy = ClientIdentity {
            legacy: true,
            ..replacement
        };
        assert!(!legacy.supersedes(&old));
    }

    #[test]
    fn lock_conversion_and_unlock_split_ranges_without_losing_neighbors() {
        let mut ranges = vec![Range::new(0, u64::MAX, false).unwrap()];
        replace_range(&mut ranges, Range::new(4, 8, true).unwrap(), true);
        replace_range(&mut ranges, Range::new(6, 3, true).unwrap(), false);
        assert_eq!(
            ranges,
            [
                Range::new(0, 4, false).unwrap(),
                Range::new(4, 2, true).unwrap(),
                Range::new(9, 3, true).unwrap(),
                Range::new(12, u64::MAX, false).unwrap(),
            ]
        );
    }
}
