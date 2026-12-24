//! Independent vector outcomes. Result position identifies the input.

/// Rejection before dispatch, or one outcome for every accepted input.
/// After dispatch, infrastructure failures belong in the affected input slots.
pub type EachResult<T> = crate::IoResult<Vec<OpResult<T>>>;

/// The outcome of one input in an [`EachResult`], identified by its position.
pub type OpResult<T> = Result<T, OpError>;

/// Knowledge about an unsuccessful logical operation, not retry permission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureState {
    /// No part of this logical input was submitted.
    NotAttempted,
    /// A definite unsuccessful outcome; confirmed partial effects are possible.
    Failed,
    /// Additional effects may have occurred beyond any confirmed progress.
    Unknown,
}

/// Confirmed I/O progress before a logical operation failed.
/// A read prefix is not a successful whole-file read; EOF does not indicate
/// whether the logical operation completed. Counts never describe sibling inputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IoProgress {
    /// Confirmed read prefix for recovery and native I/O consumers.
    /// [`Vfsi::vread_ops_each`](crate::api::Vfsi::vread_ops_each) discards it on failure.
    Read(crate::api::ReadOutput),
    /// Contiguous acknowledged prefix of this input's write payload.
    /// Unknown completion can still mean additional bytes were written.
    Write { bytes_written: usize },
    /// End of the contiguous prefix accepted by successful stream callbacks.
    /// The failing callback may have consumed additional bytes; this offset
    /// does not authorize replay or describe un-emitted prefetched data.
    Stream { next_offset: u64 },
}

/// One input's failure, with native cause and completion knowledge.
/// The vector slot supplies identity; the cause has no logical input index.
/// Progress storage is allocated only for errors with confirmed I/O progress.
#[derive(Debug)]
pub struct OpError {
    cause: std::io::Error,
    state: FailureState,
    progress: Option<Box<IoProgress>>,
    interrupted_read_after_progress: bool,
}
impl OpError {
    pub fn not_attempted(cause: std::io::Error) -> Self {
        Self::new(cause, FailureState::NotAttempted, None)
    }
    pub fn failed(cause: std::io::Error, progress: Option<IoProgress>) -> Self {
        Self::new(cause, FailureState::Failed, progress)
    }
    pub fn unknown(cause: std::io::Error, progress: Option<IoProgress>) -> Self {
        Self::new(cause, FailureState::Unknown, progress)
    }
    fn new(cause: std::io::Error, state: FailureState, progress: Option<IoProgress>) -> Self {
        Self {
            cause,
            state,
            progress: progress.map(Box::new),
            interrupted_read_after_progress: false,
        }
    }
    /// Attach diagnostics without changing completion knowledge or progress.
    pub fn with_context(
        mut self,
        operation: &'static str,
        path: impl Into<std::path::PathBuf>,
    ) -> Self {
        self.cause = crate::internal::errors::with_context(self.cause, operation, path);
        self
    }
    pub(crate) fn append_diagnostic(&mut self, message: String) {
        let cause = std::mem::replace(&mut self.cause, std::io::ErrorKind::Other.into());
        self.cause = crate::internal::errors::append_message(cause, message);
    }
    pub fn cause(&self) -> &std::io::Error {
        &self.cause
    }
    pub const fn state(&self) -> FailureState {
        self.state
    }
    /// Confirmed progress, when the operation reports it.
    /// Application-facing [`Vfsi::vread_ops_each`](crate::api::Vfsi::vread_ops_each) errors return `None`.
    pub fn progress(&self) -> Option<&IoProgress> {
        self.progress.as_deref()
    }
    pub(crate) fn valid_write_progress(&self, requested: usize) -> bool {
        match self.progress() {
            None => true,
            Some(IoProgress::Write { bytes_written }) => {
                self.state != FailureState::NotAttempted && *bytes_written <= requested
            }
            Some(IoProgress::Read(_) | IoProgress::Stream { .. }) => false,
        }
    }
    pub(crate) fn discard_read_progress(&mut self) {
        if matches!(self.progress(), Some(IoProgress::Read(read)) if read.bytes_read() != 0)
            && self.cause.kind() == std::io::ErrorKind::Interrupted
        {
            self.interrupted_read_after_progress = true;
        }
        self.progress = None;
    }
    /// Standard I/O retries plain interruptions. Preserve the cause while
    /// making an interruption after a confirmed prefix terminal.
    pub(crate) fn into_std_read_cause(self) -> std::io::Error {
        if self.interrupted_read_after_progress {
            crate::internal::errors::suppress_interrupted(self.cause)
        } else {
            self.cause
        }
    }
    /// Move the cause, completion state and confirmed progress into an adapter
    /// without cloning an owned read prefix.
    pub fn into_parts(self) -> (std::io::Error, FailureState, Option<IoProgress>) {
        (
            self.cause,
            self.state,
            self.progress.map(|progress| *progress),
        )
    }
    /// Deliberately discard completion/progress information for a lossy adapter.
    /// This conversion provides no execution-order or retry guarantee.
    pub fn into_cause(self) -> std::io::Error {
        self.cause
    }
}
impl std::fmt::Display for OpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.state, self.cause)
    }
}
impl std::error::Error for OpError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.cause)
    }
}

/// Explicitly retain a shared original without moving or copying confirmed I/O
/// progress. Kept in backend support, outside the application error API.
pub fn share_op_cause(error: &mut OpError) -> std::sync::Arc<std::io::Error> {
    crate::error::standard::share_in_place(&mut error.cause)
}
