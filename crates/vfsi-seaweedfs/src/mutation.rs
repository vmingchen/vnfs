use super::*;
use api::{SetAttrsOp, Target};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_WRITE: u64 = 64 << 20;

enum Content<'a> {
    Directory,
    Symlink(&'a str),
    Replace(u64, &'a [u8]),
    Patch(u64, &'a [u8]),
    Copy {
        source: &'a Object,
        start: u64,
        at: u64,
        length: u64,
    },
}

// Leave ample room below the read-side expansion budget, including
// manifests the filer may introduce when folding the next write.
fn can_patch(e: &Entry, bytes: usize, beyond_eof: bool) -> bool {
    e.content.is_empty()
        && e.chunks.len().saturating_add(bytes.div_ceil(4 << 20)) <= 4096
        && (beyond_eof || !e.chunks.iter().any(|c| c.is_chunk_manifest))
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
fn refresh_error(metrics: &Option<Metrics>, cause: IoError) -> OpError {
    metrics::count(metrics, |c| &c.publication_refresh_errors);
    unknown(cause)
}

fn unknown(e: IoError) -> OpError {
    OpError::unknown(e, None)
}
// An untyped transport reply can include application error text from a
// proxy or post-commit processing. Text alone cannot prove non-publication.
fn rpc_error(s: tonic::Status) -> OpError {
    match s.code() {
        tonic::Code::AlreadyExists
        | tonic::Code::PermissionDenied
        | tonic::Code::Unauthenticated
        | tonic::Code::InvalidArgument
        | tonic::Code::NotFound
        | tonic::Code::Unimplemented => failed(status(s)),
        _ => unknown(status(s)),
    }
}

impl Driver {
    // Bound the complete unary call, including body and trailers. Once polled,
    // the request may have committed even if no final response arrived.
    fn mutation<T>(
        &self,
        rpc: impl Future<Output = Result<tonic::Response<T>, tonic::Status>>,
        timeout: std::time::Duration,
    ) -> OpResult<T> {
        self.run(async { Ok(tokio::time::timeout(timeout, rpc).await) })
            .map_err(OpError::not_attempted)?
            .map_err(|_| unknown(ErrorKind::TimedOut.into()))?
            .map(tonic::Response::into_inner)
            .map_err(rpc_error)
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
// The optional source ID can be absent in both representations.
fn same_source(x: &pb::FileChunk, y: &pb::FileChunk) -> bool {
    if x.source_fid == y.source_fid && x.source_file_id == y.source_file_id {
        return true;
    }
    let source = |c: &pb::FileChunk| remote::file_id(&c.source_file_id, c.source_fid.as_ref());
    matches!((source(x), source(y)), (Ok(a), Ok(b)) if a == b)
}

fn same_version(a: &Entry, b: &Entry) -> bool {
    // Renames can change the basename and filer commit timestamp. Neither
    // authorizes adopting unrelated metadata or a new chunk interpretation.
    a.is_directory == b.is_directory
        && a.extended == b.extended
        && a.hard_link_id == b.hard_link_id
        && a.hard_link_counter == b.hard_link_counter
        && a.remote_entry == b.remote_entry
        && a.quota == b.quota
        && a.worm_enforced_at_ts_ns == b.worm_enforced_at_ts_ns
        && a.attributes == b.attributes
        && a.content == b.content
        && a.chunks.len() == b.chunks.len()
        && a.chunks.iter().zip(&b.chunks).all(|(x, y)| {
            x.cipher_key == y.cipher_key
                && x.is_compressed == y.is_compressed
                && x.is_chunk_manifest == y.is_chunk_manifest
                && x.sse_type == y.sse_type
                && x.sse_metadata == y.sse_metadata
                && x.e_tag == y.e_tag
                && same_source(x, y)
                && x.offset == y.offset
                && x.size == y.size
                && x.modified_ts_ns == y.modified_ts_ns
                && matches!((remote::fid(x), remote::fid(y)), (Ok(l),Ok(r)) if l==r)
        })
}
fn clear_digests(entry: &mut Entry) {
    entry.attributes.as_mut().unwrap().md5.clear();
    // Keep this in sync with filer_pb.S3ContentDigestKeys.
    for key in [
        "Seaweed-X-Amz-ETag",
        "x-seaweedfs-checksum-algorithm",
        "x-seaweedfs-checksum-value",
        "x-seaweedfs-checksum-type",
    ] {
        entry.extended.remove(key);
    }
}

fn mutable_entry(entry: &Entry) -> IoResult<()> {
    if entry.attributes.as_ref().is_none_or(|a| a.ttl_sec != 0)
        || !entry.hard_link_id.is_empty()
        || entry.hard_link_counter > 1
        || entry.remote_entry.is_some()
        || entry.worm_enforced_at_ts_ns != 0
    {
        return Err(unsupported());
    }
    Ok(())
}

// Clip every overlapping layer so extending again cannot resurrect hidden bytes.
// Only the logical bounds change. Never edit or delete a shared physical needle.
fn resize(entry: &mut Entry, len: u64) -> IoResult<()> {
    if len > i64::MAX as u64 {
        return Err(ErrorKind::FileTooLarge.into());
    }
    retained_size(entry)?;
    entry.chunks.retain_mut(|chunk| {
        chunk.size = chunk.size.min(len.saturating_sub(chunk.offset as u64));
        chunk.size != 0
    });
    if len < entry.content.len() as u64 {
        // Only narrow after checking the bound. A sparse extension can
        // exceed usize on 32-bit hosts without changing the inline prefix.
        entry.content.truncate(len as usize);
    }
    entry.attributes.as_mut().unwrap().file_size = len;
    clear_digests(entry);
    Ok(())
}

/// A one-use guard for locally staged data. The captured entry can contain
/// sensitive metadata. Keep it in this process and on the original filesystem.
pub struct WriteSnapshot {
    path: String,
    expected: Option<Arc<Entry>>,
}

impl SeaweedFs {
    /// Capture the current file (or its absence) before staging a replacement.
    /// Exclusive creation fails if a name already exists. No remote stage is created.
    pub fn snapshot_for_write(&self, path: &Path, exclusive: bool) -> IoResult<WriteSnapshot> {
        self.capture(path, exclusive).map(|(guard, _)| guard)
    }

    /// Capture a conditional write guard and the exact prefix to append to.
    /// A missing file has an empty prefix. An existing file must fit within
    /// both the read policy and the 64 MiB publication limit.
    pub fn snapshot_for_append(&self, path: &Path) -> IoResult<(WriteSnapshot, Vec<u8>)> {
        let (guard, object) = self.capture(path, false)?;
        let prefix = if let Some(object) = object {
            let len = size(&object.entry);
            if len > MAX_WRITE {
                return Err(ErrorKind::FileTooLarge.into());
            }
            let data = self
                .driver
                .run(self.remote.read(&object, 0, len as usize))?;
            if data.len() as u64 != len {
                return Err(ErrorKind::UnexpectedEof.into());
            }
            data
        } else {
            Vec::new()
        };
        Ok((guard, prefix))
    }

    fn capture(&self, path: &Path, exclusive: bool) -> IoResult<(WriteSnapshot, Option<Object>)> {
        let path = self.mutable_path(path)?;
        let object = existing(self.driver.run(self.remote.object(&path)))?;
        let expected = object.as_ref().map(|o| o.entry.clone());
        if let Some(entry) = &expected {
            if exclusive {
                return Err(ErrorKind::AlreadyExists.into());
            }
            self.remote.check_read(entry)?;
            mutable_entry(entry)?;
        }
        Ok((WriteSnapshot { path, expected }, object))
    }

    /// Publish up to 64 MiB only if the captured entry still matches.
    /// New files start with mode 0600. The filer checks the condition again at commit.
    /// An unknown result requires reconciliation, never automatic replay.
    pub fn publish_snapshot(
        &mut self,
        path: &Path,
        snapshot: WriteSnapshot,
        data: &[u8],
    ) -> OpResult<()> {
        let path = self.mutable_path(path).map_err(OpError::not_attempted)?;
        if path != snapshot.path {
            return Err(OpError::not_attempted(ErrorKind::InvalidInput.into()));
        }
        let current = existing(self.driver.run(self.remote.object(&path))).map_err(failed)?;
        if current.as_ref().map(|o| &o.entry) != snapshot.expected.as_ref() {
            let kind = if snapshot.expected.is_none() {
                ErrorKind::AlreadyExists
            } else {
                ErrorKind::WouldBlock
            };
            return Err(failed(kind.into()));
        }
        self.store(&path, current.as_ref(), 0o600, data).map(drop)
    }

    pub(super) fn update_attrs(
        &mut self,
        op: &SetAttrsOp<Target<'_, FileOperand>>,
    ) -> OpResult<()> {
        self.require_writable().map_err(OpError::not_attempted)?;
        let (path, old) = match *op.target() {
            Target::Path(p) => {
                let path = self.mutable_path(p).map_err(OpError::not_attempted)?;
                let obj = self.driver.run(self.remote.object(&path)).map_err(failed)?;
                (path, obj)
            }
            Target::Opened(f) => {
                let path = self.operand(f).map_err(failed)?;
                let h = f
                    .fd()
                    .and_then(|fd| self.handles.get(&fd))
                    .ok_or_else(|| failed(invalid_fd()))?;
                if op.requested_len().is_some() && h.flags & libc::O_ACCMODE == libc::O_RDONLY {
                    return Err(failed(invalid_fd()));
                }
                (path, h.object.clone())
            }
            Target::Handle(_) => return Err(OpError::not_attempted(unsupported())),
        };
        let mut entry = old.entry.as_ref().clone();
        mutable_entry(&entry).map_err(failed)?;
        match metadata(&entry).map_err(failed)?.1 {
            VfType::Regular => self.remote.check_read(&entry).map_err(failed)?,
            VfType::Directory if op.requested_len().is_some() => {
                return Err(failed(ErrorKind::IsADirectory.into()));
            }
            VfType::Directory => (),
            VfType::Symlink
                if !op.follow_final_symlink()
                    && op.requested_len().is_none()
                    && op.requested_permissions().is_none() => {}
            _ => return Err(failed(unsupported())),
        }
        let now = vfsi_core::internal::system_time_parts(SystemTime::now()).map_err(failed)?;
        if let Some(len) = op.requested_len() {
            resize(&mut entry, len).map_err(failed)?;
        }
        let a = entry.attributes.as_mut().unwrap();
        if let Some(uid) = op.requested_uid() {
            a.uid = uid;
            a.user_name.clear();
        }
        if let Some(gid) = op.requested_gid() {
            a.gid = gid;
            a.group_name.clear();
        }
        if op.requested_uid().is_some()
            || op.requested_gid().is_some()
            || op.requested_len().is_some()
        {
            a.file_mode &= !(0o6000 | 1 << 23 | 1 << 22);
        }
        if let Some(mode) = op.requested_permissions() {
            a.file_mode &= !(0o7777 | 1 << 23 | 1 << 22 | 1 << 20);
            a.file_mode |= mode.mode();
        }
        if let Some(time) = op.requested_accessed() {
            let (secs, nanos) = vfsi_core::internal::system_time_parts(time).map_err(failed)?;
            a.atime = secs;
            a.atime_ns = nanos as i32;
        }
        if let Some((secs, nanos)) = op
            .requested_modified()
            .map(vfsi_core::internal::system_time_parts)
            .transpose()
            .map_err(failed)?
            .or_else(|| op.requested_len().map(|_| now))
        {
            a.mtime = secs;
            a.mtime_ns = nanos as i32;
        }
        a.ctime = now.0;
        a.ctime_ns = now.1 as i32;
        entry.commit_ts_ns = 0;
        let (directory, _) = self.parent(&path).map_err(failed)?;
        let committed = self.commit_entry(directory, Some(&old), entry, HashMap::new(), vec![])?;
        self.refresh(&path, Some(&old), committed).map(drop)
    }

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
            Content::Copy { at, .. } => (at, &[][..], false),
            Content::Directory | Content::Symlink(_) => (0, &[][..], false),
            Content::Replace(at, bytes) => (at, bytes, false),
            Content::Patch(at, bytes) => (at, bytes, true),
        };
        let is_dir = matches!(content, Content::Directory);
        let bytes = match content {
            Content::Copy { length, .. } => length,
            _ => data.len() as u64,
        };
        let end = at
            .checked_add(bytes)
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
            self.remote.check_read(&o.entry).map_err(failed)?;
            mutable_entry(&o.entry).map_err(failed)?;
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
        } else if matches!(content, Content::Copy { .. }) && at > 0 {
            // Retain only the old destination prefix, including sparse holes.
            resize(&mut entry, at).map_err(failed)?;
        } else {
            entry.chunks.clear();
            entry.content.clear();
        }
        let a = entry.attributes.as_mut().unwrap();
        if let Content::Symlink(target) = content {
            a.file_mode |= 1 << 27;
            a.symlink_target = target.to_owned();
        }
        if old.is_some() {
            a.file_mode &= !(0o6000 | 1 << 23 | 1 << 22);
        }
        a.mtime = now.as_secs() as i64;
        a.mtime_ns = now.subsec_nanos() as i32;
        a.ctime = a.mtime;
        a.ctime_ns = a.mtime_ns;
        a.file_size = length;
        clear_digests(&mut entry);
        let inline = std::mem::take(&mut entry.content);
        entry.commit_ts_ns = 0;
        let mut chunk_auth = HashMap::new();
        let mut grants = Vec::new();
        let parts = self
            .driver
            .run(async {
                if let Content::Copy {
                    source,
                    start,
                    length,
                    ..
                } = content
                {
                    self.remote
                        .upload_copy(
                            path,
                            ts,
                            &inline,
                            source,
                            start,
                            at,
                            length,
                            entry.chunks.len(),
                        )
                        .await
                } else {
                    self.remote.upload_parts(path, data, ts, at).await
                }
            })
            .map_err(failed)?;
        for remote::Upload { chunk, auth, grant } in parts {
            grants.push(grant);
            if !auth.is_empty() {
                chunk_auth.insert(chunk.file_id.clone(), auth);
            }
            entry.chunks.push(chunk)
        }
        self.commit_entry(directory, old, entry, chunk_auth, grants)
    }

    fn commit_entry(
        &mut self,
        directory: String,
        old: Option<&Object>,
        entry: Entry,
        chunk_auth: HashMap<String, String>,
        grants: Vec<remote::Grant>,
    ) -> OpResult<Option<Entry>> {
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
        metrics::count(&self.remote.metrics, |c| &c.publications);
        let response = self.driver.mutation(
            self.remote.filer.clone().create_entry(req),
            self.remote.policy.metadata_timeout,
        );
        if let Some(kind) = rejected_publication(&response) {
            if kind == ErrorKind::WouldBlock {
                metrics::count(&self.remote.metrics, |c| &c.publication_conflicts);
            }
            let _ = self.driver.run(async {
                self.remote.discard(grants).await;
                Ok(())
            });
            return Err(failed(IoError::new(kind, response?.error)));
        }
        let response = response.inspect_err(|err| {
            if err.state() == vfsi_core::FailureState::Unknown {
                metrics::count(&self.remote.metrics, |c| &c.publication_unknown);
            }
        })?;
        if response.error_code != 0 || !response.error.is_empty() {
            metrics::count(&self.remote.metrics, |c| &c.publication_unknown);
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
        let committed = self.publish(path, old, mode, content)?;
        self.refresh(path, old, committed)
    }

    fn refresh(
        &mut self,
        path: &str,
        old: Option<&Object>,
        committed: Option<Entry>,
    ) -> OpResult<Object> {
        let failed = |cause| refresh_error(&self.remote.metrics, cause);
        let committed = committed.ok_or_else(|| failed(IoError::other("missing create event")))?;
        // Use the filer's canonical entry for subsequent conditional updates.
        let fresh = self.driver.run(self.remote.object(path)).map_err(failed)?;
        if !same_version(&committed, &fresh.entry) {
            return Err(failed(IoError::other("file changed after publication")));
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
        if can_patch(&o.entry, bytes.len(), at >= len) {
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
                Some(h.offset),
                h.flags & libc::O_APPEND != 0,
            )
        } else {
            let old = existing(self.driver.run(self.remote.object(&path))).map_err(failed)?;
            if old.is_none() && !w.creates() {
                return Err(failed(ErrorKind::NotFound.into()));
            }
            (old, None, false)
        };
        // Creation and truncation are open policies for paths only.
        let truncate = cur.is_none() && w.truncates();
        let end = if truncate {
            0
        } else {
            old.as_ref().map_or(0, |o| size(&o.entry))
        };
        if let Some(o) = &old {
            self.remote.check_read(&o.entry).map_err(failed)?;
        }
        let at = if append {
            end
        } else {
            backend::offset(w.offset(), cur, end).map_err(failed)?
        };
        if !w.data().is_empty() || truncate || old.is_none() {
            self.overwrite(&path, old.as_ref(), 0o644, at, w.data(), truncate)?;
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
        self.remote.check_read(&source.entry).map_err(failed)?;
        self.store_content(
            &dst,
            old.as_ref(),
            0o644,
            Content::Copy {
                source: &source,
                start: pair.src_offset,
                at: pair.dst_offset,
                length: n,
            },
        )
        .map(drop)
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
        let reply = self.driver.mutation(
            self.remote.filer.clone().delete_entry(req),
            self.remote.policy.metadata_timeout,
        )?;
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
        self.driver.mutation(
            self.remote.filer.clone().atomic_rename_entry(req),
            self.remote.policy.metadata_timeout,
        )?;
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
    fn refresh_errors_are_distinct_from_lost_publication_replies() {
        let metrics = Metrics::default();
        let error = refresh_error(&Some(metrics.clone()), ErrorKind::TimedOut.into());
        assert_eq!(error.state(), vfsi_core::FailureState::Unknown);
        let stats = metrics.snapshot();
        assert_eq!(stats.publication_refresh_errors, 1);
        assert_eq!(stats.publication_unknown, 0);
    }

    #[test]
    fn stalled_mutations_have_unknown_outcomes() {
        let err = Driver::new()
            .unwrap()
            .mutation::<()>(std::future::pending(), std::time::Duration::from_millis(1))
            .unwrap_err();
        assert_eq!(err.state(), vfsi_core::FailureState::Unknown);
        assert_eq!(err.cause().kind(), ErrorKind::TimedOut);
    }

    #[test]
    fn refreshed_handles_reject_metadata_or_encoding_changes() {
        let mut entry = Entry {
            chunks: vec![pb::FileChunk {
                file_id: "1,0100000000".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut changed = entry.clone();
        changed.chunks[0].file_id.clear();
        changed.chunks[0].fid = Some(pb::FileId {
            volume_id: 1,
            file_key: 1,
            cookie: 0,
        });
        assert!(same_version(&entry, &changed));
        entry.chunks[0].source_file_id = "1,0100000000".into();
        assert!(!same_version(&entry, &changed));
        changed.chunks[0].source_fid = changed.chunks[0].fid;
        assert!(same_version(&entry, &changed));
        changed.chunks[0].is_compressed = true;
        assert!(!same_version(&entry, &changed));
        let mut changed = entry.clone();
        changed.extended.insert("test".into(), vec![1]);
        assert!(!same_version(&entry, &changed));
    }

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
    fn sparse_extension_preserves_only_the_untruncated_inline_prefix() {
        let mut entry = Entry {
            attributes: Some(FuseAttributes::default()),
            content: b"abcdef".to_vec(),
            ..Default::default()
        };
        resize(&mut entry, 3).unwrap();
        resize(&mut entry, 1 << 35).unwrap();
        assert_eq!(entry.content, b"abc");
        assert_eq!(size(&entry), 1 << 35);
    }

    #[test]
    fn opaque_publication_status_never_implies_a_safe_retry() {
        for msg in ["file already exists", "file not found", "permission denied"] {
            assert_eq!(
                rpc_error(tonic::Status::unknown(msg)).state(),
                vfsi_core::FailureState::Unknown
            );
        }
        assert_eq!(
            rpc_error(tonic::Status::permission_denied("denied")).state(),
            vfsi_core::FailureState::Failed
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
        assert!(can_patch(&e, 1, false));
        assert!(!can_patch(&e, (4 << 20) + 1, false));
        e.chunks.truncate(1);
        e.chunks[0].is_chunk_manifest = true;
        assert!(can_patch(&e, 1, true));
        assert!(!can_patch(&e, 1, false));
    }
}
