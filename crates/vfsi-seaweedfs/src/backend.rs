use super::*;
use api::{RenameMode, SetAttrsOp, Target};

pub(super) fn offset(at: VfOffset, current: Option<u64>, end: u64) -> IoResult<u64> {
    Ok(match at {
        VfOffset::At(n) => n,
        VfOffset::Cur => current.ok_or(ErrorKind::InvalidInput)?,
        VfOffset::End => end,
        _ => return Err(unsupported()),
    })
}
impl HandleBackend for SeaweedFs {
    fn capabilities(&self) -> Capabilities {
        if self.read_only {
            Capabilities::LSTAT
        } else {
            Capabilities::RENAME_NOREPLACE | Capabilities::LSTAT
        }
    }
    fn open_impl(&mut self, op: &OpenOp) -> IoResult<FileOperand> {
        helpers::native_open_impl_default(self, op)
    }
    fn open_path_impl(
        &mut self,
        _: VfPathBase,
        path: &Path,
        flags: i32,
        mode: u32,
    ) -> IoResult<FileOperand> {
        self.vopen_raw_impl(&[path], &[flags], &[mode])?
            .pop()
            .unwrap()
            .map_err(OpError::into_cause)
    }
    fn close_impl(&mut self, f: &FileOperand) -> IoResult<()> {
        self.handles
            .remove(&f.fd().ok_or_else(invalid_fd)?)
            .ok_or_else(invalid_fd)?;
        Ok(())
    }
    fn vclose_impl(&mut self, fs: &[FileOperand]) -> EachResult<()> {
        Ok(fs
            .iter()
            .map(|f| self.close_impl(f).map_err(failed))
            .collect())
    }
    fn read_impl(&mut self, r: &ReadOp) -> IoResult<ReadOutput> {
        helpers::native_read_impl_default(self, r)
    }
    fn write_impl(&mut self, w: WriteOp<&FileOperand, &[u8]>) -> IoResult<WriteOutput> {
        helpers::native_write_impl_default(self, w)
    }
    fn seek_impl(&mut self, f: &FileOperand, pos: Seek) -> IoResult<u64> {
        let h = self
            .handles
            .get_mut(&f.fd().ok_or_else(invalid_fd)?)
            .ok_or_else(invalid_fd)?;
        h.offset = match pos {
            Seek::Start(n) => Some(n),
            Seek::Current(n) => h.offset.checked_add_signed(n),
            Seek::End(n) => size(&h.object.entry).checked_add_signed(n),
        }
        .ok_or(ErrorKind::InvalidInput)?;
        Ok(h.offset)
    }
    fn vfsync_impl(&mut self, files: &[FileOperand], _: api::SyncMode) -> EachResult<()> {
        // Every mutation requests synchronous data and metadata persistence.
        Ok(files
            .iter()
            .map(|f| {
                if f.fd().is_some_and(|fd| self.handles.contains_key(&fd)) {
                    Ok(())
                } else {
                    Err(failed(invalid_fd()))
                }
            })
            .collect())
    }
    fn metadata_impl(
        &mut self,
        target: Target<'_, FileOperand>,
        options: api::AttrsOptions,
    ) -> IoResult<VfAttrs> {
        helpers::native_metadata_impl_default(self, target, options)
    }
    fn set_attributes_impl(&mut self, op: &SetAttrsOp<Target<'_, FileOperand>>) -> IoResult<()> {
        self.update_attrs(op).map_err(OpError::into_cause)
    }
    fn vsetattrs_impl(&mut self, ops: &[SetAttrsOp<Target<'_, FileOperand>>]) -> EachResult<()> {
        Ok(ops.iter().map(|op| self.update_attrs(op)).collect())
    }
}

// insert_fd uses every positive i32. Check the table first because a successful
// create or truncate is already visible by the time we register the handle.
fn check_descriptor_capacity(count: usize) -> OpResult<()> {
    if count >= i32::MAX as usize {
        return Err(OpError::not_attempted(IoError::from_raw_os_error(
            libc::EMFILE,
        )));
    }
    Ok(())
}

struct Cursor {
    path: String,
    pending: Arc<Vec<Entry>>,
    index: usize,
    after: Option<String>,
}

impl VectorBackend for SeaweedFs {
    fn vsymlink_impl(&mut self, targets: &[&Path], links: &[&Path]) -> EachResult<()> {
        if targets.len() != links.len() {
            return Err(ErrorKind::InvalidInput.into());
        }
        Ok(targets
            .iter()
            .zip(links)
            .map(|(target, link)| self.symlink_one(target, link))
            .collect())
    }

    fn vreadlink_impl(&mut self, paths: &[&Path]) -> EachResult<Vec<u8>> {
        let files = paths
            .iter()
            .map(|p| FileOperand::from_path_buf(p.to_path_buf()))
            .collect::<Vec<_>>();
        Ok(self
            .objects(Use::Attrs, files.iter())?
            .into_iter()
            .map(|result| {
                let entry = result.map_err(failed)?.entry;
                if metadata(&entry).map_err(failed)?.1 != VfType::Symlink {
                    return Err(failed(ErrorKind::InvalidInput.into()));
                }
                let attrs = Arc::unwrap_or_clone(entry)
                    .attributes
                    .ok_or_else(|| failed(ErrorKind::InvalidData.into()))?;
                Ok(attrs.symlink_target.into_bytes())
            })
            .collect())
    }
    fn vgetattrs_impl(&mut self, attrs: &mut [VfAttrs]) -> EachResult<()> {
        self.attrs(attrs, true)
    }
    fn vgetattrs_nofollow_impl(&mut self, attrs: &mut [VfAttrs]) -> EachResult<()> {
        self.attrs(attrs, false)
    }
    fn vopen_raw_impl(
        &mut self,
        paths: &[&Path],
        flags: &[i32],
        modes: &[u32],
    ) -> EachResult<FileOperand> {
        self.vopen_preflight_impl(paths, flags, modes)?;
        let read_only = self.read_only;
        let denied = |f: i32| {
            read_only && f & (libc::O_ACCMODE | libc::O_CREAT | libc::O_TRUNC | libc::O_APPEND) != 0
        };
        let files = paths
            .iter()
            .zip(flags)
            .filter(|(_, f)| !denied(**f))
            .map(|(p, _)| FileOperand::from_os_path(p))
            .collect::<Vec<_>>();
        let usage = if read_only {
            Use::ReadOnlyOpen
        } else {
            Use::Fresh
        };
        let mut objects = self.objects(usage, files.iter())?.into_iter();
        let mut seen = std::collections::HashSet::new();
        Ok(flags
            .iter()
            .copied()
            .enumerate()
            .map(|(i, flags)| {
                if denied(flags) {
                    return Err(OpError::not_attempted(IoError::from_raw_os_error(
                        libc::EROFS,
                    )));
                }
                let old = objects.next().unwrap();
                let path = self.path(paths[i]).map_err(OpError::not_attempted)?;
                check_descriptor_capacity(self.handles.len())?;
                let old = if seen.contains(&path) {
                    self.driver.run(self.remote.object(&path))
                } else {
                    old
                };
                if flags & (libc::O_TRUNC | libc::O_CREAT) != 0 {
                    seen.insert(path.clone());
                }
                let object = self.open_object(&path, old, flags, modes[i])?;
                let fd = vfsi_core::insert_fd(
                    &mut self.next_fd,
                    &mut self.handles,
                    Handle {
                        object,
                        path: Some(path),
                        flags,
                        offset: 0,
                    },
                )
                .map_err(failed)?;
                Ok(FileOperand::from_fd(fd))
            })
            .collect())
    }

    fn vread_impl(&mut self, reads: &[ReadOp]) -> EachResult<ReadOutput> {
        let started = self
            .remote
            .metrics
            .as_ref()
            .map(|_| std::time::Instant::now());
        let result = self.read_ranges(reads);
        if let (Some(m), Some(start)) = (&self.remote.metrics, started) {
            m.completed(start, reads.len(), &result, |r| r.data.len());
        }
        result
    }

    fn vread_all_with_options_impl(
        &mut self,
        files: &[FileOperand],
        options: ReadAllOptions,
    ) -> EachResult<Vec<u8>> {
        let started = self
            .remote
            .metrics
            .as_ref()
            .map(|_| std::time::Instant::now());
        let result = self.read_files(files, options);
        if let (Some(m), Some(start)) = (&self.remote.metrics, started) {
            m.completed(start, files.len(), &result, Vec::len);
        }
        result
    }

    fn vwrite_impl(&mut self, writes: &[WriteOp<&FileOperand, &[u8]>]) -> EachResult<WriteOutput> {
        Ok(writes.iter().map(|w| self.write_one(w)).collect())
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
    fn visit_dir_impl(
        &mut self,
        dir: &Path,
        masks: AttrMask,
        max_entries: usize,
        cb: &mut dyn FnMut(&VfAttrs) -> bool,
    ) -> IoResult<()> {
        let mut cursor = None;
        let mut remaining = if max_entries == 0 {
            usize::MAX
        } else {
            max_entries
        };
        while remaining != 0 {
            let (entries, next) = self.listdir_page_impl(
                dir,
                masks,
                cursor,
                remaining.min(512),
                remaining,
                DirectorySymlinkPolicy::NoFollow,
            )?;
            remaining -= entries.len();
            for e in &entries {
                if !cb(e) {
                    return Ok(());
                }
            }
            if next.is_none() {
                break;
            }
            cursor = next;
        }
        Ok(())
    }
    fn listdir_page_impl(
        &mut self,
        dir: &Path,
        masks: AttrMask,
        cursor: Option<DirPageCursor>,
        page_size: usize,
        max_entries: usize,
        _: DirectorySymlinkPolicy,
    ) -> IoResult<(Vec<VfAttrs>, Option<DirPageCursor>)> {
        if page_size == 0 {
            return Err(ErrorKind::InvalidInput.into());
        }
        self.sync_cache();
        let state = self.prepare_page(dir, cursor)?;
        let page = self.driver.run(state.fetch(&self.remote, max_entries))?;
        self.finish_page(dir, masks, page_size, page)
    }

    fn native_tree_impl(
        &mut self,
        root: &Path,
        limits: ResourceLimits,
    ) -> IoResult<Option<Vec<api::DirectoryListing>>> {
        if !self.read_only || self.cache.is_some() {
            return Ok(None);
        }
        let path = self.path(root)?;
        self.driver.run(self.remote.inventory(root, &path, limits))
    }

    fn directory_page_batch_size(&self) -> usize {
        self.remote.policy.concurrency.min(32)
    }

    fn vlistdir_pages_impl(
        &mut self,
        dirs: &[&Path],
        masks: AttrMask,
        cursors: Vec<Option<DirPageCursor>>,
        page_size: usize,
        max_entries: usize,
        symlinks: DirectorySymlinkPolicy,
    ) -> EachResult<BackendDirectoryPage> {
        use futures_util::{StreamExt, stream};
        if dirs.len() != cursors.len() || page_size == 0 {
            return Err(ErrorKind::InvalidInput.into());
        }
        if dirs.len() <= 1 {
            return helpers::vlistdir_pages_impl_default(
                self,
                dirs,
                masks,
                cursors,
                page_size,
                max_entries,
                symlinks,
            );
        }
        self.sync_cache();
        let width = self.directory_page_batch_size();
        let states: Vec<_> = dirs
            .iter()
            .zip(cursors)
            .map(|(dir, cursor)| self.prepare_page(dir, cursor))
            .collect();
        // Keep the immutable transport borrowed during I/O. Apply cache updates
        // in operand order once all sibling results have been received.
        let remote = &self.remote;
        let pages = self.driver.run(async {
            Ok(stream::iter(states)
                .map(|state| async move { state?.fetch(remote, max_entries).await })
                .buffered(width)
                .collect::<Vec<_>>()
                .await)
        })?;
        Ok(dirs
            .iter()
            .zip(pages)
            .map(|(dir, page)| {
                page.and_then(|page| self.finish_page(dir, masks, page_size, page))
                    .map(|(entries, next)| {
                        let children = (0..entries.len()).map(|_| None).collect();
                        (entries, next, children)
                    })
                    .map_err(|error| {
                        if vfsi_core::transport_kind(&error).is_some() {
                            vfsi_core::OpError::unknown(error, None)
                        } else {
                            failed(error)
                        }
                    })
            })
            .collect())
    }
    fn vmkdir_impl(&mut self, dirs: &[VfAttrs]) -> EachResult<()> {
        Ok(dirs
            .iter()
            .map(|d| {
                let path = self.operand(&d.file).map_err(failed)?;
                self.create_dir(&path, d.mode)
            })
            .collect())
    }
    fn vremove_impl(&mut self, files: &[FileOperand]) -> EachResult<()> {
        Ok(files.iter().map(|f| self.remove_one(f)).collect())
    }
    fn remove_paths_with_options_impl(
        &mut self,
        objs: &[&Path],
        mode: api::RemoveMode,
        options: RemoveOptions,
    ) -> EachResult<()> {
        if !objs.is_empty() {
            self.require_writable()?;
        }
        let saved = self.cache.take();
        let removing = std::mem::replace(&mut self.removing, true);
        let result = helpers::remove_paths_with_options_impl_default(self, objs, mode, options);
        self.removing = removing;
        self.cache = saved;
        self.invalidate();
        result
    }
    fn remove_tree_preflight(&self, path: &Path) -> IoResult<()> {
        self.mutable_path(path).map(drop)
    }
    fn vrename_impl(&mut self, pairs: &[(FileOperand, FileOperand)]) -> EachResult<()> {
        self.vrename_with_options_impl(pairs, RenameMode::Replace)
    }
    fn vrename_with_options_impl(
        &mut self,
        pairs: &[(FileOperand, FileOperand)],
        mode: RenameMode<'_>,
    ) -> EachResult<()> {
        if !pairs.is_empty() && !matches!(mode, RenameMode::Replace | RenameMode::NoReplace) {
            return Err(unsupported());
        }
        Ok(pairs
            .iter()
            .map(|(a, b)| self.rename_one(a, b, mode == RenameMode::NoReplace))
            .collect())
    }
    fn vcopy_impl(&mut self, pairs: &[ExtentPair], opts: CopyOptions) -> EachResult<()> {
        Ok(pairs.iter().map(|pair| self.copy_one(pair, opts)).collect())
    }
    fn vcopy_data_impl(&mut self, pairs: &[ExtentPair]) -> EachResult<()> {
        self.vcopy_impl(pairs, CopyOptions::new())
    }
}

fn listing_attrs(dir: &Path, masks: AttrMask, entries: &[Entry]) -> IoResult<Vec<VfAttrs>> {
    entries
        .iter()
        .map(|e| {
            attributes(
                FileOperand::from_path_buf(dir.join(&e.name)),
                masks,
                e,
                false,
            )
        })
        .collect::<IoResult<Vec<_>>>()
}

impl Cursor {
    async fn fetch(mut self, remote: &Remote, max_entries: usize) -> IoResult<(Self, bool)> {
        if self.index < self.pending.len() || self.after.is_none() {
            return Ok((self, false));
        }
        let after = self.after.take().unwrap();
        let first = after.is_empty();
        // A bounded lookahead amortizes one-entry probes while distinguishing
        // complete directories from listings needing a continuation.
        let fetch = if max_entries == 0 {
            1024
        } else {
            max_entries.min(1024)
        };
        let mut rows = remote.list(&self.path, after, fetch as u32 + 1).await?;
        if first && rows.is_empty() {
            remote.check_directory(&self.path).await?;
        }
        if rows.len() > fetch {
            rows.pop();
            self.after = Some(rows.last().unwrap().name.clone());
        }
        let complete = first && self.after.is_none();
        if complete && remote.cache.is_some() {
            rows.shrink_to_fit();
        }
        self.pending = Arc::new(rows);
        self.index = 0;
        Ok((self, complete))
    }
}

impl SeaweedFs {
    fn prepare_page(&mut self, dir: &Path, cursor: Option<DirPageCursor>) -> IoResult<Cursor> {
        // Filer keys are literal. A link is never expanded on descent.
        let path = self.path(dir)?;
        if let Some(cursor) = cursor {
            let state = cursor.into_state::<Cursor>()?;
            if state.path != path {
                return Err(ErrorKind::InvalidInput.into());
            }
            return Ok(state);
        }
        let cached = self.cache.as_mut().and_then(|cache| cache.listing(&path));
        if cached.is_some() {
            metrics::count(&self.remote.metrics, |m| &m.listing_hits);
        }
        Ok(Cursor {
            path,
            after: cached.is_none().then(String::new),
            pending: cached.unwrap_or_default(),
            index: 0,
        })
    }

    fn finish_page(
        &mut self,
        dir: &Path,
        masks: AttrMask,
        page_size: usize,
        (mut state, complete): (Cursor, bool),
    ) -> IoResult<(Vec<VfAttrs>, Option<DirPageCursor>)> {
        if complete && let Some(cache) = &mut self.cache {
            cache.store_listing(&state.path, &state.pending);
        }
        let end = (state.index + page_size.min(512)).min(state.pending.len());
        let attrs = listing_attrs(dir, masks, &state.pending[state.index..end])?;
        state.index = end;
        let next = (state.index < state.pending.len() || state.after.is_some())
            .then(|| DirPageCursor::new(state));
        Ok((attrs, next))
    }

    fn read_ranges(&mut self, reads: &[ReadOp]) -> EachResult<ReadOutput> {
        let objects = self.objects(Use::Read, reads.iter().map(|r| &r.file))?;
        // Positioned reads never move a cursor. The nth relative read on one
        // descriptor waits only for the earlier relative reads on that handle.
        let mut waves = Vec::new();
        let mut depth = HashMap::new();
        for (i, (r, obj)) in reads.iter().zip(objects).enumerate() {
            let wave = match (r.offset, r.file.fd()) {
                (VfOffset::Cur, Some(fd)) => {
                    let n = depth.entry(fd).or_insert(0usize);
                    *n += 1;
                    *n - 1
                }
                _ => 0,
            };
            if wave == waves.len() {
                waves.push(Vec::new());
            }
            waves[wave].push((i, obj));
        }
        let mut out: Vec<_> = (0..reads.len()).map(|_| None).collect();
        for wave in waves {
            let mut slots = Vec::with_capacity(wave.len());
            let mut jobs = Vec::with_capacity(wave.len());
            for (i, obj) in wave {
                let r = &reads[i];
                let handle = r.file.fd().and_then(|fd| self.handles.get(&fd));
                let job = obj.and_then(|obj| {
                    if handle.is_some_and(|h| h.flags & libc::O_ACCMODE == libc::O_WRONLY) {
                        return Err(invalid_fd());
                    }
                    let end = size(&obj.entry);
                    let at = offset(r.offset, handle.map(|h| h.offset), end)?;
                    slots.push((i, at, end));
                    Ok((obj, at, r.length))
                });
                match job {
                    Ok(job) => jobs.push(job),
                    Err(e) => out[i] = Some(Err(failed(e))),
                }
            }
            if jobs.is_empty() {
                continue;
            }
            let results = self
                .driver
                .run(async { Ok(self.remote.read_windows(jobs).await) })?;
            for ((i, at, end), data) in slots.into_iter().zip(results) {
                let r = &reads[i];
                out[i] = Some(data.map_err(failed).map(|data| {
                    let next = at + data.len() as u64;
                    if r.offset == VfOffset::Cur
                        && let Some(h) = r.file.fd().and_then(|fd| self.handles.get_mut(&fd))
                    {
                        h.offset = next;
                    }
                    ReadOutput {
                        file: r.file.clone(),
                        offset: at,
                        eof: r.length != 0 && next >= end,
                        data,
                    }
                }));
            }
        }
        Ok(out.into_iter().map(Option::unwrap).collect())
    }
    fn read_files(
        &mut self,
        files: &[FileOperand],
        options: ReadAllOptions,
    ) -> EachResult<Vec<u8>> {
        let objects = self.objects(Use::Read, files.iter())?;
        let mut left = options.max_total_bytes();
        let jobs: Vec<IoResult<(Object, u64, usize)>> = files
            .iter()
            .zip(objects)
            .map(|(file, obj)| {
                let obj = obj?;
                self.remote.check_read(&obj.entry)?;
                if file
                    .fd()
                    .and_then(|fd| self.handles.get(&fd))
                    .is_some_and(|h| h.flags & libc::O_ACCMODE == libc::O_WRONLY)
                {
                    return Err(invalid_fd());
                }
                let n = usize::try_from(size(&obj.entry)).map_err(|_| ErrorKind::FileTooLarge)?;
                // A request that cannot run must not consume the budget
                // of a later healthy sibling.
                if n > self.remote.policy.max_bytes {
                    return Err(ErrorKind::FileTooLarge.into());
                }
                left = left.checked_sub(n).ok_or(ErrorKind::FileTooLarge)?;
                Ok((obj, 0, n))
            })
            .collect();
        let fills = self.cache.as_ref().map(|_| {
            files
                .iter()
                .zip(&jobs)
                .enumerate()
                .filter_map(|(i, (f, job))| {
                    let (obj, _, _) = job.as_ref().ok()?;
                    if f.fd().is_some() || obj.cached.is_some() {
                        return None;
                    }
                    Some((i, self.operand(f).ok()?, cache::project(&obj.entry)))
                })
                .collect::<Vec<_>>()
        });
        let data = self
            .driver
            .run(async { Ok(self.remote.read_many(jobs).await) })?;
        if let (Some(cache), Some(fills)) = (&mut self.cache, fills) {
            for (i, path, e) in fills {
                if let Ok(bytes) = &data[i] {
                    cache.store(path, &e, Some(bytes))
                }
            }
        }
        Ok(data.into_iter().map(|r| r.map_err(failed)).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_descriptor_table_rejects_open_before_publication() {
        check_descriptor_capacity(i32::MAX as usize - 1).unwrap();
        let error = check_descriptor_capacity(i32::MAX as usize).unwrap_err();
        assert_eq!(error.state(), vfsi_core::FailureState::NotAttempted);
        assert_eq!(error.cause().raw_os_error(), Some(libc::EMFILE));
    }

    #[test]
    #[ignore = "requires a live disposable filer"]
    fn live_open_wraps_without_replacing_an_existing_handle() -> IoResult<()> {
        let address = std::env::var("VFSI_SEAWEEDFS").unwrap();
        let admin = SeaweedFs::connect(address.clone())?;
        let root = format!("/vfsi-wrap-{}", std::process::id());
        admin.mkdir(&root)?;
        let mut fs = SeaweedFs::builder(address)
            .root(&root)
            .connect()?
            .into_inner()
            .unwrap();
        let flags = libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY;
        let first = fs.open_path_impl(VfPathBase::Cwd, Path::new("first"), flags, 0o644)?;
        assert_eq!(first.fd(), Some(1));
        fs.next_fd = i32::MAX;
        let second = fs.open_path_impl(VfPathBase::Cwd, Path::new("second"), flags, 0o644)?;
        assert_eq!(second.fd(), Some(2));
        assert_eq!(fs.operand(&first)?, format!("{root}/first"));
        assert_eq!(fs.operand(&second)?, format!("{root}/second"));
        fs.close_impl(&first)?;
        fs.close_impl(&second)?;
        admin.remove_tree(root)?;
        Ok(())
    }
}
