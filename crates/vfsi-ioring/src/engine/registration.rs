//! Registration runs only on an idle ring. A data batch never depends on
//! a table until its registration completion has been checked.
use super::*;
use std::sync::Weak;

#[derive(Default)]
pub(super) struct Tables {
    files: Vec<Weak<File>>,
    indices: std::collections::HashMap<usize, u32>,
    pub(super) slots: Vec<u32>,
    pub(super) arena: Vec<u8>,
    ready: bool,
}

impl RingIo {
    fn register(&mut self, handles: Option<&[std::os::windows::io::RawHandle]>) -> bool {
        let info = IORING_BUFFER_INFO {
            Address: self.registered.arena.as_mut_ptr().cast(),
            Length: self.registered.arena.len() as u32,
        };
        // SAFETY: All descriptors, handles and arena storage stay alive until
        // completion. The ring is idle and exclusively owned by this call.
        let hr = unsafe {
            match handles {
                Some(files) => BuildIoRingRegisterFileHandles(
                    self.handle,
                    files.len() as u32,
                    files.as_ptr(),
                    0,
                ),
                None => BuildIoRingRegisterBuffers(self.handle, 1, &info, 0),
            }
        };
        if hr < 0 {
            return false;
        }
        let mut submitted = 0;
        self.stats.0.registration_enters.fetch_add(1, Relaxed);
        // SAFETY: One registration entry was built on the empty queue.
        let hr = unsafe { SubmitIoRing(self.handle, 1, u32::MAX, &mut submitted) };
        // No finite timeout is possible. A failed submit leaves the SQ
        // intact, while success waits for the only registration to finish.
        if hr != 0 || submitted != 1 {
            self.poison();
            return false;
        }
        let Some(c) = self.pop_completion(true) else {
            self.poison();
            return false;
        };
        if c.UserData != 0 {
            self.poison();
            return false;
        }
        c.ResultCode >= 0
    }

    pub(super) fn release_registered(&mut self, file: &Arc<File>) {
        if !self.handle.is_null()
            && self
                .registered
                .files
                .iter()
                .any(|old| old.as_ptr() == Arc::as_ptr(file))
        {
            self.registered.files.clear();
            self.registered.indices.clear();
            self.registered.slots.clear();
            // Windows accepts a sparse replacement table but rejects zero entries.
            if !self.register(Some(&[std::ptr::null_mut()])) {
                self.stats.0.registration_failures.fetch_add(1, Relaxed);
                if !self.handle.is_null() {
                    self.poison()
                }
            }
        }
    }

    pub(super) fn prepare_tables<'a>(
        &mut self,
        n: usize,
        file: impl Fn(usize) -> &'a Arc<File>,
    ) -> (bool, bool) {
        if self.options.register_files {
            let tables = &mut self.registered;
            tables.slots.clear();
            // Keep the common same-order lookup cheap. Weak references ensure
            // that allocator addresses cannot be recycled under the index.
            for i in 0..n {
                let ptr = Arc::as_ptr(file(i));
                if tables.files.get(i).is_some_and(|old| old.as_ptr() == ptr) {
                    tables.slots.push(i as u32);
                } else if let Some(slot) = tables.indices.get(&(ptr as usize)) {
                    tables.slots.push(*slot);
                } else {
                    break;
                }
            }
            if tables.slots.len() != n {
                // Publish a replacement only once the kernel accepts it.
                let mut files = Vec::with_capacity(n);
                let mut handles = Vec::with_capacity(n);
                let mut indices = std::collections::HashMap::with_capacity(n);
                tables.slots.clear();
                for i in 0..n {
                    let f = file(i);
                    let slot = indices.entry(Arc::as_ptr(f) as usize).or_insert_with(|| {
                        files.push(Arc::downgrade(f));
                        handles.push(f.as_raw_handle());
                        (files.len() - 1) as u32
                    });
                    tables.slots.push(*slot);
                }
                if self.register(Some(&handles)) {
                    self.registered.files = files;
                    self.registered.indices = indices;
                } else {
                    self.stats.0.registration_failures.fetch_add(1, Relaxed);
                    self.options.register_files = false;
                }
            }
        }
        self.ensure_buffers();
        (self.options.register_files, self.registered.ready)
    }

    pub(super) fn ensure_buffers(&mut self) -> bool {
        if self.options.register_buffers && !self.registered.ready && !self.handle.is_null() {
            // Never grow or replace this allocation after registration.
            self.registered.arena = vec![0; self.depth().min(self.limit() / 4096) * 4096];
            if self.register(None) {
                self.registered.ready = true
            } else {
                self.stats.0.registration_failures.fetch_add(1, Relaxed);
                self.options.register_buffers = false;
            }
        }
        self.registered.ready
    }
}
