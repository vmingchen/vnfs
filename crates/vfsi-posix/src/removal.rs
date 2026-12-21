//! Keep deletion relative to a pinned directory, even after a rename.
use super::*;
use std::sync::{
    Mutex,
    atomic::{AtomicU64, Ordering},
};
use vfsi_core::{OpError, RemoveOptions, VfDir};

pub(super) fn owner_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1 << 63);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

pub(super) fn workers(options: RemoveOptions) -> IoResult<usize> {
    let supported = options
        .parallelism()
        .map_or_else(RemoveOptions::default, |limit| {
            RemoveOptions::new().with_parallelism(limit)
        });
    if options != supported {
        return Err(std::io::ErrorKind::Unsupported.into());
    }
    Ok(options.parallelism().map_or(1, |count| count.get().min(32)))
}

fn remove_child(entry: std::fs::DirEntry) -> IoResult<()> {
    if entry.file_type()?.is_dir() {
        std::fs::remove_dir_all(entry.path())
    } else {
        std::fs::remove_file(entry.path())
    }
}

pub(super) fn empty(directory: &AnchoredPath, workers: usize) -> IoResult<()> {
    remove_children(directory, workers)?;
    // Unlike rmdir, emptying a retained directory has no final operation
    // that checks for entries skipped by a changing directory iterator.
    if std::fs::read_dir(directory)?.next().transpose()?.is_some() {
        return Err(std::io::Error::from_raw_os_error(libc::ENOTEMPTY));
    }
    Ok(())
}

fn remove_children(directory: &AnchoredPath, workers: usize) -> IoResult<()> {
    let mut entries = std::fs::read_dir(directory)?;
    if workers == 1 {
        return entries.try_for_each(|item| remove_child(item?));
    }
    // Share one iterator and stop assigning siblings on the first error.
    // Nested removals run inline so depth cannot multiply the thread count.
    let pending = Mutex::new((entries, None));
    std::thread::scope(|scope| -> IoResult<()> {
        for _ in 0..workers {
            std::thread::Builder::new().spawn_scoped(scope, || {
                loop {
                    let entry = {
                        let mut state = pending.lock().unwrap();
                        if state.1.is_some() {
                            return;
                        }
                        let Some(entry) = state.0.next() else { return };
                        entry
                    };
                    if let Err(error) = entry.and_then(remove_child) {
                        pending.lock().unwrap().1.get_or_insert(error);
                        return;
                    }
                }
            })?;
        }
        Ok(())
    })?;
    pending.into_inner().unwrap().1.map_or(Ok(()), Err)
}

impl PosixBackend {
    // Check the pinned object so aliases of the process root are covered too.
    pub(super) fn check_removal_dir(&self, dir: &AnchoredPath) -> IoResult<()> {
        if self.root_dir.is_none() {
            let root = std::fs::metadata("/")?;
            let held = dir.anchor.as_ref().expect("held directory").metadata()?;
            if (held.dev(), held.ino()) == (root.dev(), root.ino()) {
                return Err(std::io::Error::from_raw_os_error(libc::EBUSY));
            }
        }
        Ok(())
    }

    pub(super) fn open_removal_dir(&mut self, path: &Path) -> IoResult<VfDir> {
        if path.as_os_str().is_empty() {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        let dir = self.open_listing_directory(&self.resolve(path), false)?;
        let fd = vfsi_core::insert_fd(&mut self.next_fd, &mut self.open_dirs, dir)?;
        Ok(VfDir::Descriptor {
            fd,
            owner: self.dir_owner,
        })
    }

    pub(super) fn removal_fd(&self, dir: &VfDir) -> IoResult<Fd> {
        match dir {
            VfDir::Descriptor { fd, owner }
                if *owner == self.dir_owner && self.open_dirs.contains_key(fd) =>
            {
                Ok(*fd)
            }
            _ => Err(std::io::Error::from_raw_os_error(libc::EBADF)),
        }
    }

    pub(super) fn remove_local_tree(
        &self,
        path: &Path,
        keep: bool,
        workers: usize,
    ) -> vfsi_core::OpResult<()> {
        let result = (|| -> IoResult<()> {
            let named = self.no_follow_path(&self.resolve(path))?;
            // Open the final component relative to the same parent used by
            // rmdir. O_NOFOLLOW rejects a substituted link before enumeration.
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(&named)?;
            let directory = AnchoredPath::directory(file);
            self.check_removal_dir(&directory)?;
            if keep {
                return empty(&directory, workers);
            }
            remove_children(&directory, workers)?;
            let held = std::fs::metadata(&directory)?;
            let current = std::fs::symlink_metadata(&named)?;
            if (held.dev(), held.ino()) != (current.dev(), current.ino()) {
                return Err(std::io::Error::from_raw_os_error(libc::ESTALE));
            }
            std::fs::remove_dir(named)
        })();
        result.map_err(|cause| OpError::failed(cause, None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::num::NonZeroUsize;

    #[test]
    fn process_root_is_protected_by_identity() {
        let backend = PosixBackend::process(PosixIo);
        let dir = backend
            .open_listing_directory(Path::new("/.."), false)
            .unwrap();
        assert_eq!(
            backend.check_removal_dir(&dir).unwrap_err().raw_os_error(),
            Some(libc::EBUSY)
        );
    }

    #[test]
    fn closed_and_foreign_directory_ids_never_select_a_live_sibling() {
        let tmp = tempfile::tempdir().unwrap();
        let mut first = backend(tmp.path()).unwrap();
        let mut second = backend(tmp.path()).unwrap();
        for name in ["a", "b"] {
            let path = tmp.path().join(name);
            fs::create_dir(&path).unwrap();
            fs::write(path.join("keep"), b"data").unwrap();
        }
        let foreign = second.open_dir_impl(Path::new("/a")).unwrap();
        let closed = first.open_dir_impl(Path::new("/a")).unwrap();
        let live = first.open_dir_impl(Path::new("/b")).unwrap();
        first.close_dir_impl(&closed).unwrap();
        #[cfg(feature = "test-faults")]
        assert_eq!(first.test_open_handle_count(), 1);
        let options = RemoveOptions::new().with_parallelism(NonZeroUsize::new(2).unwrap());
        let outcomes = first
            .remove_dir_contents_handles_with_options_impl(&[&closed, &live, &foreign], options)
            .unwrap();
        for index in [0, 2] {
            let error = outcomes[index].as_ref().unwrap_err();
            assert_eq!(error.state(), vfsi_core::FailureState::NotAttempted);
            assert_eq!(error.cause().raw_os_error(), Some(libc::EBADF));
        }
        assert!(outcomes[1].is_ok());
        assert_eq!(fs::read(tmp.path().join("a/keep")).unwrap(), b"data");
        assert!(!tmp.path().join("b/keep").exists());
        first.close_dir_impl(&live).unwrap();
        #[cfg(feature = "test-faults")]
        assert_eq!(first.test_open_handle_count(), 0);
        second.close_dir_impl(&foreign).unwrap();
    }

    #[test]
    fn retained_directory_does_not_follow_a_replacement_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let mut fs = backend(tmp.path()).unwrap();
        let root = tmp.path().join("root");
        let original = tmp.path().join("original");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("keep"), b"x").unwrap();
        let dir = fs.open_dir_impl(Path::new("/root")).unwrap();
        std::fs::rename(&root, &original).unwrap();
        symlink("outside", &root).unwrap();
        assert!(fs.open_dir_impl(Path::new("/root")).is_err());
        fs.remove_dir_contents_handle_impl(&dir).unwrap();
        fs.close_dir_impl(&dir).unwrap();
        assert!(std::fs::read_dir(original).unwrap().next().is_none());
        assert_eq!(std::fs::read(outside.join("keep")).unwrap(), b"x");
    }
}
