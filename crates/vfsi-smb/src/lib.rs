//! SMB2/3 [`VectorBackend`] backend.
//!
//! Assemble a tree with [`VfsiExt::tree_builder`] and execute the plan with
//! [`api::TreeBuilder::build`]. Select [`api::TreeBuildMode::Fresh`] to
//! create an absent root under an existing parent without staging.
//!
//! Wrap a connected [`SmbVecFs`] in [`FsClient`] to use [`Vfsi`] and [`VfsiExt`].
//! The [`api`] module provides portable requests, options, results, and errors.
//!
//! [`VfsiExt::tree_builder`] and [`VfsiExt::build_tree`] default to
//! [`api::TreeBuildMode::MergeStrict`]. This backend lacks atomic no-replace rename,
//! so publishing a new file in `MergeStrict` or `MergeSkip` or a tree in atomic mode
//! can fail with `Unsupported`. [`api::TreeBuildMode::Replace`] clears an
//! existing root immediately and writes directly. Use a disposable root.
//!
//! The backend talks to Samba (or any modern SMB server) with the pure-Rust
//! `smb2` crate. Path-based stat, rename, delete, and small whole-file I/O use
//! SMB related compounds. Large transfers use the server's negotiated I/O
//! limits. Enable `server-copy` to use `FSCTL_SRV_COPYCHUNK` with an automatic
//! read/write fallback.
//! Independent small path operations and positional descriptor reads in a
//! vector call are multiplexed. Cursor-based I/O and dependent mutations stay
//! ordered.
//!
//! SMB paths are Unicode. A `Path` containing non-UTF-8 bytes is rejected with
//! `EILSEQ`; characters which are illegal in SMB names are reversibly mapped
//! by the `smb2` crate.
//!
//! SMB creation uses the server/share security descriptor for the conventional
//! POSIX creation modes (`0666` for files and `0777` for directories); the
//! backend does not translate those modes into a Windows ACL. Other requested
//! creation modes return `Unsupported`. The `MODE` attribute is likewise a
//! conventional synthetic value (`0666` or `0777`), not a report of the
//! server's effective ACL permissions.
//!
//! DFS namespaces/referrals are unsupported. Connection setup rejects DFS
//! shares, and path referral responses return `Unsupported` without following
//! them. Connect directly to the destination server/share instead.

pub use vfsi_core::{ScalarExt, Vfsi, VfsiExt, api, native_status, transport_kind};
pub use vfsi_sync::FsClient;

#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use vfsi_sync::backend::{HandleBackend, VectorBackend};
use vfsi_sync::*;

use futures_util::future::join_all;
use smb2::client::{ClientConfig, CompoundOp, Connection, SmbClient, Tree};
use smb2::msg::close::CloseRequest;
use smb2::msg::create::{
    CreateDisposition, CreateRequest, CreateResponse, ImpersonationLevel, ShareAccess,
};
use smb2::msg::flush::FlushRequest;
use smb2::msg::query_info::{QueryInfoRequest, QueryInfoResponse};
use smb2::msg::read::{ReadRequest, ReadResponse, SMB2_CHANNEL_NONE};
use smb2::msg::set_info::{InfoType, SetInfoRequest};
use smb2::msg::write::{SMB2_WRITEFLAG_WRITE_THROUGH, WriteRequest, WriteResponse};
use smb2::pack::{FileTime, ReadCursor, Unpack};
use smb2::types::flags::FileAccessMask;
use smb2::types::status::NtStatus;
use smb2::types::{Command, CreditCharge, Dialect, FileId, OplockLevel, TreeId};
use smb2::{Error as SmbError, ErrorKind as SmbErrorKind};
use tokio::runtime::{Builder, Runtime};
#[cfg(feature = "test-faults")]
use vfsi_core::internal::faults::{FaultInjector, OpenFaultPoint};

use vfsi_core::path::{normalize_bytes, path_bytes};

const FILE_ATTRIBUTE_NORMAL: u32 = 0x0000_0080;
const FILE_DIRECTORY_FILE: u32 = 0x0000_0001;
const FILE_NON_DIRECTORY_FILE: u32 = 0x0000_0040;
const FILE_BASIC_INFORMATION: u8 = 4;
const FILE_INTERNAL_INFORMATION: u8 = 6;
const FILE_DISPOSITION_INFORMATION: u8 = 13;
const FILE_END_OF_FILE_INFORMATION: u8 = 20;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
const FILE_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

#[bitfields::bitfield(u8)]
#[derive(PartialEq, Eq)]
struct SmbConnectFlags {
    #[bits(default = true)]
    auto_reconnect: bool,
    #[bits(default = true)]
    compression: bool,
    #[bits(6)]
    _reserved: u8,
}

/// Connection and per-request deadlines for [`SmbVecFs`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SmbConnectOptions {
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    flags: SmbConnectFlags,
}

impl Default for SmbConnectOptions {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            request_timeout: Duration::from_secs(30),
            flags: SmbConnectFlags::new(),
        }
    }
}

impl SmbConnectOptions {
    /// Enable read-only recovery after transport failures.
    pub fn with_auto_reconnect(mut self, value: bool) -> Self {
        self.flags.set_auto_reconnect(value);
        self
    }
    /// Enable negotiated SMB compression.
    pub fn with_compression(mut self, value: bool) -> Self {
        self.flags.set_compression(value);
        self
    }
    pub const fn auto_reconnect(self) -> bool {
        self.flags.auto_reconnect()
    }
    pub const fn compression(self) -> bool {
        self.flags.compression()
    }
}

fn check_share_routing(is_dfs: bool, share: &str) -> IoResult<()> {
    if is_dfs {
        return Err(vfsi_core::internal::errors::with_context(
            std::io::Error::from(std::io::ErrorKind::Unsupported),
            "SMB DFS referrals are unsupported; connect directly to the destination server/share",
            share,
        ));
    }
    Ok(())
}

fn checked_offset(base: u64, delta: u64) -> IoResult<u64> {
    base.checked_add(delta)
        .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EOVERFLOW))
}

#[derive(Debug, Clone)]
struct SmbOpen {
    file_id: FileId,
    tree: Arc<ShareSession>,
    cur_offset: u64,
    append: bool,
    readable: bool,
    writable: bool,
}

/// A synchronous vectorized filesystem client backed by an SMB2/3 share.
///
/// `server` may be `host`, `host:port`, or `[ipv6]:port`; port 445 is added
/// when no port is present. An empty username/password requests guest access.
///
/// This client owns a Tokio runtime. From async code, keep its entire
/// lifetime inside a blocking worker (for example, `spawn_blocking`).
/// Connecting, using, or dropping it inside an async task can panic.
pub struct SmbVecFs {
    runtime: Runtime,
    client: SmbClient,
    tree: Arc<ShareSession>,
    last_share_reattach_failure: Option<connection::ShareReattachFailure>,
    cwd: PathBuf,
    next_fd: Fd,
    open_files: HashMap<Fd, SmbOpen>,
    // Borrowed CLOSE transferred cleanup to the original session. Keep
    // the descriptor reserved until the caller acknowledges the handoff.
    close_receipts: HashSet<Fd>,
    deferred_closes: Vec<DeferredClose>,
    server_copy_enabled: bool,
    disconnected: bool,
    #[cfg(feature = "test-faults")]
    fault_injector: Option<Arc<dyn FaultInjector>>,
    #[cfg(feature = "test-faults")]
    last_writev_was_concurrent: bool,
}

// Synchronous callers poll request futures themselves; one worker drives the
// connection's background protocol tasks between calls. Retain per-connection
// ownership so shutdown and Python's post-fork reconnect need no global reactor.
fn smb_runtime() -> IoResult<Runtime> {
    Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .map_err(|error| {
            vfsi_core::internal::errors::transport(
                vfsi_core::TransportKind::Other,
                format!("create SMB runtime: {error}"),
            )
        })
}

impl Drop for SmbVecFs {
    fn drop(&mut self) {
        let _ = self.shutdown_inner();
    }
}

mod ownership;
use ownership::{CloseState, DeferredClose, ShareSession};

mod connection;
mod copy;
mod directory;
mod handles;
mod io;
mod metadata;
mod protocol;
mod vector;

use protocol::*;

#[cfg(test)]
mod error_tests;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod option_layout_tests {
    use super::*;
    #[test]
    fn packed_smb_options_keep_defaults_and_flags_independent() {
        assert_eq!(std::mem::size_of::<SmbConnectFlags>(), 1);
        let default = SmbConnectOptions::default();
        assert!(default.auto_reconnect() && default.compression());
        for bits in 0..4 {
            let options = default
                .with_auto_reconnect(bits & 1 != 0)
                .with_compression(bits & 2 != 0);
            assert_eq!(options.auto_reconnect(), bits & 1 != 0);
            assert_eq!(options.compression(), bits & 2 != 0);
            assert_eq!(options.connect_timeout, default.connect_timeout);
            assert_eq!(options.request_timeout, default.request_timeout);
        }
    }
}
