use super::Vfsi;

// Both in-place writes and atomic replacements require complete writes at
// offset zero, even when a backend reports an inconsistent success.
pub(crate) fn write_open_files<F: Vfsi + ?Sized, P, B: AsRef<[u8]>>(
    fs: &F,
    files: &[F::File],
    entries: &[(P, B)],
) -> std::result::Result<(), crate::IndexedError> {
    let writes: Vec<_> = files
        .iter()
        .zip(entries)
        .map(|(file, (_, data))| crate::api::WriteOp::at(file, 0, data.as_ref()))
        .collect();
    let policy = crate::api::WriteOptions::new().with_write_all(true);
    collect_write_results(fs.vwrite(&writes, policy), &writes, policy, true).map(|_| ())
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
