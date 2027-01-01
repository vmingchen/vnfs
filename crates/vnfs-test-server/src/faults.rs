use std::num::NonZeroUsize;
use std::time::Duration;

use nfsv41_sys::*;

use crate::export::Conflict;
use crate::operations::{Words, encode_lock_denied, lock_range};

pub const CALLBACK_PROBE: nfs_opnum4 = 0x8000_0000;
pub const GETATTR_CALLBACK: nfs_opnum4 = 0x8000_0003;
pub const RECALL_CALLBACK: nfs_opnum4 = 0x8000_0004;
pub const LAYOUT_RECALL_CALLBACK: nfs_opnum4 = 0x8000_0005;
pub const LOCK_CALLBACK: nfs_opnum4 = 0x8000_000d;
pub const OFFLOAD_CALLBACK: nfs_opnum4 = 0x8000_000f;
pub const COPY_WORKER: nfs_opnum4 = 0x8000_003c;
pub const COPY_SYNC_WORKER: nfs_opnum4 = 0x9000_003c;

macro_rules! statuses {
    ($($code:ident),+ $(,)?) => {
        &[$((stringify!($code), $code)),+]
    };
}

// The wire error codes defined by the NFSv4.0, 4.1, and 4.2 bindings.
const STATUSES: &[(&str, nfsstat4)] = statuses![
    nfsstat4_NFS4ERR_PERM,
    nfsstat4_NFS4ERR_NOENT,
    nfsstat4_NFS4ERR_IO,
    nfsstat4_NFS4ERR_NXIO,
    nfsstat4_NFS4ERR_ACCESS,
    nfsstat4_NFS4ERR_EXIST,
    nfsstat4_NFS4ERR_XDEV,
    nfsstat4_NFS4ERR_NOTDIR,
    nfsstat4_NFS4ERR_ISDIR,
    nfsstat4_NFS4ERR_INVAL,
    nfsstat4_NFS4ERR_FBIG,
    nfsstat4_NFS4ERR_NOSPC,
    nfsstat4_NFS4ERR_ROFS,
    nfsstat4_NFS4ERR_MLINK,
    nfsstat4_NFS4ERR_NAMETOOLONG,
    nfsstat4_NFS4ERR_NOTEMPTY,
    nfsstat4_NFS4ERR_DQUOT,
    nfsstat4_NFS4ERR_STALE,
    nfsstat4_NFS4ERR_BADHANDLE,
    nfsstat4_NFS4ERR_BAD_COOKIE,
    nfsstat4_NFS4ERR_NOTSUPP,
    nfsstat4_NFS4ERR_TOOSMALL,
    nfsstat4_NFS4ERR_SERVERFAULT,
    nfsstat4_NFS4ERR_BADTYPE,
    nfsstat4_NFS4ERR_DELAY,
    nfsstat4_NFS4ERR_SAME,
    nfsstat4_NFS4ERR_DENIED,
    nfsstat4_NFS4ERR_EXPIRED,
    nfsstat4_NFS4ERR_LOCKED,
    nfsstat4_NFS4ERR_GRACE,
    nfsstat4_NFS4ERR_FHEXPIRED,
    nfsstat4_NFS4ERR_SHARE_DENIED,
    nfsstat4_NFS4ERR_WRONGSEC,
    nfsstat4_NFS4ERR_CLID_INUSE,
    nfsstat4_NFS4ERR_RESOURCE,
    nfsstat4_NFS4ERR_MOVED,
    nfsstat4_NFS4ERR_NOFILEHANDLE,
    nfsstat4_NFS4ERR_MINOR_VERS_MISMATCH,
    nfsstat4_NFS4ERR_STALE_CLIENTID,
    nfsstat4_NFS4ERR_STALE_STATEID,
    nfsstat4_NFS4ERR_OLD_STATEID,
    nfsstat4_NFS4ERR_BAD_STATEID,
    nfsstat4_NFS4ERR_BAD_SEQID,
    nfsstat4_NFS4ERR_NOT_SAME,
    nfsstat4_NFS4ERR_LOCK_RANGE,
    nfsstat4_NFS4ERR_SYMLINK,
    nfsstat4_NFS4ERR_RESTOREFH,
    nfsstat4_NFS4ERR_LEASE_MOVED,
    nfsstat4_NFS4ERR_ATTRNOTSUPP,
    nfsstat4_NFS4ERR_NO_GRACE,
    nfsstat4_NFS4ERR_RECLAIM_BAD,
    nfsstat4_NFS4ERR_RECLAIM_CONFLICT,
    nfsstat4_NFS4ERR_BADXDR,
    nfsstat4_NFS4ERR_LOCKS_HELD,
    nfsstat4_NFS4ERR_OPENMODE,
    nfsstat4_NFS4ERR_BADOWNER,
    nfsstat4_NFS4ERR_BADCHAR,
    nfsstat4_NFS4ERR_BADNAME,
    nfsstat4_NFS4ERR_BAD_RANGE,
    nfsstat4_NFS4ERR_LOCK_NOTSUPP,
    nfsstat4_NFS4ERR_OP_ILLEGAL,
    nfsstat4_NFS4ERR_DEADLOCK,
    nfsstat4_NFS4ERR_FILE_OPEN,
    nfsstat4_NFS4ERR_ADMIN_REVOKED,
    nfsstat4_NFS4ERR_CB_PATH_DOWN,
    nfsstat4_NFS4ERR_BADIOMODE,
    nfsstat4_NFS4ERR_BADLAYOUT,
    nfsstat4_NFS4ERR_BAD_SESSION_DIGEST,
    nfsstat4_NFS4ERR_BADSESSION,
    nfsstat4_NFS4ERR_BADSLOT,
    nfsstat4_NFS4ERR_COMPLETE_ALREADY,
    nfsstat4_NFS4ERR_CONN_NOT_BOUND_TO_SESSION,
    nfsstat4_NFS4ERR_DELEG_ALREADY_WANTED,
    nfsstat4_NFS4ERR_BACK_CHAN_BUSY,
    nfsstat4_NFS4ERR_LAYOUTTRYLATER,
    nfsstat4_NFS4ERR_LAYOUTUNAVAILABLE,
    nfsstat4_NFS4ERR_NOMATCHING_LAYOUT,
    nfsstat4_NFS4ERR_RECALLCONFLICT,
    nfsstat4_NFS4ERR_UNKNOWN_LAYOUTTYPE,
    nfsstat4_NFS4ERR_SEQ_MISORDERED,
    nfsstat4_NFS4ERR_SEQUENCE_POS,
    nfsstat4_NFS4ERR_REQ_TOO_BIG,
    nfsstat4_NFS4ERR_REP_TOO_BIG,
    nfsstat4_NFS4ERR_REP_TOO_BIG_TO_CACHE,
    nfsstat4_NFS4ERR_RETRY_UNCACHED_REP,
    nfsstat4_NFS4ERR_UNSAFE_COMPOUND,
    nfsstat4_NFS4ERR_TOO_MANY_OPS,
    nfsstat4_NFS4ERR_OP_NOT_IN_SESSION,
    nfsstat4_NFS4ERR_HASH_ALG_UNSUPP,
    nfsstat4_NFS4ERR_CLIENTID_BUSY,
    nfsstat4_NFS4ERR_PNFS_IO_HOLE,
    nfsstat4_NFS4ERR_SEQ_FALSE_RETRY,
    nfsstat4_NFS4ERR_BAD_HIGH_SLOT,
    nfsstat4_NFS4ERR_DEADSESSION,
    nfsstat4_NFS4ERR_ENCR_ALG_UNSUPP,
    nfsstat4_NFS4ERR_PNFS_NO_LAYOUT,
    nfsstat4_NFS4ERR_NOT_ONLY_OP,
    nfsstat4_NFS4ERR_WRONG_CRED,
    nfsstat4_NFS4ERR_WRONG_TYPE,
    nfsstat4_NFS4ERR_DIRDELEG_UNAVAIL,
    nfsstat4_NFS4ERR_REJECT_DELEG,
    nfsstat4_NFS4ERR_RETURNCONFLICT,
    nfsstat4_NFS4ERR_DELEG_REVOKED,
    nfsstat4_NFS4ERR_PARTNER_NOTSUPP,
    nfsstat4_NFS4ERR_PARTNER_NO_AUTH,
    nfsstat4_NFS4ERR_UNION_NOTSUPP,
    nfsstat4_NFS4ERR_OFFLOAD_DENIED,
    nfsstat4_NFS4ERR_WRONG_LFS,
    nfsstat4_NFS4ERR_BADLABEL,
    nfsstat4_NFS4ERR_OFFLOAD_NO_REQS,
    nfsstat4_NFS4ERR_NOXATTR,
    nfsstat4_NFS4ERR_XATTR2BIG,
];

struct Trigger {
    operation: nfs_opnum4,
    remaining: usize,
}

impl Trigger {
    fn parse(spec: &str) -> Result<Self, &'static str> {
        let (operation, occurrence) = spec
            .split_once(':')
            .ok_or("expected OPERATION:OCCURRENCE")?;
        let operation = match operation {
            "LOOKUP" => nfs_opnum4_NFS4_OP_LOOKUP,
            "ACCESS" => nfs_opnum4_NFS4_OP_ACCESS,
            "GETFH" => nfs_opnum4_NFS4_OP_GETFH,
            "LOOKUPP" => nfs_opnum4_NFS4_OP_LOOKUPP,
            "NVERIFY" => nfs_opnum4_NFS4_OP_NVERIFY,
            "PUTFH" => nfs_opnum4_NFS4_OP_PUTFH,
            "PUTPUBFH" => nfs_opnum4_NFS4_OP_PUTPUBFH,
            "PUTROOTFH" => nfs_opnum4_NFS4_OP_PUTROOTFH,
            "RESTOREFH" => nfs_opnum4_NFS4_OP_RESTOREFH,
            "SAVEFH" => nfs_opnum4_NFS4_OP_SAVEFH,
            "VERIFY" => nfs_opnum4_NFS4_OP_VERIFY,
            "SECINFO" => nfs_opnum4_NFS4_OP_SECINFO,
            "SECINFO_NO_NAME" => nfs_opnum4_NFS4_OP_SECINFO_NO_NAME,
            "TEST_STATEID" => nfs_opnum4_NFS4_OP_TEST_STATEID,
            "GETATTR" => nfs_opnum4_NFS4_OP_GETATTR,
            "READDIR" => nfs_opnum4_NFS4_OP_READDIR,
            "OPEN" => nfs_opnum4_NFS4_OP_OPEN,
            "OPEN_CONFIRM" => nfs_opnum4_NFS4_OP_OPEN_CONFIRM,
            "OPEN_DOWNGRADE" => nfs_opnum4_NFS4_OP_OPEN_DOWNGRADE,
            "LOCK" => nfs_opnum4_NFS4_OP_LOCK,
            "LOCKT" => nfs_opnum4_NFS4_OP_LOCKT,
            "LOCKU" => nfs_opnum4_NFS4_OP_LOCKU,
            "FREE_STATEID" => nfs_opnum4_NFS4_OP_FREE_STATEID,
            "SEQUENCE" => nfs_opnum4_NFS4_OP_SEQUENCE,
            "BIND_CONN_TO_SESSION" => nfs_opnum4_NFS4_OP_BIND_CONN_TO_SESSION,
            "EXCHANGE_ID" => nfs_opnum4_NFS4_OP_EXCHANGE_ID,
            "CREATE_SESSION" => nfs_opnum4_NFS4_OP_CREATE_SESSION,
            "DESTROY_SESSION" => nfs_opnum4_NFS4_OP_DESTROY_SESSION,
            "DESTROY_CLIENTID" => nfs_opnum4_NFS4_OP_DESTROY_CLIENTID,
            "RECLAIM_COMPLETE" => nfs_opnum4_NFS4_OP_RECLAIM_COMPLETE,
            "SETCLIENTID" => nfs_opnum4_NFS4_OP_SETCLIENTID,
            "SETCLIENTID_CONFIRM" => nfs_opnum4_NFS4_OP_SETCLIENTID_CONFIRM,
            "RENEW" => nfs_opnum4_NFS4_OP_RENEW,
            "RELEASE_LOCKOWNER" => nfs_opnum4_NFS4_OP_RELEASE_LOCKOWNER,
            "CLOSE" => nfs_opnum4_NFS4_OP_CLOSE,
            "COPY" => nfs_opnum4_NFS4_OP_COPY,
            "COPY_WORKER" => COPY_WORKER,
            "COPY_SYNC_WORKER" => COPY_SYNC_WORKER,
            "CB_NULL" => CALLBACK_PROBE,
            "CB_GETATTR" => GETATTR_CALLBACK,
            "CB_RECALL" => RECALL_CALLBACK,
            "CB_LAYOUTRECALL" => LAYOUT_RECALL_CALLBACK,
            "CB_OFFLOAD" => OFFLOAD_CALLBACK,
            "CB_NOTIFY_LOCK" => LOCK_CALLBACK,
            "GETDEVICEINFO" => nfs_opnum4_NFS4_OP_GETDEVICEINFO,
            "GETDEVICELIST" => nfs_opnum4_NFS4_OP_GETDEVICELIST,
            "LAYOUTGET" => nfs_opnum4_NFS4_OP_LAYOUTGET,
            "LAYOUTCOMMIT" => nfs_opnum4_NFS4_OP_LAYOUTCOMMIT,
            "LAYOUTRETURN" => nfs_opnum4_NFS4_OP_LAYOUTRETURN,
            "LAYOUTERROR" => nfs_opnum4_NFS4_OP_LAYOUTERROR,
            "LAYOUTSTATS" => nfs_opnum4_NFS4_OP_LAYOUTSTATS,
            "DELEGRETURN" => nfs_opnum4_NFS4_OP_DELEGRETURN,
            "OFFLOAD_STATUS" => nfs_opnum4_NFS4_OP_OFFLOAD_STATUS,
            "OFFLOAD_CANCEL" => nfs_opnum4_NFS4_OP_OFFLOAD_CANCEL,
            "READ" => nfs_opnum4_NFS4_OP_READ,
            "READ_PLUS" => nfs_opnum4_NFS4_OP_READ_PLUS,
            "SEEK" => nfs_opnum4_NFS4_OP_SEEK,
            "IO_ADVISE" => nfs_opnum4_NFS4_OP_IO_ADVISE,
            "DEALLOCATE" => nfs_opnum4_NFS4_OP_DEALLOCATE,
            "ALLOCATE" => nfs_opnum4_NFS4_OP_ALLOCATE,
            "LINK" => nfs_opnum4_NFS4_OP_LINK,
            "READLINK" => nfs_opnum4_NFS4_OP_READLINK,
            "SETATTR" => nfs_opnum4_NFS4_OP_SETATTR,
            "GETXATTR" => nfs_opnum4_NFS4_OP_GETXATTR,
            "SETXATTR" => nfs_opnum4_NFS4_OP_SETXATTR,
            "LISTXATTR" | "LISTXATTRS" => nfs_opnum4_NFS4_OP_LISTXATTR,
            "REMOVEXATTR" => nfs_opnum4_NFS4_OP_REMOVEXATTR,
            "WRITE" => nfs_opnum4_NFS4_OP_WRITE,
            "COMMIT" => nfs_opnum4_NFS4_OP_COMMIT,
            "CREATE" => nfs_opnum4_NFS4_OP_CREATE,
            "REMOVE" => nfs_opnum4_NFS4_OP_REMOVE,
            "RENAME" => nfs_opnum4_NFS4_OP_RENAME,
            "TRY_GROUP" => nfs_opnum4_NFS4_OP_TRY_GROUP,
            "RENAME2" => nfs_opnum4_NFS4_OP_RENAME2,
            "OPENATTR" => nfs_opnum4_NFS4_OP_OPENATTR,
            "DELEGPURGE" => nfs_opnum4_NFS4_OP_DELEGPURGE,
            "BACKCHANNEL_CTL" => nfs_opnum4_NFS4_OP_BACKCHANNEL_CTL,
            "WANT_DELEGATION" => nfs_opnum4_NFS4_OP_WANT_DELEGATION,
            "GET_DIR_DELEGATION" => nfs_opnum4_NFS4_OP_GET_DIR_DELEGATION,
            "COPY_NOTIFY" => nfs_opnum4_NFS4_OP_COPY_NOTIFY,
            "WRITE_SAME" => nfs_opnum4_NFS4_OP_WRITE_SAME,
            "CLONE" => nfs_opnum4_NFS4_OP_CLONE,
            "SET_SSV" => nfs_opnum4_NFS4_OP_SET_SSV,
            _ => return Err("unknown fault operation"),
        };
        let remaining = occurrence
            .parse::<NonZeroUsize>()
            .map_err(|_| "fault occurrence must be a positive integer")?
            .get();
        Ok(Self {
            operation,
            remaining,
        })
    }

    fn fires(&mut self, operation: nfs_opnum4) -> bool {
        if self.operation != operation || self.remaining == 0 {
            return false;
        }
        self.remaining -= 1;
        self.remaining == 0
    }
}

#[derive(Default)]
pub struct Faults {
    failures: Vec<(Trigger, nfsstat4)>,
    delays: Vec<(Trigger, Duration)>,
    dropped_replies: Vec<(Trigger, bool)>,
}

impl Faults {
    pub fn add_failure(&mut self, spec: &str) -> Result<(), &'static str> {
        let (trigger, status) = spec
            .rsplit_once(':')
            .ok_or("expected OPERATION:OCCURRENCE:STATUS")?;
        let trigger = Trigger::parse(trigger)?;
        let name = status.strip_prefix("NFS4ERR_").unwrap_or(status);
        let status = STATUSES
            .iter()
            .find_map(|(key, code)| {
                (key.strip_prefix("nfsstat4_NFS4ERR_") == Some(name)).then_some(*code)
            })
            .ok_or("unknown fault status")?;
        self.failures.push((trigger, status));
        Ok(())
    }

    pub fn add_delay(&mut self, spec: &str) -> Result<(), &'static str> {
        let (trigger, millis) = spec
            .rsplit_once(':')
            .ok_or("expected OPERATION:OCCURRENCE:MILLISECONDS")?;
        let millis = millis
            .parse::<u64>()
            .ok()
            .filter(|n| (1..=10_000).contains(n))
            .ok_or("delay must be 1 to 10000 milliseconds")?;
        self.delays
            .push((Trigger::parse(trigger)?, Duration::from_millis(millis)));
        Ok(())
    }

    pub fn delay_before_operation(&mut self, operation: nfs_opnum4) -> Option<Duration> {
        let mut delay = None;
        for (trigger, duration) in &mut self.delays {
            if trigger.fires(operation) {
                delay = Some(delay.map_or(*duration, |prior: Duration| prior.max(*duration)));
            }
        }
        delay
    }

    pub fn add_drop_reply(&mut self, spec: &str, cache_reply: bool) -> Result<(), &'static str> {
        let trigger = Trigger::parse(spec)?;
        if trigger.operation & 0x8000_0000 != 0 {
            return Err("reply-drop rules require an NFS client operation");
        }
        self.dropped_replies.push((trigger, cache_reply));
        Ok(())
    }

    pub fn before_operation(&mut self, operation: nfs_opnum4) -> Option<nfsstat4> {
        let mut failure = None;
        for (trigger, status) in &mut self.failures {
            if trigger.fires(operation) {
                failure = failure.or(Some(*status));
            }
        }
        failure
    }

    pub fn after_operation(&mut self, operation: nfs_opnum4, cache_reply: bool) -> bool {
        let mut drop = false;
        for (trigger, cached) in &mut self.dropped_replies {
            if *cached == cache_reply {
                drop |= trigger.fires(operation);
            }
        }
        drop
    }
}

// SAFETY: The caller supplies a decoded operation whose union matches argop.
#[allow(non_upper_case_globals)]
pub unsafe fn reject(op: &nfs_argop4, status: nfsstat4, out: &mut Words) -> Result<(), nfsstat4> {
    match (op.argop, status) {
        (nfs_opnum4_NFS4_OP_COPY, nfsstat4_NFS4ERR_OFFLOAD_NO_REQS) => {
            out.word(0);
            out.word(0);
        }
        (nfs_opnum4_NFS4_OP_LAYOUTGET, nfsstat4_NFS4ERR_LAYOUTTRYLATER) => out.word(0),
        (nfs_opnum4_NFS4_OP_SETCLIENTID, nfsstat4_NFS4ERR_CLID_INUSE) => {
            // SAFETY: Dispatch selected the decoded SETCLIENTID arguments.
            let args = unsafe { &op.nfs_argop4_u.opsetclientid };
            // SAFETY: The request retains its decoded callback address.
            for field in unsafe { crate::legacy_callback::registration_address(args) } {
                out.opaque(field);
            }
        }
        (nfs_opnum4_NFS4_OP_GETDEVICEINFO, nfsstat4_NFS4ERR_TOOSMALL) => {
            let device = crate::pnfs::DEVICE.get().ok_or(nfsstat4_NFS4ERR_INVAL)?;
            let mut addresses = Words::default();
            device.addresses(&mut addresses);
            out.word(addresses.0.len() as u32);
        }
        (nfs_opnum4_NFS4_OP_LOCK | nfs_opnum4_NFS4_OP_LOCKT, nfsstat4_NFS4ERR_DENIED) => {
            // SAFETY: Both branches read only the union member selected by argop.
            let (offset, length) = unsafe {
                if op.argop == nfs_opnum4_NFS4_OP_LOCK {
                    let args = &op.nfs_argop4_u.oplock;
                    (args.offset, args.length)
                } else {
                    let args = &op.nfs_argop4_u.oplockt;
                    (args.offset, args.length)
                }
            };
            let range = lock_range(nfs_lock_type4_WRITE_LT, offset, length)?;
            // Simulate an external exclusive lock with no associated NFS owner.
            return Err(encode_lock_denied(
                out,
                Conflict {
                    range,
                    client: 0,
                    owner: b"",
                },
                usize::MAX,
            ));
        }
        _ => {}
    }
    Err(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_forechannel_opcode_has_a_fault_selector() {
        // RFC 8881, RFC 7862 and RFC 8276 in wire order, including the
        // obsolete and unsupported operations whose failures can be injected.
        let names = "ACCESS CLOSE COMMIT CREATE DELEGPURGE DELEGRETURN GETATTR GETFH LINK
            LOCK LOCKT LOCKU LOOKUP LOOKUPP NVERIFY OPEN OPENATTR OPEN_CONFIRM OPEN_DOWNGRADE
            PUTFH PUTPUBFH PUTROOTFH READ READDIR READLINK REMOVE RENAME RENEW RESTOREFH
            SAVEFH SECINFO SETATTR SETCLIENTID SETCLIENTID_CONFIRM VERIFY WRITE RELEASE_LOCKOWNER
            BACKCHANNEL_CTL BIND_CONN_TO_SESSION EXCHANGE_ID CREATE_SESSION DESTROY_SESSION
            FREE_STATEID GET_DIR_DELEGATION GETDEVICEINFO GETDEVICELIST LAYOUTCOMMIT LAYOUTGET
            LAYOUTRETURN SECINFO_NO_NAME SEQUENCE SET_SSV TEST_STATEID WANT_DELEGATION
            DESTROY_CLIENTID RECLAIM_COMPLETE ALLOCATE COPY COPY_NOTIFY DEALLOCATE IO_ADVISE
            LAYOUTERROR LAYOUTSTATS OFFLOAD_CANCEL OFFLOAD_STATUS READ_PLUS SEEK WRITE_SAME
            CLONE GETXATTR SETXATTR LISTXATTR REMOVEXATTR RENAME2 TRY_GROUP";
        let mut names = names.split_whitespace();
        for op in (nfs_opnum4_NFS4_OP_ACCESS..=nfs_opnum4_NFS4_OP_REMOVEXATTR)
            .chain([nfs_opnum4_NFS4_OP_RENAME2, nfs_opnum4_NFS4_OP_TRY_GROUP])
        {
            let name = names.next().unwrap();
            let mut faults = Faults::default();
            faults.add_failure(&format!("{name}:1:DELAY")).unwrap();
            assert_eq!(
                faults.before_operation(op),
                Some(nfsstat4_NFS4ERR_DELAY),
                "{name}"
            );
            assert_eq!(faults.before_operation(op), None);
        }
        assert!(names.next().is_none());
    }

    #[test]
    fn failure_status_has_no_extra_payload() {
        let mut faults = Faults::default();
        faults.add_failure("SEQUENCE:1:NFS4ERR_BADSESSION").unwrap();
        faults.add_failure("SETCLIENTID:1:CLID_INUSE").unwrap();
        for rule in [
            "LOCK:1:DENIED",
            "LOCKT:1:DENIED",
            "GETDEVICEINFO:1:TOOSMALL",
        ] {
            faults.add_failure(rule).unwrap();
        }
        faults.add_failure("EXCHANGE_ID:1:CLID_INUSE").unwrap();
        faults.add_failure("LISTXATTRS:1:NFS4ERR_TOOSMALL").unwrap();
        faults.add_failure("LAYOUTGET:1:LAYOUTTRYLATER").unwrap();
        faults.add_failure("COPY:1:OFFLOAD_NO_REQS").unwrap();
        assert_eq!(
            faults.before_operation(nfs_opnum4_NFS4_OP_EXCHANGE_ID),
            Some(nfsstat4_NFS4ERR_CLID_INUSE)
        );
        assert_eq!(
            faults.before_operation(nfs_opnum4_NFS4_OP_LISTXATTR),
            Some(nfsstat4_NFS4ERR_TOOSMALL)
        );
        assert!(faults.add_failure("SEQUENCE:1:NFS4_OK").is_err());
        assert!(faults.add_failure("SEQUENCE:1:REPLAY").is_err());
        assert_eq!(
            faults.before_operation(nfs_opnum4_NFS4_OP_SEQUENCE),
            Some(nfsstat4_NFS4ERR_BADSESSION)
        );
        assert_eq!(faults.before_operation(nfs_opnum4_NFS4_OP_SEQUENCE), None);
    }

    #[test]
    fn cached_and_uncached_rules_count_only_matching_operations() {
        let mut faults = Faults::default();
        assert!(faults.add_drop_reply("CB_NULL:1", true).is_err());
        assert!(faults.add_drop_reply("COPY_WORKER:1", false).is_err());
        faults.add_drop_reply("CLOSE:1", true).unwrap();
        faults.add_drop_reply("CLOSE:2", false).unwrap();
        faults.add_drop_reply("COPY:1", false).unwrap();
        assert!(!faults.after_operation(nfs_opnum4_NFS4_OP_CLOSE, false));
        assert!(faults.after_operation(nfs_opnum4_NFS4_OP_CLOSE, true));
        assert!(!faults.after_operation(nfs_opnum4_NFS4_OP_COPY, true));
        assert!(faults.after_operation(nfs_opnum4_NFS4_OP_COPY, false));
        assert!(faults.after_operation(nfs_opnum4_NFS4_OP_CLOSE, false));
        assert!(!faults.after_operation(nfs_opnum4_NFS4_OP_CLOSE, false));
    }
}
