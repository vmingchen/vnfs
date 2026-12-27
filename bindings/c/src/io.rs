//! C scalar, vector, and streaming I/O.
use super::*;

pub(super) fn validate_c_read_results(
    reads: &[ReadOp],
    results: &[vfsi_sync::ReadOutput],
) -> IoResult<()> {
    if results.len() != reads.len() {
        return Err(invalid_backend_result_count(
            "vread_impl",
            reads.len(),
            results.len(),
        ));
    }
    for (index, (read, result)) in reads.iter().zip(results).enumerate() {
        if result.file != read.file {
            return Err(invalid_backend_reply(format!(
                "vread_impl result {index} has a different file handle",
            )));
        }
        if result.data.len() > read.length {
            return Err(invalid_backend_reply(format!(
                "vread_impl result {index} returned {} bytes for a {}-byte read",
                result.data.len(),
                read.length,
            )));
        }
        if result
            .offset
            .checked_add(result.data.len() as u64)
            .is_none()
        {
            return Err(invalid_backend_reply(format!(
                "vread_impl result {index} offset overflow"
            )));
        }
        if let vfsi_sync::VfOffset::At(expected) = read.offset {
            if result.offset != expected {
                return Err(invalid_backend_reply(format!(
                    "vread_impl result {index} started at offset {}, expected {expected}",
                    result.offset,
                )));
            }
        }
        if read.length == 0 && result.eof {
            return Err(invalid_backend_reply(format!(
                "vread_impl result {index} reported EOF for a zero-length read",
            )));
        }
        if read.length != 0 && result.data.is_empty() && !result.eof {
            return Err(invalid_backend_reply(format!(
                "vread_impl result {index} made no progress without EOF",
            )));
        }
    }
    Ok(())
}

pub(super) fn validate_c_write_results(
    writes: &[WriteOp<&FileOperand, &[u8]>],
    results: &[vfsi_sync::WriteOutput],
) -> IoResult<()> {
    if results.len() != writes.len() {
        return Err(invalid_backend_result_count(
            "vwrite_impl",
            writes.len(),
            results.len(),
        ));
    }
    for (index, (write, result)) in writes.iter().zip(results).enumerate() {
        if result.file != *write.file() {
            return Err(invalid_backend_reply(format!(
                "vwrite_impl result {index} has a different file handle",
            )));
        }
        if result.bytes_written > write.data().len() {
            return Err(invalid_backend_reply(format!(
                "vwrite_impl result {index} reported {} bytes written for a {}-byte write",
                result.bytes_written,
                write.data().len(),
            )));
        }
        if result
            .offset
            .checked_add(result.bytes_written as u64)
            .is_none()
        {
            return Err(invalid_backend_reply(format!(
                "vwrite_impl result {index} offset overflow"
            )));
        }
        if let vfsi_sync::VfOffset::At(expected) = write.offset() {
            if result.offset != expected {
                return Err(invalid_backend_reply(format!(
                    "vwrite_impl result {index} started at offset {}, expected {expected}",
                    result.offset,
                )));
            }
        }
    }
    Ok(())
}

fn pread_impl(fs: &vfsi_fs, fd: i32, buffer: &mut [u8], offset: u64) -> IoResult<usize> {
    let _lease = fs.cache.leases.read().unwrap();
    let file = lock_or_io(&fs.files)?
        .get(&fd)
        .map(|file| file.file.clone())
        .ok_or_else(|| std::io::Error::from_raw_os_error((ERR_EBADF) as i32))?;
    let request = ReadOp::at(file, offset, buffer.len());
    if fs.cache.enabled() {
        let rows = vfsi_sync::internal::collect_vec_result(
            cache::read(fs, std::slice::from_ref(&request)),
            1,
        )
        .map_err(vfsi_core::IndexedError::into_cause)?;
        validate_c_read_results(std::slice::from_ref(&request), &rows)?;
        let data = &rows[0].data;
        buffer[..data.len()].copy_from_slice(data);
        return Ok(data.len());
    }
    let result = lock_or_io(&fs.fs)?.read_into_impl(&request, buffer)?;
    Ok(result.bytes_read)
}

/// Read up to `len` bytes at `offset` into `buf`; writes the actual count to
/// `*got` when non-NULL.
///
/// # Safety
/// All pointers, buffers and callbacks must satisfy the module-level C
/// pointer contract for their documented lengths and the full call duration.
/// The scalar read buffer must contain initialized bytes before this call,
/// because it is borrowed directly as a mutable Rust byte slice.
#[no_mangle]
pub unsafe extern "C" fn vfsi_pread(
    fs: *mut vfsi_fs,
    fd: c_int,
    buf: *mut c_void,
    len: usize,
    offset: u64,
    got: *mut usize,
) -> c_int {
    ffi_guard!(libc::EIO, {
        // SAFETY: non-null inputs point to live, aligned ABI objects for this call;
        // mutable outputs are exclusive.
        let (Some(fs), false) = (unsafe { fs.as_ref() }, buf.is_null()) else {
            return libc::EINVAL;
        };
        // SAFETY: the scalar C read contract grants len initialized, writable
        // bytes, exclusively borrowed for this call. This keeps the existing
        // direct-to-caller read without a temporary allocation or second copy.
        let buffer = unsafe { std::slice::from_raw_parts_mut(buf.cast::<u8>(), len) };
        match pread_impl(fs, fd, buffer, offset) {
            Ok(n) => {
                if !got.is_null() {
                    // SAFETY: C caller may pass NULL, otherwise a writable usize.
                    unsafe { *got = n };
                }
                0
            }
            Err(e) => vf_code(&e),
        }
    })
}

fn pwrite_impl(fs: &vfsi_fs, fd: i32, data: &[u8], offset: u64) -> IoResult<usize> {
    let file = lock_or_io(&fs.files)?
        .get(&fd)
        .cloned()
        .ok_or_else(|| std::io::Error::from_raw_os_error((ERR_EBADF) as i32))?;
    let offset = if file.append {
        vfsi_sync::VfOffset::End
    } else {
        vfsi_sync::VfOffset::At(offset)
    };
    let request = WriteOp::new(&file.file, offset, data);

    let result = lock_or_io(&fs.fs)?.write_impl(request)?;
    validate_c_write_results(
        std::slice::from_ref(&request),
        std::slice::from_ref(&result),
    )?;
    Ok(result.bytes_written)
}

/// Write `len` bytes at `offset`; writes the actual count to `*wrote`.
/// Handles opened with `O_APPEND` write at EOF regardless of `offset`.
///
/// # Safety
/// All pointers, buffers and callbacks must satisfy the module-level C
/// pointer contract for their documented lengths and the full call duration.
#[no_mangle]
pub unsafe extern "C" fn vfsi_pwrite(
    fs: *mut vfsi_fs,
    fd: c_int,
    buf: *const c_void,
    len: usize,
    offset: u64,
    wrote: *mut usize,
) -> c_int {
    ffi_guard!(libc::EIO, {
        // SAFETY: non-null inputs point to live, aligned ABI objects for this call;
        // mutable outputs are exclusive.
        let (Some(fs), false) = (unsafe { fs.as_ref() }, buf.is_null()) else {
            return libc::EINVAL;
        };
        // SAFETY: the non-null C input buffer is readable for len bytes and
        // remains unchanged for this call. The Rust helper borrows it directly.
        let data = unsafe { std::slice::from_raw_parts(buf.cast::<u8>(), len) };
        match pwrite_impl(fs, fd, data, offset) {
            Ok(n) => {
                if !wrote.is_null() {
                    // SAFETY: C caller may pass NULL, otherwise a writable usize.
                    unsafe { *wrote = n };
                }
                0
            }
            Err(e) => vf_code(&e),
        }
    })
}

/// Positioned vector read using caller-owned buffers.
///
/// # Safety
/// All pointers, buffers and callbacks must satisfy the module-level C
/// pointer contract for their documented lengths and the full call duration.
#[no_mangle]
pub unsafe extern "C" fn vfsi_preadv(
    fs: *mut vfsi_fs,
    ops: *mut vfsi_pread_op,
    count: usize,
    item_results: *mut vfsi_result,
) -> vfsi_result {
    ffi_guard!(vfsi_result::panic(), {
        // SAFETY: non-null inputs point to live, aligned ABI objects for this call;
        // mutable outputs are exclusive.
        let Some(fs) = (unsafe { fs.as_ref() }) else {
            return vfsi_result::invalid(0, "null filesystem");
        };
        if count == 0 {
            return vfsi_result::success(0);
        }
        // SAFETY: the C contract supplies count aligned, live array elements; mutable
        // arrays are exclusively borrowed for this call.
        let item_results = match unsafe { result_array(item_results, count) } {
            Ok(results) => results,
            Err(error) => return error,
        };
        if ops.is_null() {
            fail_batch!(
                item_results,
                vfsi_result::invalid(0, "null operation array"),
                false
            );
        }
        let _lease = fs.cache.leases.read().unwrap();
        let table = match lock_or_io(&fs.files) {
            Ok(table) => table,
            Err(error) => {
                fail_batch!(item_results, vfsi_result::from_error(error), false)
            }
        };
        let mut reads = Vec::with_capacity(count);
        for index in 0..count {
            // SAFETY: read only the initialized inputs in each C record.
            let (fd, buf, len, offset) = unsafe {
                let op = ops.add(index);
                ((*op).fd, (*op).buf, (*op).len, (*op).offset)
            };
            if len > 0 && buf.is_null() {
                fail_batch!(
                    item_results,
                    vfsi_result::invalid(index, "null read buffer"),
                    false
                );
            }
            let Some(file) = table.get(&fd).cloned() else {
                fail_batch!(
                    item_results,
                    vfsi_result::from_cause(
                        &std::io::Error::from_raw_os_error((ERR_EBADF) as i32),
                        Some(index)
                    ),
                    false
                );
            };
            reads.push(ReadOp::at(file.file, offset, len));
        }
        drop(table);
        let read_ops = &reads;
        let outcomes = match catch_submitted(item_results, move || cache::read(fs, read_ops)) {
            Ok(Ok(outcomes)) => outcomes,
            Ok(Err(error)) => fail_batch!(item_results, vfsi_result::from_error(error), false),
            Err(failure) => return failure,
        };
        let results = match vfsi_sync::internal::collect_vec_result(Ok(outcomes), reads.len()) {
            Ok(results) => results,
            Err(error) => {
                fail_batch!(item_results, vfsi_result::from_indexed(error), true)
            }
        };
        if let Err(error) = validate_c_read_results(&reads, &results) {
            fail_batch!(item_results, vfsi_result::from_error(error), true);
        }
        for (index, result) in results.into_iter().enumerate() {
            // SAFETY: result count matches the number of exclusive C records.
            let op = unsafe { ops.add(index) };
            if !result.data.is_empty() {
                // SAFETY: len is an initialized input.
                if result.data.len() > unsafe { (*op).len } {
                    fail_batch!(
                        item_results,
                        vfsi_result::from_error(vfsi_core::internal::errors::transport(
                            vfsi_core::TransportKind::Other,
                            "read result exceeded its output buffer"
                        )),
                        true
                    );
                }
                // SAFETY: the caller grants op.len writable bytes and non-null
                // was checked. The owned result is initialized and disjoint
                // from caller storage. Raw copying also permits uninitialized
                // C destination storage without creating a Rust slice over it.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        result.data.as_ptr(),
                        (*op).buf.cast::<u8>(),
                        result.data.len(),
                    )
                };
            }
            // SAFETY: got is exclusive writable output, possibly uninitialized.
            unsafe { std::ptr::addr_of_mut!((*op).got).write(result.data.len()) };
        }
        complete_results(item_results);
        vfsi_result::success(count)
    })
}

/// Positioned vector write using caller-owned buffers.
///
/// # Safety
/// All pointers, buffers and callbacks must satisfy the module-level C
/// pointer contract for their documented lengths and the full call duration.
#[no_mangle]
pub unsafe extern "C" fn vfsi_pwritev(
    fs: *mut vfsi_fs,
    ops: *mut vfsi_pwrite_op,
    count: usize,
    item_results: *mut vfsi_result,
) -> vfsi_result {
    ffi_guard!(vfsi_result::panic(), {
        // SAFETY: non-null inputs point to live, aligned ABI objects for this call;
        // mutable outputs are exclusive.
        let Some(fs) = (unsafe { fs.as_ref() }) else {
            return vfsi_result::invalid(0, "null filesystem");
        };
        if count == 0 {
            return vfsi_result::success(0);
        }
        // SAFETY: the C contract supplies count aligned, live array elements; mutable
        // arrays are exclusively borrowed for this call.
        let item_results = match unsafe { result_array(item_results, count) } {
            Ok(results) => results,
            Err(error) => return error,
        };
        if ops.is_null() {
            fail_batch!(
                item_results,
                vfsi_result::invalid(0, "null operation array"),
                false
            );
        }
        let table = match lock_or_io(&fs.files) {
            Ok(table) => table,
            Err(error) => {
                fail_batch!(item_results, vfsi_result::from_error(error), false)
            }
        };
        let mut files = Vec::with_capacity(count);
        for index in 0..count {
            // SAFETY: read only the initialized inputs in each C record.
            let (fd, buf, len) = unsafe {
                let op = ops.add(index);
                ((*op).fd, (*op).buf, (*op).len)
            };
            if len > 0 && buf.is_null() {
                fail_batch!(
                    item_results,
                    vfsi_result::invalid(index, "null write buffer"),
                    false
                );
            }
            let Some(file) = table.get(&fd).cloned() else {
                fail_batch!(
                    item_results,
                    vfsi_result::from_cause(
                        &std::io::Error::from_raw_os_error((ERR_EBADF) as i32),
                        Some(index)
                    ),
                    false
                );
            };
            files.push(file);
        }
        drop(table);
        // All handles and buffers are validated before dispatch. The C caller
        // owns payload storage until this synchronous call returns; no copy is
        // needed, and a zero-length buffer need not have a non-null pointer.
        let writes: Vec<WriteOp<&FileOperand, &[u8]>> = files
            .iter()
            .enumerate()
            .map(|(index, file)| {
                // SAFETY: each C record supplies initialized inputs.
                let (buf, len, offset) = unsafe {
                    let op = ops.add(index);
                    ((*op).buf, (*op).len, (*op).offset)
                };
                let data = if len == 0 {
                    &[][..]
                } else {
                    // SAFETY: the C contract supplies count aligned, live array elements;
                    // mutable arrays are exclusively borrowed for this call.
                    unsafe { std::slice::from_raw_parts(buf.cast::<u8>(), len) }
                };
                // Backends honor O_APPEND even for positioned writes. Express
                // that policy in the request so validation accepts its actual
                // EOF position without relaxing ordinary offset checks.
                let offset = if file.append {
                    vfsi_sync::VfOffset::End
                } else {
                    vfsi_sync::VfOffset::At(offset)
                };
                WriteOp::new(&file.file, offset, data)
            })
            .collect();

        let mut backend = match lock_or_io(&fs.fs) {
            Ok(backend) => backend,
            Err(error) => {
                fail_batch!(item_results, vfsi_result::from_error(error), false)
            }
        };
        let write_ops = &writes;
        let outcomes = match catch_submitted(item_results, move || backend.vwrite_impl(write_ops)) {
            Ok(Ok(outcomes)) => outcomes,
            Ok(Err(error)) => fail_batch!(item_results, vfsi_result::from_error(error), false),
            Err(failure) => return failure,
        };
        let results = match vfsi_sync::internal::collect_vec_result(Ok(outcomes), writes.len()) {
            Ok(results) => results,
            Err(error) => {
                fail_batch!(item_results, vfsi_result::from_indexed(error), true)
            }
        };
        if let Err(error) = validate_c_write_results(&writes, &results) {
            fail_batch!(item_results, vfsi_result::from_error(error), true);
        }
        for (index, result) in results.into_iter().enumerate() {
            // SAFETY: wrote is exclusive writable output, possibly uninitialized.
            unsafe { std::ptr::addr_of_mut!((*ops.add(index)).wrote).write(result.bytes_written) };
        }
        complete_results(item_results);
        vfsi_result::success(count)
    })
}

fn check_read_budget<'a>(
    files: impl Iterator<Item = &'a Vec<u8>>,
    mut remaining: usize,
) -> IoResult<()> {
    for data in files {
        remaining = remaining
            .checked_sub(data.len())
            .ok_or_else(|| invalid_backend_reply("whole-file backend exceeded byte budget"))?;
    }
    Ok(())
}

fn callback_file_operand(fs: &vfsi_fs, path: &CStr) -> IoResult<FileOperand> {
    let path = Path::new(std::ffi::OsStr::from_bytes(path.to_bytes()));
    file_vpath_for(fs, path).map(FileOperand::from_path_buf)
}

struct CallbackStreamFiles<'a> {
    fs: &'a vfsi_fs,
    opened: Vec<Option<FileOperand>>,
    close_error: Option<vfsi_core::IndexedError>,
}

impl CallbackStreamFiles<'_> {
    fn read(
        &mut self,
        indices: &[usize],
        reads: &mut [ReadOp],
    ) -> vfsi_core::VResult<Vec<vfsi_sync::ReadOutput>> {
        use vfsi_core::{internal::collect_vec_result, IndexedError};
        use vfsi_sync::{OpenFlags, OpenOp};

        let fs = self.fs;
        let mut backend = lock_or_io(&fs.fs).map_err(IndexedError::unattributed)?;
        let pending: Vec<_> = indices
            .iter()
            .copied()
            .enumerate()
            .filter(|&(_, index)| self.opened[index].is_none())
            .collect();
        let mut failure = None;
        if !pending.is_empty() {
            let requests: Vec<_> = pending
                .iter()
                .map(|&(slot, _)| {
                    let path = reads[slot].file.path().expect("stream path input");
                    OpenOp::for_positioned_io(path, OpenFlags::READ)
                })
                .collect();
            let outcomes = backend
                .vopen_impl(&requests)
                .map_err(IndexedError::unattributed)?;
            let mut owners: std::collections::HashSet<_> = self
                .opened
                .iter()
                .flatten()
                .filter_map(FileOperand::fd)
                .collect();
            if outcomes.len() > pending.len() {
                for file in outcomes.into_iter().filter_map(Result::ok) {
                    if file.fd().is_some_and(|fd| fd >= 0 && owners.insert(fd)) {
                        let _ = backend.close_impl(&file);
                    }
                }
                return Err(IndexedError::unattributed(invalid_backend_reply(
                    "too many stream OPEN outcomes",
                )));
            }
            let outcomes = vfsi_core::internal::vec_result_slots(Ok(outcomes), pending.len());
            for ((slot, index), result) in pending.into_iter().zip(outcomes) {
                match result {
                    Ok(file) if file.fd().is_some_and(|fd| fd >= 0 && owners.insert(fd)) => {
                        self.opened[index] = Some(file);
                    }
                    Ok(_) => {
                        failure.get_or_insert_with(|| {
                            (slot, invalid_backend_reply("invalid stream OPEN handle"))
                        });
                    }
                    Err(error) => {
                        failure.get_or_insert_with(|| (slot, error.into_cause()));
                    }
                }
            }
        }
        // Earlier READ errors take precedence over a later input's OPEN error.
        let attempted = failure.as_ref().map_or(reads.len(), |(slot, _)| *slot);
        let reads = &mut reads[..attempted];
        for (&index, read) in indices.iter().zip(reads.iter_mut()) {
            read.file = self.opened[index].clone().expect("admitted stream handle");
        }
        let values = if reads.is_empty() {
            Vec::new()
        } else {
            collect_vec_result(backend.vread_impl(reads), reads.len())?
        };
        if let Some((slot, cause)) = failure {
            return Err(IndexedError::at(slot, cause));
        }
        // EOF handles are finished even when an earlier callback stops
        // delivery. Release this wave before the next one admits new files.
        let mut finished: Vec<_> = indices
            .iter()
            .zip(&values)
            .filter_map(|(&index, result)| result.eof.then_some(index))
            .collect();
        finished.sort_unstable();
        self.close_files(backend.as_mut(), finished.into_iter());
        Ok(values)
    }

    fn close_files(
        &mut self,
        backend: &mut dyn BindingBackend,
        indices: impl Iterator<Item = usize>,
    ) {
        let (indices, files): (Vec<_>, Vec<_>) = indices
            .filter_map(|index| self.opened[index].take().map(|file| (index, file)))
            .unzip();
        if files.is_empty() {
            return;
        }
        if let Err(error) =
            vfsi_core::internal::collect_vec_result(backend.vclose_owned_impl(files), indices.len())
        {
            self.record_close_error(error.map_index(|index| indices[index]));
        }
    }

    fn record_close_error(&mut self, error: vfsi_core::IndexedError) {
        if self
            .close_error
            .as_ref()
            .is_none_or(|earlier| error.index() < earlier.index())
        {
            self.close_error = Some(error);
        }
    }

    fn close(&mut self) -> vfsi_core::VResult<()> {
        let fs = self.fs;
        if self.opened.iter().any(Option::is_some) {
            match lock_or_io(&fs.fs) {
                Ok(mut backend) => self.close_files(backend.as_mut(), 0..self.opened.len()),
                Err(cause) => self.record_close_error(vfsi_core::IndexedError::unattributed(cause)),
            }
        }
        self.close_error.take().map_or(Ok(()), Err)
    }
}

impl Drop for CallbackStreamFiles<'_> {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

/// Stream several paths in bounded vectorized chunks. Returning `false` from
/// `cb` cancels successfully. Callbacks provide backpressure between bounded
/// read waves and run outside the backend lock. They may query this filesystem.
/// Each file is held open across its read waves. The stream processes bounded
/// groups in input order and may interleave paths within a group.
/// The handle and input arrays must remain live and unchanged during callbacks.
/// On success, `index` counts files whose EOF was delivered to the callback,
/// including an EOF callback that cancels the stream.
///
/// # Safety
/// All pointers, buffers and callbacks must satisfy the module-level C
/// pointer contract for their documented lengths and the full call duration.
#[no_mangle]
pub unsafe extern "C" fn vfsi_read_streamv(
    fs: *mut vfsi_fs,
    paths: *const *const c_char,
    count: usize,
    chunk_size: usize,
    memory_limit: usize,
    cb: vfsi_read_stream_cb,
    userdata: *mut c_void,
) -> vfsi_result {
    ffi_guard!(vfsi_result::panic(), {
        // SAFETY: non-null inputs point to live, aligned ABI objects for this call;
        // mutable outputs are exclusive.
        let Some(fs) = (unsafe { fs.as_ref() }) else {
            return vfsi_result::invalid(0, "null filesystem");
        };
        let Some(cb) = cb else {
            return vfsi_result::invalid(0, "null callback");
        };
        if chunk_size == 0 || memory_limit == 0 {
            return vfsi_result::invalid(0, "chunk and memory limits must be non-zero");
        }
        if count == 0 {
            return vfsi_result::success(0);
        }
        if paths.is_null() {
            return vfsi_result::invalid(0, "null path array");
        }
        // SAFETY: the C contract supplies count aligned, live array elements; mutable
        // arrays are exclusively borrowed for this call.
        let paths = unsafe { std::slice::from_raw_parts(paths, count) };
        let mut cpaths = Vec::with_capacity(count);
        let mut files = Vec::with_capacity(count);
        for (index, path) in paths.iter().enumerate() {
            // SAFETY: non-null C strings are NUL-terminated and readable throughout this
            // call, as required by the exported ABI.
            let Some(cpath) = (unsafe { copy_callback_path(*path) }) else {
                return vfsi_result::invalid(index, "null path");
            };
            let file = match callback_file_operand(fs, &cpath) {
                Ok(file) => file,
                Err(error) => return vfsi_result::from_cause(&error, Some(index)),
            };
            cpaths.push(cpath);
            files.push(file);
        }
        const MAX_OPEN_FILES: usize = 32;
        // Bound retained handles by the number of requests in one read wave.
        let cohort_size = MAX_OPEN_FILES.min(memory_limit.div_ceil(chunk_size));
        let mut completed = 0;
        for (cohort, files) in files.chunks(cohort_size).enumerate() {
            let base = cohort * cohort_size;
            let mut handles = CallbackStreamFiles {
                fs,
                opened: (0..files.len()).map(|_| None).collect(),
                close_error: None,
            };
            let mut stopped = false;
            let result = vfsi_sync::backend::helpers::stream_read_chunks_indexed(
                files,
                |_| chunk_size,
                memory_limit,
                |indices, reads| handles.read(indices, reads),
                |index, result| {
                    let index = base + index;
                    completed += usize::from(result.eof);
                    // SAFETY: callback borrows this owned result only during the
                    // invocation. The read wave has released the backend lock.
                    let more = unsafe {
                        cb(
                            cpaths[index].as_ptr(),
                            index,
                            result.offset,
                            result.data.as_ptr(),
                            result.data.len(),
                            result.eof,
                            userdata,
                        )
                    };
                    stopped = !more;
                    more
                },
            );
            let close = handles.close();
            if stopped && result.is_ok() {
                break;
            }
            if let Err(error) = result.and(close) {
                return vfsi_result::from_indexed(error.map_index(|index| base + index));
            }
        }
        vfsi_result::success(completed)
    })
}

/// Read the full contents of several files in one vectorized batch, calling
/// `cb` for each file after its data has been fetched.
///
/// # Safety
/// All pointers, buffers and callbacks must satisfy the module-level C
/// pointer contract for their documented lengths and the full call duration.
#[no_mangle]
pub unsafe extern "C" fn vfsi_read_paths(
    fs: *mut vfsi_fs,
    paths: *const *const c_char,
    count: usize,
    cb: vfsi_read_paths_cb,
    userdata: *mut c_void,
) -> c_int {
    // SAFETY: this forwards the same live pointers, lengths and callback obligations
    // required by the exported C ABI.
    unsafe {
        vfsi_read_paths_with_limit(
            fs,
            paths,
            count,
            vfsi_sync::DEFAULT_READ_ALLV_MAX_TOTAL_BYTES,
            cb,
            userdata,
        )
    }
}

/// Whole-file vector with an explicit aggregate payload budget. Oversized
/// results are an error, never successful truncation. Zero is a zero budget.
///
/// # Safety
/// All pointers, buffers and callbacks must satisfy the module-level C
/// pointer contract for their documented lengths and the full call duration.
#[no_mangle]
pub unsafe extern "C" fn vfsi_read_paths_with_limit(
    fs: *mut vfsi_fs,
    paths: *const *const c_char,
    count: usize,
    max_bytes: usize,
    cb: vfsi_read_paths_cb,
    userdata: *mut c_void,
) -> c_int {
    ffi_guard!(libc::EIO, {
        // SAFETY: non-null inputs point to live, aligned ABI objects for this call;
        // mutable outputs are exclusive.
        let (Some(fs), false, Some(cb)) = (unsafe { fs.as_ref() }, paths.is_null(), cb) else {
            return libc::EINVAL;
        };
        let mut cpaths = Vec::with_capacity(count);
        for i in 0..count {
            // SAFETY: `paths` points to `count` NUL-terminated strings.
            let p = unsafe { *paths.add(i) };
            // SAFETY: non-null C strings are NUL-terminated and readable throughout this
            // call, as required by the exported ABI.
            let Some(path) = (unsafe { copy_callback_path(p) }) else {
                return libc::EINVAL;
            };
            cpaths.push(path);
        }
        let res = (|| {
            let files = cpaths
                .iter()
                .map(|path| callback_file_operand(fs, path))
                .collect::<Result<Vec<_>, _>>()?;
            let datas = lock_or_io(&fs.fs)?
                .vread_all_with_options_impl(
                    &files,
                    vfsi_sync::ReadAllOptions::new().with_max_total_bytes(max_bytes),
                )
                .and_then(|outcomes| {
                    vfsi_sync::internal::collect_vec_result(Ok(outcomes), files.len())
                        .map_err(vfsi_core::IndexedError::into_cause)
                })?;
            // Check the whole reply before a callback can observe a partial batch.
            check_read_budget(datas.iter(), max_bytes)?;
            for (path, data) in cpaths.iter().zip(datas.iter()) {
                // SAFETY: the supplied callback runs on the calling thread
                // while the path snapshot and result data are alive.
                if !unsafe { cb(path.as_ptr(), data.as_ptr(), data.len(), userdata) } {
                    break;
                }
            }
            Ok::<_, std::io::Error>(())
        })();
        res.map_or_else(|error| vf_code(&error), |()| 0)
    })
}

/// Read whole files with one status per input and a callback for each success.
/// Indices preserve duplicates. Data is borrowed only during the callback.
/// A successful batch status means inspect all item results, including failures.
/// The total bounds the backend read. The per-file ceiling additionally rejects
/// oversized results before delivery. Neither limit permits successful truncation.
///
/// # Safety
/// Follow the module pointer contract. Provide count input paths and disjoint
/// writable item results. For count zero, paths, results and callback may be null.
#[no_mangle]
pub unsafe extern "C" fn vfsi_read_paths_each(
    fs: *mut vfsi_fs,
    paths: *const *const c_char,
    count: usize,
    max_total_bytes: usize,
    max_bytes_per_file: usize,
    cb: vfsi_indexed_read_paths_cb,
    userdata: *mut c_void,
    item_results: *mut vfsi_result,
) -> vfsi_result {
    ffi_guard!(vfsi_result::panic(), {
        // SAFETY: the caller keeps this handle alive for the entire call.
        let Some(fs) = (unsafe { fs.as_ref() }) else {
            return vfsi_result::invalid(0, "null filesystem");
        };
        if count == 0 {
            return vfsi_result::success(0);
        }
        // SAFETY: the results are exclusively writable for count elements.
        let results = match unsafe { result_array(item_results, count) } {
            Ok(results) => results,
            Err(error) => return error,
        };
        let (Some(cb), false) = (cb, paths.is_null()) else {
            fail_batch!(
                results,
                vfsi_result::invalid(0, "null callback or paths"),
                false
            )
        };
        let mut files = Vec::with_capacity(count);
        for i in 0..count {
            // SAFETY: the input array and non-null strings live through the call.
            let path = unsafe { *paths.add(i) };
            if path.is_null() {
                fail_batch!(results, vfsi_result::invalid(i, "null path"), false)
            }
            // SAFETY: the non-null input is NUL-terminated by contract.
            match callback_file_operand(fs, unsafe { CStr::from_ptr(path) }) {
                Ok(file) => files.push(file),
                Err(e) => fail_batch!(results, vfsi_result::from_cause(&e, Some(i)), false),
            }
        }
        let reads = lock_or_io(&fs.fs).and_then(|mut backend| {
            backend.vread_all_with_options_impl(
                &files,
                vfsi_sync::ReadAllOptions::new().with_max_total_bytes(max_total_bytes),
            )
        });
        let reads = match reads {
            Ok(reads) => vfsi_core::internal::vec_result_slots(Ok(reads), count),
            Err(error) => fail_batch!(results, vfsi_result::from_error(error), false),
        };
        if let Err(error) = check_read_budget(reads.iter().flatten(), max_total_bytes) {
            fail_batch!(results, vfsi_result::from_error(error), true)
        }
        let statuses = reads
            .into_iter()
            .enumerate()
            .map(|(i, read)| {
                let data = read?;
                if data.len() > max_bytes_per_file {
                    return Err(vfsi_core::OpError::failed(
                        std::io::Error::from_raw_os_error(libc::EFBIG),
                        None,
                    ));
                }
                // SAFETY: the vector lives until this callback returns. No backend lock is held.
                unsafe { cb(i, data.as_ptr(), data.len(), userdata) };
                Ok(())
            })
            .collect();
        unit_results("read_paths_each", results, Ok(statuses), |_| {});
        vfsi_result::success(count)
    })
}
