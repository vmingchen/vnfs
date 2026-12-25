//! C file-handle registration, opening, and closing.
use super::*;

fn insert_c_file(
    fs: &vfsi_fs,
    files: &mut std::collections::HashMap<i32, CFile>,
    file: CFile,
) -> Result<i32, (std::io::Error, CFile)> {
    for _ in 0..i32::MAX {
        let fd = loop {
            let current = fs.next_fd.load(Ordering::Relaxed);
            let next = current.checked_add(1).unwrap_or(1);
            if fs
                .next_fd
                .compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                break current;
            }
        };
        if let std::collections::hash_map::Entry::Vacant(entry) = files.entry(fd) {
            entry.insert(file);
            return Ok(fd);
        }
    }
    Err((std::io::Error::from_raw_os_error(libc::EMFILE), file))
}

fn open_path(fs: &vfsi_fs, path: &Path, mut flags: c_int) -> IoResult<(PathBuf, c_int)> {
    let mapped = vpath_for(fs, path)?;
    if path_requires_directory(path) {
        let mut backend = lock_or_io(&fs.fs)?;
        let attrs = backend.stat_impl(&mapped)?;
        if attrs.ftype != vfsi_sync::VfType::Directory {
            return Err(std::io::Error::from_raw_os_error(libc::ENOTDIR));
        }
        // NFS OPEN only supports regular files and cannot enforce O_DIRECTORY.
        if backend.nfs_minorversion().is_some()
            || flags & (libc::O_ACCMODE | libc::O_CREAT | libc::O_TRUNC) != libc::O_RDONLY
        {
            return Err(std::io::Error::from_raw_os_error(libc::EISDIR));
        }
        if backend.supports_directory_qualified_mutations() {
            // A qualifier makes the leaf an intermediate component. The
            // Linux local backend follows it with rooted directory lookup.
            flags &= !libc::O_NOFOLLOW;
        }
        flags |= libc::O_DIRECTORY;
    }
    Ok((mapped, flags))
}

fn open_impl(fs: &vfsi_fs, path: &std::path::Path, flags: c_int, mode: u32) -> IoResult<i32> {
    let (vpath, flags) = open_path(fs, path, flags)?;
    let destructive = flags & (libc::O_CREAT | libc::O_TRUNC) != 0;
    let file = CFile {
        file: {
            let mut backend = lock_or_io(&fs.fs)?;
            let file = fs
                .cache
                .mutate_one(destructive, || backend.open_raw_impl(&vpath, flags, mode))?;
            let finish = fs
                .cache
                .prepare(&mut **backend, std::slice::from_ref(&file), &[flags]);
            drop(backend);
            finish();
            file
        },
        append: flags & libc::O_APPEND != 0,
    };
    let (error, unregistered) = match lock_or_io(&fs.files) {
        Ok(mut files) => match insert_c_file(fs, &mut files, file) {
            Ok(fd) => return Ok(fd),
            Err(failure) => failure,
        },
        Err(error) => (error, file),
    };
    if let Ok(mut backend) = lock_or_io(&fs.fs) {
        fs.cache.forget(std::slice::from_ref(&unregistered.file));
        let _ = backend.close_impl(&unregistered.file);
    }
    Err(error)
}

/// Open a file and return a vfsi descriptor (`>= 0`), or a negative errno.
///
/// # Safety
/// All pointers, buffers and callbacks must satisfy the module-level C
/// pointer contract for their documented lengths and the full call duration.
#[no_mangle]
pub unsafe extern "C" fn vfsi_open(
    fs: *mut vfsi_fs,
    path: *const c_char,
    flags: c_int,
    mode: u32,
) -> c_int {
    ffi_guard!(-libc::EIO, {
        // SAFETY: non-null C strings are NUL-terminated and readable throughout this call,
        // as required by the exported ABI.
        // SAFETY: non-null inputs point to live, aligned ABI objects for this call;
        // mutable outputs are exclusive.
        let (Some(fs), Some(path)) = (unsafe { fs.as_ref() }, unsafe { cstr_path(path) }) else {
            return -libc::EINVAL;
        };
        match open_impl(fs, &path, flags, mode) {
            Ok(fd) => fd,
            Err(e) => -vf_code(&e),
        }
    })
}

fn close_impl(fs: &vfsi_fs, fd: i32) -> IoResult<()> {
    let _lease = fs
        .cache
        .leases
        .write()
        .map_err(|_| std::io::Error::other("close lease poisoned"))?;
    let file = lock_or_io(&fs.files)?
        .remove(&fd)
        .ok_or_else(|| std::io::Error::from_raw_os_error((ERR_EBADF) as i32))?;
    fs.cache.forget(std::slice::from_ref(&file.file));
    lock_or_io(&fs.fs)?.close_impl(&file.file)
}

/// Close a descriptor opened by [`vfsi_open`].
///
/// # Safety
/// All pointers, buffers and callbacks must satisfy the module-level C
/// pointer contract for their documented lengths and the full call duration.
#[no_mangle]
pub unsafe extern "C" fn vfsi_close(fs: *mut vfsi_fs, fd: c_int) -> c_int {
    ffi_guard!(libc::EIO, {
        // SAFETY: non-null inputs point to live, aligned ABI objects for this call;
        // mutable outputs are exclusive.
        let Some(fs) = (unsafe { fs.as_ref() }) else {
            return libc::EINVAL;
        };
        match close_impl(fs, fd) {
            Ok(()) => 0,
            Err(e) => vf_code(&e),
        }
    })
}

/// Open `count` files in one backend vector call. ABI-v2 functions remain
/// available; this and the other `*v` entry points use the uniform ABI-v3
/// overall and per-element result contract.
///
/// # Safety
/// All pointers, buffers and callbacks must satisfy the module-level C
/// pointer contract for their documented lengths and the full call duration.
#[no_mangle]
pub unsafe extern "C" fn vfsi_openv(
    fs: *mut vfsi_fs,
    ops: *mut vfsi_open_op,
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
        let mut paths = Vec::with_capacity(count);
        let mut flags = Vec::with_capacity(count);
        let mut modes = Vec::with_capacity(count);
        for index in 0..count {
            // SAFETY: the C array has count live elements with initialized
            // inputs. The output fd need not be initialized.
            let (path, open_flags, mode) = unsafe {
                let op = ops.add(index);
                (cstr_path((*op).path), (*op).flags, (*op).mode)
            };
            let Some(path) = path else {
                fail_batch!(results, vfsi_result::invalid(index, "null path"), false);
            };
            match open_path(fs, &path, open_flags) {
                Ok((path, open_flags)) => {
                    paths.push(path);
                    flags.push(open_flags);
                }
                Err(error) => {
                    fail_batch!(results, vfsi_result::from_cause(&error, Some(index)), false)
                }
            }
            modes.push(mode);
        }
        let refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
        let destructive = flags
            .iter()
            .any(|f| f & (libc::O_CREAT | libc::O_TRUNC) != 0);
        let open_flags = &flags;
        let opened = {
            let mut backend = match lock_or_io(&fs.fs) {
                Ok(backend) => backend,
                Err(error) => fail_batch!(results, vfsi_result::from_error(error), false),
            };
            if let Err(error) = backend.vopen_preflight_impl(&refs, &flags, &modes) {
                let failure = vfsi_result::from_error(error);
                fail_results(results, failure, false);
                return failure;
            }
            // The shared collector validates the count and handle identities
            // and closes confirmed handles on failure before returning.
            match catch_submitted(results, move || {
                let outcomes = fs.cache.mutate(destructive, refs.len(), || {
                    backend.vopen_raw_impl(&refs, open_flags, &modes)
                })?;
                let collected = vfsi_sync::backend::helpers::collect_raw_open_results(
                    &mut **backend,
                    count,
                    outcomes,
                );
                if let Ok(files) = &collected {
                    let finish = fs.cache.prepare(&mut **backend, files, open_flags);
                    drop(backend);
                    finish();
                }
                Ok(collected)
            }) {
                Ok(Ok(Ok(opened))) => opened,
                Err(failure) => return failure,
                Ok(Err(error)) => return vfsi_result::from_error(error),
                Ok(Ok(Err(error))) => {
                    let failure = vfsi_result::from_indexed(error);
                    fail_results(results, failure, true);
                    return failure;
                }
            }
        };
        let mut registered = Vec::with_capacity(count);
        let registration = (|| -> vfsi_core::VResult<()> {
            let mut files = lock_or_io(&fs.files).map_err(vfsi_core::IndexedError::unattributed)?;
            for (index, file) in opened.iter().enumerate() {
                let fd = insert_c_file(
                    fs,
                    &mut files,
                    CFile {
                        file: file.clone(),
                        append: flags[index] & libc::O_APPEND != 0,
                    },
                )
                .map_err(|(error, _)| vfsi_core::IndexedError::at(index, error))?;
                // SAFETY: index is inside the exclusive C output array.
                unsafe { std::ptr::addr_of_mut!((*ops.add(index)).fd).write(fd) };
                registered.push(fd);
            }
            Ok(())
        })();
        if let Err(error) = registration {
            if let Ok(mut files) = fs.files.lock() {
                for fd in registered {
                    files.remove(&fd);
                }
            }
            if let Ok(mut backend) = fs.fs.lock() {
                fs.cache.forget(&opened);
                let _ = backend.vclose_owned_impl(opened);
            }
            fail_batch!(results, vfsi_result::from_indexed(error), true);
        }
        complete_results(results);
        vfsi_result::success(count)
    })
}

/// Close a descriptor array in one backend vector call.
/// A successful retry can release the descriptor after an earlier failure
/// transferred remote cleanup to the backend's original session.
///
/// # Safety
/// All pointers, buffers and callbacks must satisfy the module-level C
/// pointer contract for their documented lengths and the full call duration.
#[no_mangle]
pub unsafe extern "C" fn vfsi_closev(
    fs: *mut vfsi_fs,
    fds: *const c_int,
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
        if fds.is_null() {
            fail_batch!(
                results,
                vfsi_result::invalid(0, "null descriptor array"),
                false
            );
        }
        // SAFETY: the C contract supplies count aligned, live array elements; mutable
        // arrays are exclusively borrowed for this call.
        let fds = unsafe { std::slice::from_raw_parts(fds, count) };
        let _lease = fs.cache.leases.write().unwrap();
        let files = {
            let table = match lock_or_io(&fs.files) {
                Ok(table) => table,
                Err(error) => fail_batch!(results, vfsi_result::from_error(error), false),
            };
            let mut files = Vec::with_capacity(count);
            for (index, fd) in fds.iter().enumerate() {
                let Some(file) = table.get(fd).cloned() else {
                    fail_batch!(
                        results,
                        vfsi_result::from_cause(
                            &std::io::Error::from_raw_os_error(ERR_EBADF as i32),
                            Some(index),
                        ),
                        false
                    );
                };
                files.push(file.file);
            }
            files
        };
        let mut backend = match lock_or_io(&fs.fs) {
            Ok(backend) => backend,
            Err(error) => fail_batch!(results, vfsi_result::from_error(error), false),
        };
        let (_backend, outcomes) = match catch_submitted(results, move || {
            fs.cache.forget(&files);
            let outcomes = backend.vclose_impl(&files);
            (backend, outcomes)
        }) {
            Ok(completed) => completed,
            Err(failure) => return failure,
        };
        let mut table = fs.files.lock().ok();
        unit_results("close", results, outcomes, |index| {
            if let Some(table) = &mut table {
                table.remove(&fds[index]);
            }
        })
    })
}
