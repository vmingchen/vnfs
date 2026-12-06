use std::num::NonZeroUsize;
use std::time::Duration;

use nfsv41_sys::*;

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
            "GETATTR" => nfs_opnum4_NFS4_OP_GETATTR,
            "READDIR" => nfs_opnum4_NFS4_OP_READDIR,
            "OPEN" => nfs_opnum4_NFS4_OP_OPEN,
            "CLOSE" => nfs_opnum4_NFS4_OP_CLOSE,
            "COPY" => nfs_opnum4_NFS4_OP_COPY,
            "READ" => nfs_opnum4_NFS4_OP_READ,
            "WRITE" => nfs_opnum4_NFS4_OP_WRITE,
            "COMMIT" => nfs_opnum4_NFS4_OP_COMMIT,
            "CREATE" => nfs_opnum4_NFS4_OP_CREATE,
            "REMOVE" => nfs_opnum4_NFS4_OP_REMOVE,
            "RENAME" => nfs_opnum4_NFS4_OP_RENAME,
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
        let status = match status {
            "IO" => nfsstat4_NFS4ERR_IO,
            "ACCESS" => nfsstat4_NFS4ERR_ACCESS,
            "NOSPC" => nfsstat4_NFS4ERR_NOSPC,
            "DELAY" => nfsstat4_NFS4ERR_DELAY,
            _ => return Err("unknown fault status"),
        };
        self.failures.push((Trigger::parse(trigger)?, status));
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
        self.dropped_replies
            .push((Trigger::parse(spec)?, cache_reply));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_and_uncached_rules_count_only_matching_operations() {
        let mut faults = Faults::default();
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
