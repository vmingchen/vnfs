//! Synchronous NFSv4.2 server-to-server transfers for trusted loopback peers.
use super::*;
use std::collections::HashMap;
use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};
use vfsi_nfs::client::{NfsClient, NfsFh};

struct Peers {
    local: SocketAddr,
    allowed: Vec<SocketAddr>,
}
static PEERS: OnceLock<Peers> = OnceLock::new();

pub(crate) fn configure(local: SocketAddr, allowed: Vec<SocketAddr>) -> Result<(), &'static str> {
    if allowed.is_empty() {
        return Ok(());
    }
    if allowed
        .iter()
        .any(|a| !a.ip().is_loopback() || a.port() == 0 || *a == local)
    {
        return Err("--copy-peer needs a different loopback endpoint with a nonzero port");
    }
    PEERS
        .set(Peers { local, allowed })
        .map_err(|_| "duplicate peer configuration")
}

pub(crate) fn enabled() -> bool {
    PEERS.get().is_some()
}

fn address(a: SocketAddr) -> (&'static str, String) {
    (
        if a.is_ipv4() { "tcp" } else { "tcp6" },
        format!("{}.{}.{}", a.ip(), a.port() >> 8, a.port() & 255),
    )
}

// SAFETY: addr's strings belong to the live XDR request.
unsafe fn peer(addr: netaddr4) -> Option<SocketAddr> {
    // SAFETY: decoded netaddr strings are NUL terminated.
    let (netid, uaddr) = unsafe { (CStr::from_ptr(addr.r_netid), CStr::from_ptr(addr.r_addr)) };
    PEERS.get()?.allowed.iter().copied().find(|a| {
        let (id, value) = address(*a);
        netid.to_bytes() == id.as_bytes() && uaddr.to_bytes() == value.as_bytes()
    })
}

const LEASE: Duration = Duration::from_secs(60);
struct Grant {
    owner: u64,
    handle: Handle,
    open: stateid4,
    destination: IpAddr,
    issued: Instant,
    started: bool,
}
static GRANTS: LazyLock<Mutex<HashMap<StateKey, Grant>>> = LazyLock::new(Default::default);

// SAFETY: the caller owns the decoded COPY_NOTIFY arguments through this call.
pub(super) unsafe fn notify(
    export: &Export,
    current: &mut Current,
    client: u64,
    args: COPY_NOTIFY4args,
    out: &mut Words,
) -> Result<(), nfsstat4> {
    let peers = PEERS
        .get()
        .filter(|_| export.copy_offload)
        .ok_or(nfsstat4_NFS4ERR_NOTSUPP)?;
    if args.cna_type != netloc_type4_NL4_NETADDR {
        return Err(nfsstat4_NFS4ERR_PARTNER_NOTSUPP);
    }
    // SAFETY: checked the netaddr discriminator above.
    let destination =
        unsafe { peer(args.__bindgen_anon_1.cna_addr) }.ok_or(nfsstat4_NFS4ERR_PARTNER_NO_AUTH)?;
    let handle = current.handle()?;
    require_regular_file(export, handle)?;
    if current
        .io_file(export, client, handle, args.cna_stateid)?
        .read
        .is_none()
    {
        return Err(nfsstat4_NFS4ERR_OPENMODE);
    }
    let (key, seqid) = current.state_key(args.cna_stateid)?;
    let open = stateid4 {
        seqid,
        other: key.map(|b| b as _),
    };
    let mut grants = GRANTS.lock().unwrap();
    // The lease limits when the first READ can begin. An active transfer
    // survives that deadline while the original open/lock remains valid.
    grants.retain(|_, g| {
        g.issued.elapsed() < LEASE
            || (g.started && current.io_file(export, g.owner, g.handle, g.open).is_ok())
    });
    if grants.len() >= 4096 {
        return Err(nfsstat4_NFS4ERR_RESOURCE);
    }
    let mut id = [0; 12];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut id))
        .map_err(status)?;
    // Open and lock keys start with the boot ID. Async jobs flip its
    // high bit. Keep copy grants outside both namespaces.
    if id[0] & 0x7f == client.to_be_bytes()[0] & 0x7f {
        id[0] ^= 1;
    }
    if id == [0; 12] || id == [255; 12] || grants.contains_key(&id) {
        return Err(nfsstat4_NFS4ERR_RESOURCE);
    }
    grants.insert(
        id,
        Grant {
            owner: client,
            handle,
            open,
            destination: destination.ip(),
            issued: Instant::now(),
            started: false,
        },
    );
    current.state = Some(id);
    out.wide(LEASE.as_secs());
    out.word(0);
    encode_stateid(out, id, 1);
    out.word(1);
    out.word(3); // NL4_NETADDR on the wire.
    let (netid, uaddr) = address(peers.local);
    out.opaque(netid.as_bytes());
    out.opaque(uaddr.as_bytes());
    Ok(())
}

pub(super) fn cancel(client: u64, handle: Handle, id: stateid4) -> bool {
    let key = id.other.map(|b| b.to_ne_bytes()[0]);
    let mut grants = GRANTS.lock().unwrap();
    if grants
        .get(&key)
        .is_some_and(|g| id.seqid == 1 && g.owner == client && g.handle == handle)
    {
        grants.remove(&key);
        true
    } else {
        false
    }
}

pub(super) fn reader<'a>(
    current: &Current,
    export: &'a Export,
    handle: Handle,
    id: stateid4,
) -> Option<Result<&'a Arc<File>, nfsstat4>> {
    let ip = current.peer?;
    let mut grants = GRANTS.lock().unwrap();
    let g = grants.get_mut(&id.other.map(|b| b.to_ne_bytes()[0]))?;
    if !g.started && g.issued.elapsed() >= LEASE {
        return Some(Err(nfsstat4_NFS4ERR_PARTNER_NO_AUTH));
    }
    if id.seqid != 1 || handle != g.handle || ip != g.destination {
        return Some(Err(nfsstat4_NFS4ERR_BAD_STATEID));
    }
    let reader = current.io_data(export, g.owner, handle, g.open, false);
    if reader.is_ok() {
        g.started = true;
    }
    Some(reader)
}

pub(crate) struct ForeignSource {
    handle: NfsFh,
    peer: Option<SocketAddr>,
}

// Defer peer validation to COPY so PUTFH and SAVEFH accept opaque handles.
// SAFETY: ops is a live decoded compound suffix.
pub(crate) unsafe fn foreign(ops: &[nfs_argop4]) -> Option<Result<ForeignSource, nfsstat4>> {
    if ops.len() < 4
        || ops[0].argop != nfs_opnum4_NFS4_OP_PUTFH
        || ops[1].argop != nfs_opnum4_NFS4_OP_SAVEFH
        || ops[2].argop != nfs_opnum4_NFS4_OP_PUTFH
        || ops[3].argop != nfs_opnum4_NFS4_OP_COPY
    {
        return None;
    }
    // SAFETY: selected by the checked opcodes, XDR buffers live throughout.
    unsafe {
        let copy = ops[3].nfs_argop4_u.opcopy;
        if copy.ca_source_server_len == 0 {
            return None;
        }
        let locations = std::slice::from_raw_parts(
            copy.ca_source_server_val,
            copy.ca_source_server_len as usize,
        );
        let remote = locations.iter().find_map(|loc| {
            if loc.nl_type == netloc_type4_NL4_NETADDR {
                peer(loc.__bindgen_anon_1.nl_addr)
            } else {
                None
            }
        });
        let raw = ops[0].nfs_argop4_u.opputfh.object;
        if raw.nfs_fh4_len == 0 {
            return Some(Err(nfsstat4_NFS4ERR_BADHANDLE));
        }
        let fh = NfsFh::from_copy_handle(std::slice::from_raw_parts(
            raw.nfs_fh4_val.cast(),
            raw.nfs_fh4_len as usize,
        ));
        Some(
            fh.map(|handle| ForeignSource {
                handle,
                peer: remote,
            })
            .ok_or(nfsstat4_NFS4ERR_BADHANDLE),
        )
    }
}

pub(super) fn pull<'a>(
    lock: &'a RwLock<Export>,
    guard: &mut Option<RwLockWriteGuard<'a, Export>>,
    copy: COPY4args,
    current: &mut Current,
    client: u64,
) -> Result<u64, nfsstat4> {
    let source = current
        .foreign
        .take()
        .filter(|_| enabled())
        .ok_or(nfsstat4_NFS4ERR_NOTSUPP)?;
    let peer = source.peer.ok_or(nfsstat4_NFS4ERR_PARTNER_NO_AUTH)?;
    let fh = source.handle;
    if anonymous(copy.ca_src_stateid) || copy.ca_src_stateid.other == [0; 12] {
        return Err(nfsstat4_NFS4ERR_BAD_STATEID);
    }
    let export = guard.as_deref_mut().unwrap();
    let handle = current.handle()?;
    require_regular_file(export, handle)?;
    export.delegation_conflict(handle, client, true, &mut current.pending_recalls)?;
    let writer = current
        .io_data(export, client, handle, copy.ca_dst_stateid, true)?
        .clone();
    let limit = export.max_write_offset.min(i64::MAX as u64);
    let short_limit = export.short_copy_limit.unwrap_or(u64::MAX);
    let _slot = offload::WorkerSlot::acquire(export.max_copy_workers)?;
    drop(guard.take());
    let mut copied = 0;
    let mut changed = false;
    let result = (|| {
        let mut source = NfsClient::connect_minor_with_timeouts(
            &peer.to_string(),
            2,
            Duration::from_secs(1),
            Duration::from_secs(3),
        )
        .map_err(|_| nfsstat4_NFS4ERR_PARTNER_NOTSUPP)?;
        // Validate the original range before applying short-copy limits or
        // modifying the destination. A READ alone cannot distinguish an
        // offset at EOF from one beyond it.
        let size = source
            .getattr(&fh, &[FATTR4_SIZE])
            .map_err(|_| nfsstat4_NFS4ERR_OFFLOAD_DENIED)?;
        let size = u64::from_be_bytes(
            size.try_into()
                .map_err(|_| nfsstat4_NFS4ERR_OFFLOAD_DENIED)?,
        );
        let available = size
            .checked_sub(copy.ca_src_offset)
            .ok_or(nfsstat4_NFS4ERR_INVAL)?;
        let count = if copy.ca_count == 0 {
            available
        } else {
            copy.ca_count
        };
        if count > available {
            return Err(nfsstat4_NFS4ERR_INVAL);
        }
        if count == 0 {
            // Even a zero-byte COPY needs a valid source grant.
            source
                .read(&fh, &copy.ca_src_stateid, copy.ca_src_offset, 0)
                .map_err(|_| nfsstat4_NFS4ERR_OFFLOAD_DENIED)?;
            return Ok(0);
        }
        check_write_offset(limit, copy.ca_dst_offset, count)?;
        let count = count.min(short_limit);
        while copied < count {
            let offset = copy
                .ca_src_offset
                .checked_add(copied)
                .ok_or(nfsstat4_NFS4ERR_INVAL)?;
            let want = (count - copied).min(1 << 20) as u32;
            let (data, eof) = source
                .read(&fh, &copy.ca_src_stateid, offset, want)
                .map_err(|_| {
                    if changed {
                        nfsstat4_NFS4ERR_IO
                    } else {
                        nfsstat4_NFS4ERR_OFFLOAD_DENIED
                    }
                })?;
            if data.len() > want as usize
                || data.is_empty()
                || (eof && copied + (data.len() as u64) < count)
            {
                return Err(nfsstat4_NFS4ERR_IO);
            }
            changed = true;
            writer
                .write_all_at(&data, copy.ca_dst_offset + copied)
                .map_err(write_status)?;
            copied += data.len() as u64;
        }
        writer.sync_all().map_err(write_status)?;
        Ok(copied)
    })();
    let export = guard.insert(lock.write().unwrap());
    if changed {
        export.refresh_attributes(handle);
    }
    result
}

// After a write starts, neither a partial write nor a failed sync can be
// reported as a pre-transfer rejection that allows streaming fallback.
fn write_status(error: io::Error) -> nfsstat4 {
    match error.raw_os_error() {
        Some(libc::ESTALE | libc::EOPNOTSUPP) => nfsstat4_NFS4ERR_IO,
        _ => status(error),
    }
}

#[test]
fn destination_errors_do_not_signal_retryable_offload_rejection() {
    for errno in [libc::ESTALE, libc::EOPNOTSUPP] {
        assert_eq!(
            write_status(io::Error::from_raw_os_error(errno)),
            nfsstat4_NFS4ERR_IO
        );
    }
    assert_eq!(
        write_status(io::Error::from_raw_os_error(libc::ENOSPC)),
        nfsstat4_NFS4ERR_NOSPC
    );
}
