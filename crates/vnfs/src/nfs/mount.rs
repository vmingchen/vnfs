//! Linux NFS mount discovery and local-to-remote path mapping.
use crate::IoResult;
use crate::helpers::{PathMapper, ResolvePath};
pub use crate::native_nfs::NfsMount;
use std::path::{Path, PathBuf};

/// A direct NFS connection and the local-to-remote namespace mapping for one
/// discovered Linux mount directory.
///
/// Use this when an application needs both mount details (for grouping or
/// diagnostics) and a direct NFS client. It discovers the mount once, opens
/// from that pinned configuration, and maps operands relative to the supplied
/// local directory. Access through this session does not share the kernel NFS
/// client's cache or state.
#[cfg(all(feature = "nfs", target_os = "linux"))]
#[derive(Debug)]
pub struct NfsMountSession {
    mount: NfsMount,
    fs: super::Nfs,
    paths: PathMapper,
}

#[cfg(all(feature = "nfs", target_os = "linux"))]
impl NfsMountSession {
    /// Discover and connect using an absolute directory on a supported NFSv4
    /// mount. Unsupported, ambiguous, stale, or insecurely configured mounts
    /// are errors; there is no AUTH_SYS downgrade or kernel fallback.
    pub fn from_mount(directory: impl AsRef<Path>) -> IoResult<Self> {
        super::NfsBuilder::from_mount(directory)?.connect_session()
    }

    /// Connect from pinned discovery information with default tuning.
    /// To customize, use `mount.builder()?.request_timeout(timeout).connect_session()`.
    pub fn from_discovered(mount: NfsMount) -> IoResult<Self> {
        super::NfsBuilder::from_mount_config(mount)?.connect_session()
    }

    pub(crate) fn from_connected(mount: NfsMount, fs: super::Nfs) -> Self {
        let paths = PathMapper::from_validated_root(mount.local_path().to_path_buf());
        Self { mount, fs, paths }
    }

    /// The validated direct NFS client.
    pub fn fs(&self) -> &super::Nfs {
        &self.fs
    }

    /// Information about the discovered kernel mount.
    pub fn mount(&self) -> &NfsMount {
        &self.mount
    }

    /// Borrow the session's validated path mapper without rediscovering the mount.
    pub fn paths(&self) -> &PathMapper {
        &self.paths
    }

    /// The local directory whose contents form this session's namespace root.
    pub fn local_root(&self) -> &Path {
        self.paths.local_root()
    }

    /// Map a local operand into this client's root-relative namespace.
    pub fn map(&self, path: impl AsRef<Path>, policy: ResolvePath) -> IoResult<PathBuf> {
        self.paths.map(path, policy)
    }

    /// Map a cohort while sharing no-follow parent resolution within the call.
    pub fn map_many<P: AsRef<Path>>(
        &self,
        paths: &[P],
        policy: ResolvePath,
    ) -> vfsi_core::VResult<Vec<PathBuf>> {
        self.paths.map_many(paths, policy)
    }

    /// Map a root-relative backend path back into the local namespace.
    pub fn local_path(&self, path: impl AsRef<Path>) -> IoResult<PathBuf> {
        self.paths.local_path(path)
    }
}

/// Operands sharing one mount and credential snapshot, in input order.
#[derive(Debug)]
pub struct MountGroup {
    mount: NfsMount,
    indices: Vec<usize>,
    paths: Vec<PathBuf>,
}

impl MountGroup {
    /// The original operand positions, including duplicates.
    pub fn indices(&self) -> &[usize] {
        &self.indices
    }

    /// Backend paths relative to the mount root, in group order.
    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    /// Expand to the mount root. Connecting revalidates the snapshot.
    pub fn mount_root(&self) -> IoResult<NfsMount> {
        self.mount.clone().into_mount_root()
    }

    /// Restore group results to the caller's original operand positions.
    /// A length mismatch leaves the output unchanged.
    pub fn scatter<T>(&self, values: Vec<T>, output: &mut [T]) -> IoResult<()> {
        if values.len() != self.indices.len()
            || self.indices.last().is_some_and(|&i| i >= output.len())
        {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        for (&index, value) in self.indices.iter().zip(values) {
            output[index] = value;
        }
        Ok(())
    }
}

/// Successful groups and individual discovery failures, indexed by input.
#[derive(Debug, Default)]
pub struct MountGroups {
    /// Groups in order of first occurrence.
    pub groups: Vec<MountGroup>,
    /// Paths requiring individual handling, including unsupported mounts.
    pub errors: Vec<(usize, std::io::Error)>,
}

impl NfsMount {
    /// Resolve an existing operand once and return the whole mount and its
    /// backend path. Unlike [Self::discover_operand], sibling operands can
    /// share a session at this root. Keep the namespace stable during use.
    pub fn discover_at_root(
        path: impl AsRef<Path>,
        policy: ResolvePath,
    ) -> IoResult<(Self, PathBuf)> {
        let (mount, mapped) = Self::map_operand(path.as_ref(), policy, &mut Default::default())?;
        Ok((mount.into_mount_root()?, mapped))
    }

    fn map_operand(
        path: &Path,
        policy: ResolvePath,
        table: &mut vfsi_nfs::mount::MountTable,
    ) -> IoResult<(Self, PathBuf)> {
        let (base, leaf) = policy.split_operand(path)?;
        let inner = vfsi_nfs::mount::NfsMount::discover_with_table(&base, table)?;
        if inner.local_path() != base {
            return Err(std::io::Error::from_raw_os_error(libc::ESTALE));
        }
        let mapped = root_operand(inner.mount_point(), &base, &leaf)?;
        Ok((Self { inner }, mapped))
    }

    /// Batch a read-only operation on existing paths, once per eligible mount.
    ///
    /// The callback receives a mount root and paths relative to that root
    /// (e.g. `/dir/file`). Return one slot per path, using `None` for entries
    /// requiring native fallback. A discovery failure leaves the affected
    /// operand empty. A connection or callback error leaves that group empty.
    /// Other mounts and duplicate positions are preserved. Returning the
    /// wrong number of slots is a global error.
    ///
    /// Only use this for reads that are safe to retry. For writes or detailed
    /// discovery errors use [`Self::group_paths`].
    pub fn dispatch_read<T>(
        paths: &[impl AsRef<Path>],
        policy: ResolvePath,
        mut submit: impl FnMut(&Self, &[PathBuf]) -> IoResult<Vec<Option<T>>>,
    ) -> IoResult<Vec<Option<T>>> {
        let mut out = Vec::new();
        for group in Self::group_paths(paths, policy).groups {
            let Ok(root) = group.mount_root() else {
                continue;
            };
            let Ok(values) = submit(&root, &group.paths) else {
                continue;
            };
            if group.indices.len() == paths.len() && values.len() == paths.len() {
                return Ok(values);
            }
            out.resize_with(paths.len(), || None);
            group.scatter(values, &mut out)?;
        }
        out.resize_with(paths.len(), || None);
        Ok(out)
    }

    /// Group existing operands for batched access using one Linux mount table
    /// snapshot. This does not open sessions. Use [`MountGroup::paths`] with
    /// a session opened at [`MountGroup::mount_root`].
    pub fn group_paths(paths: &[impl AsRef<Path>], policy: ResolvePath) -> MountGroups {
        let mut result = MountGroups::default();
        let mut table = vfsi_nfs::mount::MountTable::default();
        let mut seen = std::collections::HashMap::<_, Result<(usize, usize), usize>>::new();
        for (i, path) in paths.iter().enumerate() {
            let operand = path.as_ref().as_os_str();
            let vacant = match seen.entry(operand) {
                std::collections::hash_map::Entry::Vacant(entry) => entry,
                std::collections::hash_map::Entry::Occupied(entry) => {
                    match *entry.get() {
                        Err(index) => {
                            let (_, error) = &result.errors[index];
                            let copy = error
                                .raw_os_error()
                                .map(std::io::Error::from_raw_os_error)
                                .unwrap_or_else(|| {
                                    std::io::Error::new(error.kind(), error.to_string())
                                });
                            result.errors.push((i, copy));
                        }
                        Ok((index, slot)) => {
                            let group = &mut result.groups[index];
                            group.indices.push(i);
                            group.paths.push(group.paths[slot].clone());
                        }
                    }
                    continue;
                }
            };
            let discovered = Self::map_operand(path.as_ref(), policy, &mut table);
            match discovered {
                Err(error) => {
                    vacant.insert(Err(result.errors.len()));
                    result.errors.push((i, error));
                }
                Ok((mount, mapped)) => {
                    let index = result
                        .groups
                        .iter()
                        .position(|g| g.mount.same_mount(&mount))
                        .unwrap_or_else(|| {
                            result.groups.push(MountGroup {
                                mount,
                                indices: Vec::new(),
                                paths: Vec::new(),
                            });
                            result.groups.len() - 1
                        });
                    let group = &mut result.groups[index];
                    vacant.insert(Ok((index, group.paths.len())));
                    group.indices.push(i);
                    group.paths.push(mapped);
                }
            }
        }
        result
    }
}

fn root_operand(root: &Path, base: &Path, leaf: &Path) -> IoResult<PathBuf> {
    let suffix = base
        .strip_prefix(root)
        .map_err(|_| std::io::Error::from_raw_os_error(libc::EXDEV))?;
    let mut mapped = Path::new("/").join(suffix);
    if let Some(name) = leaf.file_name() {
        mapped.push(name);
    }
    Ok(mapped)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires two NFS mounts"]
    fn live_group_and_scatter() {
        let a = std::env::var("VFSI_NFS_TEST_MOUNT").unwrap();
        let b = std::env::var("VFSI_NFS_TEST_MOUNT_RO").unwrap();
        let paths = ["/proc", &a, &b, &a];
        let result = NfsMount::group_paths(&paths, ResolvePath::Follow);
        assert_eq!(result.errors.len(), 1);
        assert_eq!(result.groups.len(), 2);
        let mut out = [0; 4];
        let first = &result.groups[0];
        assert!(first.scatter(vec![9], &mut out).is_err());
        assert!(first.scatter(vec![1, 3], &mut out[..3]).is_err());
        assert_eq!(out, [0; 4]);
        first.scatter(vec![1, 3], &mut out).unwrap();
        result.groups[1].scatter(vec![2], &mut out).unwrap();
        assert_eq!(out, [0, 1, 2, 3]);

        let results = NfsMount::dispatch_read(&paths, ResolvePath::Follow, |mount, batch| {
            if mount.local_path() == Path::new(&b) {
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
            assert_eq!(batch, [Path::new("/"), Path::new("/")]);
            Ok(vec![Some(1), Some(3)])
        })
        .unwrap();
        assert_eq!(results, [None, Some(1), None, Some(3)]);
        assert!(
            NfsMount::dispatch_read::<()>(&paths, ResolvePath::Follow, |_, _| Ok(vec![])).is_err()
        );
    }

    #[test]
    #[ignore = "requires a writable NFS mount"]
    fn live_group_nested_file() {
        let root = PathBuf::from(std::env::var("VFSI_NFS_TEST_MOUNT").unwrap());
        let dir = tempfile::tempdir_in(&root).unwrap();
        let path = dir.path().join("nested");
        std::fs::write(&path, b"data").unwrap();
        for policy in [ResolvePath::Follow, ResolvePath::NoFollow] {
            let result = NfsMount::group_paths(&[&path], policy);
            assert_eq!(result.groups.len(), 1);
            let group = &result.groups[0];
            let mount = group.mount_root().unwrap();
            let expected = Path::new("/").join(path.strip_prefix(mount.local_path()).unwrap());
            let (single, mapped) = NfsMount::discover_at_root(&path, policy).unwrap();
            assert_eq!(single, mount);
            assert_eq!(mapped, expected);
            assert_eq!(group.paths(), [expected]);
        }
    }

    #[test]
    fn root_operand_keeps_directories_and_file_names() {
        let map = |base: &str, leaf: &str| {
            root_operand(Path::new("/mnt"), Path::new(base), Path::new(leaf))
        };
        assert_eq!(map("/mnt", "/").unwrap(), Path::new("/"));
        assert_eq!(map("/mnt/a", "/").unwrap(), Path::new("/a"));
        assert_eq!(map("/mnt/a", "/b").unwrap(), Path::new("/a/b"));
        assert_eq!(
            map("/mnt2", "/").unwrap_err().raw_os_error(),
            Some(libc::EXDEV)
        );
        assert!(NfsMount::discover_at_root("/proc", ResolvePath::Follow).is_err());
    }

    #[test]
    fn grouping_keeps_failed_positions() {
        let paths = ["/proc/self/no-such-vnfs-file", "/proc", "/proc"];
        let result = NfsMount::group_paths(&paths, ResolvePath::Follow);
        assert!(result.groups.is_empty());
        assert_eq!(
            NfsMount::dispatch_read::<()>(&paths, ResolvePath::Follow, |_, _| unreachable!())
                .unwrap(),
            [None; 3]
        );
        assert_eq!(
            result.errors.iter().map(|e| e.0).collect::<Vec<_>>(),
            [0, 1, 2]
        );
    }
}
