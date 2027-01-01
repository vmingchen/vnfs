use std::ffi::c_void;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::Result as IoResult;
use std::net::SocketAddr;
use std::os::fd::{AsFd, IntoRawFd};
use std::path::PathBuf;
use std::ptr::null_mut;
use std::sync::{Mutex, OnceLock, RwLock};

use libntirpc_sys::{
    SVC_CREATE_FLAG_CLOSE, SVC_CREATE_FLAG_XPRT_NOREG, SVC_INIT_EPOLL, SVC_INIT_NOREG_XPRTS,
    SVCXPRT, XDR, auth_stat_AUTH_OK, svc_auth_authenticate, svc_init, svc_init_params, svc_req,
    svc_sendreply, svc_vc_ncreatef, svcerr_auth, svcerr_decode, svcerr_noproc, svcerr_noprog,
    svcerr_progvers, svcerr_systemerr, vfsi_libntirpc_set_process_cb, xdr_void, xprt_stat,
    xprt_stat_XPRT_IDLE,
};
use nfsv41_sys::*;

mod callback;
mod export;
mod faults;
mod legacy;
mod legacy_callback;
mod locking;
mod offload;
mod operations;
mod pnfs;
mod posix_acl;
mod recall;
mod referral;
mod session;
mod wire;

static REQUEST_HASH: OnceLock<RandomState> = OnceLock::new();
static SESSIONS: OnceLock<Mutex<session::Sessions>> = OnceLock::new();
static FAULTS: OnceLock<Mutex<faults::Faults>> = OnceLock::new();
static EXPORT_SECURITY: OnceLock<ExportSecurity> = OnceLock::new();
static PROTOCOL: OnceLock<ProtocolConfig> = OnceLock::new();
const ALL_MINOR_VERSIONS: u8 = 0b111;

struct ProtocolConfig {
    minor_versions: u8,
    rename2: bool,
    try_group: bool,
    enforce_utf8_validation: bool,
}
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
    fn gss_export_name(minor_status: *mut u32, name: *mut c_void, buffer: *mut GssBuffer) -> u32;
    fn gss_release_buffer(minor_status: *mut u32, buffer: *mut GssBuffer) -> u32;
}

#[cfg(feature = "rpcsec-gss")]
#[repr(C)]
struct GssBuffer {
    length: usize,
    value: *mut c_void,
}

unsafe fn rpc_principal(req: &svc_req) -> Result<session::Principal, nfsstat4> {
    use libntirpc_sys::{AUTH_NONE, AUTH_SYS, authunix_parms};
    match req.rq_msg.cb_cred.oa_flavor as u32 {
        AUTH_NONE => Ok(session::Principal::Anonymous),
        AUTH_SYS => {
            let credential = req.rq_msg.rq_cred_body.as_ptr().cast::<authunix_parms>();
            // SAFETY: NTIRPC decoded AUTH_SYS into this request-owned buffer
            // before dispatch. The byte array does not declare native alignment.
            let credential = unsafe { credential.read_unaligned() };
            Ok(session::Principal::Unix {
                uid: credential.aup_uid,
                gid: credential.aup_gid,
            })
        }
        #[cfg(feature = "rpcsec-gss")]
        libntirpc_sys::RPCSEC_GSS if !req.rq_clntname.is_null() => {
            let mut minor_status = 0;
            let mut buffer = GssBuffer {
                length: 0,
                value: null_mut(),
            };
            // SAFETY: For an authenticated GSS request, NTIRPC holds the
            // established context and its client name through dispatch. GSS
            // owns the exported buffer until gss_release_buffer.
            unsafe {
                if gss_export_name(&mut minor_status, req.rq_clntname.cast(), &mut buffer) != 0 {
                    return Err(nfsstat4_NFS4ERR_WRONG_CRED);
                }
                let principal = if buffer.length == 0 || buffer.value.is_null() {
                    Err(nfsstat4_NFS4ERR_WRONG_CRED)
                } else {
                    Ok(session::Principal::Gss(
                        std::slice::from_raw_parts(buffer.value.cast::<u8>(), buffer.length)
                            .to_vec(),
                    ))
                };
                gss_release_buffer(&mut minor_status, &mut buffer);
                principal
            }
        }
        _ => Err(nfsstat4_NFS4ERR_WRONG_CRED),
    }
}

fn finish_creates_or_stop(current: &mut operations::Current) {
    if let Err(error) = current.create_sync.finish() {
        // As with recovery persistence, earlier OPENs already changed state.
        // Never cache or send a successful prefix of uncertain durability.
        eprintln!("could not persist NFS creates: {error}");
        std::process::exit(1);
    }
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
        offload::expire_clients(&expired);
        // Keep admissions paused until expired shares and locks are gone.
        // Running compounds release their export guards before finishing slots.
        let mut export = EXPORT.get().unwrap().write().unwrap();
        export.expire_clients(&expired);
        save_recovery_or_stop(&mut export);
    }
    sessions
}

fn illegal_operation(op: nfs_opnum4, minor: u32, rename2: bool) -> bool {
    if op == nfs_opnum4_NFS4_OP_TRY_GROUP {
        return minor != 2 || !PROTOCOL.get().is_some_and(|p| p.try_group);
    }
    if op == nfs_opnum4_NFS4_OP_RENAME2 {
        return minor != 2 || !rename2;
    }
    op == nfs_opnum4_NFS4_OP_ILLEGAL || (minor == 1 && op >= nfs_opnum4_NFS4_OP_ALLOCATE)
}

const SESSION_SETUP_REPLY_BYTES: usize = 128;

unsafe fn exchange_id(
    sessions: &mut session::Sessions,
    args: EXCHANGE_ID4args,
    req: &svc_req,
) -> Result<EXCHANGE_ID4resok, nfsstat4> {
    const REQUEST_FLAGS: u32 = EXCHGID4_FLAG_SUPP_MOVED_REFER
        | EXCHGID4_FLAG_SUPP_MOVED_MIGR
        | EXCHGID4_FLAG_BIND_PRINC_STATEID
        | EXCHGID4_FLAG_MASK_PNFS
        | EXCHGID4_FLAG_UPD_CONFIRMED_REC_A;
    if args.eia_flags & !REQUEST_FLAGS != 0 {
        return Err(nfsstat4_NFS4ERR_INVAL);
    }
    // Never register an unprotected client in response to a request for
    // machine credentials or a shared secret (RFC 8881 section 18.35).
    #[allow(non_upper_case_globals)]
    match args.eia_state_protect.spa_how {
        state_protect_how4_SP4_NONE => {}
        state_protect_how4_SP4_SSV => return Err(nfsstat4_NFS4ERR_ENCR_ALG_UNSUPP),
        _ => return Err(nfsstat4_NFS4ERR_INVAL),
    }
    let owner = args.eia_clientowner;
    let length = owner.co_ownerid.co_ownerid_len as usize;
    if length == 0 || length > 1024 {
        return Err(nfsstat4_NFS4ERR_INVAL);
    }
    // SAFETY: The compound request retains the decoded client owner.
    let name =
        unsafe { std::slice::from_raw_parts(owner.co_ownerid.co_ownerid_val.cast(), length) };
    // SAFETY: Only authenticated RPC requests reach EXCHANGE_ID.
    let principal = unsafe { rpc_principal(req)? };
    let export = EXPORT.get().unwrap();
    let referrals = export.read().unwrap().referrals;
    if args.eia_flags & EXCHGID4_FLAG_UPD_CONFIRMED_REC_A != 0 {
        let client = sessions.update_confirmed(name, owner.co_verifier, &principal)?;
        return Ok(sessions.exchange_result(client, referrals));
    }
    let (client, retired) = sessions.exchange(name, owner.co_verifier, principal, |id| {
        has_client_state(&export.read().unwrap(), id)
    })?;
    if let Some(retired) = retired {
        offload::expire_clients(&[retired]);
        let mut export = export.write().unwrap();
        export.expire_clients(&[retired]);
        save_recovery_or_stop(&mut export);
    }
    Ok(sessions.exchange_result(client, referrals))
}

unsafe fn create_session(
    sessions: &mut session::Sessions,
    args: CREATE_SESSION4args,
    minor: u32,
    req: &svc_req,
    connection: session::Connection,
) -> Result<CREATE_SESSION4resok, nfsstat4> {
    // SAFETY: Only authenticated RPC requests reach CREATE_SESSION.
    let principal = unsafe { rpc_principal(req)? };
    let (reply, retired) = sessions.create(args, Some(connection), &principal, |id, client| {
        // SAFETY: The decoded parameters and incoming transport remain live.
        unsafe { callback::Channel::create(req.rq_xprt, args, id, minor, client) }
            .map(std::sync::Arc::new)
    })?;
    offload::expire_clients(&retired);
    let mut export = EXPORT.get().unwrap().write().unwrap();
    export.remember_client(args.csa_clientid, sessions.identity(args.csa_clientid));
    if export.confirm_client(args.csa_clientid, &retired) {
        save_recovery_or_stop(&mut export);
    }
    Ok(reply)
}

fn has_client_state(export: &export::Export, id: u64) -> bool {
    export.has_opens(id) || export.layouts.live().any(|(client, ..)| client == id)
}

fn destroy_client(sessions: &mut session::Sessions, id: u64) -> Result<(), nfsstat4> {
    let mut export = EXPORT.get().unwrap().write().unwrap();
    sessions.destroy_client(id, has_client_state(&export, id))?;
    offload::expire_clients(&[id]);
    export.expire_clients(&[id]);
    Ok(())
}

#[derive(Clone, Copy)]
struct ExportSecurity {
    unix_flavors: &'static [u32],
    kerberos_services: &'static [u32],
}

impl ExportSecurity {
    const UNIX_DEFAULT: &'static [u32] = &[libntirpc_sys::AUTH_SYS, libntirpc_sys::AUTH_NONE];

    fn kerberos_only(self) -> bool {
        !self.kerberos_services.is_empty() && self.unix_flavors.is_empty()
    }

    fn accepts(self, req: &svc_req) -> bool {
        let flavor = req.rq_msg.cb_cred.oa_flavor as u32;
        if flavor == libntirpc_sys::RPCSEC_GSS {
            !self.kerberos_services.is_empty()
                && rpc_gss_service(req)
                    .is_some_and(|service| self.kerberos_services.contains(&service))
        } else {
            self.unix_flavors.contains(&flavor)
        }
    }
}

// These are the leading fields of ntirpc's C struct rpc_gss_cred.
#[cfg(feature = "rpcsec-gss")]
#[repr(C)]
struct RpcGssCredentialHeader {
    version: u32,
    procedure: u32,
    sequence: u32,
    service: u32,
}

fn rpc_gss_service(req: &svc_req) -> Option<u32> {
    #[cfg(feature = "rpcsec-gss")]
    {
        // SAFETY: The caller checks RPCSEC_GSS on a request authenticated by
        // ntirpc, which decoded its credential into the live native buffer.
        let credential = unsafe {
            req.rq_msg
                .rq_cred_body
                .as_ptr()
                .cast::<RpcGssCredentialHeader>()
                .read_unaligned()
        };
        Some(credential.service)
    }
    #[cfg(not(feature = "rpcsec-gss"))]
    {
        let _ = req;
        None
    }
}

fn export_security() -> ExportSecurity {
    EXPORT_SECURITY.get().copied().unwrap_or(ExportSecurity {
        unix_flavors: ExportSecurity::UNIX_DEFAULT,
        kerberos_services: &[],
    })
}

#[allow(non_upper_case_globals)]
fn permits_security_discovery(operation: nfs_opnum4, flavor: i32) -> bool {
    !export_security().kerberos_services.is_empty()
        && flavor != libntirpc_sys::RPCSEC_GSS as i32
        && matches!(
            operation,
            nfs_opnum4_NFS4_OP_PUTROOTFH
                | nfs_opnum4_NFS4_OP_PUTPUBFH
                | nfs_opnum4_NFS4_OP_PUTFH
                | nfs_opnum4_NFS4_OP_SECINFO
                | nfs_opnum4_NFS4_OP_SECINFO_NO_NAME
        )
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
        if compound.minorversion != 0
            && (first.argop != nfs_opnum4_NFS4_OP_SEQUENCE
                || first.nfs_argop4_u.opsequence.sa_cachethis == 0)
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
        let protocol = PROTOCOL.get().unwrap();
        let enabled = protocol
            .minor_versions
            .checked_shr(args.minorversion)
            .is_some_and(|versions| versions & 1 != 0);
        let tag_len = args.tag.utf8string_len as usize;
        let rejection = if !enabled {
            Some(nfsstat4_NFS4ERR_MINOR_VERS_MISMATCH)
        } else if tag_len > libc::NAME_MAX as usize
            || (tag_len != 0 && protocol.enforce_utf8_validation
                // The decoded tag is borrowed from the live XDR request.
                && !operations::valid_utf8(std::slice::from_raw_parts(args.tag.utf8string_val.cast(), tag_len)))
        {
            Some(nfsstat4_NFS4ERR_INVAL)
        } else {
            None
        };
        if rejection.is_none() && args.minorversion == 0 {
            return legacy::compound(req, args, arguments.fingerprint);
        }
        let connection = if rejection.is_none() && args.argarray.argarray_len != 0 {
            let Ok(connection) = session::Connection::new((*(*req).rq_xprt).xp_fd) else {
                return svcerr_systemerr(req);
            };
            let first = &*args.argarray.argarray_val;
            if first.argop == nfs_opnum4_NFS4_OP_SEQUENCE {
                return sequence_compound(req, args, arguments.fingerprint, connection);
            }
            Some(connection)
        } else {
            None
        };
        let mut result: COMPOUND4res = std::mem::zeroed();
        if enabled {
            result.tag = args.tag;
        }
        let mut operation: nfs_resop4 = std::mem::zeroed();
        let mut drop_reply = None;
        let mut rebound = None;
        let mut pending_delivery = None;
        result.status = if let Some(status) = rejection {
            status
        } else if args.argarray.argarray_len == 0 {
            nfsstat4_NFS4_OK
        } else {
            let first = &*args.argarray.argarray_val;
            let connection = connection.unwrap();
            let mut sessions = sessions_and_reap();
            let only = args.argarray.argarray_len == 1;
            // UNIX flavors are export policy. Session setup has no export.
            let security = export_security();
            let wrong_security = security.kerberos_only()
                && (*req).rq_msg.cb_cred.oa_flavor != libntirpc_sys::RPCSEC_GSS as i32;
            let setup = matches!(
                first.argop,
                nfs_opnum4_NFS4_OP_EXCHANGE_ID
                    | nfs_opnum4_NFS4_OP_CREATE_SESSION
                    | nfs_opnum4_NFS4_OP_BIND_CONN_TO_SESSION
                    | nfs_opnum4_NFS4_OP_DESTROY_SESSION
                    | nfs_opnum4_NFS4_OP_DESTROY_CLIENTID
            );
            let setup_replay = |sessions: &session::Sessions| {
                first.argop == nfs_opnum4_NFS4_OP_CREATE_SESSION
                    && sessions.cached_creation(first.nfs_argop4_u.opcreate_session)
            };
            let mut inject = setup && only && !wrong_security && !setup_replay(&sessions);
            let (mut failure, delay) = if inject {
                operation_faults(first.argop)
            } else {
                (None, None)
            };
            if let Some(delay) = delay {
                drop(sessions);
                delay_operation(first.argop, delay);
                sessions = sessions_and_reap();
                if setup_replay(&sessions) {
                    inject = false;
                    failure = None;
                }
            }
            let status = if let Some(status) = failure {
                operation.resop = first.argop;
                operation.nfs_resop4_u.opillegal.status = status;
                status
            } else {
                match first.argop {
                    nfs_opnum4_NFS4_OP_EXCHANGE_ID => {
                        let status = if !only {
                            Err(nfsstat4_NFS4ERR_NOT_ONLY_OP)
                        } else if wrong_security {
                            Err(nfsstat4_NFS4ERR_WRONG_CRED)
                        } else {
                            exchange_id(&mut sessions, first.nfs_argop4_u.opexchange_id, &*req)
                        };
                        operation.resop = first.argop;
                        operation.nfs_resop4_u.opexchange_id.eir_status =
                            status.as_ref().err().copied().unwrap_or(nfsstat4_NFS4_OK);
                        if let Ok(reply) = status {
                            operation
                                .nfs_resop4_u
                                .opexchange_id
                                .EXCHANGE_ID4res_u
                                .eir_resok4 = reply;
                        }
                        operation.nfs_resop4_u.opexchange_id.eir_status
                    }
                    nfs_opnum4_NFS4_OP_CREATE_SESSION => {
                        let status = if !only {
                            Err(nfsstat4_NFS4ERR_NOT_ONLY_OP)
                        } else if wrong_security {
                            Err(nfsstat4_NFS4ERR_WRONG_CRED)
                        } else {
                            create_session(
                                &mut sessions,
                                first.nfs_argop4_u.opcreate_session,
                                args.minorversion,
                                &*req,
                                connection,
                            )
                        };
                        operation.resop = first.argop;
                        operation.nfs_resop4_u.opcreate_session.csr_status =
                            status.as_ref().err().copied().unwrap_or(nfsstat4_NFS4_OK);
                        if let Ok(reply) = status {
                            operation
                                .nfs_resop4_u
                                .opcreate_session
                                .CREATE_SESSION4res_u
                                .csr_resok4 = reply;
                        }
                        operation.nfs_resop4_u.opcreate_session.csr_status
                    }
                    nfs_opnum4_NFS4_OP_BIND_CONN_TO_SESSION => {
                        let result = if !only {
                            Err(nfsstat4_NFS4ERR_NOT_ONLY_OP)
                        } else if wrong_security {
                            Err(nfsstat4_NFS4ERR_WRONG_CRED)
                        } else {
                            sessions.bind(first.nfs_argop4_u.opbind_conn_to_session, (*req).rq_xprt)
                        };
                        let status = result.as_ref().err().copied().unwrap_or(nfsstat4_NFS4_OK);
                        operation.resop = first.argop;
                        operation.nfs_resop4_u.opbind_conn_to_session.bctsr_status = status;
                        if let Ok((reply, callback)) = result {
                            rebound = callback;
                            sessions.associate(reply.bctsr_sessid, connection);
                            operation
                                .nfs_resop4_u
                                .opbind_conn_to_session
                                .BIND_CONN_TO_SESSION4res_u
                                .bctsr_resok4 = reply;
                        }
                        status
                    }
                    nfs_opnum4_NFS4_OP_DESTROY_SESSION => {
                        let result = if !only {
                            Err(nfsstat4_NFS4ERR_NOT_ONLY_OP)
                        } else if wrong_security {
                            Err(nfsstat4_NFS4ERR_WRONG_CRED)
                        } else {
                            sessions.destroy_session(
                                first.nfs_argop4_u.opdestroy_session.dsa_sessionid,
                                connection,
                                None,
                            )
                        };
                        let status = match result {
                            Ok(pending) => {
                                pending_delivery = pending;
                                nfsstat4_NFS4_OK
                            }
                            Err(error) => error,
                        };
                        operation.resop = first.argop;
                        operation.nfs_resop4_u.opdestroy_session.dsr_status = status;
                        status
                    }
                    nfs_opnum4_NFS4_OP_DESTROY_CLIENTID => {
                        let result = if !only {
                            Err(nfsstat4_NFS4ERR_NOT_ONLY_OP)
                        } else if wrong_security {
                            Err(nfsstat4_NFS4ERR_WRONG_CRED)
                        } else {
                            let id = first.nfs_argop4_u.opdestroy_clientid.dca_clientid;
                            destroy_client(&mut sessions, id)
                        };
                        let status = result.err().unwrap_or(nfsstat4_NFS4_OK);
                        operation.resop = first.argop;
                        operation.nfs_resop4_u.opdestroy_clientid.dcr_status = status;
                        status
                    }
                    _ => {
                        // As in nfsd's nfs41_check_op_ordering, return the first
                        // operation's error. All result arms start with status.
                        let (opcode, status) = if illegal_operation(
                            first.argop,
                            args.minorversion,
                            protocol.rename2,
                        ) {
                            (nfs_opnum4_NFS4_OP_ILLEGAL, nfsstat4_NFS4ERR_OP_ILLEGAL)
                        } else {
                            (first.argop, nfsstat4_NFS4ERR_OP_NOT_IN_SESSION)
                        };
                        operation.resop = opcode;
                        operation.nfs_resop4_u.opillegal.status = status;
                        status
                    }
                }
            };
            let cached = first.argop == nfs_opnum4_NFS4_OP_CREATE_SESSION;
            if inject
                && status == nfsstat4_NFS4_OK
                && FAULTS
                    .get()
                    .unwrap()
                    .lock()
                    .unwrap()
                    .after_operation(first.argop, cached)
            {
                drop_reply = Some((first.argop, cached));
            }
            status
        };
        if let Some((op, cached)) = drop_reply {
            drop_operation_reply(req, op, cached);
            if let Some(delivery) = pending_delivery {
                delivery.start();
            }
            return xprt_stat_XPRT_IDLE;
        }
        if operation.resop != 0 {
            result.resarray.resarray_len = 1;
            result.resarray.resarray_val = &raw mut operation;
        }
        (*req).rq_msg.ru.RM_rmb.ru.RP_ar.ru.AR_results.proc_ = Some(encode_reply);
        (*req).rq_msg.ru.RM_rmb.ru.RP_ar.ru.AR_results.where_ = (&raw mut result).cast();
        if svc_sendreply(req) == xprt_stat_XPRT_IDLE
            && let Some(rebound) = rebound
        {
            rebound.complete();
        }
        if let Some(delivery) = pending_delivery {
            delivery.start();
        }
        xprt_stat_XPRT_IDLE
    }
}

fn encode_session_setup(
    result: &mut nfs_resop4,
    body: &mut operations::Words,
) -> Result<(), nfsstat4> {
    let mut buffer = [0u32; SESSION_SETUP_REPLY_BYTES / 4 + 2];
    // SAFETY: The result owns its decoded pointers. The scratch buffer has
    // initialized writable storage and sufficient room for both fixed replies.
    unsafe {
        let mut xdr: XDR = std::mem::zeroed();
        libntirpc_sys::xdrmem_ncreate(
            &mut xdr,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
            libntirpc_sys::xdr_op_XDR_ENCODE,
        );
        if !xdr_wrap_nfs_resop4((&raw mut xdr).cast(), result) {
            return Err(nfsstat4_NFS4ERR_SERVERFAULT);
        }
        let used = (*xdr.x_ops).x_getpostn.unwrap()(&mut xdr) as usize;
        let bytes = std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), used);
        body.0.extend(&bytes[8..]); // The compound encoder writes the opcode and status.
    }
    Ok(())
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

fn operation_faults(operation: nfs_opnum4) -> (Option<nfsstat4>, Option<std::time::Duration>) {
    let mut faults = FAULTS.get().unwrap().lock().unwrap();
    (
        faults.before_operation(operation),
        faults.delay_before_operation(operation),
    )
}

fn delay_operation(operation: nfs_opnum4, delay: std::time::Duration) {
    eprintln!("FAULT delaying operation {operation}");
    std::thread::sleep(delay);
}

fn operation_fault(operation: nfs_opnum4) -> Option<nfsstat4> {
    apply_fault(operation).0
}

fn compound_fault(
    current: &mut operations::Current,
    previous: nfs_opnum4,
    operation: nfs_opnum4,
) -> Option<nfsstat4> {
    if operation != nfs_opnum4_NFS4_OP_TRY_GROUP {
        current.group_parent = None;
    }
    let (failure, delayed) = apply_fault(operation);
    // Delayed GETATTR must see changes made during the injected pause.
    current.after_lookup = operation == nfs_opnum4_NFS4_OP_GETATTR
        && previous == nfs_opnum4_NFS4_OP_LOOKUP
        && !delayed;
    failure
}

fn apply_fault(operation: nfs_opnum4) -> (Option<nfsstat4>, bool) {
    let (failure, delay) = operation_faults(operation);
    if let Some(delay) = delay {
        delay_operation(operation, delay);
    }
    (failure, delay.is_some())
}

unsafe fn drop_operation_reply(req: *mut svc_req, op: nfs_opnum4, cached: bool) {
    if cached {
        eprintln!("FAULT dropped reply after operation {op}");
    } else {
        eprintln!("FAULT dropped uncached reply after operation {op}");
    }
    // SAFETY: The request retains the transport. Shutdown makes the loss
    // visible immediately while NTIRPC still owns the descriptor.
    unsafe { libc::shutdown((*(*req).rq_xprt).xp_fd, libc::SHUT_RDWR) };
}

#[allow(non_upper_case_globals)]
fn error_result_size(operation: nfs_opnum4) -> usize {
    8 + match operation {
        nfs_opnum4_NFS4_OP_SETATTR
        | nfs_opnum4_NFS4_OP_GETDEVICEINFO
        | nfs_opnum4_NFS4_OP_LAYOUTGET => 4,
        nfs_opnum4_NFS4_OP_COPY => 8,
        nfs_opnum4_NFS4_OP_LOCK | nfs_opnum4_NFS4_OP_LOCKT => 32,
        _ => 0,
    }
}

#[allow(non_upper_case_globals)]
fn structured_error(operation: nfs_opnum4, status: nfsstat4) -> bool {
    matches!(
        (operation, status),
        (
            nfs_opnum4_NFS4_OP_LOCK | nfs_opnum4_NFS4_OP_LOCKT,
            nfsstat4_NFS4ERR_DENIED
        ) | (nfs_opnum4_NFS4_OP_GETDEVICEINFO, nfsstat4_NFS4ERR_TOOSMALL)
            | (
                nfs_opnum4_NFS4_OP_LAYOUTGET,
                nfsstat4_NFS4ERR_LAYOUTTRYLATER
            )
            | (nfs_opnum4_NFS4_OP_SETCLIENTID, nfsstat4_NFS4ERR_CLID_INUSE)
            | (nfs_opnum4_NFS4_OP_COPY, nfsstat4_NFS4ERR_OFFLOAD_NO_REQS)
    )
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
fn handle_navigation(op: nfs_opnum4) -> bool {
    matches!(
        op,
        nfs_opnum4_NFS4_OP_PUTFH
            | nfs_opnum4_NFS4_OP_PUTROOTFH
            | nfs_opnum4_NFS4_OP_GETFH
            | nfs_opnum4_NFS4_OP_SAVEFH
            | nfs_opnum4_NFS4_OP_RESTOREFH
            | nfs_opnum4_NFS4_OP_LOOKUP
            | nfs_opnum4_NFS4_OP_GETATTR
    )
}

// SAFETY: The caller supplies live, decoded XDR operations.
#[allow(non_upper_case_globals)]
unsafe fn exclusive_create(op: &nfs_argop4) -> bool {
    if op.argop != nfs_opnum4_NFS4_OP_OPEN {
        return false;
    }
    // SAFETY: The opcode and opentype select the active union members.
    unsafe {
        let open = &op.nfs_argop4_u.opopen;
        open.claim.claim == open_claim_type4_CLAIM_NULL
            && open.openhow.opentype == opentype4_OPEN4_CREATE
            && matches!(
                open.openhow.openflag4_u.how.mode,
                createmode4_EXCLUSIVE4 | createmode4_EXCLUSIVE4_1
            )
    }
}

// SAFETY: The caller supplies live decoded operations.
#[allow(non_upper_case_globals)]
unsafe fn plain_verifier(op: &nfs_argop4) -> Option<[u8; 8]> {
    // SAFETY: Check each discriminant before accessing a union member.
    unsafe {
        if !exclusive_create(op) {
            return None;
        }
        let how = &op.nfs_argop4_u.opopen.openhow.openflag4_u.how;
        let verifier = match how.mode {
            createmode4_EXCLUSIVE4 => how.createhow4_u.createverf,
            createmode4_EXCLUSIVE4_1 => {
                let create = &how.createhow4_u.ch_createboth;
                if create.cva_attrs.attrmask.map != [0; 3] {
                    return None;
                }
                create.cva_verf
            }
            _ => return None,
        };
        Some(verifier.map(|byte| byte.to_ne_bytes()[0]))
    }
}

#[allow(non_upper_case_globals)]
unsafe fn sequence_compound(
    req: *mut svc_req,
    args: &COMPOUND4args,
    fingerprint: Option<u64>,
    connection: session::Connection,
) -> xprt_stat {
    // SAFETY: The caller owns the live request and decoded SEQUENCE compound.
    unsafe {
        let ops = std::slice::from_raw_parts(
            args.argarray.argarray_val,
            args.argarray.argarray_len as usize,
        );
        let sequence = ops[0].nfs_argop4_u.opsequence;
        let flavor = (*req).rq_msg.cb_cred.oa_flavor;
        let wrong_security = !export_security().accepts(&*req);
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
        let mut pending_offloads = Vec::new();
        let mut pending_deliveries = Vec::new();
        let mut pending_recalls = Vec::new();
        let mut pending_getattr = Vec::new();
        let stream = (*req).rq_xdrs;
        let position = (*(*stream).x_ops).x_getpostn.unwrap()(stream);
        let reply_header_bytes =
            response.0.len() + 40 + 24 + ops.get(1).map_or(0, |op| error_result_size(op.argop));
        let faults = FAULTS.get().unwrap();
        let mut sequence_delay = None;
        let (admission, channel, backchannel_flags) = {
            let mut sessions = sessions_and_reap();
            let admission = sessions.sequence(
                sequence,
                position,
                reply_header_bytes,
                (wrong_security, fingerprint),
                || {
                    let mut faults = faults.lock().unwrap();
                    sequence_delay = faults.delay_before_operation(nfs_opnum4_NFS4_OP_SEQUENCE);
                    let failure = faults.before_operation(nfs_opnum4_NFS4_OP_SEQUENCE);
                    failure.map_or(Ok(()), Err)
                },
            );
            if admission.is_ok() && !wrong_security {
                sessions.associate(sequence.sa_sessionid, connection);
            }
            let callback = if args.minorversion >= 1
                && matches!(admission, Ok(session::Admission::New { .. }))
            {
                sessions.callback_route(sequence.sa_sessionid, args.minorversion)
            } else {
                None
            };
            let backchannel_flags = match &admission {
                Ok(
                    session::Admission::New { client, .. }
                    | session::Admission::UncachedReplay { client, .. },
                ) => sessions.backchannel_flags(*client),
                _ => 0,
            };
            (admission, callback, backchannel_flags)
        };
        if let Some(delay) = sequence_delay {
            eprintln!("FAULT delaying operation {nfs_opnum4_NFS4_OP_SEQUENCE}");
            std::thread::sleep(delay);
        }
        match admission {
            Err(error) => {
                response.word(error);
                final_status = error;
            }
            Ok(session::Admission::Replay(cached)) => response.0 = cached,
            Ok(session::Admission::UncachedReplay {
                client,
                highest_slot,
                error,
            }) => {
                let flags = EXPORT.get().unwrap().read().unwrap().sequence_flags(client);
                encode_sequence(
                    &mut response,
                    sequence,
                    highest_slot,
                    flags | backchannel_flags,
                );
                if let Some(op) = ops.get(1) {
                    let (opcode, status) =
                        error.unwrap_or((op.argop, nfsstat4_NFS4ERR_RETRY_UNCACHED_REP));
                    final_status = status;
                    response.0[count_offset..count_offset + 4].copy_from_slice(&2u32.to_be_bytes());
                    response.word(opcode);
                    response.word(status);
                    if opcode == nfs_opnum4_NFS4_OP_SETATTR {
                        response.word(0);
                    }
                }
            }
            Ok(session::Admission::New {
                client,
                limits,
                highest_slot,
            }) => {
                let mut current = operations::Current::new(args.minorversion);
                if operations::inter_copy::enabled() && args.minorversion == 2 {
                    let fd = std::os::fd::BorrowedFd::borrow_raw((*(*req).rq_xprt).xp_fd);
                    current.peer = socket2::SockRef::from(&fd)
                        .peer_addr()
                        .ok()
                        .and_then(|a| a.as_socket())
                        .map(|a| a.ip());
                }
                current.backchannel = channel.map(|channel| (sequence, channel));
                let export = EXPORT.get().unwrap();
                let read = export.read().unwrap();
                let operation_limit = limits[3] as usize;
                let prefix = &ops[1..ops.len().min(operation_limit)];
                let (shared, mut exclusive) =
                    if !read.grace_expired() && operations::can_execute_shared(prefix, &read) {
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
                encode_sequence(
                    &mut response,
                    sequence,
                    highest_slot,
                    flags | backchannel_flags,
                );
                if faults
                    .lock()
                    .unwrap()
                    .after_operation(nfs_opnum4_NFS4_OP_SEQUENCE, sequence.sa_cachethis != 0)
                {
                    drop_reply = Some((nfs_opnum4_NFS4_OP_SEQUENCE, sequence.sa_cachethis != 0));
                }
                let limit = if sequence.sa_cachethis != 0 {
                    limits[1].min(limits[2]) as usize
                } else {
                    limits[1] as usize
                };
                let mut count = 1u32;
                let mut uncached_error = None;
                let mut destroyed_session = false;
                let mut body = operations::Words::default();
                for (position, op) in ops.iter().enumerate().skip(1) {
                    // Group opens and PUTFH/CLOSE waves hold the export write
                    // lock throughout. Persist their net change before any
                    // other operation can release the lock or expose state.
                    if current.pending_group_recovery
                        && !matches!(
                            op.argop,
                            nfs_opnum4_NFS4_OP_TRY_GROUP
                                | nfs_opnum4_NFS4_OP_PUTFH
                                | nfs_opnum4_NFS4_OP_CLOSE
                        )
                    {
                        save_recovery_or_stop(exclusive.as_deref_mut().unwrap());
                        current.pending_group_recovery = false;
                    }
                    // Keep a pending barrier only across handle navigation
                    // and exclusive creates. COPY and session operations can
                    // drop the export lock. Other OPENs can truncate files.
                    if exclusive_create(op) {
                        // prefix excludes SEQUENCE, so position indexes the
                        // *next* operation. Never look beyond the session limit.
                        current.create_sync.batch = prefix
                            .get(position..)
                            .and_then(|tail| {
                                tail.iter().find(|next| !handle_navigation(next.argop))
                            })
                            .is_some_and(|next| exclusive_create(next));
                        if current.create_sync.batch
                            && current.saved_parent()
                            && current.create_sync.can_prepare()
                            && plain_verifier(op).is_some()
                        {
                            // GETFH, RESTOREFH, OPEN keeps selecting this saved parent.
                            current.create_sync.future.clear();
                            // Keep descriptor pressure bounded even on long compounds.
                            const WINDOW: usize = 32;
                            for group in prefix[position..]
                                .as_chunks::<3>()
                                .0
                                .iter()
                                .take(WINDOW - 1)
                            {
                                if group[0].argop != nfs_opnum4_NFS4_OP_GETFH
                                    || group[1].argop != nfs_opnum4_NFS4_OP_RESTOREFH
                                {
                                    break;
                                }
                                let Some(verifier) = plain_verifier(&group[2]) else {
                                    break;
                                };
                                current.create_sync.future.push(verifier);
                            }
                        }
                    } else if !handle_navigation(op.argop) {
                        finish_creates_or_stop(&mut current);
                    }
                    let at_operation_limit = position == operation_limit;
                    let next_executes = position < prefix.len();
                    body.0.clear();
                    // Reserve the RPC reply header and this operation's opcode and status.
                    let fixed = response.0.len() + 32;
                    let reserve = ops
                        .get(position + 1)
                        .filter(|_| !at_operation_limit)
                        .map_or(0, |next| {
                            if next_executes
                                && matches!(
                                    op.argop,
                                    nfs_opnum4_NFS4_OP_OPEN | nfs_opnum4_NFS4_OP_CREATE
                                )
                                && next.argop == nfs_opnum4_NFS4_OP_GETFH
                            {
                                12 + export::WIRE_HANDLE_SIZE
                            } else {
                                error_result_size(next.argop)
                            }
                        });
                    let remaining = limit.saturating_sub(fixed + reserve + 8);
                    let oversized = |body: usize, tail: usize| {
                        let size = fixed.saturating_add(body).saturating_add(tail);
                        if size > limits[1] as usize {
                            Some(nfsstat4_NFS4ERR_REP_TOO_BIG)
                        } else if size > limit {
                            Some(nfsstat4_NFS4ERR_REP_TOO_BIG_TO_CACHE)
                        } else {
                            None
                        }
                    };
                    let illegal = illegal_operation(
                        op.argop,
                        args.minorversion,
                        PROTOCOL.get().unwrap().rename2,
                    );
                    let mut minimum_tail = reserve;
                    let minimum_body = match op.argop {
                        nfs_opnum4_NFS4_OP_TRY_GROUP
                            if !illegal
                                && !at_operation_limit
                                && ops[position - 1].argop != nfs_opnum4_NFS4_OP_TRY_GROUP =>
                        {
                            // The run includes all subsequent group headers. Only
                            // reserve an error result for the op after the run.
                            let (bytes, groups) =
                                operations::try_group::run_bytes(&prefix[position - 1..]);
                            minimum_tail = ops
                                .get(position + groups)
                                .map_or(0, |next| error_result_size(next.argop));
                            Some(bytes)
                        }
                        // A delegation reclaim uses the claim discriminant even
                        // when the client sets no WANT bits in share_access.
                        nfs_opnum4_NFS4_OP_OPEN
                            if op.nfs_argop4_u.opopen.claim.claim
                                == open_claim_type4_CLAIM_PREVIOUS
                                && op.nfs_argop4_u.opopen.claim.open_claim4_u.delegate_type
                                    != open_delegation_type4_OPEN_DELEGATE_NONE =>
                        {
                            // Empty attrset, plus the delegation and its OWNER@ ACE.
                            Some(
                                match op.nfs_argop4_u.opopen.claim.open_claim4_u.delegate_type {
                                    open_delegation_type4_OPEN_DELEGATE_READ
                                    | open_delegation_type4_OPEN_DELEGATE_READ_ATTRS_DELEG => 92,
                                    _ => 104,
                                },
                            )
                        }
                        nfs_opnum4_NFS4_OP_SETATTR
                            if op.nfs_argop4_u.opsetattr.obj_attributes.attrmask.map[2] != 0 =>
                        {
                            // Delegated timestamps require a third bitmap word.
                            Some(16)
                        }
                        nfs_opnum4_NFS4_OP_OPEN
                            if exclusive.as_deref().is_some_and(|export| {
                                export.delegation_policy.allows(
                                    op.nfs_argop4_u.opopen.share_access & OPEN4_SHARE_ACCESS_WRITE
                                        != 0,
                                )
                            }) && current
                                .backchannel
                                .as_ref()
                                .is_some_and(|(_, channel)| channel.usable())
                                && matches!(
                                    op.nfs_argop4_u.opopen.share_access
                                        & OPEN4_SHARE_ACCESS_WANT_DELEG_MASK,
                                    OPEN4_SHARE_ACCESS_WANT_READ_DELEG
                                        | OPEN4_SHARE_ACCESS_WANT_WRITE_DELEG
                                        | OPEN4_SHARE_ACCESS_WANT_ANY_DELEG
                                ) =>
                        {
                            Some(112)
                        }
                        nfs_opnum4_NFS4_OP_OPEN
                            if op.nfs_argop4_u.opopen.share_access
                                & OPEN4_SHARE_ACCESS_WANT_DELEG_MASK
                                != 0 =>
                        {
                            // The extended denial can add a reason and a boolean.
                            Some(64)
                        }
                        nfs_opnum4_NFS4_OP_COPY
                            if op.nfs_argop4_u.opcopy.ca_synchronous == 0
                                && exclusive
                                    .as_deref()
                                    .is_some_and(|export| export.copy_offload) =>
                        {
                            Some(48)
                        }
                        nfs_opnum4_NFS4_OP_READ => Some(if op.nfs_argop4_u.opread.count == 0 {
                            8
                        } else {
                            12
                        }),
                        nfs_opnum4_NFS4_OP_READ_PLUS => {
                            Some(if op.nfs_argop4_u.opread_plus.rpa_count == 0 {
                                24
                            } else {
                                28
                            })
                        }
                        nfs_opnum4_NFS4_OP_EXCHANGE_ID | nfs_opnum4_NFS4_OP_CREATE_SESSION => {
                            Some(SESSION_SETUP_REPLY_BYTES)
                        }
                        nfs_opnum4_NFS4_OP_TEST_STATEID => {
                            let count = op.nfs_argop4_u.optest_stateid.ts_stateids.ts_stateids_len;
                            Some((count as usize).saturating_mul(4).saturating_add(4))
                        }
                        _ => operations::mutation_result_size(op.argop),
                    };
                    let opcode = if illegal {
                        nfs_opnum4_NFS4_OP_ILLEGAL
                    } else {
                        op.argop
                    };
                    response.word(opcode);
                    response.word(nfsstat4_NFS4_OK);
                    let body_start = response.0.len();
                    // READ can fill the final reply in place. Other encoders may
                    // need a separate body for relative offsets or error results.
                    let output = if op.argop == nfs_opnum4_NFS4_OP_READ {
                        &mut response
                    } else {
                        &mut body
                    };
                    let result = if illegal {
                        Err(nfsstat4_NFS4ERR_OP_ILLEGAL)
                    } else if op.argop == nfs_opnum4_NFS4_OP_TRY_GROUP && sequence.sa_cachethis == 0
                    {
                        Err(nfsstat4_NFS4ERR_INVAL)
                    } else if at_operation_limit {
                        Err(nfsstat4_NFS4ERR_TOO_MANY_OPS)
                    } else if wrong_security
                        && !permits_security_discovery(op.argop, flavor)
                        && !(flavor == libntirpc_sys::RPCSEC_GSS as i32
                            && op.argop == nfs_opnum4_NFS4_OP_RECLAIM_COMPLETE
                            // All-filesystem recovery has no selected export.
                            && op.nfs_argop4_u.opreclaim_complete.rca_one_fs == 0)
                    {
                        Err(nfsstat4_NFS4ERR_WRONGSEC)
                    } else if op.argop == nfs_opnum4_NFS4_OP_SEQUENCE {
                        Err(nfsstat4_NFS4ERR_SEQUENCE_POS)
                    } else if op.argop == nfs_opnum4_NFS4_OP_BIND_CONN_TO_SESSION {
                        Err(nfsstat4_NFS4ERR_NOT_ONLY_OP)
                    } else if let Some(error) =
                        minimum_body.and_then(|body| oversized(body, minimum_tail))
                    {
                        Err(error)
                    } else {
                        if matches!(
                            op.argop,
                            nfs_opnum4_NFS4_OP_BACKCHANNEL_CTL
                                | nfs_opnum4_NFS4_OP_DESTROY_SESSION
                                | nfs_opnum4_NFS4_OP_DESTROY_CLIENTID
                                | nfs_opnum4_NFS4_OP_CREATE_SESSION
                                | nfs_opnum4_NFS4_OP_EXCHANGE_ID
                        ) {
                            // Sessions may reap or unregister clients while acquiring the export.
                            // Release the export before taking that lock, then resume the compound.
                            drop(exclusive.take());
                            let result = if let Some(status) = operation_fault(op.argop) {
                                Err(status)
                            } else {
                                let mut sessions = sessions_and_reap();
                                match op.argop {
                                    nfs_opnum4_NFS4_OP_BACKCHANNEL_CTL => sessions.backchannel_ctl(
                                        sequence.sa_sessionid,
                                        args.minorversion,
                                        op.nfs_argop4_u.opbackchannel_ctl,
                                    ),
                                    nfs_opnum4_NFS4_OP_DESTROY_SESSION => {
                                        let target =
                                            op.nfs_argop4_u.opdestroy_session.dsa_sessionid;
                                        let same = target == sequence.sa_sessionid;
                                        if same && position + 1 != ops.len() {
                                            Err(nfsstat4_NFS4ERR_NOT_ONLY_OP)
                                        } else {
                                            let result = sessions.destroy_session(
                                                target,
                                                connection,
                                                same.then_some(sequence.sa_slotid),
                                            );
                                            destroyed_session = same && result.is_ok();
                                            result.map(|pending| pending_deliveries.extend(pending))
                                        }
                                    }
                                    nfs_opnum4_NFS4_OP_DESTROY_CLIENTID => destroy_client(
                                        &mut sessions,
                                        op.nfs_argop4_u.opdestroy_clientid.dca_clientid,
                                    ),
                                    _ => {
                                        let mut reply: nfs_resop4 = std::mem::zeroed();
                                        reply.resop = op.argop;
                                        if op.argop == nfs_opnum4_NFS4_OP_EXCHANGE_ID {
                                            exchange_id(
                                                &mut sessions,
                                                op.nfs_argop4_u.opexchange_id,
                                                &*req,
                                            )
                                            .and_then(
                                                |result| {
                                                    reply
                                                        .nfs_resop4_u
                                                        .opexchange_id
                                                        .EXCHANGE_ID4res_u
                                                        .eir_resok4 = result;
                                                    encode_session_setup(&mut reply, &mut body)
                                                },
                                            )
                                        } else {
                                            create_session(
                                                &mut sessions,
                                                op.nfs_argop4_u.opcreate_session,
                                                args.minorversion,
                                                &*req,
                                                connection,
                                            )
                                            .and_then(
                                                |result| {
                                                    reply
                                                        .nfs_resop4_u
                                                        .opcreate_session
                                                        .CREATE_SESSION4res_u
                                                        .csr_resok4 = result;
                                                    encode_session_setup(&mut reply, &mut body)
                                                },
                                            )
                                        }
                                    }
                                }
                            };
                            if next_executes && result.is_ok() {
                                exclusive = Some(export.write().unwrap());
                            }
                            result
                        } else if let Some(status) =
                            compound_fault(&mut current, ops[position - 1].argop, op.argop)
                        {
                            faults::reject(op, status, &mut body)
                        } else if args.minorversion == 2
                            && let Some(source) = operations::inter_copy::foreign(&ops[position..])
                        {
                            source.map(|s| current.set_foreign(s))
                        } else if op.argop == nfs_opnum4_NFS4_OP_SAVEFH && current.foreign.is_some()
                        {
                            Ok(())
                        } else if op.argop == nfs_opnum4_NFS4_OP_COPY {
                            operations::execute_copy(
                                export,
                                &mut exclusive,
                                op.nfs_argop4_u.opcopy,
                                &mut current,
                                &mut body,
                                client,
                            )
                        } else if op.argop == nfs_opnum4_NFS4_OP_TRY_GROUP {
                            operations::try_group::execute_group(
                                op.nfs_argop4_u.optry_group,
                                exclusive.as_deref_mut().unwrap(),
                                &mut current,
                                output,
                                // The group budget includes the READ header.
                                limit.saturating_sub(fixed + reserve),
                                client,
                            )
                        } else if let Some(export) = shared.as_deref() {
                            operations::execute_shared(
                                op,
                                export,
                                &mut current,
                                output,
                                remaining & !3,
                                client,
                            )
                        } else {
                            operations::execute(
                                op,
                                exclusive.as_deref_mut().unwrap(),
                                &mut current,
                                output,
                                remaining & !3,
                                client,
                            )
                        }
                    };
                    if result.is_ok()
                        && !current.pending_group_recovery
                        && operations::changes_recovery(op.argop)
                    {
                        save_recovery_or_stop(exclusive.as_deref_mut().unwrap());
                    }
                    count += 1;
                    if final_status == 0 {
                        final_status = result.err().unwrap_or(0);
                    }
                    if final_status == 0 {
                        let size = response.0.len() - body_start + body.0.len();
                        final_status = oversized(size, reserve).unwrap_or(nfsstat4_NFS4_OK);
                    }
                    if structured_error(op.argop, final_status)
                        && let Some(status) = oversized(body.0.len(), 0)
                    {
                        final_status = status;
                    }
                    if final_status != 0 {
                        response.0.truncate(body_start);
                        response.0[body_start - 4..].copy_from_slice(&final_status.to_be_bytes());
                        // Preserve dispatch rejections on uncached retries.
                        // RFC 8881 requires this for illegal and obsolete operations.
                        if count == 2
                            && matches!(
                                final_status,
                                nfsstat4_NFS4ERR_OP_ILLEGAL
                                    | nfsstat4_NFS4ERR_BADXDR
                                    | nfsstat4_NFS4ERR_NOTSUPP
                            )
                        {
                            uncached_error = Some((opcode, final_status));
                        }
                        if op.argop == nfs_opnum4_NFS4_OP_SETATTR && body.0.is_empty() {
                            response.word(0);
                        } else if op.argop == nfs_opnum4_NFS4_OP_SETATTR
                            || structured_error(op.argop, final_status)
                        {
                            response.0.extend(body.0);
                        }
                        break;
                    }
                    response.0.extend_from_slice(&body.0);
                    let cacheable = sequence.sa_cachethis != 0 && !destroyed_session;
                    if faults.lock().unwrap().after_operation(op.argop, cacheable) {
                        drop_reply = Some((op.argop, cacheable));
                    }
                }
                // Also flush the successful prefix after a later operation fails.
                if current.pending_group_recovery {
                    save_recovery_or_stop(exclusive.as_deref_mut().unwrap());
                }
                finish_creates_or_stop(&mut current);
                response.0[count_offset..count_offset + 4].copy_from_slice(&count.to_be_bytes());
                response.0[..4].copy_from_slice(&final_status.to_be_bytes());
                pending_offloads = current.pending_offloads;
                pending_recalls = current.pending_recalls;
                pending_getattr = current.pending_getattr;
                drop(shared);
                drop(exclusive);
                let cached = !destroyed_session
                    && SESSIONS.get().unwrap().lock().unwrap().complete(
                        sequence,
                        &response.0,
                        uncached_error,
                    );
                if !cached && drop_reply.is_some_and(|(_, cached)| cached) {
                    drop_reply = None;
                }
            }
        }
        if final_status != 0 {
            response.0[..4].copy_from_slice(&final_status.to_be_bytes());
        }
        if let Some((op, cached)) = drop_reply {
            drop_operation_reply(req, op, cached);
        } else {
            // Keep short responses in the existing RPC header buffer.
            (*req).rq_msg.ru.RM_rmb.ru.RP_ar.ru.AR_results.proc_ = Some(
                if response.0.len() >= 16 * 1024
                    && matches!(
                        flavor as u32,
                        libntirpc_sys::AUTH_SYS | libntirpc_sys::AUTH_NONE
                    )
                {
                    wire::encode_tcp
                } else {
                    encode_wire
                },
            );
            (*req).rq_msg.ru.RM_rmb.ru.RP_ar.ru.AR_results.where_ = (&raw mut response).cast();
            svc_sendreply(req);
        }
        for delivery in pending_deliveries {
            delivery.start();
        }
        for offload in pending_offloads {
            offload.start();
        }
        for getattr in pending_getattr {
            getattr.start();
        }
        for recall in pending_recalls {
            recall.start();
        }
        xprt_stat_XPRT_IDLE
    }
}

unsafe extern "C" fn accept(xprt: *mut SVCXPRT) -> xprt_stat {
    // SAFETY: The accepted connection has yet to be registered for requests.
    unsafe { vfsi_libntirpc_set_process_cb(xprt, Some(process)) };
    xprt_stat_XPRT_IDLE
}

fn reserve_descriptors() -> IoResult<()> {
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

fn termination_signals() -> IoResult<libc::sigset_t> {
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
    let mut metadata_only = false;
    let mut delegations = export::DelegationPolicy::Disabled;
    let mut pnfs = false;
    let mut referrals = false;
    let mut posix_acl = false;
    let mut cross_mounts = false;
    let mut blocking_locks = true;
    let mut copy_offload = true;
    let mut copy_peers = Vec::new();
    let mut listen_stdin = false;
    let mut max_copy_workers = offload::DEFAULT_COPY_WORKERS;
    let mut short_copy_limit = None;
    let mut max_read_size = session::MAX_IO;
    let mut force_sync_writes = false;
    let mut advertised_max_write = session::MAX_IO;
    let mut max_read_offset = None;
    let mut max_write_offset = None;
    let mut filesystem_id_override = None;
    let mut max_open_states_per_client = 0;
    let mut max_client_ids = 0;
    let mut rename2 = false;
    let mut try_group = false;
    let mut enforce_utf8_validation = false;
    let mut link_support = true;
    let mut symlink_support = true;
    let mut can_set_client_time = true;
    let mut umask = 0;
    let mut slots = session::DEFAULT_SLOTS;
    let mut minor_versions = ALL_MINOR_VERSIONS;
    let mut lease = session::LEASE_SECONDS;
    let mut grace_seconds = 0;
    let mut state_dir = None;
    let mut use_rpcbind = false;
    let mut kerberos_service = None;
    let mut gss_protection: Option<&'static [u32]> = None;
    let mut unix_security: Option<&'static [u32]> = None;
    let mut readdir_verifier = export::ReaddirVerifier::default();
    let mut readdir_reply_bytes = export::READDIR_REPLY_BYTES;
    let mut readdir_max_entries = export::READDIR_MAX_ENTRIES;
    let mut attribute_cache_seconds = export::ATTRIBUTE_CACHE_SECONDS;
    let mut faults = faults::Faults::default();
    let root = loop {
        let arg = args
            .next()
            .ok_or("usage: vnfs-test-server [--rw] [--rename2] [--try-group] [--metadata-only] [--delegations|--read-delegations] [--pnfs] [--posix-acl] [--referrals] [--cross-mounts] [--no-blocking-locks] [--no-copy-offload] [--listen-stdin] [--copy-peer ADDRESS] [--max-copy-workers N] [--short-copy BYTES] [--max-read BYTES] [--max-write BYTES] [--force-sync-writes] [--max-read-offset BYTES] [--max-write-offset BYTES] [--filesystem-id MAJOR.MINOR] [--max-open-states-per-client N] [--max-client-ids N] [--enforce-utf8-validation] [--no-link-support] [--no-symlink-support] [--no-set-client-time] [--umask OCTAL] [--readdir-verifier boot|change|none] [--readdir-reply-bytes N] [--readdir-max-entries N] [--attribute-cache-seconds N] [--slots N] [--minor-versions 0,1,2] [--lease-seconds N] [--grace-seconds N] [--state-dir DIRECTORY] [--rpcbind] [--sec-type sys|none|sys,none] [--gss SERVICE] [--gss-protection krb5|krb5i|krb5p] [--fail-on OP:N:STATUS] [--delay-on OP:N:MS] [--drop-reply-on OP:N] [--drop-uncached-reply-on OP:N] EXPORT [ADDRESS]")?;
        if arg == "--rw" {
            writable = true;
        } else if arg == "--metadata-only" {
            metadata_only = true;
        } else if arg == "--delegations" {
            delegations = export::DelegationPolicy::ReadWrite;
        } else if arg == "--read-delegations" {
            delegations = export::DelegationPolicy::ReadOnly;
        } else if arg == "--pnfs" {
            pnfs = true;
        } else if arg == "--posix-acl" {
            posix_acl = true;
        } else if arg == "--referrals" {
            referrals = true;
        } else if arg == "--cross-mounts" {
            cross_mounts = true;
        } else if arg == "--no-blocking-locks" {
            blocking_locks = false;
        } else if arg == "--listen-stdin" {
            listen_stdin = true;
        } else if arg == "--copy-peer" {
            copy_peers.push(
                args.next()
                    .and_then(|s| s.to_str()?.parse().ok())
                    .ok_or("--copy-peer requires IP:port")?,
            );
        } else if arg == "--no-copy-offload" {
            copy_offload = false;
        } else if arg == "--max-copy-workers" {
            max_copy_workers = args
                .next()
                .as_deref()
                .and_then(std::ffi::OsStr::to_str)
                .and_then(|value| value.parse().ok())
                .filter(|count| (1..=256).contains(count))
                .ok_or("--max-copy-workers requires a count from 1 to 256")?;
        } else if arg == "--short-copy" {
            let limit = args
                .next()
                .as_deref()
                .and_then(std::ffi::OsStr::to_str)
                .and_then(|value| value.parse().ok())
                .filter(|&size| size >= 1024 * 1024)
                .ok_or("--short-copy requires a byte count of at least 1048576")?;
            short_copy_limit = Some(limit);
        } else if arg == "--max-read" || arg == "--max-write" {
            let size: u32 = args
                .next()
                .as_deref()
                .and_then(std::ffi::OsStr::to_str)
                .and_then(|value| value.parse().ok())
                .filter(|&size| size >= 512)
                .ok_or("I/O size requires an unsigned 32-bit byte count of at least 512")?;
            let size = size.min(session::MAX_IO);
            if arg == "--max-read" {
                max_read_size = size;
            } else {
                advertised_max_write = size;
            }
        } else if arg == "--force-sync-writes" {
            force_sync_writes = true;
        } else if arg == "--max-read-offset" || arg == "--max-write-offset" {
            let limit: u64 = args
                .next()
                .as_deref()
                .and_then(std::ffi::OsStr::to_str)
                .and_then(|value| value.parse().ok())
                .filter(|&size| size >= 512)
                .ok_or("offset limit requires an unsigned byte count of at least 512")?;
            if arg == "--max-read-offset" {
                max_read_offset = Some(limit);
            } else {
                max_write_offset = Some(limit);
            }
        } else if arg == "--filesystem-id" {
            filesystem_id_override = Some(
                args.next()
                    .as_deref()
                    .and_then(std::ffi::OsStr::to_str)
                    .and_then(|value| value.split_once('.'))
                    .and_then(|(major, minor)| Some((major.parse().ok()?, minor.parse().ok()?)))
                    .ok_or("--filesystem-id requires two unsigned 64-bit values as MAJOR.MINOR")?,
            );
        } else if arg == "--max-open-states-per-client" {
            max_open_states_per_client = args
                .next()
                .as_deref()
                .and_then(std::ffi::OsStr::to_str)
                .and_then(|value| value.parse().ok())
                .ok_or("--max-open-states-per-client requires an unsigned 32-bit count")?;
        } else if arg == "--max-client-ids" {
            max_client_ids = args
                .next()
                .as_deref()
                .and_then(std::ffi::OsStr::to_str)
                .and_then(|value| value.parse().ok())
                .ok_or("--max-client-ids requires an unsigned 32-bit count")?;
        } else if arg == "--rename2" {
            rename2 = true;
        } else if arg == "--try-group" {
            try_group = true;
        } else if arg == "--enforce-utf8-validation" {
            enforce_utf8_validation = true;
        } else if arg == "--no-link-support" {
            link_support = false;
        } else if arg == "--no-symlink-support" {
            symlink_support = false;
        } else if arg == "--no-set-client-time" {
            can_set_client_time = false;
        } else if arg == "--minor-versions" {
            let versions = args.next().ok_or("missing --minor-versions list")?;
            let versions = versions.to_str().ok_or("--minor-versions must be UTF-8")?;
            minor_versions = 0;
            for version in versions.split(',') {
                let bit = match version {
                    "0" => 1,
                    "1" => 2,
                    "2" => 4,
                    _ => {
                        return Err(
                            "--minor-versions requires a comma-separated list of 0, 1, or 2".into(),
                        );
                    }
                };
                minor_versions |= bit;
            }
        } else if arg == "--umask" {
            umask = args
                .next()
                .as_deref()
                .and_then(std::ffi::OsStr::to_str)
                .and_then(|value| u32::from_str_radix(value, 8).ok())
                .filter(|&value| value <= 0o777)
                .ok_or("--umask requires an octal mask between 000 and 777")?;
        } else if arg == "--readdir-verifier" {
            readdir_verifier = match args.next().as_deref().and_then(std::ffi::OsStr::to_str) {
                Some("boot") => export::ReaddirVerifier::Boot,
                Some("change") => export::ReaddirVerifier::Change,
                Some("none") => export::ReaddirVerifier::None,
                _ => return Err("--readdir-verifier requires boot, change, or none".into()),
            };
        } else if arg == "--readdir-reply-bytes" {
            readdir_reply_bytes = args
                .next()
                .as_deref()
                .and_then(std::ffi::OsStr::to_str)
                .and_then(|value| value.parse().ok())
                .filter(|value| (4096..=64 * 1024 * 1024).contains(value))
                .ok_or("--readdir-reply-bytes requires a count between 4096 and 67108864")?;
        } else if arg == "--readdir-max-entries" {
            readdir_max_entries = args
                .next()
                .as_deref()
                .and_then(std::ffi::OsStr::to_str)
                .and_then(|value| value.parse().ok())
                .filter(|value| (32..=export::READDIR_MAX_ENTRIES).contains(value))
                .ok_or("--readdir-max-entries requires a count between 32 and 1048576")?;
        } else if arg == "--attribute-cache-seconds" {
            let count = args.next().ok_or("missing --attribute-cache-seconds N")?;
            attribute_cache_seconds = count
                .to_str()
                .and_then(|text| text.parse::<u32>().ok())
                .ok_or("--attribute-cache-seconds must be a nonnegative 32-bit integer")?;
        } else if arg == "--slots" {
            let count = args.next().ok_or("missing --slots N")?;
            slots = count
                .to_str()
                .and_then(|text| text.parse().ok())
                .filter(|count| (1..=session::MAX_SLOTS).contains(count))
                .ok_or_else(|| format!("--slots must be between 1 and {}", session::MAX_SLOTS))?;
        } else if arg == "--lease-seconds" {
            let count = args.next().ok_or("missing --lease-seconds N")?;
            lease = count
                .to_str()
                .and_then(|text| text.parse().ok())
                .filter(|count| (1..=600).contains(count))
                .ok_or("lease must be between 1 and 600 seconds")?;
        } else if arg == "--grace-seconds" {
            grace_seconds = args
                .next()
                .as_deref()
                .and_then(std::ffi::OsStr::to_str)
                .and_then(|value| value.parse().ok())
                .filter(|&seconds| seconds <= 600)
                .ok_or("--grace-seconds requires a count between 0 and 600")?;
        } else if arg == "--state-dir" {
            state_dir = Some(PathBuf::from(
                args.next().ok_or("missing --state-dir DIRECTORY")?,
            ));
        } else if arg == "--rpcbind" {
            use_rpcbind = true;
        } else if arg == "--sec-type" {
            unix_security = Some(
                match args.next().as_deref().and_then(std::ffi::OsStr::to_str) {
                    Some("sys") => &[libntirpc_sys::AUTH_SYS],
                    Some("none") => &[libntirpc_sys::AUTH_NONE],
                    Some("sys,none" | "none,sys") => ExportSecurity::UNIX_DEFAULT,
                    _ => return Err("--sec-type requires sys, none, or sys,none".into()),
                },
            );
        } else if arg == "--gss" {
            let service = args.next().ok_or("missing --gss SERVICE")?;
            kerberos_service = Some(std::ffi::CString::new(service.as_encoded_bytes())?);
        } else if arg == "--gss-protection" {
            gss_protection = Some(
                match args.next().as_deref().and_then(std::ffi::OsStr::to_str) {
                    Some("krb5") => &[rpc_gss_svc_RPC_GSS_SVC_NONE],
                    Some("krb5i") => &[rpc_gss_svc_RPC_GSS_SVC_INTEGRITY],
                    Some("krb5p") => &[rpc_gss_svc_RPC_GSS_SVC_PRIVACY],
                    _ => return Err("--gss-protection requires krb5, krb5i, or krb5p".into()),
                },
            );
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

    let security = if let Some(service) = kerberos_service.as_deref() {
        configure_kerberos(service)?;
        ExportSecurity {
            unix_flavors: unix_security.unwrap_or(&[]),
            kerberos_services: gss_protection.unwrap_or(&[
                rpc_gss_svc_RPC_GSS_SVC_PRIVACY,
                rpc_gss_svc_RPC_GSS_SVC_INTEGRITY,
                rpc_gss_svc_RPC_GSS_SVC_NONE,
            ]),
        }
    } else {
        if gss_protection.is_some() {
            return Err("--gss-protection requires --gss".into());
        }
        ExportSecurity {
            unix_flavors: unix_security.unwrap_or(ExportSecurity::UNIX_DEFAULT),
            kerberos_services: &[],
        }
    };
    EXPORT_SECURITY
        .set(security)
        .map_err(|_| "authentication already initialized")?;
    PROTOCOL
        .set(ProtocolConfig {
            rename2,
            try_group,
            minor_versions,
            enforce_utf8_validation,
        })
        .map_err(|_| "protocol settings already initialized")?;
    reserve_descriptors()?;
    session::LEASE
        .set(lease)
        .map_err(|_| "lease already initialized")?;
    let mut export = export::Export::open(&root, writable)?;
    export.metadata_only = metadata_only;
    if !metadata_only {
        export.delegation_policy = delegations;
    }
    export.blocking_locks = blocking_locks;
    export.copy_offload = copy_offload;
    export.max_copy_workers = max_copy_workers;
    export.short_copy_limit = short_copy_limit;
    export.max_read_size = max_read_size;
    export.force_sync_writes = force_sync_writes;
    export.advertised_max_write = advertised_max_write;
    if let Some(limit) = max_read_offset {
        export.max_read_offset = limit;
    }
    if let Some(limit) = max_write_offset {
        export.max_write_offset = limit;
    }
    export.filesystem_id_override = filesystem_id_override;
    export.max_open_states_per_client = max_open_states_per_client;
    export.enforce_utf8_validation = enforce_utf8_validation;
    export.link_support = link_support;
    export.symlink_support = symlink_support;
    export.can_set_client_time = can_set_client_time;
    export.umask = umask;
    export.referrals = referrals;
    export.posix_acl = posix_acl;
    export.cross_mounts = cross_mounts;
    export.readdir_verifier = readdir_verifier;
    export.readdir_reply_bytes = readdir_reply_bytes;
    export.readdir_max_entries = readdir_max_entries;
    export.attribute_cache_ttl = std::time::Duration::from_secs(attribute_cache_seconds.into());
    let write_verifier = export.write_verifier;
    if let Some(dir) = state_dir {
        let dir = dir.canonicalize()?;
        if dir.starts_with(root.canonicalize()?) {
            return Err("recovery state must be outside the export".into());
        }
        export.enable_recovery(&dir, lease, grace_seconds)?;
    }
    EXPORT
        .set(RwLock::new(export))
        .map_err(|_| "export already initialized")?;
    FAULTS
        .set(Mutex::new(faults))
        .map_err(|_| "faults already initialized")?;
    let listener = if listen_stdin {
        // Paired test servers must know each other's ports before either starts.
        let socket = socket2::Socket::from(std::io::stdin().as_fd().try_clone_to_owned()?);
        if socket.local_addr()?.as_socket() != Some(address)
            || socket.r#type()? != socket2::Type::STREAM
        {
            return Err("expected a stream socket bound to the requested loopback address".into());
        }
        socket
    } else {
        let listener = socket2::Socket::new(
            socket2::Domain::for_address(address),
            socket2::Type::STREAM,
            Some(socket2::Protocol::TCP),
        )?;
        listener.set_reuse_address(true)?;
        listener.bind(&address.into())?;
        listener
    };
    listener.listen(128)?;
    let bound_addr = listener.local_addr()?;
    let bound = bound_addr
        .as_socket()
        .ok_or("listener does not have an IP address")?;
    operations::inter_copy::configure(bound, copy_peers)?;
    let mut sessions = session::Sessions::new(slots, bound)?;
    sessions.max_client_ids = max_client_ids;
    SESSIONS
        .set(Mutex::new(sessions))
        .map_err(|_| "sessions already initialized")?;

    if pnfs && !metadata_only {
        pnfs::DEVICE
            .set(pnfs::Device::new(bound, write_verifier))
            .map_err(|_| "pNFS device already initialized")?;
    }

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
        vfsi_nfs::rpc::use_initialized_service();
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
    locking::start_lock_notifier()?;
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

#[test]
fn only_exclusive_creates_can_share_a_directory_sync() {
    // SAFETY: zero initializes this C union. Set the discriminants before
    // inspecting the corresponding members. No pointer fields are accessed.
    unsafe {
        let mut op: nfs_argop4 = std::mem::zeroed();
        op.argop = nfs_opnum4_NFS4_OP_OPEN;
        op.nfs_argop4_u.opopen.claim.claim = open_claim_type4_CLAIM_NULL;
        op.nfs_argop4_u.opopen.openhow.opentype = opentype4_OPEN4_CREATE;
        for (mode, expected) in [
            (createmode4_EXCLUSIVE4, true),
            (createmode4_EXCLUSIVE4_1, true),
            (createmode4_GUARDED4, false),
            (createmode4_UNCHECKED4, false),
        ] {
            op.nfs_argop4_u.opopen.openhow.openflag4_u.how.mode = mode;
            assert_eq!(exclusive_create(&op), expected);
        }
        op.nfs_argop4_u.opopen.openhow.opentype = opentype4_OPEN4_NOCREATE;
        assert!(!exclusive_create(&op));
    }
    assert!(handle_navigation(nfs_opnum4_NFS4_OP_GETFH));
    assert!(!handle_navigation(nfs_opnum4_NFS4_OP_COPY));
    assert!(!handle_navigation(nfs_opnum4_NFS4_OP_RENAME));
}
