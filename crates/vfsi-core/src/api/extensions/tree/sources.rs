//! Single-use sources for the tree planner and incremental writer.
use super::*;
use crate::api::{CopyOptions, FailureState, IoProgress, OpResult, RenameMode};
use crate::internal::{errors::invalid_reply, vec_result_slots};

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
        return Err(Error::new(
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
) -> Result<(), (usize, Error)> {
    if !entries.iter().any(|e| e.kind.source().is_some()) {
        return Ok(());
    }
    let root = key(root);
    let destinations = entries
        .iter()
        .zip(results.iter())
        .filter(|(_, r)| r.is_ok())
        .map(|(e, _)| key(&e.path))
        .collect::<HashSet<_>>();
    let mut moved = HashSet::new();
    let mut sources = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        let Some(source) = entry.kind.source() else {
            continue;
        };
        if results[i].is_err() {
            continue;
        }
        let name = key(source);
        let conflict = name.strip_prefix(&root).is_ok_and(|relative| {
            budget.mode == TreeCreateMode::Replace
                || relative.as_os_str().is_empty()
                || destinations.contains(relative)
        });
        if conflict
            && matches!(
                budget.mode,
                TreeCreateMode::Replace | TreeCreateMode::MergeOverwrite
            )
        {
            return Err((
                i,
                Error::new(
                    ErrorKind::InvalidInput,
                    "tree source overlaps a destructive destination",
                ),
            ));
        }
        if conflict
            || validate_source(source).is_err()
            || (matches!(entry.kind, Kind::Rename(_)) && !moved.insert(name))
        {
            results[i] = Err(OpError::not_attempted(invalid()));
        } else {
            sources.push((i, source));
        }
    }
    let options = crate::api::AttrsOptions::nofollow(crate::api::Attributes::stat());
    for batch in sources.chunks(budget.batch) {
        let paths = batch.iter().map(|&(_, p)| p).collect::<Vec<_>>();
        let replies = vec_result_slots(fs.vattrs_each(&paths, options), paths.len());
        for (&(i, _), reply) in batch.iter().zip(replies) {
            match reply.map_err(OpError::into_cause).and_then(regular_len) {
                Ok(len) => {
                    budget.bytes = budget.bytes.checked_sub(len).ok_or_else(|| (i, limit()))?
                }
                Err(e)
                    if matches!(
                        budget.mode,
                        TreeCreateMode::Replace | TreeCreateMode::Atomic
                    ) =>
                {
                    return Err((i, e));
                }
                Err(e) => results[i] = Err(OpError::not_attempted(e)),
            }
        }
    }
    Ok(())
}

fn one<T>(result: EachResult<T>) -> OpResult<T> {
    vec_result_slots(result, 1).pop().unwrap()
}

pub(super) fn stream(
    fs: &(impl Vfsi + ?Sized),
    target: &PathBuf,
    reader: &mut dyn Read,
    budget: &mut TreeOptions,
    buffer: &mut Vec<u8>,
) -> OpResult<()> {
    let (stage, file) = Stage::open(fs, target.to_owned(), budget.mode)?;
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
    let result = loop {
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
    result?;
    close.map_err(|e| {
        if e.state() == FailureState::Unknown {
            OpError::unknown(e.into_cause(), progress(offset))
        } else {
            OpError::failed(e.into_cause(), progress(offset))
        }
    })?;
    stage.publish()
}

pub(super) struct Transfer {
    pub i: usize,
    pub source: PathBuf,
    pub path: PathBuf,
}

// A copy backend may truncate its destination. Reserve private sibling files
// exclusively, close them before dispatch, then publish only successful copies.
pub(super) fn transfer(
    fs: &(impl Vfsi + ?Sized),
    root: &Path,
    batch: &[Transfer],
    copy: bool,
    mode: TreeCreateMode,
    results: &mut [OpResult<()>],
) {
    let targets = batch.iter().map(|t| root.join(&t.path)).collect::<Vec<_>>();
    if !copy {
        let pairs = batch
            .iter()
            .zip(&targets)
            .map(|(t, p)| (&t.source, p))
            .collect::<Vec<_>>();
        for (t, r) in batch
            .iter()
            .zip(publication::rename(fs, &pairs, RenameMode::NoReplace))
        {
            results[t.i] = r;
        }
        return;
    }
    let direct = matches!(
        mode,
        TreeCreateMode::Atomic | TreeCreateMode::Replace | TreeCreateMode::Fresh
    );
    // Avoid copying a large payload when a collision is already known. The
    // no-replace rename below remains authoritative if the name appears later.
    let mut candidates = Vec::new();
    for (j, check) in overwrite_checks(fs, &targets).enumerate() {
        match check {
            Ok(false) => candidates.push(j),
            Ok(true) => {
                results[batch[j].i] = Err(OpError::not_attempted(ErrorKind::AlreadyExists.into()))
            }
            Err(e) => results[batch[j].i] = Err(OpError::not_attempted(e)),
        }
    }
    if candidates.is_empty() {
        return;
    }
    let prefix = crate::api::replace::temp_prefix();
    let temps = if direct {
        targets.clone()
    } else {
        targets
            .iter()
            .enumerate()
            .map(|(i, p)| p.with_file_name(format!("{prefix}-{i:x}")))
            .collect::<Vec<_>>()
    };
    let opts = OpenOptions::new()
        .with_write(true)
        .with_create_new(true)
        .with_mode(0o600);
    let paths = candidates.iter().map(|&j| &temps[j]).collect::<Vec<_>>();
    let opened = vec_result_slots(fs.vopen_each_with(&paths, opts), paths.len());
    let mut handles = Vec::new();
    let mut owned = Vec::new();
    for (j, r) in candidates.into_iter().zip(opened) {
        match r {
            Ok(f) => {
                handles.push(f);
                owned.push(j);
            }
            Err(e) => results[batch[j].i] = Err(e),
        }
    }
    if handles.is_empty() {
        return;
    }
    let closes = vec_result_slots(fs.vclose_each(&mut handles), handles.len());
    drop(handles);
    let mut cleanup = Vec::new();
    let mut ready = Vec::new();
    for (j, r) in owned.into_iter().zip(closes) {
        match r {
            Ok(()) => ready.push(j),
            Err(e) => {
                cleanup.push(&temps[j]);
                results[batch[j].i] = Err(e);
            }
        }
    }
    let mut publish = Vec::new();
    if !ready.is_empty() {
        let pairs = ready
            .iter()
            .map(|&j| (&batch[j].source, &temps[j]))
            .collect::<Vec<_>>();
        let copied = vec_result_slots(fs.vcopy_each(&pairs, CopyOptions::new()), pairs.len());
        for (j, r) in ready.into_iter().zip(copied) {
            match r {
                Ok(()) => publish.push(j),
                Err(e) => {
                    if e.state() != FailureState::Unknown {
                        cleanup.push(&temps[j]);
                    }
                    results[batch[j].i] = Err(e);
                }
            }
        }
    }
    if direct {
        return;
    }
    if !publish.is_empty() {
        let pairs = publish
            .iter()
            .map(|&j| (&temps[j], &targets[j]))
            .collect::<Vec<_>>();
        let outcomes = publication::rename(fs, &pairs, RenameMode::NoReplace);
        for (j, r) in publish.into_iter().zip(outcomes) {
            if r.as_ref()
                .is_err_and(|e| e.state() != FailureState::Unknown)
            {
                cleanup.push(&temps[j]);
            }
            results[batch[j].i] = r;
        }
    }
    if !cleanup.is_empty() {
        let _ = fs.vremove_each(&cleanup, crate::api::RemoveMode::File);
    }
}
