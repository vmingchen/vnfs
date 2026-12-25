//! Optional NFS read-cache integration. The close gate protects borrowed
//! operands during local reads without retaining the backend lock.
use super::*;

#[derive(Default)]
pub(super) struct Cache {
    #[cfg(target_os = "linux")]
    pub session: std::sync::OnceLock<vfsi_nfs::nfs::cache::Session>,
    pub leases: std::sync::RwLock<()>,
}

impl Cache {
    pub fn enabled(&self) -> bool {
        #[cfg(target_os = "linux")]
        return self.session.get().is_some();
        #[cfg(not(target_os = "linux"))]
        false
    }

    pub fn prepare<'a>(
        &'a self,
        _backend: &mut dyn BindingBackend,
        _files: &[FileOperand],
        _flags: &[i32],
    ) -> impl FnOnce() + use<'a> {
        #[cfg(target_os = "linux")]
        let pending = self
            .session
            .get()
            .and_then(|c| c.prepare(_backend, _files, _flags, false));
        move || {
            #[cfg(target_os = "linux")]
            if let Some(finish) = pending {
                finish()
            }
        }
    }
    pub fn forget(&self, _files: &[FileOperand]) {
        #[cfg(target_os = "linux")]
        if let Some(c) = self.session.get() {
            c.forget(_files.iter().filter_map(FileOperand::fd));
        }
    }
    pub fn mutate<T>(
        &self,
        enabled: bool,
        _expected: usize,
        operation: impl FnOnce() -> vfsi_sync::EachResult<T>,
    ) -> vfsi_sync::EachResult<T> {
        if !enabled {
            return operation();
        }
        #[cfg(target_os = "linux")]
        let guard = self.session.get().map(|c| c.engine.fence(None));
        let result = operation();
        #[cfg(target_os = "linux")]
        if let Some(guard) = guard {
            if result.as_ref().is_ok_and(|rows| rows.len() != _expected) {
                // An incomplete dispatch report cannot rule out mutation. Pass the
                // original rows on so the OPEN collector can close every handle.
                guard.resolve(true, true);
            } else {
                guard.finish(&result);
            }
        }
        result
    }
    pub fn mutate_one<T>(
        &self,
        enabled: bool,
        operation: impl FnOnce() -> IoResult<T>,
    ) -> IoResult<T> {
        if !enabled {
            return operation();
        }
        #[cfg(target_os = "linux")]
        let guard = self.session.get().map(|c| c.engine.fence(None));
        let result = operation();
        #[cfg(target_os = "linux")]
        if let Some(guard) = guard {
            // A transport failure after dispatch may still change the source.
            guard.resolve(
                true,
                result.as_ref().is_err_and(|e| {
                    vfsi_core::transport_kind(e).is_some()
                        || e.kind() == std::io::ErrorKind::TimedOut
                }),
            );
        }
        result
    }
}
pub(super) fn read(fs: &vfsi_fs, ops: &[ReadOp]) -> vfsi_sync::EachResult<vfsi_sync::ReadOutput> {
    let fetch = |batch: &[ReadOp]| lock_or_io(&fs.fs)?.vread_impl(batch);
    #[cfg(target_os = "linux")]
    if let Some(c) = fs.cache.session.get() {
        return c.read(ops, usize::MAX, fetch);
    }
    fetch(ops)
}

/// Enable a private Linux NFS close-to-open data cache before opening files.
/// Returns an errno, or zero on success. The directory must be private (0700).
///
/// # Safety
/// Supply an exclusively owned live filesystem and a NUL-terminated directory.
#[no_mangle]
pub unsafe extern "C" fn vfsi_nfs_enable_read_cache(
    fs: *mut vfsi_fs,
    directory: *const c_char,
    max_bytes: u64,
    block_size: u64,
) -> c_int {
    ffi_guard!(libc::EIO, {
        // SAFETY: pointer lifetimes are required by this function's contract.
        let (Some(fs), Some(directory)) = (unsafe { fs.as_ref() }, unsafe { cstr_path(directory) })
        else {
            return libc::EINVAL;
        };
        #[cfg(target_os = "linux")]
        {
            let result: IoResult<()> = (|| {
                if fs.cache.enabled() || !lock_or_io(&fs.files)?.is_empty() {
                    return Err(std::io::Error::from_raw_os_error(libc::EBUSY));
                }
                let mut backend = lock_or_io(&fs.fs)?;
                if backend.nfs_minorversion().is_none() {
                    return Err(std::io::Error::from_raw_os_error(libc::ENOTSUP));
                }
                let engine = vfsi_cache::Cache::builder()
                    .directory(directory)
                    .max_disk_bytes(max_bytes)
                    .block_size(block_size)
                    .consistency(vfsi_cache::Consistency::CloseToOpen)
                    .nfs_engine()?;
                backend.attach_read_cache(engine.clone());
                fs.cache
                    .session
                    .set(vfsi_nfs::nfs::cache::Session::new(engine))
                    .map_err(|_| std::io::Error::from_raw_os_error(libc::EBUSY))
            })();
            result.map_or_else(|e| vf_code(&e), |_| 0)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (fs, directory, max_bytes, block_size);
            libc::ENOTSUP
        }
    })
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn malformed_mutations_revoke_cache_and_preserve_cleanup_rows() {
    for count in 0..=2 {
        let tmp = tempfile::tempdir().unwrap();
        let engine = vfsi_cache::Cache::builder()
            .directory(tmp.path().join("cache"))
            .allow_tmpfs_for_tests()
            .max_disk_bytes(16 << 20)
            .consistency(vfsi_cache::Consistency::CloseToOpen)
            .nfs_engine()
            .unwrap();
        let cache = Cache::default();
        assert!(cache
            .session
            .set(vfsi_nfs::nfs::cache::Session::new(engine.clone()))
            .is_ok());
        assert!(engine.begin_open().is_some());
        let rows = cache
            .mutate(true, 1, || Ok((0..count).map(Ok).collect()))
            .unwrap();
        assert_eq!(rows.len(), count);
        assert_eq!(engine.begin_open().is_some(), count == 1);
    }
}
