use std::sync::{Arc, Mutex};

use nfsv41_sys::*;

use crate::callback::{Notification, NotificationKind, Route};
use crate::export::WireHandle;
use crate::locking::StateKey;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CallbackStatus {
    Ready,
    Probing,
    Unavailable,
}

#[derive(Clone)]
pub enum Callback {
    Session(Route),
    Legacy(Arc<crate::legacy_callback::Channel>),
}

impl Callback {
    pub fn usable(&self) -> bool {
        self.status() == CallbackStatus::Ready
    }

    pub fn status(&self) -> CallbackStatus {
        match self {
            Self::Legacy(channel) => channel.status(),
            Self::Session(channel) if channel.usable() => CallbackStatus::Ready,
            Self::Session(_) => CallbackStatus::Unavailable,
        }
    }

    pub fn generation(&self) -> u64 {
        match self {
            Self::Session(_) => 0,
            Self::Legacy(channel) => channel.generation(),
        }
    }

    pub fn check_reclaim(&self) -> Result<(), nfsstat4> {
        match self.status() {
            CallbackStatus::Ready => Ok(()),
            CallbackStatus::Probing => Err(nfsstat4_NFS4ERR_DELAY),
            CallbackStatus::Unavailable => Err(nfsstat4_NFS4ERR_RECLAIM_BAD),
        }
    }
}

pub struct Recall {
    pub callback: Callback,
    pub generation: u64,
    pub file: WireHandle,
    pub state: StateKey,
    pub sequence: u32,
    pub kind: Kind,
}

pub enum Kind {
    Delegation,
    Layout,
}

impl Recall {
    pub fn start(self) {
        let _ = std::thread::Builder::new()
            .name("nfs-recall".into())
            .spawn(move || {
                let (operation, kind) = match self.kind {
                    Kind::Delegation => (crate::faults::RECALL_CALLBACK, NotificationKind::Recall),
                    Kind::Layout => (
                        crate::faults::LAYOUT_RECALL_CALLBACK,
                        NotificationKind::LayoutRecall,
                    ),
                };
                let (failure, delay) = {
                    let mut faults = crate::FAULTS.get().unwrap().lock().unwrap();
                    (
                        faults.before_operation(operation),
                        faults.delay_before_operation(operation),
                    )
                };
                if let Some(delay) = delay {
                    std::thread::sleep(delay);
                }
                if failure.is_none() {
                    match self.callback {
                        Callback::Session(channel) => channel.notify(Notification {
                            referring: None,
                            destination: self.file,
                            stateid: stateid4 {
                                seqid: self.sequence,
                                other: self.state.map(|byte| byte as _),
                            },
                            kind,
                        }),
                        Callback::Legacy(channel) => {
                            channel.recall(&self.file, self.state, self.sequence, self.generation)
                        }
                    }
                }
            });
    }
}

pub const GETATTR_BITMAP: u32 = (1 << FATTR4_CHANGE) | (1 << FATTR4_SIZE);
pub const GETATTR_TIMES: u32 =
    (1 << (FATTR4_TIME_DELEG_ACCESS % 32)) | (1 << (FATTR4_TIME_DELEG_MODIFY % 32));

#[derive(Clone, Copy)]
pub struct GetattrValues {
    pub change: u64,
    pub size: u64,
    pub times: Option<[libc::timespec; 2]>,
}

impl GetattrValues {
    pub fn decode(mut bytes: &[u8], timestamps: bool) -> Option<Self> {
        let (change, tail) = bytes.split_first_chunk::<8>()?;
        let (size, tail) = tail.split_first_chunk::<8>()?;
        bytes = tail;
        let times = if timestamps {
            Some([
                crate::operations::decode_nfstime(&mut bytes).ok()?,
                crate::operations::decode_nfstime(&mut bytes).ok()?,
            ])
        } else {
            None
        };
        bytes.is_empty().then(|| Self {
            change: u64::from_be_bytes(*change),
            size: u64::from_be_bytes(*size),
            times,
        })
    }
}

#[derive(Clone, Copy, Default)]
pub enum GetattrResult {
    #[default]
    Pending,
    Retry,
    Complete(Option<GetattrValues>),
}

pub fn set_getattr_result(result: &Mutex<GetattrResult>, outcome: GetattrResult) {
    let mut result = result.lock().unwrap();
    if matches!(*result, GetattrResult::Pending) {
        *result = outcome;
    }
}

pub fn finish_getattr(result: &Mutex<GetattrResult>, values: Option<GetattrValues>) {
    set_getattr_result(result, GetattrResult::Complete(values));
}

pub struct Getattr {
    pub callback: Callback,
    pub generation: u64,
    pub file: WireHandle,
    pub result: Arc<Mutex<GetattrResult>>,
    pub timestamps: bool,
}

impl Getattr {
    pub fn start(self) {
        let result = Arc::clone(&self.result);
        if std::thread::Builder::new()
            .name("nfs-cb-getattr".into())
            .spawn(move || {
                if crate::operation_fault(crate::faults::GETATTR_CALLBACK).is_some() {
                    finish_getattr(&self.result, None);
                    return;
                }
                match self.callback {
                    Callback::Session(channel) => channel.notify(Notification {
                        referring: None,
                        destination: self.file,
                        stateid: stateid4 {
                            seqid: 0,
                            other: [0; 12],
                        },
                        kind: NotificationKind::Getattr {
                            result: self.result,
                            timestamps: self.timestamps,
                        },
                    }),
                    Callback::Legacy(channel) => {
                        finish_getattr(&self.result, channel.getattr(&self.file, self.generation));
                    }
                }
            })
            .is_err()
        {
            finish_getattr(&result, None);
        }
    }
}
