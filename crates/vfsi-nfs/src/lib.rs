//! NFSv4.1 and NFSv4.2 backend for VFSI.
//!
//! Shared requests and errors belong to `vfsi-core`; native backend contracts
//! and helpers belong to `vfsi-sync`. This crate exposes NFS-specific APIs.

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
fn test_native_code(error: &std::io::Error) -> u32 {
    match vfsi_core::native_status(error) {
        Some(
            vfsi_core::StatusCode::Errno(code)
            | vfsi_core::StatusCode::Nfs(code)
            | vfsi_core::StatusCode::Smb(code),
        ) => code,
        _ => panic!("expected a native status, got {error:?}"),
    }
}
