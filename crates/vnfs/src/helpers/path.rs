//! Backend-independent mapping from local paths into a rooted client namespace.

use crate::{IoError, IoResult};
use std::collections::hash_map::Entry;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use vfsi_core::IndexedError;

fn io_error(path: &Path, error: IoError) -> IoError {
    vfsi_core::internal::errors::with_context(error, "path mapper", path)
}

/// Resolution policy for the final component of an application operand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResolvePath {
    /// Resolve an existing operand, including its final symlink.
    Follow,
    /// Resolve only its parent. Suitable for links, removal and new destinations.
    NoFollow,
}

impl ResolvePath {
    /// Choose a canonical client root and backend operand for an existing
    /// path. Directories start at their own mount, files at their parent.
    /// NoFollow keeps a final symlink on its parent's mount.
    pub fn split_operand(self, path: impl AsRef<Path>) -> IoResult<(PathBuf, PathBuf)> {
        let path = path.as_ref();
        let canonical = |p: &Path| std::fs::canonicalize(p).map_err(|error| io_error(p, error));
        if self == Self::NoFollow {
            let meta = std::fs::symlink_metadata(path).map_err(|error| io_error(path, error))?;
            if meta.is_dir() {
                return Ok((canonical(path)?, PathBuf::from("/")));
            }
            let (parent, name) = terminal(path)?;
            return Ok((canonical(parent)?, Path::new("/").join(name)));
        }
        let mut base = canonical(path)?;
        let mut operand = PathBuf::from("/");
        if !std::fs::metadata(&base)
            .map_err(|error| io_error(path, error))?
            .is_dir()
        {
            operand.push(
                base.file_name()
                    .ok_or_else(|| IoError::from_raw_os_error(libc::EINVAL))?,
            );
            base.pop();
        }
        Ok((base, operand))
    }
}

fn terminal(path: &Path) -> IoResult<(&Path, &OsStr)> {
    // Check the original spelling before components erase a trailing slash or dot.
    if vfsi_core::path::requires_directory(path) {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    let mut parts = path.components();
    let name = match parts.next_back() {
        Some(std::path::Component::Normal(name)) if !name.as_encoded_bytes().contains(&0) => name,
        _ => return Err(std::io::ErrorKind::InvalidInput.into()),
    };
    let parent = parts.as_path();
    Ok((
        if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        },
        name,
    ))
}

/// Standalone local-to-root-relative path mapping. It owns no filesystem and
/// makes no claim that a client is rooted here. This maps namespace spellings;
/// it is not race-free confinement or kernel/direct-client coherence.
#[derive(Debug)]
pub struct PathMapper {
    local_root: PathBuf,
}
impl PathMapper {
    pub fn new(local_root: impl AsRef<Path>) -> IoResult<Self> {
        let requested = local_root.as_ref();
        let local_root =
            std::fs::canonicalize(requested).map_err(|error| io_error(requested, error))?;
        if !std::fs::metadata(&local_root)
            .map_err(|error| io_error(requested, error))?
            .is_dir()
        {
            return Err(IoError::from_raw_os_error(libc::ENOTDIR));
        }
        Ok(Self::from_validated_root(local_root))
    }
    /// Use a canonical directory already validated by mount discovery or `new`.
    /// This deliberately performs no further host filesystem lookup.
    pub(crate) fn from_validated_root(local_root: PathBuf) -> Self {
        Self { local_root }
    }
    pub fn local_root(&self) -> &Path {
        &self.local_root
    }
    /// Translate a local operand without UTF-8 conversion. Relative operands
    /// use the process working directory; backend paths are always root-relative.
    pub fn map(&self, path: impl AsRef<Path>, policy: ResolvePath) -> IoResult<PathBuf> {
        let path = path.as_ref();
        match policy {
            ResolvePath::Follow => {
                let absolute =
                    std::fs::canonicalize(path).map_err(|error| io_error(path, error))?;
                Ok(Path::new("/").join(self.suffix(&absolute)?))
            }
            ResolvePath::NoFollow => {
                let (parent, name) = terminal(path)?;
                let resolved =
                    std::fs::canonicalize(parent).map_err(|error| io_error(parent, error))?;
                self.map_terminal(&resolved, name)
            }
        }
    }

    fn suffix<'p>(&self, absolute: &'p Path) -> IoResult<&'p Path> {
        absolute
            .strip_prefix(&self.local_root)
            .map_err(|_| IoError::from_raw_os_error(libc::EXDEV))
    }

    fn map_terminal(&self, resolved: &Path, name: &OsStr) -> IoResult<PathBuf> {
        // A no-follow operand naming the root itself has a parent outside it.
        if self.local_root.file_name() == Some(name) && self.local_root.parent() == Some(resolved) {
            return Ok(PathBuf::from("/"));
        }
        let suffix = self.suffix(resolved)?;
        let mut result = PathBuf::with_capacity(suffix.as_os_str().len() + name.len() + 2);
        result.push("/");
        result.push(suffix);
        result.push(name);
        Ok(result)
    }

    /// Map a cohort, resolving each distinct parent once for no-follow operands.
    /// Follow mode retains ordinary per-operand canonicalization. This is a
    /// bounded caller-owned cohort, not a persistent path or metadata cache.
    pub fn map_many<P: AsRef<Path>>(
        &self,
        paths: &[P],
        policy: ResolvePath,
    ) -> crate::VResult<Vec<PathBuf>> {
        self.mapped(paths, policy)
            .enumerate()
            .map(|(i, item)| item.map_err(|error| IndexedError::at(i, error)))
            .collect()
    }

    /// Map independently, retaining local errors in their original positions.
    /// Use map_many when a single mapping error must prevent all work.
    pub fn map_each<P: AsRef<Path>>(&self, paths: &[P], policy: ResolvePath) -> MappedPaths {
        let mut valid = Vec::with_capacity(paths.len());
        let mut errors = Vec::new();
        for (i, item) in self.mapped(paths, policy).enumerate() {
            match item {
                Ok(path) => valid.push(path),
                Err(error) => errors.push((i, error)),
            }
        }
        MappedPaths { valid, errors }
    }

    fn mapped<'a, P: AsRef<Path>>(
        &'a self,
        paths: &'a [P],
        policy: ResolvePath,
    ) -> impl Iterator<Item = IoResult<PathBuf>> + 'a {
        // A cohort of siblings needs one canonical parent and no hash table.
        // Keep a mapped prefix for in-root parents. Outside parents still need
        // the per-name root check in map_terminal.
        enum Parent {
            Mapped(PathBuf),
            Outside(PathBuf),
        }
        let mut first_parent = None;
        let mut other_parents = std::collections::HashMap::new();
        paths.iter().map(move |path| {
            let path = path.as_ref();
            if policy == ResolvePath::Follow || paths.len() == 1 {
                return self.map(path, policy);
            }
            let (parent, name) = terminal(path)?;
            let resolve = || {
                let host = std::fs::canonicalize(parent).map_err(|e| io_error(parent, e))?;
                Ok::<_, IoError>(match host.strip_prefix(&self.local_root) {
                    Ok(suffix) => Parent::Mapped(Path::new("/").join(suffix)),
                    Err(_) => Parent::Outside(host),
                })
            };
            let resolved = match &first_parent {
                None => &first_parent.insert((parent, resolve()?)).1,
                Some((first, resolved)) if *first == parent => resolved,
                Some(_) => match other_parents.entry(parent) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => entry.insert(resolve()?),
                },
            };
            match resolved {
                Parent::Mapped(prefix) => {
                    let mut path =
                        PathBuf::with_capacity(prefix.as_os_str().len() + name.len() + 1);
                    path.push(prefix);
                    path.push(name);
                    Ok(path)
                }
                Parent::Outside(host) => self.map_terminal(host, name),
            }
        })
    }

    /// Restore the absolute local spelling of a backend path. Does not stat it.
    pub fn local_path(&self, path: impl AsRef<Path>) -> IoResult<PathBuf> {
        let path = path.as_ref();
        if path.as_os_str().as_encoded_bytes().contains(&0)
            || path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(IoError::from(std::io::ErrorKind::InvalidInput));
        }
        // Path::strip_prefix normalizes away a final slash or dot. Remove
        // only the leading separators so the host still enforces ENOTDIR.
        #[cfg(unix)]
        let relative = {
            use std::os::unix::ffi::OsStrExt;
            let mut bytes = path.as_os_str().as_bytes();
            while let Some(rest) = bytes.strip_prefix(b"/") {
                bytes = rest;
            }
            Path::new(OsStr::from_bytes(bytes))
        };
        #[cfg(not(unix))]
        let relative = path.strip_prefix("/").unwrap_or(path);
        Ok(self.local_root.join(relative))
    }
}

/// A mapped cohort ready for one vector call.
#[derive(Debug)]
#[must_use]
pub struct MappedPaths {
    valid: Vec<PathBuf>,
    errors: Vec<(usize, IoError)>,
}

impl MappedPaths {
    /// Submit valid paths once in input order. A global dispatch error remains
    /// global. Local errors are NotAttempted. Empty cohorts skip dispatch.
    pub fn dispatch<T>(
        self,
        submit: impl FnOnce(&[PathBuf]) -> crate::EachResult<T>,
    ) -> crate::EachResult<T> {
        let results = if self.valid.is_empty() {
            Vec::new()
        } else {
            // Preserve rejection before dispatch. Once submitted, malformed
            // replies must retain per-input certainty, including local errors.
            vfsi_core::internal::vec_result_slots(Ok(submit(&self.valid)?), self.valid.len())
        };
        if self.errors.is_empty() {
            return Ok(results);
        }
        let mut slots = Vec::with_capacity(results.len() + self.errors.len());
        let mut results = results.into_iter();
        for (index, error) in self.errors {
            slots.extend(results.by_ref().take(index - slots.len()));
            slots.push(Err(vfsi_core::OpError::not_attempted(error)));
        }
        slots.extend(results);
        Ok(slots)
    }
}

/// Translate backend descendants to the spelling supplied on the command line.
/// This is lexical presentation only and performs no filesystem lookups.
#[derive(Clone, Copy, Debug)]
pub struct OperandPaths<'a> {
    typed: &'a Path,
    root: &'a Path,
}

impl<'a> OperandPaths<'a> {
    pub fn new(typed: &'a Path, root: &'a Path) -> Self {
        Self { typed, root }
    }

    /// The backend path to start traversal at, before rendering results.
    pub fn backend_root(&self) -> &'a Path {
        self.root
    }

    /// Preserve the exact operand for the root, including redundant separators.
    pub fn render(&self, path: &Path) -> IoResult<PathBuf> {
        let suffix = self.relative(path)?;
        if suffix.as_os_str().is_empty() {
            return Ok(self.typed.to_owned());
        }
        Ok(self.join_suffix(suffix))
    }

    /// Validate a backend descendant without allocating a display path.
    /// Returns an empty path for the operand itself. This is a lexical
    /// check only and does not resolve symlinks.
    pub fn relative<'p>(&self, path: &'p Path) -> IoResult<&'p Path> {
        // Wide listings usually contain direct children. For an exact byte
        // prefix and a single normal name, avoid two component iterators.
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let root = self.root.as_os_str().as_bytes();
            let prefix = root.strip_suffix(b"/").unwrap_or(root);
            if !root.is_empty()
                && let Some(rest) = path.as_os_str().as_bytes().strip_prefix(prefix)
                && let Some(name) = rest.strip_prefix(b"/")
                && !matches!(name, b"" | b"." | b"..")
                && !name.contains(&b'/')
                && !name.contains(&0)
            {
                return Ok(Path::new(OsStr::from_bytes(name)));
            }
        }
        let suffix = path
            .strip_prefix(self.root)
            .map_err(|_| IoError::from_raw_os_error(libc::EINVAL))?;
        if suffix
            .components()
            .any(|part| !matches!(part, std::path::Component::Normal(_)))
            || suffix.as_os_str().as_encoded_bytes().contains(&0)
        {
            return Err(IoError::from_raw_os_error(libc::EINVAL));
        }
        Ok(suffix)
    }

    fn join_suffix(&self, suffix: &Path) -> PathBuf {
        let mut result =
            PathBuf::with_capacity(self.typed.as_os_str().len() + 1 + suffix.as_os_str().len());
        result.push(self.typed);
        result.push(suffix);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::{PathMapper, terminal};
    use std::path::Path;

    #[test]
    fn operand_relative_validates_without_rendering() {
        let mapper = super::OperandPaths::new(Path::new("./display"), Path::new("/root"));
        assert_eq!(mapper.backend_root(), Path::new("/root"));
        assert_eq!(
            mapper.render(mapper.backend_root()).unwrap(),
            Path::new("./display")
        );
        for (path, suffix) in [
            ("/root", ""),
            ("/root/child", "child"),
            ("/root/sub/name", "sub/name"),
        ] {
            assert_eq!(mapper.relative(Path::new(path)).unwrap(), Path::new(suffix));
        }
        for bad in ["/root-other/file", "/root/../file", "/root/a\0b"] {
            assert!(mapper.relative(Path::new(bad)).is_err());
            assert!(mapper.render(Path::new(bad)).is_err());
        }
    }

    #[test]
    fn nofollow_splits_the_final_component_without_erasing_directory_requirements() {
        for (path, parent) in [
            ("file", "."),
            ("./file", "."),
            ("/file", "/"),
            ("a//file", "a"),
        ] {
            assert_eq!(
                terminal(Path::new(path)).unwrap(),
                (Path::new(parent), std::ffi::OsStr::new("file"))
            );
        }
        for path in ["", "/", "file/", "file/.", "file/..", "bad\0name"] {
            assert_eq!(
                terminal(Path::new(path)).unwrap_err().kind(),
                std::io::ErrorKind::InvalidInput
            );
        }
    }

    #[test]
    fn validated_root_constructor_performs_no_filesystem_lookup() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        directory.close().unwrap();

        let mapper = PathMapper::from_validated_root(root.clone());
        assert_eq!(mapper.local_root(), root);
        assert_eq!(mapper.local_path("child").unwrap(), root.join("child"));
        assert_eq!(
            crate::test_native_code(&(PathMapper::new(&root).unwrap_err())),
            libc::ENOENT as u32
        );
    }
}
