//! NFSv4.1 and NFSv4.2 implementation of the vectorized [`VectorBackend`] API.
//!
//! [`NfsVecFs`] batches vector operations into NFS COMPOUND requests within
//! server limits. On drop, it attempts to release its session and any client
//! ID it owns.
//!
//! NFSv4 referrals and filesystem migration are unsupported. `NFS4ERR_MOVED`
//! is surfaced as `Unsupported` with the original NFS status. Vector outcomes
//! identify the affected input; causes are index-free. This does not trigger
//! referral following or mutation replay. Connect directly
//! to the destination server/export instead.

// bindgen emits lowercase constants (e.g. nfs_ftype4_NF4DIR) matched here.
#![allow(non_upper_case_globals)]

use crate::client::DirCookie;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;
use vfsi_sync::backend::{HandleBackend, VectorBackend};

use nfsv41_sys::*;
#[cfg(feature = "test-faults")]
use vfsi_core::internal::faults::{FaultInjector, OpenFaultPoint};

use crate::client::{NfsClient, NfsFh, OpenCreate};
use crate::session::make_verifier;
use vfsi_core::path::{
    components_bytes, join_path_bytes, normalize_bytes, path_bytes, path_from_bytes,
    split_path_bytes,
};
mod read_pool;
pub use crate::rpc::NfsAuth;
#[cfg(feature = "rpcsec-gss")]
pub use crate::rpc::RpcsecGssProtection;
pub use read_pool::{NfsReadPool, NfsReadPoolOptions};
use vfsi_sync::*;

/// Client state for one NFS open instance: opaque object filehandle, OPEN
/// stateid, cursor, append policy, and optional reopen recipe. Backend File
/// Descriptor slots refer to this record; neither its stateid nor its filehandle
/// is a portable open-instance ID.
#[derive(Debug, Clone)]
struct NfsOpenState {
    persistent: bool,
    fh: NfsFh,
    stateid: stateid4,
    cur_offset: u64,
    append: bool,
    /// Diagnostic original name and non-destructive open policy. Internal
    /// temporary descriptors deliberately have no reopen recipe.
    reopen: Option<ReopenFile>,
}

#[derive(Debug, Clone)]
struct ReopenFile {
    path: PathBuf,
    flags: i32,
}

fn resource_status(status: u32) -> bool {
    matches!(
        status,
        nfsstat4_NFS4ERR_RESOURCE | nfsstat4_NFS4ERR_TOO_MANY_OPS
    )
}

#[derive(Debug, Clone)]
struct ConnectionConfig {
    telemetry: Option<crate::telemetry::Telemetry>,
    host: Box<str>,
    root: PathBuf,
    minorversion: Option<u32>,
    connect_timeout: Duration,
    request_timeout: Duration,
    authentication: NfsAuth,
    client_owner: Option<Box<[u8]>>,
    rename2: bool,
    try_group: bool,
    pin_server_owner: bool,
    /// Stable for the lifetime of this client, including reconnects. A
    /// changed verifier tells an NFS server that the client rebooted.
    client_verifier: verifier4,
}

#[bitfields::bitfield(u8)]
#[derive(PartialEq, Eq)]
struct ConnectFlags {
    #[bits(default = true)]
    auto_reconnect: bool,
    pin_server_owner: bool,
    rename2: bool,
    try_group: bool,
    #[bits(4)]
    _reserved: u8,
}

/// Options for establishing an NFSv4 connection.
///
/// The default uses automatic NFSv4.2-to-v4.1 negotiation, ten seconds for
/// setup, five seconds per RPC, and AUTH_SYS. Enable the `rpcsec-gss` Cargo
/// feature and select `NfsAuth::RpcsecGss` to opt into Kerberos.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NfsConnectOptions {
    /// Root of the application-visible namespace within the NFS pseudo-root.
    pub root: PathBuf,
    pub minorversion: Option<u32>,
    /// Transport setup timeout. Explicit-port endpoints share the TCP dial
    /// budget across resolved addresses after synchronous name resolution.
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    pub authentication: NfsAuth,
    /// Stable NFS client-owner identity, containing 1 to 1024 bytes. Must be
    /// unique among simultaneous clients using the same server and credential. If an OPEN loses
    /// its cleanup identity, recovery retires this owner and uses a fresh one.
    pub client_owner: Option<Vec<u8>>,
    pub recovery_policy: NfsRecoveryPolicy,
    flags: ConnectFlags,
    /// Client-side compound payload cap; None retains the conservative default.
    pub max_compound_bytes: Option<std::num::NonZeroUsize>,
}

impl Default for NfsConnectOptions {
    fn default() -> Self {
        Self {
            root: PathBuf::from("/"),
            minorversion: None,
            connect_timeout: Duration::from_secs(10),
            request_timeout: Duration::from_secs(5),
            authentication: NfsAuth::AuthSys,
            client_owner: None,
            recovery_policy: NfsRecoveryPolicy::default(),
            flags: ConnectFlags::new(),
            max_compound_bytes: None,
        }
    }
}

impl NfsConnectOptions {
    fn validate_client_owner(&self, host: &str) -> IoResult<()> {
        if self
            .client_owner
            .as_ref()
            .is_some_and(|owner| owner.is_empty() || owner.len() > NFS4_OPAQUE_LIMIT as usize)
        {
            return Err(vfsi_core::internal::errors::with_context(
                std::io::Error::from(std::io::ErrorKind::InvalidInput),
                "connect",
                Path::new(host),
            ));
        }
        Ok(())
    }

    /// Require TRY_GROUP reads and negotiate optional grouped metadata on a trusted v4.2 peer.
    pub fn with_experimental_try_group(mut self, enabled: bool) -> Self {
        self.flags.set_try_group(enabled);
        self
    }

    /// Require the private vNFS opcode 128 extension on NFSv4.2. Only use
    /// with explicitly configured peers that implement the same wire format.
    pub fn with_experimental_rename2(mut self, enabled: bool) -> Self {
        self.flags.set_rename2(enabled);
        self
    }

    /// Configure automatic read-only recovery.
    pub fn with_auto_reconnect(mut self, enabled: bool) -> Self {
        self.flags.set_auto_reconnect(enabled);
        self
    }
    pub const fn auto_reconnect(&self) -> bool {
        self.flags.auto_reconnect()
    }
}

/// Builder for a completely configured NFS client.
#[derive(Clone)]
pub struct NfsClientBuilder {
    reject_symlinks: bool,
    telemetry: Option<crate::telemetry::Telemetry>,
    host: Box<str>,
    options: NfsConnectOptions,
    observer: Option<Arc<dyn NfsObserver>>,
    #[cfg(target_os = "linux")]
    mount: Option<crate::mount::NfsMount>,
}

impl std::fmt::Debug for NfsClientBuilder {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NfsClientBuilder")
            .field("host", &self.host)
            .field("options", &self.options)
            .field("observer", &self.observer.as_ref().map(|_| "configured"))
            .finish()
    }
}

impl NfsClientBuilder {
    pub fn new(host: impl Into<String>) -> Self {
        Self {
            host: host.into().into_boxed_str(),
            reject_symlinks: false,
            telemetry: None,
            options: NfsConnectOptions::default(),
            observer: None,
            #[cfg(target_os = "linux")]
            mount: None,
        }
    }

    /// Discover and pin a direct connection from a Linux NFS-mounted directory.
    #[cfg(target_os = "linux")]
    pub fn from_mount(path: impl AsRef<Path>) -> IoResult<Self> {
        Self::from_mount_config(crate::mount::NfsMount::discover(path)?)
    }

    /// Use a previously discovered mount for independent pooled connections.
    #[cfg(target_os = "linux")]
    pub fn from_mount_config(mount: crate::mount::NfsMount) -> IoResult<Self> {
        mount.check_for_connect()?;
        let mut builder = Self::new(mount.host())
            .root(mount.root())
            .minor_version(Some(mount.minor_version()));
        builder.mount = Some(mount);
        Ok(builder)
    }

    pub fn root(mut self, root: impl Into<PathBuf>) -> Self {
        self.options.root = root.into();
        self
    }

    pub fn minor_version(mut self, version: Option<u32>) -> Self {
        self.options.minorversion = version;
        self
    }

    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.options.connect_timeout = timeout;
        self
    }

    /// Reject symlink expansion during NFS path resolution. Explicit readlink
    /// and no-follow metadata operations can still address a link itself.
    /// Use on dedicated sessions with canonical paths, including the root.
    /// This does not pin names against directory or hard-link replacement.
    pub fn reject_symlink_traversal(mut self, reject: bool) -> Self {
        self.reject_symlinks = reject;
        self
    }

    pub fn request_timeout(mut self, timeout: Duration) -> Self {
        self.options.request_timeout = timeout;
        self
    }

    pub fn authentication(mut self, authentication: NfsAuth) -> Self {
        self.options.authentication = authentication;
        self
    }

    pub fn client_owner(mut self, owner: impl Into<Vec<u8>>) -> Self {
        self.options.client_owner = Some(owner.into());
        self
    }

    pub fn recovery_policy(mut self, policy: NfsRecoveryPolicy) -> Self {
        self.options.recovery_policy = policy;
        self
    }

    /// Require private TRY_GROUP v1 (129) and use v2 metadata when supported. Only use with explicitly configured peers.
    pub fn experimental_try_group(mut self, enabled: bool) -> Self {
        self.options = self.options.with_experimental_try_group(enabled);
        self
    }

    /// Require vNFS RENAME2 (private opcode 128). Disabled by default.
    /// Connect fails if the server does not recognize the extension.
    pub fn experimental_rename2(mut self, enabled: bool) -> Self {
        self.options = self.options.with_experimental_rename2(enabled);
        self
    }

    pub fn auto_reconnect(mut self, enabled: bool) -> Self {
        self.options.flags.set_auto_reconnect(enabled);
        self
    }

    pub fn max_compound_bytes(mut self, bytes: usize) -> Self {
        self.options.max_compound_bytes = std::num::NonZeroUsize::new(bytes);
        self
    }

    pub fn observer(mut self, observer: Arc<dyn NfsObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    /// Opt into client-scoped RPC counters. Separate handles stay isolated;
    /// clones and pool members using the same handle aggregate. Initial and
    /// reconnect handshakes are excluded. Disabled by default.
    pub fn telemetry(mut self, telemetry: crate::telemetry::Telemetry) -> Self {
        self.telemetry = Some(telemetry);
        self
    }

    /// Keep file IDs comparable when an adapter uses independent sessions.
    #[doc(hidden)]
    pub fn pin_server_owner(mut self) -> Self {
        self.options.flags.set_pin_server_owner(true);
        self
    }

    /// Connect a reusable bounded pool for ordered pipelined large-file reads.
    pub fn connect_read_pool(self, options: NfsReadPoolOptions) -> IoResult<NfsReadPool> {
        self.validate()?;
        NfsReadPool::connect(self, options)
    }

    /// Connect independent sessions for concurrent, caller-distributed workloads.
    /// Each member still serializes its own operations; a vector call is never
    /// split across members. At most 64 sessions may be requested.
    pub fn connect_pool(self, size: usize) -> IoResult<Vec<NfsVecFs>> {
        self.validate()?;
        if !(1..=64).contains(&size) {
            return Err(vfsi_core::internal::errors::with_context(
                std::io::Error::from(std::io::ErrorKind::InvalidInput),
                "connect_pool",
                Path::new(self.host.as_ref()),
            ));
        }
        let pool_id = crate::session::next_client_token();
        let mut clients: Vec<NfsVecFs> = Vec::with_capacity(size);
        for member in 0..size {
            let client = self.pool_member(pool_id, member).connect()?;
            if clients
                .first()
                .is_some_and(|first| first.server_identity() != client.server_identity())
            {
                return Err(vfsi_core::internal::errors::with_context(
                    std::io::Error::from_raw_os_error(libc::ESTALE),
                    "connect_pool server identity",
                    Path::new(self.host.as_ref()),
                ));
            }
            clients.push(client);
        }
        Ok(clients)
    }

    fn pool_member(&self, pool_id: u64, member: usize) -> Self {
        let mut builder = self.clone().pin_server_owner();
        if let Some(owner) = &mut builder.options.client_owner {
            let suffix = format!("-pool-{}-{pool_id:x}-{member}", std::process::id());
            owner.truncate((NFS4_OPAQUE_LIMIT as usize).saturating_sub(suffix.len()));
            owner.extend_from_slice(suffix.as_bytes());
        }
        builder
    }

    pub fn connect(self) -> IoResult<NfsVecFs> {
        self.validate()?;
        let mut filesystem = NfsVecFs::connect_with_options(&self.host, self.options)?;
        filesystem.set_telemetry(self.telemetry);
        filesystem.reject_symlinks = self.reject_symlinks;
        #[cfg(target_os = "linux")]
        if let Some(mount) = &self.mount {
            let identity = mount.verify(&mut filesystem)?;
            filesystem.read_only = mount.read_only();
            filesystem.mount_source = Some(mount.resolved(identity));
        }
        filesystem.observer = self.observer;
        filesystem.notify(NfsEvent::Connected {
            minor_version: filesystem.minorversion(),
        });
        // Construction has not installed the backend behind a client lock.
        filesystem.deliver_queued_notifications();
        Ok(filesystem)
    }

    fn validate(&self) -> IoResult<()> {
        #[cfg(target_os = "linux")]
        if let Some(mount) = &self.mount {
            mount.validate_options(&self.host, &self.options)?;
        }
        self.options.validate_client_owner(&self.host)
    }
}

/// Operational lifecycle events emitted outside the transport hot path.
#[derive(Debug)]
#[non_exhaustive]
pub enum NfsEvent {
    Connected { minor_version: u32 },
    ReconnectStarted,
    ReconnectSucceeded,
    ReconnectFailed { error: std::io::Error },
    Shutdown { result: IoResult<()> },
}

/// Observer hook which does not impose a logging or metrics framework.
/// Owned clients deliver events after releasing their backend lock, allowing
/// reentrant client operations. Callbacks run synchronously and should be short.
/// Built-in delivery isolates callback panics from filesystem results.
/// Store weak client references to avoid an observer/client ownership cycle.
/// Direct backend users must drain `HandleBackend::take_notifications` outside locks.
pub trait NfsObserver: Send + Sync + 'static {
    fn on_event(&self, event: &NfsEvent);
}

/// Bounded recovery policy for side-effect-free operations.
///
/// A transport/session failure reconnects once at the operation layer. Each
/// reconnect may make several attempts so a restarting server can leave its
/// grace period. Mutating operations are never replayed automatically.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NfsRecoveryPolicy {
    /// Hard cap on connection/session creation attempts, including the first.
    reconnect_attempts: usize,
    /// Delay after the first unsuccessful reconnect.
    initial_backoff: Duration,
    /// Maximum delay between attempts.
    max_backoff: Duration,
    /// Total retry window. One attempt is still made when this is zero.
    max_elapsed: Duration,
}

impl Default for NfsRecoveryPolicy {
    fn default() -> Self {
        Self {
            // The elapsed-time cap is the primary bound. The attempt cap
            // prevents a tight loop when failures return immediately.
            reconnect_attempts: 128,
            initial_backoff: Duration::from_millis(100),
            max_backoff: Duration::from_secs(1),
            max_elapsed: Duration::from_secs(120),
        }
    }
}

impl NfsRecoveryPolicy {
    pub fn new() -> Self {
        Self::default()
    }
    /// Set the nonzero attempt cap, including the first attempt.
    pub fn with_reconnect_attempts(mut self, value: std::num::NonZeroUsize) -> Self {
        self.reconnect_attempts = value.get();
        self
    }
    pub const fn reconnect_attempts(self) -> usize {
        self.reconnect_attempts
    }
    /// Set the initial delay; execution clamps it to the maximum delay and remaining window.
    pub fn with_initial_backoff(mut self, value: Duration) -> Self {
        self.initial_backoff = value;
        self
    }
    pub const fn initial_backoff(self) -> Duration {
        self.initial_backoff
    }
    /// Set the maximum delay; zero disables sleeping between attempts.
    pub fn with_max_backoff(mut self, value: Duration) -> Self {
        self.max_backoff = value;
        self
    }
    pub const fn max_backoff(self) -> Duration {
        self.max_backoff
    }
    /// Limit when another attempt can start. Zero still permits the first
    /// attempt. An in-flight attempt uses the configured connect/RPC timeouts.
    pub fn with_max_elapsed(mut self, value: Duration) -> Self {
        self.max_elapsed = value;
        self
    }
    pub const fn max_elapsed(self) -> Duration {
        self.max_elapsed
    }
}

/// Per-connection telemetry for NFSv4.2 server-side COPY.
///
/// `requests` counts COPY compounds sent to the server, `operations` counts
/// COPY operations acknowledged successfully, and `fallbacks` counts runtime
/// downgrades to client streaming. Inter-server copies count on the
/// destination, including fallbacks after a source COPY_NOTIFY rejection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NfsServerCopyStats {
    pub requests: u64,
    pub operations: u64,
    pub fallbacks: u64,
}

/// An NFSv4 client exposing the vectorized [`VectorBackend`] API.
pub struct NfsVecFs {
    #[cfg(all(feature = "cache", target_os = "linux"))]
    cache: Option<cache::Attachment>,
    reject_symlinks: bool,
    nfs: NfsClient,
    connection: ConnectionConfig,
    recovery_policy: NfsRecoveryPolicy,
    auto_reconnect: bool,
    recovery_in_progress: bool,
    cwd: PathBuf,
    next_fd: i32,
    /// Canonical open-file state, keyed by the client-assigned descriptor.
    open_files: std::collections::HashMap<i32, NfsOpenState>,
    // Lazily cached object IDs for distinct-handle write batches; no per-open
    // identity storage or extra query for a batch sharing one filehandle.
    open_object_ids: std::collections::HashMap<i32, Option<FsObjId>>,
    object_refs_are_same_fh: bool,
    /// Directory handles returned by `open_dir`, keyed by client-assigned id.
    open_dirs: std::collections::HashMap<i32, NfsFh>,
    /// Distinguishes directory descriptors from those of another client.
    dir_owner: u64,
    /// Handles no longer visible to callers whose CLOSE was not confirmed.
    deferred_descriptor_closes: Vec<NfsOpenState>,
    server_copy_enabled: bool,
    server_copy_stats: NfsServerCopyStats,
    /// How path-based bulk I/O is issued: one compound per batch including
    /// CLOSE (Ganesha's special-stateid behavior), one open+I/O compound
    /// plus a separate CLOSE compound (portable), or the old phased path.
    merged_mode: MergedIoMode,
    configured_max_compound_bytes: usize,
    /// A direct connection inferred from a read-only mount must not bypass it.
    read_only: bool,
    #[cfg(target_os = "linux")]
    mount_source: Option<crate::mount::NfsMount>,
    observer: Option<Arc<dyn NfsObserver>>,
    pending_events: Vec<NfsEvent>,
    #[cfg(feature = "test-faults")]
    fault_injector: Option<Arc<dyn FaultInjector>>,
    #[cfg(feature = "test-faults")]
    short_read_once: Option<(usize, usize)>,
    #[cfg(feature = "test-faults")]
    short_write_once: Option<usize>,
}

static NEXT_DIR_OWNER: AtomicU64 = AtomicU64::new(1);

/// Which merged-compound strategy the NFS backend uses for path-based bulk
/// I/O, downgraded automatically when the server rejects the current form.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MergedIoMode {
    /// `[PUTROOTFH, LOOKUP, SAVEFH, OPEN, WRITE, RESTOREFH, ..., CLOSE]` in a
    /// single compound (special-stateid CLOSE; Ganesha).
    Full,
    /// One open+I/O compound, then a separate CLOSE compound with the real
    /// stateids (portable).
    OpenWrite,
    /// Phased fallback: resolve + probe + open + I/O + close compounds.
    Off,
}

fn check_mount_write(read_only: bool, count: usize) -> IoResult<()> {
    if read_only && count != 0 {
        Err(std::io::Error::from_raw_os_error(libc::EROFS))
    } else {
        Ok(())
    }
}

impl NfsVecFs {
    /// Attach counters to this session and its future reconnects. Passing
    /// `None` stops recording without resetting previously collected data.
    pub fn set_telemetry(&mut self, telemetry: Option<crate::telemetry::Telemetry>) {
        self.nfs.set_telemetry(telemetry.clone());
        self.connection.telemetry = telemetry;
    }

    /// Configured endpoint delimiting the server's object-ID namespace.
    /// Mount/export roots and NFS minor versions do not delimit object IDs.
    /// Endpoint aliases are conservatively distinct; this is not a durable
    /// globally unique server identifier. It is stable through reconnects.
    #[doc(hidden)]
    pub fn identity_namespace(&self) -> &str {
        &self.connection.host
    }

    fn ensure_writable(&self, count: usize) -> IoResult<()> {
        check_mount_write(self.read_only, count)
    }

    pub fn builder(host: impl Into<String>) -> NfsClientBuilder {
        NfsClientBuilder::new(host)
    }

    #[cfg(feature = "test-faults")]
    #[doc(hidden)]
    pub fn set_fault_injector(&mut self, injector: Arc<dyn FaultInjector>) {
        self.nfs.set_fault_injector(injector.clone());
        self.fault_injector = Some(injector);
    }

    #[cfg(feature = "test-faults")]
    #[doc(hidden)]
    pub fn test_open_handle_count(&self) -> usize {
        self.open_files.len()
    }

    #[cfg(feature = "test-faults")]
    #[doc(hidden)]
    pub fn test_limit_compound_operations(&mut self, limit: usize) -> usize {
        self.nfs.test_limit_compound_operations(limit)
    }

    /// Simulate a short successful READ reply at the descriptor boundary.
    #[cfg(feature = "test-faults")]
    #[doc(hidden)]
    pub fn test_short_read_once(&mut self, bytes: usize) {
        self.test_short_read_for_request_once(0, bytes);
    }

    /// Shorten the first wire reply belonging to the selected logical READ.
    #[cfg(feature = "test-faults")]
    #[doc(hidden)]
    pub fn test_short_read_for_request_once(&mut self, index: usize, bytes: usize) {
        self.short_read_once = Some((index, bytes));
    }

    /// Send only a prefix of the next descriptor WRITE to the real server.
    #[cfg(feature = "test-faults")]
    #[doc(hidden)]
    pub fn test_short_write_once(&mut self, bytes: usize) {
        self.short_write_once = Some(bytes);
    }

    #[cfg(feature = "test-faults")]
    #[doc(hidden)]
    pub fn test_io_chunk_bytes(&self) -> usize {
        self.nfs.per_op_bytes()
    }

    #[cfg(feature = "test-faults")]
    #[doc(hidden)]
    pub fn test_deferred_descriptor_close_count(&self) -> usize {
        self.deferred_descriptor_closes.len()
    }

    #[cfg(feature = "test-faults")]
    #[doc(hidden)]
    pub fn test_confirmed_path_closes(&self) -> usize {
        self.nfs.confirmed_path_closes()
    }

    #[cfg(feature = "test-faults")]
    #[doc(hidden)]
    pub fn test_deferred_path_close_count(&self) -> usize {
        self.nfs.deferred_path_close_count()
    }

    #[cfg(feature = "test-faults")]
    fn inject_open_fault(&self, point: OpenFaultPoint) -> IoResult<()> {
        self.fault_injector
            .as_ref()
            .map_or(Ok(()), |injector| injector.check(&point))
    }
    /// Force a particular merged-compound mode (diagnostics/tests): "full"
    /// (default, one compound incl. CLOSE), "openwrite" (open+I/O compound +
    /// separate close), or "off" (phased fallback).
    #[doc(hidden)]
    pub fn set_merged_mode(&mut self, mode: &str) {
        self.merged_mode = match mode {
            "openwrite" => MergedIoMode::OpenWrite,
            "off" => MergedIoMode::Off,
            _ => MergedIoMode::Full,
        };
    }

    /// Set the per-compound payload cap for merged path I/O (bytes; 0 =
    /// unlimited).
    pub fn set_max_compound_bytes(&mut self, bytes: usize) {
        self.configured_max_compound_bytes = bytes;
        self.nfs.set_max_compound_bytes(bytes);
    }

    /// Scope and major owner returned by the server in EXCHANGE_ID.
    #[doc(hidden)]
    pub fn server_identity(&self) -> (&[u8], &[u8]) {
        self.nfs.server_identity().scope_and_owner()
    }

    /// Negotiated NFS minor version for this connection.
    pub fn minorversion(&self) -> u32 {
        self.nfs.minorversion()
    }

    /// Maximum READ operations this server safely accepts in one compound.
    #[doc(hidden)]
    pub fn max_reads_per_compound(&self) -> usize {
        self.nfs.max_reads_per_compound()
    }

    /// Whether this connection will currently attempt NFSv4.2 server COPY.
    /// A local COPY rejection may disable it. A peer-specific rejection does not.
    pub fn server_copy_enabled(&self) -> bool {
        self.server_copy_enabled
    }

    /// Return server-side COPY activity for this connection.
    pub fn server_copy_stats(&self) -> NfsServerCopyStats {
        self.server_copy_stats
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod filesystem_stats_tests;

#[cfg(test)]
mod directory_benchmark;

#[cfg(test)]
mod copy_benchmark;

mod handle_backend;
mod open;
mod recovery;
mod vector_backend;
use open::*;
mod io;
use io::*;
mod metadata;
#[cfg(feature = "fuzzing")]
pub(crate) use metadata::validate_attr_list;
use metadata::*;
mod directory;
use directory::*;
mod namespace;
use namespace::*;
mod copy;

#[cfg(all(test, feature = "test-faults"))]
mod removal_results_tests;

#[cfg(all(test, feature = "test-faults"))]
mod directory_open_results_tests;

#[cfg(all(test, feature = "test-faults"))]
mod paging_results_tests;

#[cfg(all(feature = "cache", target_os = "linux"))]
impl NfsVecFs {
    /// Own this connection in a private read cache. Every reopen is authorized
    /// and validated against the opened object. Volatile handles bypass caching.
    pub fn cached(
        mut self,
        builder: vfsi_cache::Builder,
    ) -> IoResult<vfsi_cache::Cached<FsClient<Self>>> {
        let engine = builder.nfs_engine()?;
        self.cache = Some(cache::Attachment {
            engine: engine.clone(),
            raw: false,
        });
        Ok(vfsi_cache::Cached::with_adapter(
            FsClient::new(self),
            engine,
            |fs, files| {
                Ok(fs
                    .cache_observations(files)?
                    .into_iter()
                    .map(|row| row.map(cache::observation))
                    .collect())
            },
        ))
    }
}

#[doc(hidden)]
#[cfg(all(feature = "cache", target_os = "linux"))]
pub mod cache;
