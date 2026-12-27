//! Single-use sources for the tree planner and incremental writer.
use super::*;
use crate::api::{CopyOptions, FailureState, IoProgress, OpResult};
use crate::internal::errors::invalid_reply;

// Compare namespace-relative names too: rooted clients can interpret "/x" and
// "x" identically. Backend-specific aliases still require stable caller inputs.
pub(super) fn key(path: &Path) -> PathBuf {
    let mut key = PathBuf::new();
    for part in path.components() {
        match part {
            Component::Normal(name) => key.push(name),
            Component::ParentDir => {
                key.pop();
            }
            _ => {}
        }
    }
    #[cfg(windows)]
    if let Some(text) = key.to_str() {
        return PathBuf::from(text.to_lowercase());
    }
    key
}

fn validate_source(source: &Path) -> IoResult<()> {
    if source.file_name().is_none()
        || source.as_os_str().as_encoded_bytes().contains(&0)
        || source.components().any(|c| c == Component::ParentDir)
        || crate::path::requires_directory(source)
    {
        return Err(invalid());
    }
    Ok(())
}

fn regular_len(attrs: crate::Attrs) -> IoResult<u64> {
    if !attrs.is_file() {
        return Err(IoError::new(
            ErrorKind::InvalidInput,
            "tree source must be a regular file",
        ));
    }
    attrs
        .len()
        .ok_or_else(|| invalid_reply("tree source has no size"))
}

// Check source metadata before setup, especially before destructive Replace.
// Only use relative output keys here to avoid duplicating large root prefixes.
pub(super) fn preflight(
    fs: &(impl Vfsi + ?Sized),
    root: &Path,
    entries: &[TreeEntry<'_>],
    results: &mut [OpResult<()>],
    budget: &mut TreeOptions,
) -> Result<HashSet<usize>, (usize, IoError)> {
    let mut skipped = HashSet::new();
    if !entries.iter().any(|e| matches!(e.kind, Kind::Copy(_))) {
        return Ok(skipped);
    }
    // Skip existing targets before querying or budgeting copy sources.
    if budget.mode == TreeBuildMode::MergeSkip {
        let indices = entries
            .iter()
            .enumerate()
            .filter_map(|(i, e)| {
                (results[i].is_ok() && matches!(e.kind, Kind::Copy(_))).then_some(i)
            })
            .collect::<Vec<_>>();
        for batch in indices.chunks(budget.batch) {
            let paths = batch
                .iter()
                .map(|&i| root.join(&entries[i].path))
                .collect::<Vec<_>>();
            for (&i, result) in batch.iter().zip(overwrite_checks(fs, &paths)) {
                match result {
                    Ok(true) => {
                        skipped.insert(i);
                    }
                    Ok(false) => (),
                    Err(e) => results[i] = Err(OpError::not_attempted(e)),
                }
            }
        }
    }
    let root = key(root);
    let destinations = entries
        .iter()
        .zip(results.iter())
        .filter(|(_, r)| r.is_ok())
        .map(|(e, _)| key(&e.path))
        .collect::<HashSet<_>>();
    let mut sources = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        let Kind::Copy(source) = &entry.kind else {
            continue;
        };
        if results[i].is_err() || skipped.contains(&i) {
            continue;
        }
        let name = key(source);
        let conflict = name.strip_prefix(&root).is_ok_and(|relative| {
            budget.mode == TreeBuildMode::Replace
                || relative.as_os_str().is_empty()
                || destinations.contains(relative)
        });
        if conflict
            && matches!(
                budget.mode,
                TreeBuildMode::Replace
                    | TreeBuildMode::MergeReplace
                    | TreeBuildMode::MergeOverwrite
            )
        {
            return Err((
                i,
                IoError::new(
                    ErrorKind::InvalidInput,
                    "tree source overlaps a destructive destination",
                ),
            ));
        }
        if conflict || validate_source(source).is_err() {
            results[i] = Err(OpError::not_attempted(invalid()));
        } else {
            sources.push((i, source));
        }
    }
    let options = crate::api::AttrsOptions::nofollow(crate::api::Attributes::stat());
    for batch in sources.chunks(budget.batch) {
        let paths = batch.iter().map(|&(_, p)| p).collect::<Vec<_>>();
        let replies = ownership_slots(fs.vattrs_each(&paths, options), paths.len());
        for (&(i, _), reply) in batch.iter().zip(replies) {
            match reply.map_err(OpError::into_cause).and_then(regular_len) {
                Ok(len) => {
                    budget.bytes = budget.bytes.checked_sub(len).ok_or_else(|| (i, limit()))?
                }
                Err(e) if matches!(budget.mode, TreeBuildMode::Replace | TreeBuildMode::Atomic) => {
                    return Err((i, e));
                }
                Err(e) => results[i] = Err(OpError::not_attempted(e)),
            }
        }
    }
    Ok(skipped)
}

fn one<T>(result: EachResult<T>) -> OpResult<T> {
    ownership_slots(result, 1).pop().unwrap()
}

pub(super) fn stream(
    fs: &(impl Vfsi + ?Sized),
    target: &PathBuf,
    reader: &mut dyn Read,
    attrs: Option<SetAttrs>,
    budget: &mut TreeOptions,
    buffer: &mut Vec<u8>,
) -> OpResult<()> {
    let Some((stage, file)) = Stage::open(fs, target.to_owned(), budget.mode, attrs.is_some())?
    else {
        return Ok(());
    };
    // Readers can unwind. Keep the same close-on-drop guard as producers.
    let mut guard = Sink {
        fs,
        file: Some(file),
        available: *budget,
        offset: 0,
        failed: false,
    };
    let file = guard.file.as_ref().unwrap();
    buffer.resize(64 * 1024, 0);
    let mut offset = 0u64;
    let progress = |n| {
        usize::try_from(n)
            .ok()
            .map(|bytes_written| IoProgress::Write { bytes_written })
    };
    let mut result = loop {
        // Probe just one byte past the limit to distinguish exact EOF from overflow.
        let cap = budget.bytes.saturating_add(1).min(buffer.len() as u64) as usize;
        let n = match reader.read(&mut buffer[..cap]) {
            Ok(0) => break Ok(()),
            Ok(n) if n > cap => {
                break Err(OpError::failed(
                    invalid_reply("oversized reader result"),
                    progress(offset),
                ));
            }
            Ok(n) if n as u64 > budget.bytes => {
                break Err(OpError::failed(limit(), progress(offset)));
            }
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => break Err(OpError::failed(e, progress(offset))),
        };
        let ops = [WriteOp::at(file, offset, &buffer[..n])];
        let options = WriteOptions::new().with_write_all(true);
        match one(fs.vwrite_ops_each(ops.as_slice(), options)) {
            Ok(output) => {
                if let Err(e) = super::super::writes::validate_write(&ops[0], output, options, true)
                {
                    budget.bytes -= n as u64;
                    break Err(OpError::unknown(e, progress(offset)));
                }
                offset += n as u64;
                budget.bytes -= n as u64;
            }
            Err(e) => {
                if !e.valid_write_progress(n) {
                    budget.bytes -= n as u64;
                    break Err(OpError::unknown(
                        invalid_reply("invalid reader write progress"),
                        progress(offset),
                    ));
                }
                let written = match e.progress() {
                    Some(IoProgress::Write { bytes_written }) => *bytes_written as u64,
                    _ => 0,
                };
                offset += written;
                if e.state() == FailureState::Unknown {
                    budget.bytes -= n as u64;
                    break Err(OpError::unknown(e.into_cause(), progress(offset)));
                }
                budget.bytes -= written;
                break Err(OpError::failed(e.into_cause(), progress(offset)));
            }
        }
    };
    let mut file = guard.file.take().unwrap();
    let close = one(fs.vclose_each(std::slice::from_mut(&mut file)));
    super::super::writes::finish_write(&mut result, close, progress(offset));
    if let Some(attrs) = attrs {
        finish::attributes(
            fs,
            std::iter::once((0, stage.path.as_path(), attrs)),
            std::slice::from_mut(&mut result),
        );
    }
    result?;
    stage.publish()
}

pub(super) struct CopyEntry {
    pub attrs: Option<Box<SetAttrs>>,
    pub i: usize,
    pub source: PathBuf,
    pub path: PathBuf,
}

// Only MergeOverwrite may send an existing user file directly to COPY.
// Staged modes reserve private siblings and publish successful copies only.
pub(super) fn copy_batch(
    fs: &(impl Vfsi + ?Sized),
    root: &Path,
    batch: &[CopyEntry],
    mode: TreeBuildMode,
    results: &mut [OpResult<()>],
) {
    let targets = batch.iter().map(|t| root.join(&t.path)).collect::<Vec<_>>();
    let direct = !mode.stages_files();
    let mut ready = Vec::new();
    let mut candidates = Vec::new();
    if !mode.is_merge() || mode == TreeBuildMode::MergeSkip {
        // Direct writes reserve the final name with CREATE_NEW. MergeSkip
        // checked targets before preflight and still publishes exclusively.
        candidates.extend(0..batch.len());
    } else {
        for (j, check) in overwrite_checks(fs, &targets).enumerate() {
            match check {
                Ok(true) if mode == TreeBuildMode::MergeOverwrite => ready.push(j),
                Ok(true) if mode != TreeBuildMode::MergeReplace => {
                    results[batch[j].i] =
                        Err(OpError::not_attempted(ErrorKind::AlreadyExists.into()))
                }
                Ok(_) => candidates.push(j),
                Err(e) => results[batch[j].i] = Err(OpError::not_attempted(e)),
            }
        }
    }
    if candidates.is_empty() && ready.is_empty() {
        return;
    }
    let staging;
    let temps = if direct {
        &targets
    } else {
        let prefix = crate::api::replace::temp_prefix();
        staging = targets
            .iter()
            .enumerate()
            .map(|(i, p)| p.with_file_name(format!("{prefix}-{i:x}")))
            .collect::<Vec<_>>();
        &staging
    };
    let publish = copy_admitted(fs, batch, temps, direct, (ready, candidates), results);
    if direct {
        return;
    }
    let mut cleanup = Vec::new();
    if !publish.is_empty() {
        let pairs = publish
            .iter()
            .map(|&j| (&temps[j], &targets[j]))
            .collect::<Vec<_>>();
        let outcomes = publication::publish_files(fs, &pairs, mode.file_rename());
        for (j, r) in publish.into_iter().zip(outcomes) {
            if r.as_ref()
                .is_err_and(|e| e.state() != FailureState::Unknown)
            {
                cleanup.push(&temps[j]);
            }
            results[batch[j].i] = if mode == TreeBuildMode::MergeSkip {
                publication::skip_collision(fs, &targets[j], r)
            } else {
                r
            };
        }
    }
    if !cleanup.is_empty() {
        let _ = fs.vremove_each(&cleanup, crate::api::RemoveMode::File);
    }
}

// Both tree plans and deferred publication reserve siblings exclusively.
// Keep ownership and unknown-effect handling in one place.
fn copy_admitted(
    fs: &(impl Vfsi + ?Sized),
    batch: &[CopyEntry],
    temps: &[PathBuf],
    direct: bool,
    (mut ready, mut candidates): (Vec<usize>, Vec<usize>),
    results: &mut [OpResult<()>],
) -> Vec<usize> {
    // A backend that opens new files as part of COPY can keep those
    // handles through data transfer. Staged publications retain explicit
    // reservations so cleanup only unlinks names we know we own.
    let exclusive = direct
        && !candidates.is_empty()
        && fs
            .capabilities()
            .is_ok_and(|c| c.contains(crate::Capabilities::EXCLUSIVE_COPY));
    // Existing overwrite targets precede newly reserved paths in ready.
    let existing = ready.len();
    let mut cleanup = Vec::new();
    if !exclusive && !candidates.is_empty() {
        let opts = OpenOptions::new()
            .with_write(true)
            .with_create_new(true)
            .with_mode(0o600);
        let paths = candidates.iter().map(|&j| &temps[j]).collect::<Vec<_>>();
        let opened = ownership_slots(fs.vopen_each_with(&paths, opts), paths.len());
        let mut handles = Vec::new();
        let mut owned = Vec::new();
        for (j, r) in candidates.drain(..).zip(opened) {
            match r {
                Ok(f) => {
                    handles.push(f);
                    owned.push(j);
                }
                Err(e) => results[batch[j].i] = Err(e),
            }
        }
        if !handles.is_empty() {
            let closes = ownership_slots(fs.vclose_each(&mut handles), handles.len());
            drop(handles);
            for (j, r) in owned.into_iter().zip(closes) {
                match r {
                    Ok(()) => ready.push(j),
                    Err(e) => {
                        cleanup.push(&temps[j]);
                        results[batch[j].i] = Err(finish::after_creation(e));
                    }
                }
            }
        }
    }
    let mut publish = Vec::new();
    for (indices, create) in [(ready, false), (candidates, true)] {
        if indices.is_empty() {
            continue;
        }
        let pairs = indices
            .iter()
            .map(|&j| (&batch[j].source, &temps[j]))
            .collect::<Vec<_>>();
        let copied = ownership_slots(
            fs.vcopy_each(&pairs, CopyOptions::for_tree(create)),
            pairs.len(),
        );
        for (position, (j, r)) in indices.into_iter().zip(copied).enumerate() {
            match r {
                Ok(()) => publish.push(j),
                Err(e) => {
                    if !direct && e.state() != FailureState::Unknown {
                        cleanup.push(&temps[j]);
                    }
                    results[batch[j].i] = Err(if !create && position >= existing {
                        finish::after_creation(e)
                    } else {
                        e
                    });
                }
            }
        }
    }
    finish::attributes(
        fs,
        publish.iter().filter_map(|&j| {
            batch[j]
                .attrs
                .as_deref()
                .map(|a| (batch[j].i, temps[j].as_path(), *a))
        }),
        results,
    );
    if direct {
        return publish;
    }
    publish.retain(|&j| {
        if let Err(error) = &results[batch[j].i] {
            if error.state() != FailureState::Unknown {
                cleanup.push(&temps[j]);
            }
            return false;
        }
        true
    });
    if !cleanup.is_empty() {
        let _ = fs.vremove_each(&cleanup, crate::api::RemoveMode::File);
    }
    publish
}

/// A complete regular file staged under an exclusively acquired sibling name.
///
/// Use [Self::publish] to install it once. Dropping an unpublished copy tries
/// to remove the temporary file. Use [Self::discard] to observe cleanup errors.
#[must_use = "publish this copy or discard it"]
pub struct StagedCopy<F: Vfsi> {
    fs: std::sync::Arc<F>,
    destination: PathBuf,
    temp: Option<PathBuf>,
}

impl<F: Vfsi> StagedCopy<F> {
    /// Final name in this client's namespace.
    pub fn destination(&self) -> &Path {
        &self.destination
    }

    /// Install the file without replacing an existing name. If the backend
    /// lacks no-replace rename, use exclusive hard-link publication when
    /// supported. A failed cleanup after successful linking leaves both names.
    pub fn publish(self) -> OpResult<()> {
        Self::publish_all(vec![self]).pop().unwrap()
    }

    /// Publish completed copies in bounded groups, preserving outcome order.
    ///
    /// Copies from the same staging call can share a vector rename or
    /// link/remove. Separate staging calls are never combined, even when
    /// interleaved. A collision leaves the winning name intact. This operation
    /// is not atomic across destinations. Inspect every outcome before retrying.
    pub fn publish_all(mut copies: Vec<Self>) -> Vec<OpResult<()>> {
        let mut results = Vec::with_capacity(copies.len());
        for group in copies.chunk_by_mut(|a, b| std::sync::Arc::ptr_eq(&a.fs, &b.fs)) {
            for batch in group.chunks_mut(BATCH_SIZE) {
                // Disarm before submission. Ambiguous publication or a backend
                // panic can leave the name available for another creator.
                let temps: Vec<_> = batch.iter_mut().map(|c| c.temp.take().unwrap()).collect();
                let pairs = temps
                    .iter()
                    .zip(batch.iter().map(|c| &c.destination))
                    .collect::<Vec<_>>();
                let outcomes = publication::publish_files(
                    batch[0].fs.as_ref(),
                    &pairs,
                    crate::api::RenameMode::NoReplace,
                );
                for ((copy, temp), result) in batch.iter_mut().zip(temps).zip(outcomes) {
                    copy.retain_for_cleanup(temp, &result);
                    results.push(result);
                }
            }
        }
        results
    }

    /// Publish using a custom operation, for example through a kernel mount
    /// to keep its metadata cache coherent. The operation receives the
    /// temporary and final paths in the client's namespace. On success it
    /// must consume the temporary name. Return an unknown failure if that
    /// name may have been removed. A definite failure permits cleanup.
    pub fn publish_with(
        mut self,
        install: impl FnOnce(&Path, &Path) -> OpResult<()>,
    ) -> OpResult<()> {
        // Disarm before invoking the installer. On an ambiguous result or panic
        // another file might already occupy the old staging name.
        let temp = self.temp.take().unwrap();
        let result = install(&temp, &self.destination);
        self.retain_for_cleanup(temp, &result);
        result
    }

    fn retain_for_cleanup(&mut self, temp: PathBuf, result: &OpResult<()>) {
        if result
            .as_ref()
            .is_err_and(|e| e.state() != FailureState::Unknown && e.progress().is_none())
        {
            self.temp = Some(temp);
        }
    }

    /// Remove this copy without publishing. Cleanup is attempted only once.
    pub fn discard(mut self) -> IoResult<()> {
        self.fs.remove_file(self.temp.take().unwrap())
    }
}

impl<F: Vfsi> Drop for StagedCopy<F> {
    fn drop(&mut self) {
        if let Some(temp) = self.temp.take() {
            let _ = self.fs.remove_file(temp);
        }
    }
}

pub(in crate::api::extensions) fn stage_copies<F: Vfsi + Clone>(
    fs: &F,
    pairs: &[(impl AsRef<Path>, impl AsRef<Path>)],
) -> EachResult<StagedCopy<F>> {
    if pairs.is_empty() {
        return Ok(Vec::new());
    }
    let mut targets = HashSet::new();
    for (source, target) in pairs {
        validate_source(source.as_ref())?;
        validate_source(target.as_ref())?;
        if !targets.insert(key(target.as_ref())) {
            return Err(invalid());
        }
    }
    if pairs
        .iter()
        .any(|(src, _)| targets.contains(&key(src.as_ref())))
    {
        return Err(invalid());
    }
    let prefix = crate::api::replace::temp_prefix();
    let temps = pairs
        .iter()
        .enumerate()
        .map(|(i, (_, target))| target.as_ref().with_file_name(format!("{prefix}-{i:x}")))
        .collect::<Vec<_>>();
    if temps.iter().any(|temp| targets.contains(&key(temp))) {
        return Err(ErrorKind::AlreadyExists.into());
    }
    let fs = std::sync::Arc::new(fs.clone());
    let mut output = Vec::with_capacity(pairs.len());
    for (batch, temps) in pairs.chunks(BATCH_SIZE).zip(temps.chunks(BATCH_SIZE)) {
        let entries = batch
            .iter()
            .enumerate()
            .map(|(i, (source, target))| CopyEntry {
                i,
                source: source.as_ref().to_owned(),
                path: target.as_ref().to_owned(),
                attrs: None,
            })
            .collect::<Vec<_>>();
        let mut results = (0..batch.len()).map(|_| Ok(())).collect::<Vec<_>>();
        copy_admitted(
            fs.as_ref(),
            &entries,
            temps,
            false,
            (Vec::new(), (0..entries.len()).collect()),
            &mut results,
        );
        output.extend(entries.into_iter().zip(temps).zip(results).map(
            |((entry, temp), result)| {
                result.map(|()| StagedCopy {
                    fs: fs.clone(),
                    destination: entry.path,
                    temp: Some(temp.clone()),
                })
            },
        ));
    }
    Ok(output)
}
