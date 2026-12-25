#![doc = include_str!("../README.md")]
#![cfg(target_os = "linux")]

use std::io::{Error, ErrorKind, Result};
use std::path::{Path, PathBuf};
use vfsi_core::api::Vfsi;

mod decorator;
mod engine;
pub mod lru;
pub mod memory;
pub mod persistent;
mod read;
pub mod sparse;
mod store;
pub use decorator::{Cache, Cached, CachedFile};
pub use engine::Stats;
#[doc(hidden)]
pub mod integration {
    pub use crate::engine::{Admission, Engine, Mutation, Observation, Ticket};
    pub use crate::read::{Demand, Miss};

    /// A dispatched vector of the wrong size has no reliable slot mapping.
    pub fn invalid_outcomes<T>(expected: usize) -> Vec<vfsi_core::OpResult<T>> {
        (0..expected)
            .map(|_| {
                Err(vfsi_core::OpError::unknown(
                    vfsi_core::internal::errors::invalid_reply(
                        "invalid cache source outcome count",
                    ),
                    None,
                ))
            })
            .collect()
    }
}

/// An explicit source consistency contract. No policy is inferred from a path.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Consistency {
    /// The dataset is fixed. Contents and filesystem object IDs cannot be reused.
    Immutable,
    /// A backend adapter supplies a persistent incarnation token and change ID.
    CloseToOpen,
}

/// Configure a private disk store. Directory, capacity and policy are required.
#[derive(Clone)]
pub struct Builder {
    path: Option<PathBuf>,
    root: Option<PathBuf>,
    policy: Option<Consistency>,
    disk: u64,
    free: u64,
    block: u64,
    memory: u64,
    inflight: u64,
    objects: usize,
    speculative: u64,
    testing: bool,
}
impl Default for Builder {
    fn default() -> Self {
        Self {
            path: None,
            root: None,
            policy: None,
            disk: 0,
            free: 64 << 20,
            block: 4096,
            memory: 16 << 20,
            inflight: 64 << 20,
            objects: 256,
            speculative: 0,
            testing: false,
        }
    }
}
impl Builder {
    pub fn directory(mut self, path: impl AsRef<Path>) -> Self {
        self.path = Some(path.as_ref().into());
        self
    }
    pub fn dataset_root(mut self, path: impl AsRef<Path>) -> Self {
        self.root = Some(path.as_ref().into());
        self
    }
    pub fn consistency(mut self, policy: Consistency) -> Self {
        self.policy = Some(policy);
        self
    }
    pub fn max_disk_bytes(mut self, n: u64) -> Self {
        self.disk = n;
        self
    }
    pub fn min_free_bytes(mut self, n: u64) -> Self {
        self.free = n;
        self
    }
    pub fn max_metadata_bytes(mut self, n: u64) -> Self {
        self.memory = n;
        self
    }
    pub fn max_inflight_bytes(mut self, n: u64) -> Self {
        self.inflight = n;
        self
    }
    /// Limit admitted generations, including those awaiting their first fill.
    /// The same limit applies separately to anonymous backing files, including
    /// those still held by in-flight reads after eviction.
    pub fn max_objects(mut self, n: usize) -> Self {
        self.objects = n;
        self
    }
    pub fn block_size(mut self, n: u64) -> Self {
        self.block = n;
        self
    }
    /// Allow bounded edge expansion for small reads. Zero means exact reads.
    pub fn max_speculative_bytes(mut self, n: u64) -> Self {
        self.speculative = n;
        self
    }
    #[doc(hidden)]
    pub fn allow_tmpfs_for_tests(mut self) -> Self {
        self.testing = true;
        self
    }

    pub fn build<F: Vfsi>(self, source: F) -> Result<Cached<F>> {
        if self.policy != Some(Consistency::Immutable) {
            return Err(Error::new(
                ErrorKind::Unsupported,
                "direct NFS requires an identity adapter",
            ));
        }
        Ok(Cached::new(source, self.engine()?))
    }
    /// Build an engine for an adapter that verifies NFS close-to-open evidence.
    #[doc(hidden)]
    pub fn nfs_engine(self) -> Result<engine::Engine> {
        if self.policy != Some(Consistency::CloseToOpen) {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "NFS requires close-to-open consistency",
            ));
        }
        self.engine()
    }
    fn engine(self) -> Result<engine::Engine> {
        let invalid = || {
            Error::new(
                ErrorKind::InvalidInput,
                "provide a private directory, consistency policy and positive cache limits",
            )
        };
        let path = self.path.as_deref().ok_or_else(invalid)?;
        if path.as_os_str().is_empty()
            || self.policy.is_none()
            || self.disk == 0
            || self.objects == 0
            || self.objects > 1 << 20
            || self.memory == 0
            || self.inflight == 0
            || !self.block.is_power_of_two()
            || !(4096..=1048576).contains(&self.block)
        {
            return Err(invalid());
        }
        if let Some(root) = &self.root {
            let root = root.canonicalize()?;
            let dir = if path.exists() {
                path.canonicalize()?
            } else {
                path.parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new("."))
                    .canonicalize()?
                    .join(path.file_name().ok_or_else(invalid)?)
            };
            if dir.starts_with(&root) || root.starts_with(&dir) {
                return Err(Error::new(
                    ErrorKind::InvalidInput,
                    "source and cache directories overlap",
                ));
            }
        }
        let store = store::Store::open(path, &self)?;
        Ok(engine::Engine::new(self, store))
    }
}

#[cfg(test)]
mod tests;
