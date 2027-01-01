//! Non-recursive, read-only TRY_GROUP recipe. No outer filehandle is inherited.
use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

static OWNER: AtomicU64 = AtomicU64::new(1);

fn reply_bytes(args: TRY_GROUP4args) -> usize {
    if args.count == 0 {
        return 44;
    }
    (44 + WIRE_HANDLE_SIZE.next_multiple_of(4)).saturating_add(
        (args.count as usize)
            .checked_next_multiple_of(4)
            .unwrap_or(usize::MAX),
    )
}

// SAFETY: The operations are decoded XDR arguments. Bound a contiguous run
// before its first OPEN, even if every read returns its maximum payload.
pub(crate) unsafe fn run_bytes(ops: &[nfs_argop4]) -> (usize, usize) {
    let mut count = 0;
    let mut size = 0usize;
    for (i, op) in ops.iter().enumerate() {
        if op.argop != nfs_opnum4_NFS4_OP_TRY_GROUP {
            break;
        }
        // SAFETY: The discriminant above selects this decoded request.
        let args = unsafe { op.nfs_argop4_u.optry_group };
        count += 1;
        size = size.saturating_add(reply_bytes(args));
        if i != 0 {
            size = size.saturating_add(8);
        }
    }
    (size, count)
}

fn component(bytes: &[u8]) -> utf8string {
    utf8string {
        utf8string_len: bytes.len() as u32,
        utf8string_val: bytes.as_ptr().cast_mut().cast(),
    }
}

// SAFETY: The request owns both counted buffers until this function returns.
pub(crate) unsafe fn execute_group(
    args: TRY_GROUP4args,
    export: &mut Export,
    outer: &mut Current,
    out: &mut Words,
    budget: usize,
    client: u64,
) -> Result<(), nfsstat4> {
    if args.version != VNFS_TRY_GROUP_V1 {
        return Err(nfsstat4_NFS4ERR_NOTSUPP);
    }
    let probe = args.path.utf8string_len == 0 && args.root.nfs_fh4_len == 0 && args.count == 0;
    let max = reply_bytes(args);
    if max > budget {
        return Err(nfsstat4_NFS4ERR_REP_TOO_BIG_TO_CACHE);
    }
    out.0
        .try_reserve(max)
        .map_err(|_| nfsstat4_NFS4ERR_RESOURCE)?;
    out.word(args.version);
    if probe {
        out.0.resize(44, 0);
        return Ok(());
    }
    if args.path.utf8string_len == 0 || args.count == 0 {
        return Err(nfsstat4_NFS4ERR_INVAL);
    }
    // SAFETY: The bounded XDR string is nonempty and owned by the request.
    let path = unsafe {
        std::slice::from_raw_parts(
            args.path.utf8string_val.cast::<u8>(),
            args.path.utf8string_len as usize,
        )
    };
    let mut parts = path.split(|&b| b == b'/');
    if parts.clone().count() > 29
        || parts
            .clone()
            .any(|p| p.is_empty() || p == b"." || p == b".." || p.contains(&0))
    {
        return Err(nfsstat4_NFS4ERR_INVAL);
    }
    let leaf = parts.next_back().unwrap();
    // Stop before touching this name. The caller can finish earlier retained
    // reads, close their states and resume at this exact operation.
    if outer.retained_group_open && export.client_open_limit_reached(client) {
        return Err(nfsstat4_NFS4ERR_RESOURCE);
    }
    let mut current = Current::new(2);
    current.group_owner = Some(OWNER.fetch_add(1, Ordering::Relaxed));
    let mut step = 0;
    let mut body = Words::default();
    let mut retained = None;
    let mut cleanup = 0;
    // SAFETY: Each operation below initializes the selected union member.
    // The only pointers refer to the live root handle or path components.
    let result = unsafe {
        let mut run = |op: nfs_argop4, current: &mut Current, body: &mut Words| {
            step += 1;
            body.0.clear();
            if let Some(error) = crate::apply_fault(op.argop).0 {
                return Err(error);
            }
            execute(&op, export, current, body, args.count as usize, client)
        };
        (|| {
            let mut op: nfs_argop4 = std::mem::zeroed();
            op.argop = nfs_opnum4_NFS4_OP_PUTFH;
            op.nfs_argop4_u.opputfh.object = args.root;
            run(op, &mut current, &mut body)?;
            for name in parts {
                op.argop = nfs_opnum4_NFS4_OP_LOOKUP;
                op.nfs_argop4_u.oplookup.objname = component(name);
                run(op, &mut current, &mut body)?;
            }
            op = std::mem::zeroed();
            op.argop = nfs_opnum4_NFS4_OP_OPEN;
            let open = &mut op.nfs_argop4_u.opopen;
            open.share_access = OPEN4_SHARE_ACCESS_READ;
            open.owner.clientid = client;
            open.openhow.opentype = opentype4_OPEN4_NOCREATE;
            open.claim.claim = open_claim_type4_CLAIM_NULL;
            open.claim.open_claim4_u.file = component(leaf);
            run(op, &mut current, &mut body)?;
            let seq = u32::from_be_bytes(body.0[..4].try_into().unwrap());
            op.argop = nfs_opnum4_NFS4_OP_READ;
            op.nfs_argop4_u.opread = READ4args {
                stateid: stateid4 {
                    seqid: 1,
                    other: [0; 12],
                },
                offset: 0,
                count: args.count,
            };
            run(op, &mut current, &mut body)?;
            Ok::<_, nfsstat4>(seq)
        })()
    };
    outer.pending_recalls.append(&mut current.pending_recalls);
    let mut inner = result.err().unwrap_or(0);
    let inline_read = result.is_ok() && body.0[..4] != [0; 4];
    if let (Some(handle), Some(key)) = (current.handle, current.state) {
        if let Ok(seq) = result {
            step += 1;
            if !inline_read {
                match export.wire_handle(handle) {
                    Ok(fh) => retained = Some((fh, key, seq)),
                    Err(e) => inner = status(e),
                }
            }
        }
        if retained.is_none() {
            // Even an injected CLOSE failure cannot orphan a private open.
            cleanup = crate::apply_fault(nfs_opnum4_NFS4_OP_CLOSE).0.unwrap_or(0);
            if let Err(e) = export.close_state(handle, key) {
                cleanup = e;
            }
            if inner == 0 {
                inner = cleanup;
            }
        }
    }
    out.word(step);
    out.word(inner);
    out.word(cleanup);
    if let Some((fh, key, seq)) = retained {
        // Only a retained OPEN changes recovery state across group boundaries.
        outer.pending_group_recovery = true;
        outer.retained_group_open = true;
        out.opaque(&fh);
        encode_stateid(out, key, seq);
    } else {
        out.word(0);
        encode_stateid(out, [0; 12], 0);
    }
    // An inline CLOSE failure cannot undo a confirmed READ.
    if inner == 0 || inline_read {
        out.0.extend_from_slice(&body.0);
    } else {
        out.wide(0);
    }
    Ok(())
}
