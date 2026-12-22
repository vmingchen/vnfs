use super::extensions::Scratch;
use super::{
    FailureState, IndexedError, OpenFlags, OpenOp, Permissions, RemoveOptions, RenameMode,
    SyncMode, Vfsi, VfsiExt,
};
use std::collections::HashSet;
use std::hash::{BuildHasher, RandomState};
use std::io::{Error, ErrorKind};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

/// Creation, synchronization and publication policy for [`ScalarExt::replace_with`](crate::ScalarExt::replace_with).
///
/// By default the new file requests mode `0o600`, skips explicit sync and
/// replaces an existing destination. The old file's metadata is not copied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub struct ReplaceOptions {
    permissions: Permissions,
    sync: Option<SyncMode>,
    overwrite: bool,
}

impl Default for ReplaceOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl ReplaceOptions {
    /// Use private creation permissions and ordinary rename semantics.
    pub fn new() -> Self {
        Self {
            permissions: Permissions::from_mode(0o600),
            sync: None,
            overwrite: true,
        }
    }

    /// Request these permissions at creation, subject to the backend's umask.
    pub fn with_permissions(mut self, permissions: Permissions) -> Self {
        self.permissions = permissions;
        self
    }

    /// Requested permissions for the new file.
    pub fn permissions(self) -> Permissions {
        self.permissions
    }

    /// Sync the new file before closing and renaming it. This does not sync
    /// the parent directory or guarantee the rename survives a crash.
    pub fn with_sync(mut self, mode: SyncMode) -> Self {
        self.sync = Some(mode);
        self
    }

    /// Explicit sync requested before publication, if any.
    pub fn sync(self) -> Option<SyncMode> {
        self.sync
    }

    /// Pass `false` to require an atomic [`RenameMode::NoReplace`] rename.
    /// Backends without this capability can return [`ErrorKind::Unsupported`].
    pub fn with_overwrite(mut self, overwrite: bool) -> Self {
        self.overwrite = overwrite;
        self
    }

    /// Whether an existing destination may be replaced.
    pub fn overwrite(self) -> bool {
        self.overwrite
    }
}

// The counter distinguishes simultaneous calls under a coarse clock. The
// random salt helps across hosts sharing a PID and filesystem. CREATE_NEW
// is the actual ownership check, even if names collide.
pub(super) fn temp_prefix() -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    #[cfg(not(target_os = "wasi"))]
    let pid = std::process::id();
    #[cfg(target_os = "wasi")]
    let pid = 0u32; // WASI has no process IDs.
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    let salt = RandomState::new().hash_one((stamp, pid, seq));
    format!(".vnfs-{stamp:x}-{pid}-{seq:x}-{salt:x}")
}

fn cleanup(fs: &(impl Vfsi + ?Sized), paths: &[&Path]) {
    if !paths.is_empty() {
        let _ = fs.vremove_each(paths, RemoveOptions::new());
    }
}

pub(super) fn replace_files<F: Vfsi + ?Sized, P: AsRef<Path>, B: AsRef<[u8]>>(
    fs: &F,
    entries: &[(P, B)],
    options: ReplaceOptions,
) -> crate::VResult<()> {
    if entries.is_empty() {
        return Ok(());
    }
    let mut seen = HashSet::new();
    if entries.len() > 1 {
        seen.reserve(entries.len());
    }
    let mut destinations = Vec::with_capacity(entries.len());
    for (i, (path, _)) in entries.iter().enumerate() {
        let path = path.as_ref();
        // with_file_name would silently discard a trailing slash or "/.".
        let bytes = path.as_os_str().as_encoded_bytes();
        if path.file_name().is_none()
            || bytes.ends_with(b"/")
            || bytes.ends_with(b"/.")
            || bytes.contains(&0)
            || (entries.len() > 1 && !seen.insert(path))
        {
            return Err(IndexedError::at(i, Error::from(ErrorKind::InvalidInput))
                .with_context("replace", path));
        }
        destinations.push(path);
    }
    let prefix = temp_prefix();
    let names = Scratch::new(destinations.len(), |i| {
        destinations[i].with_file_name(format!("{prefix}-{i:x}"))
    });
    let temps = names.as_slice();
    if let Some(i) = temps.iter().position(|path| {
        if let [destination] = destinations.as_slice() {
            path == destination
        } else {
            seen.contains(path.as_path())
        }
    }) {
        return Err(IndexedError::at(i, Error::from(ErrorKind::AlreadyExists))
            .with_context("replace", destinations[i]));
    }
    drop(seen);
    let requests = Scratch::new(temps.len(), |i| {
        OpenOp::for_positioned_io(&temps[i], OpenFlags::WRITE | OpenFlags::CREATE_NEW)
            .mode(options.permissions.mode())
    });
    let opened = fs
        .vopen_ops_each(requests.as_slice())
        .map_err(IndexedError::unattributed)?;
    drop(requests);
    if opened.len() != entries.len() {
        // A malformed reply cannot establish which names we own.
        let _ = fs.vclose(opened.into_iter().flatten().collect::<Vec<_>>());
        return Err(IndexedError::unattributed(
            crate::internal::errors::invalid_reply("invalid replacement open count"),
        ));
    }
    let mut files = Vec::with_capacity(entries.len());
    let mut owned = Vec::with_capacity(entries.len());
    let mut first = None;
    for (i, outcome) in opened.into_iter().enumerate() {
        match outcome {
            Ok(file) => {
                files.push(file);
                owned.push(temps[i].as_path());
            }
            Err(error) if first.is_none() => first = Some(IndexedError::at(i, error.into_cause())),
            Err(_) => {}
        }
    }
    let context = |error: IndexedError| match error.index() {
        Some(i) => error.with_context("replace", destinations[i]),
        None => error,
    };
    let prepared = match first {
        Some(error) => Err(error),
        None => {
            super::extensions::write_open_files(fs, &files, entries).and_then(|()| {
                match options.sync {
                    Some(mode) => fs.vfsync(&files.iter().collect::<Vec<_>>(), mode),
                    None => Ok(()),
                }
            })
        }
    };
    // Always close before publishing or attempting cleanup.
    let closed = fs.vclose(files);
    if let Err(error) = prepared.and(closed) {
        cleanup(fs, &owned);
        return Err(context(error));
    }
    let storage = Scratch::new(owned.len(), |i| (owned[i], destinations[i]));
    let pairs = storage.as_slice();
    let mode = if options.overwrite {
        RenameMode::Replace
    } else {
        RenameMode::NoReplace
    };
    let results = fs.vrename_each(pairs, mode);
    match &results {
        Err(_) => cleanup(fs, &owned), // rejected before dispatch
        Ok(outcomes) if outcomes.len() == pairs.len() => {
            // Never unlink a successfully moved or ambiguously owned name.
            let failed: Vec<_> = outcomes
                .iter()
                .zip(&owned)
                .filter_map(|(result, path)| {
                    result
                        .as_ref()
                        .err()
                        .filter(|e| e.state() != FailureState::Unknown)
                        .map(|_| *path)
                })
                .collect();
            cleanup(fs, &failed);
        }
        _ => {}
    }
    crate::internal::collect_unit(results, pairs.len()).map_err(context)
}
