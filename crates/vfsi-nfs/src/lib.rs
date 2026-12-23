//! NFSv4.1 and NFSv4.2 backend for VFSI.
//!
//! Assemble a tree with [`VfsiExt::tree_builder`] and execute the plan with
//! [`api::TreeBuilder::build`]. Select [`api::TreeBuildMode::Fresh`] to
//! create an absent root under an existing parent without staging.
//!
//! Wrap a connected NFS backend in [`FsClient`] to use [`Vfsi`] and [`VfsiExt`].
//! The [`api`] module provides portable requests, options, results, and errors.
//!
//! [`VfsiExt::tree_builder`] and [`VfsiExt::build_tree`] default to
//! [`api::TreeBuildMode::MergeStrict`]. This mode and `MergeSkip` publish
//! completed writes and copies with hard links when the export permits them.
//! On standard NFS, `Atomic` is unsupported and [`api::TreeBuildMode::Replace`]
//! clears an existing root before writing. Use a disposable root.
//! With a cooperating test server, the opt-in [RENAME2 extension](https://github.com/vmingchen/vnfs/blob/main/docs/NFS_EXTENSIONS.md)
//! allows atomic publication and guarded directory exchange.

pub use vfsi_core::{ScalarExt, Vfsi, VfsiExt, api, native_status, transport_kind};
pub use vfsi_sync::FsClient;

#[cfg(all(doctest, feature = "ffi"))]
#[doc = include_str!("../README.md")]
mod readme {}

#[cfg(feature = "ffi")]
pub mod client;
#[cfg(feature = "ffi")]
pub mod compound;
#[cfg(feature = "ffi")]
mod identity;
#[cfg(all(feature = "ffi", target_os = "linux"))]
pub mod mount;
#[cfg(feature = "ffi")]
pub mod nfs;
#[cfg(feature = "ffi")]
mod planner;
#[cfg(feature = "ffi")]
pub mod rpc;
#[cfg(feature = "ffi")]
pub mod session;

#[cfg(feature = "ffi")]
pub mod telemetry;

/// Stable entry points used by the out-of-tree libFuzzer targets.
#[doc(hidden)]
#[cfg(feature = "fuzzing")]
pub mod fuzzing;

#[cfg(all(feature = "ffi", feature = "rpcsec-gss"))]
pub use nfs::RpcsecGssProtection;
#[cfg(feature = "ffi")]
pub use nfs::{
    NfsAuth, NfsClientBuilder, NfsConnectOptions, NfsEvent, NfsObserver, NfsReadPool,
    NfsReadPoolOptions, NfsRecoveryPolicy, NfsServerCopyStats, NfsVecFs,
};

#[cfg(all(test, feature = "ffi"))]
fn live_test_server() -> Option<String> {
    let Ok(server) = std::env::var("VFSI_NFS_SERVER") else {
        assert_ne!(std::env::var("VFSI_NFS_REQUIRED").as_deref(), Ok("1"));
        eprintln!("skipping NFS integration test: VFSI_NFS_SERVER not set");
        return None;
    };
    Some(server)
}

#[cfg(feature = "ffi")]
#[doc(hidden)]
mod shared_contract_boundary {
    //! Shared types and helpers have one owner instead of protocol aliases.
    //!
    //! ```compile_fail,E0432
    //! use vfsi_nfs::vecfs;
    //! ```
    //!
    //! ```compile_fail,E0432
    //! use vfsi_nfs::path;
    //! ```
    //!
    //! ```compile_fail,E0432
    //! use vfsi_nfs::error;
    //! ```
    //!
    //! ```compile_fail,E0603
    //! use vfsi_nfs::nfs::FsClient;
    //! ```
}

// Unit assertions inspect real native values; category-only errors have none.
#[cfg(all(test, feature = "ffi"))]
use vfsi_sync::test_support::test_native_code;
