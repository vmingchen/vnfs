use std::ffi::c_void;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::net::SocketAddr;
use std::os::fd::IntoRawFd;
use std::path::PathBuf;
use std::ptr::null_mut;
use std::sync::{Mutex, OnceLock, RwLock};

use libntirpc_sys::{
    SVC_CREATE_FLAG_CLOSE, SVC_CREATE_FLAG_XPRT_NOREG, SVC_INIT_EPOLL, SVC_INIT_NOREG_XPRTS,
    SVCXPRT, XDR, auth_stat_AUTH_OK, svc_auth_authenticate, svc_init, svc_init_params, svc_req,
    svc_sendreply, svc_vc_ncreatef, svcerr_auth, svcerr_decode, svcerr_noproc, svcerr_noprog,
    svcerr_progvers, vfsi_libntirpc_set_process_cb, xdr_void, xprt_stat, xprt_stat_XPRT_IDLE,
};
use nfsv41_sys::*;

mod export;
mod faults;
mod locking;
mod operations;
mod session;

static REQUEST_HASH: OnceLock<RandomState> = OnceLock::new();
static SESSIONS: OnceLock<Mutex<session::Sessions>> = OnceLock::new();
static FAULTS: OnceLock<Mutex<faults::Faults>> = OnceLock::new();
static KERBEROS_ONLY: OnceLock<bool> = OnceLock::new();
static EXPORT: OnceLock<RwLock<export::Export>> = OnceLock::new();

// SAFETY: This is the native declaration in rpc/svc_rqst.h.
unsafe extern "C" {
    fn svc_rqst_evchan_reg(channel: u32, xprt: *mut SVCXPRT, flags: u32) -> i32;
}

#[cfg(feature = "rpcsec-gss")]
unsafe extern "C" {
    fn svcauth_gss_import_name(service: *mut libc::c_char) -> bool;
    fn svcauth_gss_acquire_cred() -> bool;
    fn svcauth_gss_set_status(enabled: bool);
}

fn save_recovery_or_stop(export: &mut export::Export) {
    if let Err(error) = export.save_recovery() {
        // The ledger may already have been published. Close the transports
        // without returning a definitive outcome for the live state change.
        eprintln!("could not persist NFS state: {error}");
        std::process::exit(1);
    }
}

fn sessions_and_reap() -> std::sync::MutexGuard<'static, session::Sessions> {
    let mut sessions = SESSIONS.get().unwrap().lock().unwrap();
    let expired = sessions.expire(std::time::Instant::now());
    if !expired.is_empty() {
        // Keep admissions paused until expired shares and locks are gone.
        // Running compounds release their export guards before finishing slots.
        let mut export = EXPORT.get().unwrap().write().unwrap();
        export.expire_clients(&expired);
        save_recovery_or_stop(&mut export);
    }
    sessions
}

fn kerberos_only() -> bool {
    KERBEROS_ONLY.get().copied().unwrap_or(false)
}

fn configure_kerberos(service: &std::ffi::CStr) -> Result<(), &'static str> {
    #[cfg(feature = "rpcsec-gss")]
    {
        // SAFETY: NTIRPC imports the terminated service name before returning.
        // The server initializes its GSS credentials before registering sockets.
        unsafe {
            if !svcauth_gss_import_name(service.as_ptr().cast_mut()) || !svcauth_gss_acquire_cred()
            {
                return Err("could not acquire the server Kerberos credentials");
            }
            svcauth_gss_set_status(true);
        }
        Ok(())
    }
    #[cfg(not(feature = "rpcsec-gss"))]
    {
        let _ = service;
        Err("--gss requires the rpcsec-gss Cargo feature")
    }
}

unsafe extern "C" fn decode_arguments(xdr: *mut XDR, arguments: *mut c_void) -> bool {
    // SAFETY: The transport supplies the live cleartext XDR stream and our
    // exclusively borrowed Arguments allocation for the duration of this call.
    unsafe {
        let arguments = &mut *arguments.cast::<Arguments>();
        let ops = &*(*xdr).x_ops;
        let position = ops.x_getpostn.unwrap();
        let start = position(xdr);
        if !xdr_wrap_COMPOUND4args(xdr.cast(), &mut arguments.decoded) {
            return false;
        }
        let compound = &arguments.decoded;
        if compound.argarray.argarray_len == 0 {
            return true;
        }
        let first = &*compound.argarray.argarray_val;
        if first.argop != nfs_opnum4_NFS4_OP_SEQUENCE
            || first.nfs_argop4_u.opsequence.sa_cachethis == 0
        {
            return true;
        }

        // Hash the NFS payload without the RPC XID or per-request auth wrapper.
        let end = position(xdr);
        let seek = ops.x_setpostn.unwrap();
        if !seek(xdr, start) {
            return false;
        }
        let read = ops.x_getbytes.unwrap();
        let mut hasher = REQUEST_HASH.get_or_init(RandomState::new).build_hasher();
        let mut remaining = (end - start) as usize;
        let mut chunk = [0u8; 4096];
        while remaining != 0 {
            let length = remaining.min(chunk.len());
            if !read(xdr, chunk.as_mut_ptr().cast(), length as u32) {
                return false;
            }
            hasher.write(&chunk[..length]);
            remaining -= length;
        }
        arguments.fingerprint = Some(hasher.finish());
        seek(xdr, end)
    }
}

unsafe extern "C" fn allocate(xprt: *mut SVCXPRT, xdrs: *mut XDR) -> *mut svc_req {
    // SAFETY: calloc returns zeroed storage with C alignment. The transport and
    // stream are live through the matching request-free callback.
    unsafe {
        let req = libc::calloc(1, size_of::<svc_req>()).cast::<svc_req>();
        if let Some(req) = req.as_mut() {
            req.rq_xprt = xprt;
            req.rq_xdrs = xdrs;
        }
        req
    }
}

unsafe extern "C" fn release(req: *mut svc_req, _: xprt_stat) {
    // SAFETY: ntirpc gives this callback sole ownership of our calloc allocation.
    unsafe { libc::free(req.cast()) };
}

unsafe extern "C" fn encode_reply(xdr: *mut XDR, result: *mut c_void) -> bool {
    // SAFETY: The server reply keeps its COMPOUND result live until the encoder returns.
    unsafe { nfsv41_sys::xdr_wrap_COMPOUND4res(xdr.cast(), result.cast()) }
}

struct Arguments {
    decoded: COMPOUND4args,
    fingerprint: Option<u64>,
}

impl Drop for Arguments {
    fn drop(&mut self) {
        // SAFETY: The decoder owns this tree, including partial decodes. The
        // native null stream is the library's immutable XDR_FREE dispatcher.
        unsafe {
            nfsv41_sys::xdr_wrap_COMPOUND4args(
                &raw mut nfsv41_sys::xdr_free_null_stream,
                &mut self.decoded,
            );
        }
    }
}

unsafe extern "C" fn process(req: *mut svc_req) -> xprt_stat {
    // SAFETY: ntirpc supplies an exclusive request with a live transport and
    // XDR stream. Each reply is encoded synchronously from the supplied result.
    unsafe {
        let message = &(*req).rq_msg;
        if message.cb_prog != NFS4_PROGRAM {
            return svcerr_noprog(req);
        }
        if message.cb_vers != NFS_V4 {
            return svcerr_progvers(req, NFS_V4, NFS_V4);
        }
        let mut no_dispatch = false;
        let auth = svc_auth_authenticate(req, &mut no_dispatch);
        if auth != auth_stat_AUTH_OK {
            return svcerr_auth(req, auth);
        }
        if no_dispatch {
            return xprt_stat_XPRT_IDLE;
        }
        match (*req).rq_msg.cb_proc {
            0 => {
                (*req).rq_msg.ru.RM_rmb.ru.RP_ar.ru.AR_results.proc_ = Some(xdr_void);
                (*req).rq_msg.ru.RM_rmb.ru.RP_ar.ru.AR_results.where_ = null_mut();
            }
            NFSPROC4_COMPOUND => return compound(req),
            _ => return svcerr_noproc(req),
        }
        svc_sendreply(req);
        xprt_stat_XPRT_IDLE
    }
}

#[allow(non_upper_case_globals)]
unsafe fn compound(req: *mut svc_req) -> xprt_stat {
    // SAFETY: The request has been authenticated and is exclusively dispatched.
    // A zeroed argument leaves unallocated arrays as NULL for XDR_FREE.
    unsafe {
        let mut arguments = Arguments {
            decoded: std::mem::zeroed(),
            fingerprint: None,
        };
        (*req).rq_msg.rm_xdr.proc_ = Some(decode_arguments);
        (*req).rq_msg.rm_xdr.where_ = (&raw mut arguments).cast();
        let auth = (*req).rq_auth;
        let unwrap = (*(*auth).svc_ah_ops).svc_ah_unwrap.unwrap();
        if !unwrap(req) {
            return svcerr_decode(req);
        }
        let args = &arguments.decoded;
        if matches!(args.minorversion, 1 | 2)
            && args.argarray.argarray_len != 0
            && (*args.argarray.argarray_val).argop == nfs_opnum4_NFS4_OP_SEQUENCE
        {
            return sequence_compound(req, args, arguments.fingerprint);
        }
        let mut result: COMPOUND4res = std::mem::zeroed();
        result.tag = args.tag;
        let mut operation: nfs_resop4 = std::mem::zeroed();
        result.status = if !matches!(args.minorversion, 1 | 2) {
            nfsstat4_NFS4ERR_MINOR_VERS_MISMATCH
        } else if args.argarray.argarray_len == 0 {
            nfsstat4_NFS4_OK
        } else {
            let first = &*args.argarray.argarray_val;
            let mut sessions = sessions_and_reap();
            let only = args.argarray.argarray_len == 1;
            let wrong_security = kerberos_only()
                && (*req).rq_msg.cb_cred.oa_flavor != libntirpc_sys::RPCSEC_GSS as i32;
            match first.argop {
                nfs_opnum4_NFS4_OP_EXCHANGE_ID => {
                    let exchange = first.nfs_argop4_u.opexchange_id;
                    let owner = exchange.eia_clientowner;
                    let length = owner.co_ownerid.co_ownerid_len as usize;
                    let status = if wrong_security {
                        Err(nfsstat4_NFS4ERR_WRONG_CRED)
                    } else if !only {
                        Err(nfsstat4_NFS4ERR_NOT_ONLY_OP)
                    } else if exchange.eia_state_protect.spa_how != state_protect_how4_SP4_NONE {
                        Err(nfsstat4_NFS4ERR_NOTSUPP)
                    } else if length == 0 || length > 1024 {
                        Err(nfsstat4_NFS4ERR_INVAL)
                    } else {
                        sessions.exchange(
                            std::slice::from_raw_parts(
                                owner.co_ownerid.co_ownerid_val.cast(),
                                length,
                            ),
                            owner.co_verifier,
                        )
                    };
                    operation.resop = first.argop;
                    operation.nfs_resop4_u.opexchange_id.eir_status =
                        status.as_ref().err().copied().unwrap_or(nfsstat4_NFS4_OK);
                    if let Ok(id) = status {
                        EXPORT
                            .get()
                            .unwrap()
                            .write()
                            .unwrap()
                            .remember_client(id, sessions.identity(id));
                        operation
                            .nfs_resop4_u
                            .opexchange_id
                            .EXCHANGE_ID4res_u
                            .eir_resok4 = sessions.exchange_result(id);
                    }
                    operation.nfs_resop4_u.opexchange_id.eir_status
                }
                nfs_opnum4_NFS4_OP_CREATE_SESSION => {
                    let status = if wrong_security {
                        Err(nfsstat4_NFS4ERR_WRONG_CRED)
                    } else if only {
                        sessions.create(first.nfs_argop4_u.opcreate_session)
                    } else {
                        Err(nfsstat4_NFS4ERR_NOT_ONLY_OP)
                    };
                    operation.resop = first.argop;
                    operation.nfs_resop4_u.opcreate_session.csr_status =
                        status.as_ref().err().copied().unwrap_or(nfsstat4_NFS4_OK);
                    if let Ok((reply, retired)) = status {
                        let mut export = EXPORT.get().unwrap().write().unwrap();
                        if export.confirm_client(
                            first.nfs_argop4_u.opcreate_session.csa_clientid,
                            &retired,
                        ) {
                            save_recovery_or_stop(&mut export);
                        }
                        operation
                            .nfs_resop4_u
                            .opcreate_session
                            .CREATE_SESSION4res_u
                            .csr_resok4 = reply;
                    }
                    operation.nfs_resop4_u.opcreate_session.csr_status
                }
                nfs_opnum4_NFS4_OP_BIND_CONN_TO_SESSION => {
                    let result = if wrong_security {
                        Err(nfsstat4_NFS4ERR_WRONG_CRED)
                    } else if only {
                        sessions.bind(first.nfs_argop4_u.opbind_conn_to_session)
                    } else {
                        Err(nfsstat4_NFS4ERR_NOT_ONLY_OP)
                    };
                    let status = result.as_ref().err().copied().unwrap_or(nfsstat4_NFS4_OK);
                    operation.resop = first.argop;
                    operation.nfs_resop4_u.opbind_conn_to_session.bctsr_status = status;
                    if let Ok(reply) = result {
                        operation
                            .nfs_resop4_u
                            .opbind_conn_to_session
                            .BIND_CONN_TO_SESSION4res_u
                            .bctsr_resok4 = reply;
                    }
                    status
                }
                nfs_opnum4_NFS4_OP_DESTROY_SESSION => {
                    let result = if wrong_security {
                        Err(nfsstat4_NFS4ERR_WRONG_CRED)
                    } else if only {
                        sessions.destroy_session(first.nfs_argop4_u.opdestroy_session.dsa_sessionid)
                    } else {
                        Err(nfsstat4_NFS4ERR_NOT_ONLY_OP)
                    };
                    let status = result.err().unwrap_or(nfsstat4_NFS4_OK);
                    operation.resop = first.argop;
                    operation.nfs_resop4_u.opdestroy_session.dsr_status = status;
                    status
                }
                nfs_opnum4_NFS4_OP_DESTROY_CLIENTID => {
                    let result = if wrong_security {
                        Err(nfsstat4_NFS4ERR_WRONG_CRED)
                    } else if only {
                        let id = first.nfs_argop4_u.opdestroy_clientid.dca_clientid;
                        let mut export = EXPORT.get().unwrap().write().unwrap();
                        let result = sessions.destroy_client(id, export.has_opens(id));
                        if result.is_ok() {
                            export.forget_client(id);
                        }
                        result
                    } else {
                        Err(nfsstat4_NFS4ERR_NOT_ONLY_OP)
                    };
                    let status = result.err().unwrap_or(nfsstat4_NFS4_OK);
                    operation.resop = first.argop;
                    operation.nfs_resop4_u.opdestroy_clientid.dcr_status = status;
                    status
                }
                _ => nfsstat4_NFS4ERR_NOTSUPP,
            }
        };
        if operation.resop != 0 {
            result.resarray.resarray_len = 1;
            result.resarray.resarray_val = &raw mut operation;
        }
        (*req).rq_msg.ru.RM_rmb.ru.RP_ar.ru.AR_results.proc_ = Some(encode_reply);
        (*req).rq_msg.ru.RM_rmb.ru.RP_ar.ru.AR_results.where_ = (&raw mut result).cast();
        svc_sendreply(req);
        xprt_stat_XPRT_IDLE
    }
}

unsafe extern "C" fn encode_wire(xdr: *mut XDR, response: *mut c_void) -> bool {
    // SAFETY: The reply owns initialized bytes, live for the encoder call.
    unsafe {
        let response = &*response.cast::<operations::Words>();
        (*(*xdr).x_ops).x_putbytes.unwrap()(
            xdr,
            response.0.as_ptr().cast(),
            response.0.len() as u32,
        )
    }
}

fn error_result_size(operation: nfs_opnum4) -> usize {
    8 + if operation == nfs_opnum4_NFS4_OP_SETATTR {
        4
    } else {
        0
    }
}

fn encode_sequence(
    response: &mut operations::Words,
    sequence: SEQUENCE4args,
    highest_slot: u32,
    flags: u32,
) {
    response.word(0);
    response
        .0
        .extend(sequence.sa_sessionid.map(|byte| byte.to_ne_bytes()[0]));
    response.word(sequence.sa_sequenceid);
    response.word(sequence.sa_slotid);
    response.word(highest_slot);
    response.word(highest_slot);
    response.word(flags);
}

#[allow(non_upper_case_globals)]
unsafe fn sequence_compound(
    req: *mut svc_req,
    args: &COMPOUND4args,
    fingerprint: Option<u64>,
) -> xprt_stat {
    // SAFETY: The caller owns the live request and decoded SEQUENCE compound.
    unsafe {
        let ops = std::slice::from_raw_parts(
            args.argarray.argarray_val,
            args.argarray.argarray_len as usize,
        );
        let sequence = ops[0].nfs_argop4_u.opsequence;
        let wrong_security =
            kerberos_only() && (*req).rq_msg.cb_cred.oa_flavor != libntirpc_sys::RPCSEC_GSS as i32;
        let mut response = operations::Words::default();
        response.word(0);
        let tag = if args.tag.utf8string_len == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(
                args.tag.utf8string_val.cast(),
                args.tag.utf8string_len as usize,
            )
        };
        response.opaque(tag);
        let count_offset = response.0.len();
        response.word(1);
        response.word(ops[0].argop);
        let mut final_status = nfsstat4_NFS4_OK;
        let mut drop_reply = None;
        let stream = (*req).rq_xdrs;
        let position = (*(*stream).x_ops).x_getpostn.unwrap()(stream);
        let reply_header_bytes =
            response.0.len() + 40 + 24 + ops.get(1).map_or(0, |op| error_result_size(op.argop));
        let admission = sessions_and_reap().sequence(
            sequence,
            position,
            ops.len(),
            reply_header_bytes,
            (wrong_security, fingerprint),
        );
        match admission {
            Err(error) => {
                response.word(error);
                final_status = error;
            }
            Ok(session::Admission::Replay(cached)) => response.0 = cached,
            Ok(session::Admission::UncachedReplay {
                client,
                highest_slot,
            }) => {
                let flags = EXPORT.get().unwrap().read().unwrap().sequence_flags(client);
                encode_sequence(&mut response, sequence, highest_slot, flags);
                if let Some(op) = ops.get(1) {
                    final_status = nfsstat4_NFS4ERR_RETRY_UNCACHED_REP;
                    response.0[count_offset..count_offset + 4].copy_from_slice(&2u32.to_be_bytes());
                    response.word(op.argop);
                    response.word(final_status);
                    if op.argop == nfs_opnum4_NFS4_OP_SETATTR {
                        response.word(0);
                    }
                }
            }
            Ok(session::Admission::New {
                client,
                limits,
                highest_slot,
            }) => {
                let mut current = operations::Current::default();
                let export = EXPORT.get().unwrap();
                let read = export.read().unwrap();
                let (shared, mut exclusive) =
                    if !read.grace_expired() && operations::can_execute_shared(&ops[1..], &read) {
                        (Some(read), None)
                    } else {
                        drop(read);
                        let mut write = export.write().unwrap();
                        if write.end_grace_if_due() {
                            save_recovery_or_stop(&mut write);
                        }
                        write.trim_handle_cache();
                        (None, Some(write))
                    };
                let flags = shared
                    .as_deref()
                    .or(exclusive.as_deref())
                    .unwrap()
                    .sequence_flags(client);
                encode_sequence(&mut response, sequence, highest_slot, flags);
                let faults = FAULTS.get().unwrap();
                let limit = if sequence.sa_cachethis != 0 {
                    limits[1].min(limits[2]) as usize
                } else {
                    limits[1] as usize
                };
                let mut count = 1u32;
                for (index, op) in ops[1..].iter().enumerate() {
                    let mut body = operations::Words::default();
                    // Reserve the RPC reply header and this operation's opcode and status.
                    let fixed = response.0.len() + 32;
                    let reserve = ops.get(index + 2).map_or(0, |next| {
                        if matches!(
                            op.argop,
                            nfs_opnum4_NFS4_OP_OPEN | nfs_opnum4_NFS4_OP_CREATE
                        ) && next.argop == nfs_opnum4_NFS4_OP_GETFH
                        {
                            12 + export::WIRE_HANDLE_SIZE
                        } else {
                            error_result_size(next.argop)
                        }
                    });
                    let remaining = limit.saturating_sub(fixed + reserve + 8);
                    let oversized = |body: usize| {
                        let size = fixed.saturating_add(body).saturating_add(reserve);
                        if size > limits[1] as usize {
                            Some(nfsstat4_NFS4ERR_REP_TOO_BIG)
                        } else if size > limit {
                            Some(nfsstat4_NFS4ERR_REP_TOO_BIG_TO_CACHE)
                        } else {
                            None
                        }
                    };
                    let illegal = op.argop == nfs_opnum4_NFS4_OP_ILLEGAL
                        || (args.minorversion == 1 && op.argop >= nfs_opnum4_NFS4_OP_ALLOCATE);
                    let result = if illegal {
                        Err(nfsstat4_NFS4ERR_OP_ILLEGAL)
                    } else if wrong_security
                        && !matches!(
                            op.argop,
                            nfs_opnum4_NFS4_OP_PUTROOTFH
                                | nfs_opnum4_NFS4_OP_PUTFH
                                | nfs_opnum4_NFS4_OP_SECINFO_NO_NAME
                        )
                    {
                        Err(nfsstat4_NFS4ERR_WRONGSEC)
                    } else if let Some(error) =
                        operations::mutation_result_size(op.argop).and_then(oversized)
                    {
                        Err(error)
                    } else if op.argop == nfs_opnum4_NFS4_OP_READ
                        && let Some(status) = oversized(if op.nfs_argop4_u.opread.count == 0 {
                            8
                        } else {
                            12
                        })
                    {
                        Err(status)
                    } else {
                        let (failure, delay) = {
                            let mut faults = faults.lock().unwrap();
                            (
                                faults.before_operation(op.argop),
                                faults.delay_before_operation(op.argop),
                            )
                        };
                        if let Some(duration) = delay {
                            eprintln!("FAULT delaying operation {}", op.argop);
                            std::thread::sleep(duration);
                        }
                        if let Some(status) = failure {
                            Err(status)
                        } else if let Some(export) = shared.as_deref() {
                            operations::execute_shared(
                                op,
                                export,
                                &mut current,
                                &mut body,
                                remaining & !3,
                                client,
                            )
                        } else {
                            operations::execute(
                                op,
                                exclusive.as_deref_mut().unwrap(),
                                &mut current,
                                &mut body,
                                remaining & !3,
                                client,
                            )
                        }
                    };
                    if result.is_ok() && operations::changes_recovery(op.argop) {
                        save_recovery_or_stop(exclusive.as_deref_mut().unwrap());
                    }
                    response.word(if illegal {
                        nfs_opnum4_NFS4_OP_ILLEGAL
                    } else {
                        op.argop
                    });
                    count += 1;
                    if final_status == 0 {
                        final_status = result.err().unwrap_or(0);
                    }
                    if final_status == 0 {
                        final_status = oversized(body.0.len()).unwrap_or(nfsstat4_NFS4_OK);
                    }
                    response.word(final_status);
                    if final_status != 0 {
                        if op.argop == nfs_opnum4_NFS4_OP_SETATTR {
                            if body.0.is_empty() {
                                response.word(0);
                            } else {
                                response.0.extend(body.0);
                            }
                        } else if final_status == nfsstat4_NFS4ERR_DENIED
                            && matches!(
                                op.argop,
                                nfs_opnum4_NFS4_OP_LOCK | nfs_opnum4_NFS4_OP_LOCKT
                            )
                        {
                            response.0.extend(body.0);
                        }
                        break;
                    }
                    response.0.extend(body.0);
                    if faults
                        .lock()
                        .unwrap()
                        .after_operation(op.argop, sequence.sa_cachethis != 0)
                    {
                        drop_reply = Some(op.argop);
                    }
                }
                response.0[count_offset..count_offset + 4].copy_from_slice(&count.to_be_bytes());
                response.0[..4].copy_from_slice(&final_status.to_be_bytes());
                drop(shared);
                drop(exclusive);
                let cached = SESSIONS
                    .get()
                    .unwrap()
                    .lock()
                    .unwrap()
                    .complete(sequence, &response.0);
                if sequence.sa_cachethis != 0 && !cached {
                    drop_reply = None;
                }
            }
        }
        if final_status != 0 {
            response.0[..4].copy_from_slice(&final_status.to_be_bytes());
        }
        if let Some(operation) = drop_reply {
            if sequence.sa_cachethis == 0 {
                eprintln!("FAULT dropped uncached reply after operation {operation}");
            } else {
                eprintln!("FAULT dropped reply after operation {operation}");
            }
            // The request retains the transport. Shutdown makes the loss
            // visible immediately while NTIRPC still owns the descriptor.
            libc::shutdown((*(*req).rq_xprt).xp_fd, libc::SHUT_RDWR);
            return xprt_stat_XPRT_IDLE;
        }
        (*req).rq_msg.ru.RM_rmb.ru.RP_ar.ru.AR_results.proc_ = Some(encode_wire);
        (*req).rq_msg.ru.RM_rmb.ru.RP_ar.ru.AR_results.where_ = (&raw mut response).cast();
        svc_sendreply(req);
        xprt_stat_XPRT_IDLE
    }
}

unsafe extern "C" fn accept(xprt: *mut SVCXPRT) -> xprt_stat {
    // SAFETY: The accepted connection has yet to be registered for requests.
    unsafe { vfsi_libntirpc_set_process_cb(xprt, Some(process)) };
    xprt_stat_XPRT_IDLE
}

fn reserve_descriptors() -> std::io::Result<()> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: limit is an initialized, writable rlimit and remains live.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == -1 {
            return Err(std::io::Error::last_os_error());
        }
        let target = export::FD_BUDGET.min(limit.rlim_max);
        if limit.rlim_cur < target {
            limit.rlim_cur = target;
            if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) == -1 {
                return Err(std::io::Error::last_os_error());
            }
        }
    }
    Ok(())
}

struct RpcbindRegistration(&'static std::ffi::CStr);

impl Drop for RpcbindRegistration {
    fn drop(&mut self) {
        // SAFETY: The netconfig entry is live for the unregister call and freed here.
        unsafe {
            let config = libntirpc_sys::getnetconfigent(self.0.as_ptr());
            if !config.is_null() {
                libntirpc_sys::rpcb_unset(NFS4_PROGRAM, NFS_V4, config);
                libntirpc_sys::freenetconfigent(config);
            }
        }
    }
}

fn termination_signals() -> std::io::Result<libc::sigset_t> {
    // SAFETY: sigemptyset initializes the set and these calls use it only on
    // this thread, before any NTIRPC workers inherit its signal mask.
    unsafe {
        let mut signals = std::mem::zeroed();
        if libc::sigemptyset(&mut signals) == -1
            || libc::sigaddset(&mut signals, libc::SIGINT) == -1
            || libc::sigaddset(&mut signals, libc::SIGTERM) == -1
        {
            return Err(std::io::Error::last_os_error());
        }
        let error = libc::pthread_sigmask(libc::SIG_BLOCK, &signals, null_mut());
        if error != 0 {
            return Err(std::io::Error::from_raw_os_error(error));
        }
        Ok(signals)
    }
}

fn register_rpcbind(address: &socket2::SockAddr) -> Result<RpcbindRegistration, &'static str> {
    let address_ip = address
        .as_socket()
        .ok_or("rpcbind requires an IP listener")?;
    let (transport, host) = if address_ip.is_ipv4() {
        (c"tcp", c"127.0.0.1")
    } else {
        (c"tcp6", c"::1")
    };
    // SAFETY: rpcbind calls use live netconfig and address storage. The
    // netconfig entry remains owned by this function and is freed below.
    unsafe {
        let config = libntirpc_sys::getnetconfigent(transport.as_ptr());
        if config.is_null() {
            return Err("rpcbind transport is unavailable");
        }
        let mut existing: libc::sockaddr_storage = std::mem::zeroed();
        let mut query = libntirpc_sys::netbuf {
            maxlen: size_of::<libc::sockaddr_storage>() as u32,
            len: 0,
            buf: (&raw mut existing).cast(),
        };
        let registered =
            libntirpc_sys::rpcb_getaddr(NFS4_PROGRAM, NFS_V4, config, &mut query, host.as_ptr());
        let result = if registered {
            Err("rpcbind already has an NFSv4 registration on this transport")
        } else {
            let bound = libntirpc_sys::netbuf {
                maxlen: address.len(),
                len: address.len(),
                buf: address.as_ptr().cast_mut().cast(),
            };
            if libntirpc_sys::rpcb_set(NFS4_PROGRAM, NFS_V4, config, &bound) {
                Ok(RpcbindRegistration(transport))
            } else {
                Err("could not register the NFSv4 listener with rpcbind")
            }
        };
        libntirpc_sys::freenetconfigent(config);
        result
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let mut writable = false;
    let mut slots = session::DEFAULT_SLOTS;
    let mut lease = session::LEASE_SECONDS;
    let mut state_dir = None;
    let mut use_rpcbind = false;
    let mut kerberos_service = None;
    let mut faults = faults::Faults::default();
    let root = loop {
        let arg = args
            .next()
            .ok_or("usage: vnfs-test-server [--rw] [--slots N] [--lease-seconds N] [--state-dir DIRECTORY] [--rpcbind] [--gss SERVICE] [--fail-on OP:N:STATUS] [--delay-on OP:N:MS] [--drop-reply-on OP:N] [--drop-uncached-reply-on OP:N] EXPORT [ADDRESS]")?;
        if arg == "--rw" {
            writable = true;
        } else if arg == "--slots" {
            let count = args.next().ok_or("missing --slots N")?;
            slots = count
                .to_str()
                .and_then(|text| text.parse().ok())
                .filter(|count| (1..=session::MAX_SLOTS).contains(count))
                .ok_or("--slots must be between 1 and 16")?;
        } else if arg == "--lease-seconds" {
            let count = args.next().ok_or("missing --lease-seconds N")?;
            lease = count
                .to_str()
                .and_then(|text| text.parse().ok())
                .filter(|count| (1..=600).contains(count))
                .ok_or("lease must be between 1 and 600 seconds")?;
        } else if arg == "--state-dir" {
            state_dir = Some(PathBuf::from(
                args.next().ok_or("missing --state-dir DIRECTORY")?,
            ));
        } else if arg == "--rpcbind" {
            use_rpcbind = true;
        } else if arg == "--gss" {
            let service = args.next().ok_or("missing --gss SERVICE")?;
            kerberos_service = Some(std::ffi::CString::new(service.as_encoded_bytes())?);
        } else if arg == "--fail-on"
            || arg == "--delay-on"
            || arg == "--drop-reply-on"
            || arg == "--drop-uncached-reply-on"
        {
            let spec = args.next().ok_or("missing fault rule")?;
            let spec = spec.to_str().ok_or("fault rule must be UTF-8")?;
            if arg == "--fail-on" {
                faults.add_failure(spec)?;
            } else if arg == "--delay-on" {
                faults.add_delay(spec)?;
            } else {
                faults.add_drop_reply(spec, arg == "--drop-reply-on")?;
            }
        } else if arg == "--" {
            break PathBuf::from(args.next().ok_or("missing export directory")?);
        } else if arg.as_encoded_bytes().starts_with(b"-") {
            return Err(format!("unknown option {}", arg.to_string_lossy()).into());
        } else {
            break PathBuf::from(arg);
        }
    };
    let address: SocketAddr = args
        .next()
        .unwrap_or_else(|| "127.0.0.1:12049".into())
        .into_string()
        .map_err(|_| "address must be UTF-8")?
        .parse()?;
    if args.next().is_some() || !address.ip().is_loopback() {
        return Err("expected an export directory and optional loopback address".into());
    }

    if let Some(service) = kerberos_service.as_deref() {
        configure_kerberos(service)?;
    }
    KERBEROS_ONLY
        .set(kerberos_service.is_some())
        .map_err(|_| "authentication already initialized")?;
    reserve_descriptors()?;
    session::LEASE
        .set(lease)
        .map_err(|_| "lease already initialized")?;
    let mut export = export::Export::open(&root, writable)?;
    if let Some(dir) = state_dir {
        let dir = dir.canonicalize()?;
        if dir.starts_with(root.canonicalize()?) {
            return Err("recovery state must be outside the export".into());
        }
        export.enable_recovery(&dir, std::time::Duration::from_secs(lease.into()))?;
    }
    EXPORT
        .set(RwLock::new(export))
        .map_err(|_| "export already initialized")?;
    FAULTS
        .set(Mutex::new(faults))
        .map_err(|_| "faults already initialized")?;
    SESSIONS
        .set(Mutex::new(session::Sessions::new(slots)?))
        .map_err(|_| "sessions already initialized")?;
    let listener = socket2::Socket::new(
        socket2::Domain::for_address(address),
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )?;
    listener.set_reuse_address(true)?;
    listener.bind(&address.into())?;
    listener.listen(128)?;
    let bound_addr = listener.local_addr()?;
    let bound = bound_addr
        .as_socket()
        .ok_or("listener does not have an IP address")?;

    let signals = use_rpcbind.then(termination_signals).transpose()?;

    // SAFETY: All fields have valid zero representations. The callbacks remain
    // live for the entire service lifetime. The main thread initializes once.
    unsafe {
        let mut params: svc_init_params = std::mem::zeroed();
        params.flags = (SVC_INIT_EPOLL | SVC_INIT_NOREG_XPRTS) as _;
        params.max_events = 16;
        // Reserve workers for the negotiated slots alongside transport
        // event processing. Otherwise a full 16-slot wave runs in batches.
        params.ioq_thrd_max = slots + 16;
        params.alloc_cb = Some(allocate);
        params.free_cb = Some(release);
        if !svc_init(&mut params) {
            return Err("RPC initialization failed".into());
        }
        let xprt = svc_vc_ncreatef(
            listener.into_raw_fd(),
            0,
            0,
            SVC_CREATE_FLAG_CLOSE | SVC_CREATE_FLAG_XPRT_NOREG,
        );
        if xprt.is_null() {
            return Err("RPC listener creation failed".into());
        }
        (*xprt).xp_dispatch.rendezvous_cb = Some(accept);
        if svc_rqst_evchan_reg(0, xprt, 0) != 0 {
            return Err("RPC listener registration failed".into());
        }
    }
    if let Some(signals) = signals {
        let _registration = register_rpcbind(&bound_addr)?;
        println!("LISTEN {bound}");
        let mut signal = 0;
        // SAFETY: The termination signals are blocked in all server threads.
        let error = unsafe { libc::sigwait(&signals, &mut signal) };
        return if error == 0 {
            Ok(())
        } else {
            Err(std::io::Error::from_raw_os_error(error).into())
        };
    }
    println!("LISTEN {bound}");
    loop {
        std::thread::park();
    }
}

fn main() -> std::process::ExitCode {
    if let Err(error) = run() {
        eprintln!("vnfs-test-server: {error}");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}
