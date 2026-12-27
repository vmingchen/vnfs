//! Bind a command to a single filesystem, retaining the path mapper alongside it.
use crate::files::{Capabilities, ResourceLimits, StagedCopy, Vfsi, VfsiExt};
use crate::helpers::{PathMapper, ResolvePath};
use crate::nfs::Nfs;
use crate::nfs::mount::{NfsMount, NfsMountSession};
use crate::posix::Posix;
use crate::{EachResult, IoResult};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Explicit transport for a [MountSession]. Automatic per-path routing is
/// available separately with [Auto](crate::mounted::Auto).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// Use the kernel filesystem for the entire session.
    Local,
    /// Require direct NFS and fail closed if discovery or connection fails.
    Nfs,
}

impl Backend {
    /// Read the explicit `VNFS_IMPL` selection used by command-line ports.
    ///
    /// Only `nfs` and `local` (also spelled `dummy`) enable a session.
    /// Missing, non-Unicode, `off` and unknown values leave the native path active.
    /// Opening a session directly never consults this variable.
    pub fn from_env() -> Option<Self> {
        Self::selection(&std::env::var("VNFS_IMPL").ok()?)
    }

    fn selection(value: &str) -> Option<Self> {
        match value {
            "local" | "dummy" => Some(Self::Local),
            "nfs" => Some(Self::Nfs),
            _ => None,
        }
    }
}

enum Root {
    Local { fs: Posix, paths: PathMapper },
    Nfs(Box<NfsMountSession>),
}

/// Borrow the concrete client of a pinned [MountSession].
pub enum MountClient<'a> {
    /// Kernel access.
    Local(&'a Posix),
    /// Direct access to the mounted export.
    Nfs(&'a Nfs),
}

/// Access a discovered directory through a fixed kernel or direct NFS client.
///
/// Use [with_mount!](crate::with_mount) for static dispatch to all portable
/// operations. Pass backend paths to the client. Direct NFS and the kernel use
/// independent caches. Keep the root, credentials and mount policy stable
/// while reusing a session.
pub struct MountSession {
    root: Root,
    copy_capabilities: OnceLock<Capabilities>,
}

impl MountSession {
    /// Connect using an existing discovery snapshot.
    pub fn open(mount: &NfsMount, backend: Backend) -> IoResult<Self> {
        match backend {
            Backend::Local => Self::local(mount.local_path()),
            Backend::Nfs => Ok(Self::new(Root::Nfs(Box::new(mount.connect_session()?)))),
        }
    }

    /// Bind a local directory without requiring an NFS mount.
    pub fn local(root: impl AsRef<Path>) -> IoResult<Self> {
        Self::local_with_limits(root.as_ref(), ResourceLimits::default())
    }

    /// Resolve one operand and return its session and backend path.
    /// A directory becomes the root. A final no-follow link stays on its parent.
    pub fn for_operand(
        path: impl AsRef<Path>,
        policy: ResolvePath,
        backend: Backend,
        limits: ResourceLimits,
    ) -> IoResult<(Self, PathBuf)> {
        let (base, operand) = policy.split_operand(path)?;
        let session = match backend {
            Backend::Local => Self::local_with_limits(&base, limits)?,
            Backend::Nfs => Self::new(Root::Nfs(Box::new(
                crate::nfs::NfsBuilder::from_mount(&base)?
                    .limits(limits)
                    .connect_session()?,
            ))),
        };
        Ok((session, operand))
    }

    fn new(root: Root) -> Self {
        Self {
            root,
            copy_capabilities: OnceLock::new(),
        }
    }
    fn local_with_limits(root: &Path, limits: ResourceLimits) -> IoResult<Self> {
        let paths = PathMapper::new(root)?;
        let fs = Posix::new(paths.local_root())?.with_limits(limits);
        Ok(Self::new(Root::Local { fs, paths }))
    }

    /// Match the local root or the full direct NFS discovery snapshot.
    pub fn matches(&self, mount: &NfsMount) -> bool {
        match &self.root {
            Root::Local { paths, .. } => paths.local_root() == mount.local_path(),
            Root::Nfs(session) => session.mount() == mount,
        }
    }
    /// Map between kernel and backend paths.
    pub fn paths(&self) -> &PathMapper {
        match &self.root {
            Root::Local { paths, .. } => paths,
            Root::Nfs(session) => session.paths(),
        }
    }
    /// Access a backend-specific operation or borrow the client for dispatch.
    pub fn client(&self) -> MountClient<'_> {
        match &self.root {
            Root::Local { fs, .. } => MountClient::Local(fs),
            Root::Nfs(session) => MountClient::Nfs(session.fs()),
        }
    }
    /// Stage direct NFS copies when server COPY is available. A missing
    /// capability returns None without submission. A capability query failure
    /// is reported and can be retried. See [VfsiExt::vstage_copy] for outcomes.
    pub fn try_stage_copy(
        &self,
        pairs: &[(impl AsRef<Path>, impl AsRef<Path>)],
    ) -> Option<EachResult<StagedCopy<Nfs>>> {
        let MountClient::Nfs(fs) = self.client() else {
            return None;
        };
        let caps = if let Some(caps) = self.copy_capabilities.get() {
            *caps
        } else {
            let caps = match fs.capabilities() {
                Ok(c) => c,
                Err(e) => return Some(Err(e)),
            };
            *self.copy_capabilities.get_or_init(|| caps)
        };
        caps.contains(Capabilities::SERVER_COPY)
            .then(|| fs.vstage_copy(pairs))
    }
}

/// Borrow a session's concrete client for one expression. Both branches
/// must return the same type. This does not box or dynamically dispatch I/O.
///
/// ```no_run
/// use vnfs::{mounted::{Backend, MountSession}, nfs::mount::NfsMount, with_mount, VfsiExt};
/// # fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let mount = NfsMount::discover("/mnt/data")?;
/// let session = MountSession::open(&mount, Backend::Nfs)?;
/// let bytes = with_mount!(session, |fs| fs.vread(&["one", "two"]))?;
/// # Ok(()) }
/// ```
#[macro_export]
macro_rules! with_mount {
    ($session:expr, |$fs:ident| $body:expr $(,)?) => {
        match ($session).client() {
            $crate::mounted::MountClient::Local($fs) => $body,
            $crate::mounted::MountClient::Nfs($fs) => $body,
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::directory::Attributes;
    use crate::files::ScalarExt;
    use std::io;
    #[test]
    fn backend_selection_is_opt_in() {
        assert_eq!(Backend::selection("nfs"), Some(Backend::Nfs));
        for value in ["local", "dummy"] {
            assert_eq!(Backend::selection(value), Some(Backend::Local));
        }
        for value in ["off", "", "NFS", "auto", "local "] {
            assert_eq!(Backend::selection(value), None);
        }
    }

    #[test]
    fn symlink_operand_uses_parent_session() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("alias");
        std::os::unix::fs::symlink("absent", &file).unwrap();
        let (session, path) = MountSession::for_operand(
            &file,
            ResolvePath::NoFollow,
            Backend::Local,
            ResourceLimits::default(),
        )
        .unwrap();
        assert_eq!(path, Path::new("/alias"));
        assert_eq!(
            session.paths().local_root(),
            root.path().canonicalize().unwrap()
        );
        assert!(session.try_stage_copy(&[("a", "b")]).is_none());
    }

    #[test]
    fn shallow_collection_preserves_empty_and_duplicate_roots() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("empty")).unwrap();
        std::fs::create_dir(root.path().join("full")).unwrap();
        std::fs::write(root.path().join("full/file"), b"data").unwrap();
        let backend = MountSession::local(root.path()).unwrap();
        let dirs = [
            Path::new("/full"),
            Path::new("/missing"),
            Path::new("/empty"),
            Path::new("/full"),
        ];
        let listings =
            crate::with_mount!(backend, |fs| fs.vlist_each(&dirs, Attributes::MODE)).unwrap();
        let single =
            crate::with_mount!(backend, |fs| fs.list_with(dirs[0], Attributes::MODE)).unwrap();
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].path(), Path::new("/full/file"));
        assert_eq!(
            crate::with_mount!(backend, |fs| fs.list_with(dirs[1], Attributes::MODE))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(listings.len(), dirs.len());
        for index in [0, 2, 3] {
            assert_eq!(listings[index].as_ref().unwrap().path, dirs[index]);
        }
        assert_eq!(
            listings[1].as_ref().unwrap_err().cause().kind(),
            io::ErrorKind::NotFound
        );
        assert!(listings[2].as_ref().unwrap().entries.is_empty());
        let first = &listings[0].as_ref().unwrap().entries;
        let duplicate = &listings[3].as_ref().unwrap().entries;
        assert_eq!(first.len(), 1);
        assert_eq!(duplicate.len(), 1);
        assert_eq!(first[0].path(), duplicate[0].path());
        assert!(
            crate::with_mount!(backend, |fs| fs
                .vlist_each(&[] as &[&Path], Attributes::MODE))
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    #[ignore = "requires VFSI_TEST_MOUNT pointing at a writable NFS fixture"]
    fn copy_capabilities_are_lazy_and_cached_after_a_successful_query() {
        let root = std::env::var("VFSI_TEST_MOUNT").expect("required NFS fixture");
        let mount = NfsMount::discover(&root).unwrap();
        let backend = MountSession::open(&mount, Backend::Nfs).unwrap();
        let copy_capabilities = &backend.copy_capabilities;
        assert!(copy_capabilities.get().is_none());
        crate::with_mount!(backend, |fs| fs
            .vlist_each(&[Path::new("/")], Attributes::MODE))
        .unwrap()
        .pop()
        .unwrap()
        .unwrap();
        assert!(
            copy_capabilities.get().is_none(),
            "listing must not query COPY capabilities"
        );
        if let Some(result) = backend.try_stage_copy(&[] as &[(&str, &str)]) {
            result.unwrap();
        }
        assert!(copy_capabilities.get().is_some());
        if let Some(result) = backend.try_stage_copy(&[] as &[(&str, &str)]) {
            result.unwrap();
        }
    }
}
