use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use nfsv41_sys::*;

use crate::export::{Handle, WireHandle};
use crate::locking::{Range, StateKey, check_state_sequence, replace_range};
use crate::operations::Words;
use crate::recall::{Callback, Kind, Recall};

pub const FILE_LAYOUT: layouttype4 = layouttype4_LAYOUT4_NFSV4_1_FILES;
pub const STRIPE_SIZE: u32 = 1024 * 1024;
const LAYOUT_LIMIT: usize = 8192;
const SEGMENT_LIMIT: usize = 256;

pub static DEVICE: OnceLock<Device> = OnceLock::new();

pub struct Device {
    pub id: [u8; 16],
    pub verifier: [u8; 8],
    address: SocketAddr,
}

impl Device {
    pub fn new(address: SocketAddr, verifier: [u8; 8]) -> Self {
        let mut id = [0; 16];
        id[..8].copy_from_slice(b"vnfsfile");
        id[8..].copy_from_slice(&verifier);
        Self {
            id,
            verifier,
            address,
        }
    }

    pub fn addresses(&self, out: &mut Words) {
        let mut address = Words::default();
        address.word(1); // One stripe index.
        address.word(0);
        address.word(1); // One data server.
        address.word(1); // One path to the server.
        address.opaque(if self.address.is_ipv4() {
            b"tcp"
        } else {
            b"tcp6"
        });
        let [high, low] = self.address.port().to_be_bytes();
        address.opaque(format!("{}.{high}.{low}", self.address.ip()).as_bytes());
        out.word(FILE_LAYOUT);
        out.opaque(&address.0);
        out.word(0); // No device notifications.
    }

    pub fn layout(&self, out: &mut Words, file: &WireHandle, range: Range) {
        let mut body = Words::default();
        body.0.extend(self.id);
        body.word(STRIPE_SIZE);
        body.word(0); // First stripe index.
        body.wide(0); // Pattern offset.
        body.word(1); // One filehandle, used by both server roles.
        body.opaque(file);
        out.wide(range.first);
        out.wide(range.length());
        out.word(if range.write {
            layoutiomode4_LAYOUTIOMODE4_RW
        } else {
            layoutiomode4_LAYOUTIOMODE4_READ
        });
        out.word(FILE_LAYOUT);
        out.opaque(&body.0);
    }
}

pub fn check_type(kind: layouttype4) -> Result<(), nfsstat4> {
    if kind == FILE_LAYOUT {
        Ok(())
    } else {
        Err(nfsstat4_NFS4ERR_UNKNOWN_LAYOUTTYPE)
    }
}

pub fn check_mode(mode: layoutiomode4) -> Result<Option<bool>, nfsstat4> {
    #[allow(non_upper_case_globals)]
    match mode {
        layoutiomode4_LAYOUTIOMODE4_READ => Ok(Some(false)),
        layoutiomode4_LAYOUTIOMODE4_RW => Ok(Some(true)),
        layoutiomode4_LAYOUTIOMODE4_ANY => Ok(None),
        _ => Err(nfsstat4_NFS4ERR_BADIOMODE),
    }
}

pub struct Layout {
    pub key: StateKey,
    pub sequence: u32,
    pub ranges: Vec<Range>,
    callback: Option<Callback>,
    recall: Option<(Instant, u32)>,
}

impl Layout {
    pub fn check_state(&self, key: StateKey, sequence: u32) -> Result<(), nfsstat4> {
        if self.key != key || sequence == 0 {
            return Err(nfsstat4_NFS4ERR_BAD_STATEID);
        }
        check_state_sequence(sequence, self.sequence)
    }

    pub fn check_return_state(&self, key: StateKey, sequence: u32) -> Result<(), nfsstat4> {
        // A return or flush can already be in flight with the pre-recall
        // stateid when the server publishes the new recall sequence.
        if self.key == key
            && self
                .recall
                .is_some_and(|(_, previous)| previous == sequence)
        {
            return Ok(());
        }
        self.check_state(key, sequence)
    }

    pub fn covers(&self, range: Range) -> bool {
        if range.write {
            return self.ranges.iter().any(|record| record.contains(range));
        }
        self.ranges
            .iter()
            .any(|record| record.first <= range.first && record.last >= range.last)
    }

    fn update(&mut self, range: Range, add: bool, mode: Option<bool>) -> Result<(), nfsstat4> {
        let ranges = [false, true]
            .into_iter()
            .flat_map(|write| {
                let mut ranges: Vec<_> = self
                    .ranges
                    .iter()
                    .copied()
                    .filter(|r| r.write == write)
                    .collect();
                if mode.is_none_or(|mode| mode == write) {
                    replace_range(&mut ranges, Range { write, ..range }, add);
                }
                ranges
            })
            .collect::<Vec<_>>();
        if ranges.len() > SEGMENT_LIMIT {
            return Err(nfsstat4_NFS4ERR_RESOURCE);
        }
        self.ranges = ranges;
        self.sequence = self.sequence.wrapping_add(1).max(1);
        Ok(())
    }
}

#[derive(Default)]
pub struct Layouts {
    entries: HashMap<(u64, Handle), Layout>,
    revoked: HashMap<StateKey, u64>,
}

impl Layouts {
    pub fn get(&self, client: u64, file: Handle) -> Option<&Layout> {
        self.entries.get(&(client, file))
    }

    pub fn grant(
        &mut self,
        client: u64,
        file: Handle,
        range: Range,
        new_key: Option<StateKey>,
        callback: Option<Callback>,
    ) -> Result<(StateKey, u32), nfsstat4> {
        if self.is_recalling(file) {
            return Err(nfsstat4_NFS4ERR_RECALLCONFLICT);
        }
        if let Some(layout) = self.entries.get_mut(&(client, file)) {
            layout.update(range, true, Some(range.write))?;
            if callback.is_some() {
                layout.callback = callback;
            }
            return Ok((layout.key, layout.sequence));
        }
        if self.entries.len() + self.revoked.len() >= LAYOUT_LIMIT {
            return Err(nfsstat4_NFS4ERR_RESOURCE);
        }
        let key = new_key.ok_or(nfsstat4_NFS4ERR_RESOURCE)?;
        self.entries.insert(
            (client, file),
            Layout {
                key,
                sequence: 1,
                ranges: vec![range],
                callback,
                recall: None,
            },
        );
        Ok((key, 1))
    }

    pub fn return_file(
        &mut self,
        client: u64,
        file: Handle,
        state: (StateKey, u32),
        range: Range,
        mode: Option<bool>,
    ) -> Result<Option<(StateKey, u32)>, nfsstat4> {
        let layout = self
            .entries
            .get_mut(&(client, file))
            .ok_or(nfsstat4_NFS4ERR_BAD_STATEID)?;
        layout.check_return_state(state.0, state.1)?;
        layout.update(range, false, mode)?;
        if layout.ranges.is_empty() {
            self.entries.remove(&(client, file));
            Ok(None)
        } else {
            Ok(Some((layout.key, layout.sequence)))
        }
    }

    pub fn return_matching(
        &mut self,
        client: u64,
        mode: Option<bool>,
        mut matches: impl FnMut(Handle) -> bool,
    ) {
        self.entries.retain(|&(owner, handle), layout| {
            if owner == client && matches(handle) {
                layout
                    .ranges
                    .retain(|range| mode.is_some_and(|write| write != range.write));
            }
            !layout.ranges.is_empty()
        });
    }

    pub fn close(&mut self, client: u64, handle: Handle) {
        self.entries.remove(&(client, handle));
    }

    pub fn is_recalling(&self, handle: Handle) -> bool {
        self.entries
            .iter()
            .any(|((_, file), layout)| *file == handle && layout.recall.is_some())
    }

    pub fn recall_file(
        &mut self,
        handle: Handle,
        wire: WireHandle,
        pending: &mut Vec<Recall>,
    ) -> (bool, bool) {
        let now = Instant::now();
        let mut blocked = false;
        let mut changed = false;
        self.entries.retain(|&(client, file), layout| {
            if file != handle {
                return true;
            }
            if let Some((deadline, _)) = layout.recall {
                if now >= deadline {
                    self.revoked.insert(layout.key, client);
                    changed = true;
                    return false;
                }
            } else {
                let previous = layout.sequence;
                layout.sequence = previous.wrapping_add(1).max(1);
                layout.recall = Some((
                    now + Duration::from_secs(crate::session::lease_seconds().into()),
                    previous,
                ));
                changed = true;
                if let Some(callback) = &layout.callback {
                    pending.push(Recall {
                        callback: callback.clone(),
                        generation: callback.generation(),
                        file: wire,
                        state: layout.key,
                        sequence: layout.sequence,
                        kind: Kind::Layout,
                    });
                }
            }
            blocked = true;
            true
        });
        (blocked, changed)
    }

    pub fn has_recall(&self, id: stateid4) -> bool {
        let key = id.other.map(|byte| byte.to_ne_bytes()[0]);
        let now = Instant::now();
        self.entries.values().any(|layout| {
            layout.key == key
                && layout.sequence == id.seqid
                && layout.recall.is_some_and(|(deadline, _)| deadline > now)
        })
    }

    pub fn no_matching_layout(&mut self, id: stateid4) -> bool {
        let key = id.other.map(|byte| byte.to_ne_bytes()[0]);
        let count = self.entries.len();
        self.entries.retain(|_, layout| {
            layout.key != key || layout.sequence != id.seqid || layout.recall.is_none()
        });
        self.entries.len() != count
    }

    pub fn has_file(&self, handle: Handle) -> bool {
        self.entries.keys().any(|(_, file)| *file == handle)
    }

    pub fn has_revoked(&self, client: u64) -> bool {
        self.revoked.values().any(|owner| *owner == client)
    }

    pub fn is_revoked(&self, client: u64, key: StateKey) -> bool {
        self.revoked.get(&key) == Some(&client)
    }

    pub fn free_revoked(&mut self, client: u64, key: StateKey) -> bool {
        if self.is_revoked(client, key) {
            self.revoked.remove(&key);
            true
        } else {
            false
        }
    }

    pub fn expire_clients(&mut self, clients: &[u64]) {
        self.entries
            .retain(|(owner, _), _| !clients.contains(owner));
        self.revoked.retain(|_, owner| !clients.contains(owner));
    }

    pub fn live(&self) -> impl Iterator<Item = (u64, Handle, &Layout)> {
        self.entries
            .iter()
            .map(|(&(client, handle), layout)| (client, handle, layout))
    }

    pub fn pinned(&self) -> impl Iterator<Item = Handle> + '_ {
        self.entries.keys().map(|(_, handle)| *handle)
    }

    pub fn sequence(&self, client: u64, key: StateKey) -> Option<u32> {
        self.entries.iter().find_map(|((owner, _), layout)| {
            (*owner == client && layout.key == key).then_some(layout.sequence)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_sequence_wraps_to_one_and_rejects_the_previous_generation() {
        let key = [1; 12];
        let range = Range::new(0, 4096, true).unwrap();
        let mut layout = Layout {
            key,
            sequence: u32::MAX,
            ranges: Vec::new(),
            callback: None,
            recall: None,
        };

        assert_eq!(
            layout.check_state(key, 1),
            Err(nfsstat4_NFS4ERR_BAD_STATEID)
        );
        layout.update(range, true, Some(true)).unwrap();
        assert_eq!(layout.sequence, 1);
        assert_eq!(layout.check_state(key, 1), Ok(()));
        assert_eq!(
            layout.check_state(key, u32::MAX),
            Err(nfsstat4_NFS4ERR_OLD_STATEID)
        );
        assert_eq!(
            layout.check_state(key, 0),
            Err(nfsstat4_NFS4ERR_BAD_STATEID)
        );
    }
}
