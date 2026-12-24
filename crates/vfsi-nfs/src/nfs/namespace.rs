//! Namespace resolution, symlink policy, and path mutations.

use super::*;
use std::os::unix::ffi::OsStrExt;

pub(super) fn reject_pending_mutations(
    slots: &mut [Option<vfsi_core::OpResult<()>>],
    pending: &[usize],
    cause: std::io::Error,
) {
    let causes = vfsi_core::internal::errors::fanout(cause, pending.len());
    for (&index, cause) in pending.iter().zip(causes) {
        slots[index] = Some(Err(vfsi_core::OpError::not_attempted(cause)));
    }
}

fn directory_target(target: &[u8]) -> bool {
    vfsi_core::path::requires_directory(Path::new(std::ffi::OsStr::from_bytes(target)))
}

fn decode_case_insensitive(bitmap: &bitmap4, attrs: &[u8]) -> IoResult<bool> {
    const CASE_INSENSITIVE: u32 = 1 << FATTR4_CASE_INSENSITIVE;
    match (crate::compound::bitmap_words(bitmap), attrs) {
        (Some([]), []) => Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "server did not report directory filename case sensitivity",
        )),
        (Some([CASE_INSENSITIVE]), [0, 0, 0, 0]) => Ok(false),
        (Some([CASE_INSENSITIVE]), [0, 0, 0, 1]) => Ok(true),
        _ => Err(vfsi_core::internal::errors::invalid_reply(
            "invalid case-insensitive directory attribute",
        )),
    }
}

fn resolve_lookup_result<T>(
    result: (T, u32),
    follow: bool,
    resolve_target: impl FnOnce() -> IoResult<(T, u32)>,
) -> IoResult<(T, u32)> {
    if follow && result.1 == nfs_ftype4_NF4LNK {
        resolve_target()
    } else {
        Ok(result)
    }
}

/// Root-relative application path for `path`, per the `HandleBackend::abs_path`
/// contract: absolute inputs are taken relative to the application root and
/// relative inputs resolve against `cwd`; neither includes the export prefix.
pub(super) fn namespace_path(cwd: &Path, path: &Path) -> PathBuf {
    let namespace_relative = if path.is_absolute() {
        path.strip_prefix("/").unwrap_or(path).to_path_buf()
    } else {
        cwd.join(path)
    };
    OsString::from_vec(normalize_bytes(path_bytes(&namespace_relative))).into()
}

/// Export-root path used for NFS resolution.
pub(super) fn server_path_for(root: &Path, cwd: &Path, path: &Path) -> PathBuf {
    root.join(namespace_path(cwd, path))
}

impl NfsVecFs {
    pub(super) fn visible_path(&self, server_path: &Path) -> PathBuf {
        Path::new("/").join(
            server_path
                .strip_prefix(&self.connection.root)
                .unwrap_or(server_path),
        )
    }

    /// Server path (export root joined with the namespace-relative path) used
    /// for NFS resolution.
    pub(super) fn server_path(&self, path: &Path) -> PathBuf {
        server_path_for(&self.connection.root, &self.cwd, path)
    }

    /// Server-path equivalent of [`HandleBackend::vf_path`]. Descriptors and the
    /// saved/cwd sentinels have no path.
    pub(super) fn server_vf_path(&self, file: &FileOperand) -> IoResult<PathBuf> {
        if file
            .path()
            .is_some_and(|path| path_bytes(path).contains(&0))
        {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        match file {
            FileOperand::Path {
                base: VfPathBase::Abs,
                path,
            } => Ok(self.server_path(&Path::new("/").join(path))),
            FileOperand::Path {
                base: VfPathBase::Cwd,
                path,
            }
            | FileOperand::CwdPath(path) => Ok(self.server_path(path)),
            FileOperand::Cwd => Ok(self.server_path(Path::new(""))),
            FileOperand::Fd(_) | FileOperand::Saved => {
                Err(std::io::Error::from(std::io::ErrorKind::InvalidInput))
            }
            _ => Err(std::io::Error::from(std::io::ErrorKind::InvalidInput)),
        }
    }

    // A namespace root has no mutable parent/name entry inside that namespace.
    // Reject it before a server-prefix split can address the export itself or
    // mistake its basename for a child. Keep root lookup and metadata valid.
    fn server_entry_path(&self, path: PathBuf) -> IoResult<PathBuf> {
        if path == self.connection.root {
            Err(std::io::Error::from_raw_os_error(libc::EBUSY))
        } else {
            Ok(path)
        }
    }

    fn server_vf_entry_path(&self, file: &FileOperand) -> IoResult<PathBuf> {
        // Preserve EBUSY for every alias of the configured namespace root.
        let path = self.server_entry_path(self.server_vf_path(file)?)?;
        vfsi_core::path::validate_entry_operand(file)?;
        Ok(path)
    }

    // Namespace operations take bare names. Preserve trailing separators
    // by checking directory intent without following the final symlink.
    fn require_directory_entry(&mut self, file: &FileOperand) -> IoResult<()> {
        let (_, kind) = self
            .resolve_files_nfs(&[file], false)?
            .pop()
            .expect("one directory lookup")
            .map_err(vfsi_core::OpError::into_cause)?;
        if kind != nfs_ftype4_NF4DIR {
            return Err(std::io::Error::from_raw_os_error(libc::ENOTDIR));
        }
        Ok(())
    }

    pub(super) fn removal_entry_path(&mut self, file: &FileOperand) -> IoResult<PathBuf> {
        let path = self.server_vf_entry_path(file)?;
        if file
            .path()
            .is_some_and(|path| path_bytes(path).ends_with(b"/"))
        {
            self.require_directory_entry(file)?;
        }
        Ok(path)
    }

    fn rename_entry_paths(
        &mut self,
        src: &FileOperand,
        dst: &FileOperand,
        mode: vfsi_core::api::RenameMode,
    ) -> IoResult<(PathBuf, PathBuf)> {
        use vfsi_core::api::RenameMode;
        let source = self.server_vf_entry_path(src)?;
        let destination = self.server_vf_entry_path(dst)?;
        let trailing = |file: &FileOperand| {
            file.path()
                .is_some_and(|path| path_bytes(path).ends_with(b"/"))
        };
        // Exchange allows unlike types. Each slash constrains its own entry.
        let exchange = matches!(mode, RenameMode::Exchange | RenameMode::ExchangeIf(_));
        if trailing(src) || (!exchange && trailing(dst)) {
            self.require_directory_entry(src)?;
        }
        if exchange && trailing(dst) {
            self.require_directory_entry(dst)?;
        }
        Ok((source, destination))
    }

    /// Resolve `files` to file handles in as few compounds as possible: each
    /// unique parent directory is resolved once, then all children are
    /// LOOKUPed in tolerant batches (`[PUTFH, LOOKUP, GETFH, GETATTR type]`
    /// per child). Returns per-index `(handle, own type)`; a failed LOOKUP
    /// (e.g. NOENT) is reported per path. When `follow` is set, a
    /// final-component symlink is followed through the existing per-path
    /// resolver. Descriptors resolve straight from the open-file table.
    pub(super) fn resolve_files_nfs(
        &mut self,
        files: &[&FileOperand],
        follow: bool,
    ) -> vfsi_core::EachResult<(NfsFh, u32)> {
        self.resolve_checked_files(files, follow, |_, _| Ok(()))
    }

    /// Validate both operands before issuing any source LOOKUP. Keep original
    /// indices so that a rejected path never shifts a sibling's result.
    pub(super) fn resolve_link_sources(
        &mut self,
        paths: &[&Path],
        destinations: Option<&[&Path]>,
    ) -> vfsi_core::EachResult<(NfsFh, u32)> {
        let files: Vec<_> = paths
            .iter()
            .map(|path| FileOperand::from_os_path(path))
            .collect();
        let refs: Vec<_> = files.iter().collect();
        self.resolve_checked_files(&refs, false, |fs, index| {
            if vfsi_core::path::requires_directory(paths[index]) {
                return Err(std::io::Error::from_raw_os_error(libc::ENOTDIR));
            }
            if let Some(destinations) = destinations {
                let dest = destinations[index];
                if vfsi_core::path::requires_directory(dest) || dest.as_os_str().is_empty() {
                    fs.server_entry_path(fs.server_path(dest))?;
                    return Err(std::io::Error::from_raw_os_error(libc::ENOTDIR));
                }
            }
            Ok(())
        })
    }

    pub(super) fn resolve_checked_files(
        &mut self,
        files: &[&FileOperand],
        follow: bool,
        preflight: impl Fn(&Self, usize) -> IoResult<()>,
    ) -> vfsi_core::EachResult<(NfsFh, u32)> {
        use std::collections::BTreeMap;
        use vfsi_core::OpError;
        let mut groups: BTreeMap<Box<[u8]>, Vec<_>> = BTreeMap::new();
        let mut out = (0..files.len()).map(|_| None).collect::<Vec<_>>();
        for (index, file) in files.iter().enumerate() {
            if let Err(error) = preflight(self, index) {
                out[index] = Some(Err(OpError::not_attempted(error)));
                continue;
            }
            if let FileOperand::Object(handle) = file {
                out[index] = Some(
                    self.object_fh(handle)
                        .map(|fh| (fh, 0))
                        .map_err(OpError::not_attempted),
                );
                continue;
            }
            if let Some(fd) = file.fd() {
                out[index] = Some(
                    self.open_files
                        .get(&fd)
                        .map(|open| (open.fh.clone(), 0))
                        .ok_or_else(|| {
                            OpError::not_attempted(std::io::Error::from_raw_os_error(
                                (ERR_EBADF) as i32,
                            ))
                        }),
                );
                continue;
            }
            let path = match self.server_vf_path(file) {
                Ok(path) => path,
                Err(error) => {
                    out[index] = Some(Err(OpError::not_attempted(error)));
                    continue;
                }
            };
            if normalize_bytes(path_bytes(&path)).is_empty() {
                out[index] = Some(Ok((self.nfs.root().clone(), nfs_ftype4_NF4DIR)));
                continue;
            }
            match split_path_bytes(path_bytes(&path)) {
                Ok((dir, name)) => groups
                    .entry(Box::from(dir))
                    .or_default()
                    .push((index, name.to_vec())),
                Err(_) => {
                    out[index] = Some(Err(OpError::not_attempted(
                        std::io::Error::from_raw_os_error((ERR_NOENT) as i32),
                    )))
                }
            }
        }
        for (dir, mut entries) in groups {
            let dirfh = match self.resolve_path(&path_from_bytes(&dir), true) {
                Ok(fh) => fh,
                Err(error) => {
                    {
                        let causes = vfsi_core::internal::errors::fanout(error, entries.len());
                        for ((index, _), error) in entries.into_iter().zip(causes) {
                            out[index] =
                                Some(Err(if vfsi_core::transport_kind(&(error)).is_some() {
                                    OpError::unknown(error, None)
                                } else {
                                    OpError::failed(error, None)
                                }));
                        }
                    }
                    continue;
                }
            };
            let ops: Vec<_> = entries
                .iter_mut()
                .map(|(_, name)| (dirfh.clone(), std::mem::take(name)))
                .collect();
            let results = match self.nfs.lookup_getattr_many(&ops) {
                Ok(results) => results,
                Err(error) => vfsi_core::internal::errors::fanout(error, entries.len())
                    .map(|error| Err(OpError::not_attempted(error)))
                    .collect(),
            };
            for ((index, _), result) in entries.into_iter().zip(results) {
                out[index] = Some(result.and_then(|result| {
                    resolve_lookup_result(result, follow, || {
                        #[cfg(feature = "test-faults")]
                        self.inject_open_fault(OpenFaultPoint::BeforeFollowSymlink { index })?;
                        let path = self.server_vf_path(files[index])?;
                        self.resolve_path_and_type(&path, true)
                    })
                    .map_err(|error| {
                        if vfsi_core::transport_kind(&(error)).is_some() {
                            OpError::unknown(error, None)
                        } else {
                            OpError::failed(error, None)
                        }
                    })
                }));
            }
        }
        Ok(out
            .into_iter()
            .map(|slot| {
                slot.unwrap_or_else(|| {
                    Err(OpError::unknown(
                        vfsi_core::internal::errors::invalid_reply(
                            "missing path resolution result",
                        ),
                        None,
                    ))
                })
            })
            .collect())
    }

    /// Resolve destination parents in one grouped phase, preserving invalid
    /// paths and lookup failures independently. Names and filehandles move into
    /// the mutation requests without additional copies.
    pub(super) fn resolve_link_parents(
        &mut self,
        paths: &[&Path],
    ) -> vfsi_core::EachResult<(NfsFh, Vec<u8>)> {
        use vfsi_core::OpError;
        let mut slots = (0..paths.len()).map(|_| None).collect::<Vec<_>>();
        let mut files = Vec::with_capacity(paths.len());
        let mut names = Vec::with_capacity(paths.len());
        let mut indices = Vec::with_capacity(paths.len());
        for (index, path) in paths.iter().enumerate() {
            let full = match self.server_entry_path(self.server_path(path)) {
                Ok(full) => full,
                Err(cause) => {
                    slots[index] = Some(Err(OpError::not_attempted(cause)));
                    continue;
                }
            };
            // Preserve the namespace-root rejection above. MKDIR supplies
            // normalized names, while link destinations keep their spelling.
            if vfsi_core::path::requires_directory(path) {
                slots[index] = Some(Err(OpError::not_attempted(
                    std::io::Error::from_raw_os_error(libc::ENOTDIR),
                )));
                continue;
            }
            match split_path_bytes(path_bytes(&full)) {
                Ok((parent, name)) => {
                    files.push(FileOperand::from_os_path(
                        &self.visible_path(&path_from_bytes(parent)),
                    ));
                    names.push(name.to_vec());
                    indices.push(index);
                }
                Err(_) => {
                    slots[index] = Some(Err(OpError::not_attempted(
                        std::io::Error::from_raw_os_error((ERR_NOENT) as i32),
                    )))
                }
            }
        }
        let refs: Vec<_> = files.iter().collect();
        let results = match self.resolve_files_nfs(&refs, true) {
            Ok(results) => results,
            Err(cause) => vfsi_core::internal::errors::fanout(cause, refs.len())
                .map(|cause| Err(OpError::not_attempted(cause)))
                .collect(),
        };
        for ((index, name), result) in indices.into_iter().zip(names).zip(results) {
            slots[index] = Some(result.and_then(|(fh, kind)| {
                if kind == nfs_ftype4_NF4DIR {
                    Ok((fh, name))
                } else {
                    Err(OpError::failed(
                        vfsi_core::internal::errors::from_status(vfsi_core::StatusCode::Nfs(
                            nfsstat4_NFS4ERR_NOTDIR,
                        )),
                        None,
                    ))
                }
            }));
        }
        Ok(slots
            .into_iter()
            .map(|slot| {
                slot.unwrap_or_else(|| {
                    Err(OpError::unknown(
                        vfsi_core::internal::errors::invalid_reply(
                            "missing destination-parent outcome",
                        ),
                        None,
                    ))
                })
            })
            .collect())
    }

    /// Fresh buffered-walk paths must not be redirected by a replaced ancestor
    /// or child. Raw NFS LOOKUP resolution never follows symlinks; READDIR also
    /// rejects a final symlink handle. Keep ordinary shallow POSIX resolution.
    pub(super) fn resolve_directory_path(
        &mut self,
        dir: &Path,
        symlinks: impl Into<vfsi_sync::backend::DirectorySymlinkPolicy>,
    ) -> IoResult<NfsFh> {
        use vfsi_sync::backend::DirectorySymlinkPolicy;
        let symlinks = symlinks.into();
        let path = self.server_path(dir);
        if symlinks != DirectorySymlinkPolicy::NoFollow {
            self.resolve_path(&path, symlinks == DirectorySymlinkPolicy::Follow)
        } else {
            self.nfs
                .resolve(&normalize_bytes(path_bytes(&path)))
                .map_err(vfsi_core::internal::errors::from_rpc)
        }
    }

    /// Determine whether the server reports a directory as case-insensitive.
    #[doc(hidden)]
    pub fn directory_ignores_case(&mut self, path: &Path) -> IoResult<bool> {
        let server_path = self.server_path(path);
        self.read_with_recovery(|client| {
            let fh = client.resolve_path(&server_path, true)?;
            let (bitmap, attrs) = client
                .nfs
                .getattr_with_bitmap(&fh, &[FATTR4_CASE_INSENSITIVE])
                .map_err(vfsi_core::internal::errors::from_rpc)?;
            decode_case_insensitive(&bitmap, &attrs)
        })
    }

    /// Probe a plain directory within the configured export and namespace.
    #[doc(hidden)]
    pub fn directory_is_empty(&mut self, path: &Path) -> IoResult<bool> {
        let normalized = normalize_bytes(path_bytes(&self.server_path(path)));
        self.read_with_recovery(|client| {
            client
                .nfs
                .directory_is_empty(&normalized)
                .map_err(vfsi_core::internal::errors::from_rpc)
        })
    }

    /// Resolve a root-relative path to a file handle, following symlinks in
    /// intermediate components (POSIX pathwalk) and, when `follow_final` is
    /// set, the final component too (for `stat`/`open` semantics).
    ///
    /// The fast path is a single deep-resolve compound; when the server
    /// reports `NFS4ERR_SYMLINK` mid-path, resolution falls back to a
    /// component-wise walk that follows each symlink with READLINK, splicing
    /// its target into the remaining path (hop-capped at 40).
    pub(super) fn resolve_path(&mut self, root_rel: &Path, follow_final: bool) -> IoResult<NfsFh> {
        self.resolve_path_inner(root_rel, follow_final, false)
            .map(|(fh, _)| fh)
    }

    /// Resolve a path like resolve_path, retaining the type observed on the
    /// final handle so callers following a symlink can validate its target.
    pub(super) fn resolve_path_and_type(
        &mut self,
        root_rel: &Path,
        follow_final: bool,
    ) -> IoResult<(NfsFh, u32)> {
        self.resolve_path_inner(root_rel, follow_final, true)
    }

    fn resolve_path_inner(
        &mut self,
        root_rel: &Path,
        follow_final: bool,
        need_type: bool,
    ) -> IoResult<(NfsFh, u32)> {
        let mut path = normalize_bytes(path_bytes(root_rel));
        let mut directory_only = false;
        let checked = |handle, kind, required: bool| {
            if required && kind != nfs_ftype4_NF4DIR {
                Err(std::io::Error::from_raw_os_error(libc::ENOTDIR))
            } else {
                Ok((handle, kind))
            }
        };
        let mut hops = 0usize;
        loop {
            if hops > 40 {
                return Err(std::io::Error::from_raw_os_error(libc::ELOOP));
            }
            let resolved = if follow_final || need_type {
                self.nfs.resolve_with_type(&path)
            } else {
                self.nfs.resolve(&path).map(|handle| (handle, 0))
            };
            match resolved {
                Ok((fh, ftype)) => {
                    if !follow_final || ftype != nfs_ftype4_NF4LNK {
                        return checked(fh, ftype, directory_only);
                    }
                    if self.reject_symlinks {
                        return Err(std::io::Error::from_raw_os_error(libc::ELOOP));
                    }
                    let target = self
                        .nfs
                        .readlink(&fh)
                        .map_err(vfsi_core::internal::errors::from_rpc)?;
                    directory_only |= directory_target(&target);
                    path = self.resolve_target(&path, &target);
                    hops += 1;
                }
                Err(e) if !self.reject_symlinks && e.status == nfsstat4_NFS4ERR_SYMLINK => {
                    // An intermediate component is a symlink: walk component
                    // by component, following each link we encounter.
                    let comps = components_bytes(&path);
                    if comps.is_empty() {
                        return Err(vfsi_core::internal::errors::from_rpc(e));
                    }
                    let mut cur_fh = self.nfs.root().clone();
                    let mut consumed: Vec<u8> = Vec::new();
                    let mut followed = false;
                    for (i, comp) in comps.iter().enumerate() {
                        let is_last = i + 1 == comps.len();
                        let (child, ftype) = self
                            .nfs
                            .lookup_getattr(&cur_fh, comp)
                            .map_err(vfsi_core::internal::errors::from_rpc)?;
                        let full_comp = join_path_bytes(&consumed, comp);
                        if ftype == nfs_ftype4_NF4LNK && (follow_final || !is_last) {
                            let target = self
                                .nfs
                                .readlink(&child)
                                .map_err(vfsi_core::internal::errors::from_rpc)?;
                            let mut rest = Vec::new();
                            for (j, r) in comps.iter().enumerate().skip(i + 1) {
                                if j > i + 1 {
                                    rest.push(b'/');
                                }
                                rest.extend_from_slice(r);
                            }
                            let base = self.resolve_target(&full_comp, &target);
                            path = if rest.is_empty() {
                                directory_only |= directory_target(&target);
                                base
                            } else {
                                join_path_bytes(&base, &rest)
                            };
                            followed = true;
                            break;
                        }
                        cur_fh = child;
                        if is_last {
                            return checked(cur_fh, ftype, directory_only);
                        }
                        consumed = full_comp;
                    }
                    if !followed {
                        return Err(vfsi_core::internal::errors::from_rpc(e));
                    }
                    hops += 1;
                }
                Err(e) => return Err(vfsi_core::internal::errors::from_rpc(e)),
            }
        }
    }

    pub(super) fn resolve_tcfile(&mut self, f: &FileOperand, follow: bool) -> IoResult<NfsFh> {
        match f {
            FileOperand::Object(handle) => self.object_fh(handle),
            FileOperand::Fd(fd) => self
                .open_files
                .get(fd)
                .map(|o| o.fh.clone())
                .ok_or_else(|| std::io::Error::from_raw_os_error((ERR_EBADF) as i32)),
            FileOperand::Path { .. } | FileOperand::Cwd | FileOperand::CwdPath(_) => {
                let path = self.server_vf_path(f)?;
                if follow {
                    self.resolve_follow(&path)
                } else {
                    self.resolve_path(&path, false)
                }
            }
            FileOperand::Saved => Err(std::io::Error::from_raw_os_error(
                (nfsstat4_NFS4ERR_INVAL) as i32,
            )),
            _ => Err(std::io::Error::from_raw_os_error(
                (nfsstat4_NFS4ERR_INVAL) as i32,
            )),
        }
    }

    /// Resolve a symlink target against the link's parent directory (POSIX
    /// semantics), returning a normalized root-relative path. Absolute
    /// targets resolve from the configured application namespace root.
    fn resolve_target(&self, link_path: &[u8], target: &[u8]) -> Vec<u8> {
        let namespace_root = path_bytes(&self.connection.root);
        let link_relative = link_path
            .strip_prefix(namespace_root)
            .map(|path| path.strip_prefix(b"/").unwrap_or(path))
            .unwrap_or(link_path);
        let relative = if target.first() == Some(&b'/') {
            normalize_bytes(&target[1..])
        } else {
            let mut combined = Vec::new();
            if let Some(idx) = link_relative.iter().rposition(|&b| b == b'/') {
                combined.extend_from_slice(&link_relative[..=idx]);
            };
            combined.extend_from_slice(target);
            normalize_bytes(&combined)
        };
        path_bytes(&self.connection.root.join(path_from_bytes(&relative))).to_vec()
    }

    pub(super) fn follow_target_path(&mut self, root_rel: &Path) -> IoResult<PathBuf> {
        let mut current = normalize_bytes(path_bytes(root_rel));
        let mut hops = 0usize;
        loop {
            let namespace_root = path_bytes(&self.connection.root);
            let visible = current
                .strip_prefix(namespace_root)
                .map(|path| path.strip_prefix(b"/").unwrap_or(path))
                .unwrap_or(&current);
            let mut abs = b"/".to_vec();
            abs.extend_from_slice(visible);
            let abs_path = path_from_bytes(&abs);
            let st = match self.lstat_impl(&abs_path) {
                Ok(s) => s,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(path_from_bytes(&current));
                }
                Err(e) => return Err(e),
            };
            if st.ftype != VfType::Symlink {
                return Ok(path_from_bytes(&current));
            }
            if self.reject_symlinks || hops >= 40 {
                return Err(std::io::Error::from_raw_os_error(libc::ELOOP));
            }
            let target = self.readlink_raw_impl(&abs_path)?;
            // OPEN and file COPY cannot use or create a directory-only target.
            if directory_target(&target) {
                return Err(std::io::Error::from_raw_os_error(libc::ENOTDIR));
            }
            current = self.resolve_target(&current, &target);
            hops += 1;
        }
    }

    pub(super) fn resolve_follow(&mut self, path: &Path) -> IoResult<NfsFh> {
        self.resolve_path(path, true)
    }

    // NOTDIR at the mutation itself may describe a real type mismatch.
    // Only repair a confirmed symlink parent. An inconclusive transport
    // failure must stop dispatch without changing the known failed slot.
    fn has_symlink_parent(&mut self, paths: &[&[u8]]) -> IoResult<bool> {
        for path in paths {
            if let Ok((parent, _)) = split_path_bytes(path) {
                match self.resolve_path_and_type(&path_from_bytes(parent), false) {
                    Ok((_, nfs_ftype4_NF4LNK)) => return Ok(true),
                    Err(error) if vfsi_core::transport_kind(&error).is_some() => return Err(error),
                    _ => {}
                }
            }
        }
        Ok(false)
    }

    /// Preserve merged rename completions and repair only a proven-unexecuted
    /// ancestor lookup before allowing later mutations to run.
    pub(super) fn vrename_nfs(
        &mut self,
        pairs: &[(FileOperand, FileOperand)],
    ) -> vfsi_core::EachResult<()> {
        self.rename_with_mode(pairs, vfsi_core::api::RenameMode::Replace)
    }

    pub(super) fn rename_with_mode(
        &mut self,
        pairs: &[(FileOperand, FileOperand)],
        mode: vfsi_core::api::RenameMode,
    ) -> vfsi_core::EachResult<()> {
        use vfsi_core::OpError;
        self.ensure_writable(pairs.len())?;
        let mut slots = (0..pairs.len()).map(|_| None).collect::<Vec<_>>();
        let mut prepared = Vec::with_capacity(pairs.len());
        let mut indices = Vec::with_capacity(pairs.len());
        for (index, (src, dst)) in pairs.iter().enumerate() {
            match self.rename_entry_paths(src, dst, mode).map(|(src, dst)| {
                crate::client::PathRenamePair {
                    src: path_bytes(&src).to_vec(),
                    dst: path_bytes(&dst).to_vec(),
                }
            }) {
                Ok(pair) => {
                    indices.push(index);
                    prepared.push(pair);
                }
                Err(cause) if vfsi_core::transport_kind(&cause).is_some() => {
                    return Ok(crate::client::finish_slots(slots, &[], cause));
                }
                Err(cause) => slots[index] = Some(Err(OpError::not_attempted(cause))),
            }
        }
        let mut start = 0;
        while start < prepared.len() {
            let (results, repair) =
                match self.nfs.rename_path_results(&prepared[start..], true, mode) {
                    Ok(result) => result,
                    Err(cause) => {
                        reject_pending_mutations(&mut slots, &indices[start..], cause);
                        break;
                    }
                };
            let completed = repair.map_or(prepared.len() - start, |point| point.input);
            let mut outcomes = results.into_iter();
            for (offset, result) in outcomes.by_ref().take(completed).enumerate() {
                slots[indices[start + offset]] = Some(result);
            }
            let Some(point) = repair else { break };
            let relative = point.input;
            let index = indices[start + relative];
            let failure = outcomes.next().expect("repair retains its failed input");
            // Some servers use NOTDIR for an incompatible named destination.
            // At RENAME, repair that status only after observing a symlink
            // parent. An ordinary failed rename must never be issued again.
            if matches!(
                point.failed_op,
                Some(nfs_opnum4_NFS4_OP_RENAME | nfs_opnum4_NFS4_OP_RENAME2)
            ) && failure.as_ref().err().is_some_and(|error| {
                vfsi_core::native_status(error.cause())
                    == Some(vfsi_core::StatusCode::Nfs(nfsstat4_NFS4ERR_NOTDIR))
            }) {
                let pair = &prepared[start + relative];
                let follows_parent = match self.has_symlink_parent(&[&pair.src, &pair.dst]) {
                    Ok(found) => found,
                    Err(cause) => {
                        slots[index] = Some(failure);
                        return Ok(crate::client::finish_slots(slots, &[], cause));
                    }
                };
                if !follows_parent {
                    slots[index] = Some(failure);
                    start += relative + 1;
                    continue;
                }
            }
            let mut repaired = match self.renamev_phased(&pairs[index..index + 1], mode) {
                Ok(mut results) if results.len() == 1 => results.pop().unwrap().map_err(|error| {
                    // A size rejection never submitted the logical input.
                    if point.failed_op.is_some()
                        && error.state() == vfsi_core::FailureState::NotAttempted
                    {
                        OpError::failed(error.into_cause(), None)
                    } else {
                        error
                    }
                }),
                Ok(_) => Err(OpError::unknown(
                    vfsi_core::internal::errors::invalid_reply("invalid rename repair count"),
                    None,
                )),
                Err(cause) if point.failed_op.is_none() => Err(OpError::not_attempted(cause)),
                Err(cause) => Err(OpError::failed(cause, None)),
            };
            start += relative + 1;
            let fatal = repaired
                .as_mut()
                .err()
                .filter(|error| {
                    error.state() == vfsi_core::FailureState::Unknown
                        || vfsi_core::transport_kind(error.cause()).is_some()
                })
                .map(vfsi_core::internal::errors::share_op_cause);
            slots[index] = Some(repaired);
            if let Some(cause) = fatal {
                // Later renames may depend on the repaired entry's name.
                for &pending in &indices[start..] {
                    slots[pending] = Some(Err(OpError::not_attempted(
                        vfsi_core::internal::errors::from_shared(&cause),
                    )));
                }
                break;
            }
        }
        Ok(slots
            .into_iter()
            .map(|slot| {
                slot.unwrap_or_else(|| {
                    Err(OpError::unknown(
                        vfsi_core::internal::errors::invalid_reply("missing rename outcome"),
                        None,
                    ))
                })
            })
            .collect())
    }

    /// Resolve each unique parent once, retaining preparation failures per input.
    pub(super) fn renamev_phased(
        &mut self,
        pairs: &[(FileOperand, FileOperand)],
        mode: vfsi_core::api::RenameMode,
    ) -> vfsi_core::EachResult<()> {
        use vfsi_core::OpError;
        let mut cache = std::collections::HashMap::<
            Box<[u8]>,
            Result<NfsFh, std::sync::Arc<std::io::Error>>,
        >::new();
        fn parent(
            fs: &mut NfsVecFs,
            cache: &mut std::collections::HashMap<
                Box<[u8]>,
                Result<NfsFh, std::sync::Arc<std::io::Error>>,
            >,
            path: &[u8],
        ) -> IoResult<NfsFh> {
            if let Some(result) = cache.get(path) {
                return result
                    .as_ref()
                    .cloned()
                    .map_err(vfsi_core::internal::errors::from_shared);
            }
            let result = fs
                .resolve_path_and_type(&path_from_bytes(path), true)
                .and_then(|(fh, kind)| {
                    if kind == nfs_ftype4_NF4DIR {
                        Ok(fh)
                    } else {
                        Err(vfsi_core::internal::errors::from_status(
                            vfsi_core::StatusCode::Nfs(nfsstat4_NFS4ERR_NOTDIR),
                        ))
                    }
                });
            let cached = result.map_err(vfsi_core::internal::errors::shared_source);
            let result = cached
                .as_ref()
                .cloned()
                .map_err(vfsi_core::internal::errors::from_shared);
            cache.insert(path.into(), cached);
            result
        }
        let mut slots = (0..pairs.len()).map(|_| None).collect::<Vec<_>>();
        let mut ops = Vec::with_capacity(pairs.len());
        let mut indices = Vec::with_capacity(pairs.len());
        for (index, (src, dst)) in pairs.iter().enumerate() {
            let prepared = (|| {
                let (source, destination) = self.rename_entry_paths(src, dst, mode)?;
                let (sdir, oldname) = split_path_bytes(path_bytes(&source))
                    .map_err(|_| std::io::Error::from_raw_os_error((ERR_NOENT) as i32))?;
                let (ddir, newname) = split_path_bytes(path_bytes(&destination))
                    .map_err(|_| std::io::Error::from_raw_os_error((ERR_NOENT) as i32))?;
                Ok(crate::client::RenameOp {
                    srcdir: parent(self, &mut cache, sdir)?,
                    oldname: oldname.to_vec(),
                    dstdir: parent(self, &mut cache, ddir)?,
                    newname: newname.to_vec(),
                })
            })();
            match prepared {
                Ok(op) => {
                    indices.push(index);
                    ops.push(op);
                }
                Err(cause) => slots[index] = Some(Err(OpError::not_attempted(cause))),
            }
        }
        Ok(super::vector_backend::ordered_outcomes(
            slots,
            indices,
            self.nfs.rename_many_with(&ops, mode),
            "missing phased rename outcome",
        ))
    }

    pub(super) fn vremove_nfs(&mut self, files: &[FileOperand]) -> vfsi_core::EachResult<()> {
        use vfsi_core::OpError;
        self.ensure_writable(files.len())?;
        let mut slots = (0..files.len()).map(|_| None).collect::<Vec<_>>();
        let mut paths = Vec::new();
        let mut indices = Vec::new();
        for (index, file) in files.iter().enumerate() {
            match self.removal_entry_path(file) {
                Ok(path) => {
                    paths.push(path_bytes(&path).to_vec());
                    indices.push(index);
                }
                Err(cause) if vfsi_core::transport_kind(&cause).is_some() => {
                    return Ok(crate::client::finish_slots(slots, &[], cause));
                }
                Err(cause) => slots[index] = Some(Err(OpError::not_attempted(cause))),
            }
        }
        let mut start = 0;
        while start < paths.len() {
            let (results, repair) = match self.nfs.remove_path_results(&paths[start..], true) {
                Ok(results) => results,
                Err(cause) => {
                    reject_pending_mutations(&mut slots, &indices[start..], cause);
                    break;
                }
            };
            let completed = repair.map_or(paths.len() - start, |point| point.input);
            let mut results = results.into_iter();
            for (offset, result) in results.by_ref().take(completed).enumerate() {
                slots[indices[start + offset]] = Some(result);
            }
            let Some(point) = repair else {
                break;
            };
            let index = indices[start + point.input];
            let failure = results.next().expect("repair retains failed REMOVE");
            let path = &paths[start + point.input];
            let repairable = point.failed_op != Some(nfs_opnum4_NFS4_OP_REMOVE)
                || failure.as_ref().err().is_some_and(|error| {
                    vfsi_core::native_status(error.cause())
                        == Some(vfsi_core::StatusCode::Nfs(nfsstat4_NFS4ERR_SYMLINK))
                })
                || match self.has_symlink_parent(&[path]) {
                    Ok(found) => found,
                    Err(cause) => {
                        slots[index] = Some(failure);
                        return Ok(crate::client::finish_slots(slots, &[], cause));
                    }
                };
            if !repairable {
                slots[index] = Some(failure);
                start += point.input + 1;
                continue;
            }
            // The merged driver stopped before mutation on a size or parent-type rejection.
            // Every later prepared input is untouched. Resolve those parents
            // together so a symlink ancestor does not degrade into singleton RPCs.
            // Do not reconsider inputs rejected before dispatch, even if a
            // concurrent replacement would now pass directory admission.
            let pending = &indices[start + point.input..];
            let admitted;
            let remaining = if pending.len() == files.len() - index {
                &files[index..]
            } else {
                admitted = pending
                    .iter()
                    .map(|&i| files[i].clone())
                    .collect::<Vec<_>>();
                &admitted[..]
            };
            let outcomes = self.removev_phased(remaining).unwrap_or_else(|cause| {
                vfsi_core::internal::errors::fanout(cause, remaining.len())
                    .map(|cause| Err(OpError::not_attempted(cause)))
                    .collect()
            });
            if outcomes.len() != remaining.len() {
                let cause =
                    vfsi_core::internal::errors::invalid_reply("invalid REMOVE repair count");
                {
                    let causes = vfsi_core::internal::errors::fanout(cause, pending.len());
                    for (&i, cause) in pending.iter().zip(causes) {
                        slots[i] = Some(Err(OpError::unknown(cause, None)));
                    }
                }
            } else {
                for (offset, result) in outcomes.into_iter().enumerate() {
                    slots[pending[offset]] = Some(if offset == 0 && point.failed_op.is_some() {
                        result.map_err(|error| {
                            if error.state() == vfsi_core::FailureState::NotAttempted {
                                OpError::failed(error.into_cause(), None)
                            } else {
                                error
                            }
                        })
                    } else {
                        result
                    });
                }
            }
            break;
        }
        Ok(slots
            .into_iter()
            .map(|slot| slot.expect("all NFS removal inputs assigned"))
            .collect())
    }

    /// Batch adjacent siblings without moving a parent ahead of its children.
    pub(super) fn removev_phased(&mut self, files: &[FileOperand]) -> vfsi_core::EachResult<()> {
        use vfsi_core::OpError;
        let mut prepared = Vec::with_capacity(files.len());
        let mut slots = (0..files.len()).map(|_| None).collect::<Vec<_>>();
        for (index, file) in files.iter().enumerate() {
            let request = self.removal_entry_path(file).and_then(|path| {
                let (parent, name) = split_path_bytes(path_bytes(&path))
                    .map_err(|_| std::io::Error::from_raw_os_error((ERR_NOENT) as i32))?;
                Ok((Box::<[u8]>::from(parent), name.to_vec()))
            });
            match request {
                Ok((parent, name)) => prepared.push((index, parent, name)),
                Err(cause) if vfsi_core::transport_kind(&cause).is_some() => {
                    return Ok(crate::client::finish_slots(slots, &[], cause));
                }
                Err(cause) => slots[index] = Some(Err(OpError::not_attempted(cause))),
            }
        }
        for entries in prepared.chunk_by(|a, b| a.1 == b.1) {
            let parent = &entries[0].1;
            let parent = match self
                .resolve_path_and_type(&path_from_bytes(parent), true)
                .and_then(|(handle, kind)| {
                    if kind == nfs_ftype4_NF4DIR {
                        Ok(handle)
                    } else {
                        Err(vfsi_core::internal::errors::from_status(
                            vfsi_core::StatusCode::Nfs(nfsstat4_NFS4ERR_NOTDIR),
                        ))
                    }
                }) {
                Ok(parent) => parent,
                Err(cause) if vfsi_core::transport_kind(&cause).is_some() => {
                    return Ok(crate::client::finish_slots(slots, &[], cause));
                }
                Err(cause) => {
                    {
                        let causes = vfsi_core::internal::errors::fanout(cause, entries.len());
                        for ((index, _, _), cause) in entries.iter().zip(causes) {
                            slots[*index] = Some(Err(OpError::not_attempted(cause)));
                        }
                    }
                    continue;
                }
            };
            let names: Vec<_> = entries.iter().map(|(_, _, name)| name.clone()).collect();
            let results = self
                .nfs
                .remove_many(&parent, &names)
                .unwrap_or_else(|cause| {
                    vfsi_core::internal::errors::fanout(cause, names.len())
                        .map(|cause| Err(OpError::not_attempted(cause)))
                        .collect()
                });
            let mut fatal = None;
            for ((index, _, _), mut result) in entries.iter().zip(results) {
                if fatal.is_none()
                    && let Err(error) = &mut result
                    && (error.state() == vfsi_core::FailureState::Unknown
                        || vfsi_core::transport_kind(error.cause()).is_some())
                {
                    fatal = Some(vfsi_core::internal::errors::share_op_cause(error));
                }
                slots[*index] = Some(result);
            }
            if let Some(cause) = fatal {
                return Ok(crate::client::finish_slots(
                    slots,
                    &[],
                    vfsi_core::internal::errors::from_shared(&cause),
                ));
            }
        }
        Ok(slots
            .into_iter()
            .map(|slot| slot.expect("all phased removal inputs assigned"))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn case_insensitive_requires_the_requested_boolean_attribute() {
        let mut bitmap = bitmap4 {
            bitmap4_len: 0,
            map: [0; 3],
        };
        assert_eq!(
            decode_case_insensitive(&bitmap, &[]).unwrap_err().kind(),
            std::io::ErrorKind::Unsupported
        );
        assert!(decode_case_insensitive(&bitmap, &[0, 0, 0, 1]).is_err());
        bitmap.bitmap4_len = 2; // A trailing zero word is valid.
        bitmap.map[0] = 1 << FATTR4_CASE_INSENSITIVE;
        assert!(decode_case_insensitive(&bitmap, &[0, 0, 0, 1]).unwrap());
        assert!(!decode_case_insensitive(&bitmap, &[0, 0, 0, 0]).unwrap());
        assert!(decode_case_insensitive(&bitmap, &[]).is_err());
        assert!(decode_case_insensitive(&bitmap, &[0, 0, 0, 2]).is_err());
        bitmap.map[0] = 1 << FATTR4_TYPE;
        assert!(decode_case_insensitive(&bitmap, &[0, 0, 0, 1]).is_err());
    }

    #[test]
    fn following_lookup_symlink_returns_the_resolved_target_type() {
        let result = resolve_lookup_result(("link", nfs_ftype4_NF4LNK), true, || {
            Ok(("target", nfs_ftype4_NF4DIR))
        })
        .unwrap();

        assert_eq!(result, ("target", nfs_ftype4_NF4DIR));
    }

    #[test]
    fn lookup_without_following_keeps_the_link_and_skips_resolution() {
        let result = resolve_lookup_result(("link", nfs_ftype4_NF4LNK), false, || {
            panic!("nofollow must not resolve the target")
        })
        .unwrap();

        assert_eq!(result, ("link", nfs_ftype4_NF4LNK));
    }

    #[test]
    fn following_non_symlink_does_not_resolve_again() {
        let result = resolve_lookup_result(("directory", nfs_ftype4_NF4DIR), true, || {
            panic!("non-symlinks are already resolved")
        })
        .unwrap();

        assert_eq!(result, ("directory", nfs_ftype4_NF4DIR));
    }
}
