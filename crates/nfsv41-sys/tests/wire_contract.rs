#![cfg_attr(
    test,
    allow(clippy::undocumented_unsafe_blocks, unsafe_op_in_unsafe_fn)
)]
//! Independent wire fixtures catch encoder/decoder bugs hidden by round trips.
use nfsv41_sys::*;
use std::os::raw::c_char;
mod support;

// COMPOUND: empty tag, minor=1, one PUTFH (op 22), three-byte handle + padding.
const PUTFH: [u8; 24] = [
    0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 22, 0, 0, 0, 3, 0xaa, 0xbb, 0xcc, 0,
];

#[test]
fn putfh_encoding_matches_an_independent_wire_fixture() {
    unsafe {
        let mut handle = [0xaa_u8, 0xbb, 0xcc];
        let mut op: nfs_argop4 = std::mem::zeroed();
        op.argop = nfs_opnum4_NFS4_OP_PUTFH;
        op.nfs_argop4_u.opputfh.object.nfs_fh4_len = 3;
        op.nfs_argop4_u.opputfh.object.nfs_fh4_val = handle.as_mut_ptr().cast();
        let mut args: COMPOUND4args = std::mem::zeroed();
        args.minorversion = 1;
        args.argarray.argarray_len = 1;
        args.argarray.argarray_val = &mut op;
        assert_eq!(support::encode_compound(&mut args), PUTFH);
    }
}

#[test]
fn putfh_decoder_rejects_every_truncated_wire_prefix() {
    unsafe {
        for length in 0..=PUTFH.len() {
            // Keep allocated, aligned storage even for the empty prefix:
            // an empty Vec<u8>'s dangling pointer is not a valid XDR buffer.
            // Only `length` bytes are exposed to the decoder.
            let mut bytes = PUTFH.to_vec();
            let mut xdr: XDR = std::mem::zeroed();
            xdrmem_ncreate(
                &mut xdr,
                bytes.as_mut_ptr() as *mut c_char,
                length as u32,
                xdr_op_XDR_DECODE,
            );
            let mut args: COMPOUND4args = std::mem::zeroed();
            let success = xdr_wrap_COMPOUND4args(&mut xdr, &mut args);
            if success {
                assert_eq!(args.minorversion, 1);
                assert_eq!(args.argarray.argarray_len, 1);
                let handle = (*args.argarray.argarray_val).nfs_argop4_u.opputfh.object;
                assert_eq!(
                    std::slice::from_raw_parts(
                        handle.nfs_fh4_val.cast::<u8>(),
                        handle.nfs_fh4_len as usize
                    ),
                    &[0xaa, 0xbb, 0xcc]
                );
            }
            // Decode can allocate a partial tree before rejecting truncation.
            xdr_wrap_COMPOUND4args(&raw mut xdr_free_null_stream, &mut args);
            assert_eq!(
                success,
                length == PUTFH.len(),
                "wire prefix length {length}"
            );
        }
    }
}

#[test]
fn putfh_failure_reply_uses_the_error_union_arm() {
    unsafe {
        // Overall NOENT, empty tag, one PUTFH result, NOENT. There is no
        // success payload to encode in this operation's error arm.
        let golden = [0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 22, 0, 0, 0, 2];
        let mut op: nfs_resop4 = std::mem::zeroed();
        op.resop = nfs_opnum4_NFS4_OP_PUTFH;
        op.nfs_resop4_u.opputfh.status = nfsstat4_NFS4ERR_NOENT;
        let mut reply: COMPOUND4res = std::mem::zeroed();
        reply.status = nfsstat4_NFS4ERR_NOENT;
        reply.resarray.resarray_len = 1;
        reply.resarray.resarray_val = &mut op;
        assert_eq!(support::encode_res(&mut reply), golden);
    }
}

#[test]
fn copy_notify_success_uses_rfc_netloc_numbers_and_array() {
    unsafe {
        let mut location: netloc4 = std::mem::zeroed();
        location.nl_type = netloc_type4_NL4_NETADDR;
        location.__bindgen_anon_1.nl_addr = netaddr4 {
            r_netid: c"tcp".as_ptr().cast_mut(),
            r_addr: c"127.0.0.1.8.1".as_ptr().cast_mut(),
        };
        let mut op: nfs_resop4 = std::mem::zeroed();
        op.resop = nfs_opnum4_NFS4_OP_COPY_NOTIFY;
        let grant = &mut op.nfs_resop4_u.opoffload_notify;
        grant.cnr_lease_time.seconds = 60;
        grant.cnr_stateid.seqid = 1;
        grant.cnr_source_server_len = 1;
        grant.cnr_source_server_val = &mut location;
        let mut reply: COMPOUND4res = std::mem::zeroed();
        reply.resarray.resarray_len = 1;
        reply.resarray.resarray_val = &mut op;
        // Status, empty tag, one result, opcode, success, lease, stateid,
        // one NL4_NETADDR, netid and universal address with XDR padding.
        let mut expected: Vec<_> = [0u32, 0, 1, 61, 0, 0, 60, 0, 1, 0, 0, 0, 1, 3, 3]
            .into_iter()
            .flat_map(u32::to_be_bytes)
            .collect();
        expected.extend(b"tcp\0");
        expected.extend(13u32.to_be_bytes());
        expected.extend(b"127.0.0.1.8.1\0\0\0");
        assert_eq!(support::encode_res(&mut reply), expected);
    }
}

#[test]
fn try_group_wire_prefixes_and_inner_failure() {
    let request = [
        0u32, 2, 1, 129, 0x564e0101, 3, 0xaabbcc00, 1, 0x61000000, 4096,
    ];
    let reply = [0u32, 0, 1, 129, 0, 0x564e0101, 2, 2, 0, 0, 0, 0, 0, 0, 0, 0];
    unsafe {
        let meta = [
            0u32, 2, 1, 129, 0x564e0102, 3, 0xaabbcc00, 1, 0x61000000, 9, 1, 16,
        ];
        let ok = [0u32, 0, 1, 129, 0, 0x564e0102, 3, 0, 9, 1, 16, 8, 0, 42];
        let miss = [0u32, 0, 1, 129, 0, 0x564e0102, 2, 2, 9];
        let link = [0u32, 0, 1, 129, 0, 0x564e0102, 3, 0, 27, 1, 0x61000000];
        for (words, is_request) in [
            (&request[..], true),
            (&reply[..], false),
            (&meta[..], true),
            (&ok[..], false),
            (&miss[..], false),
            (&link[..], false),
        ] {
            let golden: Vec<_> = words.iter().flat_map(|w| w.to_be_bytes()).collect();
            for length in 0..=golden.len() {
                let mut wire = golden.clone();
                let mut xdr: XDR = std::mem::zeroed();
                xdrmem_ncreate(
                    &mut xdr,
                    wire.as_mut_ptr().cast(),
                    length as u32,
                    xdr_op_XDR_DECODE,
                );
                let decoded = if is_request {
                    let mut args: COMPOUND4args = std::mem::zeroed();
                    let ok = xdr_wrap_COMPOUND4args(&mut xdr, &mut args);
                    if ok {
                        assert_eq!(
                            (*args.argarray.argarray_val).nfs_argop4_u.optry_group.count,
                            words[9]
                        );
                        assert_eq!(support::encode_compound(&mut args), golden);
                    }
                    xdr_wrap_COMPOUND4args(&raw mut xdr_free_null_stream, &mut args);
                    ok
                } else {
                    let mut res: COMPOUND4res = std::mem::zeroed();
                    let ok = xdr_wrap_COMPOUND4res(&mut xdr, &mut res);
                    if ok {
                        assert_eq!(
                            (*res.resarray.resarray_val).nfs_resop4_u.optry_group.inner,
                            words[7]
                        );
                        assert_eq!(support::encode_res(&mut res), golden);
                    }
                    xdr_wrap_COMPOUND4res(&raw mut xdr_free_null_stream, &mut res);
                    ok
                };
                assert_eq!(decoded, length == golden.len(), "prefix {length}");
            }
        }
    }
}
