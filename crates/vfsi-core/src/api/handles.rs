use super::IoResult;
use std::path::Path;

/// Owned handle to one open file instance.
///
/// A descriptor is the handle to the instance; this contract does not require
/// exposing a numeric OS descriptor. [`crate::Fd`] is a backend-assigned numeric
/// slot, while implementations such as `vfsi_sync::OpenFile` own cleanup.
///
/// This is neither an underlying filesystem-object ID nor a protocol
/// filehandle such as an NFS filehandle. Separate opens of the same object
/// yield separate instances. Borrowed requests preserve the instance's
/// lifetime; clients validate connection ownership before dispatch.
///
/// Clients validate ownership before I/O and report positional progress.
/// Standard-I/O adapters manage their own independent cursors. `ReadOp` borrows handles directly; constructing it does no I/O.
/// A backend must retain ownership of live descriptors through cleanup failures.
pub trait OpenedFile {
    /// Diagnostic name supplied at open. Empty for files reopened by object handle.
    /// The name may point to a different object after a rename.
    fn path(&self) -> &Path;
    /// Close without surrendering cleanup ownership on failure. After an
    /// ambiguous failure, reconcile/close rather than resume ordinary I/O.
    fn try_close(&mut self) -> IoResult<()>;
    /// Local close ownership only, not proof of remote liveness after failure.
    fn is_closed(&self) -> bool;
    /// Consuming close: on failure the handle is lost and Drop queues cleanup
    /// best-effort. The backend retains uncertain ownership without assuming
    /// that another CLOSE submission is safe. Prefer `try_close` when
    /// cleanup failures need reconciliation.
    fn close(self) -> IoResult<()>
    where
        Self: Sized;
}

/// Owned directory retaining the opened object's identity after rename or path
/// replacement. Paths are diagnostic only; clients validate ownership and live
/// state before handle-rooted operations. Failed `try_close` retains cleanup ownership.
pub trait OpenedDir {
    /// Diagnostic name captured at open, not current path or identity.
    fn path(&self) -> &Path;
    /// Close while retaining cleanup ownership on failure.
    fn try_close(&mut self) -> IoResult<()>;
    /// Local close ownership, not proof of remote liveness after failure.
    fn is_closed(&self) -> bool;
    /// Consuming close; on failure Drop queues best-effort cleanup.
    fn close(self) -> IoResult<()>
    where
        Self: Sized;
}
