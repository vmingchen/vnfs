use super::*;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_WRITE: u64 = 64 << 20;

enum Content<'a> {
    Directory,
    Symlink(&'a str),
    Replace(u64, &'a [u8]),
    Patch(u64, &'a [u8]),
}

// Leave ample room below the read-side expansion budget, including
// manifests the filer may introduce when folding the next write.
fn can_patch(e: &Entry, bytes: usize) -> bool {
    e.content.is_empty()
        && e.chunks.len().saturating_add(bytes.div_ceil(4 << 20)) <= 4096
        && !e.chunks.iter().any(|c| c.is_chunk_manifest)
}

fn retained_size(e: &Entry) -> IoResult<u64> {
    let len = size(e);
    if len > i64::MAX as u64 {
        return Err(ErrorKind::InvalidData.into());
    }
    for chunk in &e.chunks {
        remote::fid(chunk)?;
    }
    Ok(len)
}

fn rejected_publication(reply: &OpResult<pb::CreateEntryResponse>) -> Option<ErrorKind> {
    let response = reply.as_ref().ok()?;
    if response.metadata_event.is_some() {
        return None;
    }
    remote::refusal(response.error_code)
}
fn unknown(e: IoError) -> OpError {
    OpError::unknown(e, None)
}
fn rpc_error(s: tonic::Status) -> OpError {
    let err = status(s);
    match err.kind() {
        ErrorKind::AlreadyExists
        | ErrorKind::PermissionDenied
        | ErrorKind::NotFound
        | ErrorKind::InvalidInput
        | ErrorKind::DirectoryNotEmpty
        | ErrorKind::NotADirectory
        | ErrorKind::IsADirectory
        | ErrorKind::Unsupported => failed(err),
        _ => unknown(err),
    }
}
fn existing(old: IoResult<Object>) -> IoResult<Option<Object>> {
    match old {
        Ok(o) => Ok(Some(o)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

// Create events and lookups may use different protobuf encodings for a FID.
fn same_version(a: &Entry, b: &Entry) -> bool {
    a.attributes == b.attributes
        && a.content == b.content
        && a.chunks.len() == b.chunks.len()
        && a.chunks.iter().zip(&b.chunks).all(|(x, y)| {
            x.offset == y.offset
                && x.size == y.size
                && x.modified_ts_ns == y.modified_ts_ns
                && matches!((remote::fid(x), remote::fid(y)), (Ok(l),Ok(r)) if l==r)
        })
}
impl SeaweedFs {
    pub(super) fn invalidate(&mut self) {
        if let Some(c) = &mut self.cache {
            c.clear()
        }
    }
    fn parent(&self, path: &str) -> IoResult<(String, String)> {
        if Path::new(path) == self.root {
            return Err(ErrorKind::PermissionDenied.into());
        }
        let (dir, name) = split(path)?;
        // CreateEntry can otherwise implicitly create missing parents.
        if dir != "/"
            && !self
                .driver
                .run(self.remote.object(&dir))?
                .entry
                .is_directory
        {
            return Err(ErrorKind::NotADirectory.into());
        }
        Ok((dir, name))
    }
    fn publish(
        &mut self,
        path: &str,
        old: Option<&Object>,
        mode: u32,
        content: Content<'_>,
    ) -> OpResult<Option<Entry>> {
        self.require_writable().map_err(OpError::not_attempted)?;
        let (at, data, retain) = match content {
            Content::Directory | Content::Symlink(_) => (0, &[][..], false),
            Content::Replace(at, bytes) => (at, bytes, false),
            Content::Patch(at, bytes) => (at, bytes, true),
        };
        let is_dir = matches!(content, Content::Directory);
        let end = at
            .checked_add(data.len() as u64)
            .filter(|&x| x <= i64::MAX as u64)
            .ok_or_else(|| failed(ErrorKind::FileTooLarge.into()))?;
        if data.len() as u64 > MAX_WRITE {
            return Err(OpError::not_attempted(ErrorKind::FileTooLarge.into()));
        }
        let (directory, name) = self.parent(path).map_err(failed)?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| failed(IoError::other(e)))?;
        let mut entry = if let Some(o) = old {
            check_file(&o.entry).map_err(failed)?;
            if o.entry.attributes.as_ref().is_some_and(|a| a.ttl_sec != 0)
                || !o.entry.hard_link_id.is_empty()
                || o.entry.worm_enforced_at_ts_ns != 0
            {
                return Err(failed(unsupported()));
            }
            o.entry.as_ref().clone()
        } else {
            Entry {
                name,
                is_directory: is_dir,
                attributes: Some(FuseAttributes {
                    file_mode: (mode & 0o777) | if is_dir { 1 << 31 } else { 0 },
                    crtime: now.as_secs() as i64,
                    crtime_ns: now.subsec_nanos() as i32,
                    ..Default::default()
                }),
                ..Default::default()
            }
        };
        let mut ts =
            i64::try_from(now.as_nanos()).map_err(|_| failed(ErrorKind::InvalidData.into()))?;
        let mut length = end;
        if retain {
            length = length.max(retained_size(&entry).map_err(failed)?);
            // Overlap resolution uses chunk timestamps, not insertion order.
            for chunk in &entry.chunks {
                if chunk.modified_ts_ns >= ts {
                    ts = chunk
                        .modified_ts_ns
                        .checked_add(1)
                        .ok_or_else(|| failed(ErrorKind::InvalidData.into()))?;
                }
            }
        } else {
            entry.chunks.clear();
        }
        let a = entry.attributes.as_mut().unwrap();
        if let Content::Symlink(target) = content {
            a.file_mode |= 1 << 27;
            a.symlink_target = target.to_owned();
        }
        a.mtime = now.as_secs() as i64;
        a.mtime_ns = now.subsec_nanos() as i32;
        a.ctime = a.mtime;
        a.ctime_ns = a.mtime_ns;
        a.file_size = length;
        a.md5.clear();
        // Keep this in sync with filer_pb.S3ContentDigestKeys.
        for key in [
            "Seaweed-X-Amz-ETag",
            "x-seaweedfs-checksum-algorithm",
            "x-seaweedfs-checksum-value",
            "x-seaweedfs-checksum-type",
        ] {
            entry.extended.remove(key);
        }
        entry.content.clear();
        entry.commit_ts_ns = 0;
        let mut chunk_auth = HashMap::new();
        let mut grants = Vec::new();
        for remote::Upload { chunk, auth, grant } in self
            .driver
            .run(self.remote.upload_parts(path, data, ts, at))
            .map_err(failed)?
        {
            grants.push(grant);
            if !auth.is_empty() {
                chunk_auth.insert(chunk.file_id.clone(), auth);
            }
            entry.chunks.push(chunk)
        }
        let condition = old.map(|o| pb::WriteCondition {
            clauses: vec![pb::write_condition::Clause {
                kind: pb::write_condition::Kind::IfEntryEqual as i32,
                expected_entry: Some(o.entry.as_ref().clone()),
                ..Default::default()
            }],
        });
        let req = pb::CreateEntryRequest {
            directory,
            entry: Some(entry),
            condition,
            o_excl: old.is_none(),
            chunk_auth,
            require_no_ttl: true,
            fsync: true,
            ..Default::default()
        };
        self.invalidate();
        let response = self
            .driver
            .run(async {
                tokio::time::timeout(
                    std::time::Duration::from_secs(30),
                    self.remote.filer.clone().create_entry(req),
                )
                .await
                .map_err(|_| ErrorKind::TimedOut.into())
            })
            .map_err(unknown)
            .and_then(|reply| reply.map(tonic::Response::into_inner).map_err(rpc_error));
        if let Some(kind) = rejected_publication(&response) {
            let _ = self.driver.run(async {
                self.remote.discard(grants).await;
                Ok(())
            });
            return Err(failed(IoError::new(kind, response?.error)));
        }
        let response = response?;
        if response.error_code != 0 || !response.error.is_empty() {
            return Err(unknown(server_error(&response.error)));
        }
        Ok(response
            .metadata_event
            .and_then(|m| m.event_notification)
            .and_then(|n| n.new_entry))
    }

    pub(super) fn symlink_one(&mut self, target: &Path, link: &Path) -> OpResult<()> {
        let path = self.mutable_path(link).map_err(OpError::not_attempted)?;
        let target = target
            .to_str()
            .filter(|s| !s.is_empty() && s.len() <= 4095 && !s.contains('\0'))
            .ok_or_else(|| OpError::not_attempted(ErrorKind::InvalidInput.into()))?;
        self.publish(&path, None, 0o777, Content::Symlink(target))
            .map(drop)
    }

    pub(super) fn create_dir(&mut self, path: &str, mode: u32) -> OpResult<()> {
        if Path::new(path) == self.root {
            return Err(failed(ErrorKind::AlreadyExists.into()));
        }
        self.publish(path, None, mode, Content::Directory).map(drop)
    }
    fn store(
        &mut self,
        path: &str,
        old: Option<&Object>,
        mode: u32,
        data: &[u8],
    ) -> OpResult<Object> {
        self.store_content(path, old, mode, Content::Replace(0, data))
    }
    fn store_content(
        &mut self,
        path: &str,
        old: Option<&Object>,
        mode: u32,
        content: Content<'_>,
    ) -> OpResult<Object> {
        let committed = self
            .publish(path, old, mode, content)?
            .ok_or_else(|| unknown(IoError::other("missing create event")))?;
        // Use the filer's canonical entry for subsequent conditional updates.
        let fresh = self.driver.run(self.remote.object(path)).map_err(unknown)?;
        if !same_version(&committed, &fresh.entry) {
            return Err(unknown(IoError::other("file changed after publication")));
        }
        for h in self
            .handles
            .values_mut()
            .filter(|h| h.path.as_deref() == Some(path))
        {
            if old.is_some_and(|o| o.entry == h.object.entry) {
                h.object = fresh.clone();
            } else {
                h.path = None;
            }
        }
        Ok(fresh)
    }
    pub(super) fn open_object(
        &mut self,
        path: &str,
        old: IoResult<Object>,
        flags: i32,
        mode: u32,
    ) -> OpResult<Object> {
        // Reject unsupported open semantics before a create or truncate.
        if flags & (libc::O_DIRECTORY | libc::O_PATH | libc::O_DIRECT) != 0
            || flags & libc::O_ACCMODE == libc::O_ACCMODE
        {
            return Err(failed(unsupported()));
        }
        let create = flags & libc::O_CREAT != 0;
        let trunc = flags & libc::O_TRUNC != 0;
        if trunc && flags & libc::O_ACCMODE == libc::O_RDONLY {
            return Err(failed(ErrorKind::InvalidInput.into()));
        }
        match existing(old).map_err(failed)? {
            Some(_) if create && flags & libc::O_EXCL != 0 => {
                Err(failed(ErrorKind::AlreadyExists.into()))
            }
            Some(o) => {
                self.remote.check_read(&o.entry).map_err(failed)?;
                if trunc {
                    self.store(path, Some(&o), mode, &[])
                } else {
                    Ok(o)
                }
            }
            None if create => self.store(path, None, mode, &[]),
            None => Err(failed(ErrorKind::NotFound.into())),
        }
    }
    fn overwrite(
        &mut self,
        path: &str,
        old: Option<&Object>,
        mode: u32,
        at: u64,
        bytes: &[u8],
        truncate: bool,
    ) -> OpResult<()> {
        let Some(o) = old.filter(|_| !truncate) else {
            let offset = if bytes.is_empty() { 0 } else { at };
            return self
                .store_content(path, old, mode, Content::Replace(offset, bytes))
                .map(drop);
        };
        let len = size(&o.entry);
        if at == 0 && bytes.len() as u64 >= len {
            return self.store(path, old, mode, bytes).map(drop);
        }
        // Inline bytes cannot coexist with chunks. Manifest descendants
        // can have newer timestamps than their parent, so an overlapping
        // patch needs the bounded reconstruction path below.
        if can_patch(&o.entry, bytes.len()) {
            return self
                .store_content(path, old, mode, Content::Patch(at, bytes))
                .map(drop);
        }
        let end = at
            .checked_add(bytes.len() as u64)
            .filter(|&n| n.max(len) <= MAX_WRITE)
            .ok_or_else(|| failed(ErrorKind::FileTooLarge.into()))?;
        let mut buf = self
            .driver
            .run(self.remote.read(o, 0, len as usize))
            .map_err(failed)?;
        buf.resize(buf.len().max(end as usize), 0);
        buf[at as usize..end as usize].copy_from_slice(bytes);
        self.store(path, old, mode, &buf).map(drop)
    }

    pub(super) fn write_one(&mut self, w: &WriteOp<&FileOperand, &[u8]>) -> OpResult<WriteOutput> {
        self.require_writable().map_err(OpError::not_attempted)?;
        let f = w.file();
        let path = self.operand(f).map_err(failed)?;
        let (old, cur, append) = if let Some(fd) = f.fd() {
            let h = self.handles.get(&fd).ok_or_else(|| failed(invalid_fd()))?;
            if h.flags & libc::O_ACCMODE == libc::O_RDONLY {
                return Err(failed(invalid_fd()));
            }
            (
                Some(h.object.clone()),
                h.offset,
                h.flags & libc::O_APPEND != 0,
            )
        } else {
            let old = existing(self.driver.run(self.remote.object(&path))).map_err(failed)?;
            if old.is_none() && !w.creates() {
                return Err(failed(ErrorKind::NotFound.into()));
            }
            (old, 0, false)
        };
        let end = old.as_ref().map_or(0, |o| size(&o.entry));
        if let Some(o) = &old {
            check_file(&o.entry).map_err(failed)?;
        }
        let at = if append {
            end
        } else {
            backend::offset(w.offset(), cur, end).map_err(failed)?
        };
        if !w.data().is_empty() || w.truncates() || old.is_none() {
            self.overwrite(&path, old.as_ref(), 0o644, at, w.data(), w.truncates())?;
        }
        if w.offset() == VfOffset::Cur
            && let Some(fd) = f.fd()
        {
            self.handles.get_mut(&fd).unwrap().offset = at + w.data().len() as u64;
        }
        Ok(WriteOutput {
            file: f.clone(),
            offset: at,
            bytes_written: w.data().len(),
            stable: true,
        })
    }

    pub(super) fn copy_one(&mut self, pair: &ExtentPair, opts: CopyOptions) -> OpResult<()> {
        let src = self.path(&pair.src_path).map_err(failed)?;
        let dst = self.mutable_path(&pair.dst_path).map_err(failed)?;
        if src == dst {
            return Err(failed(ErrorKind::InvalidInput.into()));
        }
        let mut both = self
            .driver
            .run(self.remote.lookup(&[src, dst.clone()]))
            .map_err(failed)?;
        let old = existing(both.pop().unwrap()).map_err(failed)?;
        if opts.exclusive_destination() && old.is_some() {
            return Err(failed(ErrorKind::AlreadyExists.into()));
        }
        if opts.reserved_destination() && old.is_none() {
            return Err(failed(ErrorKind::NotFound.into()));
        }
        let source = both.pop().unwrap().map_err(failed)?;
        let n = size(&source.entry)
            .saturating_sub(pair.src_offset)
            .min(pair.length.unwrap_or(u64::MAX));
        if pair.dst_offset > MAX_WRITE || n > MAX_WRITE - pair.dst_offset {
            return Err(failed(ErrorKind::FileTooLarge.into()));
        }
        let bytes = self
            .driver
            .run(self.remote.read(&source, pair.src_offset, n as usize))
            .map_err(failed)?;
        // Like the POSIX backend, keep the prefix and truncate at the
        // actual end of the copy, even when the source ends early.
        if pair.dst_offset == 0 {
            return self.store(&dst, old.as_ref(), 0o644, &bytes).map(drop);
        }
        let at = pair.dst_offset as usize;
        let mut data = match &old {
            Some(o) => self
                .driver
                .run(self.remote.read(o, 0, at))
                .map_err(failed)?,
            None => Vec::new(),
        };
        data.resize(at, 0);
        data.extend_from_slice(&bytes);
        self.store(&dst, old.as_ref(), 0o644, &data).map(drop)
    }

    pub(super) fn remove_one(&mut self, file: &FileOperand) -> OpResult<()> {
        let path = self
            .mutable_path(file.path().ok_or_else(|| failed(unsupported()))?)
            .map_err(failed)?;
        let (directory, name) = split(&path).map_err(failed)?;
        self.driver.run(self.remote.object(&path)).map_err(failed)?;
        let req = pb::DeleteEntryRequest {
            directory,
            name,
            is_delete_data: true,
            ..Default::default()
        };
        self.invalidate();
        let reply = self
            .driver
            .run(async { Ok(self.remote.filer.clone().delete_entry(req).await) })
            .map_err(OpError::not_attempted)?
            .map_err(rpc_error)?
            .into_inner();
        if !reply.error.is_empty() {
            return Err(failed(server_error(&reply.error)));
        }
        for h in self
            .handles
            .values_mut()
            .filter(|h| h.path.as_deref() == Some(&path))
        {
            h.path = None;
        }
        Ok(())
    }
    pub(super) fn rename_one(
        &mut self,
        a: &FileOperand,
        b: &FileOperand,
        exclusive: bool,
    ) -> OpResult<()> {
        let path = |f: &FileOperand| self.mutable_path(f.path().ok_or_else(unsupported)?);
        let src = path(a).map_err(failed)?;
        let dst = path(b).map_err(failed)?;
        let (old_directory, old_name) = split(&src).map_err(failed)?;
        let (new_directory, new_name) = self.parent(&dst).map_err(failed)?;
        let req = pb::AtomicRenameEntryRequest {
            old_directory,
            old_name,
            new_directory,
            new_name,
            fail_if_target_exists: exclusive,
            ..Default::default()
        };
        self.invalidate();
        self.driver
            .run(async { Ok(self.remote.filer.clone().atomic_rename_entry(req).await) })
            .map_err(OpError::not_attempted)?
            .map_err(rpc_error)?;
        for h in self.handles.values_mut() {
            if let Some(p) = &h.path {
                if let Ok(rest) = Path::new(p).strip_prefix(&src) {
                    let new = if rest.as_os_str().is_empty() {
                        dst.clone()
                    } else {
                        format!("{dst}/{}", rest.to_str().unwrap())
                    };
                    // The rename already succeeded. Detach on failed refresh
                    // or replacement, and still process all other handles.
                    h.path = None;
                    if let Ok(obj) = self.driver.run(self.remote.object(&new))
                        && same_version(&obj.entry, &h.object.entry)
                    {
                        h.path = Some(new);
                        h.object = obj;
                    }
                } else if Path::new(p).starts_with(&dst) {
                    h.path = None
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validate_retained_chunks_before_upload() {
        let mut entry = Entry {
            chunks: vec![pb::FileChunk {
                offset: i64::MAX - 1,
                size: 1,
                file_id: "bad".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        assert_eq!(
            retained_size(&entry).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        entry.chunks[0].file_id = "1,0101234567".into();
        assert_eq!(retained_size(&entry).unwrap(), i64::MAX as u64);
        entry.chunks[0].size = 2;
        assert_eq!(
            retained_size(&entry).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }
    #[test]
    fn only_clear_unambiguously_rejected_uploads() {
        for (code, kind) in [
            (pb::FilerError::PreconditionFailed, ErrorKind::WouldBlock),
            (pb::FilerError::ReadOnly, ErrorKind::PermissionDenied),
            (pb::FilerError::TtlNotAllowed, ErrorKind::Unsupported),
        ] {
            let mut reply = pb::CreateEntryResponse {
                error_code: code as i32,
                ..Default::default()
            };
            assert_eq!(rejected_publication(&Ok(reply.clone())), Some(kind));
            reply.metadata_event = Some(Default::default());
            assert_eq!(rejected_publication(&Ok(reply)), None);
        }
        for kind in [ErrorKind::TimedOut, ErrorKind::ConnectionReset] {
            assert_eq!(rejected_publication(&Err(unknown(kind.into()))), None);
        }
        assert_eq!(
            rejected_publication(&Ok(pb::CreateEntryResponse {
                error_code: 999,
                ..Default::default()
            })),
            None
        );
        assert_eq!(rejected_publication(&Ok(Default::default())), None);
    }
    #[test]
    fn compact_before_descriptor_exhaustion() {
        let mut e = Entry {
            chunks: vec![pb::FileChunk::default(); 4095],
            ..Default::default()
        };
        assert!(can_patch(&e, 1));
        assert!(!can_patch(&e, (4 << 20) + 1));
        e.chunks.truncate(1);
        e.chunks[0].is_chunk_manifest = true;
        assert!(!can_patch(&e, 1));
    }
}
