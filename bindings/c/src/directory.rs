//! Optional retained child cursors for application-owned directory frontiers.
use super::listing::{
    deliver_listing, plan_directories, retain_listing_entry, ListingBudget, ListingNames,
};
use super::*;
use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use vfsi_sync::DirPageCursor;

/// Maximum number of directory operands in one retained-cursor cohort.
pub const VFSI_DIRECTORY_COHORT_MAX: u32 = 32;

/// Opaque, uniquely owned directory seed. Free unused seeds with
/// vfsi_dir_cursor_free. Seeds preserve native parent identity when supported.
pub struct vfsi_dir_cursor {
    owner: Arc<()>,
    path: PathBuf,
    state: Option<DirPageCursor>,
}

/// Request a borrowed identity with each row.
pub const VFSI_LIST_IDENTITIES: u32 = 1;
/// Transfer child directory seeds for later descent.
pub const VFSI_LIST_CHILDREN: u32 = 2;
pub type vfsi_vvisit_cb = Option<
    unsafe extern "C" fn(
        usize,
        *const c_char,
        *const c_char,
        *const vfsi_attrs,
        *const vfsi_object_id,
        *mut vfsi_dir_cursor,
        *mut c_void,
    ) -> bool,
>;

/// Free a child cursor not submitted for descent. Null is accepted. This
/// performs no directory enumeration and does not need a live filesystem.
///
/// # Safety
/// A non-null cursor must be uniquely owned and originate from this API.
#[no_mangle]
pub unsafe extern "C" fn vfsi_dir_cursor_free(cursor: *mut vfsi_dir_cursor) {
    ffi_guard!((), {
        if !cursor.is_null() {
            // SAFETY: the caller transfers one live, uniquely owned cursor.
            drop(unsafe { Box::from_raw(cursor) });
        }
    })
}

/// One row borrowed from a complete listing. Name and optional identity
/// expire when the listing is freed. Transfer a child by clearing its slot.
#[repr(C)]
pub struct vfsi_entry {
    pub name: *const c_char,
    pub name_len: usize,
    pub attrs: vfsi_attrs,
    pub identity: *const vfsi_object_id,
    pub cursor: *mut vfsi_dir_cursor,
}

/// Opaque backing storage for one directory.
#[derive(Default)]
pub struct vfsi_listing_storage {
    entries: Vec<vfsi_entry>,
    names: ListingNames,
    ids: Vec<vfsi_object_id>,
    path_bytes: usize,
}
impl Drop for vfsi_listing_storage {
    fn drop(&mut self) {
        for row in &self.entries {
            if !row.cursor.is_null() {
                // SAFETY: each cursor originated from Box::into_raw and remains
                // uniquely owned by this row until its pointer is taken.
                drop(unsafe { Box::from_raw(row.cursor) });
            }
        }
    }
}

/// Independently owned shallow listing. Do not copy or mutate except to
/// take a cursor. A successful empty listing also owns storage.
#[repr(C)]
#[derive(Default, Clone, Copy)]
pub struct vfsi_listing {
    pub entries: *mut vfsi_entry,
    pub count: usize,
    pub path_bytes: usize,
    pub storage: *mut vfsi_listing_storage,
}

/// Release the listing and all untaken cursors. Clears the supplied slot.
///
/// # Safety
/// Supply null, a zeroed slot or an exclusively owned output of vfsi_vlist.
#[no_mangle]
pub unsafe extern "C" fn vfsi_listing_free(list: *mut vfsi_listing) {
    ffi_guard!((), {
        // SAFETY: the caller provides an exclusive live slot or null.
        if let Some(list) = unsafe { list.as_mut() } {
            let storage = std::mem::take(list).storage;
            if !storage.is_null() {
                // SAFETY: the slot was the unique owner of this boxed directory.
                drop(unsafe { Box::from_raw(storage) });
            }
        }
    })
}

/// List up to VFSI_DIRECTORY_COHORT_MAX directories in input order. Results
/// are all-or-nothing and independently releasable with vfsi_listing_free.
/// Supply an array of null seeds for fresh operands. Seed ownership, flags
/// and aggregate limits match vfsi_vvisit. A zero count accepts null arrays.
/// path_bytes sums original directory and entry names including separators.
///
/// # Safety
/// Supply a live fs, readable options, count NUL-terminated paths and disjoint
/// writable arrays of count cursor and output slots. Each non-null cursor must
/// belong to this fs and operand. Release previous results before reusing slots.
#[no_mangle]
pub unsafe extern "C" fn vfsi_vlist(
    fs: *mut vfsi_fs,
    dirs: *const *const c_char,
    cursors: *mut *mut vfsi_dir_cursor,
    count: usize,
    options: *const vfsi_listing_options,
    flags: u32,
    out: *mut vfsi_listing,
) -> c_int {
    ffi_guard!(libc::EIO, {
        if count > VFSI_DIRECTORY_COHORT_MAX as usize || (count != 0 && out.is_null()) {
            return libc::EINVAL;
        }
        if count == 0 {
            return 0;
        }
        // SAFETY: validated non-null, count bounded by the cohort limit.
        let output = unsafe { initialized_output_slice(out, count, |_| vfsi_listing::default()) };
        if flags & !(VFSI_LIST_CHILDREN | VFSI_LIST_IDENTITIES) != 0 {
            return libc::EINVAL;
        }
        // SAFETY: the caller grants valid inputs for this synchronous listing.
        unsafe {
            cursor_snapshot(flags, fs, dirs, cursors, count, options, |_, groups| {
                for (slot, mut group) in output.iter_mut().zip(groups) {
                    slot.entries = group.entries.as_mut_ptr();
                    slot.path_bytes = group.path_bytes;
                    slot.count = group.entries.len();
                    slot.storage = Box::into_raw(Box::new(group));
                }
            })
        }
    })
}

/// Complete bounded shallow listings for an application-owned frontier.
/// Null cursor slots start fresh directory operands. Non-null slots must be
/// unique child seeds returned by this function for the same filesystem handle
/// and original path. After input validation, ALL slots are consumed and set to null,
/// including on listing failure. Invalid inputs leave the slots unchanged.
///
/// Native child seeds survive between calls. Page continuations stay on the
/// same backend cursor while each cohort is collected, without reopening
/// ancestor paths.
/// Path-based child fallbacks require no-follow resolution. Initial roots use
/// ordinary shallow-listing resolution. All rows/attributes are validated
/// before any callback, with shared entry/path quotas from options.
///
/// Every non-null child passed to the callback transfers ownership to it,
/// including when it returns false. Retain admitted directories for later
/// descent; free excluded/unused children. Undelivered children are freed by
/// this function. The callback runs outside backend locks.
/// For cursor listings, rows are grouped in operand order. False stops the
/// entire cohort successfully, with stopped status even for empty directories.
/// Pass null cursors for path-only listings (duplicates count towards quotas).
/// Supply a writable array of at most VFSI_DIRECTORY_COHORT_MAX slots to use
/// or request seeds. Flags independently request identities and child seeds.
/// Unrequested callback fields are null. Missing required attributes or
/// identities fail before any callback.
///
/// # Safety
/// Supply a live fs, readable options and count NUL-terminated directory
/// strings in dirs, count exclusive results and, if non-null, count exclusive
/// cursor slots. Do not mutate arrays or release fs during callbacks. Borrowed
/// paths, names, attributes and identities expire on callback return.
#[no_mangle]
pub unsafe extern "C" fn vfsi_vvisit(
    fs: *mut vfsi_fs,
    dirs: *const *const c_char,
    cursors: *mut *mut vfsi_dir_cursor,
    count: usize,
    options: *const vfsi_listing_options,
    flags: u32,
    cb: vfsi_vvisit_cb,
    userdata: *mut c_void,
    results: *mut vfsi_listing_result,
) -> c_int {
    let Some(cb) = cb else { return libc::EINVAL };
    if flags & !(VFSI_LIST_IDENTITIES | VFSI_LIST_CHILDREN) != 0
        || (cursors.is_null() && flags & VFSI_LIST_CHILDREN != 0)
    {
        return libc::EINVAL;
    }
    // SAFETY: forwards the caller-owned pointer and ownership contract.
    unsafe {
        if cursors.is_null() {
            return listing::listdirs_snapshot(
                fs,
                dirs,
                count,
                options,
                flags & VFSI_LIST_IDENTITIES != 0,
                |i, d, n, a, id| {
                    cb(
                        i,
                        d,
                        n,
                        a,
                        id.map_or(std::ptr::null(), |x| x),
                        std::ptr::null_mut(),
                        userdata,
                    )
                },
                results,
            );
        }
        if count > VFSI_DIRECTORY_COHORT_MAX as usize || (count != 0 && results.is_null()) {
            return libc::EINVAL;
        }
        if count == 0 {
            return 0;
        }
        let results = initialized_output_slice(results, count, |_| vfsi_listing_result::default());
        cursor_snapshot(
            flags,
            fs,
            dirs,
            cursors,
            count,
            options,
            |dirs, mut groups| {
                deliver_listing(
                    results,
                    groups
                        .iter_mut()
                        .enumerate()
                        .flat_map(|(i, group)| group.entries.iter_mut().map(move |row| (i, row))),
                    |i, row| {
                        let child = std::mem::replace(&mut row.cursor, std::ptr::null_mut());
                        cb(
                            i,
                            dirs[i].as_ptr(),
                            row.name,
                            &row.attrs,
                            row.identity,
                            child,
                            userdata,
                        )
                    },
                );
            },
        )
    }
}

#[allow(clippy::too_many_arguments)] // Mirrors the public vvisit inputs.
unsafe fn cursor_snapshot(
    flags: u32,
    fs: *mut vfsi_fs,
    dirs: *const *const c_char,
    cursors: *mut *mut vfsi_dir_cursor,
    count: usize,
    options: *const vfsi_listing_options,
    deliver: impl FnOnce(&[&CStr], Vec<vfsi_listing_storage>),
) -> c_int {
    ffi_guard!(libc::EIO, {
        // SAFETY: non-null pointers satisfy the documented C pointer contract.
        let (Some(fs), Some(options)) = (unsafe { fs.as_ref() }, unsafe { options.as_ref() })
        else {
            return libc::EINVAL;
        };
        if count == 0 {
            return 0;
        }
        if count > VFSI_DIRECTORY_COHORT_MAX as usize || dirs.is_null() || cursors.is_null() {
            return libc::EINVAL;
        }
        let Some(fields) = AttrMask::from_bits(options.attributes) else {
            return libc::EINVAL;
        };
        let required = fields;
        let fields = match options.requested(required) {
            Ok(fields) => fields,
            Err(code) => return code,
        } | if flags & VFSI_LIST_IDENTITIES != 0 {
            AttrMask::identity()
        } else {
            AttrMask::empty()
        };
        // SAFETY: inputs are readable and immutable for the full exported call.
        let plan = match unsafe { plan_directories(fs, dirs, count) } {
            Ok(plan) => plan,
            Err(code) => return code,
        };
        let paths = &plan.paths;
        let mut seen = HashSet::new();
        for (index, mapped) in paths.iter().enumerate() {
            // SAFETY: the caller provides count live cursor slots.
            let cursor = unsafe { *cursors.add(index) };
            if !cursor.is_null() {
                if !seen.insert(cursor as usize) {
                    return libc::EINVAL;
                }
                // SAFETY: non-null cursor pointers must originate from this API.
                let cursor = unsafe { &*cursor };
                if !Arc::ptr_eq(&cursor.owner, &fs.cursor_owner) || cursor.path != *mapped {
                    return libc::EINVAL;
                }
            }
        }
        let mut pending = VecDeque::new();
        for index in 0..count {
            // SAFETY: validation established unique, live cursor ownership;
            // each array element is consumed exactly once and cleared.
            let raw = unsafe { std::mem::replace(&mut *cursors.add(index), std::ptr::null_mut()) };
            let state = if raw.is_null() {
                None
            } else {
                // SAFETY: preflight checked unique ownership; the input slot is now null.
                unsafe { Box::from_raw(raw) }.state.take()
            };
            let policy = if raw.is_null() {
                vfsi_sync::backend::DirectorySymlinkPolicy::Follow
            } else {
                vfsi_sync::backend::DirectorySymlinkPolicy::NoFollow
            };
            pending.push_back((index, state, policy));
        }
        let snapshot = (|| -> IoResult<Vec<vfsi_listing_storage>> {
            let mut backend = lock_or_io(&fs.fs)?;
            let width = backend
                .directory_page_batch_size()
                .clamp(1, VFSI_DIRECTORY_COHORT_MAX as usize);
            let mut groups: Vec<vfsi_listing_storage> =
                (0..count).map(|_| Default::default()).collect();
            let mut budget = ListingBudget::new(options);
            let mut indices = Vec::with_capacity(width.min(count));
            let mut refs = Vec::with_capacity(width.min(count));
            while let Some(&(_, _, policy)) = pending.front() {
                indices.clear();
                refs.clear();
                let mut states = Vec::with_capacity(width.min(pending.len()));
                while states.len() < width && pending.front().is_some_and(|(_, _, p)| *p == policy)
                {
                    let (index, state, _) = pending.pop_front().expect("pending front exists");
                    indices.push(index);
                    refs.push(paths[index].as_path());
                    states.push(state);
                }
                let probe = budget.probe();
                let page_size = probe.clamp(1, 256);
                let pages = vfsi_sync::internal::collect_vec_result(
                    backend.vlistdir_pages_impl(&refs, fields, states, page_size, probe, policy),
                    refs.len(),
                )
                .map_err(vfsi_core::IndexedError::into_cause)?;
                for (&index, (attrs, next, children)) in indices.iter().zip(pages) {
                    if children.len() != attrs.len()
                        || attrs.len() > page_size
                        || (attrs.is_empty() && next.is_some())
                    {
                        return Err(vfsi_core::internal::errors::invalid_reply(
                            "invalid cohort directory page progress",
                        ));
                    }
                    for (attrs, child) in attrs.into_iter().zip(children) {
                        let path = attrs.file.path().ok_or_else(|| {
                            vfsi_core::internal::errors::invalid_reply("missing cohort entry path")
                        })?;
                        if path.parent() != Some(paths[index].as_path())
                            || (child.is_some() && attrs.ftype != vfsi_sync::VfType::Directory)
                        {
                            return Err(vfsi_core::internal::errors::invalid_reply(
                                "invalid cohort child path or cursor",
                            ));
                        }
                        budget.charge(Some(path), 1)?;
                        let group = &mut groups[index];
                        let (projected, name) =
                            retain_listing_entry(&attrs, required, &mut group.names)?;
                        let name_len = path
                            .file_name()
                            .ok_or(std::io::ErrorKind::InvalidData)?
                            .len();
                        let parent = plan.originals[index].to_bytes();
                        group.path_bytes = group
                            .path_bytes
                            .checked_add(
                                parent.len()
                                    + usize::from(!parent.is_empty() && !parent.ends_with(b"/"))
                                    + name_len,
                            )
                            .ok_or(std::io::ErrorKind::FileTooLarge)?;
                        if flags & VFSI_LIST_IDENTITIES != 0 {
                            group
                                .ids
                                .push(vfsi_object_id::from_attrs(fs.namespace_id, &attrs)?);
                        }
                        let child = (flags & VFSI_LIST_CHILDREN != 0
                            && attrs.ftype == vfsi_sync::VfType::Directory)
                            .then(|| {
                                Box::new(vfsi_dir_cursor {
                                    owner: Arc::clone(&fs.cursor_owner),
                                    path: path.to_path_buf(),
                                    state: child,
                                })
                            });
                        group.entries.push(vfsi_entry {
                            name: group.names.as_ptr(name),
                            name_len,
                            attrs: projected,
                            cursor: child.map_or(std::ptr::null_mut(), Box::into_raw),
                            identity: std::ptr::null(),
                        });
                    }
                    if let Some(next) = next {
                        pending.push_back((index, Some(next), policy));
                    }
                }
            }
            for group in &mut groups {
                for (entry, id) in group.entries.iter_mut().zip(&group.ids) {
                    entry.identity = id;
                }
            }
            Ok(groups)
        })();
        match snapshot {
            Ok(groups) => deliver(&plan.originals, groups),
            Err(error) => return vf_code(&error),
        }
        0
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use vfsi_sync::backend::{HandleBackend, VectorBackend};

    #[derive(Default)]
    struct Rows {
        names: Vec<(usize, Vec<u8>)>,
        ids: Vec<vfsi_object_id>,
        children: Vec<(CString, *mut vfsi_dir_cursor)>,
        fs: *mut vfsi_fs,
        stop_after: Option<usize>,
        capabilities: u64,
    }
    impl Drop for Rows {
        fn drop(&mut self) {
            for (_, cursor) in self.children.drain(..) {
                // SAFETY: this fixture uniquely owns the cursor transferred by the callback.
                unsafe { vfsi_dir_cursor_free(cursor) };
            }
        }
    }
    unsafe extern "C" fn collect(
        index: usize,
        dir: *const c_char,
        name: *const c_char,
        _: *const vfsi_attrs,
        _: *const vfsi_object_id,
        child: *mut vfsi_dir_cursor,
        data: *mut c_void,
    ) -> bool {
        // SAFETY: run supplies exclusive Rows storage for the whole callback.
        let rows = unsafe { &mut *data.cast::<Rows>() };
        // SAFETY: run keeps this filesystem handle live during callbacks.
        rows.capabilities = unsafe { vfsi_capabilities(rows.fs) };
        // SAFETY: the listing callback supplies a readable C string for this invocation.
        let name = unsafe { CStr::from_ptr(name) }.to_bytes();
        rows.names.push((index, name.to_vec()));
        if !child.is_null() {
            // SAFETY: the listing callback supplies a readable C string for this invocation.
            let mut path = unsafe { CStr::from_ptr(dir) }.to_bytes().to_vec();
            if !path.ends_with(b"/") {
                path.push(b'/');
            }
            path.extend_from_slice(name);
            rows.children.push((CString::new(path).unwrap(), child));
        }
        rows.stop_after.is_none_or(|stop| rows.names.len() < stop)
    }
    unsafe extern "C" fn collect_ids(
        index: usize,
        dir: *const c_char,
        name: *const c_char,
        attrs: *const vfsi_attrs,
        id: *const vfsi_object_id,
        child: *mut vfsi_dir_cursor,
        data: *mut c_void,
    ) -> bool {
        // SAFETY: the API borrows initialized identity/attribute outputs for this call.
        let (id, attrs) = unsafe { (&*id, &*attrs) };
        assert_eq!(id.version, VFSI_OBJECT_ID_VERSION);
        assert_ne!(id.namespace_id, 0);
        assert_eq!(id.fileid, attrs.fileid);
        // SAFETY: run_kind owns the exclusive callback data.
        unsafe { &mut *data.cast::<Rows>() }.ids.push(*id);
        // SAFETY: forwarding the API's borrowed inputs and uniquely owned child.
        unsafe { collect(index, dir, name, attrs, std::ptr::null(), child, data) }
    }
    fn options(max_entries: usize, max_path_bytes: usize) -> vfsi_listing_options {
        vfsi_listing_options {
            optional_attributes: 0,
            max_entries,
            max_path_bytes,
            attributes: VFSI_ATTR_MODE | VFSI_ATTR_SIZE,
        }
    }
    fn local(root: &Path) -> *mut vfsi_fs {
        make_fs(
            Box::new(vfsi_posix::backend(root).unwrap()),
            PathBuf::from("/mount"),
            PathBuf::from("/"),
        )
    }
    #[test]
    fn owned_directories_keep_names_and_ids_until_individual_release() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("empty")).unwrap();
        std::fs::create_dir(root.path().join("full")).unwrap();
        for i in 0..300 {
            std::fs::create_dir(root.path().join(format!("full/subdir-{i:04}"))).unwrap();
        }
        let fs = local(root.path());
        let dirs = [c"/mount/empty".as_ptr(), c"/mount/full".as_ptr()];
        let mut seeds = [std::ptr::null_mut(); 2];
        let mut out = [vfsi_listing::default(); 2];
        let paths = [
            CString::new("/mount/full").unwrap(),
            CString::new("/mount/full").unwrap(),
        ];
        let mut visited = Rows::default();
        visited.fs = fs;
        let (rc, _) = run(
            fs,
            &paths,
            &mut seeds,
            options(600, usize::MAX),
            &mut visited,
        );
        assert_eq!(rc, 0);
        assert_eq!(visited.names.len(), 600);
        assert!(visited
            .names
            .iter()
            .enumerate()
            .all(|(i, (index, _))| *index == i / 300));
        drop(visited);
        let flags = VFSI_LIST_CHILDREN | VFSI_LIST_IDENTITIES;
        // SAFETY: Both arrays contain two slots and all borrowed rows stay
        // within their listing lifetime. One child is moved out before free.
        unsafe {
            assert_eq!(
                vfsi_vlist(
                    fs,
                    dirs.as_ptr(),
                    seeds.as_mut_ptr(),
                    2,
                    &options(299, usize::MAX),
                    flags,
                    out.as_mut_ptr()
                ),
                libc::EFBIG
            );
            assert!(out.iter().all(|s| s.storage.is_null()));
            assert_eq!(
                vfsi_vlist(
                    fs,
                    dirs.as_ptr(),
                    seeds.as_mut_ptr(),
                    2,
                    &options(300, usize::MAX),
                    flags,
                    out.as_mut_ptr()
                ),
                0
            );
            assert_eq!(out[0].count, 0);
            assert!(!out[0].storage.is_null());
            vfsi_listing_free(&mut out[0]);
            assert_eq!(out[1].count, 300);
            assert_eq!(out[1].path_bytes, 300 * b"/mount/full/subdir-0000".len());
            let rows = std::slice::from_raw_parts_mut(out[1].entries, 300);
            for row in rows.iter() {
                let name = CStr::from_ptr(row.name).to_bytes();
                assert_eq!(name.len(), row.name_len);
                assert!(name.starts_with(b"subdir-"));
                assert_eq!((*row.identity).fileid, row.attrs.fileid);
            }
            let cursor = std::mem::replace(&mut rows[0].cursor, std::ptr::null_mut());
            assert!(!cursor.is_null());
            vfsi_listing_free(&mut out[1]);
            vfsi_listing_free(&mut out[1]);
            vfsi_free(fs);
            vfsi_dir_cursor_free(cursor);
        }
    }

    fn run(
        fs: *mut vfsi_fs,
        paths: &[CString],
        cursors: &mut [*mut vfsi_dir_cursor],
        options: vfsi_listing_options,
        rows: &mut Rows,
    ) -> (c_int, Vec<vfsi_listing_result>) {
        run_kind(fs, paths, cursors, options, rows, false)
    }
    fn run_kind(
        fs: *mut vfsi_fs,
        paths: &[CString],
        cursors: &mut [*mut vfsi_dir_cursor],
        options: vfsi_listing_options,
        rows: &mut Rows,
        identities: bool,
    ) -> (c_int, Vec<vfsi_listing_result>) {
        let pointers: Vec<_> = paths.iter().map(|path| path.as_ptr()).collect();
        let mut results = vec![
            vfsi_listing_result {
                completion: 7,
                delivered: 99
            };
            paths.len()
        ];
        rows.fs = fs;
        // SAFETY: the fixture owns the live handle, paths, cursor slots, and result storage.
        let status = unsafe {
            if identities {
                vfsi_vvisit(
                    fs,
                    pointers.as_ptr(),
                    cursors.as_mut_ptr(),
                    paths.len(),
                    &options,
                    VFSI_LIST_CHILDREN | VFSI_LIST_IDENTITIES,
                    Some(collect_ids),
                    rows as *mut _ as *mut c_void,
                    results.as_mut_ptr(),
                )
            } else {
                vfsi_vvisit(
                    fs,
                    pointers.as_ptr(),
                    cursors.as_mut_ptr(),
                    paths.len(),
                    &options,
                    VFSI_LIST_CHILDREN,
                    Some(collect),
                    rows as *mut _ as *mut c_void,
                    results.as_mut_ptr(),
                )
            }
        };
        (status, results)
    }
    fn seed(fs: *mut vfsi_fs, path: &str) -> *mut vfsi_dir_cursor {
        Box::into_raw(Box::new(vfsi_dir_cursor {
            // SAFETY: the fixture keeps this filesystem handle live for this borrow.
            owner: Arc::clone(&unsafe { &*fs }.cursor_owner),
            path: PathBuf::from(path),
            state: None,
        }))
    }

    #[test]
    fn cohort_cursors_page_preserve_indices_bytes_and_unlocked_callbacks() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("root/child")).unwrap();
        std::fs::create_dir(root.path().join("empty")).unwrap();
        std::fs::write(root.path().join("root/child/leaf"), b"x").unwrap();
        for i in 0..300 {
            std::fs::write(root.path().join(format!("root/f-{i}")), b"").unwrap();
        }
        std::fs::write(
            root.path()
                .join(OsString::from_vec(b"root/raw-\xff".to_vec())),
            b"",
        )
        .unwrap();
        let fs = local(root.path());
        let mut rows = Rows::default();
        let (status, results) = run(
            fs,
            &[
                CString::new("/mount/root").unwrap(),
                CString::new("/mount/empty").unwrap(),
            ],
            &mut [std::ptr::null_mut(); 2],
            options(400, 1 << 20),
            &mut rows,
        );
        assert_eq!(status, 0);
        assert_eq!(
            results
                .iter()
                .map(|r| (r.completion, r.delivered))
                .collect::<Vec<_>>(),
            [(1, 302), (1, 0)]
        );
        assert!(rows.names.iter().all(|(index, _)| *index == 0));
        assert!(rows.names.iter().any(|(_, name)| name == b"raw-\xff"));
        assert_ne!(rows.capabilities, 0);
        let (path, cursor) = rows.children.pop().unwrap();
        let mut cursors = [cursor];
        let mut children = Rows::default();
        let (status, results) = run(fs, &[path], &mut cursors, options(20, 4096), &mut children);
        assert_eq!(status, 0);
        assert!(cursors[0].is_null());
        assert_eq!(results[0].delivered, 1);
        assert_eq!(children.names, [(0, b"leaf".to_vec())]);
        // SAFETY: the fixture owns these live handles and frees each exactly once.
        unsafe { vfsi_free(fs) };
    }

    #[test]
    fn path_and_cursor_listings_share_duplicate_quota_and_completion_rules() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("root")).unwrap();
        for name in ["a", "b"] {
            std::fs::write(root.path().join("root").join(name), b"x").unwrap();
        }
        let fs = local(root.path());
        let paths = [
            CString::new("/mount/root").unwrap(),
            CString::new("/mount/root").unwrap(),
        ];
        let pointers: Vec<_> = paths.iter().map(|path| path.as_ptr()).collect();
        for flags in [VFSI_LIST_CHILDREN, u32::MAX] {
            let mut results = [vfsi_listing_result::default(); 2];
            let mut rows = Rows::default();
            rows.fs = fs;
            // SAFETY: both directory operands and the output slots are live.
            let rc = unsafe {
                vfsi_vvisit(
                    fs,
                    pointers.as_ptr(),
                    std::ptr::null_mut(),
                    2,
                    &options(4, 28),
                    flags,
                    Some(collect),
                    (&mut rows as *mut Rows).cast(),
                    results.as_mut_ptr(),
                )
            };
            assert_eq!(rc, libc::EINVAL);
        }
        for (entries, bytes, expected) in [
            (4, 28, 0),
            (3, usize::MAX, libc::EFBIG),
            (usize::MAX, 27, libc::EFBIG),
            (0, usize::MAX, libc::EFBIG),
            (usize::MAX, usize::MAX, 0),
        ] {
            let limits = options(entries, bytes);
            let mut old_rows = Rows::default();
            old_rows.fs = fs;
            let mut old_results = [vfsi_listing_result::default(); 2];
            // SAFETY: the fixture owns the handle, inputs, callback data and two output slots.
            let old_status = unsafe {
                vfsi_vvisit(
                    fs,
                    pointers.as_ptr(),
                    std::ptr::null_mut(),
                    2,
                    &limits,
                    0,
                    Some(collect),
                    &mut old_rows as *mut _ as *mut c_void,
                    old_results.as_mut_ptr(),
                )
            };
            let mut new_rows = Rows::default();
            let (new_status, new_results) = run(
                fs,
                &paths,
                &mut [std::ptr::null_mut(); 2],
                limits,
                &mut new_rows,
            );
            assert_eq!((old_status, new_status), (expected, expected));
            old_rows.names.sort();
            new_rows.names.sort();
            assert_eq!(old_rows.names, new_rows.names);
            assert_eq!(
                old_results
                    .iter()
                    .map(|r| (r.completion, r.delivered))
                    .collect::<Vec<_>>(),
                new_results
                    .iter()
                    .map(|r| (r.completion, r.delivered))
                    .collect::<Vec<_>>(),
            );
            if expected != 0 {
                assert!(
                    old_rows.names.is_empty(),
                    "quota failures must deliver no prefix"
                );
            }
        }
        // SAFETY: the fixture frees its uniquely owned live filesystem once.
        unsafe { vfsi_free(fs) };
    }

    #[test]
    fn identity_cursor_listings_preserve_ownership_quotas_and_cancellation() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("a/child")).unwrap();
        std::fs::create_dir_all(root.path().join("b/child")).unwrap();
        let fs = local(root.path());
        let paths = [
            CString::new("/mount/a").unwrap(),
            CString::new("/mount/b").unwrap(),
        ];
        for (quota, stop) in [(1, None), (20, Some(1)), (20, None)] {
            let mut cursors = [seed(fs, "/a"), seed(fs, "/b")];
            let mut rows = Rows::default();
            rows.stop_after = stop;
            let (status, results) = run_kind(
                fs,
                &paths,
                &mut cursors,
                options(quota, 4096),
                &mut rows,
                true,
            );
            assert!(cursors.iter().all(|cursor| cursor.is_null()));
            if quota == 1 {
                assert_eq!(status, libc::EFBIG);
                assert!(rows.names.is_empty());
                assert!(results.iter().all(|r| r.completion == 0));
            } else {
                assert_eq!(status, 0);
                assert_eq!(rows.ids.len(), rows.names.len());
                assert_eq!(rows.ids.len(), if stop.is_some() { 1 } else { 2 });
                assert!(results
                    .iter()
                    .all(|r| r.completion == if stop.is_some() { 2 } else { 1 }));
            }
            drop(rows);
            // SAFETY: the fixture keeps the filesystem live and checks all owned seeds were released.
            assert_eq!(Arc::strong_count(&unsafe { &*fs }.cursor_owner), 1);
        }
        // SAFETY: the fixture owns and frees this live handle once.
        unsafe { vfsi_free(fs) };
    }

    #[test]
    fn cohort_rejects_foreign_duplicate_and_misassociated_cursors_without_consumption() {
        let root = tempfile::tempdir().unwrap();
        let first = local(root.path());
        let second = local(root.path());
        let cursor = seed(first, "/child");
        let right = CString::new("/mount/child").unwrap();
        for (fs, paths) in [
            (second, vec![right.clone()]),
            (first, vec![CString::new("/mount/other").unwrap()]),
            (first, vec![right.clone(), right]),
        ] {
            let mut cursors = vec![cursor; paths.len()];
            let mut rows = Rows::default();
            let (status, results) = run(fs, &paths, &mut cursors, options(20, 4096), &mut rows);
            assert_eq!(status, libc::EINVAL);
            assert!(cursors.iter().all(|value| *value == cursor));
            assert!(rows.names.is_empty());
            assert!(results
                .iter()
                .all(|r| r.completion == 0 && r.delivered == 0));
        }
        // SAFETY: the fixture owns these live handles and frees each exactly once.
        unsafe {
            vfsi_dir_cursor_free(cursor);
            vfsi_free(first);
            vfsi_free(second);
        }
    }

    #[test]
    fn late_cohort_quota_failure_delivers_nothing_and_consumes_input_cursors() {
        let root = tempfile::tempdir().unwrap();
        for path in ["a/child", "b/child"] {
            std::fs::create_dir_all(root.path().join(path)).unwrap();
        }
        let fs = local(root.path());
        for limits in [options(1, 4096), options(20, 0)] {
            let mut cursors = [seed(fs, "/a"), seed(fs, "/b")];
            let mut rows = Rows::default();
            let (status, results) = run(
                fs,
                &[
                    CString::new("/mount/a").unwrap(),
                    CString::new("/mount/b").unwrap(),
                ],
                &mut cursors,
                limits,
                &mut rows,
            );
            assert_eq!(status, libc::EFBIG);
            assert!(cursors.iter().all(|cursor| cursor.is_null()));
            assert!(rows.names.is_empty());
            assert!(results
                .iter()
                .all(|r| r.completion == 0 && r.delivered == 0));
            // SAFETY: the fixture keeps this filesystem handle live for this borrow.
            assert_eq!(Arc::strong_count(&unsafe { &*fs }.cursor_owner), 1);
        }
        // SAFETY: the fixture owns these live handles and frees each exactly once.
        unsafe { vfsi_free(fs) };
    }

    #[test]
    fn cohort_stop_marks_empty_roots_stopped_and_drops_undelivered_children() {
        let root = tempfile::tempdir().unwrap();
        for path in ["empty", "a/child", "a/other"] {
            std::fs::create_dir_all(root.path().join(path)).unwrap();
        }
        let fs = local(root.path());
        let mut rows = Rows::default();
        rows.stop_after = Some(1);
        let (status, results) = run(
            fs,
            &[
                CString::new("/mount/empty").unwrap(),
                CString::new("/mount/a").unwrap(),
            ],
            &mut [std::ptr::null_mut(); 2],
            options(20, 4096),
            &mut rows,
        );
        assert_eq!(status, 0);
        assert!(results.iter().all(|r| r.completion == 2));
        assert_eq!(results.iter().map(|r| r.delivered).sum::<usize>(), 1);
        // SAFETY: the fixture keeps this filesystem handle live for this borrow.
        assert_eq!(Arc::strong_count(&unsafe { &*fs }.cursor_owner), 2);
        drop(rows);
        // SAFETY: the fixture keeps this filesystem handle live for this borrow.
        assert_eq!(Arc::strong_count(&unsafe { &*fs }.cursor_owner), 1);
        // SAFETY: the fixture owns these live handles and frees each exactly once.
        unsafe { vfsi_free(fs) };
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cohort_rejects_oversized_planning_before_copying_input_paths() {
        const CHILD: &str = "VFSI_COHORT_PLANNING_LIMIT_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "directory::tests::cohort_rejects_oversized_planning_before_copying_input_paths", "--nocapture"])
                .env(CHILD, "1").output().unwrap();
            assert!(
                output.status.success(),
                "bounded planning child failed: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let fs = local(root.path());
        // Exceed glibc's ordinary thread-arena reservation as well as the quota,
        // so the old extra copy needs new address space rather than spare arena bytes.
        let input_len = vfsi_sync::DEFAULT_DIRECTORY_MAX_PATH_BYTES.max(128 * 1024 * 1024) + 8;
        let mut bytes = Vec::with_capacity(input_len + 1);
        bytes.extend_from_slice(b"/mount/");
        bytes.resize(input_len, b'x');
        let path = CString::new(bytes).unwrap();
        let original = seed(fs, "/unchanged");
        let mut cursors = [original];
        let mut old_limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        assert_eq!(
            // SAFETY: old_limit is writable syscall output in this isolated child.
            unsafe { libc::getrlimit(libc::RLIMIT_AS, &mut old_limit) },
            0
        );
        let pages: u64 = std::fs::read_to_string("/proc/self/statm")
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        // SAFETY: sysconf only queries the host page size.
        let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        assert!(page_size > 0);
        let limit = libc::rlimit {
            rlim_cur: (pages * page_size as u64 + 16 * 1024 * 1024).min(old_limit.rlim_cur),
            rlim_max: old_limit.rlim_max,
        };
        let no_core = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: only this test child is affected; avoid producing a core on the reproducing OOM path.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_CORE, &no_core) }, 0);
        // SAFETY: the child retains its hard limit and only lowers its address-space soft limit.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_AS, &limit) }, 0);
        let mut rows = Rows::default();
        let (status, results) = run(fs, &[path], &mut cursors, options(1, 1024), &mut rows);
        // SAFETY: restore this child's original limit before diagnostics/cleanup.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_AS, &old_limit) }, 0);
        assert_eq!(status, libc::EFBIG);
        assert_eq!(
            cursors[0], original,
            "planning errors must not consume input cursors"
        );
        assert!(rows.names.is_empty());
        assert_eq!(results[0].completion, 0);
        // SAFETY: the fixture still owns this unchanged cursor and live filesystem.
        unsafe {
            vfsi_dir_cursor_free(original);
            vfsi_free(fs);
        }
    }

    #[test]
    #[ignore = "requires a live NFS fixture"]
    fn retained_cohort_children_survive_parent_rename_with_bounded_compounds() {
        retained_parent_rename(false);
    }

    #[test]
    #[ignore = "requires a live NFS fixture"]
    fn retained_identity_cohort_survives_parent_rename_without_getattr() {
        retained_parent_rename(true);
    }

    fn retained_parent_rename(identities: bool) {
        let host = std::env::var("VFSI_NFS_SERVER").expect("required live NFS server");
        let minor = std::env::var("VFSI_NFS_MINOR")
            .unwrap_or_else(|_| "2".into())
            .parse()
            .unwrap();
        let mut backend = NfsVecFs::connect_minor(&host, minor).unwrap();
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = format!("/vfsi-rsync-cohort-{}-{unique}", std::process::id());
        let moved = format!("{root}-moved");
        for i in 0..12 {
            backend
                .ensure_dir_impl(Path::new(&format!("{root}/d-{i}")), 0o755)
                .unwrap();
            let path = format!("{root}/d-{i}/leaf");
            let file = backend
                .open_raw_impl(Path::new(&path), libc::O_CREAT | libc::O_WRONLY, 0o600)
                .unwrap();
            backend.close_impl(&file).unwrap();
        }
        let fs = make_fs(Box::new(backend), PathBuf::from("/"), PathBuf::from("/"));
        let mut roots = Rows::default();
        let (status, _) = run_kind(
            fs,
            &[CString::new(root.clone()).unwrap()],
            &mut [std::ptr::null_mut()],
            options(100, 1 << 20),
            &mut roots,
            identities,
        );
        assert_eq!(status, 0);
        assert_eq!(roots.children.len(), 12);
        // SAFETY: the fixture keeps this filesystem handle live for this borrow.
        let renamed = lock_or_io(&unsafe { &*fs }.fs).unwrap().vrename_impl(&[(
            FileOperand::from_path(&root),
            FileOperand::from_path(&moved),
        )]);
        vfsi_core::internal::collect_vec_result(renamed, 1).unwrap();
        let (paths, mut cursors): (Vec<_>, Vec<_>) = roots.children.drain(..).unzip();
        let _ = vfsi_nfs::compound::thread_compound_stats();
        let mut rows = Rows::default();
        let (status, results) = run_kind(
            fs,
            &paths,
            &mut cursors,
            options(100, 1 << 20),
            &mut rows,
            identities,
        );
        if identities {
            assert_eq!(rows.ids.len(), 12);
        }
        let compounds = vfsi_nfs::compound::thread_compound_stats().0;
        // SAFETY: the fixture keeps this filesystem handle live for this borrow.
        let cleanup = lock_or_io(&unsafe { &*fs }.fs)
            .unwrap()
            .remove_paths_impl(&[Path::new(&moved)], true);
        // SAFETY: the fixture owns these live handles and frees each exactly once.
        unsafe { vfsi_free(fs) };
        vfsi_core::internal::collect_vec_result(cleanup, 1).unwrap();
        assert_eq!(status, 0);
        assert!(cursors.iter().all(|cursor| cursor.is_null()));
        assert!(results
            .iter()
            .all(|r| r.completion == 1 && r.delivered == 1));
        assert_eq!(rows.names.len(), 12);
        assert!(
            (1..=2).contains(&compounds),
            "retained child cohort used {compounds} compounds"
        );
    }
}
