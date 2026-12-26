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
                let old = if seen.contains(&path) {
                    self.driver.run(self.remote.object(&path))
                } else {
                    old
                };
                if flags & (libc::O_TRUNC | libc::O_CREAT) != 0 {
                    seen.insert(path.clone());
                }
                let object = self.open_object(&path, old, flags, modes[i])?;
                let fd = self.next;
                self.next = fd
                    .checked_add(1)
                    .ok_or_else(|| failed(IoError::from_raw_os_error(libc::EMFILE)))?;
                self.handles.insert(
                    fd,
                    Handle {
                        object,
                        path: Some(path),
                        flags,
                        offset: 0,
                    },
                );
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
        let path = self.path(dir)?;
        // The filer resolves literal keys and does not expand symlinks. Never
        // substitute the target of a link, even when ordinary lookup permits it.
        self.sync_cache();
        let count = page_size.min(512);
        // The portable visitor starts with a one-entry probe. Amortize that
        // round trip over a bounded filer page, retaining only projected rows.
        let mut state = if let Some(cursor) = cursor {
            let state = cursor.into_state::<Cursor>()?;
            if path != state.path {
                return Err(ErrorKind::InvalidInput.into());
            }
            state
        } else {
            Cursor {
                path: path.clone(),
                pending: Default::default(),
                index: 0,
                after: Some(String::new()),
            }
        };
        if state.index == state.pending.len() {
            let after = state.after.take().ok_or(ErrorKind::InvalidInput)?;
            let first = after.is_empty();
            // Keep the public page small while amortizing metadata RPCs.
            // Fetch one lookahead row to distinguish a complete listing.
            let fetch = if max_entries == 0 {
                1024
            } else {
                max_entries.clamp(1, 1024)
            };
            let limit = fetch as u32 + 1;
            let cached = if first {
                self.cache.as_mut().and_then(|c| c.listing(&path))
            } else {
                None
            };
            state.pending = if let Some(rows) = cached {
                metrics::count(&self.remote.metrics, |c| &c.listing_hits);
                rows
            } else {
                let mut rows = self.driver.run(async {
                    let rows = self.remote.list(&path, after, limit).await?;
                    // An empty ListEntries reply can also indicate a missing directory.
                    if first && rows.is_empty() {
                        self.remote.check_directory(&path).await?;
                    }
                    Ok(rows)
                })?;
                if rows.len() > fetch {
                    rows.pop();
                    state.after = Some(rows.last().unwrap().name.clone());
                } else if first && self.cache.is_some() {
                    rows.shrink_to_fit();
                }
                let rows = Arc::new(rows);
                if first
                    && state.after.is_none()
                    && let Some(cache) = &mut self.cache
                {
                    cache.store_listing(&path, &rows);
                }
                rows
            };
            state.index = 0;
        }
        let end = (state.index + count).min(state.pending.len());
        let attrs = listing_attrs(dir, masks, &state.pending[state.index..end])?;
        state.index = end;
        let next = (state.index < state.pending.len() || state.after.is_some())
            .then(|| DirPageCursor::new(state));
        Ok((attrs, next))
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

impl SeaweedFs {
    fn read_ranges(&mut self, reads: &[ReadOp]) -> EachResult<ReadOutput> {
        let objects = self.objects(Use::Read, reads.iter().map(|r| &r.file))?;
        // Only cursor-relative reads depend on earlier successful results.
        if reads.len() > 1 && reads.iter().all(|r| matches!(r.offset, VfOffset::At(_))) {
            let mut ends = Vec::with_capacity(reads.len());
            let jobs = reads
                .iter()
                .zip(objects)
                .map(|(r, obj)| {
                    ends.push(obj.as_ref().map_or(0, |o| size(&o.entry)));
                    if r.file
                        .fd()
                        .and_then(|fd| self.handles.get(&fd))
                        .is_some_and(|h| h.flags & libc::O_ACCMODE == libc::O_WRONLY)
                    {
                        return Err(invalid_fd());
                    }
                    Ok((obj?, offset(r.offset, None, 0)?, r.length))
                })
                .collect();
            let results = self
                .driver
                .run(async { Ok(self.remote.read_many(jobs).await) })?;
            return Ok(reads
                .iter()
                .zip(ends)
                .zip(results)
                .map(|((r, end), data)| {
                    let data = data.map_err(failed)?;
                    let at = offset(r.offset, None, 0).map_err(failed)?;
                    Ok(ReadOutput {
                        file: r.file.clone(),
                        offset: at,
                        eof: r.length != 0 && at + data.len() as u64 >= end,
                        data,
                    })
                })
                .collect());
        }
        let mut out = Vec::with_capacity(reads.len());
        for (r, obj) in reads.iter().zip(objects) {
            let one = || -> IoResult<ReadOutput> {
                let obj = obj?;
                let handle = r
                    .file
                    .fd()
                    .map(|fd| self.handles.get_mut(&fd).ok_or_else(invalid_fd))
                    .transpose()?;
                if handle
                    .as_ref()
                    .is_some_and(|h| h.flags & libc::O_ACCMODE == libc::O_WRONLY)
                {
                    return Err(invalid_fd());
                }
                let end = size(&obj.entry);
                let at = offset(r.offset, handle.as_ref().map(|h| h.offset), end)?;
                let data = self.driver.run(self.remote.read(&obj, at, r.length))?;
                let next = at + data.len() as u64;
                if let Some(h) = handle
                    && r.offset == VfOffset::Cur
                {
                    h.offset = next
                }
                Ok(ReadOutput {
                    file: r.file.clone(),
                    offset: at,
                    data,
                    eof: r.length != 0 && next >= end,
                })
            };
            out.push(one().map_err(failed))
        }
        Ok(out)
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
