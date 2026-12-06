//! Advisory NFS byte-range locks and the durable recovery ledger.
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

pub type StateKey = [u8; 12];

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub struct ClientIdentity {
    pub owner: Vec<u8>,
    pub verifier: [u8; 8],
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

#[derive(Clone, Deserialize, Serialize)]
pub struct Grant {
    pub client: ClientIdentity,
    pub file: Vec<u8>,
    pub owner: Vec<u8>,
    pub share: u16,
    pub locks: Vec<(Vec<u8>, Range)>,
}

#[derive(Deserialize, Serialize)]
struct Ledger {
    version: u32,
    root: Vec<u8>,
    grants: Vec<Grant>,
    lease_seconds: u32,
}

pub struct Recovery {
    directory: PathBuf,
    _lock: File,
    root: Vec<u8>,
    pub previous: Vec<Grant>,
    pub awaiting_completion: HashSet<ClientIdentity>,
    deadline: Option<Instant>,
    lease_seconds: u32,
    previous_lease: u32,
}

impl Recovery {
    pub fn open(directory: &Path, root: &[u8], grace: Duration) -> io::Result<Self> {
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
        let lease_seconds = grace.as_secs() as u32;
        let (previous, previous_lease) = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(directory.join("state.json"))
        {
            Ok(file) => {
                if file.metadata()?.len() > 64 * 1024 * 1024 {
                    return Err(io::Error::other("recovery ledger exceeds 64 MiB"));
                }
                let ledger: Ledger = serde_json::from_reader(BufReader::new(file))?;
                if ledger.version != 1 || ledger.root != root {
                    return Err(io::Error::other(
                        "recovery ledger belongs to another export or version",
                    ));
                }
                if !(1..=600).contains(&ledger.lease_seconds) {
                    return Err(io::Error::other("invalid recovery ledger lease"));
                }
                (ledger.grants, ledger.lease_seconds)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => (Vec::new(), lease_seconds),
            Err(error) => return Err(error),
        };
        let deadline = (!previous.is_empty()).then(|| {
            Instant::now() + Duration::from_secs(lease_seconds.max(previous_lease).into())
        });
        let awaiting_completion = previous.iter().map(|grant| grant.client.clone()).collect();
        Ok(Self {
            directory: directory.into(),
            _lock: lock,
            root: root.into(),
            previous,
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
    }

    pub fn save(&mut self, mut grants: Vec<Grant>) -> io::Result<()> {
        let in_grace = self.in_grace();
        if in_grace {
            grants.extend(
                self.previous
                    .iter()
                    .filter(|grant| grant.share != 0 || !grant.locks.is_empty())
                    .cloned(),
            );
        } else {
            self.previous.clear();
        }
        let lease_seconds = if in_grace {
            self.lease_seconds.max(self.previous_lease)
        } else {
            self.lease_seconds
        };
        self.write(grants, lease_seconds)
    }

    fn write(&self, grants: Vec<Grant>, lease_seconds: u32) -> io::Result<()> {
        let contents = serde_json::to_vec(&Ledger {
            version: 1,
            root: self.root.clone(),
            grants,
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
