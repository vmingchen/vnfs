//! Minimal synchronous NFSv4 RPC layer over libntirpc's CLIENT / clnt_req
//! machinery, mirroring the call pattern used by Ganesha's nfs_rpc_callback.c.

use std::net::{TcpStream, ToSocketAddrs};
use std::os::fd::{AsRawFd, IntoRawFd};
use std::os::raw::c_void;
use std::os::raw::{c_char, c_int};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use libntirpc_sys::*;

use vfsi_core::{RpcError, RpcResult};

pub const NFS4_PROGRAM: rpcprog_t = 100003;
pub const NFS_V4: rpcvers_t = 4;
pub const NFSPROC4_COMPOUND: rpcproc_t = 1;

static SVC_INIT: OnceLock<Result<(), &'static str>> = OnceLock::new();

/// Auth used for the NFS RPC connection.
///
/// AUTH_SYS remains the default for compatibility. RPCSEC_GSS is available
/// only when the `rpcsec-gss` Cargo feature is enabled and obtains Kerberos
/// credentials from the process's default GSS credential cache; passwords
/// and other secrets are never accepted by this API.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum NfsAuth {
    /// Traditional host-trusted AUTH_SYS credentials for the current process.
    #[default]
    AuthSys,
    /// Kerberos-backed RPCSEC_GSS authentication.
    #[cfg(feature = "rpcsec-gss")]
    RpcsecGss {
        /// GSS host-based service name. `None` uses `nfs@<host>`.
        service_principal: Option<String>,
        /// Protection applied to NFS RPC payloads.
        protection: RpcsecGssProtection,
    },
}

/// RPCSEC_GSS data protection level.
#[cfg(feature = "rpcsec-gss")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum RpcsecGssProtection {
    /// Authenticate requests (`sec=krb5`) without protecting RPC payloads.
    Auth,
    /// Authenticate requests and integrity-protect payloads (`sec=krb5i`).
    #[default]
    Integrity,
}

#[cfg(feature = "rpcsec-gss")]
impl RpcsecGssProtection {
    fn service_code(self) -> std::os::raw::c_int {
        use libntirpc_sys::rpcsec_gss::{RPCSEC_GSS_SVC_INTEGRITY, RPCSEC_GSS_SVC_NONE};
        match self {
            Self::Auth => RPCSEC_GSS_SVC_NONE,
            Self::Integrity => RPCSEC_GSS_SVC_INTEGRITY,
        }
    }

    fn context_flags(self) -> std::os::raw::c_uint {
        // Match NFS-Ganesha's libntirpc client setup. RPCSEC_GSS has its own
        // sequence window, so RFC 2203 says not to request GSS replay/sequence
        // flags. Kerberos contexts provide integrity/confidentiality support;
        // the RPC service selection below decides whether payloads use it.
        const GSS_C_MUTUAL_FLAG: std::os::raw::c_uint = 2;
        const GSS_C_INTEG_FLAG: std::os::raw::c_uint = 32;
        match self {
            Self::Auth => 0,
            Self::Integrity => GSS_C_MUTUAL_FLAG | GSS_C_INTEG_FLAG,
        }
    }
}

unsafe extern "C" fn svc_req_alloc(xprt: *mut SVCXPRT, xdrs: *mut XDR) -> *mut svc_req {
    // SAFETY: calloc allocates suitably aligned zeroed C request storage; failure is
    // checked before any dereference.
    let req = unsafe { libc::calloc(1, std::mem::size_of::<svc_req>()) } as *mut svc_req;
    if req.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: the allocation was checked non-null and is writable for svc_req; callback
    // arguments are borrowed handles retained by libntirpc.
    unsafe {
        (*req).rq_xprt = xprt;
        (*req).rq_xdrs = xdrs;
    }
    req
}

unsafe extern "C" fn svc_req_free(req: *mut svc_req, _stat: xprt_stat) {
    // SAFETY: libntirpc returns the allocation from svc_req_alloc exactly once to this
    // matching free callback.
    unsafe { libc::free(req as *mut c_void) }
}

/// Initialize the ntirpc service machinery once.  Client replies are processed
/// by the same epoll/request machinery as server calls, so the request
/// alloc/free callbacks are required on the client too.
pub fn svc_init_once() -> RpcResult<()> {
    // SAFETY: OnceLock serializes initialization; the zero-valid C configuration and
    // static callback functions stay live for svc_init.
    let result = SVC_INIT.get_or_init(|| unsafe {
        let mut params: svc_init_params = std::mem::zeroed();
        params.flags = (SVC_INIT_EPOLL | SVC_INIT_NOREG_XPRTS) as u_long;
        params.max_events = 16;
        params.alloc_cb = Some(svc_req_alloc);
        params.free_cb = Some(svc_req_free);
        if svc_init(&mut params) {
            Ok(())
        } else {
            Err("libntirpc svc_init failed")
        }
    });
    match result {
        Ok(()) => Ok(()),
        Err(message) => Err(RpcError::transport(*message)),
    }
}

fn has_explicit_port(host: &str) -> bool {
    if let Some(rest) = host.strip_prefix('[') {
        return rest
            .split_once("]:")
            .is_some_and(|(_, port)| port.parse::<u16>().is_ok());
    }
    host.matches(':').count() == 1
        && host
            .rsplit_once(':')
            .is_some_and(|(name, port)| !name.is_empty() && port.parse::<u16>().is_ok())
}

#[cfg(feature = "rpcsec-gss")]
fn default_service_principal(endpoint: &str) -> String {
    let host = if let Some(rest) = endpoint.strip_prefix('[') {
        rest.split_once("]:")
            .map_or(endpoint, |(address, _)| address)
    } else if has_explicit_port(endpoint) {
        endpoint.rsplit_once(':').map_or(endpoint, |(host, _)| host)
    } else {
        endpoint
    };
    format!("nfs@{host}")
}

fn remaining_tcp_connect_timeout(timeout: Duration, elapsed: Duration) -> RpcResult<Duration> {
    // Keep the zero-timeout behavior of TcpStream::connect_timeout.
    if timeout.is_zero() {
        return Ok(timeout);
    }
    let remaining = timeout.saturating_sub(elapsed);
    if remaining.is_zero() {
        return Err(RpcError::transport_with_kind(
            vfsi_core::TransportKind::Timeout,
            "TCP connect timeout exhausted across resolved addresses",
        ));
    }
    Ok(remaining)
}

#[test]
fn explicit_connect_attempts_share_one_timeout_budget() {
    let timeout = Duration::from_millis(250);
    assert_eq!(
        remaining_tcp_connect_timeout(timeout, Duration::ZERO).unwrap(),
        timeout
    );
    assert_eq!(
        remaining_tcp_connect_timeout(timeout, Duration::from_millis(190)).unwrap(),
        Duration::from_millis(60)
    );
    let expired = remaining_tcp_connect_timeout(timeout, timeout).unwrap_err();
    assert_eq!(
        expired.transport_kind,
        Some(vfsi_core::TransportKind::Timeout)
    );
}

/// Create a libntirpc client over an explicitly addressed TCP stream.
/// `clnt_ncreate_timed` performs RPC service discovery and treats `host:port`
/// as a malformed hostname, so explicit endpoints use the lower-level
/// connected-transport constructor.
fn connect_explicit_endpoint(
    endpoint: &str,
    connect_timeout: Duration,
) -> Option<RpcResult<*mut CLIENT>> {
    if !has_explicit_port(endpoint) {
        return None;
    }
    let addresses = match endpoint.to_socket_addrs() {
        Ok(addresses) => addresses,
        Err(error) => return Some(Err(RpcError::from_io(error))),
    };
    // libc name resolution is synchronous and precedes the TCP budget.
    let started = Instant::now();
    let mut last_error = None;
    for address in addresses {
        let remaining = match remaining_tcp_connect_timeout(connect_timeout, started.elapsed()) {
            Ok(remaining) => remaining,
            Err(error) => return Some(Err(error)),
        };
        let stream = match TcpStream::connect_timeout(&address, remaining) {
            Ok(stream) => stream,
            Err(error) => {
                last_error = Some(RpcError::from_io(error));
                continue;
            }
        };
        let fd = stream.as_raw_fd();
        // SAFETY: sockaddr_storage consists of C scalar fields and padding and admits zero
        // initialization.
        let mut storage: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
        let mut storage_len = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
        // SAFETY: stream owns fd; storage and storage_len provide appropriately sized
        // writable output for getpeername.
        if unsafe {
            libc::getpeername(
                fd,
                (&mut storage as *mut libc::sockaddr_storage).cast(),
                &mut storage_len,
            )
        } != 0
        {
            last_error = Some(RpcError::from_io(std::io::Error::last_os_error()));
            continue;
        }
        let remote = netbuf {
            maxlen: storage_len,
            len: storage_len,
            buf: (&mut storage as *mut libc::sockaddr_storage).cast(),
        };
        // SAFETY: the connected stream and stack netbuf/address stay live during client
        // construction; ownership transfers only after CLSET_FD_CLOSE succeeds.
        let clnt = unsafe {
            clnt_vc_ncreatef(
                fd,
                &remote,
                NFS4_PROGRAM,
                NFS_V4,
                0,
                0,
                CLNT_CREATE_FLAG_NONE,
            )
        };
        if clnt.is_null() {
            last_error = Some(RpcError::transport("clnt_vc_ncreatef returned NULL"));
            continue;
        }
        // A non-null error client may have no transport. CLSET_FD_CLOSE
        // dereferences that transport, so check before handing over the fd.
        // SAFETY: clnt is non-null and still owned exclusively here.
        if let Err(error) = unsafe { check_client(clnt) } {
            last_error = Some(error);
            continue;
        }
        // SAFETY: clnt was checked non-null and its live ops table belongs to the
        // successfully constructed libntirpc client.
        let closes_fd = unsafe {
            // Match clnt_generic.c for a newly allocated, unshared socket.
            // CLSET_FD_CLOSE only controls what happens when the transport
            // dies. LOCAL makes clnt_vc_destroy retire the transport itself.
            (*clnt).cl_flags |= CLNT_FLAG_LOCAL as u16;
            (*(*clnt).cl_ops)
                .cl_control
                .is_some_and(|control| control(clnt, CLSET_FD_CLOSE, std::ptr::null_mut()))
        };
        if !closes_fd {
            // SAFETY: this branch still exclusively owns the successfully created client;
            // destroy_client releases it once before returning the error.
            unsafe { destroy_client(clnt) };
            last_error = Some(RpcError::transport(
                "failed to transfer TCP stream ownership to libntirpc",
            ));
            continue;
        }
        let _ = stream.into_raw_fd();
        return Some(Ok(clnt));
    }
    Some(Err(last_error.unwrap_or_else(|| {
        RpcError::transport(format!("no addresses resolved for {endpoint}"))
    })))
}

/// Release a failed client before touching its potentially absent transport.
///
/// # Safety
/// The caller must transfer a non-null, newly constructed client and only
/// use it again on success.
unsafe fn check_client(clnt: *mut CLIENT) -> Result<(), RpcError> {
    // SAFETY: the constructor initializes the error field even on failure.
    let status = unsafe { (*clnt).cl_error.re_status };
    if status != clnt_stat_RPC_SUCCESS {
        // SAFETY: on failure we own the sole client reference.
        unsafe { destroy_client(clnt) };
        return Err(RpcError::transport(format!(
            "failed to create client: rpc_err {status}"
        )));
    }
    Ok(())
}

/// A connected RPC client on a single TCP transport.
/// Raw XDR invocation is private to the protocol implementation.
///
/// ```compile_fail
/// fn invalid(client: &vfsi_nfs::rpc::RpcClient) {
///     let _ = client.call(1, None, std::ptr::null_mut(), None, std::ptr::null_mut());
/// }
/// ```
pub struct RpcClient {
    clnt: *mut CLIENT,
    auth: *mut AUTH,
    request_timeout: timespec,
    pub(crate) telemetry: Option<crate::telemetry::Telemetry>,
}

// SAFETY: the client owns its transport/authentication handles and can move between
// threads; it is not Sync, so its synchronous request state is never shared concurrently.
unsafe impl Send for RpcClient {}

impl RpcClient {
    pub(crate) fn peer_addr(&self) -> Option<std::net::SocketAddr> {
        use std::os::fd::BorrowedFd;
        let mut fd: c_int = -1;
        // SAFETY: the client and its TCP transport are live. CLGET_FD writes
        // one int. Duplicate the descriptor before using the std socket API.
        unsafe {
            let control = (*(*self.clnt).cl_ops).cl_control?;
            if !control(self.clnt, CLGET_FD, std::ptr::addr_of_mut!(fd).cast()) || fd < 0 {
                return None;
            }
            TcpStream::from(BorrowedFd::borrow_raw(fd).try_clone_to_owned().ok()?)
                .peer_addr()
                .ok()
        }
    }

    /// Connect to `host` for the NFSv4 program using AUTH_SYS.
    pub fn connect(host: &str) -> RpcResult<RpcClient> {
        Self::connect_with_timeouts(host, Duration::from_secs(10), Duration::from_secs(5))
    }

    /// Connect with explicit bounds for connection setup and each RPC call.
    pub fn connect_with_timeouts(
        host: &str,
        connect_timeout: Duration,
        request_timeout: Duration,
    ) -> RpcResult<RpcClient> {
        Self::connect_with_authentication(host, connect_timeout, request_timeout, &NfsAuth::AuthSys)
    }

    /// Connect with explicit timeouts and authentication.
    pub fn connect_with_authentication(
        host: &str,
        connect_timeout: Duration,
        request_timeout: Duration,
        authentication: &NfsAuth,
    ) -> RpcResult<RpcClient> {
        svc_init_once()?;

        let host_c =
            std::ffi::CString::new(host).map_err(|e| RpcError::transport(e.to_string()))?;
        let mut timeout = timeval {
            tv_sec: connect_timeout.as_secs().min(i64::MAX as u64) as _,
            tv_usec: connect_timeout.subsec_micros() as _,
        };
        // `timeval` has microsecond precision. Preserve a positive caller
        // timeout instead of rounding sub-microsecond durations to "no wait".
        if !connect_timeout.is_zero() && timeout.tv_sec == 0 && timeout.tv_usec == 0 {
            timeout.tv_usec = 1;
        }

        let clnt = match connect_explicit_endpoint(host, connect_timeout) {
            Some(result) => result?,
            // SAFETY: both CStrings and the initialized timeout remain live for this
            // synchronous libntirpc constructor.
            None => unsafe {
                clnt_ncreate_timed(
                    host_c.as_ptr(),
                    NFS4_PROGRAM,
                    NFS_V4,
                    c"tcp".as_ptr(),
                    &timeout,
                )
            },
        };
        if clnt.is_null() {
            return Err(RpcError::transport("clnt_ncreate_timed returned NULL"));
        }
        // SAFETY: the constructor returned an exclusively owned non-null client.
        unsafe { check_client(clnt)? };

        let auth = match authentication {
            // SAFETY: AUTH_SYS construction takes no caller pointers; the returned handle
            // is checked before use and released by RpcClient.
            NfsAuth::AuthSys => unsafe { authunix_ncreate_default() },
            #[cfg(feature = "rpcsec-gss")]
            NfsAuth::RpcsecGss {
                service_principal,
                protection,
            } => {
                use libntirpc_sys::rpcsec_gss::RpcGssSec;

                let principal = service_principal
                    .clone()
                    .unwrap_or_else(|| default_service_principal(host));
                let principal = std::ffi::CString::new(principal).map_err(|error| {
                    // SAFETY: this branch still exclusively owns the successfully created
                    // client; destroy_client releases it once before returning the error.
                    unsafe {
                        destroy_client(clnt);
                    }
                    RpcError::transport(format!("invalid RPCSEC_GSS service principal: {error}"))
                })?;
                let mut security = RpcGssSec {
                    mech: std::ptr::null_mut(),
                    qop: 0,
                    svc: protection.service_code(),
                    cred: std::ptr::null_mut(),
                    req_flags: protection.context_flags(),
                };
                // SAFETY: client, principal CString and initialized GSS configuration
                // remain live throughout synchronous authentication setup.
                unsafe {
                    vfsi_libntirpc_authgss_ncreate_default(
                        clnt,
                        principal.as_ptr().cast_mut(),
                        (&mut security as *mut RpcGssSec).cast::<c_void>(),
                    )
                }
            }
        };
        if auth.is_null() {
            // SAFETY: this branch still exclusively owns the successfully created client;
            // destroy_client releases it once before returning the error.
            unsafe {
                destroy_client(clnt);
            }
            return Err(RpcError::transport(match authentication {
                NfsAuth::AuthSys => "failed to create AUTH_SYS credentials",
                #[cfg(feature = "rpcsec-gss")]
                NfsAuth::RpcsecGss { .. } => {
                    "RPCSEC_GSS negotiation failed; obtain a valid Kerberos ticket and verify the NFS service principal"
                }
            }));
        }
        // SAFETY: auth was checked non-null and libntirpc initialized its error/status
        // fields before returning it.
        if unsafe { (*auth).ah_error.re_status } != clnt_stat_RPC_SUCCESS {
            // SAFETY: auth was checked non-null and libntirpc initialized its error/status
            // fields before returning it.
            let status = unsafe { (*auth).ah_error.re_status };
            // SAFETY: this error path exclusively owns auth and clnt and releases each
            // once, in authentication-before-transport order.
            unsafe {
                destroy_auth(auth);
                destroy_client(clnt);
            }
            return Err(RpcError::transport(format!(
                "RPC authentication setup failed: rpc_err {status}"
            )));
        }
        Ok(RpcClient {
            telemetry: None,
            clnt,
            auth,
            request_timeout: timespec {
                tv_sec: request_timeout.as_secs().min(i64::MAX as u64) as _,
                tv_nsec: request_timeout.subsec_nanos() as _,
            },
        })
    }

    /// Synchronous RPC call: encode `args` with `xargs`, decode the reply with
    /// `xres` into `res`.  `res` must be freed by the caller using the
    /// xdr_free-null-stream idiom.
    /// # Safety
    /// `args` and `res` must point to live, suitably aligned storage matching
    /// `xargs` and `xres`. Their entire reachable pointer graphs must remain
    /// valid for the synchronous call; the decoder must be allowed to mutate
    /// `res`. The caller owns decoded allocations and must release them with
    /// the matching XDR routine, including on failure.
    pub(crate) unsafe fn call(
        &self,
        proc_: rpcproc_t,
        xargs: xdrproc_t,
        args: *mut c_void,
        xres: xdrproc_t,
        res: *mut c_void,
    ) -> RpcResult<()> {
        let mut may_refresh = true;
        loop {
            // SAFETY: clnt_req is a C aggregate of scalars, raw pointers and
            // nullable callbacks. Zero is valid before pthread initialization.
            let mut req = Box::new(unsafe { std::mem::zeroed::<clnt_req>() });
            req.cc_clnt = self.clnt;
            req.cc_auth = self.auth;
            req.cc_proc = proc_;
            req.cc_call = xdrpair {
                proc_: xargs,
                where_: args,
            };
            req.cc_reply = xdrpair {
                proc_: xres,
                where_: res,
            };
            // SAFETY: libntirpc initializes this immutable null-auth descriptor
            // before calls; reading its scalar contents does not mutate it.
            req.cc_verf = unsafe { _null_auth };
            req.cc_free_cb = Some(req_free_cb);
            req.cc_size = std::mem::size_of::<clnt_req>();
            req.cc_refcnt = 1;

            // Transfer ownership before the C callback can free the allocation.
            let reqp = Box::into_raw(req);
            // SAFETY: reqp owns live request storage; the caller guarantees that
            // its argument/result graphs match their codecs. We retain ownership
            // on failure and release through libntirpc after a successful setup.
            let stat = unsafe {
                waitq_init(reqp);
                clnt_req_setup(reqp, self.request_timeout)
            };
            if stat != clnt_stat_RPC_SUCCESS {
                // SAFETY: setup failed before registration and CLNT_REF. We still
                // exclusively own the Box and its locked queue. clnt_req_release
                // would wrongly unregister the request and release the client.
                unsafe {
                    waitq_fini(reqp);
                    drop(Box::from_raw(reqp));
                }
                return Err(RpcError::transport_with_kind(
                    rpc_transport_kind(stat),
                    format!("clnt_req_setup failed: {stat}"),
                ));
            }
            // SAFETY: our request reference keeps reqp alive throughout the wait.
            // Copy the error before releasing it; no pointer access follows the
            // release, which may free the allocation through req_free_cb.
            let (status, err) = unsafe {
                // Do not let libntirpc silently retransmit a timed-out NFS
                // request. Its original mutations may already have completed.
                (*reqp).cc_refreshes = 0;
                let status = clnt_req_wait_reply(reqp);
                let err = (*reqp).cc_error;
                clnt_req_release(reqp);
                (status, err)
            };
            // SAFETY: RPC_AUTHERROR selects the RE_why union member.
            let auth_rejected = status == clnt_stat_RPC_AUTHERROR
                && refreshable_auth_rejection(unsafe { err.ru.RE_why });
            if may_refresh && auth_rejected {
                may_refresh = false;
                // SAFETY: this client owns the live authentication object and its
                // operation table. Only a definite server credential/context
                // rejection reaches this branch; no NFS operation was accepted.
                // In particular, a locally rejected reply verifier cannot replay.
                let refreshed = unsafe {
                    (*(*self.auth).ah_ops)
                        .ah_refresh
                        .is_some_and(|refresh| refresh(self.auth, std::ptr::null_mut()))
                };
                if refreshed {
                    continue;
                }
            }
            if status != clnt_stat_RPC_SUCCESS {
                return Err(RpcError::transport_with_kind(
                    rpc_transport_kind(status),
                    format!(
                        "RPC call failed: stat={status}, rpc_err.status={}",
                        err.re_status
                    ),
                ));
            }
            return Ok(());
        }
    }
}

// RPCSEC_GSS credential/context rejections and AUTH_SHORT expiry are
// definite RPC admission failures. AUTH_INVALIDRESP can follow execution.
fn refreshable_auth_rejection(reason: auth_stat) -> bool {
    reason == auth_stat_AUTH_REJECTEDCRED
        || reason == auth_stat_RPCSEC_GSS_CREDPROBLEM
        || reason == auth_stat_RPCSEC_GSS_CTXPROBLEM
}

fn rpc_transport_kind(status: clnt_stat) -> vfsi_core::TransportKind {
    use vfsi_core::TransportKind as K;
    match status {
        value if value == clnt_stat_RPC_TIMEDOUT => K::Timeout,
        value if value == clnt_stat_RPC_CANTSEND || value == clnt_stat_RPC_CANTRECV => {
            K::Connection
        }
        value if value == clnt_stat_RPC_CANTDECODERES => K::InvalidReply,
        value if value == clnt_stat_RPC_AUTHERROR => K::Auth,
        _ => K::Other,
    }
}

#[cfg(test)]
mod transport_kind_tests {
    use super::*;
    #[test]
    fn rpc_classification_uses_status_not_message_text() {
        use vfsi_core::TransportKind as K;
        assert_eq!(rpc_transport_kind(clnt_stat_RPC_TIMEDOUT), K::Timeout);
        assert_eq!(
            rpc_transport_kind(clnt_stat_RPC_CANTDECODERES),
            K::InvalidReply
        );
        assert_eq!(rpc_transport_kind(clnt_stat_RPC_CANTSEND), K::Connection);
        assert_eq!(rpc_transport_kind(clnt_stat_RPC_CANTRECV), K::Connection);
        assert_eq!(rpc_transport_kind(clnt_stat_RPC_AUTHERROR), K::Auth);
        assert_eq!(rpc_transport_kind(clnt_stat_RPC_CANTENCODEARGS), K::Other);
        assert_eq!(rpc_transport_kind(clnt_stat_RPC_PROGVERSMISMATCH), K::Other);
    }
}

unsafe fn destroy_client(client: *mut CLIENT) {
    // SAFETY: the caller transfers a live client or null for final destruction; its ops
    // table is inspected only when non-null.
    unsafe {
        if !client.is_null()
            && !(*client).cl_ops.is_null()
            && let Some(destroy) = (*(*client).cl_ops).cl_destroy
        {
            destroy(client);
        }
    }
}

unsafe fn destroy_auth(auth: *mut AUTH) {
    // SAFETY: the caller transfers a live authentication handle or null and no other owner
    // destroys it.
    unsafe {
        if !auth.is_null() {
            vfsi_libntirpc_auth_destroy(auth);
        }
    }
}

/// Initialize and lock the wait queue embedded in a `clnt_req`.
///
/// libntirpc initializes this in its static-inline `clnt_req_fill`, which is
/// not a linkable symbol. Successful setup transfers cleanup responsibility
/// to `clnt_req_release`. Failed setup leaves the queue with the caller.
unsafe fn waitq_init(reqp: *mut clnt_req) {
    // SAFETY: reqp points to uniquely owned initialized request storage; its embedded
    // mutex/condition storage matches the pthread ABI and is initialized once.
    unsafe {
        libc::pthread_mutex_init(
            &mut (*reqp).cc_we.mtx as *mut _ as *mut libc::pthread_mutex_t,
            std::ptr::null(),
        );
        libc::pthread_mutex_lock(&mut (*reqp).cc_we.mtx as *mut _ as *mut libc::pthread_mutex_t);
        libc::pthread_cond_init(
            &mut (*reqp).cc_we.cv as *mut _ as *mut libc::pthread_cond_t,
            std::ptr::null(),
        );
    }
}

/// Destroy the wait queue and release the lock taken by [`waitq_init`].
///
/// Mirrors libntirpc's `clnt_req_fini` for an unregistered request.
unsafe fn waitq_fini(reqp: *mut clnt_req) {
    // SAFETY: the caller exclusively owns the initialized queue, holds its
    // mutex, and has no waiters or pending native release callback.
    unsafe {
        libc::pthread_cond_destroy(&mut (*reqp).cc_we.cv as *mut _ as *mut libc::pthread_cond_t);
        libc::pthread_mutex_unlock(&mut (*reqp).cc_we.mtx as *mut _ as *mut libc::pthread_mutex_t);
        libc::pthread_mutex_destroy(&mut (*reqp).cc_we.mtx as *mut _ as *mut libc::pthread_mutex_t);
    }
}

unsafe extern "C" fn req_free_cb(
    cc: *mut clnt_req,
    _size: usize,
    _file: *const c_char,
    _line: c_int,
    _func: *const c_char,
) {
    // SAFETY: cc came from the Box allocated by RpcClient::call; libntirpc invokes this
    // callback exactly once after its final reference and wait queue are released.
    unsafe {
        drop(Box::from_raw(cc));
    }
}

impl Drop for RpcClient {
    fn drop(&mut self) {
        // SAFETY: Drop has exclusive ownership of both live C handles; authentication is
        // destroyed before its transport and neither is used afterwards.
        unsafe {
            // RPCSEC_GSS destruction sends its context-destroy request over
            // the client transport, so authentication must be released first.
            destroy_auth(self.auth);
            destroy_client(self.clnt);
        }
    }
}

#[cfg(test)]
#[allow(clippy::undocumented_unsafe_blocks, unsafe_op_in_unsafe_fn)]
mod tests {
    use super::*;

    #[test]
    fn authentication_defaults_to_auth_sys() {
        assert_eq!(NfsAuth::default(), NfsAuth::AuthSys);
    }

    #[test]
    fn explicit_port_detection_requires_a_numeric_port() {
        assert!(has_explicit_port("server.example.com:2049"));
        assert!(has_explicit_port("127.0.0.1:32049"));
        assert!(has_explicit_port("[::1]:2049"));
        assert!(!has_explicit_port("server.example.com"));
        assert!(!has_explicit_port("127.0.0.1"));
        assert!(!has_explicit_port("::1"));
        assert!(!has_explicit_port("server.example.com:nfs"));
    }

    #[cfg(feature = "rpcsec-gss")]
    #[test]
    fn default_gss_principal_excludes_an_explicit_port() {
        assert_eq!(
            default_service_principal("server.example.com:2049"),
            "nfs@server.example.com"
        );
        assert_eq!(default_service_principal("[::1]:2049"), "nfs@::1");
        assert_eq!(
            default_service_principal("server.example.com"),
            "nfs@server.example.com"
        );
    }

    #[cfg(feature = "rpcsec-gss")]
    #[test]
    fn rpcsec_gss_levels_map_to_wire_services_and_required_context_flags() {
        use libntirpc_sys::rpcsec_gss::{RPCSEC_GSS_SVC_INTEGRITY, RPCSEC_GSS_SVC_NONE};

        let auth = RpcsecGssProtection::Auth;
        let integrity = RpcsecGssProtection::Integrity;
        assert_eq!(auth.service_code(), RPCSEC_GSS_SVC_NONE);
        assert_eq!(integrity.service_code(), RPCSEC_GSS_SVC_INTEGRITY);
        assert_eq!(RpcsecGssProtection::default(), integrity);

        const MUTUAL: u32 = 2;
        const REPLAY: u32 = 4;
        const SEQUENCE: u32 = 8;
        const INTEGRITY: u32 = 32;
        assert_eq!(auth.context_flags(), 0);
        assert_eq!(integrity.context_flags(), MUTUAL | INTEGRITY);
        for level in [auth, integrity] {
            assert_eq!(level.context_flags() & (REPLAY | SEQUENCE), 0);
        }
    }

    #[cfg(feature = "rpcsec-gss")]
    #[test]
    fn rpc_gss_security_triple_matches_the_supported_c_abi() {
        use libntirpc_sys::rpcsec_gss::RpcGssSec;

        // The supported production target is 64-bit Linux. This catches an
        // accidental field type/order change in our deliberately small ABI
        // declaration before it reaches libntirpc.
        #[cfg(target_pointer_width = "64")]
        assert_eq!(std::mem::size_of::<RpcGssSec>(), 32);
        assert_eq!(
            std::mem::align_of::<RpcGssSec>(),
            std::mem::align_of::<usize>()
        );
    }

    /// Probe whether the wait-queue mutex is currently held, using a second
    /// thread so the result is not affected by same-thread recursion rules.
    fn mutex_is_held(req: &clnt_req) -> bool {
        let mutex = &req.cc_we.mtx as *const _ as usize;
        std::thread::spawn(move || unsafe {
            libc::pthread_mutex_trylock(mutex as *mut libc::pthread_mutex_t) == libc::EBUSY
        })
        .join()
        .expect("probe thread panicked")
    }

    #[test]
    fn waitq_init_locks_the_queue_like_clnt_req_fill() {
        // Failed setup leaves the locked queue for the caller to destroy.
        let mut req: clnt_req = unsafe { std::mem::zeroed() };
        for _ in 0..16 {
            unsafe { waitq_init(&mut req) };
            assert!(
                mutex_is_held(&req),
                "waitq_init must leave the mutex locked for clnt_req"
            );
            unsafe { waitq_fini(&mut req) };
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support;

#[cfg(test)]
mod no_hidden_resend_tests {
    use super::*;
    use std::net::TcpListener;

    use super::test_support::{accepted_reply, read_record as record};

    #[test]
    fn dropping_explicit_client_closes_its_tcp_transport() {
        use std::io::Read;
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let endpoint = listener.local_addr().unwrap().to_string();
        for _ in 0..4 {
            let rpc = RpcClient::connect_with_timeouts(
                &endpoint,
                Duration::from_secs(1),
                Duration::from_secs(1),
            )
            .unwrap();
            let (mut peer, _) = listener.accept().unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            drop(rpc);
            assert_eq!(peer.read(&mut [0; 1]).unwrap(), 0);
        }
    }

    #[test]
    fn timeout_does_not_resend_a_request_on_a_live_tcp_connection() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let endpoint = listener.local_addr().unwrap().to_string();
        let peer = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_millis(600)))
                .unwrap();
            let first = record(&mut socket).unwrap();
            assert_eq!(
                u32::from_be_bytes(first[20..24].try_into().unwrap()),
                NFSPROC4_COMPOUND
            );
            let mut calls = 1;
            while record(&mut socket).is_ok() {
                calls += 1;
            }
            calls
        });
        let rpc = RpcClient::connect_with_timeouts(
            &endpoint,
            Duration::from_secs(1),
            Duration::from_millis(40),
        )
        .unwrap();
        let error = crate::compound::Compound::new()
            .call(&rpc)
            .err()
            .expect("RPC must time out");
        assert_eq!(
            error.transport_kind,
            Some(vfsi_core::TransportKind::Timeout)
        );
        drop(rpc);
        assert_eq!(
            peer.join().unwrap(),
            1,
            "an unanswered mutation must not be transmitted twice"
        );
    }

    #[test]
    fn successful_reply_is_not_retransmitted() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let endpoint = listener.local_addr().unwrap().to_string();
        let peer = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_millis(600)))
                .unwrap();
            let mut count = 0;
            while let Ok(request) = record(&mut socket) {
                count += 1;
                accepted_reply(&mut socket, &request, &[0; 12]);
            }
            count
        });
        let mut rpc = RpcClient::connect_with_timeouts(
            &endpoint,
            Duration::from_secs(1),
            Duration::from_millis(100),
        )
        .unwrap();
        // Force rejection before registration, then reuse the same client.
        // Only the successful request should reach the peer.
        let timeout = rpc.request_timeout;
        rpc.request_timeout.tv_nsec = 1_000_000_000;
        assert!(crate::compound::Compound::new().call(&rpc).is_err());
        rpc.request_timeout = timeout;
        assert_eq!(
            crate::compound::Compound::new()
                .call(&rpc)
                .unwrap()
                .status(),
            0
        );
        drop(rpc);
        assert_eq!(peer.join().unwrap(), 1);
    }

    #[test]
    fn only_definite_server_authentication_rejections_allow_refresh() {
        for reason in 0..=14 {
            assert_eq!(
                refreshable_auth_rejection(reason),
                matches!(reason, 2 | 13 | 14)
            );
        }
        assert!(
            !refreshable_auth_rejection(auth_stat_AUTH_INVALIDRESP),
            "a bad verifier can arrive after the NFS operation executed"
        );
    }
}

#[cfg(test)]
mod bounded_auth_refresh_tests {
    use super::test_support::{accepted_reply, read_record, write_record};
    use super::*;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static REFRESHES: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn refresh(_auth: *mut AUTH, _context: *mut c_void) -> bool {
        REFRESHES.fetch_add(1, Ordering::SeqCst);
        true
    }
    unsafe extern "C" fn reject_verifier(_auth: *mut AUTH, _verifier: *mut opaque_auth) -> bool {
        false
    }

    // Test-only replacement of one owned AUTH object's operation table.
    // Restore the original before the replacement table or the client is freed,
    // including on assertion unwind.
    struct AuthOpsGuard<'a> {
        rpc: &'a RpcClient,
        original: *mut __auth_auth_ops,
        _replacement: Box<__auth_auth_ops>,
    }
    impl<'a> AuthOpsGuard<'a> {
        fn new(rpc: &'a RpcClient, bad_verifier: bool) -> Self {
            // SAFETY: RpcClient owns a live AUTH and operation table. We copy
            // the table rather than mutating the shared original C table.
            let original = unsafe { (*rpc.auth).ah_ops };
            // SAFETY: original points to this live AUTH object's initialized table.
            let mut replacement = Box::new(unsafe { *original });
            replacement.ah_refresh = Some(refresh);
            if bad_verifier {
                replacement.ah_validate = Some(reject_verifier);
            }
            // SAFETY: the guard keeps this replacement alive and restores the
            // original pointer before Drop can destroy the owned AUTH.
            unsafe {
                (*rpc.auth).ah_ops = &mut *replacement;
            }
            Self {
                rpc,
                original,
                _replacement: replacement,
            }
        }
    }
    impl Drop for AuthOpsGuard<'_> {
        fn drop(&mut self) {
            // SAFETY: the guard borrows the client, so its AUTH and original
            // operation table remain live until restoration has completed.
            unsafe {
                (*self.rpc.auth).ah_ops = self.original;
            }
        }
    }

    #[test]
    fn only_denied_credentials_refresh_once_and_replies_never_replay_after_bad_verifiers() {
        for bad_verifier in [false, true] {
            REFRESHES.store(0, Ordering::SeqCst);
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let endpoint = listener.local_addr().unwrap().to_string();
            let peer = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_millis(600)))
                    .unwrap();
                let mut ids = Vec::new();
                while let Ok(request) = read_record(&mut socket) {
                    ids.push(request[..4].to_vec());
                    if ids.len() == 1 && !bad_verifier {
                        let mut body = request[..4].to_vec();
                        // MSG_DENIED / AUTH_ERROR / rejected credential: no
                        // NFS operation was admitted by this first request.
                        for word in [1u32, 1, 1, auth_stat_AUTH_REJECTEDCRED] {
                            body.extend_from_slice(&word.to_be_bytes());
                        }
                        write_record(&mut socket, &body);
                    } else {
                        // This accepted operation may have executed; a local
                        // verifier rejection must not refresh or retransmit it.
                        accepted_reply(&mut socket, &request, &[0; 12]);
                    }
                }
                ids
            });
            let rpc = RpcClient::connect_with_timeouts(
                &endpoint,
                Duration::from_secs(1),
                Duration::from_millis(200),
            )
            .unwrap();
            let guard = AuthOpsGuard::new(&rpc, bad_verifier);
            let result = crate::compound::Compound::new().call(&rpc);
            drop(guard);
            drop(rpc);
            let ids = peer.join().unwrap();
            if bad_verifier {
                assert_eq!(
                    result.err().expect("bad verifier").transport_kind,
                    Some(vfsi_core::TransportKind::Auth)
                );
                assert_eq!(REFRESHES.load(Ordering::SeqCst), 0);
                assert_eq!(ids.len(), 1);
            } else {
                assert!(result.is_ok());
                assert_eq!(REFRESHES.load(Ordering::SeqCst), 1);
                assert_eq!(ids.len(), 2);
                assert_ne!(ids[0], ids[1], "authentication retry needs a fresh RPC XID");
            }
        }
    }
}

/// Share a service already started by the embedded NFS test server.
///
/// # Safety
/// The caller must have initialized libntirpc with compatible request callbacks.
#[doc(hidden)]
pub unsafe fn use_initialized_service() {
    let _ = SVC_INIT.set(Ok(()));
}
