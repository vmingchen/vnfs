use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasher, Hash, Hasher};
use std::sync::{Mutex, OnceLock};

use libntirpc_sys::{svc_req, svc_sendreply, xprt_stat, xprt_stat_XPRT_IDLE};
use nfsv41_sys::*;

use crate::export::{Export, Handle};
use crate::locking::{ClientIdentity, StateKey};
use crate::operations::{self, Current, Words};
use crate::session::{RECORD_BUDGET, Sessions};

const REPLAY_LIMIT: usize = 128;
const REPLAY_BYTES: usize = 4 * 1024 * 1024;
type ReplayKey = (u32, u64, u64);

#[derive(Default)]
struct Replies {
    bytes: usize,
    entries: VecDeque<(ReplayKey, Vec<u8>)>,
}

impl Replies {
    fn get(&self, key: ReplayKey) -> Option<Vec<u8>> {
        self.entries
            .iter()
            .find(|(stored, _)| *stored == key)
            .map(|(_, reply)| reply.clone())
    }

    fn insert(&mut self, key: ReplayKey, reply: &[u8]) {
        if reply.len() > REPLAY_BYTES {
            return;
        }
        while self.bytes + reply.len() > REPLAY_BYTES || self.entries.len() >= REPLAY_LIMIT {
            if let Some((_, expired)) = self.entries.pop_front() {
                self.bytes -= expired.len();
            }
        }
        self.bytes += reply.len();
        self.entries.push_back((key, reply.to_vec()));
    }
}

const OWNER_LIMIT: usize = 16_384;

#[derive(Clone, PartialEq, Eq, Hash)]
enum Owner {
    Open(Box<[u8]>),
    Lock(Box<[u8]>),
}

struct OwnerReply {
    sequence: u32,
    fingerprint: u64,
    input_state: Option<StateKey>,
    handle: Option<Handle>,
    status: nfsstat4,
    body: Vec<u8>,
}

#[derive(Default)]
pub struct Owners {
    replies: HashMap<Owner, OwnerReply>,
}

struct OwnerRequest {
    owner: Owner,
    sequence: u32,
    input_state: Option<StateKey>,
}

fn state_key(state: stateid4) -> StateKey {
    state.other.map(|byte| byte.to_ne_bytes()[0])
}

impl Owners {
    fn open_state_request(
        &self,
        export: &Export,
        current: &Current,
        client: u64,
        id: stateid4,
        sequence: u32,
    ) -> Result<OwnerRequest, nfsstat4> {
        let handle = current.handle.ok_or(nfsstat4_NFS4ERR_NOFILEHANDLE)?;
        let key = state_key(id);
        let owner = export
            .state_file(client, handle, key)
            .and_then(|file| file.owner.wire())
            .map(|name| Owner::Open(name.into()))
            .or_else(|| {
                // A retransmitted CLOSE can refer to an already closed state.
                self.replies.iter().find_map(|(owner, reply)| {
                    (matches!(owner, Owner::Open(_)) && reply.input_state == Some(key))
                        .then(|| owner.clone())
                })
            })
            .ok_or(nfsstat4_NFS4ERR_BAD_STATEID)?;
        Ok(OwnerRequest {
            owner,
            sequence,
            input_state: Some(key),
        })
    }

    #[allow(non_upper_case_globals)]
    unsafe fn requests(
        &self,
        op: &nfs_argop4,
        export: &Export,
        current: &Current,
        client: u64,
    ) -> Result<(OwnerRequest, Option<OwnerRequest>), nfsstat4> {
        // SAFETY: The caller supplies an OPEN or lock operation and its live decoded tree.
        unsafe {
            let args = &op.nfs_argop4_u;
            let (state, sequence) = match op.argop {
                nfs_opnum4_NFS4_OP_OPEN => {
                    let open = args.opopen;
                    let name = operations::lock_owner(&open.owner)?;
                    return Ok((
                        OwnerRequest {
                            owner: Owner::Open(name.into()),
                            sequence: open.seqid,
                            input_state: None,
                        },
                        None,
                    ));
                }
                nfs_opnum4_NFS4_OP_CLOSE => (args.opclose.open_stateid, args.opclose.seqid),
                nfs_opnum4_NFS4_OP_OPEN_CONFIRM => {
                    (args.opopen_confirm.open_stateid, args.opopen_confirm.seqid)
                }
                nfs_opnum4_NFS4_OP_OPEN_DOWNGRADE => (
                    args.opopen_downgrade.open_stateid,
                    args.opopen_downgrade.seqid,
                ),
                nfs_opnum4_NFS4_OP_LOCK if args.oplock.locker.new_lock_owner != 0 => {
                    let new = args.oplock.locker.locker4_u.open_owner;
                    let open = self.open_state_request(
                        export,
                        current,
                        client,
                        new.open_stateid,
                        new.open_seqid,
                    )?;
                    let name = operations::lock_owner(&new.lock_owner)?;
                    return Ok((
                        open,
                        Some(OwnerRequest {
                            owner: Owner::Lock(name.into()),
                            sequence: new.lock_seqid,
                            input_state: None,
                        }),
                    ));
                }
                nfs_opnum4_NFS4_OP_LOCK | nfs_opnum4_NFS4_OP_LOCKU => {
                    let (id, sequence) = if op.argop == nfs_opnum4_NFS4_OP_LOCK {
                        let lock = args.oplock.locker.locker4_u.lock_owner;
                        (lock.lock_stateid, lock.lock_seqid)
                    } else {
                        (args.oplocku.lock_stateid, args.oplocku.seqid)
                    };
                    let handle = current.handle.ok_or(nfsstat4_NFS4ERR_NOFILEHANDLE)?;
                    let key = state_key(id);
                    export.lock_open(client, handle, key, 0)?;
                    return Ok((
                        OwnerRequest {
                            owner: Owner::Lock(export.lock_owner(key).into()),
                            sequence,
                            input_state: Some(key),
                        },
                        None,
                    ));
                }
                _ => unreachable!("not an owner-sequenced operation"),
            };
            Ok((
                self.open_state_request(export, current, client, state, sequence)?,
                None,
            ))
        }
    }
}

fn op_fingerprint(op: &nfs_argop4, handle: Option<Handle>) -> Result<u64, nfsstat4> {
    let mut storage = vec![0u32; 256];
    let mut encoded = *op;
    loop {
        // SAFETY: The C aggregate is valid with a zeroed initial state.
        let mut stream: XDR = unsafe { std::mem::zeroed() };
        // SAFETY: The XDR stream uses live aligned storage, and the operation
        // and every pointer copied from it remain live during encoding.
        let length = unsafe {
            xdrmem_ncreate(
                &mut stream,
                storage.as_mut_ptr().cast(),
                (storage.len() * 4) as u32,
                xdr_op_XDR_ENCODE,
            );
            xdr_wrap_nfs_argop4(&mut stream, &mut encoded)
                .then(|| (*stream.x_ops).x_getpostn.unwrap()(&mut stream) as usize)
        };
        if let Some(length) = length {
            // SAFETY: The cursor was produced by encoding into this buffer.
            let bytes =
                unsafe { std::slice::from_raw_parts(storage.as_ptr().cast::<u8>(), length) };
            let mut hash = crate::REQUEST_HASH
                .get_or_init(Default::default)
                .build_hasher();
            handle.hash(&mut hash);
            hash.write(bytes);
            return Ok(hash.finish());
        }
        if storage.len() * 4 >= RECORD_BUDGET as usize {
            return Err(nfsstat4_NFS4ERR_RESOURCE);
        }
        storage.resize(storage.len() * 2, 0);
    }
}

#[allow(non_upper_case_globals)]
fn advances_owner_sequence(status: nfsstat4) -> bool {
    !matches!(
        status,
        nfsstat4_NFS4ERR_STALE_CLIENTID
            | nfsstat4_NFS4ERR_STALE_STATEID
            | nfsstat4_NFS4ERR_BAD_STATEID
            | nfsstat4_NFS4ERR_BAD_SEQID
            | nfsstat4_NFS4ERR_BADXDR
            | nfsstat4_NFS4ERR_RESOURCE
            | nfsstat4_NFS4ERR_NOFILEHANDLE
            | nfsstat4_NFS4ERR_MOVED
    )
}

#[allow(non_upper_case_globals)]
fn owner_sequenced(op: nfs_opnum4) -> bool {
    matches!(
        op,
        nfs_opnum4_NFS4_OP_OPEN
            | nfs_opnum4_NFS4_OP_CLOSE
            | nfs_opnum4_NFS4_OP_OPEN_CONFIRM
            | nfs_opnum4_NFS4_OP_OPEN_DOWNGRADE
            | nfs_opnum4_NFS4_OP_LOCK
            | nfs_opnum4_NFS4_OP_LOCKU
    )
}

// SAFETY: The caller supplies a decoded operation whose union matches argop.
unsafe fn before_operation(op: &nfs_argop4, out: &mut Words) -> Result<(), nfsstat4> {
    if let Some(status) = crate::operation_fault(op.argop) {
        // SAFETY: The caller retains the decoded operation.
        unsafe { crate::faults::reject(op, status, out) }
    } else {
        Ok(())
    }
}

#[allow(non_upper_case_globals)]
unsafe fn execute_sequenced(
    op: &nfs_argop4,
    owners: &mut Owners,
    export: &mut Export,
    current: &mut Current,
    out: &mut Words,
    budget: usize,
    client: u64,
) -> Result<bool, nfsstat4> {
    // SAFETY: The operation and its union refer to live decoded arguments.
    let (first, second) = unsafe { owners.requests(op, export, current, client) }?;
    let requests = [Some(first), second];
    let fingerprint = op_fingerprint(op, current.handle)?;
    let mut replay = None;
    let mut new = 0;
    for req in requests.iter().flatten() {
        if let Some(last) = owners.replies.get(&req.owner) {
            if last.sequence == req.sequence {
                if fingerprint != last.fingerprint {
                    return Err(nfsstat4_NFS4ERR_BAD_SEQID);
                }
                replay = Some(last);
            } else if req.sequence != last.sequence.wrapping_add(1) {
                return Err(nfsstat4_NFS4ERR_BAD_SEQID);
            }
        } else {
            new += 1;
        }
    }
    if let Some(last) = replay {
        out.0.extend(&last.body);
        if last.status == nfsstat4_NFS4_OK {
            current.handle = last.handle;
            return Ok(false);
        }
        return Err(last.status);
    }
    if owners.replies.len() + new > OWNER_LIMIT {
        return Err(nfsstat4_NFS4ERR_RESOURCE);
    }
    // SAFETY: The compound retains the decoded arguments until execution finishes.
    let result = unsafe {
        before_operation(op, out)
            .and_then(|()| operations::execute(op, export, current, out, budget, client))
    };
    let status = result.err().unwrap_or(nfsstat4_NFS4_OK);
    if advances_owner_sequence(status) {
        for req in requests.into_iter().flatten() {
            owners.replies.insert(
                req.owner,
                OwnerReply {
                    sequence: req.sequence,
                    fingerprint,
                    input_state: req.input_state,
                    handle: current.handle,
                    status,
                    body: out.0.clone(),
                },
            );
        }
    }
    result.map(|()| true)
}

static REPLIES: OnceLock<Mutex<Replies>> = OnceLock::new();

enum ClientReference {
    Explicit(u64),
    StateId(u64),
    NewLockOwner(open_to_lock_owner4),
}

#[allow(non_upper_case_globals)]
unsafe fn client_reference(op: &nfs_argop4) -> Option<ClientReference> {
    // SAFETY: Each decoded union access matches the operation discriminant.
    unsafe {
        let args = &op.nfs_argop4_u;
        let state = match op.argop {
            nfs_opnum4_NFS4_OP_OPEN => {
                return Some(ClientReference::Explicit(args.opopen.owner.clientid));
            }
            nfs_opnum4_NFS4_OP_LOCKT => {
                return Some(ClientReference::Explicit(args.oplockt.owner.clientid));
            }
            nfs_opnum4_NFS4_OP_RELEASE_LOCKOWNER => {
                return Some(ClientReference::Explicit(
                    args.oprelease_lockowner.lock_owner.clientid,
                ));
            }
            nfs_opnum4_NFS4_OP_LOCK if args.oplock.locker.new_lock_owner != 0 => {
                let owner = args.oplock.locker.locker4_u.open_owner;
                return Some(ClientReference::NewLockOwner(owner));
            }
            nfs_opnum4_NFS4_OP_LOCK => args.oplock.locker.locker4_u.lock_owner.lock_stateid,
            nfs_opnum4_NFS4_OP_LOCKU => args.oplocku.lock_stateid,
            nfs_opnum4_NFS4_OP_OPEN_CONFIRM => args.opopen_confirm.open_stateid,
            nfs_opnum4_NFS4_OP_DELEGRETURN => {
                let state = args.opdelegreturn.deleg_stateid;
                if state_key(state) == [0; 12] {
                    return None;
                }
                state
            }
            nfs_opnum4_NFS4_OP_CLOSE => args.opclose.open_stateid,
            nfs_opnum4_NFS4_OP_OPEN_DOWNGRADE => args.opopen_downgrade.open_stateid,
            nfs_opnum4_NFS4_OP_READ => args.opread.stateid,
            nfs_opnum4_NFS4_OP_WRITE => args.opwrite.stateid,
            nfs_opnum4_NFS4_OP_SETATTR
                if operations::requests(args.opsetattr.obj_attributes.attrmask, FATTR4_SIZE) =>
            {
                args.opsetattr.stateid
            }
            _ => return None,
        };
        state_client_id(state).map(ClientReference::StateId)
    }
}

fn state_client_id(state: stateid4) -> Option<u64> {
    let other = state_key(state);
    if (state.seqid == 0 && other == [0; 12]) || (state.seqid == u32::MAX && other == [0xff; 12]) {
        return None;
    }
    Some(u64::from_be_bytes(other[..8].try_into().unwrap()))
}

fn renew_state_client(sessions: &mut Sessions, id: u64) -> Result<(), nfsstat4> {
    sessions.renew_legacy_client(id).map_err(|status| {
        if status == nfsstat4_NFS4ERR_STALE_CLIENTID {
            nfsstat4_NFS4ERR_STALE_STATEID
        } else {
            status
        }
    })
}

fn new_lock_client(
    owner: open_to_lock_owner4,
    sessions: &mut Sessions,
    export: &Export,
    current: &Current,
) -> Result<u64, nfsstat4> {
    let id = state_client_id(owner.open_stateid).ok_or(nfsstat4_NFS4ERR_BAD_STATEID)?;
    renew_state_client(sessions, id)?;
    if owner.lock_owner.clientid != id {
        current.open_file(export, id, owner.open_stateid)?;
        sessions.renew_legacy_client(owner.lock_owner.clientid)?;
        return Err(nfsstat4_NFS4ERR_BAD_STATEID);
    }
    Ok(id)
}

#[derive(Clone, Copy)]
struct CallbackPeer<'a> {
    req: &'a svc_req,
    ip: Option<std::net::IpAddr>,
    auth: u32,
}

#[allow(non_upper_case_globals)]
unsafe fn execute(
    op: &nfs_argop4,
    sessions: &mut Sessions,
    export: &mut Export,
    current: &mut Current,
    out: &mut Words,
    budget: usize,
    peer: CallbackPeer<'_>,
) -> Result<bool, nfsstat4> {
    if !owner_sequenced(op.argop) {
        // SAFETY: The compound owns the decoded arguments through execution.
        unsafe { before_operation(op, out)? };
    }
    // SAFETY: The compound owns the decoded arguments through execution.
    unsafe {
        match op.argop {
            nfs_opnum4_NFS4_OP_SETCLIENTID => {
                let args = op.nfs_argop4_u.opsetclientid;
                let client = args.client;
                let len = client.id.id_len;
                if len == 0 || len > NFS4_OPAQUE_LIMIT {
                    return Err(nfsstat4_NFS4ERR_INVAL);
                }
                let owner = std::slice::from_raw_parts(client.id.id_val.cast(), len as usize);
                let endpoint = if export.delegation_policy.allows(false) {
                    peer.ip.and_then(|ip| {
                        crate::legacy_callback::Endpoint::decode(args, ip, peer.auth)
                    })
                } else {
                    None
                };
                let address = crate::legacy_callback::registration_address(&args);
                if address
                    .iter()
                    .any(|field| field.len() > NFS4_OPAQUE_LIMIT as usize)
                {
                    return Err(nfsstat4_NFS4ERR_INVAL);
                }
                let registration = crate::session::LegacyRegistration {
                    identity: ClientIdentity {
                        owner: owner.to_vec(),
                        verifier: client.verifier.map(|byte| byte.to_ne_bytes()[0]),
                        legacy: true,
                    },
                    principal: crate::rpc_principal(peer.req)?,
                    peer: peer.ip,
                    endpoint,
                    address: address.map(<[u8]>::to_vec),
                };
                let (id, confirm) = match sessions
                    .set_client_id(registration, |id| export.has_opens(id))
                {
                    Ok(accepted) => accepted,
                    Err(crate::session::SetClientIdError::Status(status)) => return Err(status),
                    Err(crate::session::SetClientIdError::InUse(address)) => {
                        for field in address {
                            out.opaque(&field);
                        }
                        return Err(nfsstat4_NFS4ERR_CLID_INUSE);
                    }
                };
                out.wide(id);
                out.wide(confirm);
            }
            nfs_opnum4_NFS4_OP_SETCLIENTID_CONFIRM => {
                let args = op.nfs_argop4_u.opsetclientid_confirm;
                let verifier = args.setclientid_confirm.map(|byte| byte.to_ne_bytes()[0]);
                let (identity, retired) = sessions.confirm_legacy_client(
                    args.clientid,
                    verifier,
                    &crate::rpc_principal(peer.req)?,
                    peer.ip,
                )?;
                export.remember_legacy_client(args.clientid, identity);
                if export.confirm_client(args.clientid, &retired) {
                    crate::save_recovery_or_stop(export);
                }
                if let Some(callback) = sessions.legacy_callback(args.clientid) {
                    callback.probe();
                }
            }
            nfs_opnum4_NFS4_OP_RENEW => {
                let client = op.nfs_argop4_u.oprenew.clientid;
                sessions.renew_legacy_client(client)?;
                if export.delegation_path_down(client) {
                    return Err(nfsstat4_NFS4ERR_CB_PATH_DOWN);
                }
            }
            _ => {
                let lock_kind = match op.argop {
                    nfs_opnum4_NFS4_OP_LOCK => Some(op.nfs_argop4_u.oplock.locktype),
                    nfs_opnum4_NFS4_OP_LOCKU => Some(op.nfs_argop4_u.oplocku.locktype),
                    _ => None,
                };
                if let Some(kind) = lock_kind {
                    operations::lock_stateful_preflight(current, export, kind)?;
                } else if matches!(
                    op.argop,
                    nfs_opnum4_NFS4_OP_CLOSE
                        | nfs_opnum4_NFS4_OP_OPEN_CONFIRM
                        | nfs_opnum4_NFS4_OP_OPEN_DOWNGRADE
                ) {
                    operations::state_operation_handle(current, export, op.argop)?;
                }
                let client = match client_reference(op) {
                    Some(ClientReference::Explicit(id)) => {
                        if op.argop == nfs_opnum4_NFS4_OP_LOCKT {
                            operations::lock_test_preflight(
                                current,
                                export,
                                op.nfs_argop4_u.oplockt,
                            )?;
                        }
                        sessions.renew_legacy_client(id)?;
                        id
                    }
                    Some(ClientReference::StateId(id)) => {
                        if let Err(status) = renew_state_client(sessions, id) {
                            if matches!(
                                op.argop,
                                nfs_opnum4_NFS4_OP_READ | nfs_opnum4_NFS4_OP_WRITE
                            ) {
                                operations::regular_io_handle(
                                    current,
                                    export,
                                    op.argop == nfs_opnum4_NFS4_OP_WRITE,
                                )?;
                            } else if op.argop == nfs_opnum4_NFS4_OP_DELEGRETURN {
                                operations::state_operation_handle(current, export, op.argop)?;
                            } else if op.argop == nfs_opnum4_NFS4_OP_SETATTR {
                                operations::setattr_preflight(
                                    current,
                                    export,
                                    op.nfs_argop4_u.opsetattr.obj_attributes,
                                )?;
                            }
                            return Err(status);
                        }
                        id
                    }
                    Some(ClientReference::NewLockOwner(owner)) => {
                        new_lock_client(owner, sessions, export, current)?
                    }
                    None => 0,
                };
                current.legacy_callback = sessions.legacy_callback(client);
                if owner_sequenced(op.argop) {
                    return execute_sequenced(
                        op,
                        sessions.legacy_owners(client)?,
                        export,
                        current,
                        out,
                        budget,
                        client,
                    );
                } else {
                    operations::execute(op, export, current, out, budget, client)?;
                    if op.argop == nfs_opnum4_NFS4_OP_RELEASE_LOCKOWNER {
                        let owner = operations::lock_owner(
                            &op.nfs_argop4_u.oprelease_lockowner.lock_owner,
                        )?;
                        sessions
                            .legacy_owners(client)?
                            .replies
                            .remove(&Owner::Lock(owner.into()));
                    }
                }
            }
        }
    }
    Ok(true)
}

#[allow(non_upper_case_globals)]
pub unsafe fn compound(
    req: *mut svc_req,
    args: &COMPOUND4args,
    fingerprint: Option<u64>,
) -> xprt_stat {
    // SAFETY: The dispatcher owns the authenticated request and all decoded
    // arguments. The reply is synchronously encoded before this call returns.
    unsafe {
        let ops = if args.argarray.argarray_len == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(
                args.argarray.argarray_val,
                args.argarray.argarray_len as usize,
            )
        };
        let tag = if args.tag.utf8string_len == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(
                args.tag.utf8string_val.cast(),
                args.tag.utf8string_len as usize,
            )
        };
        let msg = &(*req).rq_msg;
        let auth = &msg.cb_cred;
        let wrong_security = !crate::export_security().accepts(&*req);
        let remote = &(*(*req).rq_xprt).xp_remote.ss;
        let ip = match i32::from(remote.ss_family) {
            libc::AF_INET => {
                let address = &*(std::ptr::from_ref(remote).cast::<libc::sockaddr_in>());
                Some(std::net::IpAddr::from(
                    address.sin_addr.s_addr.to_ne_bytes(),
                ))
            }
            libc::AF_INET6 => {
                let address = &*(std::ptr::from_ref(remote).cast::<libc::sockaddr_in6>());
                Some(std::net::IpAddr::from(address.sin6_addr.s6_addr))
            }
            _ => None,
        };
        let peer = CallbackPeer {
            req: &*req,
            ip,
            auth: auth.oa_flavor as u32,
        };
        let replay_key = fingerprint.map(|body| {
            let mut hasher = crate::REQUEST_HASH.get().unwrap().build_hasher();
            auth.oa_flavor.hash(&mut hasher);
            auth.oa_body[..(auth.oa_length as usize).min(auth.oa_body.len())].hash(&mut hasher);
            // The caller address excludes the TCP port so reconnects can use
            // the duplicate cache. This fixture runs on trusted loopback.
            peer.ip.hash(&mut hasher);
            (msg.rm_xid, body, hasher.finish())
        });
        let mut sessions = crate::sessions_and_reap();
        let mut replies = REPLIES
            .get_or_init(|| Mutex::new(Replies::default()))
            .lock()
            .unwrap();
        let mut drop_reply = None;
        let mut pending_recalls = Vec::new();
        let mut pending_getattr = None;
        let mut response = if let Some(replay) = replay_key.and_then(|key| replies.get(key)) {
            Words(replay)
        } else {
            let mut export = crate::EXPORT.get().unwrap().write().unwrap();
            if export.end_grace_if_due() {
                crate::save_recovery_or_stop(&mut export);
            }
            export.trim_handle_cache();
            let mut current = Current::new(0);
            let mut response = Words::default();
            response.word(0);
            response.opaque(tag);
            let count_offset = response.0.len();
            response.word(0);
            let mut count = 0u32;
            let faults = crate::FAULTS.get().unwrap();
            for (index, op) in ops.iter().enumerate() {
                let fixed = response.0.len() + 32;
                let reserve = ops
                    .get(index + 1)
                    .map_or(0, |next| crate::error_result_size(next.argop));
                let budget = (RECORD_BUDGET as usize).saturating_sub(fixed + reserve);
                let illegal = op.argop > nfs_opnum4_NFS4_OP_RELEASE_LOCKOWNER;
                let mut body = Words::default();
                let result = if illegal {
                    Err(nfsstat4_NFS4ERR_OP_ILLEGAL)
                } else if wrong_security
                    && !crate::permits_security_discovery(op.argop, auth.oa_flavor)
                {
                    Err(nfsstat4_NFS4ERR_WRONGSEC)
                } else if operations::mutation_result_size(op.argop)
                    .is_some_and(|size| size > budget)
                {
                    Err(nfsstat4_NFS4ERR_RESOURCE)
                } else {
                    execute(
                        op,
                        &mut sessions,
                        &mut export,
                        &mut current,
                        &mut body,
                        budget.saturating_sub(8) & !3,
                        peer,
                    )
                };
                let (status, executed) = match result {
                    Ok(_) if body.0.len() > budget => (nfsstat4_NFS4ERR_RESOURCE, false),
                    Ok(executed) => (nfsstat4_NFS4_OK, executed),
                    Err(status)
                        if crate::structured_error(op.argop, status) && body.0.len() > budget =>
                    {
                        (nfsstat4_NFS4ERR_RESOURCE, false)
                    }
                    Err(status) => (status, false),
                };
                count += 1;
                response.word(if illegal {
                    nfs_opnum4_NFS4_OP_ILLEGAL
                } else {
                    op.argop
                });
                response.word(status);
                if status != nfsstat4_NFS4_OK {
                    response.0[..4].copy_from_slice(&status.to_be_bytes());
                    if op.argop == nfs_opnum4_NFS4_OP_SETATTR && body.0.is_empty() {
                        response.word(0);
                    } else if op.argop == nfs_opnum4_NFS4_OP_SETATTR
                        || crate::structured_error(op.argop, status)
                    {
                        response.0.extend(body.0);
                    }
                    break;
                }
                response.0.extend(body.0);
                if executed && operations::changes_recovery(op.argop) {
                    crate::save_recovery_or_stop(&mut export);
                }
                if executed {
                    let mut faults = faults.lock().unwrap();
                    let cached = faults.after_operation(op.argop, true);
                    let uncached = faults.after_operation(op.argop, false);
                    if uncached || (cached && !matches!(drop_reply, Some((_, false)))) {
                        drop_reply = Some((op.argop, !uncached));
                    }
                }
            }
            response.0[count_offset..count_offset + 4].copy_from_slice(&count.to_be_bytes());
            pending_recalls = current.pending_recalls;
            pending_getattr = current.pending_getattr;
            if let Some(key) = replay_key
                && !matches!(drop_reply, Some((_, false)))
            {
                replies.insert(key, &response.0);
            }
            response
        };
        drop(replies);
        drop(sessions);
        if let Some((operation, cached)) =
            drop_reply.filter(|&(_, cached)| !cached || replay_key.is_some())
        {
            crate::drop_operation_reply(req, operation, cached);
        } else {
            (*req).rq_msg.ru.RM_rmb.ru.RP_ar.ru.AR_results.proc_ = Some(crate::encode_wire);
            (*req).rq_msg.ru.RM_rmb.ru.RP_ar.ru.AR_results.where_ = (&raw mut response).cast();
            svc_sendreply(req);
        }
        if let Some(getattr) = pending_getattr {
            getattr.start();
        }
        for recall in pending_recalls {
            recall.start();
        }
        xprt_stat_XPRT_IDLE
    }
}
