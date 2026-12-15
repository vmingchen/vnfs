//! Linux mount-aware client. Only unambiguous NFSv4 AUTH_SYS mounts are
//! promoted to a separate direct NFS connection; everything else stays on
//! the kernel-mounted path.

use crate::Vfsi as _;
use crate::VfsiExt as _;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use crate::{
    DirEntry, Nfs, OpenFlags, OpenOp, OwnedReadResult as ReadOutput, ReadIntoResult,
    ResourceLimits, Result as VfResult, WriteOutput,
};
use vfsi_posix::PosixBackend;
use vfsi_sync::{FsClient, OpenFile};
type NfsClient = FsClient<vfsi_nfs::NfsVecFs>;
type NfsFile = OpenFile<vfsi_nfs::NfsVecFs>;

impl Auto {
    pub(crate) fn check_transfer_mounts_impl(
        &self,
        roots: &[vfsi_core::internal::TransferRoot<'_>],
        max_path_bytes: usize,
    ) -> std::result::Result<(), vfsi_core::IndexedError> {
        self.mounted.check_transfer_mounts(roots, max_path_bytes)
    }

    /// Root all application paths at this existing host directory. For example,
    /// root `/work` plus application `/a` addresses host `/work/a`.
    /// The root is a namespace convention, not a security sandbox.
    pub fn new(root: impl AsRef<Path>) -> VfResult<Self> {
        let requested = root.as_ref();
        let root = fs::canonicalize(requested)
            .map_err(|e| vfsi_core::internal::errors::with_context(e, "connect", requested))?;
        let backend = vfsi_posix::backend(&root)?;
        let root_anchor = backend.root_anchor();
        Ok(Self {
            root_identity: vfsi_nfs::mount::MountAnchor::from_file(&root_anchor),
            root_anchor,
            mounted: FsClient::new(backend),
            root,
            connections: Mutex::new(HashMap::new()),
            retired_connections: Mutex::new(Vec::new()),
            owner: Arc::new(()),
            limits: ResourceLimits::default(),
        })
    }

    pub fn with_limits(mut self, limits: ResourceLimits) -> Self {
        self.limits = limits;
        self.mounted = self.mounted.with_limits(limits);
        // Keep the connection/route identities: already-open handles still
        // belong to these clients. Only replace their per-clone policies.
        let retired = self
            .retired_connections
            .get_mut()
            .unwrap_or_else(|error| error.into_inner());
        retired.retain(|route| route.strong_count() > 0);
        for connection in self
            .connections
            .get_mut()
            .unwrap_or_else(|error| error.into_inner())
            .values_mut()
        {
            if Arc::strong_count(connection) > 1 {
                retired.push(Arc::downgrade(connection));
            }
            let connection = Arc::make_mut(connection);
            connection.client = connection.client.clone().with_limits(limits);
        }
        self
    }
}

/// The backend actually selected for a path. A direct route means a fresh
/// connection was successfully established and its root identity verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoRoute {
    Posix,
    DirectNfs {
        mount_point: PathBuf,
        server: String,
    },
}

struct RoutedDirectoryCursor {
    route: Route,
    backend_path: PathBuf,
    public_path: PathBuf,
    owner: Arc<()>,
    cursor: vfsi_sync::DirPageCursor,
    // The continuation retains the original page's mount exclusions.
    mounted_children: Option<Arc<HashSet<std::ffi::OsString>>>,
}

struct RoutedChildDirectoryCursor(RoutedDirectoryCursor);

struct Resolved {
    route: Route,
    path: PathBuf,
}

/// Opt into mount-aware direct NFS acceleration. Unlike [`crate::posix::Posix`], eligible
/// NFSv4 AUTH_SYS mounts use a separate client and vectorized COMPOUNDs.
///
/// # Consistency
/// Direct operations do not share or invalidate the kernel client's caches.
/// Mixing them with kernel I/O on the same objects (including path aliases)
/// can expose stale data or delayed writes. This is not a transparent caching
/// acceleration. Use `Posix` when kernel coherency semantics are required.
pub struct Auto {
    root: PathBuf,
    root_anchor: Arc<fs::File>,
    root_identity: Option<vfsi_nfs::mount::MountAnchor>,
    mounted: FsClient<PosixBackend>,
    connections: Mutex<HashMap<u64, NfsConnection>>,
    retired_connections: Mutex<Vec<Weak<routing::NfsConnectionState>>>,
    owner: Arc<()>,
    limits: ResourceLimits,
}

impl std::fmt::Debug for Auto {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Auto")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

mod routing;
#[cfg(test)]
use routing::read_mounts;
use routing::{MountTable, NfsConnection, Route};
use vfsi_nfs::mount::AuthSysIdentity;
mod handles;
pub use handles::{AutoDir, AutoFile};
use handles::{AutoDirInner, AutoFileInner, AutoRead, AutoReadInto};
mod dispatch;
#[cfg(test)]
mod tests;
