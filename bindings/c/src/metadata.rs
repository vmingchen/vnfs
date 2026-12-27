//! C metadata queries, updates, and attribute projection.
use super::*;

pub(super) fn attrs_from_metadata(metadata: &vfsi_sync::Attrs) -> vfsi_attrs {
    fn time(value: Option<std::time::SystemTime>) -> (i64, u32) {
        value
            .and_then(|time| vfsi_core::internal::system_time_parts(time).ok())
            .unwrap_or_default()
    }
    let (atime_sec, atime_nsec) = time(metadata.accessed());
    let (mtime_sec, mtime_nsec) = time(metadata.modified());
    let (ctime_sec, ctime_nsec) = time(metadata.changed());
    vfsi_attrs {
        struct_size: std::mem::size_of::<vfsi_attrs>() as u32,
        abi_version: VFSI_ABI_VERSION,
        returned: (metadata.present_mask() & mask()).bits(),
        ftype: vfsi_sync::file_type_to_nfs(&metadata.file_type()),
        mode: metadata.mode().unwrap_or_default() & 0o7777,
        size: metadata.len().unwrap_or_default(),
        nlink: metadata.nlink().unwrap_or_default(),
        fileid: metadata.file_id().unwrap_or_default(),
        blocks: metadata.blocks().unwrap_or_default(),
        uid: metadata.uid().unwrap_or_default(),
        gid: metadata.gid().unwrap_or_default(),
        atime_sec,
        atime_nsec,
        mtime_sec,
        mtime_nsec,
        ctime_sec,
        ctime_nsec,
    }
}

fn stat_impl(fs: &vfsi_fs, path: &std::path::Path) -> IoResult<VfAttrs> {
    let vpath = vpath_for(fs, path)?;
    let mut attrs = VfAttrs {
        file: FileOperand::from_path_buf(vpath),
        masks: mask(),
        ..VfAttrs::default()
    };
    vfsi_sync::internal::collect_vec_result(
        lock_or_io(&fs.fs)?.vgetattrs_impl(std::slice::from_mut(&mut attrs)),
        1,
    )
    .map_err(vfsi_core::IndexedError::into_cause)?;
    if !attrs.returned.contains(mask()) {
        return Err(std::io::Error::from_raw_os_error(libc::ENOTSUP));
    }
    if path_requires_directory(path) && attrs.ftype != vfsi_sync::VfType::Directory {
        return Err(std::io::Error::from_raw_os_error(libc::ENOTDIR));
    }
    Ok(attrs)
}

/// Stat `path`, following a final symlink.
///
/// # Safety
/// All pointers, buffers and callbacks must satisfy the module-level C
/// pointer contract for their documented lengths and the full call duration.
#[no_mangle]
pub unsafe extern "C" fn vfsi_stat(
    fs: *mut vfsi_fs,
    path: *const c_char,
    out: *mut vfsi_attrs,
) -> c_int {
    ffi_guard!(libc::EIO, {
        // SAFETY: non-null C strings are NUL-terminated and readable throughout this call,
        // as required by the exported ABI.
        // SAFETY: non-null inputs point to live, aligned ABI objects for this call;
        // mutable outputs are exclusive.
        let (Some(fs), Some(path), false) = (
            unsafe { fs.as_ref() },
            unsafe { cstr_path(path) },
            out.is_null(),
        ) else {
            return libc::EINVAL;
        };
        match stat_impl(fs, &path) {
            Ok(a) => {
                // SAFETY: out is non-null, aligned and exclusively writable.
                // Raw initialization permits uninitialized C output storage.
                unsafe { out.write(vfsi_attrs::from_vf(&a)) };
                0
            }
            Err(e) => vf_code(&e),
        }
    })
}

/// Stat a path array in one backend vector call.
///
/// # Safety
/// All pointers, buffers and callbacks must satisfy the module-level C
/// pointer contract for their documented lengths and the full call duration.
#[no_mangle]
pub unsafe extern "C" fn vfsi_statv(
    fs: *mut vfsi_fs,
    ops: *mut vfsi_stat_op,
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
        let mut attrs = Vec::with_capacity(count);
        let mut targets = Vec::with_capacity(count);
        for index in 0..count {
            // SAFETY: only path is an initialized input. Its non-null C
            // string remains readable throughout the call.
            let Some(path) = (unsafe { cstr_path((*ops.add(index)).path) }) else {
                fail_batch!(results, vfsi_result::invalid(index, "null path"), false);
            };
            let directory_only = path_requires_directory(&path);
            let path = match vpath_for(fs, &path) {
                Ok(path) => path,
                Err(error) => {
                    fail_batch!(results, vfsi_result::from_cause(&error, Some(index)), false)
                }
            };
            let file = FileOperand::from_path_buf(path);
            targets.push((file.clone(), directory_only));
            attrs.push(VfAttrs {
                file,
                masks: mask(),
                ..VfAttrs::default()
            });
        }
        let mut backend = match lock_or_io(&fs.fs) {
            Ok(backend) => backend,
            Err(error) => fail_batch!(results, vfsi_result::from_error(error), false),
        };
        let attrs_ref = &mut attrs;
        let outcomes = match catch_submitted(results, move || backend.vgetattrs_impl(attrs_ref)) {
            Ok(Ok(outcomes)) => outcomes,
            Ok(Err(error)) => fail_batch!(results, vfsi_result::from_error(error), false),
            Err(failure) => return failure,
        };
        let empty = vfsi_attrs::from_vf(&VfAttrs::default());
        for index in 0..count {
            // SAFETY: attrs is exclusive writable output, possibly uninitialized.
            unsafe { std::ptr::addr_of_mut!((*ops.add(index)).attrs).write(empty) };
        }
        if outcomes.len() <= count
            && outcomes
                .iter()
                .zip(&attrs)
                .zip(&targets)
                .any(|((outcome, attrs), (target, _))| outcome.is_ok() && attrs.file != *target)
        {
            fail_batch!(
                results,
                vfsi_result::from_error(invalid_backend_reply("stat reply target mismatch")),
                true
            );
        }
        let outcomes = if outcomes.len() <= count {
            outcomes
                .into_iter()
                .zip(&attrs)
                .zip(&targets)
                .map(|((outcome, attrs), (_, directory_only))| {
                    outcome.and_then(|()| {
                        if *directory_only && attrs.ftype != vfsi_sync::VfType::Directory {
                            return Err(vfsi_sync::OpError::failed(
                                std::io::Error::from_raw_os_error(libc::ENOTDIR),
                                None,
                            ));
                        }
                        if attrs.returned.contains(mask()) {
                            Ok(())
                        } else {
                            let cause = vfsi_core::internal::errors::with_message(
                                std::io::Error::from_raw_os_error(libc::ENOTSUP),
                                "backend omitted requested stat attributes",
                            );
                            Err(vfsi_sync::OpError::failed(cause, None))
                        }
                    })
                })
                .collect()
        } else {
            outcomes
        };
        unit_results("stat", results, Ok(outcomes), |index| {
            // SAFETY: unit_results only visits slots inside the C output array.
            unsafe {
                std::ptr::addr_of_mut!((*ops.add(index)).attrs)
                    .write(vfsi_attrs::from_vf(&attrs[index]));
            }
        })
    })
}

/// Set selected attributes for a path array in one backend vector call.
///
/// # Safety
/// All pointers, buffers and callbacks must satisfy the module-level C
/// pointer contract for their documented lengths and the full call duration.
#[no_mangle]
pub unsafe extern "C" fn vfsi_setattrv(
    fs: *mut vfsi_fs,
    ops: *const vfsi_setattr_op,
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
        let mut attrs = Vec::with_capacity(count);
        for index in 0..count {
            // SAFETY: the caller supplies count aligned records. The path
            // and mask are initialized, while unselected values may be unset.
            let op = unsafe { ops.add(index) };
            // SAFETY: path points to a C string readable through the call.
            let Some(path) = (unsafe { cstr_path((*op).path) }) else {
                fail_batch!(results, vfsi_result::invalid(index, "null path"), false);
            };
            let path = match vpath_for(fs, &path).and_then(|mapped| {
                if path_requires_directory(&path) {
                    return Err(std::io::Error::from_raw_os_error(libc::ENOTSUP));
                }
                Ok(mapped)
            }) {
                Ok(path) => path,
                Err(error) => {
                    fail_batch!(results, vfsi_result::from_cause(&error, Some(index)), false)
                }
            };
            // SAFETY: mask is an initialized input.
            let Some(masks) = AttrMask::from_bits(unsafe { (*op).mask }).filter(|masks| {
                masks
                    .difference(AttrMask::MODE | AttrMask::SIZE | AttrMask::ATIME | AttrMask::MTIME)
                    .is_empty()
            }) else {
                fail_batch!(
                    results,
                    vfsi_result::invalid(
                        index,
                        "attribute mask has no value field in vfsi_setattr_op"
                    ),
                    false
                );
            };
            let mut attr = VfAttrs {
                file: FileOperand::from_path_buf(path),
                masks,
                ..VfAttrs::default()
            };
            // SAFETY: every accessed value is required by its selected mask bit.
            unsafe {
                if masks.contains(AttrMask::MODE) {
                    attr.mode = (*op).mode;
                }
                if masks.contains(AttrMask::SIZE) {
                    attr.size = (*op).size;
                }
                if masks.contains(AttrMask::ATIME) {
                    attr.atime_sec = (*op).atime_sec;
                    attr.atime_nsec = (*op).atime_nsec;
                }
                if masks.contains(AttrMask::MTIME) {
                    attr.mtime_sec = (*op).mtime_sec;
                    attr.mtime_nsec = (*op).mtime_nsec;
                }
            }
            attrs.push(attr);
        }
        dispatch_unit_results(fs, "setattrs", results, |backend| {
            backend.vsetattrs_raw_impl(&attrs)
        })
    })
}

#[cfg(all(test, target_os = "linux", target_pointer_width = "64"))]
#[test]
fn walk_projection_preserves_the_earliest_representable_timestamp() {
    let metadata = vfsi_core::metadata_from_attrs(VfAttrs {
        returned: AttrMask::MTIME,
        mtime_sec: i64::MIN,
        ..Default::default()
    });
    assert!(metadata.modified().is_some());
    let attrs = attrs_from_metadata(&metadata);
    assert_eq!((attrs.mtime_sec, attrs.mtime_nsec), (i64::MIN, 0));
}
