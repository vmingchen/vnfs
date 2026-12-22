use super::*;

const PAGE: usize = 4096;

/// A single-owner pool of registered 4 KiB pages and its dedicated ring.
///
/// Request i uses page i. The pool has no outstanding I/O when a method
/// returns. Borrowing the pages prevents submission, even across threads.
/// Pages retain their contents between calls. After a read, consume only
/// the prefix reported by its successful outcome.
///
/// The caller supplies independent positioned operations, like DescriptorIo.
/// Do not issue overlapping writes (including aliases) in the same batch.
/// Close the pool before exclusive reopen, or call [Self::release_file] when
/// using optional handle registration.
pub struct RegisteredPool {
    ring: RingIo,
}

impl RegisteredPool {
    pub(crate) fn new(options: Options) -> io::Result<(Self, Telemetry)> {
        if options.bytes.get() < PAGE || options.syscall_writes {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let (mut ring, t) = RingIo::build(options.with_registered_buffers(true))?;
        if !ring.ensure_buffers() {
            return Err(io::Error::other("registered buffer pool unavailable"));
        }
        Ok((Self { ring }, t))
    }

    /// Number of pages, bounded by queue depth and the byte limit.
    pub fn capacity(&self) -> usize {
        self.ring.registered.arena.len() / PAGE
    }

    /// Access the registered allocation directly. No page is staged or cloned.
    pub fn pages_mut(&mut self) -> &mut [[u8; PAGE]] {
        let n = self.capacity();
        // SAFETY: The arena is initialized, stable and exactly n pages long.
        // The exclusive borrow ends before any kernel use of the registration.
        unsafe { std::slice::from_raw_parts_mut(self.ring.registered.arena.as_mut_ptr().cast(), n) }
    }

    /// Read one page per (file, byte offset), returning ordered byte counts.
    pub fn read(&mut self, ops: &[(Arc<File>, u64)]) -> io::Result<Vec<OpResult<usize>>> {
        self.transfer(ops, false)
    }

    /// Write one full page per (file, byte offset). Only independent ranges
    /// may be submitted together. This does not flush the file.
    pub fn write(&mut self, ops: &[(Arc<File>, u64)]) -> io::Result<Vec<OpResult<usize>>> {
        self.transfer(ops, true)
    }

    /// Release the optional handle table if it contains this file.
    pub fn release_file(&mut self, file: &Arc<File>) {
        self.ring.release_registered(file)
    }

    fn transfer(
        &mut self,
        ops: &[(Arc<File>, u64)],
        write: bool,
    ) -> io::Result<Vec<OpResult<usize>>> {
        if ops.is_empty() {
            return Ok(Vec::new());
        }
        if ops.len() > self.capacity() || ops.iter().any(|(_, off)| !valid_range(*off, PAGE)) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        if self.ring.handle.is_null() {
            return Err(io::Error::other("retired I/O ring"));
        }
        if write && self.ring.extensions.write.is_none() {
            return Err(io::ErrorKind::Unsupported.into());
        }
        Ok(self.ring.pool_batch(ops, write))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::support::tempdir;
    use std::num::NonZeroUsize;

    #[test]
    fn registered_pages_are_reused_without_staging() -> io::Result<()> {
        let dir = tempdir()?;
        let p = dir.path().join("pages");
        let file = Arc::new(
            File::options()
                .create_new(true)
                .read(true)
                .write(true)
                .open(&p)?,
        );
        let (mut pool, t) = Options::default()
            .with_registered_files(true)
            .with_max_batch_bytes(NonZeroUsize::new(8192).unwrap())
            .build_pool()?;
        assert_eq!(pool.capacity(), 2);
        let address = pool.pages_mut().as_ptr();
        pool.pages_mut()[0].fill(41);
        pool.pages_mut()[1].fill(91);
        let ops = [(file.clone(), 4096), (file.clone(), 0)];
        for r in pool.write(&ops)? {
            assert_eq!(r.unwrap(), PAGE)
        }
        let contents = std::fs::read(&p)?;
        assert_eq!(&contents[..PAGE], &[91; PAGE]);
        assert_eq!(&contents[PAGE..], &[41; PAGE]);
        pool.pages_mut().fill([7; PAGE]);
        for r in pool.read(&ops)? {
            assert_eq!(r.unwrap(), PAGE)
        }
        assert_eq!(pool.pages_mut(), &[[41; PAGE], [91; PAGE]]);
        let tail = pool.read(&[(file.clone(), 8190), (file.clone(), 8192)])?;
        assert_eq!(*tail[0].as_ref().unwrap(), 2);
        assert_eq!(*tail[1].as_ref().unwrap(), 0);
        assert_eq!(pool.pages_mut().as_ptr(), address);
        assert_eq!(pool.pages_mut()[1], [91; PAGE]);
        let s = t.snapshot();
        assert_eq!(
            (
                s.registered_buffers_used,
                s.registered_files_used,
                s.registration_enters
            ),
            (6, 6, 2)
        );
        assert_eq!((s.direct_read_bytes, s.direct_write_bytes), (8194, 8192));
        assert_eq!(
            (s.copied_read_bytes, s.copied_write_bytes, s.scratch_growths),
            (0, 0, 0)
        );
        pool.release_file(&file);
        Ok(())
    }

    #[test]
    fn registered_pool_bounds_and_retirement() -> io::Result<()> {
        assert!(
            Options::default()
                .with_max_batch_bytes(NonZeroUsize::new(4095).unwrap())
                .build_pool()
                .is_err()
        );
        let (mut pool, t) = Options::default()
            .with_queue_depth(1.try_into().unwrap())
            .build_pool()?;
        let file = Arc::new(File::open("Cargo.toml")?);
        assert!(pool.read(&[])?.is_empty());
        assert!(pool.read(&[(file.clone(), 0), (file.clone(), 0)]).is_err());
        assert!(pool.write(&[(file.clone(), u64::MAX)]).is_err());
        assert_eq!(t.snapshot().submissions, 0);
        pool.ring.fail_wave = Some(1);
        let ops = [(file, 0)];
        assert!(pool.read(&ops)?[0].is_err());
        assert!(pool.read(&ops).is_err());
        assert_eq!(t.snapshot().poisoned_executors, 1);
        Ok(())
    }

    #[test]
    fn address_pool_handles_empty_probe_and_multiple_pages() -> io::Result<()> {
        let dir = tempdir()?;
        let p = dir.path().join("address");
        let f = Arc::new(
            File::options()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&p)?,
        );
        let (mut pool, t) = Options::default().with_pool_addresses(true).build_pool()?;
        let ops = [(f.clone(), 4096), (f, 0)];
        pool.pages_mut()[0].fill(39);
        pool.pages_mut()[1].fill(54);
        for r in pool.write(&ops)? {
            assert_eq!(r.unwrap(), PAGE)
        }
        pool.pages_mut().fill([0; PAGE]);
        pool.ring.empty_pop = true;
        assert_eq!(*pool.read(&ops[..1])?[0].as_ref().unwrap(), PAGE);
        assert_eq!(pool.pages_mut()[0], [39; PAGE]);
        assert_eq!(t.snapshot().enters, 3);
        for r in pool.read(&ops)? {
            assert_eq!(r.unwrap(), PAGE)
        }
        assert_eq!(pool.pages_mut()[1], [54; PAGE]);
        let s = t.snapshot();
        assert_eq!((s.registration_enters, s.registered_buffers_used), (1, 0));
        assert_eq!((s.copied_read_bytes, s.copied_write_bytes), (0, 0));
        assert_eq!((s.direct_read_bytes, s.direct_write_bytes), (12288, 8192));
        assert_eq!((s.submissions, s.completions), (5, 5));
        Ok(())
    }

    #[test]
    fn pooled_short_write_retries_from_same_page() -> io::Result<()> {
        let dir = tempdir()?;
        let p = dir.path().join("short");
        let f = Arc::new(File::create(&p)?);
        let (mut pool, t) = Options::default().build_pool()?;
        pool.pages_mut()[0].fill(37);
        pool.ring.short = Some(17);
        assert_eq!(*pool.write(&[(f, 0)])?[0].as_ref().unwrap(), PAGE);
        assert_eq!(std::fs::read(p)?, [37; PAGE]);
        assert_eq!(t.snapshot().retry_write_bytes, 4079);
        assert_eq!(t.snapshot().copied_write_bytes, 0);
        Ok(())
    }
}
