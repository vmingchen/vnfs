use super::{OpenOp, Path, Scratch, VResult, Vfsi, VfsiExt};
use crate::IoResult;

// Both in-place writes and atomic replacements require complete writes at
// offset zero, even when a backend reports an inconsistent success.
pub(crate) fn write_open_files<F: Vfsi + ?Sized, P, B: AsRef<[u8]>>(
    fs: &F,
    files: &[F::File],
    entries: &[(P, B)],
) -> crate::VResult<()> {
    debug_assert_eq!(files.len(), entries.len());
    let storage = Scratch::new(files.len(), |i| {
        crate::api::WriteOp::at(&files[i], 0, entries[i].1.as_ref())
    });
    let writes = storage.as_slice();
    let policy = crate::api::WriteOptions::new().with_write_all(true);
    collect_write_results(fs.vwrite_ops_each(writes, policy), writes, policy, true).map(|_| ())
}

pub(super) fn collect_write_results<H>(
    result: crate::EachResult<crate::api::WriteOutput>,
    requests: &[crate::api::WriteOp<'_, H>],
    options: crate::api::WriteOptions,
    require_requested_offset: bool,
) -> crate::VResult<Vec<crate::api::WriteOutput>> {
    crate::internal::collect_checked(result, requests.len(), |index, write| {
        let request = &requests[index];
        validate_write(request, write, options, require_requested_offset)?;
        Ok(write)
    })
}

pub(super) fn validate_write<H>(
    request: &crate::api::WriteOp<'_, H>,
    write: crate::api::WriteOutput,
    options: crate::api::WriteOptions,
    require_requested_offset: bool,
) -> IoResult<()> {
    if write.bytes_written > request.data().len()
        || (options.write_all() && write.bytes_written != request.data().len())
        || (require_requested_offset
            && !request.data().is_empty()
            && write.offset != request.offset())
        || write
            .offset
            .checked_add(write.bytes_written as u64)
            .is_none()
    {
        return Err(crate::internal::errors::invalid_reply(
            "invalid write byte count or offset",
        ));
    }
    Ok(())
}

fn write_requests<P: AsRef<Path>, B>(
    entries: &[(P, B)],
    flags: crate::OpenFlags,
) -> VResult<Scratch<OpenOp<'_>>> {
    let requests = Scratch::new(entries.len(), |i| {
        OpenOp::for_positioned_io(entries[i].0.as_ref(), crate::OpenFlags::WRITE | flags)
    });
    if entries.len() > 1 {
        let mut seen = std::collections::HashSet::with_capacity(entries.len());
        for (index, request) in requests.as_slice().iter().enumerate() {
            let path = request.path();
            if !seen.insert(path) {
                return Err(crate::IndexedError::at(
                    index,
                    crate::internal::errors::with_context(
                        std::io::ErrorKind::InvalidInput.into(),
                        "vwrite",
                        path,
                    ),
                ));
            }
        }
    }
    Ok(requests)
}

pub(super) fn write_files(
    fs: &(impl Vfsi + ?Sized),
    entries: &[(impl AsRef<Path>, impl AsRef<[u8]>)],
) -> VResult<()> {
    if entries.is_empty() {
        return Ok(());
    }
    let requests = write_requests(
        entries,
        crate::OpenFlags::CREATE | crate::OpenFlags::TRUNCATE,
    )?;
    let files = fs.vopen_ops(requests.as_slice())?;
    drop(requests);
    let result = write_open_files(fs, &files, entries);
    let close_result = fs.vclose(files);
    result?;
    close_result
}

pub(super) fn write_each(
    fs: &(impl Vfsi + ?Sized),
    entries: &[(impl AsRef<Path>, impl AsRef<[u8]>)],
    flags: crate::OpenFlags,
) -> crate::EachResult<()> {
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    let requests = write_requests(entries, flags).map_err(crate::IndexedError::into_cause)?;
    let opened = super::open_each(fs, requests.as_slice())?;
    drop(requests);
    Ok(write_opened_each(fs, entries, opened))
}

// Tree publication needs to establish ownership before the first write.
pub(super) fn write_opened_each<F: Vfsi + ?Sized>(
    fs: &F,
    entries: &[(impl AsRef<Path>, impl AsRef<[u8]>)],
    opened: Vec<crate::OpResult<F::File>>,
) -> Vec<crate::OpResult<()>> {
    use crate::{FailureState, IoProgress, OpError, internal::vec_result_slots};
    debug_assert_eq!(entries.len(), opened.len());
    let mut files = Vec::with_capacity(opened.len());
    let mut indices = Vec::with_capacity(opened.len());
    let mut results: Vec<_> = opened
        .into_iter()
        .enumerate()
        .map(|(index, result)| {
            result.map(|file| {
                indices.push((index, 0));
                files.push(file);
            })
        })
        .collect();
    if files.is_empty() {
        return results;
    }

    // An open may have truncated the file. All subsequent failures belong
    // to that input, even if the write or close batch was rejected outright.
    let options = crate::api::WriteOptions::new().with_write_all(true);
    let writes = Scratch::new(files.len(), |i| {
        crate::api::WriteOp::at(&files[i], 0, entries[indices[i].0].1.as_ref())
    });
    let ops = writes.as_slice();
    let outcomes = vec_result_slots(fs.vwrite_ops_each(ops, options), files.len());
    for (((index, bytes), request), outcome) in indices.iter_mut().zip(ops).zip(outcomes) {
        let index = *index;
        *bytes = request.data().len();
        results[index] = match outcome {
            Ok(write) => validate_write(request, write, options, true)
                .map_err(|error| OpError::unknown(error, None)),
            Err(error) if !error.valid_write_progress(request.data().len()) => {
                Err(OpError::unknown(
                    crate::internal::errors::invalid_reply("invalid write failure progress"),
                    None,
                ))
            }
            Err(error) if error.state() == FailureState::NotAttempted => {
                Err(OpError::failed(error.into_cause(), None))
            }
            Err(error) => Err(error),
        };
    }
    drop(writes);
    let closes = vec_result_slots(fs.vclose_each(&mut files), files.len());
    for ((index, bytes_written), close) in indices.into_iter().zip(closes) {
        finish_write(
            &mut results[index],
            close,
            Some(IoProgress::Write { bytes_written }),
        );
    }
    results
}

// CLOSE can add uncertainty even after a definite write or reader failure.
// Preserve the primary cause and its confirmed prefix in that case.
pub(super) fn finish_write(
    result: &mut crate::OpResult<()>,
    close: crate::OpResult<()>,
    progress: Option<crate::IoProgress>,
) {
    use crate::{FailureState, OpError};
    let Err(error) = close else { return };
    if let Err(primary) = result {
        if error.state() == FailureState::Unknown {
            let (cause, _, progress) = std::mem::replace(primary, error).into_parts();
            *primary = OpError::unknown(cause, progress);
        }
        return;
    }
    *result = Err(if error.state() == FailureState::Unknown {
        OpError::unknown(error.into_cause(), progress)
    } else {
        OpError::failed(error.into_cause(), progress)
    });
}
