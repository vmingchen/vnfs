//! C namespace mutations and file copying.
use super::*;

/// Create a directory (`create_parents != 0` behaves like `mkdir -p`).
///
/// # Safety
/// All pointers, buffers and callbacks must satisfy the module-level C
/// pointer contract for their documented lengths and the full call duration.
#[no_mangle]
pub unsafe extern "C" fn vfsi_mkdir(
    fs: *mut vfsi_fs,
    path: *const c_char,
    mode: u32,
    create_parents: c_int,
) -> c_int {
    ffi_guard!(libc::EIO, {
        // SAFETY: non-null C strings are NUL-terminated and readable throughout this call,
        // as required by the exported ABI.
        // SAFETY: non-null inputs point to live, aligned ABI objects for this call;
        // mutable outputs are exclusive.
        let (Some(fs), Some(path)) = (unsafe { fs.as_ref() }, unsafe { cstr_path(path) }) else {
            return libc::EINVAL;
        };
        let result: IoResult<()> = (|| {
            if create_parents != 0 {
                let path = vpath_for(fs, &path)?;
                lock_or_io(&fs.fs)?.ensure_dir_impl(&path, mode)
            } else {
                let path = entry_vpath_for(fs, &path)?;
                lock_or_io(&fs.fs)?.mkdir_raw_impl(&path, mode)
            }
        })();
        match result {
            Ok(()) => 0,
            Err(e) => vf_code(&e),
        }
    })
}

fn entry_vpath_for(fs: &vfsi_fs, path: &Path) -> IoResult<PathBuf> {
    let mapped = vpath_for(fs, path)?;
    // Mapping drops final dot components. An entry mutation must not
    // replace a request about "." with a mutation of its parent.
    if path_ends_in_dot(path) {
        return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
    }
    Ok(mapped)
}

fn namespace_path(fs: &vfsi_fs, path: &Path) -> IoResult<PathBuf> {
    let mut mapped = entry_vpath_for(fs, path)?;
    if path_requires_directory(path) {
        if !lock_or_io(&fs.fs)?.supports_directory_qualified_mutations() {
            return Err(std::io::Error::from_raw_os_error(libc::ENOTSUP));
        }
        mapped.as_mut_os_string().push("/");
    }
    Ok(mapped)
}

fn rename_paths(fs: &vfsi_fs, old: &Path, new: &Path) -> IoResult<(PathBuf, PathBuf)> {
    Ok((namespace_path(fs, old)?, namespace_path(fs, new)?))
}

/// Remove a path (directories must be empty).
///
/// # Safety
/// All pointers, buffers and callbacks must satisfy the module-level C
/// pointer contract for their documented lengths and the full call duration.
#[no_mangle]
pub unsafe extern "C" fn vfsi_remove(fs: *mut vfsi_fs, path: *const c_char) -> c_int {
    ffi_guard!(libc::EIO, {
        // SAFETY: non-null C strings are NUL-terminated and readable throughout this call,
        // as required by the exported ABI.
        // SAFETY: non-null inputs point to live, aligned ABI objects for this call;
        // mutable outputs are exclusive.
        let (Some(fs), Some(path)) = (unsafe { fs.as_ref() }, unsafe { cstr_path(path) }) else {
            return libc::EINVAL;
        };
        let result: IoResult<()> = (|| {
            let path = namespace_path(fs, &path)?;

            fs.cache
                .mutate_one(true, || lock_or_io(&fs.fs)?.unlink_impl(&path))
        })();
        match result {
            Ok(()) => 0,
            Err(e) => vf_code(&e),
        }
    })
}

/// Rename `oldpath` to `newpath`.
///
/// # Safety
/// All pointers, buffers and callbacks must satisfy the module-level C
/// pointer contract for their documented lengths and the full call duration.
#[no_mangle]
pub unsafe extern "C" fn vfsi_rename(
    fs: *mut vfsi_fs,
    oldpath: *const c_char,
    newpath: *const c_char,
) -> c_int {
    ffi_guard!(libc::EIO, {
        let (Some(fs), Some(old), Some(new)) =
            // SAFETY: non-null C strings are NUL-terminated and readable throughout this
            // call, as required by the exported ABI.
            // SAFETY: non-null inputs point to live, aligned ABI objects for this call;
            // mutable outputs are exclusive.
            (unsafe { fs.as_ref() }, unsafe { cstr_path(oldpath) }, unsafe { cstr_path(newpath) })
        else {
            return libc::EINVAL;
        };
        let result: IoResult<()> = (|| {
            let (old, new) = rename_paths(fs, &old, &new)?;

            fs.cache
                .mutate_one(true, || lock_or_io(&fs.fs)?.rename_impl(&old, &new))
        })();
        match result {
            Ok(()) => 0,
            Err(e) => vf_code(&e),
        }
    })
}

/// Copy one extent. When `to_eof` is true, `length` is ignored and copying
/// continues to the source EOF. The backend uses NFSv4.2 COPY or SMB
/// server-side copy when available and falls back to client-side I/O.
///
/// # Safety
/// All pointers, buffers and callbacks must satisfy the module-level C
/// pointer contract for their documented lengths and the full call duration.
#[no_mangle]
pub unsafe extern "C" fn vfsi_copy(
    fs: *mut vfsi_fs,
    src: *const c_char,
    src_offset: u64,
    dst: *const c_char,
    dst_offset: u64,
    length: u64,
    to_eof: bool,
) -> c_int {
    ffi_guard!(libc::EIO, {
        // SAFETY: non-null inputs point to live, aligned ABI objects for this call;
        // mutable outputs are exclusive.
        let Some(fs) = (unsafe { fs.as_ref() }) else {
            return libc::EINVAL;
        };
        // SAFETY: non-null C strings are NUL-terminated and readable throughout this call,
        // as required by the exported ABI.
        let (Some(src), Some(dst)) = (unsafe { cstr_path(src) }, unsafe { cstr_path(dst) }) else {
            return libc::EINVAL;
        };
        let (src, dst) = match file_vpath_for(fs, &src)
            .and_then(|src| file_vpath_for(fs, &dst).map(|dst| (src, dst)))
        {
            Ok(paths) => paths,
            Err(error) => return vf_code(&error),
        };
        let pair = ExtentPair::from_os_paths(
            &src,
            src_offset,
            &dst,
            dst_offset,
            (!to_eof).then_some(length),
        );

        match lock_or_io(&fs.fs).and_then(|mut backend| {
            vfsi_sync::internal::collect_vec_result(
                fs.cache.mutate(true, 1, || {
                    backend.vcopy_impl(&[pair], vfsi_sync::CopyOptions::new())
                }),
                1,
            )
            .map_err(vfsi_core::IndexedError::into_cause)
            .map(|_| ())
        }) {
            Ok(()) => 0,
            Err(error) => vf_code(&error),
        }
    })
}

/// Create a directory array in one backend vector call.
///
/// # Safety
/// All pointers, buffers and callbacks must satisfy the module-level C
/// pointer contract for their documented lengths and the full call duration.
#[no_mangle]
pub unsafe extern "C" fn vfsi_mkdirv(
    fs: *mut vfsi_fs,
    ops: *const vfsi_mkdir_op,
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
        let results = match unsafe { result_array(item_results, count) } {
            Ok(results) => results,
            Err(error) => return error,
        };
        if ops.is_null() {
            fail_batch!(
                results,
                vfsi_result::invalid(0, "null operation array"),
                false
            );
        }
        // SAFETY: the C contract supplies count aligned, live array elements; mutable
        // arrays are exclusively borrowed for this call.
        let ops = unsafe { std::slice::from_raw_parts(ops, count) };
        let mut dirs = Vec::with_capacity(count);
        for (index, op) in ops.iter().enumerate() {
            // SAFETY: non-null C strings are NUL-terminated and readable throughout this
            // call, as required by the exported ABI.
            let Some(path) = (unsafe { cstr_path(op.path) }) else {
                fail_batch!(results, vfsi_result::invalid(index, "null path"), false);
            };
            let path = match entry_vpath_for(fs, &path) {
                Ok(path) => path,
                Err(error) => {
                    fail_batch!(results, vfsi_result::from_cause(&error, Some(index)), false)
                }
            };
            dirs.push(VfAttrs {
                file: FileOperand::from_path_buf(path),
                masks: AttrMask::MODE,
                mode: op.mode,
                ..VfAttrs::default()
            });
        }
        dispatch_unit_results(fs, "mkdir", results, |backend| backend.vmkdir_impl(&dirs))
    })
}

/// Remove a path array in one backend vector call.
///
/// # Safety
/// All pointers, buffers and callbacks must satisfy the module-level C
/// pointer contract for their documented lengths and the full call duration.
#[no_mangle]
pub unsafe extern "C" fn vfsi_removev(
    fs: *mut vfsi_fs,
    paths: *const *const c_char,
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
        let results = match unsafe { result_array(item_results, count) } {
            Ok(results) => results,
            Err(error) => return error,
        };
        if paths.is_null() {
            fail_batch!(results, vfsi_result::invalid(0, "null path array"), false);
        }
        // SAFETY: the C contract supplies count aligned, live array elements; mutable
        // arrays are exclusively borrowed for this call.
        let paths = unsafe { std::slice::from_raw_parts(paths, count) };
        let mut files = Vec::with_capacity(count);
        for (index, path) in paths.iter().enumerate() {
            // SAFETY: non-null C strings are NUL-terminated and readable throughout this
            // call, as required by the exported ABI.
            let Some(path) = (unsafe { cstr_path(*path) }) else {
                fail_batch!(results, vfsi_result::invalid(index, "null path"), false);
            };
            let path = match namespace_path(fs, &path) {
                Ok(path) => path,
                Err(error) => {
                    fail_batch!(results, vfsi_result::from_cause(&error, Some(index)), false)
                }
            };
            files.push(FileOperand::from_path_buf(path));
        }

        dispatch_unit_results(fs, "remove", results, |backend| {
            fs.cache
                .mutate(true, files.len(), || backend.vremove_impl(&files))
        })
    })
}

/// Rename a path-pair array in one backend vector call.
///
/// # Safety
/// All pointers, buffers and callbacks must satisfy the module-level C
/// pointer contract for their documented lengths and the full call duration.
#[no_mangle]
pub unsafe extern "C" fn vfsi_renamev(
    fs: *mut vfsi_fs,
    ops: *const vfsi_rename_op,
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
        let results = match unsafe { result_array(item_results, count) } {
            Ok(results) => results,
            Err(error) => return error,
        };
        if ops.is_null() {
            fail_batch!(
                results,
                vfsi_result::invalid(0, "null operation array"),
                false
            );
        }
        // SAFETY: the C contract supplies count aligned, live array elements; mutable
        // arrays are exclusively borrowed for this call.
        let ops = unsafe { std::slice::from_raw_parts(ops, count) };
        let mut pairs = Vec::with_capacity(count);
        for (index, op) in ops.iter().enumerate() {
            // SAFETY: non-null C strings are NUL-terminated and readable throughout this
            // call, as required by the exported ABI.
            let (Some(oldpath), Some(newpath)) = (unsafe { cstr_path(op.oldpath) }, unsafe {
                cstr_path(op.newpath)
            }) else {
                fail_batch!(results, vfsi_result::invalid(index, "null path"), false);
            };
            let (oldpath, newpath) = match rename_paths(fs, &oldpath, &newpath) {
                Ok(paths) => paths,
                Err(error) => {
                    fail_batch!(results, vfsi_result::from_cause(&error, Some(index)), false);
                }
            };
            pairs.push((
                FileOperand::from_path_buf(oldpath),
                FileOperand::from_path_buf(newpath),
            ));
        }

        dispatch_unit_results(fs, "rename", results, |backend| {
            fs.cache
                .mutate(true, pairs.len(), || backend.vrename_impl(&pairs))
        })
    })
}

/// Copy independent extent pairs in one backend vector call.
/// Submit a dependent copy separately after checking its predecessor's result.
///
/// # Safety
/// All pointers, buffers and callbacks must satisfy the module-level C
/// pointer contract for their documented lengths and the full call duration.
#[no_mangle]
pub unsafe extern "C" fn vfsi_copyv(
    fs: *mut vfsi_fs,
    ops: *const vfsi_copy_op,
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
        let results = match unsafe { result_array(item_results, count) } {
            Ok(results) => results,
            Err(error) => return error,
        };
        if ops.is_null() {
            fail_batch!(
                results,
                vfsi_result::invalid(0, "null operation array"),
                false
            );
        }
        let mut pairs = Vec::with_capacity(count);
        for index in 0..count {
            // SAFETY: each aligned C record has initialized inputs with
            // the exception of length, which is optional for a copy to EOF.
            let op = unsafe { ops.add(index) };
            // SAFETY: to_eof is a required initialized field.
            let Some(to_eof) = parse_c_bool(unsafe { (*op).to_eof }) else {
                fail_batch!(
                    results,
                    vfsi_result::invalid(index, "to_eof must be 0 or 1"),
                    false
                );
            };
            // SAFETY: non-null C strings are NUL-terminated and readable throughout this
            // call, as required by the exported ABI.
            let (Some(src), Some(dst)) = (unsafe { cstr_path((*op).src) }, unsafe {
                cstr_path((*op).dst)
            }) else {
                fail_batch!(results, vfsi_result::invalid(index, "null path"), false);
            };
            let (src, dst) = match file_vpath_for(fs, &src)
                .and_then(|src| file_vpath_for(fs, &dst).map(|dst| (src, dst)))
            {
                Ok(paths) => paths,
                Err(error) => {
                    fail_batch!(results, vfsi_result::from_cause(&error, Some(index)), false)
                }
            };
            // SAFETY: offsets are initialized, and length is read only for
            // a finite copy where the caller must supply it.
            pairs.push(unsafe {
                ExtentPair::from_os_paths(
                    &src,
                    (*op).src_offset,
                    &dst,
                    (*op).dst_offset,
                    (!to_eof).then(|| (*op).length),
                )
            });
        }

        dispatch_unit_results(fs, "copy", results, |backend| {
            fs.cache.mutate(true, pairs.len(), || {
                backend.vcopy_impl(&pairs, vfsi_sync::CopyOptions::new())
            })
        })
    })
}
