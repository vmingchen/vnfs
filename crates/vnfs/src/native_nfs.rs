//! Application-facing NFS constructor and concrete client aliases.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use crate::{IoResult, ResourceLimits, facade::Nfs};
use vfsi_nfs::{
    NfsAuth, NfsClientBuilder, NfsObserver, NfsReadPool, NfsReadPoolOptions, NfsRecoveryPolicy,
};
use vfsi_sync::FsClient;

/// Choose which NFS version to use when connecting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum NfsVersion {
    /// Try NFSv4.2 first and fall back to NFSv4.1 when needed.
    #[default]
    Auto,
    /// Require NFSv4.1.
    V4_1,
    /// Require NFSv4.2.
    V4_2,
}

impl TryFrom<Option<u32>> for NfsVersion {
    type Error = crate::Error;
    fn try_from(value: Option<u32>) -> crate::IoResult<Self> {
        match value {
            None => Ok(Self::Auto),
            Some(1) => Ok(Self::V4_1),
            Some(2) => Ok(Self::V4_2),
            _ => Err(std::io::Error::from(std::io::ErrorKind::InvalidInput)),
        }
    }
}

/// Independent NFS sessions for caller-distributed parallel workloads.
/// Cloning a single [`Nfs`] shares one lock; pool members do not.
#[derive(Clone, Debug)]
pub struct NfsClientPool {
    inner: Arc<NfsClientPoolInner>,
}

#[derive(Debug)]
struct NfsClientPoolInner {
    clients: Vec<Nfs>,
    next: AtomicUsize,
}

impl NfsClientPool {
    /// Return the number of independent clients in the pool.
    pub fn len(&self) -> usize {
        self.inner.clients.len()
    }

    /// Return whether the pool has no clients.
    pub fn is_empty(&self) -> bool {
        self.inner.clients.is_empty()
    }

    /// Borrow a specific member. Clone explicitly to retain an owned client view.
    pub fn client(&self, index: usize) -> Option<&Nfs> {
        self.inner.clients.get(index)
    }

    /// Choose the next independent session in round-robin order.
    pub fn next_client(&self) -> &Nfs {
        let index = self.inner.next.fetch_add(1, Ordering::Relaxed) % self.len();
        &self.inner.clients[index]
    }
}

impl Nfs {
    /// Inspect a supported Linux NFS mount without connecting. Applications
    /// can group operands and translate paths without parsing /proc themselves.
    #[cfg(target_os = "linux")]
    pub fn discover_mount(path: impl AsRef<Path>) -> IoResult<NfsMount> {
        NfsMount::discover(path)
    }
    /// Connect directly using the configuration of a Linux NFS-mounted directory.
    /// Operations use the remote directory as their root, without sharing the
    /// kernel client's cache or falling back to mounted filesystem operations.
    /// For mount path `/mnt/nfs/project`, application `/a` names `project/a`
    /// remotely, not host `/a`. Do not mix direct and kernel access assuming
    /// cache coherence. This namespace root is not a security sandbox.
    pub fn from_mount(path: impl AsRef<Path>) -> IoResult<Nfs> {
        NfsBuilder::from_mount(path)?.connect()
    }

    /// Configure a direct connection to a server by hostname or address.
    pub fn builder(host: impl Into<String>) -> NfsBuilder {
        NfsBuilder {
            inner: NfsClientBuilder::new(host),
            limits: ResourceLimits::default(),
            #[cfg(target_os = "linux")]
            mount: None,
        }
    }

    /// Connect to the server's NFS root using the default settings.
    ///
    /// Use [`Self::builder`] to choose a different root, authentication mode,
    /// or timeout.
    pub fn connect(host: impl Into<String>) -> IoResult<Nfs> {
        Self::builder(host).connect()
    }
}

/// Opaque discovered mount configuration; no backend extraction or credentials.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NfsMount {
    inner: vfsi_nfs::mount::NfsMount,
}
#[cfg(target_os = "linux")]
impl NfsMount {
    /// Inspect a supported absolute Linux NFS directory without connecting.
    pub fn discover(directory: impl AsRef<Path>) -> IoResult<Self> {
        Ok(Self {
            inner: vfsi_nfs::mount::NfsMount::discover(directory)?,
        })
    }

    /// Discover an existing operand and return its path relative to the
    /// discovered session. Directory operands select the directory itself.
    pub fn discover_operand(
        path: impl AsRef<Path>,
        policy: crate::helpers::ResolvePath,
    ) -> IoResult<(Self, PathBuf)> {
        let (base, operand) = policy.split_operand(path)?;
        let mount = Self::discover(&base)?;
        if mount.local_path() != base {
            return Err(std::io::Error::from_raw_os_error(libc::ESTALE));
        }
        Ok((mount, operand))
    }

    /// Open this snapshot with default tuning and normal connect-time revalidation.
    pub fn connect_session(&self) -> IoResult<crate::nfs::mount::NfsMountSession> {
        self.builder()?.connect_session()
    }

    pub fn host(&self) -> &str {
        self.inner.host()
    }
    /// NFSv4 minor version of the discovered kernel mount. Version 2
    /// permits server-side COPY, but a particular server may decline it.
    pub fn minor_version(&self) -> u32 {
        self.inner.minor_version()
    }
    pub fn mount_point(&self) -> &Path {
        self.inner.mount_point()
    }
    pub fn export_root(&self) -> &Path {
        self.inner.export_root()
    }
    pub fn local_path(&self) -> &Path {
        self.inner.local_path()
    }

    /// Group operands from the same mount, device and credentials, even
    /// across subdirectories. This comparison does not revalidate the mount
    /// or determine whether a connected session can be reused.
    pub fn same_mount(&self, other: &Self) -> bool {
        self.inner.same_mount(&other.inner)
    }

    /// Select the mount root for a group of operands. Expanding the scope
    /// repeats discovery there and rejects nested mounts and changed mounts.
    /// An existing root snapshot is returned unchanged.
    pub fn into_mount_root(self) -> IoResult<Self> {
        Ok(Self {
            inner: self.inner.into_mount_root()?,
        })
    }

    /// Build a client from this already-discovered mount configuration.
    ///
    /// This avoids rediscovering the mount when an application first inspects
    /// it (for example, to group operands) and then opens a direct connection.
    pub fn builder(&self) -> IoResult<NfsBuilder> {
        NfsBuilder::from_mount_config(self.clone())
    }
}

/// Configure a direct NFS connection before calling [`Self::connect`].
///
/// Start with [`Nfs::builder`] and set [`Self::root`] to the directory you
/// want to work in. By default the client uses the server's NFS root (`/`),
/// negotiates the protocol version, and authenticates with AUTH_SYS.
///
/// ```no_run
/// use std::time::Duration;
/// use vnfs::nfs::Nfs;
///
/// # fn example() -> vnfs::IoResult<()> {
/// let fs = Nfs::builder("nfs.example.com")
///     .root("/export/application")
///     .request_timeout(Duration::from_secs(10))
///     .connect()?;
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
#[must_use = "configuration and requests have no effect until used"]
pub struct NfsBuilder {
    inner: NfsClientBuilder,
    limits: ResourceLimits,
    // Pinned discovery information for connect_session; backend validation
    // independently checks mount root, authentication and version at connect.
    #[cfg(target_os = "linux")]
    mount: Option<Arc<NfsMount>>,
}

impl NfsBuilder {
    /// Discover mount configuration, then customize timeouts and other tuning.
    pub fn from_mount(path: impl AsRef<Path>) -> IoResult<Self> {
        #[cfg(target_os = "linux")]
        {
            Self::from_mount_config(NfsMount::discover(path)?)
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(vfsi_core::internal::errors::with_context(
                std::io::Error::from_raw_os_error(libc::EOPNOTSUPP),
                "from_mount requires Linux",
                path.as_ref(),
            ))
        }
    }

    /// Configure a client from previously discovered mount information.
    ///
    /// The mount is revalidated when the client connects, so stale mount
    /// configuration fails rather than silently targeting a different export.
    #[cfg(target_os = "linux")]
    pub(crate) fn from_mount_config(mount: NfsMount) -> IoResult<Self> {
        Ok(Self {
            inner: NfsClientBuilder::from_mount_config(mount.inner.clone())?,
            limits: ResourceLimits::default(),
            mount: Some(Arc::new(mount)),
        })
    }

    /// Select an NFS-visible namespace directory, not a host-local directory.
    /// With root `/export/project`, application `/a` addresses `/export/project/a`
    /// remotely. Leading `/` in application paths means this configured root,
    /// not the server's namespace root. Rooting is not security confinement.
    pub fn root(mut self, root: impl Into<PathBuf>) -> Self {
        self.inner = self.inner.root(root);
        self
    }

    /// Choose the NFS version. The default is [`NfsVersion::Auto`].
    pub fn version(mut self, version: NfsVersion) -> Self {
        self.inner = self.inner.minor_version(match version {
            NfsVersion::Auto => None,
            NfsVersion::V4_1 => Some(1),
            NfsVersion::V4_2 => Some(2),
        });
        self
    }

    /// Set the transport setup timeout. The default is 10 seconds.
    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.inner = self.inner.connect_timeout(timeout);
        self
    }

    /// Set the timeout for an individual RPC. The default is 5 seconds.
    ///
    /// A batch can require several RPCs, each with its own timeout.
    pub fn request_timeout(mut self, timeout: Duration) -> Self {
        self.inner = self.inner.request_timeout(timeout);
        self
    }

    /// Refuse to expand symlinks during NFS path resolution, including retries.
    /// Use canonical paths on a dedicated session for recursive copies.
    /// Explicit readlink and no-follow metadata requests still work. This
    /// does not protect against replacement by another directory or hard link.
    pub fn reject_symlink_traversal(mut self, reject: bool) -> Self {
        self.inner = self.inner.reject_symlink_traversal(reject);
        self
    }

    /// Select RPC authentication explicitly. Default AUTH_SYS conveys Unix
    /// identity but provides no cryptographic peer authentication or encryption.
    /// An explicitly requested secure mode must succeed or fail; no downgrade.
    pub fn auth(mut self, auth: NfsAuth) -> Self {
        self.inner = self.inner.authentication(auth);
        self
    }

    /// Set the NFS client-owner identity used to manage server state.
    ///
    /// Use 1 to 1024 bytes. Concurrent clients using the same server and
    /// credentials must have distinct identities.
    pub fn client_owner(mut self, owner: impl Into<Vec<u8>>) -> Self {
        self.inner = self.inner.client_owner(owner);
        self
    }

    /// Choose how the client recovers from NFS session and state errors.
    pub fn recovery_policy(mut self, policy: NfsRecoveryPolicy) -> Self {
        self.inner = self.inner.recovery_policy(policy);
        self
    }

    /// Require the private vNFS RENAME2 extension (opcode 128, NFSv4.2 only).
    /// Enable only for a cooperating server with exclusive namespace control.
    /// Ordinary connections never send this opcode.
    /// See the [wire format and deployment limits](https://github.com/vmingchen/vnfs/blob/main/docs/NFS_EXTENSIONS.md).
    ///
    /// ```no_run
    /// use vnfs::{ScalarExt, Vfsi, directory::RenameMode, nfs::Nfs};
    ///
    /// # fn main() -> std::io::Result<()> {
    /// let fs = Nfs::builder("127.0.0.1:12049").experimental_rename2(true).connect()?;
    /// let guard = fs.rename_guard("live")?;
    /// fs.rename_with("staging", "live", RenameMode::ExchangeIf(&guard))?;
    /// // The old directory is now named "staging".
    /// # Ok(())
    /// # }
    /// ```
    pub fn experimental_rename2(mut self, enabled: bool) -> Self {
        self.inner = self.inner.experimental_rename2(enabled);
        self
    }

    /// Enable or disable automatic reconnection after a connection loss.
    pub fn auto_reconnect(mut self, enabled: bool) -> Self {
        self.inner = self.inner.auto_reconnect(enabled);
        self
    }

    /// Limit the payload size of an NFS COMPOUND request.
    ///
    /// Pass zero to restore the client default. The server's negotiated
    /// limits still apply.
    pub fn max_compound_bytes(mut self, bytes: usize) -> Self {
        self.inner = self.inner.max_compound_bytes(bytes);
        self
    }

    /// Receive NFS events through a shared observer.
    pub fn observer(mut self, observer: Arc<dyn NfsObserver>) -> Self {
        self.inner = self.inner.observer(observer);
        self
    }

    /// Attach opt-in RPC counters. Clone this handle to inspect cumulative
    /// counters without locking the client or resetting other consumers.
    /// Connecting pools with one handle aggregates their members.
    pub fn telemetry(mut self, telemetry: crate::nfs::Telemetry) -> Self {
        self.inner = self.inner.telemetry(telemetry);
        self
    }

    /// Open one connection using the configured settings.
    pub fn connect(self) -> IoResult<Nfs> {
        self.inner.connect().map(|backend| Nfs {
            inner: FsClient::new(backend).with_limits(self.limits),
        })
    }

    /// Connect a discovered mount together with its local-path mapping.
    /// Configure through `NfsBuilder::from_mount` or `NfsMount::builder`.
    /// A direct-host builder has no mapping and fails before network I/O.
    #[cfg(target_os = "linux")]
    pub fn connect_session(mut self) -> IoResult<crate::nfs::mount::NfsMountSession> {
        let mount = self.mount.take().ok_or_else(|| {
            vfsi_core::internal::errors::with_context(
                std::io::Error::from(std::io::ErrorKind::InvalidInput),
                "connect_session requires a discovered mount",
                Path::new(""),
            )
        })?;
        let fs = self.connect()?;
        Ok(crate::nfs::mount::NfsMountSession::from_connected(
            Arc::unwrap_or_clone(mount),
            fs,
        ))
    }

    /// Defaults for connected clients. Read pools instead use their supplied
    /// `NfsReadPoolOptions`, which bound concurrency and outstanding buffers.
    pub fn limits(mut self, limits: ResourceLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Open 1 to 64 independent sessions for parallel batches.
    ///
    /// Use [`NfsClientPool::next_client`] to distribute batches. Each batch
    /// stays on a single session. To read one large file in parallel, use
    /// [`Self::connect_read_pool`].
    pub fn connect_pool(self, size: usize) -> IoResult<NfsClientPool> {
        let clients = self
            .inner
            .connect_pool(size)?
            .into_iter()
            .map(|backend| Nfs {
                inner: FsClient::new(backend).with_limits(self.limits),
            })
            .collect();
        Ok(NfsClientPool {
            inner: Arc::new(NfsClientPoolInner {
                clients,
                next: AtomicUsize::new(0),
            }),
        })
    }

    /// Connect a reusable bounded pool for ordered pipelined large-file reads.
    pub fn connect_read_pool(self, options: NfsReadPoolOptions) -> IoResult<NfsReadPool> {
        self.inner.connect_read_pool(options)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod mount_tests {
    use super::*;
    use crate::ScalarExt;
    use crate::Vfsi;

    #[test]
    #[ignore = "requires configured NFS mount fixtures"]
    fn live_mount_grouping_expands_children_and_distinguishes_read_only_mounts() {
        let mount = std::env::var("VFSI_NFS_TEST_MOUNT").unwrap();
        let read_only = std::env::var("VFSI_NFS_TEST_MOUNT_RO").unwrap();
        let child = tempfile::tempdir_in(&mount).unwrap();
        // The writable fixture can have nested bind mounts. Expand on the
        // read-only view of the same export, which has no nested mounts.
        let writable = Nfs::discover_mount(child.path()).unwrap();
        // The separate kernel mount can briefly report EREMOTEIO on its
        // first root lookup with Ganesha. Only retry that read-only probe.
        let mut root = Nfs::discover_mount(&read_only);
        for delay_ms in [5, 20, 100] {
            if !root.as_ref().is_err_and(|error| {
                vfsi_core::native_status(error)
                    == Some(vfsi_core::StatusCode::Errno(libc::EREMOTEIO as u32))
            }) {
                break;
            }
            std::thread::sleep(Duration::from_millis(delay_ms));
            root = Nfs::discover_mount(&read_only);
        }
        let root = root.unwrap();
        let nested =
            Nfs::discover_mount(Path::new(&read_only).join(child.path().file_name().unwrap()))
                .unwrap();
        assert_ne!(nested, root);
        assert!(nested.same_mount(&root));
        assert!(!nested.same_mount(&writable));
        assert_eq!(nested.into_mount_root().unwrap(), root);
    }

    #[test]
    fn direct_builders_cannot_create_mapped_mount_sessions() {
        let error = Nfs::builder("invalid host before network I/O")
            .request_timeout(Duration::from_secs(2))
            .connect_session()
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("requires a discovered mount"));
    }

    #[test]
    #[ignore = "requires configured NFS mount fixtures"]
    fn live_mount_builder_preserves_tuning_and_rejects_root_auth_or_version_changes() {
        let directory = std::env::var("VFSI_NFS_TEST_MOUNT").expect("mount fixture required");
        let directory = tempfile::tempdir_in(directory).unwrap();
        let mount = Nfs::discover_mount(directory.path()).unwrap();
        let limits = ResourceLimits::new().with_max_read_bytes(1024);
        let tuned = mount
            .builder()
            .unwrap()
            .request_timeout(Duration::from_secs(2))
            .limits(limits);
        let session = tuned.connect_session().unwrap();
        assert_eq!(session.fs().limits(), limits);
        assert_eq!(session.paths().local_root(), session.local_root());
        assert_eq!(
            session.local_root(),
            directory.path().canonicalize().unwrap()
        );
        for builder in [
            mount
                .builder()
                .unwrap()
                .root(mount.inner.root().join("different-root")),
            mount
                .builder()
                .unwrap()
                .version(if mount.inner.minor_version() == 1 {
                    NfsVersion::V4_2
                } else {
                    NfsVersion::V4_1
                }),
        ] {
            assert_eq!(
                builder.connect_session().unwrap_err().kind(),
                std::io::ErrorKind::InvalidInput
            );
        }
        #[cfg(feature = "rpcsec-gss")]
        {
            let changed = mount.builder().unwrap().auth(NfsAuth::RpcsecGss {
                service_principal: None,
                protection: crate::nfs::RpcsecGssProtection::Integrity,
            });
            assert_eq!(
                changed.connect_session().unwrap_err().kind(),
                std::io::ErrorKind::InvalidInput
            );
        }
    }

    #[test]
    #[ignore = "requires configured NFS mount fixtures"]
    fn live_mount_constructor_roots_vector_io_at_a_subdirectory() {
        let mount = std::env::var("VFSI_NFS_TEST_MOUNT")
            .expect("VFSI_NFS_TEST_MOUNT is required for this ignored integration test");
        let directory = Path::new(&mount).join(format!(".vnfs-from-mount-{}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let session = NfsBuilder::from_mount(&directory)
            .unwrap()
            .request_timeout(Duration::from_secs(2))
            .connect_session()
            .unwrap();
        assert_eq!(session.local_root(), directory.canonicalize().unwrap());
        assert_eq!(
            session
                .map(
                    directory.join("file-1"),
                    crate::helpers::ResolvePath::NoFollow
                )
                .unwrap(),
            Path::new("/file-1")
        );
        let fs = session.fs();
        fs.vwrite(&[
            ("/file-1", b"hello".as_slice()),
            ("/file-2", b"world".as_slice()),
        ])
        .unwrap();
        assert_eq!(
            fs.vread_ops(
                ["/file-1", "/file-2"].map(crate::ReadOp::whole),
                crate::ReadOptions::default()
            )
            .unwrap()
            .into_iter()
            .map(|r| r.into_data().unwrap())
            .collect::<Vec<_>>(),
            [b"hello".to_vec(), b"world".to_vec()]
        );
        fs.remove_file("/file-1").unwrap();
        fs.remove_file("/file-2").unwrap();
        std::fs::remove_dir(directory).unwrap();
    }

    #[test]
    #[ignore = "requires configured NFS mount fixtures"]
    fn live_read_only_mount_rejects_mutations_before_dispatch() {
        let mount = std::env::var("VFSI_NFS_TEST_MOUNT_RO")
            .expect("VFSI_NFS_TEST_MOUNT_RO is required for this ignored integration test");
        let rw_mount = std::env::var("VFSI_NFS_TEST_MOUNT")
            .expect("read-only test needs a writable fixture mount");
        let name = format!(".vnfs-read-only-{}", std::process::id());
        let fixture = Path::new(&rw_mount).join(&name);
        std::fs::create_dir(&fixture).unwrap();
        std::fs::write(fixture.join("marker"), b"unchanged").unwrap();
        std::fs::create_dir(fixture.join("child")).unwrap();
        let fs = Nfs::from_mount(Path::new(&mount).join(&name)).unwrap();
        assert!(fs.attrs("/").unwrap().is_dir());
        let results = [
            fs.create("/.mount-forbidden").map(|_| ()),
            fs.vwrite(&[("/.mount-forbidden", b"forbidden")])
                .map_err(vfsi_core::IndexedError::into_cause),
            fs.mkdir("/.mount-forbidden"),
            fs.remove("/marker"),
            fs.remove_file("/marker"),
            fs.remove_tree("/child"),
            fs.rename("/marker", "/.other-forbidden"),
        ];
        for result in results {
            assert_eq!(
                crate::test_native_code(&result.unwrap_err()),
                libc::EROFS as u32
            );
        }
        assert_eq!(
            fs.vread_ops(
                ["/marker"].map(crate::ReadOp::whole),
                crate::ReadOptions::default()
            )
            .unwrap()
            .into_iter()
            .map(|r| r.into_data().unwrap())
            .collect::<Vec<_>>(),
            [b"unchanged".to_vec()]
        );
        assert!(fs.attrs("/child").unwrap().is_dir());
        // The fixture has a known shape. Teardown need not exercise kernel
        // recursive READDIR, unrelated to mount discovery/read-only policy.
        std::fs::remove_file(fixture.join("marker")).unwrap();
        std::fs::remove_dir(fixture.join("child")).unwrap();
        std::fs::remove_dir(fixture).unwrap();
    }
}
#[cfg(test)]
use crate::VfsiExt;
