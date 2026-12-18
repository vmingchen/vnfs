use super::{BatchResult, OpenOp, Path, Scratch, Vfsi, VfsiExt};

// Both in-place writes and atomic replacements require complete writes at
// offset zero, even when a backend reports an inconsistent success.
pub(crate) fn write_open_files<F: Vfsi + ?Sized, P, B: AsRef<[u8]>>(
    fs: &F,
    files: &[F::File],
    entries: &[(P, B)],
) -> std::result::Result<(), crate::IndexedError> {
    debug_assert_eq!(files.len(), entries.len());
    let storage = Scratch::new(files.len(), |i| {
        crate::api::WriteOp::at(&files[i], 0, entries[i].1.as_ref())
    });
    let writes = storage.as_slice();
    let policy = crate::api::WriteOptions::new().with_write_all(true);
    collect_write_results(fs.vwrite(writes, policy), writes, policy, true).map(|_| ())
}

pub(super) fn collect_write_results<H>(
    result: crate::VecResult<crate::api::WriteOutput>,
    requests: &[crate::api::WriteOp<'_, H>],
    options: crate::api::WriteOptions,
    require_requested_offset: bool,
) -> std::result::Result<Vec<crate::api::WriteOutput>, crate::IndexedError> {
    crate::internal::collect_checked(result, requests.len(), |index, write| {
        let request = &requests[index];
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
        Ok(write)
    })
}

pub(super) fn write_files(
    fs: &(impl Vfsi + ?Sized),
    entries: &[(impl AsRef<Path>, impl AsRef<[u8]>)],
) -> BatchResult<()> {
    if entries.is_empty() {
        return Ok(());
    }
    let requests = Scratch::new(entries.len(), |i| {
        OpenOp::for_positioned_io(
            entries[i].0.as_ref(),
            crate::api::OpenFlags::WRITE
                | crate::api::OpenFlags::CREATE
                | crate::api::OpenFlags::TRUNCATE,
        )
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
                        "write_files",
                        path,
                    ),
                ));
            }
        }
    }
    let files = fs.open_batch(requests.as_slice())?;
    drop(requests);
    let result = write_open_files(fs, &files, entries);
    let close_result = fs.close_files(files);
    result?;
    close_result
}
