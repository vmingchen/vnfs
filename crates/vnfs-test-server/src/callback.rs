use std::collections::HashMap;
use std::ptr::{NonNull, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use libntirpc_sys::SVCXPRT;
use nfsv41_sys::*;

use crate::export::WireHandle;
use crate::recall::{
    GETATTR_BITMAP, GETATTR_TIMES, GetattrResult, GetattrValues, finish_getattr, set_getattr_result,
};
use crate::session::ClientState;

pub type Backchannels = Mutex<HashMap<sessionid4, Arc<Channel>>>;

#[derive(Clone)]
pub struct Route {
    client: Weak<ClientState>,
    preferred: sessionid4,
    minor: u32,
}

impl Route {
    pub fn new(client: &Arc<ClientState>, preferred: sessionid4, minor: u32) -> Self {
        Self {
            client: Arc::downgrade(client),
            preferred,
            minor,
        }
    }

    fn pick(&self) -> Option<Arc<Channel>> {
        let client = self.client.upgrade()?;
        let channels = client.backchannels.lock().unwrap();
        channels
            .get(&self.preferred)
            .filter(|channel| channel.usable_for(self.minor))
            .or_else(|| {
                channels
                    .iter()
                    .filter(|(id, _)| **id != self.preferred)
                    .map(|(_, channel)| channel)
                    .find(|channel| channel.usable_for(self.minor))
            })
            .cloned()
    }

    pub fn usable(&self) -> bool {
        self.pick().is_some()
    }

    pub fn notify(&self, mut notification: Notification) {
        while let Some(channel) = self.pick() {
            let Some(unsent) = channel.notify(notification) else {
                return;
            };
            notification = unsent;
        }
        if matches!(notification.kind, NotificationKind::Offload { .. }) {
            crate::offload::acknowledge(notification.stateid);
        } else {
            notification.kind.retry_getattr();
        }
    }
}

pub struct Channel {
    session: sessionid4,
    minor: u32,
    client: Weak<ClientState>,
    state: Mutex<Option<State>>,
    usable: AtomicBool,
}

struct State {
    native: NonNull<vnfs_callback_channel>,
    // The native client pins this transport until rebind or destruction.
    transport: *mut SVCXPRT,
    generation: u64,
    sequence: u32,
    pending: Option<Notification>,
}

pub struct CallbackDelivery {
    route: Route,
    notification: Notification,
}

impl CallbackDelivery {
    pub(crate) fn lock_available(
        route: Route,
        destination: WireHandle,
        client: u64,
        owner: Arc<[u8]>,
        waiting: Arc<AtomicBool>,
    ) -> Self {
        Self {
            route,
            notification: Notification {
                referring: None,
                destination,
                // CB_NOTIFY_LOCK carries an owner and filehandle, not a stateid.
                stateid: stateid4 {
                    seqid: 0,
                    other: [0; 12],
                },
                kind: NotificationKind::LockAvailable {
                    client,
                    owner,
                    waiting,
                },
            },
        }
    }

    pub fn start(self) {
        let _ = std::thread::Builder::new()
            .name("nfs-callback-failover".into())
            .spawn(move || {
                if self.notification.still_pending()
                    && (!matches!(
                        self.notification.kind,
                        NotificationKind::LockAvailable { .. }
                    ) || crate::operation_fault(crate::faults::LOCK_CALLBACK).is_none())
                {
                    self.route.notify(self.notification);
                }
            });
    }
}

pub struct Rebind {
    channel: Arc<Channel>,
    generation: u64,
}

impl Rebind {
    pub fn complete(self) {
        let pending = {
            let state = self.channel.state.lock().unwrap();
            let Some(state) = state
                .as_ref()
                .filter(|state| state.generation == self.generation && state.connected())
            else {
                return;
            };
            self.channel.usable.store(true, Ordering::Release);
            state.pending.is_some()
        };
        if pending {
            let _ = std::thread::Builder::new()
                .name("nfs-callback-replay".into())
                .spawn(move || {
                    let mut state = self.channel.state.lock().unwrap();
                    let Some(state) = state.as_mut().filter(|state| {
                        state.generation == self.generation
                            && self.channel.usable.load(Ordering::Acquire)
                            && state.connected()
                    }) else {
                        return;
                    };
                    if !state.replay_pending(&self.channel) {
                        self.channel.usable.store(false, Ordering::Release);
                    }
                });
        }
    }
}

pub struct Notification {
    pub referring: Option<SEQUENCE4args>,
    pub destination: WireHandle,
    pub stateid: stateid4,
    pub kind: NotificationKind,
}

impl Notification {
    fn still_pending(&self) -> bool {
        match &self.kind {
            NotificationKind::LockAvailable { waiting, .. } => waiting.load(Ordering::Acquire),
            NotificationKind::Offload { .. } => {
                crate::offload::awaiting_acknowledgement(self.stateid)
            }
            NotificationKind::Recall => crate::EXPORT
                .get()
                .unwrap()
                .read()
                .unwrap()
                .has_delegation_recall(self.stateid),
            NotificationKind::LayoutRecall => crate::EXPORT
                .get()
                .unwrap()
                .read()
                .unwrap()
                .layouts
                .has_recall(self.stateid),
            NotificationKind::Getattr { .. } => false,
        }
    }
}

pub enum NotificationKind {
    LockAvailable {
        client: u64,
        owner: Arc<[u8]>,
        waiting: Arc<AtomicBool>,
    },
    Offload {
        copied: u64,
        status: nfsstat4,
        verifier: [u8; 8],
        retries: u8,
    },
    Recall,
    LayoutRecall,
    Getattr {
        result: Arc<Mutex<GetattrResult>>,
        timestamps: bool,
    },
}

impl NotificationKind {
    fn retry_getattr(&self) {
        if let Self::Getattr { result, .. } = self {
            set_getattr_result(result, GetattrResult::Retry);
        }
    }

    fn finish_getattr(&self, values: Option<GetattrValues>) {
        if let Self::Getattr { result, .. } = self {
            finish_getattr(result, values);
        }
    }
}

// SAFETY: The native client takes a transport reference and can issue a call
// from any worker. Channel serializes calls and owns the native client.
unsafe impl Send for State {}

impl Drop for State {
    fn drop(&mut self) {
        if let Some(pending) = self.pending.take() {
            pending.kind.retry_getattr();
        }
        // SAFETY: This is the sole owner of the native channel and no call
        // holds a borrow of it while we have exclusive access.
        unsafe { vnfs_callback_destroy(self.native.as_ptr()) };
    }
}

impl Channel {
    pub unsafe fn create(
        transport: *mut SVCXPRT,
        args: CREATE_SESSION4args,
        session: sessionid4,
        minor: u32,
        client: Weak<ClientState>,
    ) -> Option<Self> {
        let back = args.csa_back_chan_attrs;
        if args.csa_cb_program == 0
            || args.csa_sec_parms.csa_sec_parms_len == 0
            || back.ca_maxrequests == 0
            || back.ca_maxoperations < 2
            || back.ca_maxrequestsize < 512
            || back.ca_maxresponsesize < 512
        {
            return None;
        }
        // SAFETY: The caller owns the request security parameters. The C
        // constructor copies auth and can start without a transport.
        let native = NonNull::new(unsafe {
            vnfs_callback_create(
                null_mut(),
                args.csa_cb_program,
                args.csa_sec_parms.csa_sec_parms_val,
                args.csa_sec_parms.csa_sec_parms_len as usize,
            )
        })?;
        // SAFETY: The request retains its live transport and the channel has
        // not been published. If binding fails, retain the copied credentials.
        let bound = args.csa_flags & CREATE_SESSION4_FLAG_CONN_BACK_CHAN != 0
            && unsafe { vnfs_callback_rebind(native.as_ptr(), transport.cast()) };
        Some(Self {
            session,
            minor,
            client,
            state: Mutex::new(Some(State {
                native,
                transport: if bound { transport } else { null_mut() },
                generation: 0,
                sequence: 1,
                pending: None,
            })),
            usable: AtomicBool::new(bound),
        })
    }

    // SAFETY: The request retains the decoded security array and nested data.
    pub unsafe fn control(
        channels: &mut HashMap<sessionid4, Arc<Self>>,
        session: sessionid4,
        minor: u32,
        client: Weak<ClientState>,
        args: BACKCHANNEL_CTL4args,
    ) -> Result<(), nfsstat4> {
        let security = args.bca_sec_parms;
        let count = security.bca_sec_parms_len as usize;
        if args.bca_cb_program == 0 || count == 0 {
            return Err(nfsstat4_NFS4ERR_INVAL);
        }
        // SAFETY: The decoded array contains count initialized entries.
        let params = unsafe { std::slice::from_raw_parts(security.bca_sec_parms_val, count) };
        if params
            .iter()
            .any(|p| p.cb_secflavor == libntirpc_sys::RPCSEC_GSS)
        {
            // No callback GSS contexts are registered (RFC 8881 section 18.33).
            return Err(nfsstat4_NFS4ERR_NOENT);
        }
        let create = |transport: *mut SVCXPRT| {
            // SAFETY: The existing native client pins a bound transport. For
            // a fore-only session, copy the credentials for a later BIND.
            NonNull::new(unsafe {
                vnfs_callback_create(
                    transport.cast(),
                    args.bca_cb_program,
                    params.as_ptr(),
                    count,
                )
            })
            .ok_or(nfsstat4_NFS4ERR_RESOURCE)
        };
        if let Some(channel) = channels.get(&session) {
            // Never wait for a callback that may itself need this session.
            let mut guard = channel
                .state
                .try_lock()
                .map_err(|_| nfsstat4_NFS4ERR_DELAY)?;
            let state = guard.as_mut().ok_or(nfsstat4_NFS4ERR_BADSESSION)?;
            let transport = if state.connected() {
                state.transport
            } else {
                null_mut()
            };
            let native = create(transport)?;
            // Retain the callback slot sequence, generation and pending replay.
            let old = std::mem::replace(&mut state.native, native);
            state.transport = transport;
            // SAFETY: We own the old client and the mutex excludes active calls.
            unsafe { vnfs_callback_destroy(old.as_ptr()) };
        } else {
            let native = create(null_mut())?;
            channels.insert(
                session,
                Arc::new(Self {
                    session,
                    minor,
                    client,
                    state: Mutex::new(Some(State {
                        native,
                        transport: null_mut(),
                        generation: 0,
                        sequence: 1,
                        pending: None,
                    })),
                    usable: AtomicBool::new(false),
                }),
            );
        }
        Ok(())
    }

    fn usable_for(&self, minor: u32) -> bool {
        self.minor == minor && self.usable()
    }

    pub fn usable(&self) -> bool {
        self.usable.load(Ordering::Acquire)
            && self
                .state
                .try_lock()
                .map_or(true, |state| state.as_ref().is_some_and(State::connected))
    }

    pub unsafe fn rebind(self: Arc<Self>, transport: *mut SVCXPRT) -> Result<Rebind, nfsstat4> {
        let mut guard = self
            .state
            .try_lock()
            .map_err(|_| nfsstat4_NFS4ERR_BACK_CHAN_BUSY)?;
        let state = guard.as_mut().ok_or(nfsstat4_NFS4ERR_BADSESSION)?;
        // SAFETY: The request owns the new live transport and the mutex
        // excludes calls or rebinds on the old channel.
        if !unsafe { vnfs_callback_rebind(state.native.as_ptr(), transport.cast()) } {
            return Err(nfsstat4_NFS4ERR_INVAL);
        }
        state.transport = transport;
        // No callbacks may use the rebound transport until BIND is acknowledged.
        self.usable.store(false, Ordering::Release);
        state.generation = state.generation.wrapping_add(1);
        let generation = state.generation;
        drop(guard);
        Ok(Rebind {
            channel: self,
            generation,
        })
    }

    pub fn disconnect(&self) -> Result<Option<CallbackDelivery>, nfsstat4> {
        let mut state = self
            .state
            .try_lock()
            .map_err(|_| nfsstat4_NFS4ERR_BACK_CHAN_BUSY)?;
        self.usable.store(false, Ordering::Release);
        let delivery = state.take().and_then(|mut state| {
            let pending = state.pending.as_ref()?;
            if matches!(pending.kind, NotificationKind::Getattr { .. }) {
                return None;
            }
            let mut notification = state.pending.take().unwrap();
            // A referring forechannel call can outlive the callback session.
            // Omit its reference if DESTROY_SESSION just removed that forechannel.
            if notification
                .referring
                .is_some_and(|call| call.sa_sessionid == self.session)
            {
                notification.referring = None;
            }
            Some(CallbackDelivery {
                route: Route {
                    client: self.client.clone(),
                    preferred: self.session,
                    minor: self.minor,
                },
                notification,
            })
        });
        Ok(delivery)
    }

    // A notification can switch sessions only while it is still unsent.
    fn notify(&self, notification: Notification) -> Option<Notification> {
        let mut state = self.state.lock().unwrap();
        let Some(channel) = state
            .as_mut()
            .filter(|state| self.usable.load(Ordering::Acquire) && state.connected())
        else {
            self.usable.store(false, Ordering::Release);
            return Some(notification);
        };
        if !channel.replay_pending(self) {
            self.usable.store(false, Ordering::Release);
            return Some(notification);
        }
        if !channel.send(notification, self) {
            self.usable.store(false, Ordering::Release);
        }
        None
    }
}

impl State {
    fn connected(&self) -> bool {
        // SAFETY: The State owns the native channel and its retained transport.
        unsafe { vnfs_callback_connected(self.native.as_ptr()) }
    }

    fn replay_pending(&mut self, channel: &Channel) -> bool {
        self.pending
            .take()
            .is_none_or(|notice| self.send(notice, channel))
    }

    fn send(&mut self, mut notice: Notification, channel: &Channel) -> bool {
        let session = channel.session;
        let Notification {
            referring,
            destination,
            stateid,
            kind,
        } = &mut notice;
        let mut referring_call = referring.map(|call| referring_call4 {
            rc_sequenceid: call.sa_sequenceid,
            rc_slotid: call.sa_slotid,
        });
        let mut referring_list = referring_call_list4 {
            rcl_sessionid: referring.map_or(session, |call| call.sa_sessionid),
            rcl_referring_calls: referring_call_list4__bindgen_ty_1 {
                rcl_referring_calls_len: u32::from(referring_call.is_some()),
                rcl_referring_calls_val: referring_call.as_mut().map_or(null_mut(), |call| call),
            },
        };
        let file = nfs_fh4 {
            nfs_fh4_len: destination.len() as u32,
            nfs_fh4_val: destination.as_ptr().cast_mut().cast(),
        };
        let callback = match *kind {
            NotificationKind::LockAvailable {
                client, ref owner, ..
            } => nfs_cb_argop4 {
                argop: nfs_cb_opnum4_NFS4_OP_CB_NOTIFY_LOCK,
                nfs_cb_argop4_u: nfs_cb_argop4__bindgen_ty_1 {
                    opcbnotify_lock: CB_NOTIFY_LOCK4args {
                        cnla_fh: file,
                        cnla_lock_owner: state_owner4 {
                            clientid: client,
                            owner: state_owner4__bindgen_ty_1 {
                                owner_len: owner.len() as u32,
                                owner_val: owner.as_ptr().cast_mut().cast(),
                            },
                        },
                    },
                },
            },
            NotificationKind::Getattr { timestamps, .. } => nfs_cb_argop4 {
                argop: nfs_cb_opnum4_NFS4_OP_CB_GETATTR,
                nfs_cb_argop4_u: nfs_cb_argop4__bindgen_ty_1 {
                    opcbgetattr: CB_GETATTR4args {
                        fh: file,
                        attr_request: bitmap4 {
                            bitmap4_len: if timestamps { 3 } else { 1 },
                            map: [
                                GETATTR_BITMAP,
                                0,
                                if timestamps { GETATTR_TIMES } else { 0 },
                            ],
                        },
                    },
                },
            },
            NotificationKind::Recall => nfs_cb_argop4 {
                argop: nfs_cb_opnum4_NFS4_OP_CB_RECALL,
                nfs_cb_argop4_u: nfs_cb_argop4__bindgen_ty_1 {
                    opcbrecall: CB_RECALL4args {
                        stateid: *stateid,
                        truncate: 0,
                        fh: file,
                    },
                },
            },
            NotificationKind::LayoutRecall => nfs_cb_argop4 {
                argop: nfs_cb_opnum4_NFS4_OP_CB_LAYOUTRECALL,
                nfs_cb_argop4_u: nfs_cb_argop4__bindgen_ty_1 {
                    opcblayoutrecall: CB_LAYOUTRECALL4args {
                        clora_type: crate::pnfs::FILE_LAYOUT,
                        clora_iomode: layoutiomode4_LAYOUTIOMODE4_ANY,
                        clora_changed: 0,
                        clora_recall: layoutrecall4 {
                            lor_recalltype: layoutrecall_type4_LAYOUTRECALL4_FILE,
                            layoutrecall4_u: layoutrecall4__bindgen_ty_1 {
                                lor_layout: layoutrecall_file4 {
                                    lor_fh: file,
                                    lor_offset: 0,
                                    lor_length: u64::MAX,
                                    lor_stateid: *stateid,
                                },
                            },
                        },
                    },
                },
            },
            NotificationKind::Offload {
                copied,
                status,
                verifier,
                ..
            } => nfs_cb_argop4 {
                argop: nfs_cb_opnum4_NFS4_OP_CB_OFFLOAD,
                nfs_cb_argop4_u: nfs_cb_argop4__bindgen_ty_1 {
                    opcboffload: CB_OFFLOAD4args {
                        coa_fh: file,
                        coa_stateid: *stateid,
                        coa_status: status,
                        coa_payload: if status == nfsstat4_NFS4_OK {
                            CB_OFFLOAD4args__bindgen_ty_1 {
                                coa_resok4: write_response4 {
                                    wr_ids: 0,
                                    wr_callback_id: *stateid,
                                    wr_count: copied,
                                    wr_committed: stable_how4_FILE_SYNC4,
                                    wr_writeverf: verifier.map(|byte| byte as _),
                                },
                            }
                        } else {
                            CB_OFFLOAD4args__bindgen_ty_1 {
                                coa_bytes_copied: copied,
                            }
                        },
                    },
                },
            },
        };
        let mut operations = [
            nfs_cb_argop4 {
                argop: nfs_cb_opnum4_NFS4_OP_CB_SEQUENCE,
                nfs_cb_argop4_u: nfs_cb_argop4__bindgen_ty_1 {
                    opcbsequence: CB_SEQUENCE4args {
                        csa_sessionid: session,
                        csa_sequenceid: self.sequence,
                        csa_slotid: 0,
                        csa_highest_slotid: 0,
                        csa_cachethis: 1,
                        csa_referring_call_lists: CB_SEQUENCE4args__bindgen_ty_1 {
                            csa_referring_call_lists_len: u32::from(referring.is_some()),
                            csa_referring_call_lists_val: &mut referring_list,
                        },
                    },
                },
            },
            callback,
        ];
        let mut args = CB_COMPOUND4args {
            tag: utf8string {
                utf8string_len: 0,
                utf8string_val: null_mut(),
            },
            minorversion: channel.minor,
            callback_ident: 0,
            argarray: CB_COMPOUND4args__bindgen_ty_1 {
                argarray_len: operations.len() as u32,
                argarray_val: operations.as_mut_ptr(),
            },
        };
        let mut attributes = [0u8; 40];
        let timestamps = matches!(
            kind,
            NotificationKind::Getattr {
                timestamps: true,
                ..
            }
        );
        let attribute_size = if timestamps { 40 } else { 16 };
        let mut lost = 0;
        let mut delayed = 0;
        loop {
            // SAFETY: The first operation always contains CB_SEQUENCE. The
            // native call reads the operation payloads before returning.
            let result = unsafe {
                (*args.argarray.argarray_val)
                    .nfs_cb_argop4_u
                    .opcbsequence
                    .csa_sequenceid = self.sequence;
                vnfs_callback_call(
                    self.native.as_ptr(),
                    &mut args,
                    attributes.as_mut_ptr(),
                    attribute_size,
                )
            };
            if result == 0 {
                lost += 1;
                if lost < 2 {
                    continue;
                }
                // A retry on another connection must use the same slot
                // sequence and payload if the acknowledgement was lost.
                self.pending = Some(notice);
                return false;
            }
            // Nonzero results require a successful CB_SEQUENCE with the
            // expected session, slot, and sequence, even if a later op failed.
            if let Some(client) = channel.client.upgrade() {
                client.renew();
            }
            self.sequence = self.sequence.wrapping_add(1);
            if result == 4 {
                let retries = match kind {
                    NotificationKind::Offload { retries, .. } => retries,
                    _ => &mut delayed,
                };
                if *retries < 2 {
                    *retries += 1;
                    lost = 0;
                    std::thread::sleep(std::time::Duration::from_millis(25));
                    if matches!(kind, NotificationKind::Offload { .. })
                        && !crate::offload::awaiting_acknowledgement(*stateid)
                    {
                        return true;
                    }
                    continue;
                }
            }
            if matches!(kind, NotificationKind::Getattr { .. }) {
                kind.finish_getattr(if result == 2 {
                    GetattrValues::decode(&attributes[..attribute_size], timestamps)
                } else {
                    None
                });
            }
            if matches!(result, 2 | 4) && matches!(kind, NotificationKind::Offload { .. }) {
                crate::offload::acknowledge(*stateid);
            } else if result == 3 && matches!(kind, NotificationKind::LayoutRecall) {
                let mut export = crate::EXPORT.get().unwrap().write().unwrap();
                if export.layouts.no_matching_layout(*stateid) {
                    crate::save_recovery_or_stop(&mut export);
                }
            }
            return true;
        }
    }
}
