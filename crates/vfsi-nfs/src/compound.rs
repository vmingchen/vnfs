//! COMPOUND4 request building and reply handling.

// bindgen emits lowercase constants (e.g. nfs_opnum4_NFS4_OP_READ) that we
// must match against; silence the style lint for those patterns.
#![allow(non_upper_case_globals)]

use std::cell::{Cell, RefCell};
use std::os::raw::{c_char, c_void};

use nfsv41_sys::*;

use crate::rpc::{NFSPROC4_COMPOUND, RpcClient};
use vfsi_core::{RpcError, RpcResult};

// These opcodes have no union payload on the wire. Initializing an unused
// integer member is sufficient; the codec reads only the operation tag.
fn no_arg_operation(argop: nfs_opnum4) -> nfs_argop4 {
    nfs_argop4 {
        argop,
        nfs_argop4_u: nfs_argop4__bindgen_ty_1 {
            opaccess: ACCESS4args { access: 0 },
        },
    }
}

/// NOCREATE has no union payload; initialize an unused verifier safely.
pub(crate) fn no_create_how() -> openflag4 {
    openflag4 {
        opentype: opentype4_OPEN4_NOCREATE,
        openflag4_u: openflag4__bindgen_ty_1 {
            how: createhow4 {
                mode: createmode4_EXCLUSIVE4,
                createhow4_u: createhow4__bindgen_ty_1 { createverf: [0; 8] },
            },
        },
    }
}

fn empty_response(status: nfsstat4) -> COMPOUND4res {
    COMPOUND4res {
        status,
        tag: utf8string {
            utf8string_len: 0,
            utf8string_val: std::ptr::null_mut(),
        },
        resarray: COMPOUND4res__bindgen_ty_1 {
            resarray_len: 0,
            resarray_val: std::ptr::null_mut(),
        },
    }
}

thread_local! {
    // XDR requires word-aligned storage. Reuse it so the preflight does not
    // allocate a request-sized buffer for every compound.
    static SIZE_SCRATCH: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
}

#[cfg(test)]
#[test]
fn compound_preflight_survives_late_thread_local_client_cleanup() {
    struct LateClient;
    impl Drop for LateClient {
        fn drop(&mut self) {
            assert!(
                SIZE_SCRATCH.try_with(|_| ()).is_err(),
                "exercise destroyed scratch"
            );
            let mut compound = Compound::new();
            compound.putrootfh();
            assert!(compound.encoded_len_up_to(1024).unwrap().is_some());
            compound_stats_record(&compound.args, None);
        }
    }
    thread_local! { static CLIENT: RefCell<Option<LateClient>> = const { RefCell::new(None) }; }
    std::thread::spawn(|| {
        CLIENT.with(|value| *value.borrow_mut() = Some(LateClient));
        SIZE_SCRATCH.with(|value| value.borrow_mut().resize(1024, 0));
    })
    .join()
    .unwrap();
}

/// XDR size of the mandatory SEQUENCE argop: op number, session ID, three
/// u32 fields, and the cache-this flag. This is added before Session inserts
/// the operation so builders can preflight without mutating their compound.
pub(crate) const SEQUENCE_XDR_BYTES: usize = 36;

struct EncodedCompound {
    args: *mut COMPOUND4args,
    count_bytes: bool,
    bytes: u64,
}

unsafe extern "C" fn wrap_compound4args(xdrs: *mut libntirpc_sys::XDR, objp: *mut c_void) -> bool {
    // SAFETY: the synchronous RPC owns a live EncodedCompound until the codec
    // finishes; the XDR stream and its operation table are initialized by ntirpc.
    let (request, position) = unsafe {
        let request = &mut *objp.cast::<EncodedCompound>();
        let position = if request.count_bytes && (*xdrs).x_op == libntirpc_sys::xdr_op_XDR_ENCODE {
            (*(*xdrs).x_ops).x_getpostn
        } else {
            None
        };
        (request, position)
    };
    // XDR_GETPOS works across scatter/gather segments, unlike pointer subtraction.
    // SAFETY: the function pointer belongs to the initialized live stream.
    let start = position.map(|get| unsafe { get(xdrs) });
    // SAFETY: RpcClient invokes this wrapper only with live objects of the matching
    // generated COMPOUND type and ABI-compatible XDR stream.
    let encoded = unsafe { xdr_wrap_COMPOUND4args(xdrs.cast(), request.args) };
    if encoded && let (Some(get), Some(start)) = (position, start) {
        // SAFETY: the same initialized stream remains live after encoding.
        let end = unsafe { get(xdrs) };
        request.bytes += u64::from(end.saturating_sub(start));
    }
    encoded
}

unsafe extern "C" fn wrap_compound4res(xdrs: *mut libntirpc_sys::XDR, objp: *mut c_void) -> bool {
    // SAFETY: RpcClient invokes this wrapper only with live objects of the matching
    // generated COMPOUND type and ABI-compatible XDR stream.
    unsafe { xdr_wrap_COMPOUND4res(xdrs as *mut nfsv41_sys::XDR, objp as *mut COMPOUND4res) }
}

/// A COMPOUND4args under construction. Owns backing buffers for every
/// variable-length field (names, owner ids, data) referenced by the ops.
pub struct Compound {
    pub args: COMPOUND4args,
    ops: Vec<nfs_argop4>,
    cache_reply: bool,
    // Each fixed payload owns its allocation, so growing this list preserves
    // the pointers installed in the wire operations.
    keep: Vec<Box<[u8]>>,
    tag_index: Option<usize>,
    invalid_name: Option<usize>,
    named_open: bool,
    opens: bool,
    // Reuse a builder's final XDR preflight at dispatch, but never after a
    // change to the compound's operations or backing data.
    size_check: Cell<Option<(usize, Option<usize>)>>,
}

impl Default for Compound {
    fn default() -> Self {
        Self::new()
    }
}

impl Compound {
    pub fn new() -> Compound {
        Compound {
            args: COMPOUND4args {
                tag: utf8string {
                    utf8string_len: 0,
                    utf8string_val: std::ptr::null_mut(),
                },
                minorversion: 1,
                argarray: COMPOUND4args__bindgen_ty_1 {
                    argarray_len: 0,
                    argarray_val: std::ptr::null_mut(),
                },
            },
            ops: Vec::new(),
            cache_reply: false,
            keep: Vec::new(),
            tag_index: None,
            invalid_name: None,
            named_open: false,
            opens: false,
            size_check: Cell::new(None),
        }
    }

    fn push(&mut self, op: nfs_argop4) {
        self.size_check.set(None);
        self.ops.push(op);
    }

    fn insert0(&mut self, op: nfs_argop4) {
        self.size_check.set(None);
        self.invalid_name = self.invalid_name.map(|index| index + 1);
        self.ops.insert(0, op);
    }

    /// Number of operations currently in the request (before Session adds
    /// the mandatory SEQUENCE operation).
    pub(crate) fn op_count(&self) -> usize {
        self.ops.len()
    }

    /// A lost reply can hide an OPEN stateid, including for CLAIM_FH.
    pub(crate) fn has_open(&self) -> bool {
        self.opens
    }

    /// Named OPEN needs GETFH to establish an exact cleanup operand.
    pub(crate) fn has_named_open(&self) -> bool {
        self.named_open
    }

    /// Called only on a failed reply. Every in-tree named OPEN builder follows
    /// OPEN with GETFH, so successful compounds need no extra reply scan.
    pub(crate) fn has_unaddressed_open(&self, reply: &CompoundRes) -> bool {
        let mut pending = false;
        for (index, request) in self.ops.iter().take(reply.nops()).enumerate() {
            if reply.op_status(index) != nfsstat4_NFS4_OK {
                break;
            }
            match reply.op(index).resop {
                nfs_opnum4_NFS4_OP_OPEN => {
                    if pending {
                        return true;
                    }
                    // Session prepends SEQUENCE to this builder before sending;
                    // the validated request and reply indices therefore match.
                    // SAFETY: the request opcode is OPEN, as validated against
                    // the reply; the builder initialized its matching union arm.
                    let claim = unsafe { request.nfs_argop4_u.opopen.claim.claim };
                    pending = !matches!(
                        claim,
                        open_claim_type4_CLAIM_FH
                            | open_claim_type4_CLAIM_DELEG_CUR_FH
                            | open_claim_type4_CLAIM_DELEG_PREV_FH
                    );
                }
                nfs_opnum4_NFS4_OP_GETFH | nfs_opnum4_NFS4_OP_CLOSE => pending = false,
                nfs_opnum4_NFS4_OP_PUTFH
                | nfs_opnum4_NFS4_OP_PUTROOTFH
                | nfs_opnum4_NFS4_OP_PUTPUBFH
                | nfs_opnum4_NFS4_OP_LOOKUP
                | nfs_opnum4_NFS4_OP_LOOKUPP
                | nfs_opnum4_NFS4_OP_RESTOREFH
                | nfs_opnum4_NFS4_OP_CREATE
                    if pending =>
                {
                    return true;
                }
                _ => {}
            }
        }
        pending
    }

    /// Encode the actual COMPOUND arguments into bounded scratch space.
    /// `None` means the XDR representation cannot fit `limit` bytes. The
    /// caller accounts separately for the RPC/authentication envelope.
    pub(crate) fn encoded_len_up_to(&self, limit: usize) -> RpcResult<Option<usize>> {
        self.validate_names()?;
        if let Some((checked_limit, result)) = self.size_check.get()
            && checked_limit == limit
        {
            return Ok(result);
        }
        if self
            .keep
            .iter()
            .any(|bytes| bytes.len() > u32::MAX as usize)
        {
            return Ok(None);
        }
        if limit == 0 {
            return Ok(None);
        }
        let limit = limit.min(u32::MAX as usize) & !3;
        if limit < 4 {
            return Ok(None);
        }
        let mut args = COMPOUND4args {
            tag: self.args.tag,
            minorversion: self.args.minorversion,
            argarray: COMPOUND4args__bindgen_ty_1 {
                argarray_len: self.ops.len() as u32,
                argarray_val: self.ops.as_ptr() as *mut nfs_argop4,
            },
        };
        let mut encode = |scratch: &mut Vec<u32>| {
            let payload = self
                .keep
                .iter()
                .fold(0usize, |total, bytes| total.saturating_add(bytes.len()));
            let estimate = payload
                .saturating_add(self.ops.len().saturating_mul(128))
                .saturating_add(64);
            let mut capacity = estimate.max(1024).min(limit);
            loop {
                scratch.resize(capacity.div_ceil(4), 0);
                // SAFETY: XDR is a C aggregate of integers, raw pointers and nullable
                // callbacks, valid when zeroed before xdrmem_ncreate initializes it.
                let mut xdr: XDR = unsafe { std::mem::zeroed() };
                // SAFETY: the word-aligned scratch buffer stays allocated for the
                // synchronous encoder; all argument payloads are owned by the live
                // Compound builder.
                let encoded = unsafe {
                    xdrmem_ncreate(
                        &mut xdr,
                        scratch.as_mut_ptr().cast::<c_char>(),
                        capacity as u32,
                        xdr_op_XDR_ENCODE,
                    );
                    xdr_wrap_COMPOUND4args(&mut xdr, &mut args)
                };
                if encoded {
                    // The initialized memory XDR stream keeps both cursor pointers
                    // within the same live scratch allocation.
                    let size = xdr.x_data.addr() - xdr.x_v.vio_base.addr();
                    return Ok(Some(size));
                }
                if capacity >= limit {
                    return Ok(None);
                }
                capacity = capacity.saturating_mul(2).min(limit);
            }
        };
        // A client held in application TLS may close after our scratch buffer
        // was destroyed. Mandatory preflight still runs with local storage.
        let result = match SIZE_SCRATCH.try_with(|scratch| encode(&mut scratch.borrow_mut())) {
            Ok(result) => result?,
            Err(_) => encode(&mut Vec::new())?,
        };
        self.size_check.set(Some((limit, result)));
        Ok(result)
    }

    // Only pathname fields forbid NUL. Owner IDs and file data are opaque.
    fn keep_name(&mut self, bytes: &[u8]) -> (*mut c_char, u32) {
        if bytes.contains(&0) {
            self.invalid_name.get_or_insert(self.ops.len());
        }
        self.keep(bytes)
    }

    fn validate_names(&self) -> RpcResult<()> {
        match self.invalid_name {
            Some(index) => Err(RpcError::op(index, nfsstat4_NFS4ERR_INVAL)),
            None => Ok(()),
        }
    }

    fn keep(&mut self, bytes: &[u8]) -> (*mut c_char, u32) {
        self.size_check.set(None);
        let buf = Box::<[u8]>::from(bytes);
        let ptr = buf.as_ptr() as *mut c_char;
        let len = buf.len() as u32;
        self.keep.push(buf);
        (ptr, len)
    }

    /// Build a bitmap4 whose bit `a` is set for every FATTR4 attribute id in
    /// `attrs` (ids must be in increasing order for the wire format).
    fn bitmap(attrs: &[u32]) -> bitmap4 {
        let mut map = [0u32; 3];
        for &a in attrs {
            let word = (a / 32) as usize;
            let bit = a % 32;
            map[word] |= 1 << bit;
        }
        let mut len = 0;
        for (i, &w) in map.iter().enumerate() {
            if w != 0 {
                len = (i + 1) as u32;
            }
        }
        bitmap4 {
            bitmap4_len: len,
            map,
        }
    }

    pub fn tag(&mut self, tag: &[u8]) {
        let (ptr, len) = self.keep(tag);
        self.tag_index = Some(self.keep.len() - 1);
        self.args.tag = utf8string {
            utf8string_len: len,
            utf8string_val: ptr,
        };
    }

    pub(crate) fn tag_bytes(&self) -> &[u8] {
        self.tag_index.map_or(b"", |index| &self.keep[index])
    }

    pub(crate) fn putfh(&mut self, fh: &nfs_fh4) {
        let op = nfs_argop4 {
            argop: nfs_opnum4_NFS4_OP_PUTFH,
            nfs_argop4_u: nfs_argop4__bindgen_ty_1 {
                opputfh: PUTFH4args { object: *fh },
            },
        };
        self.push(op);
    }

    pub fn putrootfh(&mut self) {
        let op = no_arg_operation(nfs_opnum4_NFS4_OP_PUTROOTFH);
        self.push(op);
    }

    pub fn getfh(&mut self) {
        let op = no_arg_operation(nfs_opnum4_NFS4_OP_GETFH);
        self.push(op);
    }

    pub fn lookup(&mut self, name: &[u8]) {
        let (ptr, len) = self.keep_name(name);
        let op = nfs_argop4 {
            argop: nfs_opnum4_NFS4_OP_LOOKUP,
            nfs_argop4_u: nfs_argop4__bindgen_ty_1 {
                oplookup: LOOKUP4args {
                    objname: utf8string {
                        utf8string_len: len,
                        utf8string_val: ptr,
                    },
                },
            },
        };
        self.push(op);
    }

    pub fn sequence(
        &mut self,
        sessionid: &sessionid4,
        seqid: u32,
        slotid: u32,
        highest_slotid: u32,
    ) {
        let op = nfs_argop4 {
            argop: nfs_opnum4_NFS4_OP_SEQUENCE,
            nfs_argop4_u: nfs_argop4__bindgen_ty_1 {
                opsequence: SEQUENCE4args {
                    sa_sessionid: *sessionid,
                    sa_sequenceid: seqid,
                    sa_slotid: slotid,
                    sa_highest_slotid: highest_slotid,
                    sa_cachethis: 0,
                },
            },
        };
        self.push(op);
    }

    pub(crate) fn open(&mut self, args: OPEN4args) {
        self.opens = true;
        self.named_open |= !matches!(
            args.claim.claim,
            open_claim_type4_CLAIM_FH
                | open_claim_type4_CLAIM_DELEG_CUR_FH
                | open_claim_type4_CLAIM_DELEG_PREV_FH
        );
        let op = nfs_argop4 {
            argop: nfs_opnum4_NFS4_OP_OPEN,
            nfs_argop4_u: nfs_argop4__bindgen_ty_1 { opopen: args },
        };
        self.push(op);
    }

    /// Build a CLAIM_NULL OPEN with the given owner and filename.
    #[allow(clippy::too_many_arguments)]
    pub fn open_claim_null(
        &mut self,
        seqid: u32,
        share_access: u32,
        share_deny: u32,
        clientid: clientid4,
        owner_name: &[u8],
        openhow: openflag4,
        claim_file: &[u8],
    ) {
        let (own_ptr, own_len) = self.keep(owner_name);
        let (file_ptr, file_len) = self.keep_name(claim_file);
        self.open(OPEN4args {
            seqid,
            share_access,
            share_deny,
            owner: state_owner4 {
                clientid,
                owner: state_owner4__bindgen_ty_1 {
                    owner_len: own_len,
                    owner_val: own_ptr,
                },
            },
            openhow,
            claim: open_claim4 {
                claim: open_claim_type4_CLAIM_NULL,
                open_claim4_u: open_claim4__bindgen_ty_1 {
                    file: utf8string {
                        utf8string_len: file_len,
                        utf8string_val: file_ptr,
                    },
                },
            },
        });
    }

    /// OPEN the current regular-file handle without looking up a saved name
    /// or performing create/truncate effects (RFC 8881 section 18.16).
    pub fn open_claim_fh(&mut self, access: u32, clientid: clientid4, owner_name: &[u8]) {
        let (own_ptr, own_len) = self.keep(owner_name);
        self.open(OPEN4args {
            seqid: 0,
            share_access: access,
            share_deny: OPEN4_SHARE_DENY_NONE,
            owner: state_owner4 {
                clientid,
                owner: state_owner4__bindgen_ty_1 {
                    owner_len: own_len,
                    owner_val: own_ptr,
                },
            },
            openhow: no_create_how(),
            claim: open_claim4 {
                claim: open_claim_type4_CLAIM_FH,
                open_claim4_u: open_claim4__bindgen_ty_1 {
                    file: utf8string {
                        utf8string_len: 0,
                        utf8string_val: std::ptr::null_mut(),
                    },
                },
            },
        });
    }

    /// Like [`open_claim_null`](Self::open_claim_null) but with an
    /// `OPEN4_CREATE`/`UNCHECKED4` openhow carrying a creation mode and/or a
    /// `size=0` truncation in its createattrs. The mode is applied by the
    /// server only when the file is created; `size=0` also truncates an
    /// existing file (the NFSv4.1 equivalent of `O_TRUNC`, RFC 8881
    /// §18.16.3).
    #[allow(clippy::too_many_arguments)]
    pub fn open_claim_null_create_mode(
        &mut self,
        seqid: u32,
        share_access: u32,
        share_deny: u32,
        clientid: clientid4,
        owner_name: &[u8],
        claim_file: &[u8],
        mode: Option<u32>,
        truncate: bool,
    ) {
        let mut map = [0u32; 3];
        let mut vals = Vec::with_capacity(12);
        // Attribute values follow the bitmap in increasing attribute-id order:
        // FATTR4_SIZE (word 0) before FATTR4_MODE (word 1).
        if truncate {
            map[0] |= 1 << (FATTR4_SIZE % 32);
            vals.extend_from_slice(&0u64.to_be_bytes());
        }
        if let Some(mode) = mode {
            map[1] |= 1 << (FATTR4_MODE % 32);
            vals.extend_from_slice(&mode.to_be_bytes());
        }
        let bitmap_len = if map[2] != 0 {
            3
        } else if map[1] != 0 {
            2
        } else if map[0] != 0 {
            1
        } else {
            0
        };
        let (vptr, vlen) = self.keep(&vals);
        let openhow = openflag4 {
            opentype: opentype4_OPEN4_CREATE,
            openflag4_u: openflag4__bindgen_ty_1 {
                how: createhow4 {
                    mode: createmode4_UNCHECKED4,
                    createhow4_u: createhow4__bindgen_ty_1 {
                        createattrs: fattr4 {
                            attrmask: bitmap4 {
                                bitmap4_len: bitmap_len,
                                map,
                            },
                            attr_vals: attrlist4 {
                                attrlist4_len: vlen,
                                attrlist4_val: vptr,
                            },
                        },
                    },
                },
            },
        };
        self.open_claim_null(
            seqid,
            share_access,
            share_deny,
            clientid,
            owner_name,
            openhow,
            claim_file,
        );
    }

    pub fn read(&mut self, stateid: &stateid4, offset: u64, count: u32) {
        let op = nfs_argop4 {
            argop: nfs_opnum4_NFS4_OP_READ,
            nfs_argop4_u: nfs_argop4__bindgen_ty_1 {
                opread: READ4args {
                    stateid: *stateid,
                    offset,
                    count,
                },
            },
        };
        self.push(op);
    }

    pub fn write(&mut self, stateid: &stateid4, offset: u64, stable: u32, data: &[u8]) {
        let (ptr, len) = self.keep(data);
        let op = nfs_argop4 {
            argop: nfs_opnum4_NFS4_OP_WRITE,
            nfs_argop4_u: nfs_argop4__bindgen_ty_1 {
                opwrite: WRITE4args {
                    stateid: *stateid,
                    offset,
                    stable,
                    data: WRITE4args__bindgen_ty_1 {
                        data_len: len,
                        data_val: ptr,
                    },
                },
            },
        };
        self.push(op);
    }

    pub(crate) fn commit(&mut self, offset: u64, count: u32) {
        self.push(nfs_argop4 {
            argop: nfs_opnum4_NFS4_OP_COMMIT,
            nfs_argop4_u: nfs_argop4__bindgen_ty_1 {
                opcommit: COMMIT4args { offset, count },
            },
        });
    }

    /// NFSv4.2 COPY. The saved filehandle is the source and the current
    /// filehandle is the destination.
    pub fn copy(
        &mut self,
        src_stateid: &stateid4,
        dst_stateid: &stateid4,
        src_offset: u64,
        dst_offset: u64,
        count: u64,
    ) {
        let op = nfs_argop4 {
            argop: nfs_opnum4_NFS4_OP_COPY,
            nfs_argop4_u: nfs_argop4__bindgen_ty_1 {
                opcopy: COPY4args {
                    ca_src_stateid: *src_stateid,
                    ca_dst_stateid: *dst_stateid,
                    ca_src_offset: src_offset,
                    ca_dst_offset: dst_offset,
                    ca_count: count,
                    ca_consecutive: 1,
                    ca_synchronous: 1,
                    ca_source_server_len: 0,
                    ca_source_server_val: std::ptr::null_mut(),
                },
            },
        };
        self.push(op);
    }

    pub(crate) fn copy_notify(&mut self, id: stateid4, dest: std::net::SocketAddr) {
        let netid = if dest.is_ipv4() {
            b"tcp\0".as_slice()
        } else {
            b"tcp6\0".as_slice()
        };
        let uaddr = format!("{}.{}.{}\0", dest.ip(), dest.port() >> 8, dest.port() & 255);
        let addr = netaddr4 {
            r_netid: self.keep(netid).0,
            r_addr: self.keep(uaddr.as_bytes()).0,
        };
        self.cache_reply = true;
        self.push(nfs_argop4 {
            argop: nfs_opnum4_NFS4_OP_COPY_NOTIFY,
            nfs_argop4_u: nfs_argop4__bindgen_ty_1 {
                opoffload_notify: COPY_NOTIFY4args {
                    cna_stateid: id,
                    cna_type: netloc_type4_NL4_NETADDR,
                    __bindgen_anon_1: COPY_NOTIFY4args__bindgen_ty_1 { cna_addr: addr },
                },
            },
        });
    }

    // The caller retains the entire decoded notification until dispatch ends.
    pub(crate) unsafe fn remote_source(&mut self, grant: &COPY_NOTIFY4res) {
        let op = self.ops.last_mut().unwrap();
        assert_eq!(op.argop, nfs_opnum4_NFS4_OP_COPY);
        // SAFETY: this is the COPY just appended by the compound builder.
        let copy = unsafe { &mut op.nfs_argop4_u.opcopy };
        copy.ca_src_stateid = grant.cnr_stateid;
        copy.ca_source_server_len = grant.cnr_source_server_len;
        copy.ca_source_server_val = grant.cnr_source_server_val;
        self.cache_reply = true;
    }

    pub(crate) fn offload_cancel(&mut self, id: stateid4) {
        self.cache_reply = true;
        self.push(nfs_argop4 {
            argop: nfs_opnum4_NFS4_OP_OFFLOAD_CANCEL,
            nfs_argop4_u: nfs_argop4__bindgen_ty_1 {
                opoffload_cancel: OFFLOAD_CANCEL4args { oca_stateid: id },
            },
        });
    }

    pub fn close(&mut self, seqid: u32, stateid: &stateid4) {
        let op = nfs_argop4 {
            argop: nfs_opnum4_NFS4_OP_CLOSE,
            nfs_argop4_u: nfs_argop4__bindgen_ty_1 {
                opclose: CLOSE4args {
                    seqid,
                    open_stateid: *stateid,
                },
            },
        };
        self.push(op);
    }

    pub(crate) fn exchange_id(&mut self, args: EXCHANGE_ID4args) {
        let op = nfs_argop4 {
            argop: nfs_opnum4_NFS4_OP_EXCHANGE_ID,
            nfs_argop4_u: nfs_argop4__bindgen_ty_1 {
                opexchange_id: args,
            },
        };
        self.push(op);
    }

    pub(crate) fn create_session(&mut self, args: CREATE_SESSION4args) {
        let op = nfs_argop4 {
            argop: nfs_opnum4_NFS4_OP_CREATE_SESSION,
            nfs_argop4_u: nfs_argop4__bindgen_ty_1 {
                opcreate_session: args,
            },
        };
        self.push(op);
    }

    pub fn reclaim_complete(&mut self) {
        let op = nfs_argop4 {
            argop: nfs_opnum4_NFS4_OP_RECLAIM_COMPLETE,
            nfs_argop4_u: nfs_argop4__bindgen_ty_1 {
                opreclaim_complete: RECLAIM_COMPLETE4args { rca_one_fs: 0 },
            },
        };
        self.push(op);
    }

    /// Encoded values stay owned by this compound until the RPC completes.
    pub(crate) fn mode_attributes(&mut self, mode: Option<u32>) -> fattr4 {
        let mut attributes = fattr4 {
            attrmask: bitmap4 {
                bitmap4_len: 0,
                map: [0; 3],
            },
            attr_vals: attrlist4 {
                attrlist4_len: 0,
                attrlist4_val: std::ptr::null_mut(),
            },
        };
        if let Some(mode) = mode {
            let (ptr, len) = self.keep(&(mode & 0o7777).to_be_bytes());
            attributes.attrmask.bitmap4_len = 2;
            attributes.attrmask.map[1] = 1 << (FATTR4_MODE % 32);
            attributes.attr_vals.attrlist4_len = len;
            attributes.attr_vals.attrlist4_val = ptr;
        }
        attributes
    }

    /// CREATE a new object below the current directory. `ftype` is the object
    /// type (e.g. NF4DIR for mkdir, NF4LNK for a symlink); when it is NF4LNK,
    /// `linkdata` is the symlink target. This is the single NFSv4 op that
    /// implements the high-level mkdir / symlink calls.
    pub fn create(
        &mut self,
        name: &[u8],
        ftype: nfs_ftype4,
        linkdata: Option<&[u8]>,
        mode: Option<u32>,
    ) {
        let attributes = self.mode_attributes(mode);
        let (nptr, nlen) = self.keep_name(name);
        let objtype = match linkdata {
            Some(target) => {
                let (tptr, tlen) = self.keep_name(target);
                createtype4 {
                    type_: nfs_ftype4_NF4LNK,
                    createtype4_u: createtype4__bindgen_ty_1 {
                        linkdata: utf8string {
                            utf8string_len: tlen,
                            utf8string_val: tptr,
                        },
                    },
                }
            }
            None => createtype4 {
                type_: ftype,
                createtype4_u: if matches!(ftype, nfs_ftype4_NF4BLK | nfs_ftype4_NF4CHR) {
                    createtype4__bindgen_ty_1 {
                        devdata: specdata4 {
                            specdata1: 0,
                            specdata2: 0,
                        },
                    }
                } else {
                    createtype4__bindgen_ty_1 {
                        linkdata: utf8string {
                            utf8string_len: 0,
                            utf8string_val: std::ptr::null_mut(),
                        },
                    }
                },
            },
        };
        let op = nfs_argop4 {
            argop: nfs_opnum4_NFS4_OP_CREATE,
            nfs_argop4_u: nfs_argop4__bindgen_ty_1 {
                opcreate: CREATE4args {
                    objtype,
                    objname: utf8string {
                        utf8string_len: nlen,
                        utf8string_val: nptr,
                    },
                    createattrs: attributes,
                },
            },
        };
        self.push(op);
    }

    /// READLINK the current object (no arguments).
    pub fn readlink(&mut self) {
        let op = no_arg_operation(nfs_opnum4_NFS4_OP_READLINK);
        self.push(op);
    }

    /// GETATTR the current object for the given FATTR4 attribute ids.
    pub fn getattr(&mut self, attrs: &[u32]) {
        let op = nfs_argop4 {
            argop: nfs_opnum4_NFS4_OP_GETATTR,
            nfs_argop4_u: nfs_argop4__bindgen_ty_1 {
                opgetattr: GETATTR4args {
                    attr_request: Self::bitmap(attrs),
                },
            },
        };
        self.push(op);
    }

    /// Stop a compound when the current object's selected attributes match.
    /// Used internally to guard a following SETATTR without a separate round trip.
    pub(crate) fn nverify_type(&mut self, expected: nfs_ftype4) {
        let values = expected.to_be_bytes();
        let (value_ptr, value_len) = self.keep(&values);
        let op = nfs_argop4 {
            argop: nfs_opnum4_NFS4_OP_NVERIFY,
            nfs_argop4_u: nfs_argop4__bindgen_ty_1 {
                opnverify: NVERIFY4args {
                    obj_attributes: fattr4 {
                        attrmask: Self::bitmap(&[FATTR4_TYPE]),
                        attr_vals: attrlist4 {
                            attrlist4_len: value_len,
                            attrlist4_val: value_ptr,
                        },
                    },
                },
            },
        };
        self.push(op);
    }

    /// SETATTR mode and/or size on the current object. A None value leaves the
    /// corresponding attribute unchanged. Uses the zero stateid (current
    /// state).
    pub fn setattr(&mut self, mode: Option<u32>, size: Option<u64>) {
        self.setattr_with_stateid(
            mode,
            size,
            &stateid4 {
                seqid: 0,
                other: [0; 12],
            },
        );
    }

    /// Like [`setattr`](Self::setattr) but with an explicit stateid. In a
    /// compound that already OPENed the file, pass the special "current"
    /// stateid (seqid 1, other zeros) so the server resolves it to the open
    /// state without invalidating the compound's current-stateid tracking
    /// (the all-0 stateid marks it invalid, breaking a later special-stateid
    /// CLOSE on Ganesha).
    pub fn setattr_with_stateid(
        &mut self,
        mode: Option<u32>,
        size: Option<u64>,
        stateid: &stateid4,
    ) {
        self.setattr_values(mode, size, None, None, stateid);
    }

    /// SETATTR mode, size, and/or access/modify timestamps. Timestamp tuples
    /// are `(seconds_since_unix_epoch, nanoseconds)` and use
    /// SET_TO_CLIENT_TIME4.
    pub fn setattr_values(
        &mut self,
        mode: Option<u32>,
        size: Option<u64>,
        atime: Option<(i64, u32)>,
        mtime: Option<(i64, u32)>,
        stateid: &stateid4,
    ) {
        self.setattr_ownership(mode, size, (None, None), atime, mtime, stateid);
    }

    /// SETATTR including numeric owner and group identities.
    pub fn setattr_ownership(
        &mut self,
        mode: Option<u32>,
        size: Option<u64>,
        ownership: (Option<u32>, Option<u32>),
        atime: Option<(i64, u32)>,
        mtime: Option<(i64, u32)>,
        stateid: &stateid4,
    ) {
        let mut map = [0u32; 3];
        let mut vals: Vec<u8> = Vec::new();
        // Attribute values must be encoded in ascending attribute-number
        // order, matching the bitmap rather than the caller's field order.
        if let Some(s) = size {
            map[0] |= 1 << (FATTR4_SIZE % 32);
            vals.extend_from_slice(&s.to_be_bytes());
        }
        if let Some(m) = mode {
            map[1] |= 1 << (FATTR4_MODE % 32);
            vals.extend_from_slice(&m.to_be_bytes());
        }
        for (attribute, identity) in [
            (FATTR4_OWNER, ownership.0),
            (FATTR4_OWNER_GROUP, ownership.1),
        ] {
            if let Some(identity) = identity {
                map[(attribute / 32) as usize] |= 1 << (attribute % 32);
                let text = identity.to_string();
                vals.extend_from_slice(&(text.len() as u32).to_be_bytes());
                vals.extend_from_slice(text.as_bytes());
                vals.resize((vals.len() + 3) & !3, 0);
            }
        }
        if let Some((seconds, nanoseconds)) = atime {
            map[1] |= 1 << (FATTR4_TIME_ACCESS_SET % 32);
            vals.extend_from_slice(&time_how4_SET_TO_CLIENT_TIME4.to_be_bytes());
            vals.extend_from_slice(&seconds.to_be_bytes());
            vals.extend_from_slice(&nanoseconds.to_be_bytes());
        }
        if let Some((seconds, nanoseconds)) = mtime {
            map[1] |= 1 << (FATTR4_TIME_MODIFY_SET % 32);
            vals.extend_from_slice(&time_how4_SET_TO_CLIENT_TIME4.to_be_bytes());
            vals.extend_from_slice(&seconds.to_be_bytes());
            vals.extend_from_slice(&nanoseconds.to_be_bytes());
        }
        let mut bitmap_len = 0;
        for (i, &w) in map.iter().enumerate() {
            if w != 0 {
                bitmap_len = (i + 1) as u32;
            }
        }
        let (vptr, vlen) = self.keep(&vals);
        let op = nfs_argop4 {
            argop: nfs_opnum4_NFS4_OP_SETATTR,
            nfs_argop4_u: nfs_argop4__bindgen_ty_1 {
                opsetattr: SETATTR4args {
                    stateid: *stateid,
                    obj_attributes: fattr4 {
                        attrmask: bitmap4 {
                            bitmap4_len: bitmap_len,
                            map,
                        },
                        attr_vals: attrlist4 {
                            attrlist4_len: vlen,
                            attrlist4_val: vptr,
                        },
                    },
                },
            },
        };
        self.push(op);
    }

    /// READDIR the current directory from `cookie`; `cookieverf` guards the
    /// cookie, `attrs` are the FATTR4 ids requested for each entry.
    pub fn readdir(
        &mut self,
        cookie: u64,
        cookieverf: &verifier4,
        dircount: u32,
        maxcount: u32,
        attrs: &[u32],
    ) {
        let op = nfs_argop4 {
            argop: nfs_opnum4_NFS4_OP_READDIR,
            nfs_argop4_u: nfs_argop4__bindgen_ty_1 {
                opreaddir: READDIR4args {
                    cookie,
                    cookieverf: *cookieverf,
                    dircount,
                    maxcount,
                    attr_request: Self::bitmap(attrs),
                },
            },
        };
        self.push(op);
    }

    /// REMOVE `name` from the current directory.
    pub fn remove(&mut self, name: &[u8]) {
        let (ptr, len) = self.keep_name(name);
        let op = nfs_argop4 {
            argop: nfs_opnum4_NFS4_OP_REMOVE,
            nfs_argop4_u: nfs_argop4__bindgen_ty_1 {
                opremove: REMOVE4args {
                    target: utf8string {
                        utf8string_len: len,
                        utf8string_val: ptr,
                    },
                },
            },
        };
        self.push(op);
    }

    /// RENAME `oldname` to `newname` within the current directory.
    pub fn rename(&mut self, oldname: &[u8], newname: &[u8]) {
        self.rename_with(oldname, newname, vfsi_core::api::RenameMode::Replace);
    }

    pub(crate) fn rename_with(
        &mut self,
        oldname: &[u8],
        newname: &[u8],
        mode: vfsi_core::api::RenameMode,
    ) {
        use vfsi_core::api::RenameMode;
        let names = self.rename_names(oldname, newname);
        let (flags, expected) = match mode {
            RenameMode::Replace => {
                self.push(nfs_argop4 {
                    argop: nfs_opnum4_NFS4_OP_RENAME,
                    nfs_argop4_u: nfs_argop4__bindgen_ty_1 { oprename: names },
                });
                return;
            }
            RenameMode::Exchange => (VNFS_RENAME_EXCHANGE, &[][..]),
            RenameMode::NoReplace => (VNFS_RENAME_NOREPLACE, &[][..]),
            RenameMode::ReplaceIf(guard) => (VNFS_RENAME_MATCH, guard.identity()),
            RenameMode::ExchangeIf(guard) => {
                (VNFS_RENAME_MATCH | VNFS_RENAME_EXCHANGE, guard.identity())
            }
        };
        // Replaying an exchange as a new mutation would undo it.
        self.cache_reply = true;
        self.rename2(names, flags, expected);
    }

    fn rename_names(&mut self, oldname: &[u8], newname: &[u8]) -> RENAME4args {
        let (optr, olen) = self.keep_name(oldname);
        let (nptr, nlen) = self.keep_name(newname);
        RENAME4args {
            oldname: utf8string {
                utf8string_len: olen,
                utf8string_val: optr,
            },
            newname: utf8string {
                utf8string_len: nlen,
                utf8string_val: nptr,
            },
        }
    }

    pub(crate) fn rename2_probe(&mut self) {
        let names = self.rename_names(b"", b"");
        self.rename2(names, VNFS_RENAME_PROBE_V1, &[]);
    }

    fn rename2(&mut self, names: RENAME4args, flags: u32, expected: &[u8]) {
        let (ptr, len) = self.keep(expected);
        self.push(nfs_argop4 {
            argop: nfs_opnum4_NFS4_OP_RENAME2,
            nfs_argop4_u: nfs_argop4__bindgen_ty_1 {
                oprename2: RENAME2_4args {
                    names,
                    flags,
                    expected: nfs_fh4 {
                        nfs_fh4_len: len,
                        nfs_fh4_val: ptr,
                    },
                },
            },
        });
    }

    pub(crate) fn try_group(&mut self, root: &[u8], path: &[u8], count: u32) {
        self.cache_reply = true;
        self.opens |= count != 0;
        self.group(root, path, VNFS_TRY_GROUP_V1, count, &[]);
    }

    pub(crate) fn metadata_group(&mut self, path: &[u8], recipe: u32, attrs: &[u32]) {
        self.cache_reply = true;
        self.group(&[], path, VNFS_TRY_GROUP_V2, recipe, attrs);
    }

    fn group(&mut self, root: &[u8], path: &[u8], version: u32, count: u32, attrs: &[u32]) {
        let (nfs_fh4_val, nfs_fh4_len) = self.keep(root);
        let (utf8string_val, utf8string_len) = self.keep_name(path);
        self.push(nfs_argop4 {
            argop: nfs_opnum4_NFS4_OP_TRY_GROUP,
            nfs_argop4_u: nfs_argop4__bindgen_ty_1 {
                optry_group: TRY_GROUP4args {
                    version,
                    request: Self::bitmap(attrs),
                    root: nfs_fh4 {
                        nfs_fh4_len,
                        nfs_fh4_val,
                    },
                    path: utf8string {
                        utf8string_len,
                        utf8string_val,
                    },
                    count,
                },
            },
        });
    }

    pub(crate) fn requires_cached_reply(&self) -> bool {
        self.cache_reply
    }

    /// SAVEFH the current filehandle.
    pub fn savefh(&mut self) {
        let op = no_arg_operation(nfs_opnum4_NFS4_OP_SAVEFH);
        self.push(op);
    }

    /// RESTOREFH: make the saved filehandle the current filehandle. In
    /// NFSv4.1 this is how a compound returns to a directory it previously
    /// SAVEFH'd, enabling many child operations in one compound.
    pub fn restorefh(&mut self) {
        let op = no_arg_operation(nfs_opnum4_NFS4_OP_RESTOREFH);
        self.push(op);
    }

    /// LOOKUPP: make the parent of the current filehandle the current
    /// filehandle.
    pub fn lookupp(&mut self) {
        let op = no_arg_operation(nfs_opnum4_NFS4_OP_LOOKUPP);
        self.push(op);
    }

    /// LINK the saved filehandle into the current directory under `newname`.
    pub fn link(&mut self, newname: &[u8]) {
        let (ptr, len) = self.keep_name(newname);
        let op = nfs_argop4 {
            argop: nfs_opnum4_NFS4_OP_LINK,
            nfs_argop4_u: nfs_argop4__bindgen_ty_1 {
                oplink: LINK4args {
                    newname: utf8string {
                        utf8string_len: len,
                        utf8string_val: ptr,
                    },
                },
            },
        };
        self.push(op);
    }

    pub(crate) fn bind_fore_channel(&mut self, sessionid: sessionid4) {
        let op = nfs_argop4 {
            argop: nfs_opnum4_NFS4_OP_BIND_CONN_TO_SESSION,
            nfs_argop4_u: nfs_argop4__bindgen_ty_1 {
                opbind_conn_to_session: BIND_CONN_TO_SESSION4args {
                    bctsa_sessid: sessionid,
                    bctsa_dir: channel_dir_from_client4_CDFC4_FORE,
                    bctsa_use_conn_in_rdma_mode: 0,
                },
            },
        };
        self.push(op);
    }

    pub fn destroy_session(&mut self, sessionid: &sessionid4) {
        let op = nfs_argop4 {
            argop: nfs_opnum4_NFS4_OP_DESTROY_SESSION,
            nfs_argop4_u: nfs_argop4__bindgen_ty_1 {
                opdestroy_session: DESTROY_SESSION4args {
                    dsa_sessionid: *sessionid,
                },
            },
        };
        self.push(op);
    }

    pub fn destroy_clientid(&mut self, clientid: clientid4) {
        let op = nfs_argop4 {
            argop: nfs_opnum4_NFS4_OP_DESTROY_CLIENTID,
            nfs_argop4_u: nfs_argop4__bindgen_ty_1 {
                opdestroy_clientid: DESTROY_CLIENTID4args {
                    dca_clientid: clientid,
                },
            },
        };
        self.push(op);
    }

    /// Encode and send the compound; returns the decoded reply.
    pub(crate) fn call(&mut self, rpc: &RpcClient) -> RpcResult<CompoundRes> {
        self.validate_names()?;
        self.args.argarray.argarray_len = self.ops.len() as u_int;
        self.args.argarray.argarray_val = self.ops.as_mut_ptr();
        let mut res = empty_response(nfsstat4_NFS4_OK);
        let count_bytes =
            *BYTE_STATS_ENABLED.get_or_init(|| std::env::var("VNFS_STATS").as_deref() == Ok("1"));
        let mut encoded = EncodedCompound {
            args: &mut self.args,
            count_bytes: count_bytes || rpc.telemetry.is_some(),
            bytes: 0,
        };
        let t0 = std::time::Instant::now();
        // SAFETY: the matching generated XDR routines receive live COMPOUND
        // structures, and self owns every argument allocation during the call.
        let result = unsafe {
            rpc.call(
                NFSPROC4_COMPOUND,
                Some(wrap_compound4args),
                &mut encoded as *mut _ as *mut c_void,
                Some(wrap_compound4res),
                &mut res as *mut _ as *mut c_void,
            )
        };
        // Own partially decoded allocations before either error path returns.
        let response = CompoundRes { res };
        let nanos = t0.elapsed().as_nanos().min(u128::from(u64::MAX)) as u64;
        if let Some(telemetry) = &rpc.telemetry {
            telemetry.record(
                self.ops.len() as u64,
                encoded.bytes,
                nanos,
                result.as_ref().ok().map(|_| response.res.status),
            );
        }
        result?;
        RPC_TIME_US.fetch_add(nanos / 1000, Ordering::Relaxed);
        RPC_CALLS.fetch_add(1, Ordering::Relaxed);
        compound_stats_record(&self.args, count_bytes.then_some(encoded.bytes));
        validate_response_ops(&self.ops, &response.res)?;
        Ok(response)
    }

    /// Check the acknowledgement of a successful SETATTR at its wire index.
    pub(crate) fn check_setattr(
        &self,
        response: &CompoundRes,
        index: usize,
    ) -> vfsi_core::OpResult<()> {
        let request = &self.ops[index];
        assert_eq!(request.argop, nfs_opnum4_NFS4_OP_SETATTR);
        let reply = response.expect_op(index, nfs_opnum4_NFS4_OP_SETATTR, "SETATTR");
        // SAFETY: the request is locally built; expect_op checks the reply tag
        // and status before its union is read.
        let (requested, returned) = unsafe {
            (
                &request.nfs_argop4_u.opsetattr.obj_attributes.attrmask,
                &reply.nfs_resop4_u.opsetattr.attrsset,
            )
        };
        let requested = bitmap_words(requested);
        if requested.is_some() && requested == bitmap_words(returned) {
            return Ok(());
        }
        Err(vfsi_core::OpError::unknown(
            vfsi_core::internal::errors::invalid_reply(
                "NFS SETATTR reply did not acknowledge the requested attributes",
            ),
            None,
        ))
    }

    /// Access for Session to prepend a SEQUENCE op.
    pub(crate) fn prepend_sequence(&mut self, op: nfs_argop4) {
        self.insert0(op);
    }
}

pub(crate) fn bitmap_words(bitmap: &bitmap4) -> Option<&[u32]> {
    let words = bitmap.map.get(..bitmap.bitmap4_len as usize)?;
    let end = words
        .iter()
        .rposition(|&word| word != 0)
        .map_or(0, |i| i + 1);
    Some(&words[..end])
}

/// A decoded COMPOUND4res; frees its XDR-allocated storage on drop.
pub struct CompoundRes {
    res: COMPOUND4res,
}

/// `xdr_free_null_stream` is process-global C state. libtirpc's generated
/// free routines accept a mutable stream pointer, so serialize access even
/// though the null stream is normally only inspected for `XDR_FREE`.
static XDR_FREE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

impl Drop for CompoundRes {
    fn drop(&mut self) {
        let _guard = XDR_FREE_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        // SAFETY: this response exclusively owns its decoder-allocated pointer graph; the
        // matching XDR_FREE routine runs exactly once while the global null stream is
        // locked.
        unsafe { xdr_wrap_COMPOUND4res(&raw mut xdr_free_null_stream, &mut self.res) };
    }
}

/// Validate all server-controlled structure needed by the typed response
/// accessors before a `CompoundRes` becomes observable. NFS may return a
/// prefix when an operation fails, but every returned opcode must correspond
/// to the request at the same position.
pub(crate) fn validate_response_ops(request: &[nfs_argop4], res: &COMPOUND4res) -> RpcResult<()> {
    let count = res.resarray.resarray_len as usize;
    if count > request.len() {
        return Err(RpcError::transport_with_kind(
            vfsi_core::TransportKind::InvalidReply,
            format!(
                "malformed NFS COMPOUND reply: returned {count} operations for {} requests",
                request.len()
            ),
        ));
    }
    if count != 0 && res.resarray.resarray_val.is_null() {
        return Err(RpcError::transport_with_kind(
            vfsi_core::TransportKind::InvalidReply,
            "malformed NFS COMPOUND reply: non-empty operation array has a null pointer",
        ));
    }
    if res.status == nfsstat4_NFS4_OK && count != request.len() {
        return Err(RpcError::transport_with_kind(
            vfsi_core::TransportKind::InvalidReply,
            format!(
                "malformed NFS COMPOUND reply: successful reply returned {count} operations for {} requests",
                request.len()
            ),
        ));
    }
    for (index, expected) in request.iter().enumerate().take(count) {
        // SAFETY: the decoder allocated count result operations, and count/null were
        // checked above; index is strictly below count.
        let actual = unsafe { &*res.resarray.resarray_val.add(index) };
        if actual.resop != expected.argop
            && !(matches!(
                expected.argop,
                nfs_opnum4_NFS4_OP_RENAME2 | nfs_opnum4_NFS4_OP_TRY_GROUP
            ) && actual.resop == nfs_opnum4_NFS4_OP_ILLEGAL
                && response_op_status(actual) == nfsstat4_NFS4ERR_OP_ILLEGAL)
        {
            return Err(RpcError::transport_with_kind(
                vfsi_core::TransportKind::InvalidReply,
                format!(
                    "malformed NFS COMPOUND reply: operation {index} is {}, expected {}",
                    actual.resop, expected.argop
                ),
            ));
        }
        let status = response_op_status(actual);
        if status == u32::MAX {
            return Err(RpcError::transport_with_kind(
                vfsi_core::TransportKind::InvalidReply,
                format!(
                    "malformed NFS COMPOUND reply: operation {index} has unsupported opcode {}",
                    actual.resop
                ),
            ));
        }
        let is_last = index + 1 == count;
        let expected_status = if is_last {
            res.status
        } else {
            nfsstat4_NFS4_OK
        };
        if status != expected_status {
            return Err(RpcError::transport_with_kind(
                vfsi_core::TransportKind::InvalidReply,
                format!(
                    "malformed NFS COMPOUND reply: operation {index} status {status} does not match compound status {}",
                    res.status
                ),
            ));
        }
        // SAFETY: the decoder initialized the union selected by resop; success payload
        // fields are read only after their status is checked.
        let null_payload = unsafe {
            match actual.resop {
                nfs_opnum4_NFS4_OP_GETFH => {
                    let result = actual.nfs_resop4_u.opgetfh;
                    result.status == nfsstat4_NFS4_OK
                        && result.GETFH4res_u.resok4.object.nfs_fh4_len != 0
                        && result.GETFH4res_u.resok4.object.nfs_fh4_val.is_null()
                }
                nfs_opnum4_NFS4_OP_READ => {
                    let result = actual.nfs_resop4_u.opread;
                    result.status == nfsstat4_NFS4_OK
                        && result.READ4res_u.resok4.data.data_len != 0
                        && result.READ4res_u.resok4.data.data_val.is_null()
                }
                nfs_opnum4_NFS4_OP_READLINK => {
                    let result = actual.nfs_resop4_u.opreadlink;
                    result.status == nfsstat4_NFS4_OK
                        && result.READLINK4res_u.resok4.link.utf8string_len != 0
                        && result.READLINK4res_u.resok4.link.utf8string_val.is_null()
                }
                nfs_opnum4_NFS4_OP_GETATTR => {
                    let result = actual.nfs_resop4_u.opgetattr;
                    result.status == nfsstat4_NFS4_OK
                        && result
                            .GETATTR4res_u
                            .resok4
                            .obj_attributes
                            .attr_vals
                            .attrlist4_len
                            != 0
                        && result
                            .GETATTR4res_u
                            .resok4
                            .obj_attributes
                            .attr_vals
                            .attrlist4_val
                            .is_null()
                }
                _ => false,
            }
        };
        if null_payload {
            return Err(RpcError::transport_with_kind(
                vfsi_core::TransportKind::InvalidReply,
                format!(
                    "malformed NFS COMPOUND reply: operation {index} has a null payload pointer"
                ),
            ));
        }
    }
    Ok(())
}

fn response_op_status(ro: &nfs_resop4) -> u32 {
    // SAFETY: each match arm selects the status field of the union member named by the
    // decoded operation discriminator.
    unsafe {
        match ro.resop {
            nfs_opnum4_NFS4_OP_PUTFH => ro.nfs_resop4_u.opputfh.status,
            nfs_opnum4_NFS4_OP_PUTROOTFH => ro.nfs_resop4_u.opputrootfh.status,
            nfs_opnum4_NFS4_OP_GETFH => ro.nfs_resop4_u.opgetfh.status,
            nfs_opnum4_NFS4_OP_LOOKUP => ro.nfs_resop4_u.oplookup.status,
            nfs_opnum4_NFS4_OP_SEQUENCE => ro.nfs_resop4_u.opsequence.sr_status,
            nfs_opnum4_NFS4_OP_NVERIFY => ro.nfs_resop4_u.opnverify.status,
            nfs_opnum4_NFS4_OP_OPEN => ro.nfs_resop4_u.opopen.status,
            nfs_opnum4_NFS4_OP_READ => ro.nfs_resop4_u.opread.status,
            nfs_opnum4_NFS4_OP_WRITE => ro.nfs_resop4_u.opwrite.status,
            nfs_opnum4_NFS4_OP_COMMIT => ro.nfs_resop4_u.opcommit.status,
            nfs_opnum4_NFS4_OP_COPY_NOTIFY => ro.nfs_resop4_u.opoffload_notify.cnr_status,
            nfs_opnum4_NFS4_OP_OFFLOAD_CANCEL => ro.nfs_resop4_u.opoffload_cancel.ocr_status,
            nfs_opnum4_NFS4_OP_COPY => ro.nfs_resop4_u.opcopy.cr_status,
            nfs_opnum4_NFS4_OP_CLOSE => ro.nfs_resop4_u.opclose.status,
            nfs_opnum4_NFS4_OP_EXCHANGE_ID => ro.nfs_resop4_u.opexchange_id.eir_status,
            nfs_opnum4_NFS4_OP_CREATE_SESSION => ro.nfs_resop4_u.opcreate_session.csr_status,
            nfs_opnum4_NFS4_OP_BIND_CONN_TO_SESSION => {
                ro.nfs_resop4_u.opbind_conn_to_session.bctsr_status
            }
            nfs_opnum4_NFS4_OP_RECLAIM_COMPLETE => ro.nfs_resop4_u.opreclaim_complete.rcr_status,
            nfs_opnum4_NFS4_OP_CREATE => ro.nfs_resop4_u.opcreate.status,
            nfs_opnum4_NFS4_OP_READLINK => ro.nfs_resop4_u.opreadlink.status,
            nfs_opnum4_NFS4_OP_GETATTR => ro.nfs_resop4_u.opgetattr.status,
            nfs_opnum4_NFS4_OP_SETATTR => ro.nfs_resop4_u.opsetattr.status,
            nfs_opnum4_NFS4_OP_READDIR => ro.nfs_resop4_u.opreaddir.status,
            nfs_opnum4_NFS4_OP_REMOVE => ro.nfs_resop4_u.opremove.status,
            nfs_opnum4_NFS4_OP_TRY_GROUP => ro.nfs_resop4_u.optry_group.status,
            nfs_opnum4_NFS4_OP_ILLEGAL => ro.nfs_resop4_u.opillegal.status,
            nfs_opnum4_NFS4_OP_RENAME | nfs_opnum4_NFS4_OP_RENAME2 => {
                ro.nfs_resop4_u.oprename.status
            }
            nfs_opnum4_NFS4_OP_LINK => ro.nfs_resop4_u.oplink.status,
            nfs_opnum4_NFS4_OP_SAVEFH => ro.nfs_resop4_u.opsavefh.status,
            nfs_opnum4_NFS4_OP_RESTOREFH => ro.nfs_resop4_u.oprestorefh.status,
            nfs_opnum4_NFS4_OP_LOOKUPP => ro.nfs_resop4_u.oplookupp.status,
            nfs_opnum4_NFS4_OP_DESTROY_SESSION => ro.nfs_resop4_u.opdestroy_session.dsr_status,
            nfs_opnum4_NFS4_OP_DESTROY_CLIENTID => ro.nfs_resop4_u.opdestroy_clientid.dcr_status,
            _ => u32::MAX,
        }
    }
}

impl CompoundRes {
    /// Model a server rejecting a compound before executing SEQUENCE.
    #[cfg(feature = "test-faults")]
    pub(crate) fn injected_resource_rejection(status: u32) -> Self {
        let res = empty_response(status);
        Self { res }
    }

    pub fn status(&self) -> u32 {
        self.res.status
    }

    pub fn nops(&self) -> usize {
        self.res.resarray.resarray_len as usize
    }

    fn resop(&self, i: usize) -> &nfs_resop4 {
        assert!(i < self.nops(), "resop index out of range");
        // SAFETY: i is bounds-checked and the validated decoded result array is owned by
        // self for the returned borrow.
        unsafe { self.res.resarray.resarray_val.add(i).as_ref().unwrap() }
    }

    /// Per-op status for the given resop index.
    pub fn op_status(&self, i: usize) -> u32 {
        response_op_status(self.resop(i))
    }

    /// Return a per-op status without panicking when a server rejects the
    /// compound before producing the requested result. NFS permits an empty
    /// result array for errors such as `NFS4ERR_MINOR_VERS_MISMATCH`.
    pub(crate) fn try_op_status(&self, i: usize) -> RpcResult<u32> {
        if i >= self.nops() {
            return Err(RpcError::op(self.nops().saturating_sub(1), self.status()));
        }
        Ok(self.op_status(i))
    }

    pub fn op(&self, i: usize) -> &nfs_resop4 {
        self.resop(i)
    }

    /// Visit successful OPEN results in executed operation ranges. Path-I/O
    /// callers collect these before returning errors so malformed replies or
    /// a later failed operation cannot hide OPEN stateids from cleanup.
    pub(crate) fn for_each_open_result(
        &self,
        ranges: impl IntoIterator<Item = (usize, usize)>,
        mut visit: impl FnMut(&nfs_fh4, stateid4),
    ) {
        for (start, end) in ranges {
            for index in start..end.min(self.nops()) {
                if self.op(index).resop == nfs_opnum4_NFS4_OP_OPEN
                    && self.op_status(index) == 0
                    && index + 1 < end
                    && index + 1 < self.nops()
                    && self.op(index + 1).resop == nfs_opnum4_NFS4_OP_GETFH
                    && self.op_status(index + 1) == 0
                {
                    let stateid = self.open(index).stateid;
                    visit(self.getfh(index + 1), stateid);
                }
            }
        }
    }

    /// Return the resop at `i`, asserting it is the expected op. Turns a
    /// wrong-op union access into a clear panic instead of reading garbage.
    #[inline]
    fn expect_op(&self, i: usize, want: nfs_opnum4, what: &str) -> &nfs_resop4 {
        let ro = self.resop(i);
        assert_eq!(
            ro.resop, want,
            "op {} is not {} (got {})",
            i, what, ro.resop
        );
        assert_eq!(
            response_op_status(ro),
            nfsstat4_NFS4_OK,
            "op {i} ({what}) did not return a success payload"
        );
        ro
    }

    /// The `EXCHANGE_ID4resok` of resop `i`.
    pub(crate) fn exchange_id(&self, i: usize) -> &EXCHANGE_ID4resok {
        let ro = self.expect_op(i, nfs_opnum4_NFS4_OP_EXCHANGE_ID, "EXCHANGE_ID");
        // SAFETY: expect_op checks the operation tag and success status, so the selected
        // result union is initialized; its storage is owned by this reply.
        unsafe { &ro.nfs_resop4_u.opexchange_id.EXCHANGE_ID4res_u.eir_resok4 }
    }

    /// The `CREATE_SESSION4resok` of resop `i`.
    pub(crate) fn create_session(&self, i: usize) -> &CREATE_SESSION4resok {
        let ro = self.expect_op(i, nfs_opnum4_NFS4_OP_CREATE_SESSION, "CREATE_SESSION");
        // SAFETY: expect_op checks the operation tag and success status, so the selected
        // result union is initialized; its storage is owned by this reply.
        unsafe {
            &ro.nfs_resop4_u
                .opcreate_session
                .CREATE_SESSION4res_u
                .csr_resok4
        }
    }

    /// Borrow the opaque bytes of a validated successful GETFH.
    pub(crate) fn getfh_bytes(&self, i: usize) -> &[u8] {
        let fh = self.getfh(i);
        if fh.nfs_fh4_len == 0 {
            return &[];
        }
        // SAFETY: the validated GETFH reply owns these initialized bytes;
        // borrowing self keeps its XDR storage alive.
        unsafe { std::slice::from_raw_parts(fh.nfs_fh4_val.cast(), fh.nfs_fh4_len as usize) }
    }

    /// Attributes acknowledged by a successful CREATE.
    pub(crate) fn create_attrs(&self, i: usize) -> &bitmap4 {
        let op = self.expect_op(i, nfs_opnum4_NFS4_OP_CREATE, "CREATE");
        // SAFETY: expect_op validates the CREATE success tag and status.
        unsafe { &op.nfs_resop4_u.opcreate.CREATE4res_u.resok4.attrset }
    }

    /// The file handle returned by the GETFH at resop i.
    pub fn getfh(&self, i: usize) -> &nfs_fh4 {
        let ro = self.expect_op(i, nfs_opnum4_NFS4_OP_GETFH, "GETFH");
        // SAFETY: expect_op checks the operation tag and success status, so the selected
        // result union is initialized; its storage is owned by this reply.
        unsafe { &ro.nfs_resop4_u.opgetfh.GETFH4res_u.resok4.object }
    }

    /// The `OPEN4resok` of resop `i`.
    pub(crate) fn open(&self, i: usize) -> &OPEN4resok {
        let ro = self.expect_op(i, nfs_opnum4_NFS4_OP_OPEN, "OPEN");
        // SAFETY: expect_op checks the operation tag and success status, so the selected
        // result union is initialized; its storage is owned by this reply.
        unsafe { &ro.nfs_resop4_u.opopen.OPEN4res_u.resok4 }
    }

    /// The `READ4resok` of resop `i`.
    pub fn read(&self, i: usize) -> &READ4resok {
        let ro = self.expect_op(i, nfs_opnum4_NFS4_OP_READ, "READ");
        // SAFETY: expect_op checks the operation tag and success status, so the selected
        // result union is initialized; its storage is owned by this reply.
        unsafe { &ro.nfs_resop4_u.opread.READ4res_u.resok4 }
    }

    /// Borrow successful READ bytes for the lifetime of this decoded reply.
    pub(crate) fn read_data(&self, i: usize) -> &[u8] {
        let data = &self.read(i).data;
        if data.data_len == 0 {
            return &[];
        }
        // SAFETY: response validation checked a non-null pointer for this
        // nonempty successful READ; the decoder owns data_len initialized
        // bytes until self drops, and this borrow cannot outlive self.
        unsafe { std::slice::from_raw_parts(data.data_val.cast::<u8>(), data.data_len as usize) }
    }

    /// The `WRITE4resok` of resop `i`.
    pub fn write(&self, i: usize) -> &WRITE4resok {
        let ro = self.expect_op(i, nfs_opnum4_NFS4_OP_WRITE, "WRITE");
        // SAFETY: expect_op checks the operation tag and success status, so the selected
        // result union is initialized; its storage is owned by this reply.
        unsafe { &ro.nfs_resop4_u.opwrite.WRITE4res_u.resok4 }
    }

    pub(crate) fn commit_verifier(&self, i: usize) -> verifier4 {
        let ro = self.expect_op(i, nfs_opnum4_NFS4_OP_COMMIT, "COMMIT");
        // SAFETY: expect_op verifies the discriminator and success status.
        unsafe { ro.nfs_resop4_u.opcommit.COMMIT4res_u.resok4.writeverf }
    }

    pub(crate) fn copy_grant(&self) -> &COPY_NOTIFY4res {
        let op = self.expect_op(2, nfs_opnum4_NFS4_OP_COPY_NOTIFY, "COPY_NOTIFY");
        // SAFETY: a successful notification owns the decoded list until drop.
        unsafe { &op.nfs_resop4_u.opoffload_notify }
    }

    /// The successful NFSv4.2 COPY result at resop `i`.
    pub fn copy(&self, i: usize) -> &COPY4resok {
        let ro = self.expect_op(i, nfs_opnum4_NFS4_OP_COPY, "COPY");
        // SAFETY: expect_op checks the operation tag and success status, so the selected
        // result union is initialized; its storage is owned by this reply.
        unsafe { &ro.nfs_resop4_u.opcopy.COPY4res_u.cr_resok4 }
    }

    /// The symlink target bytes of the READLINK at resop `i`.
    pub fn readlink(&self, i: usize) -> &[u8] {
        let ro = self.expect_op(i, nfs_opnum4_NFS4_OP_READLINK, "READLINK");
        // SAFETY: expect_op checks the operation tag and success status, so the selected
        // result union is initialized; its storage is owned by this reply.
        let link = unsafe { ro.nfs_resop4_u.opreadlink.READLINK4res_u.resok4.link };
        let len = link.utf8string_len as usize;
        if len == 0 {
            return &[];
        }
        // SAFETY: the validated successful XDR field owns len initialized bytes; len is
        // nonzero and the returned slice is borrowed from self.
        unsafe { std::slice::from_raw_parts(link.utf8string_val as *const u8, len) }
    }

    /// The raw attribute list returned by the GETATTR at resop `i`.
    pub fn getattr(&self, i: usize) -> &[u8] {
        let ro = self.expect_op(i, nfs_opnum4_NFS4_OP_GETATTR, "GETATTR");
        // SAFETY: expect_op checks the operation tag and success status, so the selected
        // result union is initialized; its storage is owned by this reply.
        let ok = unsafe { ro.nfs_resop4_u.opgetattr.GETATTR4res_u.resok4 };
        let len = ok.obj_attributes.attr_vals.attrlist4_len as usize;
        if len == 0 {
            return &[];
        }
        // SAFETY: the validated successful XDR field owns len initialized bytes; len is
        // nonzero and the returned slice is borrowed from self.
        unsafe {
            std::slice::from_raw_parts(ok.obj_attributes.attr_vals.attrlist4_val as *const u8, len)
        }
    }

    /// The `READDIR4resok` of resop `i`.
    pub fn readdir(&self, i: usize) -> &READDIR4resok {
        let ro = self.expect_op(i, nfs_opnum4_NFS4_OP_READDIR, "READDIR");
        // SAFETY: expect_op checks the operation tag and success status, so the selected
        // result union is initialized; its storage is owned by this reply.
        unsafe { &ro.nfs_resop4_u.opreaddir.READDIR4res_u.resok4 }
    }

    /// Preserve the server's returned bitmap alongside the attribute payload.
    pub fn getattr_with_bitmap(&self, i: usize) -> (bitmap4, Vec<u8>) {
        let (bitmap, data) = self.getattr_view(i);
        (bitmap, data.to_vec())
    }

    pub(crate) fn getattr_view(&self, i: usize) -> (bitmap4, &[u8]) {
        let ro = self.expect_op(i, nfs_opnum4_NFS4_OP_GETATTR, "GETATTR");
        // SAFETY: expect_op checks the operation tag and success status, so the selected
        // result union is initialized; its storage is owned by this reply.
        let ok = unsafe { ro.nfs_resop4_u.opgetattr.GETATTR4res_u.resok4 };
        (ok.obj_attributes.attrmask, self.getattr(i))
    }
    /// Return an owned copy of the raw attrlist bytes for `i` (`getattr`).
    pub fn getattr_bytes(&self, i: usize) -> Vec<u8> {
        self.getattr(i).to_vec()
    }
}

// ---------------------------------------------------------------------------
// Compound statistics (diagnostics)
// ---------------------------------------------------------------------------

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

thread_local! {
    /// Per-thread counters let callers measure one synchronous operation even
    /// when other threads are issuing compounds concurrently.
    static THREAD_COMPOUND_STATS: std::cell::Cell<(u64, u64, u64, u64)> =
        const { std::cell::Cell::new((0, 0, 0, 0)) };
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
#[allow(clippy::undocumented_unsafe_blocks, unsafe_op_in_unsafe_fn)]
mod response_validation_tests {
    use super::*;

    #[test]
    fn typed_read_rejects_a_failed_operation_before_accessing_success_union() {
        let mut operations = [res(nfs_opnum4_NFS4_OP_READ)];
        operations[0].nfs_resop4_u.opread.status = nfsstat4_NFS4ERR_IO;
        let response = std::mem::ManuallyDrop::new(CompoundRes {
            res: reply(nfsstat4_NFS4ERR_IO, &mut operations),
        });
        assert!(std::panic::catch_unwind(|| response.read_data(0)).is_err());
    }

    #[test]
    fn empty_read_data_accepts_the_decoders_null_empty_payload() {
        let mut operations = [res(nfs_opnum4_NFS4_OP_READ)];
        let response = std::mem::ManuallyDrop::new(CompoundRes {
            res: reply(nfsstat4_NFS4_OK, &mut operations),
        });
        assert!(response.read_data(0).is_empty());
    }

    fn arg(op: nfs_opnum4) -> nfs_argop4 {
        let mut value: nfs_argop4 = unsafe { std::mem::zeroed() };
        value.argop = op;
        value
    }

    fn reply(status: nfsstat4, ops: &mut [nfs_resop4]) -> COMPOUND4res {
        COMPOUND4res {
            status,
            tag: utf8string {
                utf8string_len: 0,
                utf8string_val: std::ptr::null_mut(),
            },
            resarray: COMPOUND4res__bindgen_ty_1 {
                resarray_len: ops.len() as u32,
                resarray_val: ops.as_mut_ptr(),
            },
        }
    }

    fn res(op: nfs_opnum4) -> nfs_resop4 {
        let mut value: nfs_resop4 = unsafe { std::mem::zeroed() };
        value.resop = op;
        value
    }

    #[test]
    fn setattr_rejects_an_incomplete_ack_without_losing_a_sibling() {
        let mut request = Compound::new();
        request.setattr(Some(0o600), Some(2));
        request.setattr(None, Some(3));
        let mut operations = [
            res(nfs_opnum4_NFS4_OP_SETATTR),
            res(nfs_opnum4_NFS4_OP_SETATTR),
        ];
        for operation in &mut operations {
            operation.nfs_resop4_u.opsetattr = SETATTR4res {
                status: nfsstat4_NFS4_OK,
                attrsset: bitmap4 {
                    bitmap4_len: 3,
                    map: [1 << FATTR4_SIZE, 0, 0],
                },
            };
        }
        let response = std::mem::ManuallyDrop::new(CompoundRes {
            res: reply(nfsstat4_NFS4_OK, &mut operations),
        });
        validate_response_ops(&request.ops, &response.res).unwrap();
        let incomplete = request.check_setattr(&response, 0).unwrap_err();
        assert_eq!(incomplete.state(), vfsi_core::FailureState::Unknown);
        assert_eq!(
            vfsi_core::transport_kind(incomplete.cause()),
            Some(vfsi_core::TransportKind::InvalidReply)
        );
        assert!(request.check_setattr(&response, 1).is_ok());
    }

    #[test]
    fn rejects_successful_short_reply_before_typed_access() {
        let request = [
            arg(nfs_opnum4_NFS4_OP_PUTROOTFH),
            arg(nfs_opnum4_NFS4_OP_GETFH),
        ];
        let mut ops = [res(nfs_opnum4_NFS4_OP_PUTROOTFH)];
        let error =
            validate_response_ops(&request, &reply(nfsstat4_NFS4_OK, &mut ops)).unwrap_err();
        assert!(error.is_transport());
        assert!(
            error
                .message
                .contains("successful reply returned 1 operations")
        );
    }

    #[test]
    fn rejects_wrong_opcode_and_null_nonempty_array() {
        let request = [arg(nfs_opnum4_NFS4_OP_GETFH)];
        let mut ops = [res(nfs_opnum4_NFS4_OP_READ)];
        let error =
            validate_response_ops(&request, &reply(nfsstat4_NFS4_OK, &mut ops)).unwrap_err();
        assert!(error.message.contains("expected"));

        let malformed = COMPOUND4res {
            status: nfsstat4_NFS4ERR_IO,
            tag: utf8string {
                utf8string_len: 0,
                utf8string_val: std::ptr::null_mut(),
            },
            resarray: COMPOUND4res__bindgen_ty_1 {
                resarray_len: 1,
                resarray_val: std::ptr::null_mut(),
            },
        };
        assert!(
            validate_response_ops(&request, &malformed)
                .unwrap_err()
                .is_transport()
        );
    }

    #[test]
    fn rejects_null_success_payload_before_slice_construction() {
        let request = [arg(nfs_opnum4_NFS4_OP_GETFH)];
        let mut operation = res(nfs_opnum4_NFS4_OP_GETFH);
        operation.nfs_resop4_u.opgetfh.status = nfsstat4_NFS4_OK;
        operation
            .nfs_resop4_u
            .opgetfh
            .GETFH4res_u
            .resok4
            .object
            .nfs_fh4_len = 1;
        operation
            .nfs_resop4_u
            .opgetfh
            .GETFH4res_u
            .resok4
            .object
            .nfs_fh4_val = std::ptr::null_mut();
        let mut operations = [operation];
        let error =
            validate_response_ops(&request, &reply(nfsstat4_NFS4_OK, &mut operations)).unwrap_err();
        assert!(error.is_transport());
        assert!(error.message.contains("null payload pointer"));
    }

    #[test]
    fn rejects_operation_status_that_disagrees_with_compound_status() {
        let request = [arg(nfs_opnum4_NFS4_OP_GETFH)];
        let mut operation = res(nfs_opnum4_NFS4_OP_GETFH);
        operation.nfs_resop4_u.opgetfh.status = nfsstat4_NFS4ERR_IO;
        let error = validate_response_ops(
            &request,
            &reply(nfsstat4_NFS4_OK, std::slice::from_mut(&mut operation)),
        )
        .unwrap_err();
        assert!(error.is_transport());
        assert!(error.message.contains("does not match compound status"));
    }

    #[test]
    fn accepts_matching_failure_prefix() {
        let request = [
            arg(nfs_opnum4_NFS4_OP_PUTROOTFH),
            arg(nfs_opnum4_NFS4_OP_GETFH),
        ];
        let mut ops = [res(nfs_opnum4_NFS4_OP_PUTROOTFH)];
        ops[0].nfs_resop4_u.opputrootfh.status = nfsstat4_NFS4ERR_IO;
        assert!(validate_response_ops(&request, &reply(nfsstat4_NFS4ERR_IO, &mut ops)).is_ok());
    }

    #[test]
    fn collects_open_results_after_an_earlier_read_in_the_same_range() {
        let operations =
            unsafe { libc::calloc(3, std::mem::size_of::<nfs_resop4>()).cast::<nfs_resop4>() };
        assert!(!operations.is_null());
        unsafe {
            *operations.add(0) = res(nfs_opnum4_NFS4_OP_READ);
            (*operations.add(0)).nfs_resop4_u.opread.status = nfsstat4_NFS4_OK;
            *operations.add(1) = res(nfs_opnum4_NFS4_OP_OPEN);
            (*operations.add(1)).nfs_resop4_u.opopen.status = nfsstat4_NFS4_OK;
            (*operations.add(1))
                .nfs_resop4_u
                .opopen
                .OPEN4res_u
                .resok4
                .stateid = stateid4 {
                seqid: 7,
                other: [8; 12],
            };
            *operations.add(2) = res(nfs_opnum4_NFS4_OP_GETFH);
            (*operations.add(2)).nfs_resop4_u.opgetfh.status = nfsstat4_NFS4_OK;
            let handle = libc::malloc(2).cast::<c_char>();
            assert!(!handle.is_null());
            *handle = 9;
            *handle.add(1) = 10;
            (*operations.add(2))
                .nfs_resop4_u
                .opgetfh
                .GETFH4res_u
                .resok4
                .object = nfs_fh4 {
                nfs_fh4_len: 2,
                nfs_fh4_val: handle,
            };
        }
        let response = CompoundRes {
            res: reply(nfsstat4_NFS4_OK, unsafe {
                std::slice::from_raw_parts_mut(operations, 3)
            }),
        };
        let mut opened = Vec::new();
        response.for_each_open_result([(0, 3)], |handle, stateid| {
            let bytes = unsafe {
                std::slice::from_raw_parts(
                    handle.nfs_fh4_val as *const u8,
                    handle.nfs_fh4_len as usize,
                )
            };
            opened.push((bytes.to_vec(), stateid.seqid, stateid.other));
        });
        assert_eq!(opened, vec![(vec![9, 10], 7, [8; 12])]);
    }

    #[test]
    fn collects_open_stateid_from_successful_prefix_of_failed_read_item() {
        let mut map = crate::planner::ExecutionMap::new();
        map.begin(42);
        map.note_ops(3);
        map.end();

        let operations =
            unsafe { libc::calloc(4, std::mem::size_of::<nfs_resop4>()).cast::<nfs_resop4>() };
        assert!(!operations.is_null());
        unsafe {
            *operations.add(0) = res(nfs_opnum4_NFS4_OP_SEQUENCE);
            (*operations.add(0)).nfs_resop4_u.opsequence.sr_status = nfsstat4_NFS4_OK;
            *operations.add(1) = res(nfs_opnum4_NFS4_OP_OPEN);
            (*operations.add(1)).nfs_resop4_u.opopen.status = nfsstat4_NFS4_OK;
            (*operations.add(1))
                .nfs_resop4_u
                .opopen
                .OPEN4res_u
                .resok4
                .stateid = stateid4 {
                seqid: 11,
                other: [12; 12],
            };
            *operations.add(2) = res(nfs_opnum4_NFS4_OP_GETFH);
            (*operations.add(2)).nfs_resop4_u.opgetfh.status = nfsstat4_NFS4_OK;
            let handle = libc::malloc(1).cast::<c_char>();
            assert!(!handle.is_null());
            *handle = 13;
            (*operations.add(2))
                .nfs_resop4_u
                .opgetfh
                .GETFH4res_u
                .resok4
                .object = nfs_fh4 {
                nfs_fh4_len: 1,
                nfs_fh4_val: handle,
            };
            *operations.add(3) = res(nfs_opnum4_NFS4_OP_READ);
            (*operations.add(3)).nfs_resop4_u.opread.status = nfsstat4_NFS4ERR_IO;
        }
        let response = CompoundRes {
            res: reply(nfsstat4_NFS4ERR_IO, unsafe {
                std::slice::from_raw_parts_mut(operations, 4)
            }),
        };
        let report = map.analyze(&response).unwrap();
        assert_eq!(report.failure.unwrap().op_index, 3);
        let mut opened = Vec::new();
        response.for_each_open_result(map.executed_ranges(&report), |handle, stateid| {
            let bytes = unsafe {
                std::slice::from_raw_parts(
                    handle.nfs_fh4_val as *const u8,
                    handle.nfs_fh4_len as usize,
                )
            };
            opened.push((bytes.to_vec(), stateid.seqid, stateid.other));
        });
        assert_eq!(opened, vec![(vec![13], 11, [12; 12])]);
    }

    #[test]
    fn ignores_open_without_a_successful_getfh_in_the_executed_prefix() {
        let mut map = crate::planner::ExecutionMap::new();
        map.begin(42);
        map.note_ops(3);
        map.end();

        let operations =
            unsafe { libc::calloc(4, std::mem::size_of::<nfs_resop4>()).cast::<nfs_resop4>() };
        assert!(!operations.is_null());
        unsafe {
            *operations.add(0) = res(nfs_opnum4_NFS4_OP_SEQUENCE);
            (*operations.add(0)).nfs_resop4_u.opsequence.sr_status = nfsstat4_NFS4_OK;
            *operations.add(1) = res(nfs_opnum4_NFS4_OP_PUTFH);
            *operations.add(2) = res(nfs_opnum4_NFS4_OP_OPEN);
            (*operations.add(2)).nfs_resop4_u.opopen.status = nfsstat4_NFS4_OK;
            (*operations.add(2))
                .nfs_resop4_u
                .opopen
                .OPEN4res_u
                .resok4
                .stateid = stateid4 {
                seqid: 11,
                other: [12; 12],
            };
            *operations.add(3) = res(nfs_opnum4_NFS4_OP_GETFH);
            (*operations.add(3)).nfs_resop4_u.opgetfh.status = nfsstat4_NFS4ERR_IO;
        }
        let response = CompoundRes {
            res: reply(nfsstat4_NFS4ERR_IO, unsafe {
                std::slice::from_raw_parts_mut(operations, 4)
            }),
        };
        let report = map.analyze(&response).unwrap();
        assert_eq!(report.failure.unwrap().op_index, 3);
        let mut opened = 0;
        response.for_each_open_result(map.executed_ranges(&report), |_, _| opened += 1);
        assert_eq!(opened, 0);
        // OPEN's malformed/reply-loss cleanup scans the submitted ranges,
        // rather than a report's known-success prefix. Failed GETFH carries
        // no success union and must not be inspected or visited there either.
        response.for_each_open_result([(1, 4)], |_, _| opened += 1);
        assert_eq!(opened, 0);

        let mut owners = Vec::new();
        crate::client::record_path_open_owners(&response, None, &mut owners);
        assert!(owners.is_empty());
        let handle = crate::client::NfsFh::test_from_bytes([7]);
        crate::client::record_path_open_owners(&response, Some(&handle), &mut owners);
        assert_eq!(owners.len(), 1);
        assert_eq!(owners[0].0, handle);
        assert_eq!(owners[0].1.seqid, 11);
        assert_eq!(owners[0].1.other, [12; 12]);
    }

    #[test]
    fn checked_status_preserves_a_zero_op_compound_failure() {
        let response = CompoundRes {
            res: COMPOUND4res {
                status: nfsstat4_NFS4ERR_MINOR_VERS_MISMATCH,
                tag: utf8string {
                    utf8string_len: 0,
                    utf8string_val: std::ptr::null_mut(),
                },
                resarray: COMPOUND4res__bindgen_ty_1 {
                    resarray_len: 0,
                    resarray_val: std::ptr::null_mut(),
                },
            },
        };
        let error = response.try_op_status(0).unwrap_err();
        assert_eq!(error.op_index, 0);
        assert_eq!(error.status, nfsstat4_NFS4ERR_MINOR_VERS_MISMATCH);
    }

    #[test]
    fn decoded_responses_can_be_freed_concurrently() {
        let threads: Vec<_> = (0..8)
            .map(|_| {
                std::thread::spawn(|| {
                    for _ in 0..100 {
                        let operation = unsafe {
                            libc::calloc(1, std::mem::size_of::<nfs_resop4>()).cast::<nfs_resop4>()
                        };
                        assert!(!operation.is_null());
                        unsafe {
                            (*operation).resop = nfs_opnum4_NFS4_OP_PUTROOTFH;
                            (*operation).nfs_resop4_u.opputrootfh.status = nfsstat4_NFS4_OK;
                        }
                        let res = COMPOUND4res {
                            status: nfsstat4_NFS4_OK,
                            tag: utf8string {
                                utf8string_len: 0,
                                utf8string_val: std::ptr::null_mut(),
                            },
                            resarray: COMPOUND4res__bindgen_ty_1 {
                                resarray_len: 1,
                                resarray_val: operation,
                            },
                        };
                        drop(CompoundRes { res });
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
    }
}

/// Counters for the compounds sent: total count, total operations (including
/// the implicit SEQUENCE), and total encoded request bytes.
pub static COMPOUND_COUNT: AtomicU64 = AtomicU64::new(0);
pub static COMPOUND_OPS: AtomicU64 = AtomicU64::new(0);
pub static COMPOUND_BYTES: AtomicU64 = AtomicU64::new(0);
pub static COMPOUND_MAX_OPS: AtomicU64 = AtomicU64::new(0);
pub static RPC_CALLS: AtomicU64 = AtomicU64::new(0);
pub static RPC_TIME_US: AtomicU64 = AtomicU64::new(0);

static BYTE_STATS_ENABLED: OnceLock<bool> = OnceLock::new();

/// Whether exact byte telemetry was enabled before the first compound.
pub fn compound_byte_stats_enabled() -> bool {
    BYTE_STATS_ENABLED.get().copied().unwrap_or(false)
}

fn compound_stats_record(args: &COMPOUND4args, encoded_bytes: Option<u64>) {
    let ops = args.argarray.argarray_len as u64;
    COMPOUND_COUNT.fetch_add(1, Ordering::Relaxed);
    COMPOUND_OPS.fetch_add(ops, Ordering::Relaxed);
    COMPOUND_MAX_OPS.fetch_max(ops, Ordering::Relaxed);
    THREAD_COMPOUND_STATS.with(|stats| {
        let (count, total_ops, bytes, max_ops) = stats.get();
        stats.set((count + 1, total_ops + ops, bytes, max_ops.max(ops)));
    });
    static DUMP_ENABLED: OnceLock<bool> = OnceLock::new();
    let dump_enabled =
        *DUMP_ENABLED.get_or_init(|| std::env::var("VNFS_DUMP").as_deref() == Ok("1"));
    if dump_enabled && ops > 100 {
        let mut buf = String::new();
        let n = args.argarray.argarray_val;
        for i in 0..args.argarray.argarray_len as usize {
            use std::fmt::Write;
            // SAFETY: args comes from the live Compound builder and its operation vector
            // owns argarray_len initialized elements for this diagnostic.
            let op = unsafe { (*n.add(i)).argop };
            if i > 0 {
                buf.push(' ');
            }
            let _ = write!(buf, "{}", op);
        }
        use std::io::Write;
        // A diagnostic sink must not replace the result of a completed RPC.
        let _ = writeln!(std::io::stderr().lock(), "[dump] compound ops={ops}: {buf}");
    }
    if let Some(bytes) = encoded_bytes {
        COMPOUND_BYTES.fetch_add(bytes, Ordering::Relaxed);
        THREAD_COMPOUND_STATS.with(|stats| {
            let (count, ops, previous, max_ops) = stats.get();
            stats.set((count, ops, previous + bytes, max_ops));
        });
    }
}

#[cfg(target_os = "linux")]
#[test]
fn failed_compound_dump_still_records_request_stats() {
    const CHILD: &str = "VFSI_DUMP_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let full_device = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "compound::failed_compound_dump_still_records_request_stats",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("VNFS_DUMP", "1")
            .stderr(std::process::Stdio::from(full_device))
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "compound dump child failed: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        return;
    }
    let mut compound = Compound::new();
    for _ in 0..101 {
        compound.putrootfh();
    }
    compound.args.argarray.argarray_len = compound.ops.len() as u_int;
    compound.args.argarray.argarray_val = compound.ops.as_mut_ptr();
    compound_stats_record(&compound.args, Some(424));
    assert_eq!(thread_compound_stats(), (1, 101, 424, 101));
}

/// Aggregate compound statistics, resetting the counters.
pub fn compound_stats() -> (u64, u64, u64, u64) {
    (
        COMPOUND_COUNT.swap(0, Ordering::Relaxed),
        COMPOUND_OPS.swap(0, Ordering::Relaxed),
        COMPOUND_BYTES.swap(0, Ordering::Relaxed),
        COMPOUND_MAX_OPS.swap(0, Ordering::Relaxed),
    )
}

/// Compound statistics for the current thread, resetting only this thread's
/// counters. This is useful for isolating synchronous measurements while
/// other threads continue to use independent clients.
pub fn thread_compound_stats() -> (u64, u64, u64, u64) {
    THREAD_COMPOUND_STATS.with(|stats| stats.replace((0, 0, 0, 0)))
}

/// Aggregate RPC round-trip timing, resetting the counters.
pub fn rpc_stats() -> (u64, u64) {
    (
        RPC_CALLS.swap(0, Ordering::Relaxed),
        RPC_TIME_US.swap(0, Ordering::Relaxed),
    )
}

#[cfg(test)]
#[allow(clippy::undocumented_unsafe_blocks, unsafe_op_in_unsafe_fn)]
mod request_size_tests {
    use super::*;

    #[test]
    fn rpc_codec_counts_only_actual_argument_bytes_without_reencoding() {
        let mut compound = Compound::new();
        compound.tag(b"telemetry");
        compound.putrootfh();
        compound.lookup(b"child");
        let expected = compound.encoded_len_up_to(4096).unwrap().unwrap() as u64;
        compound.args.argarray.argarray_len = compound.ops.len() as u32;
        compound.args.argarray.argarray_val = compound.ops.as_mut_ptr();
        for count_bytes in [false, true] {
            let mut words = vec![0u32; 1024];
            let mut xdr: XDR = unsafe { std::mem::zeroed() };
            unsafe { xdrmem_ncreate(&mut xdr, words.as_mut_ptr().cast(), 4096, xdr_op_XDR_ENCODE) };
            // An unrelated RPC prefix must not be counted as COMPOUND bytes.
            let mut prefix = 123u32;
            assert!(unsafe { xdr_u_int(&mut xdr, &mut prefix) });
            let mut encoded = EncodedCompound {
                args: &mut compound.args,
                count_bytes,
                bytes: 0,
            };
            for attempt in 1..=2 {
                assert!(unsafe {
                    wrap_compound4args(
                        (&mut xdr as *mut XDR).cast(),
                        (&mut encoded as *mut EncodedCompound).cast(),
                    )
                });
                assert_eq!(
                    encoded.bytes,
                    if count_bytes { expected * attempt } else { 0 }
                );
            }
        }
    }

    #[test]
    fn safe_create_union_initializes_each_wire_payload() {
        for (kind, expected) in [
            (nfs_ftype4_NF4DIR, 36),
            (nfs_ftype4_NF4LNK, 40),
            (nfs_ftype4_NF4BLK, 44),
            (nfs_ftype4_NF4CHR, 44),
        ] {
            let mut compound = Compound::new();
            compound.create(b"x", kind, None, None);
            assert_eq!(compound.encoded_len_up_to(1024).unwrap(), Some(expected));
        }
    }

    #[test]
    fn directory_create_encodes_restrictive_mode_in_the_creation_request() {
        let mut compound = Compound::new();
        compound.create(b"private", nfs_ftype4_NF4DIR, None, Some(0o700));
        let args = unsafe { &compound.ops[0].nfs_argop4_u.opcreate };
        assert_eq!(args.createattrs.attrmask.bitmap4_len, 2);
        assert_eq!(args.createattrs.attrmask.map[1], 1 << (FATTR4_MODE % 32));
        let bytes = unsafe {
            std::slice::from_raw_parts(
                args.createattrs.attr_vals.attrlist4_val.cast::<u8>(),
                args.createattrs.attr_vals.attrlist4_len as usize,
            )
        };
        assert_eq!(bytes, &0o700u32.to_be_bytes());
    }
    #[test]
    fn symlink_nverify_encodes_type_before_guarded_setattr() {
        let mut compound = Compound::new();
        compound.nverify_type(nfs_ftype4_NF4LNK);
        compound.setattr(Some(0o640), None);
        assert_eq!(compound.ops.len(), 2);
        assert_eq!(compound.ops[0].argop, nfs_opnum4_NFS4_OP_NVERIFY);
        assert_eq!(compound.ops[1].argop, nfs_opnum4_NFS4_OP_SETATTR);
        let op = &compound.ops[0];
        let args = unsafe { op.nfs_argop4_u.opnverify };
        assert_eq!(args.obj_attributes.attrmask.bitmap4_len, 1);
        assert_eq!(args.obj_attributes.attrmask.map[0], 1 << FATTR4_TYPE);
        let values = unsafe {
            std::slice::from_raw_parts(
                args.obj_attributes.attr_vals.attrlist4_val.cast::<u8>(),
                args.obj_attributes.attr_vals.attrlist4_len as usize,
            )
        };
        assert_eq!(values, &nfs_ftype4_NF4LNK.to_be_bytes());
    }

    #[test]
    fn ownership_setattr_encodes_numeric_ids_in_attribute_order() {
        let mut compound = Compound::new();
        compound.setattr_ownership(
            Some(0o640),
            Some(9),
            (Some(10001), Some(42)),
            None,
            None,
            &stateid4 {
                seqid: 0,
                other: [0; 12],
            },
        );
        let args = unsafe { compound.ops[0].nfs_argop4_u.opsetattr };
        assert_eq!(args.obj_attributes.attrmask.bitmap4_len, 2);
        assert_eq!(args.obj_attributes.attrmask.map[0], 1 << (FATTR4_SIZE % 32));
        assert_eq!(
            args.obj_attributes.attrmask.map[1],
            (1 << (FATTR4_MODE % 32))
                | (1 << (FATTR4_OWNER % 32))
                | (1 << (FATTR4_OWNER_GROUP % 32))
        );
        let vals = unsafe {
            std::slice::from_raw_parts(
                args.obj_attributes.attr_vals.attrlist4_val.cast::<u8>(),
                args.obj_attributes.attr_vals.attrlist4_len as usize,
            )
        };
        let mut expected = 9u64.to_be_bytes().to_vec();
        expected.extend_from_slice(&0o640u32.to_be_bytes());
        expected.extend_from_slice(b"\x00\x00\x00\x0510001\x00\x00\x00\x00\x00\x00\x0242\x00\x00");
        assert_eq!(vals, expected);
    }

    #[test]
    fn bounded_xdr_size_counts_variable_payload_and_sequence() {
        // Independent XDR oracle: header 12 + padded tag, PUTROOTFH 4,
        // LOOKUP 8 + padded name, WRITE 36 + padded data. SEQUENCE adds 36.
        // Exercise both sides of the four-byte padding boundaries separately.
        for (tag_len, name_len, data_len) in (0..=5)
            .flat_map(|len| [(len, 1, 1), (1, len, 1), (1, 1, len)])
            .chain([(9, 233, 4097)])
        {
            let padded = |len: usize| len.div_ceil(4) * 4;
            let expected = 60 + padded(tag_len) + padded(name_len) + padded(data_len);
            let mut compound = Compound::new();
            compound.tag(&vec![b't'; tag_len]);
            compound.putrootfh();
            compound.lookup(&vec![b'x'; name_len]);
            compound.write(
                &unsafe { std::mem::zeroed() },
                0,
                stable_how4_FILE_SYNC4,
                &vec![7; data_len],
            );
            for sequence_bytes in [0, 36] {
                if sequence_bytes != 0 {
                    let mut sequence: nfs_argop4 = unsafe { std::mem::zeroed() };
                    sequence.argop = nfs_opnum4_NFS4_OP_SEQUENCE;
                    compound.prepend_sequence(sequence);
                }
                let expected = expected + sequence_bytes;
                assert_eq!(
                    compound.encoded_len_up_to(8192).unwrap(),
                    Some(expected),
                    "tag={tag_len}, name={name_len}, data={data_len}, sequence={sequence_bytes}"
                );
                assert_eq!(
                    compound.encoded_len_up_to(expected).unwrap(),
                    Some(expected)
                );
                assert_eq!(compound.encoded_len_up_to(expected - 1).unwrap(), None);
            }
        }
    }

    #[test]
    fn fixed_bytes_compound_payload_pointers_survive_growth() {
        let mut compound = Compound::new();
        let mut source = [0, 255, 17, 42];
        let expected = source;
        let (ptr, len) = compound.keep(&source);
        source.fill(99);
        compound.tag(b"retained-tag");
        let tag_ptr = compound.args.tag.utf8string_val;
        // Force growth of the outer list without moving its boxed payloads.
        let capacity = compound.keep.capacity();
        for _ in 0..=capacity {
            compound.keep(b"another payload");
        }
        assert!(compound.keep.capacity() > capacity);
        assert_eq!(compound.args.tag.utf8string_val, tag_ptr);
        assert_eq!(compound.tag_bytes(), b"retained-tag");
        let retained = unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len as usize) };
        assert_eq!(retained, expected);
        assert_eq!(compound.keep(&[]).1, 0);
    }

    #[test]
    fn invalid_names_fail_before_dispatch_but_opaque_bytes_are_allowed() {
        let mut compound = Compound::new();
        compound.tag(b"opaque\0tag");
        compound.putrootfh();
        assert!(compound.encoded_len_up_to(4096).unwrap().is_some());
        compound.rename(b"old", b"new\0name");
        let error = compound.encoded_len_up_to(4096).unwrap_err();
        assert_eq!(error.op_index, 1);
        assert_eq!(error.status, nfsstat4_NFS4ERR_INVAL);
    }

    #[test]
    fn preflight_cache_is_invalidated_by_compound_mutations() {
        let mut compound = Compound::new();
        compound.tag(b"first");
        compound.putrootfh();
        let first = compound.encoded_len_up_to(4096).unwrap().unwrap();
        assert_eq!(compound.size_check.get(), Some((4096, Some(first))));
        assert_eq!(compound.encoded_len_up_to(4096).unwrap(), Some(first));

        compound.lookup(b"child");
        assert_eq!(compound.size_check.get(), None);
        let second = compound.encoded_len_up_to(4096).unwrap().unwrap();
        assert!(second > first);

        compound.tag(b"a-longer-compound-tag");
        assert_eq!(compound.size_check.get(), None);
        assert!(compound.encoded_len_up_to(4096).unwrap().unwrap() > second);
    }
}

#[cfg(test)]
mod open_identity_tests {
    use super::*;

    #[test]
    fn failed_getfh_preserves_the_need_to_retire_a_successful_named_open() {
        let mut request = Compound::new();
        assert!(!request.has_open());
        request.open_claim_null(
            0,
            OPEN4_SHARE_ACCESS_READ,
            OPEN4_SHARE_DENY_NONE,
            1,
            b"owner",
            no_create_how(),
            b"file",
        );
        request.getfh();
        assert!(request.has_named_open() && request.has_open());

        // XDR_FREE owns and frees this zero-initialized operation array.
        // OPEN_DELEGATE_NONE and empty attrset storage require no allocation.
        // SAFETY: calloc allocates space for two fully initialized zeroed ops.
        let operations =
            unsafe { libc::calloc(2, std::mem::size_of::<nfs_resop4>()).cast::<nfs_resop4>() };
        assert!(!operations.is_null());
        // SAFETY: both writes stay within the exclusively owned two-op array;
        // opcode/status select matching initialized union arms.
        unsafe {
            (*operations).resop = nfs_opnum4_NFS4_OP_OPEN;
            (*operations).nfs_resop4_u.opopen.status = nfsstat4_NFS4_OK;
            (*operations.add(1)).resop = nfs_opnum4_NFS4_OP_GETFH;
            (*operations.add(1)).nfs_resop4_u.opgetfh.status = nfsstat4_NFS4ERR_ACCESS;
        }
        let mut res = empty_response(nfsstat4_NFS4ERR_ACCESS);
        res.resarray.resarray_val = operations;
        res.resarray.resarray_len = 2;
        let reply = CompoundRes { res };
        assert!(validate_response_ops(&request.ops, &reply.res).is_ok());
        assert!(request.has_unaddressed_open(&reply));

        let mut retained = Compound::new();
        retained.open_claim_fh(OPEN4_SHARE_ACCESS_READ, 1, b"retained-owner");
        assert!(
            retained.has_open(),
            "lost CLAIM_FH replies can hide acquired stateids"
        );
        assert!(
            !retained.has_named_open(),
            "known CLAIM_FH operands do not require GETFH"
        );
    }
}
