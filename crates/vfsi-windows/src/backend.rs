use crate::native;
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind},
    os::windows::fs::FileExt,
    path::Path,
    sync::Arc,
};
#[cfg(feature = "test-faults")]
use vfsi_core::internal::faults::{FaultInjector, OpenFaultPoint};
use vfsi_sync::{
    backend::{HandleBackend, VectorBackend, helpers},
    *,
};

fn fill_attrs(a: &mut VfAttrs, file: &File) -> IoResult<()> {
    let md = file.metadata()?;
    a.size = md.len();
    use std::os::windows::fs::MetadataExt;
    let (ty, mode) = if md.file_attributes()
        & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
        != 0
    {
        (VfType::Symlink, 0o120000)
    } else if md.is_dir() {
        (VfType::Directory, 0o040111)
    } else {
        (VfType::Regular, 0o100000)
    };
    a.ftype = ty;
    a.mode = mode
        | if md.permissions().readonly() {
            0o444
        } else {
            0o666
        };
    a.returned = a.masks & (AttrMask::SIZE | AttrMask::MODE);

    if a.masks.contains(AttrMask::MTIME) {
        (a.mtime_sec, a.mtime_nsec) = vfsi_core::internal::system_time_parts(md.modified()?)?;
        a.returned |= AttrMask::MTIME;
    }
    if a.masks.contains(AttrMask::ATIME) {
        (a.atime_sec, a.atime_nsec) = vfsi_core::internal::system_time_parts(md.accessed()?)?;
        a.returned |= AttrMask::ATIME;
    }
    if a.masks.contains(AttrMask::CTIME) {
        (a.ctime_sec, a.ctime_nsec) = crate::directory::parts(native::change_time(file)?);
        a.returned |= AttrMask::CTIME;
    }
    if a.masks.contains(AttrMask::BLOCKS) {
        a.blocks = native::blocks(file)?;
        a.returned |= AttrMask::BLOCKS;
    }
    let identity = AttrMask::identity() | AttrMask::NLINK;
    if a.masks.intersects(identity) {
        (a.fs_id, a.fileid, a.nlink) = native::identity(file)?;
        a.returned |= a.masks & identity;
    }
    Ok(())
}

/// A positioned read into caller storage. Only the returned prefix is valid.
pub struct ReadInto<'a> {
    /// Open file retained for the duration of the request.
    pub file: Arc<File>,
    /// Starting byte offset from the beginning of the file.
    pub offset: u64,
    /// Destination slice. Its length limits the read.
    pub data: &'a mut [u8],
}
/// A positioned read that transfers ownership of its destination to the executor.
pub struct Read {
    /// Open file retained for the duration of the request.
    pub file: Arc<File>,
    /// Starting byte offset from the beginning of the file.
    pub offset: u64,
    /// Initialized destination. Its length specifies the requested byte count.
    pub data: Vec<u8>,
}
/// An independent positioned transfer. The backend checks object aliases
/// and overlapping ranges before dispatching a write vector.
pub struct Write<'a> {
    /// Open file retained for the duration of the request.
    pub file: Arc<File>,
    /// Starting byte offset from the beginning of the file.
    pub offset: u64,
    /// Bytes to write at the requested offset.
    pub data: &'a [u8],
}
/// Return one result per input, preserving order. Truncate buffers to bytes read.
pub trait DescriptorIo: Send {
    /// Release any executor registrations before closing the descriptor.
    fn closing(&mut self, _file: &Arc<File>) {}
    /// Read into owned buffers and truncate successful outputs to the actual byte count.
    fn read(&mut self, ops: Vec<Read>) -> Vec<io::Result<Vec<u8>>>;
    /// Reject writes before opening or changing a file if the executor is unavailable.
    fn check_write_admission(&self) -> io::Result<()> {
        Ok(())
    }
    /// Read owned buffers while retaining per-request failure and progress information.
    fn read_outcomes(&mut self, ops: Vec<Read>) -> Vec<OpResult<Vec<u8>>> {
        self.read(ops)
            .into_iter()
            .map(|r| r.map_err(failed))
            .collect()
    }
    /// Return the preferred maximum number of independent requests per batch, if any.
    fn batch_depth(&self) -> Option<usize> {
        None
    }
    /// Read into borrowed buffers and return byte counts in request order.
    fn read_into(&mut self, ops: &mut [ReadInto<'_>]) -> Vec<OpResult<usize>> {
        ops.iter_mut()
            .map(|op| op.file.seek_read(op.data, op.offset).map_err(failed))
            .collect()
    }
    /// Write independent ranges. Callers must avoid overlapping writes through aliases.
    fn write(&mut self, ops: &[Write<'_>]) -> Vec<OpResult<usize>> {
        ops.iter()
            .map(|op| op.file.seek_write(op.data, op.offset).map_err(failed))
            .collect()
    }
    /// Flush each open file according to the requested sync mode.
    fn sync(&mut self, files: &[Arc<File>], mode: api::SyncMode) -> Vec<OpResult<()>> {
        files
            .iter()
            .map(|f| {
                match mode {
                    api::SyncMode::Data => f.sync_data(),
                    _ => f.sync_all(),
                }
                .map_err(failed)
            })
            .collect()
    }
}

#[derive(Default)]
/// Synchronous Windows descriptor executor. Its convenience methods use process paths.
pub struct WindowsIo;
impl DescriptorIo for WindowsIo {
    fn read(&mut self, ops: Vec<Read>) -> Vec<io::Result<Vec<u8>>> {
        ops.into_iter()
            .map(|mut op| {
                let n = op.file.seek_read(&mut op.data, op.offset)?;
                op.data.truncate(n);
                Ok(op.data)
            })
            .collect()
    }
}

struct Open {
    file: Arc<File>,
    identity: std::sync::OnceLock<(u128, u64)>,
    cursor: u64,
    append: bool,
}
impl Open {
    // Cache only stable identity, never mutable attributes or link count.
    // The owning handle pins the object through rename and unlink.
    fn identity(&self) -> IoResult<(u128, u64)> {
        if let Some(&id) = self.identity.get() {
            return Ok(id);
        }
        let (volume, id, _) = native::identity(&self.file)?;
        Ok(*self.identity.get_or_init(|| (volume, id)))
    }
}

/// File and directory handle manager. Use [crate::local] or [crate::rooted_client] for application code.
pub struct WindowsBackend<E = WindowsIo> {
    pub(crate) io: E,
    #[cfg(feature = "test-faults")]
    injector: Option<Arc<dyn FaultInjector>>,
    cwd: Option<std::path::PathBuf>,
    pub(crate) root: Option<crate::root::Root>,
    files: HashMap<i32, Open>,
    dirs: crate::removal::Directories,
    next: i32,
}
fn entry(f: &FileOperand) -> IoResult<&Path> {
    vfsi_core::path::validate_entry_operand(f)?;
    f.path().ok_or_else(|| ErrorKind::InvalidInput.into())
}
fn checked_reads<T>(rows: Vec<OpResult<T>>, expected: usize) -> std::vec::IntoIter<OpResult<T>> {
    if rows.len() == expected {
        return rows.into_iter();
    }
    // Only submitted jobs consume an outcome. Never relabel a sibling's
    // bytes or advance its cursor if the descriptor engine omitted a row.
    (0..expected)
        .map(|_| Err(invalid_read()))
        .collect::<Vec<_>>()
        .into_iter()
}

fn invalid_read() -> OpError {
    OpError::unknown(
        vfsi_core::internal::errors::invalid_reply("invalid descriptor READ completion"),
        None,
    )
}

fn failed(e: io::Error) -> OpError {
    OpError::failed(e, None)
}
impl<E> WindowsBackend<E> {
    /// Create a process-path backend with the supplied descriptor engine.
    pub fn process(io: E) -> Self {
        Self {
            io,
            #[cfg(feature = "test-faults")]
            injector: None,
            cwd: None,
            root: None,
            files: HashMap::new(),
            dirs: crate::removal::Directories::new(),
            next: 0,
        }
    }
    #[cfg(feature = "test-faults")]
    /// Install an injector for deterministic backend tests.
    pub fn set_fault_injector(&mut self, injector: Arc<dyn FaultInjector>) {
        self.injector = Some(injector);
    }
    #[cfg(feature = "test-faults")]
    /// Count currently tracked file and directory handles for tests.
    pub fn test_open_handle_count(&self) -> usize {
        self.files.len() + self.dirs.len()
    }
    #[cfg(feature = "test-faults")]
    fn fault(&self, point: OpenFaultPoint) -> IoResult<()> {
        self.injector.as_ref().map_or(Ok(()), |i| i.check(&point))
    }
    pub(crate) fn process_path<'a>(&self, p: &'a Path) -> std::borrow::Cow<'a, Path> {
        if let Some(base) = &self.cwd
            && !p.as_os_str().is_empty()
            && !p.is_absolute()
        {
            return base.join(p).into();
        }
        p.into()
    }
    /// Check whether lookups in this directory ignore case.
    pub fn directory_ignores_case(&self, path: &Path) -> IoResult<bool> {
        native::ignores_case(
            &self.directory_file(path, vfsi_sync::backend::DirectorySymlinkPolicy::Follow)?,
        )
    }
    /// Follow the directory path and collect entries under the supplied traversal budget.
    pub fn listdir_following_path(
        &self,
        dir: &Path,
        masks: AttrMask,
        budget: &mut vfsi_core::internal::TraversalBudget,
    ) -> IoResult<Vec<VfAttrs>> {
        helpers::collect_streamed_directory_entries_with(dir, budget, None, |limit, visit| {
            self.visit_listing(dir, masks, limit, visit)
        })
    }
    /// Remove entries in order. Pass Some(true) for directories or Some(false) for files.
    pub fn remove_entries(
        &mut self,
        files: &[FileOperand],
        directories: Option<bool>,
    ) -> EachResult<()> {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::{DELETE, FILE_ATTRIBUTE_REPARSE_POINT};
        Ok(files
            .iter()
            .map(|operand| {
                let path = entry(operand).map_err(OpError::not_attempted)?;
                let file = match &self.root {
                    Some(root) => root
                        .parent(path)
                        .and_then(|(dir, name)| native::child(&dir, &name, DELETE)),
                    None => native::deletion_handle(&self.process_path(path)),
                }
                .map_err(failed)?;
                let md = file.metadata().map_err(failed)?;
                let directory =
                    md.is_dir() && md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0;
                if !directory
                    && (directories == Some(true) || vfsi_core::path::requires_directory(path))
                {
                    return Err(failed(ErrorKind::NotADirectory.into()));
                }
                if directory && directories == Some(false) {
                    return Err(failed(ErrorKind::IsADirectory.into()));
                }
                native::delete(&file).map_err(failed)
            })
            .collect())
    }
    fn visit_listing(
        &self,
        dir: &Path,
        masks: AttrMask,
        max_entries: usize,
        cb: &mut dyn FnMut(&VfAttrs) -> bool,
    ) -> IoResult<()> {
        let file = self.directory_file(dir, vfsi_sync::backend::DirectorySymlinkPolicy::Follow)?;
        let mut scan = crate::directory::Listing::new(dir, file)?;
        let mut count = 0;
        while max_entries == 0 || count < max_entries {
            let Some(entry) = scan.read(masks)? else {
                break;
            };
            if !cb(&entry) {
                break;
            }
            count += 1;
        }
        Ok(())
    }

    fn attribute_file(
        &self,
        path: &Path,
        follow: bool,
        write: bool,
        resize: bool,
    ) -> IoResult<File> {
        let file = match &self.root {
            Some(root) => root.attrs(path, follow, write, resize),
            None => native::attributes(&self.process_path(path), follow, write, resize),
        }?;
        // Check the opened object before any resize, timestamp or mode change.
        if (write || resize)
            && vfsi_core::path::requires_directory(path)
            && !file.metadata()?.is_dir()
        {
            return Err(ErrorKind::NotADirectory.into());
        }
        Ok(file)
    }
    fn directory_file(
        &self,
        path: &Path,
        policy: vfsi_sync::backend::DirectorySymlinkPolicy,
    ) -> IoResult<File> {
        match &self.root {
            Some(root) => {
                use vfsi_sync::backend::DirectorySymlinkPolicy as Policy;
                match policy {
                    Policy::NoFollow => root.directory(path),
                    _ => root.directory(&root.followed(path, policy == Policy::Follow)?),
                }
            }
            None => crate::directory::open(&self.process_path(path), policy),
        }
    }
    fn handle(&self, f: &FileOperand) -> IoResult<&Open> {
        f.fd()
            .and_then(|id| self.files.get(&id))
            .ok_or_else(|| vfsi_core::internal::errors::from_errno(libc::EBADF))
    }
    fn open(&mut self, p: &Path, flags: i32) -> IoResult<FileOperand>
    where
        E: DescriptorIo,
    {
        use libc::*;
        if flags & (O_CREAT | O_TRUNC) != 0 {
            self.io.check_write_admission()?
        }
        let access = flags & (O_RDWR | O_WRONLY);
        if flags & !(O_RDWR | O_WRONLY | O_CREAT | O_TRUNC | O_APPEND | O_EXCL) != 0 || access == 3
        {
            return Err(ErrorKind::InvalidInput.into());
        }
        if vfsi_core::path::requires_directory(p) {
            return Err(ErrorKind::NotADirectory.into());
        }
        if access == O_RDONLY && flags & (O_APPEND | O_TRUNC) != 0 {
            return Err(ErrorKind::InvalidInput.into());
        }
        let append = flags & O_APPEND != 0;
        let id = self.next.checked_add(1).ok_or(ErrorKind::OutOfMemory)?;
        let append_only = append && flags & O_TRUNC == 0;
        let mut opts = OpenOptions::new();
        opts.read(access != O_WRONLY)
            .write(access != O_RDONLY && !append_only)
            .append(append_only)
            .create(flags & O_CREAT != 0)
            .create_new(flags & O_CREAT != 0 && flags & O_EXCL != 0)
            .truncate(flags & O_TRUNC != 0);
        if access == O_RDONLY && flags & O_CREAT != 0 {
            // OpenOptions requires write intent for creation. Override actual
            // handle rights so subsequent writes still fail on this descriptor.
            use std::os::windows::fs::OpenOptionsExt;
            opts.write(true)
                .access_mode(windows_sys::Win32::Storage::FileSystem::FILE_GENERIC_READ);
        }
        let file = Arc::new(match &self.root {
            Some(root) => root.open(p, flags)?,
            None => opts.open(self.process_path(p))?,
        });
        self.next = id;
        self.files.insert(
            id,
            Open {
                file,
                identity: Default::default(),
                cursor: 0,
                append,
            },
        );
        Ok(FileOperand::from_fd(id))
    }
    // Reject invalid requests before CREATE/TRUNCATE or any buffer mutation.
    // Windows treats the all-ones write offset as an append sentinel.
    fn validate_io(&self, file: &FileOperand, offset: VfOffset, len: usize) -> IoResult<()> {
        if matches!(file, FileOperand::Cwd) {
            return Err(ErrorKind::IsADirectory.into());
        }
        if let Some(p) = file.path() {
            if vfsi_core::path::requires_directory(p) {
                return Err(ErrorKind::NotADirectory.into());
            }
            vfsi_core::path::validate_entry_operand(file)?;
        } else {
            self.handle(file)?;
        }
        let start = match offset {
            VfOffset::At(n) => n,
            VfOffset::Cur if file.fd().is_some() => self.handle(file)?.cursor,
            VfOffset::End => 0,
            _ => return Err(ErrorKind::InvalidInput.into()),
        };
        if start
            .checked_add(len as u64)
            .is_none_or(|n| n > i64::MAX as u64)
        {
            return Err(vfsi_core::internal::errors::from_errno(libc::EOVERFLOW));
        }
        Ok(())
    }
    fn read_source(&self, operand: &FileOperand) -> IoResult<(Arc<File>, u64)> {
        Ok(if let Some(path) = operand.path() {
            (
                Arc::new(match &self.root {
                    Some(root) => root.open(path, libc::O_RDONLY)?,
                    None => File::open(self.process_path(path))?,
                }),
                0,
            )
        } else {
            let h = self.handle(operand)?;
            (h.file.clone(), h.cursor)
        })
    }
    fn read_position(&self, r: &ReadOp) -> IoResult<(Arc<File>, u64)> {
        let (file, cursor) = self.read_source(&r.file)?;
        let offset = match r.offset {
            VfOffset::At(n) => n,
            VfOffset::Cur => cursor,
            VfOffset::End => file.metadata()?.len(),
            _ => return Err(ErrorKind::Unsupported.into()),
        };
        if offset > i64::MAX as u64 {
            return Err(ErrorKind::InvalidInput.into());
        }
        Ok((file, offset))
    }
    fn complete_read<T>(
        &mut self,
        request: &ReadOp,
        offset: u64,
        buffered: bool,
        outcome: OpResult<T>,
        length: impl FnOnce(&T) -> usize,
    ) -> OpResult<T> {
        let bytes = match &outcome {
            Ok(data) => length(data),
            Err(error) => match error.progress() {
                None => return outcome,
                Some(vfsi_core::IoProgress::Read(prefix))
                    if error.state() != FailureState::NotAttempted
                        && prefix.is_buffered() == buffered
                        && vfsi_core::internal::valid_read_prefix(
                            VfOffset::At(offset),
                            request.length,
                            prefix,
                        ) =>
                {
                    prefix.bytes_read()
                }
                _ => return Err(invalid_read()),
            },
        };
        if bytes > request.length {
            return Err(invalid_read());
        }
        if request.offset == VfOffset::Cur
            && let Some(id) = request.file.fd()
        {
            self.files.get_mut(&id).unwrap().cursor = offset + bytes as u64;
        }
        outcome
    }

    // Repeated cursor reads must observe actual preceding byte counts.
    // Distinct descriptors can still share a single ring submission.
    fn read_plan(&self, rs: &[ReadOp]) -> (usize, bool)
    where
        E: DescriptorIo,
    {
        let mut cursors = std::collections::HashSet::new();
        let dependent = rs
            .iter()
            .any(|r| r.offset == VfOffset::Cur && !cursors.insert(r.file.fd()));
        if dependent {
            (1, true)
        } else {
            (self.io.batch_depth().unwrap_or(64).max(1), false)
        }
    }
    fn prepare(&self, r: &ReadOp) -> IoResult<Read> {
        let (file, offset) = self.read_position(r)?;
        let mut data = vfsi_core::internal::reserve_read_buffer(r.length)?;

        data.resize(r.length, 0);
        Ok(Read { file, offset, data })
    }
    fn write_one(&mut self, r: &WriteOp<&FileOperand, &[u8]>) -> OpResult<WriteOutput> {
        let f = r.file();
        let (file, mut offset, append, bytes_written) = (|| -> IoResult<_> {
            let (file, cursor, append) = if let Some(path) = f.path() {
                (
                    Arc::new(if let Some(root) = &self.root {
                        let mut flags = libc::O_WRONLY;
                        if r.creates() {
                            flags |= libc::O_CREAT
                        }
                        if r.truncates() {
                            flags |= libc::O_TRUNC
                        }
                        root.open(path, flags)?
                    } else {
                        OpenOptions::new()
                            .write(true)
                            .create(r.creates())
                            .truncate(r.truncates())
                            .open(self.process_path(path))?
                    }),
                    0,
                    false,
                )
            } else {
                if r.creates() || r.truncates() {
                    return Err(ErrorKind::InvalidInput.into());
                }
                let h = self.handle(f)?;
                (h.file.clone(), h.cursor, h.append)
            };
            let offset = if append || r.offset() == VfOffset::End {
                file.metadata()?.len()
            } else if let VfOffset::At(n) = r.offset() {
                n
            } else {
                cursor
            };
            if offset > (i64::MAX as u64).saturating_sub(r.data().len() as u64) {
                return Err(vfsi_core::internal::errors::from_errno(libc::EOVERFLOW));
            }
            // FILE_WRITE_TO_END_OF_FILE requests a kernel append even when
            // TRUNCATE required opening the handle with FILE_WRITE_DATA.
            let bytes_written =
                file.seek_write(r.data(), if append { u64::MAX } else { offset })?;
            Ok((file, offset, append, bytes_written))
        })()
        .map_err(failed)?;
        if append && bytes_written != 0 {
            // Other opens can change EOF but cannot move this private synchronous handle.
            use std::io::Seek;
            offset = (&*file)
                .stream_position()
                .and_then(|end| {
                    end.checked_sub(bytes_written as u64)
                        .ok_or_else(|| ErrorKind::InvalidData.into())
                })
                .map_err(|cause| {
                    OpError::failed(cause, Some(vfsi_core::IoProgress::Write { bytes_written }))
                })?;
        }
        if r.offset() == VfOffset::Cur
            && let Some(id) = f.fd()
        {
            self.files.get_mut(&id).unwrap().cursor = offset + bytes_written as u64;
        }
        Ok(WriteOutput {
            file: f.clone(),
            offset,
            bytes_written,
            stable: false,
        })
    }
    fn update(&self, a: &VfAttrs, follow: bool) -> IoResult<()>
    where
        E: DescriptorIo,
    {
        use std::time::{Duration, UNIX_EPOCH};
        fn time(sec: i64, nano: u32) -> IoResult<std::time::SystemTime> {
            if nano >= 1_000_000_000 {
                return Err(ErrorKind::InvalidInput.into());
            }
            let d = Duration::from_secs(sec.unsigned_abs());
            let base = if sec < 0 {
                UNIX_EPOCH.checked_sub(d)
            } else {
                UNIX_EPOCH.checked_add(d)
            };
            base.and_then(|t| t.checked_add(Duration::from_nanos(nano.into())))
                .ok_or_else(|| ErrorKind::InvalidInput.into())
        }
        let masks = a.masks;
        let timestamps = AttrMask::ATIME | AttrMask::MTIME;
        if !(masks - (timestamps | AttrMask::SIZE | AttrMask::MODE)).is_empty() {
            return Err(ErrorKind::Unsupported.into());
        }
        let mut times = fs::FileTimes::new();
        if masks.contains(AttrMask::ATIME) {
            times = times.set_accessed(time(a.atime_sec, a.atime_nsec)?);
        }
        if masks.contains(AttrMask::MTIME) {
            times = times.set_modified(time(a.mtime_sec, a.mtime_nsec)?);
        }
        let resize = masks.contains(AttrMask::SIZE);
        if resize {
            self.io.check_write_admission()?
        }
        let owned;
        let file = if matches!(a.file, FileOperand::Cwd) {
            owned = self.attribute_file(Path::new("."), follow, true, resize)?;
            &owned
        } else if let Some(path) = a.file.path() {
            owned = self.attribute_file(
                path,
                follow,
                masks.intersects(timestamps | AttrMask::MODE),
                resize,
            )?;
            &owned
        } else {
            self.handle(&a.file)?.file.as_ref()
        };
        if resize {
            file.set_len(a.size)?;
        }
        if masks.intersects(timestamps) {
            file.set_times(times)?;
        }
        if masks.contains(AttrMask::MODE) {
            let mut permissions = file.metadata()?.permissions();
            permissions.set_readonly(a.mode & 0o222 == 0);
            file.set_permissions(permissions)?;
        }
        Ok(())
    }
    fn attrs(&self, attrs: &mut [VfAttrs], follow: bool) -> EachResult<()> {
        Ok(attrs
            .iter_mut()
            .map(|a| {
                let owned;
                let file = if matches!(a.file, FileOperand::Cwd) {
                    owned = self
                        .attribute_file(Path::new("."), follow, false, false)
                        .map_err(failed)?;
                    &owned
                } else if let Some(path) = a.file.path() {
                    owned = self
                        .attribute_file(path, follow, false, false)
                        .map_err(failed)?;
                    &owned
                } else {
                    self.handle(&a.file).map_err(failed)?.file.as_ref()
                };
                fill_attrs(a, file).map_err(failed)?;
                vfsi_core::internal::validate_attr_path(a).map_err(failed)?;
                Ok(())
            })
            .collect())
    }
}
impl<E: DescriptorIo> HandleBackend for WindowsBackend<E> {
    fn vstatfs_impl(&mut self, files: &[FileOperand]) -> EachResult<FilesystemStats> {
        Ok(files
            .iter()
            .map(|f| {
                match f.path() {
                    Some(path) => self
                        .attribute_file(path, true, false, false)
                        .and_then(|file| native::volume(&file)),
                    None if matches!(f, FileOperand::Cwd) => self
                        .attribute_file(Path::new("."), true, false, false)
                        .and_then(|file| native::volume(&file)),
                    None => self.handle(f).and_then(|h| native::volume(&h.file)),
                }
                .map_err(failed)
            })
            .collect())
    }

    fn chdir(&mut self, path: &Path) -> IoResult<()> {
        let Some(root) = self.root.as_mut() else {
            let p = self.process_path(path);
            native::directory(&p, true)?;
            self.cwd = Some(fs::canonicalize(p)?);
            return Ok(());
        };
        let resolved = root.followed(path, true)?;
        root.directory(&resolved)?;
        root.cwd = resolved;
        Ok(())
    }
    fn getcwd(&self) -> std::path::PathBuf {
        self.root
            .as_ref()
            .map(|r| r.cwd.clone())
            .or_else(|| self.cwd.clone())
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default())
    }
    fn abs_path(&self, path: &Path) -> std::path::PathBuf {
        match &self.root {
            Some(r) => r.unresolved(path).unwrap_or_default(),
            None => self.getcwd().join(path),
        }
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities::HARDLINKS
            | Capabilities::SYMLINKS
            | Capabilities::LSTAT
            | Capabilities::RENAME_NOREPLACE
            | Capabilities::DIRECTORY_HANDLES
            | Capabilities::ANCHORED_REMOVAL
    }
    fn open_object_ref(
        &self,
        file: &FileOperand,
    ) -> IoResult<Option<vfsi_sync::backend::OpenObjectRef<'_>>> {
        let (volume, id) = self.handle(file)?.identity()?;
        Ok(Some(vfsi_sync::backend::OpenObjectRef::Id(FsObjId::new(
            volume, id,
        ))))
    }
    fn open_path_impl(
        &mut self,
        base: VfPathBase,
        path: &Path,
        flags: i32,
        _mode: u32,
    ) -> IoResult<FileOperand> {
        if base == VfPathBase::Abs && !path.has_root() && !path.as_os_str().is_empty() {
            return self.open(&Path::new("/").join(path), flags);
        }
        if path.as_os_str().is_empty() {
            return Err(ErrorKind::InvalidInput.into());
        }
        self.open(path, flags)
    }
    fn open_impl(&mut self, r: &OpenOp) -> IoResult<FileOperand> {
        helpers::native_open_impl_default(self, r)
    }
    fn close_impl(&mut self, f: &FileOperand) -> IoResult<()> {
        f.fd()
            .and_then(|id| self.files.remove(&id))
            .inspect(|h| self.io.closing(&h.file))
            .map(drop)
            .ok_or_else(|| vfsi_core::internal::errors::from_errno(libc::EBADF))
    }
    fn vclose_impl(&mut self, fs: &[FileOperand]) -> EachResult<()> {
        Ok(fs
            .iter()
            .map(|f| self.close_impl(f).map_err(failed))
            .collect())
    }
    fn vfsync_impl(&mut self, fs: &[FileOperand], mode: api::SyncMode) -> EachResult<()> {
        let mut files = Vec::with_capacity(fs.len());
        let mut rejected = Vec::new();
        for (index, file) in fs.iter().enumerate() {
            match self.handle(file) {
                Ok(handle) => files.push(handle.file.clone()),
                Err(error) => rejected.push((index, OpError::not_attempted(error))),
            }
        }
        let results = if files.is_empty() {
            Vec::new()
        } else {
            self.io.sync(&files, mode)
        };
        Ok(vfsi_core::internal::sync_result_slots(
            Ok(results),
            files.len(),
            rejected,
            |_, error| error,
        ))
    }
    fn read_file_impl(&mut self, file: &FileOperand, max_bytes: usize) -> IoResult<Vec<u8>> {
        helpers::native_read_file_impl_default(self, file, max_bytes)
    }
    fn read_into_impl(&mut self, request: &ReadOp, buffer: &mut [u8]) -> IoResult<ReadIntoResult> {
        helpers::native_read_into_impl_default(self, request, buffer)
    }
    fn read_impl(&mut self, r: &ReadOp) -> IoResult<ReadOutput> {
        helpers::native_read_impl_default(self, r)
    }
    fn write_impl(&mut self, r: WriteOp<&FileOperand, &[u8]>) -> IoResult<WriteOutput> {
        helpers::native_write_impl_default(self, r)
    }
    fn seek_impl(&mut self, f: &FileOperand, s: io::SeekFrom) -> IoResult<u64> {
        helpers::native_seek_impl_default(self, f, s)
    }
    fn seek_raw_impl(&mut self, f: &FileOperand, delta: i64, whence: SeekFrom) -> IoResult<i64> {
        let h = self.handle(f)?;
        let base = match whence {
            SeekFrom::Set => 0,
            SeekFrom::Cur => h.cursor,
            SeekFrom::End => h.file.metadata()?.len(),
            _ => return Err(ErrorKind::InvalidInput.into()),
        };
        let pos = helpers::checked_seek_offset(base, delta)?;
        self.files.get_mut(&f.fd().unwrap()).unwrap().cursor = pos as u64;
        Ok(pos)
    }
    fn metadata_impl(
        &mut self,
        t: Target<'_, FileOperand>,
        o: api::AttrsOptions,
    ) -> IoResult<VfAttrs> {
        helpers::native_metadata_impl_default(self, t, o)
    }
    fn set_attributes_impl(&mut self, op: &SetAttrsOp<Target<'_, FileOperand>>) -> IoResult<()> {
        helpers::native_set_attributes_impl_default(self, op)
    }
    fn vsetattrs_impl(&mut self, ops: &[SetAttrsOp<Target<'_, FileOperand>>]) -> EachResult<()> {
        helpers::vsetattrs_typed_default(self, ops)
    }
}
impl<E: DescriptorIo> VectorBackend for WindowsBackend<E> {
    fn copy_tree_impl(
        &mut self,
        src: &Path,
        dst: &Path,
        symlinks: bool,
        _server: bool,
    ) -> IoResult<()> {
        self.io.check_write_admission()?;
        helpers::copy_tree_batches_with(
            self,
            src,
            dst,
            symlinks,
            AttrMask::MODE | AttrMask::SIZE | AttrMask::FILEID,
            |backend, pairs| {
                vfsi_core::internal::collect_vec_result(backend.vcopy_data_impl(pairs), pairs.len())
                    .map_err(IndexedError::into_cause)
                    .map(drop)
            },
            |e| e,
        )
    }
    fn vcopy_data_impl(&mut self, pairs: &[ExtentPair]) -> EachResult<()> {
        self.vcopy_impl(pairs, CopyOptions::default())
    }
    fn vcopy_impl(&mut self, pairs: &[ExtentPair], options: CopyOptions) -> EachResult<()> {
        Ok(pairs
            .iter()
            .map(|p| crate::copy::copy(self, p, options.follow_source_symlinks()).map(|_| ()))
            .collect())
    }
    fn vwrite_adb_impl(&mut self, patterns: &[Adb]) -> IoResult<Vec<usize>> {
        if !patterns.is_empty() {
            self.io.check_write_admission()?
        }
        patterns
            .iter()
            .map(|p| crate::copy::write_blocks(self, p))
            .collect()
    }
    fn vsetattrs_raw_impl(&mut self, attrs: &[VfAttrs]) -> EachResult<()> {
        Ok(attrs
            .iter()
            .map(|a| self.update(a, true).map_err(failed))
            .collect())
    }
    fn vsetattrs_raw_nofollow_impl(&mut self, attrs: &[VfAttrs]) -> EachResult<()> {
        Ok(attrs
            .iter()
            .map(|a| self.update(a, false).map_err(failed))
            .collect())
    }
    fn vhardlink_impl(&mut self, from: &[&Path], to: &[&Path]) -> EachResult<()> {
        if from.len() != to.len() {
            return Err(ErrorKind::InvalidInput.into());
        }
        Ok(from
            .iter()
            .zip(to)
            .map(|(source, link)| {
                match &self.root {
                    Some(root) => root.name_operation(source, link, true, false),
                    None => fs::hard_link(self.process_path(source), self.process_path(link)),
                }
                .map_err(failed)
            })
            .collect())
    }
    fn vsymlink_impl(&mut self, from: &[&Path], to: &[&Path]) -> EachResult<()> {
        use std::os::windows::fs::{symlink_dir, symlink_file};
        if from.len() != to.len() {
            return Err(ErrorKind::InvalidInput.into());
        }
        Ok(from
            .iter()
            .zip(to)
            .map(|(&target, &link)| {
                if let Some(root) = &self.root {
                    return root.symlink(target, link).map_err(failed);
                }
                let link = self.process_path(link);
                let resolved = link.parent().unwrap_or(Path::new("")).join(target);
                if resolved.is_dir() || vfsi_core::path::requires_directory(target) {
                    symlink_dir(target, link)
                } else {
                    symlink_file(target, link)
                }
                .map_err(failed)
            })
            .collect())
    }
    fn vreadlink_impl(&mut self, paths: &[&Path]) -> EachResult<Vec<u8>> {
        Ok(paths
            .iter()
            .map(|p| {
                let target = match &self.root {
                    Some(root) => root
                        .attrs(p, false, false, false)
                        .and_then(|f| native::relative_target(&f, true)),
                    None => fs::read_link(self.process_path(p)),
                }
                .map_err(failed)?;
                target
                    .to_str()
                    .map(|s| s.as_bytes().to_vec())
                    .ok_or_else(|| failed(ErrorKind::InvalidData.into()))
            })
            .collect())
    }
    fn directory_page_batch_size(&self) -> usize {
        32
    }

    fn listdir_page_impl(
        &mut self,
        dir: &Path,
        masks: AttrMask,
        cursor: Option<DirPageCursor>,
        page_size: usize,
        _max_entries: usize,
        follow_symlinks: bool,
    ) -> IoResult<(Vec<VfAttrs>, Option<DirPageCursor>)> {
        crate::directory::page(
            self.dirs.owner,
            dir,
            masks,
            cursor,
            page_size,
            follow_symlinks.into(),
            || self.directory_file(dir, follow_symlinks.into()),
        )
    }
    fn vlistdir_pages_with_policy_impl(
        &mut self,
        dirs: &[&Path],
        masks: AttrMask,
        cursors: Vec<Option<DirPageCursor>>,
        page_size: usize,
        _max_entries: usize,
        policy: vfsi_sync::backend::DirectorySymlinkPolicy,
    ) -> EachResult<BackendDirectoryPage> {
        helpers::collect_directory_pages(dirs, cursors, page_size, |dir, cursor| {
            crate::directory::page(
                self.dirs.owner,
                dir,
                masks,
                cursor,
                page_size,
                policy,
                || self.directory_file(dir, policy),
            )
        })
    }
    fn visit_dir_impl(
        &mut self,
        dir: &Path,
        masks: AttrMask,
        max_entries: usize,
        cb: &mut dyn FnMut(&VfAttrs) -> bool,
    ) -> IoResult<()> {
        self.visit_listing(dir, masks, max_entries, cb)
    }
    fn strict_child_attrs_impl(
        &mut self,
        parent: &Path,
        name: &std::ffi::OsStr,
        masks: AttrMask,
    ) -> IoResult<Option<VfAttrs>> {
        let dir =
            self.directory_file(parent, vfsi_sync::backend::DirectorySymlinkPolicy::NoFollow)?;
        let child = native::child(&dir, name, 0)?;
        let mut attrs = VfAttrs {
            file: FileOperand::from_path_buf(parent.join(name)),
            masks,
            ..Default::default()
        };
        fill_attrs(&mut attrs, &child)?;
        Ok(Some(attrs))
    }

    fn listdir_impl(
        &mut self,
        dir: &Path,
        masks: AttrMask,
        max_count: usize,
        recursive: bool,
    ) -> IoResult<Vec<VfAttrs>> {
        use crate::directory::{Listing, check};
        use windows_sys::Win32::Storage::FileSystem::{FILE_LIST_DIRECTORY, FILE_TRAVERSE};
        let file = self.directory_file(dir, vfsi_sync::backend::DirectorySymlinkPolicy::Follow)?;
        let mut stack = vec![Listing::new(dir, file)?];
        let mut out = Vec::new();
        while let Some(scan) = stack.last_mut() {
            let Some(item) = scan.read(masks)? else {
                stack.pop();
                continue;
            };
            let last = out.len() + 1 == max_count;
            if recursive && !last && item.ftype == VfType::Directory {
                let path = item.file.path().ok_or(ErrorKind::InvalidData)?;
                let name = path.file_name().ok_or(ErrorKind::InvalidData)?;
                let child = check(native::child(
                    &scan.file,
                    name,
                    FILE_LIST_DIRECTORY | FILE_TRAVERSE,
                )?)?;
                stack.push(Listing::new(path, child)?);
            }
            out.push(item);
            if last {
                break;
            }
        }
        Ok(out)
    }
    fn listdir_budgeted_impl(
        &mut self,
        dir: &Path,
        masks: AttrMask,
        budget: &mut vfsi_core::internal::TraversalBudget,
        operation: Option<&'static str>,
    ) -> IoResult<Vec<VfAttrs>> {
        helpers::collect_streamed_directory_entries(self, dir, masks, budget, operation)
    }
    fn vmkdir_impl(&mut self, dirs: &[VfAttrs]) -> EachResult<()> {
        Ok(dirs
            .iter()
            .map(|d| {
                let p = entry(&d.file).map_err(OpError::not_attempted)?;
                match &self.root {
                    Some(root) => root.mkdir(p),
                    None => fs::create_dir(self.process_path(p)),
                }
                .map_err(failed)
            })
            .collect())
    }
    fn vrename_with_options_impl(
        &mut self,
        pairs: &[(FileOperand, FileOperand)],
        mode: api::RenameMode,
    ) -> EachResult<()> {
        match mode {
            api::RenameMode::Replace => self.vrename_impl(pairs),
            api::RenameMode::NoReplace => Ok(pairs
                .iter()
                .map(|(a, b)| {
                    let from = entry(a).map_err(OpError::not_attempted)?;
                    let to = entry(b).map_err(OpError::not_attempted)?;
                    match &self.root {
                        Some(root) => root.name_operation(from, to, false, false),
                        None => {
                            native::rename_new(&self.process_path(from), &self.process_path(to))
                        }
                    }
                    .map_err(failed)
                })
                .collect()),
            _ => Err(ErrorKind::Unsupported.into()),
        }
    }
    fn vrename_impl(&mut self, pairs: &[(FileOperand, FileOperand)]) -> EachResult<()> {
        Ok(pairs
            .iter()
            .map(|(a, b)| {
                let from = entry(a).map_err(OpError::not_attempted)?;
                let to = entry(b).map_err(OpError::not_attempted)?;
                match &self.root {
                    Some(root) => root.name_operation(from, to, false, true),
                    None => fs::rename(self.process_path(from), self.process_path(to)),
                }
                .map_err(failed)
            })
            .collect())
    }
    fn vopen_dirs_impl(&mut self, paths: &[&Path]) -> EachResult<VfDir> {
        Ok(paths
            .iter()
            .map(|p| {
                match &self.root {
                    Some(root) => crate::removal::validate_root(p)
                        .and_then(|_| root.directory(p))
                        .and_then(|file| self.dirs.insert(file)),
                    None => self.dirs.open(&self.process_path(p)),
                }
                .map_err(failed)
            })
            .collect())
    }
    fn close_dir_impl(&mut self, dir: &VfDir) -> IoResult<()> {
        self.dirs.close(dir)
    }
    fn remove_dir_contents_handles_with_options_impl(
        &mut self,
        dirs: &[&VfDir],
        options: RemoveOptions,
    ) -> EachResult<()> {
        crate::removal::validate(options)?;
        Ok(dirs
            .iter()
            .map(|d| self.dirs.empty(d).map_err(failed))
            .collect())
    }
    fn remove_tree_preflight(&self, path: &Path) -> IoResult<()> {
        crate::removal::validate_root(path)
    }
    fn remove_paths_with_options_impl(
        &mut self,
        paths: &[&Path],
        mode: api::RemoveMode,
        options: RemoveOptions,
    ) -> EachResult<()> {
        use api::RemoveMode;
        if paths.is_empty() {
            return Ok(vec![]);
        }
        if matches!(
            mode,
            RemoveMode::Tree | RemoveMode::Contents | RemoveMode::EntryOrTree
        ) {
            crate::removal::validate(options)?;
            return helpers::remove_paths_using(
                self,
                paths,
                mode,
                RemoveOptions::default(),
                |this, p, keep| {
                    match &this.root {
                        Some(root) => root.remove(p, true, keep),
                        None => crate::removal::tree(&this.process_path(p), keep),
                    }
                    .map_err(failed)
                },
            );
        }
        helpers::remove_paths_with_options_impl_default(self, paths, mode, options)
    }
    fn ensure_dir_impl(&mut self, path: &Path, _mode: u32) -> IoResult<()> {
        match &self.root {
            Some(root) => root.ensure(path),
            None => fs::create_dir_all(self.process_path(path)),
        }
    }
    fn vremove_impl(&mut self, files: &[FileOperand]) -> EachResult<()> {
        self.remove_entries(files, None)
    }
    fn vgetattrs_impl(&mut self, a: &mut [VfAttrs]) -> EachResult<()> {
        self.attrs(a, true)
    }
    fn vgetattrs_nofollow_impl(&mut self, a: &mut [VfAttrs]) -> EachResult<()> {
        self.attrs(a, false)
    }
    #[cfg(feature = "test-faults")]
    fn before_open_cleanup(&mut self, index: usize, _file: &FileOperand) -> IoResult<()> {
        self.fault(OpenFaultPoint::BeforeCleanup { index })
    }
    #[cfg(feature = "test-faults")]
    fn before_remove_type(&mut self, index: usize) -> IoResult<()> {
        self.fault(OpenFaultPoint::BeforeRemoveType { index })
    }
    fn vopen_raw_impl(
        &mut self,
        ps: &[&Path],
        flags: &[i32],
        modes: &[u32],
    ) -> EachResult<FileOperand> {
        self.vopen_preflight_impl(ps, flags, modes)?;
        #[cfg(feature = "test-faults")]
        self.fault(OpenFaultPoint::BeforeDispatch { chunk: 0 })?;
        Ok(ps
            .iter()
            .zip(flags)
            .zip(0..)
            .map(|((p, &f), _index)| {
                #[cfg(feature = "test-faults")]
                self.fault(OpenFaultPoint::BeforeRegister { index: _index })
                    .map_err(OpError::not_attempted)?;
                let file = self.open(p, f).map_err(failed)?;
                #[cfg(feature = "test-faults")]
                if let Err(e) = self.fault(OpenFaultPoint::AfterRegister { index: _index }) {
                    let _ = self.close_impl(&file);
                    return Err(failed(e));
                }
                Ok(file)
            })
            .collect())
    }
    fn vwrite_impl(&mut self, rs: &[WriteOp<&FileOperand, &[u8]>]) -> EachResult<WriteOutput> {
        if rs.is_empty() {
            return Ok(vec![]);
        }
        self.io.check_write_admission()?;
        if self.io.batch_depth().is_some() {
            let single = rs.len() == 1;
            let capacity = if single { 0 } else { rs.len() };
            let mut singleton = None;
            let mut jobs = Vec::with_capacity(capacity);
            let mut ranges = Vec::with_capacity(capacity);
            let independent = rs.iter().all(|r| {
                let VfOffset::At(offset) = r.offset() else {
                    return false;
                };
                if r.creates()
                    || r.truncates()
                    || self
                        .validate_io(r.file(), r.offset(), r.data().len())
                        .is_err()
                {
                    return false;
                }
                let Ok(h) = self.handle(r.file()) else {
                    return false;
                };
                if h.append {
                    return false;
                }
                let job = Write {
                    file: h.file.clone(),
                    offset,
                    data: r.data(),
                };
                // A single positional write cannot overlap a sibling.
                if single {
                    singleton = Some(job);
                    return true;
                }
                let Ok((volume, id)) = h.identity() else {
                    return false;
                };
                if !r.data().is_empty() {
                    ranges.push(((volume, id), offset, offset + r.data().len() as u64));
                }
                jobs.push(job);
                true
            });
            if independent {
                ranges.sort_unstable();
                if !ranges
                    .windows(2)
                    .any(|w| w[0].0 == w[1].0 && w[0].2 > w[1].1)
                {
                    let jobs = if single {
                        singleton.as_slice()
                    } else {
                        jobs.as_slice()
                    };
                    let results = self.io.write(jobs);
                    let invalid = || {
                        OpError::unknown(
                            vfsi_core::internal::errors::invalid_reply(
                                "invalid descriptor WRITE completion",
                            ),
                            None,
                        )
                    };
                    if results.len() != rs.len() {
                        return Ok(rs.iter().map(|_| Err(invalid())).collect());
                    }
                    return Ok(rs
                        .iter()
                        .zip(jobs)
                        .zip(results)
                        .map(|((r, job), result)| {
                            let bytes_written = match result {
                                Ok(n) if n > job.data.len() => return Err(invalid()),
                                Err(ref e) if e.progress().is_some_and(|p| !matches!(p,
                                    vfsi_core::IoProgress::Write { bytes_written } if *bytes_written <= job.data.len()
                                )) => return Err(invalid()),
                                value => value?,
                            };
                            Ok(WriteOutput {
                                file: r.file().clone(),
                                offset: job.offset,
                                bytes_written,
                                stable: false,
                            })
                        })
                        .collect());
                }
            }
        }
        Ok(rs
            .iter()
            .map(|r| {
                // Append ignores the caller's position. write_one checks
                // the actual EOF and length before issuing the write.
                let offset = if !r.data().is_empty()
                    && r.file().fd().is_some()
                    && self.handle(r.file()).is_ok_and(|h| h.append)
                {
                    VfOffset::End
                } else {
                    r.offset()
                };
                self.validate_io(r.file(), offset, r.data().len())
                    .map_err(OpError::not_attempted)?;
                let output = self.write_one(r)?;
                #[cfg(feature = "test-faults")]
                if r.file().path().is_some() {
                    self.fault(OpenFaultPoint::BeforePathClose)
                        .map_err(|cause| {
                            OpError::failed(
                                cause,
                                Some(vfsi_core::IoProgress::Write {
                                    bytes_written: output.bytes_written,
                                }),
                            )
                        })?;
                }
                Ok(output)
            })
            .collect())
    }
    fn pinned_path_batch_size(&self) -> usize {
        self.io.batch_depth().unwrap_or(32)
    }
    fn vread_all_with_options_impl(
        &mut self,
        files: &[FileOperand],
        options: ReadAllOptions,
    ) -> EachResult<Vec<u8>> {
        let depth = self.io.batch_depth();
        let memory = options.max_total_bytes().clamp(1, 16 * 1024 * 1024);
        helpers::read_all_pinned_paths(self, files, options, |pending, remaining| {
            if let Some(depth) = depth {
                let size = memory
                    .min(1024 * 1024)
                    .min((memory / pending.clamp(1, depth)).max(4096));
                let count = pending
                    .min(depth)
                    .min((memory / size).max(1))
                    .min(remaining.max(1));
                return (count, size.min((remaining / count).max(1)));
            }
            let width = pending.clamp(1, 32).min(remaining.max(1));
            (width, (remaining / width).clamp(1, 1024 * 1024))
        })
    }

    fn vstream_impl(
        &mut self,
        files: &[FileOperand],
        chunk: usize,
        memory: usize,
        cb: &mut ReadStreamCallback<'_>,
    ) -> VResult<()> {
        if memory == 0 || chunk == 0 {
            return Err(IndexedError::unattributed(ErrorKind::InvalidInput.into()));
        }
        let depth = self.io.batch_depth();
        let batch = depth.unwrap_or(64).max(1);
        let chunk_for = |pending: usize| match depth {
            Some(_) => chunk.min((memory / pending.clamp(1, batch)).max(4096)),
            None => chunk,
        };
        let width = memory.div_ceil(chunk_for(batch)).min(batch);
        for (group, inputs) in files.chunks(width).enumerate() {
            let base = group * width;
            let mut stopped = false;
            // Keep the original file alive across callback-driven path changes.
            // Arc ownership also releases on early stop or unwinding.
            let mut pinned: Vec<Option<Arc<File>>> = vec![None; inputs.len()];
            helpers::stream_read_chunks_indexed(
                inputs,
                chunk_for,
                memory,
                |indices, reads| {
                    let mut ops = Vec::with_capacity(reads.len());
                    for (slot, (&index, read)) in indices.iter().zip(reads.iter()).enumerate() {
                        let error = |cause| IndexedError::at(slot, cause);
                        let file = match &pinned[index] {
                            Some(file) => file.clone(),
                            None => {
                                let file = self.read_source(&read.file).map_err(error)?.0;
                                pinned[index] = Some(file.clone());
                                file
                            }
                        };
                        let VfOffset::At(offset) = read.offset else {
                            return Err(error(ErrorKind::InvalidInput.into()));
                        };
                        let mut data =
                            vfsi_core::internal::reserve_read_buffer(read.length).map_err(error)?;
                        data.resize(read.length, 0);
                        ops.push(Read { file, offset, data });
                    }
                    let results = self.io.read(ops);
                    if results.len() != reads.len() {
                        return Err(IndexedError::unattributed(ErrorKind::InvalidData.into()));
                    }
                    reads
                        .iter()
                        .zip(results)
                        .enumerate()
                        .map(|(slot, (r, data))| {
                            let data = data.map_err(|cause| IndexedError::at(slot, cause))?;
                            let VfOffset::At(offset) = r.offset else {
                                unreachable!()
                            };
                            Ok(ReadOutput {
                                file: r.file.clone(),
                                offset,
                                eof: data.is_empty(),
                                data,
                            })
                        })
                        .collect()
                },
                |index, read| {
                    stopped = !cb(base + index, read.offset, &read.data, read.eof);
                    !stopped
                },
            )
            .map_err(|e| e.map_index(|n| n + base))?;
            if stopped {
                break;
            }
        }
        Ok(())
    }
    fn vread_into_impl(
        &mut self,
        reads: &[ReadOp],
        buffers: &mut [&mut [u8]],
    ) -> EachResult<ReadIntoResult> {
        if reads.len() != buffers.len()
            || reads
                .iter()
                .zip(buffers.iter())
                .any(|(r, b)| r.length != b.len())
        {
            return Err(ErrorKind::InvalidInput.into());
        }
        let (depth, ordered) = self.read_plan(reads);
        let mut out = Vec::with_capacity(reads.len());
        let mut start = 0;
        while start < reads.len() {
            let n = depth.min(reads.len() - start);
            let batch = &reads[start..start + n];
            let mut singleton = None;
            let mut jobs = Vec::with_capacity(if n == 1 { 0 } else { n });
            let positions: Vec<_> = batch
                .iter()
                .zip(&mut buffers[start..start + n])
                .map(|(r, buf)| {
                    self.validate_io(&r.file, r.offset, r.length)
                        .map_err(OpError::not_attempted)?;
                    let (file, offset) = self.read_position(r).map_err(failed)?;
                    let job = ReadInto {
                        file,
                        offset,
                        data: buf,
                    };
                    if n == 1 {
                        singleton = Some(job)
                    } else {
                        jobs.push(job)
                    }
                    Ok(offset)
                })
                .collect();
            let jobs = if n == 1 {
                singleton.as_mut_slice()
            } else {
                jobs.as_mut_slice()
            };
            let expected = jobs.len();
            let results = if ordered {
                WindowsIo.read_into(jobs)
            } else {
                self.io.read_into(jobs)
            };
            let mut results = checked_reads(results, expected);
            for (r, pos) in batch.iter().zip(positions) {
                out.push(pos.and_then(|offset| {
                    let bytes_read = self.complete_read(
                        r,
                        offset,
                        true,
                        results.next().ok_or_else(invalid_read)?,
                        |n| *n,
                    )?;
                    Ok(ReadIntoResult {
                        file: r.file.clone(),
                        offset,
                        bytes_read,
                        eof: r.length != 0 && bytes_read == 0,
                    })
                }));
            }
            start += n;
        }
        Ok(out)
    }
    fn vread_impl(&mut self, mut rs: &[ReadOp]) -> EachResult<ReadOutput> {
        // Reject impossible owned buffers before dispatching any siblings.
        if rs.iter().any(|r| r.length > isize::MAX as usize) {
            return Err(vfsi_core::internal::errors::file_too_large());
        }
        let (depth, ordered) = self.read_plan(rs);
        let mut out = Vec::with_capacity(rs.len());
        while !rs.is_empty() {
            let n = depth.min(rs.len());
            let (batch, rest) = rs.split_at(n);
            rs = rest;
            let mut ops = Vec::with_capacity(n);
            let positions: Vec<_> = batch
                .iter()
                .map(|r| {
                    self.validate_io(&r.file, r.offset, r.length)
                        .map_err(OpError::not_attempted)?;
                    self.prepare(r).map_err(failed).map(|op| {
                        let offset = op.offset;
                        ops.push(op);
                        offset
                    })
                })
                .collect();
            let expected = ops.len();
            let results = if ordered {
                WindowsIo.read_outcomes(ops)
            } else {
                self.io.read_outcomes(ops)
            };
            let mut results = checked_reads(results, expected);
            for (r, pos) in batch.iter().zip(positions) {
                out.push(pos.and_then(|offset| {
                    let data = self.complete_read(
                        r,
                        offset,
                        false,
                        results.next().ok_or_else(invalid_read)?,
                        Vec::len,
                    )?;
                    Ok(ReadOutput {
                        file: r.file.clone(),
                        offset,
                        eof: r.length > 0 && data.is_empty(),
                        data,
                    })
                }));
            }
        }
        Ok(out)
    }
}
