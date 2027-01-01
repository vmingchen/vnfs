//! Failure attribution and recovery policy for vectorized NFS compounds.
//!
//! NFS stops a COMPOUND at its first failing operation.  Consequently, a
//! short response does not mean that every omitted vector item failed: one
//! item failed and the suffix was never executed.  This module keeps that
//! distinction explicit and centralizes the rules for deciding what may be
//! retried or continued.

use std::{collections::HashMap, fmt};

use nfsv41_sys::{nfsstat4_NFS4ERR_RESOURCE, nfsstat4_NFS4ERR_TOO_MANY_OPS};

use crate::compound::CompoundRes;

/// Per-session, per-operation-shape compound size. Successful work is the
/// only probe: a full compound allows the *next* compound to be a little
/// larger, so learning never adds a network round trip of its own.
#[derive(Clone, Copy, Debug)]
pub(crate) struct AdaptiveBatchSizer {
    current: usize,
    ceiling: usize,
    resource_backoff: u8,
    successes_at_limit: usize,
}

impl AdaptiveBatchSizer {
    pub(crate) fn new(conservative_start: usize, negotiated_capacity: usize) -> Self {
        let ceiling = negotiated_capacity.max(1);
        Self {
            current: conservative_start.max(1).min(ceiling),
            ceiling,
            resource_backoff: 0,
            successes_at_limit: 0,
        }
    }

    /// A nonzero caller cap is a hard maximum, not a request to exceed the
    /// session's learned safe size.
    pub(crate) fn next(&self, remaining: usize, caller_cap: usize) -> usize {
        let cap = if caller_cap == 0 {
            self.current
        } else {
            self.current.min(caller_cap)
        };
        remaining.min(cap)
    }

    pub(crate) fn succeeded(&mut self, attempted: usize, more_work: bool) {
        if !more_work || attempted < self.current.saturating_sub(16) {
            return;
        }
        self.successes_at_limit += 1;
        let needed = 1usize << self.resource_backoff;
        if self.successes_at_limit >= needed {
            // Additive growth probes using ordinary follow-up work. After
            // repeated RESOURCE replies, exponentially more successful
            // compounds are required before the next upward probe.
            self.current = self.current.saturating_add(8).min(self.ceiling);
            self.successes_at_limit = 0;
        }
    }

    /// RESOURCE can be transient or payload-related; lower the next window
    /// without permanently ruling out larger compounds.
    pub(crate) fn resource_rejected(&mut self, attempted: usize) {
        self.current = self.current.min((attempted / 2).max(1));
        self.resource_backoff = self.resource_backoff.saturating_add(1).min(5);
        self.successes_at_limit = 0;
    }

    /// TOO_MANY_OPS is specifically an operation-count limit. Keep rejected
    /// sizes out of future probes, but do not confuse reply length with the
    /// server's actual maximum operation count.
    pub(crate) fn op_limit_rejected(&mut self, attempted: usize) {
        if attempted > 1 {
            self.ceiling = self.ceiling.min(attempted - 1);
            self.current = self.current.min((attempted / 2).max(1));
            self.successes_at_limit = 0;
        }
    }
}

/// A soft batching window for each compound shape in a session. These
/// windows are not protocol maxima: CREATE_SESSION supplies the hard request,
/// response, and operation limits, which dispatch enforces independently.
/// Partial RESOURCE replies affect only the corresponding COMPOUND tag.
/// Repeated rejections before SEQUENCE also constrain the session temporarily
/// because some servers use RESOURCE for a hard operation-count limit.
#[derive(Debug)]
pub(crate) struct AdaptiveCompoundLimits {
    negotiated_ops: usize,
    // Some servers reject oversized requests with RESOURCE before SEQUENCE.
    // Require corroboration, then share a soft ceiling across operation tags.
    rejected: Option<usize>,
    soft_cap: usize,
    successes: usize,
    shapes: HashMap<Box<[u8]>, AdaptiveBatchSizer>,
}

impl AdaptiveCompoundLimits {
    pub(crate) fn new(negotiated_ops: usize) -> Self {
        Self {
            negotiated_ops,
            rejected: None,
            soft_cap: negotiated_ops,
            successes: 0,
            shapes: HashMap::new(),
        }
    }

    fn starting_ops(tag: &[u8], negotiated_ops: usize) -> usize {
        match tag {
            b"removev" => 26, // SEQUENCE + PUTFH + 24 REMOVEs
            b"lookupv" => 73, // SEQUENCE + 24 × (PUTFH, LOOKUP, GETFH)
            // These shapes can retry a semantic resource rejection without
            // replaying a mutation. Leave potentially mutating shapes at the
            // already negotiated maximum rather than probing upward into an
            // avoidable partial side effect.
            b"lookup_typev" | b"getattrv" | b"getattrv1" | b"vstatfs_impl" | b"readlinkv"
            | b"readv" | b"readv1" | b"readv2" | b"readdir_children" | b"readdir_pages" => 96,
            _ => negotiated_ops,
        }
    }

    pub(crate) fn limit(&self, tag: &[u8]) -> usize {
        self.shapes
            .get(tag)
            .map_or_else(
                || Self::starting_ops(tag, self.negotiated_ops).min(self.negotiated_ops),
                |size| size.next(usize::MAX, 0),
            )
            .min(self.soft_cap)
    }

    pub(crate) fn observe(&mut self, tag: &[u8], sent_ops: usize, status: u32, reply_ops: usize) {
        // Never use a partial reply as evidence of a server-wide limit.
        // Ignore tiny requests and allow occasional probes after recovery.
        if status == nfsstat4_NFS4ERR_RESOURCE && reply_ops == 0 && sent_ops > 32 {
            if let Some(previous) = self.rejected {
                self.soft_cap = self.soft_cap.min(previous.min(sent_ops) - 1);
            }
            self.rejected = Some(sent_ops);
            self.successes = 0;
        } else if status == NFS_OK && self.rejected.is_some() {
            if self.rejected.is_some_and(|n| sent_ops >= n) {
                self.rejected = None;
                self.soft_cap = self.negotiated_ops;
            } else {
                self.successes += 1;
                if self.successes >= 4096 {
                    self.successes = 0;
                    self.soft_cap = (self.soft_cap + 8).min(self.negotiated_ops);
                    if self.soft_cap == self.negotiated_ops {
                        self.rejected = None;
                    }
                }
            }
        }
        if let Some(limit) = self.shapes.get_mut(tag) {
            Self::record(limit, sent_ops, status, reply_ops);
            return;
        }
        let mut limit = AdaptiveBatchSizer::new(
            Self::starting_ops(tag, self.negotiated_ops),
            self.negotiated_ops,
        );
        Self::record(&mut limit, sent_ops, status, reply_ops);
        self.shapes.insert(Box::from(tag), limit);
    }

    fn record(limit: &mut AdaptiveBatchSizer, sent_ops: usize, status: u32, _reply_ops: usize) {
        if status == NFS_OK {
            // Builders reserve headroom for path resolution. Treat a compound
            // within 16 operations of the current cap as useful evidence.
            limit.succeeded(sent_ops, true);
        } else if status == nfsstat4_NFS4ERR_RESOURCE {
            limit.resource_rejected(sent_ops);
        } else if status == nfsstat4_NFS4ERR_TOO_MANY_OPS {
            limit.op_limit_rejected(sent_ops);
        }
    }
}

pub(crate) const NFS_OK: u32 = 0;

/// Minimal response interface, separated from the XDR-backed response so the
/// planner can be tested with deterministic synthetic replies.
pub(crate) trait ReplyView {
    fn status(&self) -> u32;
    fn nops(&self) -> usize;
    fn op_status(&self, index: usize) -> u32;
}

impl ReplyView for CompoundRes {
    fn status(&self) -> u32 {
        self.status()
    }

    fn nops(&self) -> usize {
        self.nops()
    }

    fn op_status(&self, index: usize) -> u32 {
        self.op_status(index)
    }
}

/// A mutation compound can be resent with a smaller budget only when the
/// reply proves no mutating operation ran. All `batch_ops` mutation shapes
/// begin with a non-mutating PUTFH after the implicit SEQUENCE. A failure
/// inside OPEN/WRITE/CLOSE/etc. is *not* safe to replay, even at item zero.
pub(crate) fn resource_rejected_before_mutation<R: ReplyView>(reply: &R) -> bool {
    if reply.status() != nfsstat4_NFS4ERR_RESOURCE
        && reply.status() != nfsstat4_NFS4ERR_TOO_MANY_OPS
    {
        return false;
    }
    match reply.nops() {
        0 | 1 => true,
        2 => reply.op_status(1) != NFS_OK,
        _ => false,
    }
}

/// Maps response-operation positions to caller-visible vector items.
#[derive(Debug)]
pub(crate) struct ExecutionMap {
    /// `(caller index, first op, end op exclusive)` per vector item.
    pub ranges: Vec<(usize, usize, usize)>,
    /// Next response index. Index zero is the implicit SEQUENCE operation.
    pub next: usize,
}

impl Default for ExecutionMap {
    fn default() -> Self {
        Self::new()
    }
}

impl ExecutionMap {
    pub(crate) fn new() -> Self {
        Self {
            ranges: Vec::new(),
            next: 1,
        }
    }

    pub(crate) fn begin(&mut self, caller: usize) {
        self.ranges.push((caller, self.next, self.next));
    }

    pub(crate) fn note_ops(&mut self, count: usize) {
        self.next = self.next.saturating_add(count);
    }

    pub(crate) fn end(&mut self) {
        if let Some(last) = self.ranges.last_mut() {
            last.2 = self.next;
        }
    }

    /// Successful items are a prefix in execution order: analyze stops at
    /// the first failing operation. Borrow their ranges directly instead of
    /// searching once per completed caller (which makes extraction quadratic).
    pub(crate) fn completed_ranges(&self, report: &ExecutionReport) -> &[(usize, usize, usize)] {
        &self.ranges[..report.completed_count]
    }

    /// Operation ranges whose success is confirmed, including the successful
    /// prefix of the first failed item. Cleanup uses this to capture resources
    /// such as stateids created before a later operation in that item failed.
    #[cfg(test)]
    pub(crate) fn executed_ranges(
        &self,
        report: &ExecutionReport,
    ) -> impl Iterator<Item = (usize, usize)> + '_ {
        let completed = self
            .completed_ranges(report)
            .iter()
            .map(|(_, start, end)| (*start, *end));
        let failed_prefix = report.failure.and_then(|failure| {
            self.ranges
                .iter()
                .find(|(caller, _, _)| *caller == failure.caller)
                .map(|(_, start, _)| (*start, failure.op_index))
        });
        completed.chain(failed_prefix)
    }

    pub(crate) fn analyze<R: ReplyView>(
        &self,
        reply: &R,
    ) -> Result<ExecutionReport, MalformedReply> {
        if reply.nops() == 0 {
            if reply.status() != NFS_OK {
                return Ok(ExecutionReport {
                    completed_count: 0,
                    failure: None,
                    compound_failure: Some(reply.status()),
                    compound_failure_op: None,
                });
            }
            return Err(MalformedReply::MissingSequence);
        }
        if reply.op_status(0) != NFS_OK {
            return Ok(ExecutionReport {
                completed_count: 0,
                failure: None,
                compound_failure: Some(reply.op_status(0)),
                compound_failure_op: Some(0),
            });
        }

        let mut completed_count = 0;
        let mut failure = None;

        for &(caller, start, end) in &self.ranges {
            if start >= reply.nops() {
                break;
            }

            let mut failed_op = None;
            for op_index in start..end.min(reply.nops()) {
                let status = reply.op_status(op_index);
                if status != NFS_OK {
                    failed_op = Some(ItemFailure {
                        caller,
                        op_index,
                        status,
                    });
                    break;
                }
            }

            if let Some(item_failure) = failed_op {
                // RFC 5661 requires execution to stop at the first failed op.
                if reply.nops() != item_failure.op_index + 1 {
                    return Err(MalformedReply::OperationsAfterFailure {
                        failed_op: item_failure.op_index,
                        actual: reply.nops(),
                    });
                }
                if reply.status() != item_failure.status {
                    return Err(MalformedReply::StatusMismatch {
                        compound: reply.status(),
                        operation: item_failure.status,
                    });
                }
                failure = Some(item_failure);
                break;
            }

            if end > reply.nops() {
                return Err(MalformedReply::TruncatedItem {
                    caller,
                    expected_end: end,
                    actual: reply.nops(),
                });
            }
            completed_count += 1;
        }

        let (compound_failure, compound_failure_op) =
            if failure.is_none() && reply.status() != NFS_OK {
                // A failing trailing op (for example CLOSE) can intentionally sit
                // outside all item ranges. The caller decides how to handle it.
                let op_index = reply.nops() - 1;
                let operation = reply.op_status(op_index);
                if operation != reply.status() {
                    return Err(MalformedReply::StatusMismatch {
                        compound: reply.status(),
                        operation,
                    });
                }
                (Some(reply.status()), Some(op_index))
            } else {
                (None, None)
            };

        Ok(ExecutionReport {
            completed_count,
            failure,
            compound_failure,
            compound_failure_op,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ItemFailure {
    pub caller: usize,
    pub op_index: usize,
    pub status: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ExecutionReport {
    /// Number of successful ranges at the start of the submitted compound.
    pub completed_count: usize,
    pub failure: Option<ItemFailure>,
    pub compound_failure: Option<u32>,
    /// Response-op index for a SEQUENCE or trailing-op failure. `None` means
    /// the server rejected the compound before returning any operation.
    pub compound_failure_op: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RequestSafety {
    ReadOnly,
    Mutation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FailureCause {
    /// An item returned an ordinary NFS status. Independent suffix items were
    /// not executed and may be submitted in a fresh compound.
    ItemStatus,
    /// The request exceeded a server-side compound resource limit.
    ResourceLimit,
    /// No response was received. `exact_replay` means the NFS session slot can
    /// replay the identical request and return its cached response.
    Transport { exact_replay: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RecoveryAction {
    ContinueSuffix,
    /// Replay the identical request on the same NFS session slot.
    ReplaySame,
    /// Establish a fresh session before logically retrying a side-effect-free
    /// request; the current slot is poisoned after an ambiguous transport.
    ReconnectAndRetry,
    SplitAndRetry,
    ReturnFailure,
    Ambiguous,
}

/// Decide recovery without conflating "failed" and "never executed" items.
pub(crate) fn recovery_action(
    safety: RequestSafety,
    cause: FailureCause,
    independent_suffix: bool,
) -> RecoveryAction {
    match cause {
        FailureCause::ItemStatus if independent_suffix => RecoveryAction::ContinueSuffix,
        FailureCause::ItemStatus => RecoveryAction::ReturnFailure,
        FailureCause::ResourceLimit => RecoveryAction::SplitAndRetry,
        FailureCause::Transport { exact_replay: true } => RecoveryAction::ReplaySame,
        FailureCause::Transport {
            exact_replay: false,
        } => match safety {
            RequestSafety::ReadOnly => RecoveryAction::ReconnectAndRetry,
            RequestSafety::Mutation => RecoveryAction::Ambiguous,
        },
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MalformedReply {
    MissingSequence,
    TruncatedItem {
        caller: usize,
        expected_end: usize,
        actual: usize,
    },
    OperationsAfterFailure {
        failed_op: usize,
        actual: usize,
    },
    StatusMismatch {
        compound: u32,
        operation: u32,
    },
}

impl fmt::Display for MalformedReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingSequence => write!(f, "response omitted SEQUENCE"),
            Self::TruncatedItem {
                caller,
                expected_end,
                actual,
            } => write!(
                f,
                "response truncated caller item {caller}: expected through op {expected_end}, got {actual} ops"
            ),
            Self::OperationsAfterFailure { failed_op, actual } => write!(
                f,
                "response contains operations after failed op {failed_op} ({actual} total ops)"
            ),
            Self::StatusMismatch {
                compound,
                operation,
            } => write!(
                f,
                "compound status {compound} does not match failing operation status {operation}"
            ),
        }
    }
}

/// Reserve space for a full handle and status even on an all-hit wave.
pub(crate) fn try_group_window(
    pending: usize,
    max_ops: usize,
    reply: usize,
    per_read: usize,
    remaining: usize,
) -> (usize, u32) {
    const OVERHEAD: usize = 184;
    let capacity = pending
        .min(max_ops.saturating_sub(1))
        .min((reply / (4096 + OVERHEAD)).max(1))
        .min(remaining.max(1));
    let window = (reply / capacity.max(1)).saturating_sub(OVERHEAD) & !3;
    let count = window
        .min(per_read)
        .min((remaining / capacity.max(1)).max(1));
    (if count == 0 { 0 } else { capacity }, count as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn try_group_reserves_replay_space_and_sequence() {
        for pending in [1, 8, 128, 512] {
            for reply in [0, 183, 188, 4096, 1048320] {
                for remaining in [0, 1, 3, 65536, usize::MAX] {
                    let (n, window) = try_group_window(pending, 256, reply, 65536, remaining);
                    assert!(n <= pending && n < 256);
                    assert!(n * (184 + (window as usize).next_multiple_of(4)) <= reply);
                    assert!(n * window as usize <= remaining.max(1));
                }
            }
        }
        assert_eq!(
            try_group_window(128, 256, 1048320, 65536, usize::MAX).0,
            128
        );
        assert_eq!(try_group_window(128, 8, 1048320, 65536, usize::MAX).0, 7);
    }

    #[derive(Debug)]
    struct MockReply {
        status: u32,
        ops: Vec<u32>,
    }

    impl ReplyView for MockReply {
        fn status(&self) -> u32 {
            self.status
        }

        fn nops(&self) -> usize {
            self.ops.len()
        }

        fn op_status(&self, index: usize) -> u32 {
            self.ops[index]
        }
    }

    fn fixed_map(items: usize, ops_per_item: usize) -> ExecutionMap {
        let mut map = ExecutionMap::new();
        for caller in 0..items {
            map.begin(caller);
            map.note_ops(ops_per_item);
            map.end();
        }
        map
    }

    fn completed_callers(map: &ExecutionMap, report: &ExecutionReport) -> Vec<usize> {
        map.completed_ranges(report)
            .iter()
            .map(|range| range.0)
            .collect()
    }

    fn unexecuted_callers(map: &ExecutionMap, report: &ExecutionReport) -> Vec<usize> {
        let first = report.completed_count + usize::from(report.failure.is_some());
        map.ranges[first..].iter().map(|range| range.0).collect()
    }

    #[test]
    fn executed_ranges_include_successful_prefix_of_failed_item() {
        let mut map = ExecutionMap::new();
        map.begin(71);
        map.note_ops(2);
        map.end();
        map.begin(3);
        map.note_ops(3);
        map.end();

        // SEQUENCE and the first two ops of caller 71 succeeded. Caller 3's
        // first op succeeded and its second op failed.
        let report = map
            .analyze(&MockReply {
                status: 5,
                ops: vec![0, 0, 0, 0, 5],
            })
            .unwrap();
        assert_eq!(report.failure.unwrap().caller, 3);
        assert_eq!(
            map.executed_ranges(&report).collect::<Vec<_>>(),
            [(1, 3), (3, 4)]
        );
    }

    #[test]
    fn allocation_completed_ranges_follow_execution_prefix_for_sparse_callers() {
        let mut map = ExecutionMap::new();
        // Execution order, not numeric caller order, defines the prefix.
        for caller in [71, 3, 999] {
            map.begin(caller);
            map.note_ops(2);
            map.end();
        }
        for successful_items in 0..3 {
            let mut ops = vec![0; 2 + 2 * successful_items];
            *ops.last_mut().unwrap() = 5;
            let report = map.analyze(&MockReply { status: 5, ops }).unwrap();
            assert_eq!(
                map.completed_ranges(&report),
                &map.ranges[..successful_items]
            );
            assert_eq!(
                report.failure.unwrap().caller,
                [71, 3, 999][successful_items]
            );
            assert_eq!(
                unexecuted_callers(&map, &report),
                [71, 3, 999][successful_items + 1..],
            );
        }
        let report = map
            .analyze(&MockReply {
                status: 0,
                ops: vec![0; 7],
            })
            .unwrap();
        assert_eq!(map.completed_ranges(&report), map.ranges);
        let report = map
            .analyze(&MockReply {
                status: 5,
                ops: vec![5],
            })
            .unwrap();
        assert!(map.completed_ranges(&report).is_empty());
        let report = map
            .analyze(&MockReply {
                status: 5,
                ops: vec![0, 0, 0, 0, 0, 0, 0, 5],
            })
            .unwrap();
        assert_eq!(map.completed_ranges(&report), map.ranges);
        assert_eq!(report.compound_failure_op, Some(7));
    }

    #[test]
    fn only_pre_mutation_resource_replies_allow_a_smaller_retry() {
        let resource = nfsstat4_NFS4ERR_RESOURCE;
        assert!(resource_rejected_before_mutation(&MockReply {
            status: resource,
            ops: vec![],
        }));
        assert!(resource_rejected_before_mutation(&MockReply {
            status: resource,
            ops: vec![resource],
        }));
        assert!(resource_rejected_before_mutation(&MockReply {
            status: resource,
            ops: vec![0, resource],
        }));
        // An OPEN could have run before a failing GETFH, or the failure
        // could be in a later item after a successful mutation.
        assert!(!resource_rejected_before_mutation(&MockReply {
            status: resource,
            ops: vec![0, 0, resource],
        }));
        assert!(!resource_rejected_before_mutation(&MockReply {
            status: resource,
            ops: vec![0, 0, 0, 0, resource],
        }));
        assert!(!resource_rejected_before_mutation(&MockReply {
            status: 5,
            ops: vec![0, 5],
        }));
    }

    #[test]
    fn reports_completed_failed_and_unexecuted_separately() {
        let map = fixed_map(4, 3);
        // SEQUENCE + item 0 + item 1's first two ops, the second one fails.
        let reply = MockReply {
            status: 2,
            ops: vec![0, 0, 0, 0, 0, 2],
        };
        let report = map.analyze(&reply).unwrap();
        assert_eq!(completed_callers(&map, &report), vec![0]);
        assert_eq!(
            report.failure,
            Some(ItemFailure {
                caller: 1,
                op_index: 5,
                status: 2,
            })
        );
        assert_eq!(unexecuted_callers(&map, &report), vec![2, 3]);
        assert_eq!(report.compound_failure, None);
    }

    #[test]
    fn exhaustive_failure_positions_preserve_prefix_and_suffix() {
        for items in 1..16 {
            for ops_per_item in 1..8 {
                let map = fixed_map(items, ops_per_item);
                for failed_item in 0..items {
                    for within_item in 0..ops_per_item {
                        let failed_op = 1 + failed_item * ops_per_item + within_item;
                        let mut ops = vec![0; failed_op + 1];
                        ops[failed_op] = 5;
                        let report = map.analyze(&MockReply { status: 5, ops }).unwrap();
                        assert_eq!(
                            completed_callers(&map, &report),
                            (0..failed_item).collect::<Vec<_>>()
                        );
                        assert_eq!(report.failure.unwrap().caller, failed_item);
                        assert_eq!(
                            unexecuted_callers(&map, &report),
                            (failed_item + 1..items).collect::<Vec<_>>()
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn mock_executor_resumes_without_reexecuting_the_prefix() {
        let total = 6usize;
        let failures = [1usize, 4];
        let mut cursor = 0usize;
        let mut executed = vec![0usize; total];
        let mut observed_failures = Vec::new();
        let mut submissions = Vec::new();

        while cursor < total {
            submissions.push(cursor..total);
            let mut map = ExecutionMap::new();
            for caller in cursor..total {
                map.begin(caller);
                map.note_ops(2);
                map.end();
            }
            let next_failure = failures.iter().copied().find(|item| *item >= cursor);
            let reply = match next_failure {
                Some(item) => {
                    let failed_op = 1 + (item - cursor) * 2;
                    let mut ops = vec![0; failed_op + 1];
                    ops[failed_op] = 2;
                    MockReply { status: 2, ops }
                }
                None => MockReply {
                    status: 0,
                    ops: vec![0; 1 + (total - cursor) * 2],
                },
            };
            let report = map.analyze(&reply).unwrap();
            for caller in completed_callers(&map, &report) {
                executed[caller] += 1;
            }
            if let Some(failure) = report.failure {
                executed[failure.caller] += 1;
                observed_failures.push(failure.caller);
                assert_eq!(
                    recovery_action(RequestSafety::ReadOnly, FailureCause::ItemStatus, true),
                    RecoveryAction::ContinueSuffix
                );
                cursor = failure.caller + 1;
            } else {
                cursor = total;
            }
        }

        assert_eq!(submissions, vec![0..6, 2..6, 5..6]);
        assert_eq!(observed_failures, failures);
        assert_eq!(executed, vec![1; total]);
    }

    #[test]
    fn successful_reply_completes_every_item() {
        let map = fixed_map(3, 4);
        let report = map
            .analyze(&MockReply {
                status: 0,
                ops: vec![0; 13],
            })
            .unwrap();
        assert_eq!(completed_callers(&map, &report), vec![0, 1, 2]);
        assert!(report.failure.is_none());
        assert!(unexecuted_callers(&map, &report).is_empty());
    }

    #[test]
    fn sequence_failure_leaves_all_items_unexecuted() {
        let map = fixed_map(3, 2);
        let report = map
            .analyze(&MockReply {
                status: 10026,
                ops: vec![10026],
            })
            .unwrap();
        assert_eq!(report.compound_failure, Some(10026));
        assert_eq!(report.compound_failure_op, Some(0));
        assert_eq!(unexecuted_callers(&map, &report), vec![0, 1, 2]);
    }

    #[test]
    fn trailing_failure_does_not_erase_completed_items() {
        let map = fixed_map(2, 2);
        // One extra trailing operation, such as CLOSE, fails after both item
        // ranges completed successfully.
        let report = map
            .analyze(&MockReply {
                status: 10025,
                ops: vec![0, 0, 0, 0, 0, 10025],
            })
            .unwrap();
        assert_eq!(completed_callers(&map, &report), vec![0, 1]);
        assert_eq!(report.compound_failure, Some(10025));
        assert_eq!(report.compound_failure_op, Some(5));
        assert!(report.failure.is_none());
        assert!(unexecuted_callers(&map, &report).is_empty());
    }

    #[test]
    fn pre_sequence_resource_rejection_is_recoverable() {
        let map = fixed_map(4, 3);
        let report = map
            .analyze(&MockReply {
                status: 10070,
                ops: vec![],
            })
            .unwrap();
        assert_eq!(report.compound_failure, Some(10070));
        assert_eq!(report.compound_failure_op, None);
        assert_eq!(unexecuted_callers(&map, &report), vec![0, 1, 2, 3]);
        assert!(completed_callers(&map, &report).is_empty());
        assert!(report.failure.is_none());
    }

    #[test]
    fn malformed_replies_are_rejected() {
        let map = fixed_map(2, 2);
        assert_eq!(
            map.analyze(&MockReply {
                status: 0,
                ops: vec![],
            }),
            Err(MalformedReply::MissingSequence)
        );
        assert_eq!(
            map.analyze(&MockReply {
                status: 5,
                ops: vec![0, 0],
            }),
            Err(MalformedReply::TruncatedItem {
                caller: 0,
                expected_end: 3,
                actual: 2,
            })
        );
        assert_eq!(
            map.analyze(&MockReply {
                status: 5,
                ops: vec![0, 5, 0],
            }),
            Err(MalformedReply::OperationsAfterFailure {
                failed_op: 1,
                actual: 3,
            })
        );
        assert_eq!(
            map.analyze(&MockReply {
                status: 6,
                ops: vec![0, 5],
            }),
            Err(MalformedReply::StatusMismatch {
                compound: 6,
                operation: 5,
            })
        );
    }

    #[test]
    fn recovery_policy_is_failure_and_side_effect_aware() {
        assert_eq!(
            recovery_action(RequestSafety::ReadOnly, FailureCause::ItemStatus, true),
            RecoveryAction::ContinueSuffix
        );
        assert_eq!(
            recovery_action(RequestSafety::Mutation, FailureCause::ItemStatus, false),
            RecoveryAction::ReturnFailure
        );
        assert_eq!(
            recovery_action(
                RequestSafety::ReadOnly,
                FailureCause::Transport {
                    exact_replay: false
                },
                false
            ),
            RecoveryAction::ReconnectAndRetry
        );
        assert_eq!(
            recovery_action(
                RequestSafety::Mutation,
                FailureCause::Transport {
                    exact_replay: false
                },
                false
            ),
            RecoveryAction::Ambiguous
        );
        assert_eq!(
            recovery_action(
                RequestSafety::Mutation,
                FailureCause::Transport { exact_replay: true },
                false
            ),
            RecoveryAction::ReplaySame
        );
        assert_eq!(
            recovery_action(RequestSafety::ReadOnly, FailureCause::ResourceLimit, false),
            RecoveryAction::SplitAndRetry
        );
    }

    #[test]
    fn planners_are_isolated_when_tests_run_concurrently() {
        let workers: Vec<_> = (0..8)
            .map(|worker| {
                std::thread::spawn(move || {
                    let map = fixed_map(32, 3);
                    let failed_item = worker * 4;
                    let failed_op = 1 + failed_item * 3 + 1;
                    let mut ops = vec![0; failed_op + 1];
                    ops[failed_op] = 70 + worker as u32;
                    let report = map
                        .analyze(&MockReply {
                            status: 70 + worker as u32,
                            ops,
                        })
                        .unwrap();
                    (failed_item, map, report)
                })
            })
            .collect();
        for worker in workers {
            let (failed_item, map, report) = worker.join().unwrap();
            assert_eq!(report.failure.unwrap().caller, failed_item);
            assert_eq!(completed_callers(&map, &report).len(), failed_item);
            assert_eq!(unexecuted_callers(&map, &report).len(), 31 - failed_item);
        }
    }

    #[test]
    fn adaptive_batch_learns_only_from_followup_work() {
        let mut remove = AdaptiveBatchSizer::new(24, 100);
        assert_eq!(remove.next(100, 0), 24);
        remove.succeeded(24, false);
        assert_eq!(remove.next(100, 0), 24);
        remove.succeeded(24, true);
        assert_eq!(remove.next(100, 0), 32);
        assert_eq!(remove.next(100, 5), 5);
        remove.succeeded(5, true);
        assert_eq!(remove.next(100, 0), 32);
    }

    #[test]
    fn resource_backoff_allows_cautious_recovery() {
        let mut remove = AdaptiveBatchSizer::new(24, 100);
        remove.succeeded(24, true);
        remove.resource_rejected(32);
        assert_eq!(remove.next(100, 0), 16);
        remove.succeeded(16, true);
        assert_eq!(remove.next(100, 0), 16);
        remove.succeeded(16, true);
        assert_eq!(remove.next(100, 0), 24);
        remove.resource_rejected(24);
        assert_eq!(remove.next(100, 0), 12);
        for _ in 0..3 {
            remove.succeeded(12, true);
            assert_eq!(remove.next(100, 0), 12);
        }
        remove.succeeded(12, true);
        assert_eq!(remove.next(100, 0), 20);
    }

    #[test]
    fn explicit_operation_limit_remains_a_hard_ceiling() {
        let mut remove = AdaptiveBatchSizer::new(24, 100);
        remove.op_limit_rejected(24);
        assert_eq!(remove.next(100, 0), 12);
        for _ in 0..20 {
            let take = remove.next(100, 0);
            assert!(take < 24);
            remove.succeeded(take, true);
        }
        assert_eq!(remove.next(100, 0), 23);
    }

    #[test]
    fn adaptive_batch_honors_negotiated_limit_and_is_shape_local() {
        let mut remove = AdaptiveBatchSizer::new(24, 7);
        let lookup = AdaptiveBatchSizer::new(24, 40);
        assert_eq!(remove.next(100, 0), 7);
        assert_eq!(lookup.next(100, 0), 24);
        remove.resource_rejected(7);
        assert_eq!(lookup.next(100, 0), 24);
    }

    #[test]
    fn statistics_shape_starts_conservatively_and_backs_off_after_partial_resource_failure() {
        for status in [nfsstat4_NFS4ERR_RESOURCE, nfsstat4_NFS4ERR_TOO_MANY_OPS] {
            let mut limits = AdaptiveCompoundLimits::new(256);
            assert_eq!(limits.limit(b"vstatfs_impl"), 96);
            // Forty-seven items plus SEQUENCE, rejected after two complete items.
            limits.observe(b"vstatfs_impl", 95, status, 7);
            assert_eq!(limits.limit(b"vstatfs_impl"), 47);
            assert_eq!(limits.limit(b"getattrv"), 96);
        }
        assert_eq!(AdaptiveCompoundLimits::new(32).limit(b"vstatfs_impl"), 32);
    }

    #[test]
    fn every_compound_shape_learns_without_extra_requests() {
        let mut limits = AdaptiveCompoundLimits::new(256);
        assert_eq!(limits.limit(b"removev"), 26);
        assert_eq!(limits.limit(b"lookupv"), 73);
        assert_eq!(limits.limit(b"readv1"), 96);
        limits.observe(b"readv1", 82, NFS_OK, 82);
        assert_eq!(limits.limit(b"readv1"), 104);
        assert_eq!(limits.limit(b"removev"), 26);
        limits.observe(b"removev", 26, NFS_OK, 26);
        assert_eq!(limits.limit(b"removev"), 34);
    }

    #[test]
    fn mutating_shapes_recover_after_transient_resource_rejection() {
        let mut limits = AdaptiveCompoundLimits::new(256);
        assert_eq!(limits.limit(b"openv1"), 256);
        limits.observe(b"openv1", 200, NFS_OK, 200);
        assert_eq!(limits.limit(b"openv1"), 256);
        limits.observe(b"openv1", 200, nfsstat4_NFS4ERR_RESOURCE, 90);
        assert_eq!(limits.limit(b"openv1"), 100);
        limits.observe(b"openv1", 100, NFS_OK, 100);
        assert_eq!(limits.limit(b"openv1"), 100);
        limits.observe(b"openv1", 100, NFS_OK, 100);
        assert_eq!(limits.limit(b"openv1"), 108);
    }

    #[test]
    fn resource_feedback_is_shape_local_and_not_a_permanent_ceiling() {
        let mut limits = AdaptiveCompoundLimits::new(256);
        limits.observe(b"writev1", 90, nfsstat4_NFS4ERR_RESOURCE, 40);
        assert_eq!(limits.limit(b"writev1"), 45);
        assert_eq!(limits.limit(b"readv1"), 96);
        limits.observe(b"readv1", 96, nfsstat4_NFS4ERR_TOO_MANY_OPS, 0);
        assert_eq!(limits.limit(b"readv1"), 48);
    }

    #[test]
    fn negotiated_limit_always_wins() {
        let mut limits = AdaptiveCompoundLimits::new(30);
        assert_eq!(limits.limit(b"openv1"), 30);
        for _ in 0..10 {
            limits.observe(b"openv1", 30, NFS_OK, 30);
        }
        assert_eq!(limits.limit(b"openv1"), 30);
    }
}
