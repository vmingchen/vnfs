//! NFSv4.1 session setup: EXCHANGE_ID, CREATE_SESSION, RECLAIM_COMPLETE,
//! and per-compound SEQUENCE/seqid management.

use std::os::raw::c_char;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

use nfsv41_sys::*;

use crate::compound::{Compound, CompoundRes};
use crate::rpc::{NfsAuth, RpcClient};
use vfsi_core::{RpcError, RpcResult};

/// An OPEN owner. seqid is incremented by the server after each OPEN.
pub struct OpenOwner {
    pub name: Vec<u8>,
    pub seqid: u32,
}

#[derive(Clone, Default)]
pub(crate) struct ServerIdentity {
    scope: Box<[u8]>,
    major_owner: Box<[u8]>,
    minor_owner: u64,
}

impl ServerIdentity {
    #[cfg(test)]
    pub(crate) fn test_identity(scope: &[u8], owner: &[u8]) -> Self {
        Self {
            scope: scope.into(),
            major_owner: owner.into(),
            minor_owner: 0,
        }
    }

    pub(crate) fn scope_and_owner(&self) -> (&[u8], &[u8]) {
        (&self.scope, &self.major_owner)
    }

    pub(crate) fn matches_server(&self, other: &Self) -> bool {
        self.scope_and_owner() == other.scope_and_owner()
    }
}

pub struct Session {
    pub rpc: RpcClient,
    pub clientid: clientid4,
    pub sessionid: sessionid4,
    pub minorversion: u32,
    slot_seqid: u32,
    create_session_seqid: u32,
    session_created: bool,
    // A failed setup for an already confirmed identity must not destroy the
    // client ID still owned by the connection being replaced.
    owns_clientid: bool,
    /// Set after an RPC error where it is unknowable whether the server
    /// consumed the slot sequence. A fresh session is required before reuse.
    poisoned: Option<Box<RpcError>>,
    /// Server-confirmed channel attributes from CREATE_SESSION: the
    /// negotiated maxima for compound request size and operation count.
    pub max_requestsize: usize,
    /// Maximum size of a compound reply (bounds total READ data per
    /// compound, since READ payloads travel in the reply).
    pub max_responsesize: usize,
    pub(crate) max_cached_reply: usize,
    pub max_operations: usize,
    // Linux nfsd can encode corrupt payloads when a COMPOUND has multiple READs.
    linux_nfsd: bool,
    /// The open owner for user-visible descriptors (`open_path_impl` /
    /// `vopen_impl`).
    pub open_owner: OpenOwner,
    /// A separate open owner for implicit opens made by path-based
    /// operations, so closing an internal open never revokes a stateid the
    /// caller still holds (kernel nfsd reuses one stateid per owner+file).
    pub path_owner: OpenOwner,
    client_owner: Option<Box<[u8]>>,
    server: ServerIdentity,
}

impl Session {
    /// Forget server-side teardown after a transport/session failure.
    ///
    /// The caller has already replaced this unusable session. Sending
    /// DESTROY_SESSION or DESTROY_CLIENTID here would only add timeout delays.
    pub(crate) fn abandon(&mut self) {
        self.clientid = 0;
    }

    pub fn connect(host: &str) -> RpcResult<Session> {
        negotiate_minor(|minorversion| Self::connect_minor(host, minorversion))
    }

    pub fn connect_minor(host: &str, minorversion: u32) -> RpcResult<Session> {
        Self::connect_minor_with_timeouts(
            host,
            minorversion,
            Duration::from_secs(10),
            Duration::from_secs(5),
        )
    }

    pub fn connect_minor_with_timeouts(
        host: &str,
        minorversion: u32,
        connect_timeout: Duration,
        request_timeout: Duration,
    ) -> RpcResult<Session> {
        Self::connect_minor_with_authentication(
            host,
            minorversion,
            connect_timeout,
            request_timeout,
            &NfsAuth::AuthSys,
        )
    }

    /// Connect using explicit timeouts and authentication.
    pub fn connect_minor_with_authentication(
        host: &str,
        minorversion: u32,
        connect_timeout: Duration,
        request_timeout: Duration,
        authentication: &NfsAuth,
    ) -> RpcResult<Session> {
        Self::connect_minor_with_identity(
            host,
            minorversion,
            connect_timeout,
            request_timeout,
            authentication,
            None,
            None,
        )
    }

    pub(crate) fn connect_minor_with_identity(
        host: &str,
        minorversion: u32,
        connect_timeout: Duration,
        request_timeout: Duration,
        authentication: &NfsAuth,
        client_owner: Option<&[u8]>,
        client_verifier: Option<verifier4>,
    ) -> RpcResult<Session> {
        let rpc = RpcClient::connect_with_authentication(
            host,
            connect_timeout,
            request_timeout,
            authentication,
        )?;
        let mut s = Session {
            rpc,
            clientid: 0,
            sessionid: [0; 16],
            minorversion,
            // New sessions are created with slot seqid 0, and the kernel's
            // check_slot_seqid() accepts seqid == slot_seqid + 1, so the
            // first SEQUENCE must carry seqid 1.
            slot_seqid: 1,
            create_session_seqid: 1,
            session_created: false,
            owns_clientid: false,
            poisoned: None,
            max_requestsize: 4 * 1024 * 1024,
            max_cached_reply: 0,
            max_responsesize: 4 * 1024 * 1024,
            max_operations: 256,
            linux_nfsd: false,
            open_owner: OpenOwner {
                name: b"vnfs-open-owner".to_vec(),
                seqid: 0,
            },
            path_owner: OpenOwner {
                name: b"vnfs-path-open-owner".to_vec(),
                seqid: 0,
            },
            client_owner: client_owner.map(Box::from),
            server: ServerIdentity::default(),
        };
        s.exchange_id(client_verifier)?;
        s.create_session()?;
        s.reclaim_complete()?;
        Ok(s)
    }

    fn exchange_id(&mut self, client_verifier: Option<verifier4>) -> RpcResult<()> {
        let verifier = client_verifier.unwrap_or_else(make_verifier);
        // Generate a fresh owner for each implicit connection. A clock reading
        // alone can be identical across simultaneous connections.
        let generated;
        let owner_id = if let Some(owner) = &self.client_owner {
            owner.as_ref()
        } else {
            generated = generated_client_owner();
            generated.as_bytes()
        };
        let mut c = Compound::new();
        c.args.minorversion = self.minorversion;
        c.tag(b"exchange_id");
        c.exchange_id(EXCHANGE_ID4args {
            eia_clientowner: client_owner4 {
                co_verifier: verifier,
                co_ownerid: client_owner4__bindgen_ty_1 {
                    co_ownerid_len: owner_id.len() as u32,
                    co_ownerid_val: owner_id.as_ptr() as *mut c_char,
                },
            },
            eia_flags: 0,
            eia_state_protect: state_protect4_a {
                spa_how: state_protect_how4_SP4_NONE,
                state_protect4_a_u: state_protect4_a__bindgen_ty_1 {
                    spa_mach_ops: state_protect_ops4 {
                        spo_must_enforce: bitmap4 {
                            bitmap4_len: 0,
                            map: [0; 3],
                        },
                        spo_must_allow: bitmap4 {
                            bitmap4_len: 0,
                            map: [0; 3],
                        },
                    },
                },
            },
            eia_client_impl_id: EXCHANGE_ID4args__bindgen_ty_1 {
                eia_client_impl_id_len: 0,
                eia_client_impl_id_val: std::ptr::null_mut(),
            },
        });
        let res = c.call(&self.rpc)?;
        let st = res.try_op_status(0)?;
        if st != nfsstat4_NFS4_OK {
            return Err(RpcError::op(0, st));
        }
        let exchanged = res.exchange_id(0);
        let scope = &exchanged.eir_server_scope;
        let owner = &exchanged.eir_server_owner;
        // SAFETY: a successful XDR decode owns both counted byte strings
        // until the reply is dropped.
        self.server = unsafe {
            ServerIdentity {
                scope: copy_identity_bytes(scope.eir_server_scope_val, scope.eir_server_scope_len)?,
                major_owner: copy_identity_bytes(
                    owner.so_major_id.so_major_id_val,
                    owner.so_major_id.so_major_id_len,
                )?,
                minor_owner: owner.so_minor_id,
            }
        };
        self.linux_nfsd = is_linux_nfsd(exchanged);
        self.clientid = exchanged.eir_clientid;
        self.create_session_seqid = exchanged.eir_sequenceid;
        self.owns_clientid = exchanged.eir_flags & EXCHGID4_FLAG_CONFIRMED_R == 0;
        Ok(())
    }

    pub(crate) fn read_ops_per_compound(&self) -> usize {
        if self.linux_nfsd { 1 } else { usize::MAX }
    }

    fn create_session(&mut self) -> RpcResult<()> {
        let mut c = Compound::new();
        c.args.minorversion = self.minorversion;
        c.tag(b"create_session");
        c.create_session(create_session_args_with_sequence(
            self.clientid,
            self.create_session_seqid,
        ));
        let res = c.call(&self.rpc)?;
        let st = res.try_op_status(0)?;
        if st != nfsstat4_NFS4_OK {
            return Err(RpcError::op(0, st));
        }
        let ok = res.create_session(0);
        self.sessionid = ok.csr_sessionid;
        self.session_created = true;
        let fore = &ok.csr_fore_chan_attrs;
        validate_fore_channel(fore)?;
        self.max_requestsize = fore.ca_maxrequestsize as usize;
        self.max_cached_reply = fore.ca_maxresponsesize_cached as usize;
        self.max_responsesize = fore.ca_maxresponsesize as usize;
        self.max_operations = fore.ca_maxoperations as usize;
        Ok(())
    }

    fn reclaim_complete(&mut self) -> RpcResult<()> {
        let mut c = Compound::new();
        c.tag(b"reclaim_complete");
        c.reclaim_complete();
        // RECLAIM_COMPLETE requires a session: it must follow a SEQUENCE op.
        let res = self.compound(&mut c)?;
        let st = res.try_op_status(1)?;
        if st != nfsstat4_NFS4_OK && st != nfsstat4_NFS4ERR_COMPLETE_ALREADY {
            return Err(RpcError::op(1, st));
        }
        Ok(())
    }

    pub(crate) fn ensure_usable(&self) -> RpcResult<()> {
        if let Some(first) = &self.poisoned {
            Err(RpcError::transport_with_kind(
                first
                    .transport_kind
                    .unwrap_or(vfsi_core::TransportKind::Other),
                format!(
                    "NFS session is unusable after an ambiguous transport failure; reconnect ({first})"
                ),
            ))
        } else {
            Ok(())
        }
    }

    /// Prepend a SEQUENCE op and send the compound. The slot seqid advances
    /// whenever the server consumed the SEQUENCE (i.e. it returned NFS4_OK).
    pub(crate) fn compound(&mut self, c: &mut Compound) -> RpcResult<CompoundRes> {
        self.ensure_usable()?;
        c.args.minorversion = self.minorversion;
        let seq = nfs_argop4 {
            argop: nfs_opnum4_NFS4_OP_SEQUENCE,
            nfs_argop4_u: nfs_argop4__bindgen_ty_1 {
                opsequence: SEQUENCE4args {
                    sa_sessionid: self.sessionid,
                    sa_sequenceid: self.slot_seqid,
                    sa_slotid: 0,
                    sa_highest_slotid: 0,
                    sa_cachethis: c.requires_cached_reply().into(),
                },
            },
        };
        c.prepend_sequence(seq);
        let res = match c.call(&self.rpc) {
            Ok(res) => res,
            Err(e) => {
                // The request may or may not have reached the server. Advancing
                // guesses wrong when it did not; reusing the sequence with a
                // new RPC XID guesses wrong when it did. Require reconnect
                // rather than silently corrupting the slot sequence.
                self.poisoned = Some(Box::new(e.clone()));
                return Err(e);
            }
        };
        // A server may reject an oversized compound before executing
        // SEQUENCE, returning a valid compound result with no per-op results.
        if res.nops() > 0 && res.op_status(0) == nfsstat4_NFS4_OK {
            // SAFETY: Compound validated this response against the prepended
            // SEQUENCE opcode; its successful status selects sr_resok4.
            let sequence = unsafe { res.op(0).nfs_resop4_u.opsequence.SEQUENCE4res_u.sr_resok4 };
            if sequence.sr_sessionid != self.sessionid
                || sequence.sr_sequenceid != self.slot_seqid
                || sequence.sr_slotid != 0
            {
                let error = RpcError::transport_with_kind(
                    vfsi_core::TransportKind::InvalidReply,
                    "SEQUENCE reply does not match the submitted session, sequence or slot",
                );
                self.poisoned = Some(Box::new(error.clone()));
                return Err(error);
            }
            // RFC 8881 section 2.10.6.1 requires MAX to wrap to zero.
            self.slot_seqid = self.slot_seqid.wrapping_add(1);
        }
        Ok(res)
    }

    /// Require the compound and every op to have succeeded, returning the
    /// index and NFS status of the first failure.
    pub fn expect_all_ok(&self, res: &CompoundRes) -> RpcResult<()> {
        first_compound_failure(res.status(), (0..res.nops()).map(|i| res.op_status(i)))
            .map_or(Ok(()), |(index, status)| Err(RpcError::op(index, status)))
    }

    pub(crate) fn has_active_clientid(&self) -> bool {
        self.clientid != 0
    }

    #[cfg(test)]
    pub(crate) fn owned_client_id(&self) -> Option<clientid4> {
        (self.has_active_clientid() && self.owns_clientid).then_some(self.clientid)
    }

    /// Tear down the session and clientid, reporting the first failure.
    pub(crate) fn shutdown(&mut self) -> RpcResult<()> {
        if !self.has_active_clientid() {
            return Ok(());
        }
        let mut first_error = None;
        if self.session_created
            && let Err(error) = self.destroy_session(self.sessionid)
        {
            first_error = Some(error);
        }
        if self.owns_clientid {
            let mut c = Compound::new();
            c.args.minorversion = self.minorversion;
            c.tag(b"destroy_clientid");
            c.destroy_clientid(self.clientid);
            match c.call(&self.rpc) {
                Ok(res) if res.status() == nfsstat4_NFS4_OK => {}
                Ok(res) if first_error.is_none() => {
                    first_error = Some(RpcError::op(0, res.status()))
                }
                Err(error) if first_error.is_none() => first_error = Some(error),
                _ => {}
            }
        }
        self.clientid = 0;
        first_error.map_or(Ok(()), Err)
    }

    #[cfg(all(test, feature = "test-faults"))]
    pub(crate) fn change_server_scope_for_test(&mut self) {
        let mut scope = self.server.scope.to_vec();
        scope.push(0);
        self.server.scope = scope.into_boxed_slice();
    }

    #[cfg(all(test, feature = "test-faults"))]
    pub(crate) fn change_server_owner_for_test(&mut self) {
        let mut owner = self.server.major_owner.to_vec();
        owner.push(0);
        self.server.major_owner = owner.into_boxed_slice();
    }

    pub(crate) fn server_identity(&self) -> &ServerIdentity {
        &self.server
    }

    pub(crate) fn shares_filehandle_scope(&self, previous: &Self) -> bool {
        self.server.scope == previous.server.scope
    }

    pub(crate) fn shares_identity(&self, previous: &Self) -> bool {
        self.clientid != 0
            && self.clientid == previous.clientid
            && self.server.matches_server(&previous.server)
    }

    pub(crate) fn retire_previous_session(&mut self, previous: &Self) {
        debug_assert!(self.shares_identity(previous));
        // Use the new working transport, never the possibly dead old socket.
        // Cleanup is best effort, just like ordinary session destruction.
        if self.server.minor_owner == previous.server.minor_owner {
            let mut bind = Compound::new();
            bind.args.minorversion = self.minorversion;
            bind.tag(b"bind_retired_session");
            bind.bind_fore_channel(previous.sessionid);
            if bind
                .call(&self.rpc)
                .is_ok_and(|result| result.status() == nfsstat4_NFS4_OK)
            {
                let _ = self.destroy_session(previous.sessionid);
            }
        }
        self.owns_clientid = previous.owns_clientid;
    }

    fn destroy_session(&self, sessionid: sessionid4) -> RpcResult<()> {
        let mut c = Compound::new();
        c.args.minorversion = self.minorversion;
        c.tag(b"destroy_session");
        c.destroy_session(&sessionid);
        let result = c.call(&self.rpc)?;
        let status = result.status();
        if status == nfsstat4_NFS4_OK
            || status == nfsstat4_NFS4ERR_BADSESSION
            || status == nfsstat4_NFS4ERR_DEADSESSION
        {
            Ok(())
        } else {
            Err(RpcError::op(0, status))
        }
    }

    /// Best-effort teardown used by `Drop`.
    fn destroy(&mut self) {
        let _ = self.shutdown();
    }
}

fn first_compound_failure(
    compound_status: u32,
    op_statuses: impl Iterator<Item = u32>,
) -> Option<(usize, u32)> {
    // A server may reject a compound before returning any operation.
    // Otherwise preserve the actual failing op: ordered mutations before it
    // may have completed and must not be replayed.
    op_statuses
        .enumerate()
        .find(|(_, status)| *status != nfsstat4_NFS4_OK)
        .or_else(|| (compound_status != nfsstat4_NFS4_OK).then_some((0, compound_status)))
}

// The caller owns the decoded XDR buffer containing length initialized bytes.
unsafe fn copy_identity_bytes(data: *const c_char, length: u32) -> RpcResult<Box<[u8]>> {
    if length == 0 {
        return Ok(Box::default());
    }
    if length > NFS4_OPAQUE_LIMIT || data.is_null() {
        return Err(RpcError::transport_with_kind(
            vfsi_core::TransportKind::InvalidReply,
            "invalid EXCHANGE_ID server identity",
        ));
    }
    // SAFETY: EXCHANGE_ID supplies initialized XDR bytes for the bounded
    // nonzero length, and this copy does not outlive the decoded reply.
    Ok(unsafe { std::slice::from_raw_parts(data.cast::<u8>(), length as usize) }.into())
}

fn is_linux_nfsd(reply: &EXCHANGE_ID4resok) -> bool {
    let id = &reply.eir_server_impl_id;
    if id.eir_server_impl_id_len != 1 || id.eir_server_impl_id_val.is_null() {
        return false;
    }
    // SAFETY: the successful EXCHANGE_ID XDR decoder owns a single initialized
    // nfs_impl_id4 and its counted strings for the lifetime of the reply.
    let id = unsafe { &*id.eir_server_impl_id_val };
    let domain = &id.nii_domain;
    let name = &id.nii_name;
    let linux_domain = b"kernel.org";
    let linux_name = b"Linux ";
    if domain.utf8string_len as usize != linux_domain.len()
        || (name.utf8string_len as usize) < linux_name.len()
        || domain.utf8string_val.is_null()
        || name.utf8string_val.is_null()
    {
        return false;
    }
    // SAFETY: XDR decoded the counted byte strings, and the lengths above
    // cover exactly the domain and at least the tested name prefix.
    unsafe {
        std::slice::from_raw_parts(domain.utf8string_val.cast::<u8>(), linux_domain.len())
            == linux_domain
            && std::slice::from_raw_parts(name.utf8string_val.cast::<u8>(), linux_name.len())
                == linux_name
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.destroy();
    }
}

/// Monotonic process-local token seeded from wall time.
pub(crate) fn next_client_token() -> u64 {
    static NEXT: OnceLock<AtomicU64> = OnceLock::new();
    let next = NEXT.get_or_init(|| {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64;
        AtomicU64::new(now)
    });
    next.fetch_add(1, Ordering::Relaxed)
}

/// 8-byte opaque verifier unique within this process.
pub fn make_verifier() -> verifier4 {
    next_client_token()
        .to_le_bytes()
        .map(|byte| byte as libc::c_char)
}

fn generated_client_owner() -> String {
    format!(
        "vnfs-client-{}-{:x}",
        std::process::id(),
        next_client_token()
    )
}

/// Highest NFSv4 minor version attempted before falling back.
pub(crate) const PREFERRED_MINOR_VERSION: u32 = 2;
/// Minor version used when the server reports `NFS4ERR_MINOR_VERS_MISMATCH`.
pub(crate) const FALLBACK_MINOR_VERSION: u32 = 1;

/// Attempt the preferred minor version and fall back to NFSv4.1 only when the
/// server reports `NFS4ERR_MINOR_VERS_MISMATCH`. Every other error is returned
/// unchanged. Shared by the low-level [`Session`] handshake and the
/// [`NfsClient`](crate::client::NfsClient) handshake so both negotiate
/// identically.
pub(crate) fn negotiate_minor<T>(mut attempt: impl FnMut(u32) -> RpcResult<T>) -> RpcResult<T> {
    match attempt(PREFERRED_MINOR_VERSION) {
        Ok(value) => Ok(value),
        Err(error) if error.status == nfsstat4_NFS4ERR_MINOR_VERS_MISMATCH => {
            attempt(FALLBACK_MINOR_VERSION)
        }
        Err(error) => Err(error),
    }
}

fn rdma_ird_none() -> channel_attrs4__bindgen_ty_1 {
    channel_attrs4__bindgen_ty_1 {
        ca_rdma_ird_len: 0,
        ca_rdma_ird_val: std::ptr::null_mut(),
    }
}

fn validate_fore_channel(fore: &channel_attrs4) -> RpcResult<()> {
    // Hard lower bounds for the first session compound with its 16-byte tag.
    // Actual credentials and RPCSEC_GSS wrapping can require more space.
    const REQUEST: u32 = 40 + 20 + 28 + 36 + 8; // RPC, credential, COMPOUND, SEQUENCE, RECLAIM_COMPLETE
    const RESPONSE: u32 = 24 + 28 + 44 + 8; // accepted RPC, COMPOUND, SEQUENCE, RECLAIM_COMPLETE
    if fore.ca_maxrequestsize < REQUEST
        || fore.ca_maxresponsesize < RESPONSE
        || fore.ca_maxoperations < 2
        || fore.ca_maxrequests == 0
    {
        return Err(RpcError::transport_with_kind(
            vfsi_core::TransportKind::InvalidReply,
            "server returned unusable fore-channel limits",
        ));
    }
    Ok(())
}

/// Fore-channel attributes requested for a new session.
fn fore_channel_attrs() -> channel_attrs4 {
    channel_attrs4 {
        ca_headerpadsize: 0,
        ca_maxrequestsize: 4 * 1024 * 1024,
        ca_maxresponsesize: 4 * 1024 * 1024,
        ca_maxresponsesize_cached: 4 * 1024 * 1024,
        ca_maxoperations: 256,
        ca_maxrequests: 256,
        ca_rdma_ird: rdma_ird_none(),
    }
}

/// Back-channel attributes for a client that does not service callbacks.
///
/// `csa_cb_program` is zero, so the server has no callback program to target
/// and this client never services a `CB_COMPOUND`. The offered capacity is
/// therefore the smallest a conforming server accepts rather than a
/// meaningful promise: `ca_maxoperations` is 2 because a `CB_COMPOUND` needs
/// a `CB_SEQUENCE` plus at least one operation, and `ca_maxrequests` is one
/// slot. Setting either lower makes NFS-Ganesha reject CREATE_SESSION with
/// `NFS4ERR_TOOSMALL`; this was verified against the reference server.
fn back_channel_attrs() -> channel_attrs4 {
    channel_attrs4 {
        ca_headerpadsize: 0,
        ca_maxrequestsize: 4 * 1024 * 1024,
        ca_maxresponsesize: 4 * 1024 * 1024,
        ca_maxresponsesize_cached: 4 * 1024 * 1024,
        ca_maxoperations: 2,
        ca_maxrequests: 1,
        ca_rdma_ird: rdma_ird_none(),
    }
}

#[cfg(test)]
fn create_session_args(clientid: clientid4) -> CREATE_SESSION4args {
    create_session_args_with_sequence(clientid, 1)
}

fn create_session_args_with_sequence(clientid: clientid4, sequence: u32) -> CREATE_SESSION4args {
    CREATE_SESSION4args {
        csa_clientid: clientid,
        csa_sequence: sequence,
        csa_flags: 0,
        csa_fore_chan_attrs: fore_channel_attrs(),
        csa_back_chan_attrs: back_channel_attrs(),
        csa_cb_program: 0,
        csa_sec_parms: CREATE_SESSION4args__bindgen_ty_1 {
            csa_sec_parms_len: 0,
            csa_sec_parms_val: std::ptr::null_mut(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmed_channel_must_support_the_first_session_compound() {
        let mut fore = fore_channel_attrs();
        fore.ca_maxoperations = 2;
        fore.ca_maxrequests = 1;
        fore.ca_maxrequestsize = 132;
        fore.ca_maxresponsesize = 104;
        validate_fore_channel(&fore).unwrap();
        for (requests, operations, request_size, response_size) in [
            (0, 2, 4096, 4096),
            (1, 0, 4096, 4096),
            (1, 1, 4096, 4096),
            (1, 2, 0, 4096),
            (1, 2, fore.ca_maxrequestsize - 1, 4096),
            (1, 2, 4096, 0),
            (1, 2, 4096, fore.ca_maxresponsesize - 1),
        ] {
            let invalid = channel_attrs4 {
                ca_maxrequests: requests,
                ca_maxoperations: operations,
                ca_maxrequestsize: request_size,
                ca_maxresponsesize: response_size,
                ..fore
            };
            assert_eq!(
                validate_fore_channel(&invalid).unwrap_err().transport_kind,
                Some(vfsi_core::TransportKind::InvalidReply)
            );
        }
    }

    fn minor_mismatch() -> RpcError {
        RpcError::op(0, nfsstat4_NFS4ERR_MINOR_VERS_MISMATCH)
    }

    #[test]
    fn generated_verifiers_are_unique_for_distinct_requests() {
        let verifiers: std::collections::HashSet<_> = (0..1024).map(|_| make_verifier()).collect();
        assert_eq!(verifiers.len(), 1024);
    }

    #[test]
    fn concurrent_implicit_client_owners_are_distinct() {
        let workers = std::thread::scope(|scope| {
            let jobs: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        (0..1024)
                            .map(|_| generated_client_owner())
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            jobs.into_iter()
                .flat_map(|job| job.join().unwrap())
                .collect::<std::collections::HashSet<_>>()
        });
        assert_eq!(workers.len(), 8 * 1024);
    }

    #[test]
    fn compound_failure_preserves_executed_prefix_position() {
        let ok = nfsstat4_NFS4_OK;
        for status in [nfsstat4_NFS4ERR_RESOURCE, nfsstat4_NFS4ERR_MOVED] {
            assert_eq!(
                first_compound_failure(status, [ok, ok, ok, status].into_iter()),
                Some((3, status))
            );
            assert_eq!(
                first_compound_failure(status, std::iter::empty()),
                Some((0, status))
            );
        }
        assert_eq!(first_compound_failure(ok, [ok, ok].into_iter()), None);
    }

    #[test]
    fn linux_nfsd_implementation_id_is_recognized_conservatively() {
        use std::ffi::CString;

        let reply_for = |domain: &str, name: &str| {
            let domain = CString::new(domain).unwrap();
            let name = CString::new(name).unwrap();
            let mut implementation = Box::new(nfs_impl_id4 {
                nii_domain: utf8str_cis {
                    utf8string_len: domain.as_bytes().len() as u32,
                    utf8string_val: domain.as_ptr() as *mut c_char,
                },
                nii_name: utf8str_cs {
                    utf8string_len: name.as_bytes().len() as u32,
                    utf8string_val: name.as_ptr() as *mut c_char,
                },
                // SAFETY: nfstime4 is a plain C data structure; all-zero is
                // its unused placeholder for this identity check.
                nii_date: unsafe { std::mem::zeroed() },
            });
            // SAFETY: EXCHANGE_ID4resok is a plain C data structure; only the
            // implementation-id field is read by this test.
            let mut reply = unsafe { std::mem::zeroed::<EXCHANGE_ID4resok>() };
            reply.eir_server_impl_id.eir_server_impl_id_len = 1;
            reply.eir_server_impl_id.eir_server_impl_id_val = &mut *implementation;
            (reply, domain, name, implementation)
        };

        let (reply, _domain, _name, _implementation) = reply_for("kernel.org", "Linux 6.8.0");
        assert!(is_linux_nfsd(&reply));

        let (reply, _domain, _name, _implementation) =
            reply_for("kernel.org", "Linux 6.8.0 (custom)");
        assert!(is_linux_nfsd(&reply));

        for (domain, name) in [
            ("kernel.org", "Linux"),
            ("kernel.org", "linux 6.8.0"),
            ("example.org", "Linux 6.8.0"),
            ("kernel.org.extra", "Linux 6.8.0"),
        ] {
            let (reply, _domain, _name, _implementation) = reply_for(domain, name);
            assert!(!is_linux_nfsd(&reply), "{domain} {name}");
        }

        let (mut reply, _domain, _name, _implementation) = reply_for("kernel.org", "Linux 6.8.0");
        reply.eir_server_impl_id.eir_server_impl_id_len = 0;
        assert!(!is_linux_nfsd(&reply));
        reply.eir_server_impl_id.eir_server_impl_id_len = 2;
        assert!(!is_linux_nfsd(&reply));
    }

    #[test]
    fn negotiate_minor_prefers_v42_and_falls_back_to_v41() {
        let mut attempts = Vec::new();
        let result = negotiate_minor(|minor| {
            attempts.push(minor);
            if minor == PREFERRED_MINOR_VERSION {
                Err(minor_mismatch())
            } else {
                Ok(minor)
            }
        })
        .unwrap();
        assert_eq!(attempts, vec![2, 1]);
        assert_eq!(result, 1);
    }

    #[test]
    fn negotiate_minor_does_not_retry_on_other_errors() {
        for status in [nfsstat4_NFS4ERR_IO, nfsstat4_NFS4ERR_MOVED] {
            let mut attempts = Vec::new();
            let error = negotiate_minor(|minor| -> RpcResult<u32> {
                attempts.push(minor);
                Err(RpcError::op(0, status))
            })
            .unwrap_err();
            assert_eq!(attempts, vec![2]);
            assert_eq!(error.status, status);
        }
    }

    #[test]
    fn negotiation_stops_after_the_preferred_version_succeeds() {
        let mut attempts = Vec::new();
        negotiate_minor(|minor| {
            attempts.push(minor);
            Ok(())
        })
        .unwrap();
        assert_eq!(attempts, vec![PREFERRED_MINOR_VERSION]);
    }

    #[test]
    fn create_session_advertises_only_a_minimal_backchannel() {
        let args = create_session_args(7);
        assert_eq!(args.csa_clientid, 7);
        // No callback program means this client never services callbacks.
        assert_eq!(args.csa_cb_program, 0);
        // A CB_COMPOUND needs CB_SEQUENCE plus an operation, and the server
        // rejects a smaller offer with NFS4ERR_TOOSMALL, so this is the
        // minimum interoperable capacity rather than a real callback promise.
        assert_eq!(args.csa_back_chan_attrs.ca_maxoperations, 2);
        assert_eq!(args.csa_back_chan_attrs.ca_maxrequests, 1);
        // The fore channel keeps the negotiated request/operation budget.
        assert_eq!(args.csa_fore_chan_attrs.ca_maxrequests, 256);
        assert_eq!(args.csa_fore_chan_attrs.ca_maxoperations, 256);
    }
}

#[cfg(test)]
mod identity_tests;
