use super::*;
use futures_util::{StreamExt, stream};
use http_body_util::{BodyExt, Empty};
use hyper_util::{
    client::legacy::{Client as HttpClient, connect::HttpConnector},
    rt::TokioExecutor,
};
use pb::{
    Entry, FileChunk, LookupDirectoryEntryRequest as Key, seaweed_filer_client::SeaweedFilerClient,
};
use std::time::Duration;
use tonic::codegen::{Bytes, http};
use tonic::transport::{Channel, Endpoint};

type Volumes = HttpClient<HttpConnector, Empty<Bytes>>;
fn volumes(buffer: usize) -> Volumes {
    let mut connector = HttpConnector::new();
    connector.set_nodelay(true);
    HttpClient::builder(TokioExecutor::new())
        .pool_timer(hyper_util::rt::TokioTimer::new())
        .pool_idle_timeout(Duration::from_secs(60))
        .http1_read_buf_exact_size(buffer)
        .build(connector)
}

#[derive(Clone)]
pub(crate) struct Remote {
    pub filer: SeaweedFilerClient<Channel>,
    http: reqwest::Client,
    small: Volumes,
    bulk: Volumes,
}
#[derive(Default)]
pub(crate) struct Routes {
    pub locations: HashMap<String, pb::Locations>,
    pub tokens: HashMap<String, String>,
}
#[derive(Clone)]
pub(crate) struct Object {
    pub entry: Entry,
    pub cached: Option<Arc<Vec<u8>>>,
    pub routes: Arc<Routes>,
}

pub(crate) fn status(e: tonic::Status) -> IoError {
    use tonic::Code;
    let kind = match e.code() {
        Code::NotFound => ErrorKind::NotFound,
        Code::AlreadyExists => ErrorKind::AlreadyExists,
        Code::PermissionDenied | Code::Unauthenticated => ErrorKind::PermissionDenied,
        Code::InvalidArgument => ErrorKind::InvalidInput,
        Code::Unimplemented => ErrorKind::Unsupported,
        Code::DeadlineExceeded => ErrorKind::TimedOut,
        _ => return server_error(e.message()),
    };
    IoError::new(kind, e.message().to_owned())
}
pub(crate) fn server_error(s: &str) -> IoError {
    let msg = s.to_ascii_lowercase();
    let kind = if msg.contains("not empty") {
        ErrorKind::DirectoryNotEmpty
    } else if msg.contains("already exists") || msg.contains("file exists") {
        ErrorKind::AlreadyExists
    } else if msg.contains("not found")
        || msg.contains("no such file")
        || msg == "filer: no entry is found in filer store"
    {
        ErrorKind::NotFound
    } else if msg.contains("not a directory") {
        ErrorKind::NotADirectory
    } else if msg.contains("is a directory") {
        ErrorKind::IsADirectory
    } else {
        ErrorKind::Other
    };
    IoError::new(kind, s.to_owned())
}
pub(crate) fn split(path: &str) -> IoResult<(String, String)> {
    let (d, n) = path.rsplit_once('/').ok_or(ErrorKind::InvalidInput)?;
    if n.is_empty() {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok((if d.is_empty() { "/" } else { d }.into(), n.into()))
}
pub(crate) fn fid(c: &FileChunk) -> IoResult<String> {
    let id = if !c.file_id.is_empty() {
        c.file_id.clone()
    } else {
        let f = c.fid.as_ref().ok_or(ErrorKind::InvalidData)?;
        let width = (64 - f.file_key.leading_zeros() as usize).div_ceil(8) * 2;
        format!("{},{:0width$x}{:08x}", f.volume_id, f.file_key, f.cookie)
    };
    let (vol, key) = id.split_once(',').ok_or(ErrorKind::InvalidData)?;
    if vol.parse::<u32>().is_err() || key.len() < 9 || !key.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(id)
}
pub(crate) fn size(e: &Entry) -> u64 {
    // Match filer.FileSize for chunk-backed files, including sparse tails.
    let stored = e.attributes.as_ref().map_or(0, |a| a.file_size);
    e.chunks
        .iter()
        .fold(stored.max(e.content.len() as u64), |end, c| {
            end.max(c.size.saturating_add_signed(c.offset))
        })
}
pub(crate) fn check_file(e: &Entry) -> IoResult<()> {
    if e.is_directory {
        return Err(ErrorKind::IsADirectory.into());
    }
    let a = e.attributes.as_ref().ok_or(ErrorKind::InvalidData)?;
    if !a.symlink_target.is_empty()
        || a.file_mode & (1 << 27 | 1 << 26 | 1 << 25 | 1 << 24 | 1 << 19) != 0
        || e.remote_entry.is_some()
        || e.chunks.iter().any(|c| {
            c.is_chunk_manifest || !c.cipher_key.is_empty() || c.sse_type != 0 || c.is_compressed
        })
    {
        return Err(ErrorKind::Unsupported.into());
    }
    Ok(())
}

fn sibling_run(paths: &[String]) -> Option<(&str, &str)> {
    if paths.len() < 8 {
        return None;
    }
    let (parent, name) = paths[0].rsplit_once('/')?;
    if name.is_empty()
        || !paths
            .windows(2)
            .all(|p| p[0] < p[1] && p[1].rsplit_once('/').is_some_and(|(dir, _)| dir == parent))
    {
        return None;
    }
    Some((if parent.is_empty() { "/" } else { parent }, name))
}

fn disjoint(chunks: &[FileChunk]) -> bool {
    let mut end = 0;
    for c in chunks {
        let Ok(base) = u64::try_from(c.offset) else {
            return false;
        };
        if base < end {
            return false;
        }
        let Some(next) = base.checked_add(c.size) else {
            return false;
        };
        end = next;
    }
    true
}

impl Remote {
    pub async fn connect(address: String) -> IoResult<Self> {
        let timeout = Duration::from_secs(30);
        let endpoint = Endpoint::from_shared(format!("http://{address}"))
            .map_err(IoError::other)?
            .connect_timeout(Duration::from_secs(5))
            .timeout(timeout)
            .tcp_nodelay(true);
        let filer = SeaweedFilerClient::new(endpoint.connect().await.map_err(IoError::other)?)
            .max_decoding_message_size(64 << 20);
        let config = filer
            .clone()
            .get_filer_configuration(pb::GetFilerConfigurationRequest {})
            .await
            .map_err(status)?
            .into_inner();
        // Older servers can silently ignore no-replace flags. Cipher clusters
        // also require a different upload format, even for newly created files.
        if config.cipher || !config.capabilities.iter().any(|s| s == "rename-noreplace") {
            return Err(IoError::new(
                ErrorKind::Unsupported,
                "requires an unencrypted filer with rename-noreplace",
            ));
        }
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .build()
            .map_err(IoError::other)?;
        Ok(Self {
            filer,
            http,
            small: volumes(8192),
            bulk: volumes(128 << 10),
        })
    }

    pub async fn resolve(&self, paths: &[String], usage: Use) -> IoResult<Vec<IoResult<Object>>> {
        // Limit pressure on the filer and retain input order.
        let size = 256;
        let width = 4;
        if paths.len() <= size {
            return self.resolve_group(paths, usage).await;
        }
        let mut pending = stream::iter(paths.chunks(size))
            .map(|group| self.resolve_group(group, usage))
            .buffered(width);
        let mut out = Vec::with_capacity(paths.len());
        while let Some(results) = pending.next().await {
            out.extend(results?);
        }
        Ok(out)
    }

    // ListEntries can omit chunk extents, volume routes and read tokens.
    // Use it only for sorted siblings and only when every returned name
    // matches. Gaps, filtered entries, access restrictions and mixed paths
    // must retain exact per-item lookup semantics.
    async fn resolve_group(&self, paths: &[String], usage: Use) -> IoResult<Vec<IoResult<Object>>> {
        if usage == Use::Attrs
            && let Some((dir, first)) = sibling_run(paths)
            && let Ok(rows) = self
                .scan(dir, first.to_owned(), Some(paths), paths.len() as u32)
                .await
            && rows.len() == paths.len()
        {
            let routes = Arc::new(Routes::default());
            return Ok(rows
                .into_iter()
                .map(|entry| {
                    Ok(Object {
                        entry,
                        routes: routes.clone(),
                        cached: None,
                    })
                })
                .collect());
        }
        self.lookup_group(paths).await
    }
    pub async fn lookup(&self, paths: &[String]) -> IoResult<Vec<IoResult<Object>>> {
        self.resolve(paths, Use::Fresh).await
    }
    async fn lookup_group(&self, group: &[String]) -> IoResult<Vec<IoResult<Object>>> {
        let mut out = Vec::with_capacity(group.len());
        let requests = group
            .iter()
            .filter(|s| s.as_str() != "/")
            .map(|p| {
                let (directory, name) = split(p)?;
                Ok(Key {
                    directory,
                    name,
                    ..Default::default()
                })
            })
            .collect::<IoResult<Vec<_>>>()?;
        let n = requests.len();
        let reply = if n == 0 {
            Default::default()
        } else {
            self.filer
                .clone()
                .lookup_directory_entries(pb::LookupDirectoryEntriesRequest {
                    requests,
                    ..Default::default()
                })
                .await
                .map_err(status)?
                .into_inner()
        };
        if reply.results.len() != n {
            return Err(ErrorKind::InvalidData.into());
        }
        let routes = Arc::new(Routes {
            locations: reply.locations_map,
            tokens: reply.read_auth,
        });
        let mut results = reply.results.into_iter();
        for p in group {
            let entry = if p == "/" {
                Ok(Entry {
                    is_directory: true,
                    attributes: Some(pb::FuseAttributes {
                        file_mode: 0o755,
                        ..Default::default()
                    }),
                    ..Default::default()
                })
            } else {
                let item = results.next().unwrap();
                if !item.error.is_empty() {
                    Err(IoError::other(item.error))
                } else if !item.found {
                    Err(ErrorKind::NotFound.into())
                } else {
                    item.entry
                        .filter(|e| p.rsplit('/').next() == Some(e.name.as_str()))
                        .ok_or_else(|| ErrorKind::InvalidData.into())
                }
            };
            out.push(entry.map(|entry| Object {
                entry,
                routes: routes.clone(),
                cached: None,
            }));
        }
        Ok(out)
    }

    pub async fn object(&self, path: &str) -> IoResult<Object> {
        self.lookup(&[path.to_owned()]).await?.pop().unwrap()
    }

    pub async fn check_directory(&self, path: &str) -> IoResult<()> {
        if path == "/" {
            return Ok(());
        }
        let (directory, name) = split(path)?;
        let e = self
            .filer
            .clone()
            .lookup_directory_entry(Key {
                directory,
                name,
                ..Default::default()
            })
            .await
            .map_err(status)?
            .into_inner()
            .entry
            .ok_or(ErrorKind::NotFound)?;
        if !e.is_directory {
            return Err(ErrorKind::NotADirectory.into());
        }
        Ok(())
    }

    pub async fn list(&self, path: &str, after: String, limit: u32) -> IoResult<Vec<Entry>> {
        self.scan(path, after, None, limit).await
    }
    async fn scan(
        &self,
        path: &str,
        after: String,
        expected: Option<&[String]>,
        limit: u32,
    ) -> IoResult<Vec<Entry>> {
        let inclusive = expected.is_some();
        let mut response = self
            .filer
            .clone()
            .list_entries(pb::ListEntriesRequest {
                directory: path.into(),
                start_from_file_name: after.clone(),
                inclusive_start_from: inclusive,
                limit,
                omit_chunks: true,
                ..Default::default()
            })
            .await
            .map_err(status)?
            .into_inner();
        let mut rows: Vec<Entry> = Vec::with_capacity(limit as usize);
        tokio::time::timeout(Duration::from_secs(30), async {
            while let Some(row) = response.message().await.map_err(status)? {
                let e = row.entry.ok_or(ErrorKind::InvalidData)?;
                let last = rows
                    .last()
                    .map_or(if inclusive { "" } else { after.as_str() }, |e| {
                        e.name.as_str()
                    });
                if e.name.as_str() <= last
                    || e.name.contains(['/', '\0'])
                    || matches!(e.name.as_str(), "." | "..")
                    || rows.len() >= limit as usize
                {
                    return Err(ErrorKind::InvalidData.into());
                }
                // A gap invalidates the attribute scan. Stop the stream
                // immediately so exact lookup can resolve this group.
                if let Some(names) = expected
                    && names.get(rows.len()).and_then(|p| p.rsplit('/').next())
                        != Some(e.name.as_str())
                {
                    break;
                }
                // Don't pin inline content, extended attributes or remote
                // storage descriptors for the lifetime of a paging cursor.
                let mut attrs = e.attributes;
                if let Some(a) = &mut attrs {
                    a.file_size = a.file_size.max(e.content.len() as u64);
                }
                rows.push(Entry {
                    name: e.name,
                    is_directory: e.is_directory,
                    attributes: attrs,
                    ..Default::default()
                });
            }
            IoResult::Ok(())
        })
        .await
        .map_err(|_| ErrorKind::TimedOut)??;
        Ok(rows)
    }

    pub async fn read(&self, obj: &Object, start: u64, len: usize) -> IoResult<Vec<u8>> {
        Self::read_from(&self.small, obj, start, len, 1).await
    }
    async fn read_from(
        client: &Volumes,
        obj: &Object,
        start: u64,
        len: usize,
        parallel: usize,
    ) -> IoResult<Vec<u8>> {
        let e = &obj.entry;
        check_file(e)?;
        let n = size(e).saturating_sub(start).min(len as u64) as usize;
        if n == 0 {
            return Ok(Vec::new());
        }
        if n > 64 << 20 {
            return Err(ErrorKind::FileTooLarge.into());
        }
        if let Some(data) = &obj.cached {
            return Ok(data[start as usize..start as usize + n].to_vec());
        }
        if !e.content.is_empty() {
            return Ok(e
                .content
                .get(start as usize..start as usize + n)
                .ok_or(ErrorKind::InvalidData)?
                .to_vec());
        }
        let mut buf = vec![0; n];
        if parallel > 1 && e.chunks.len() > 1 && disjoint(&e.chunks) {
            // Borrow non-overlapping portions of the output. Gaps remain
            // zero, and no second file-sized transfer buffer is needed.
            let mut tail = &mut buf[..];
            let mut pos = start;
            for group in e.chunks.chunks(parallel) {
                let mut pending = Vec::with_capacity(group.len());
                for c in group {
                    let base = c.offset as u64;
                    let a = start.max(base);
                    let b = (start + n as u64).min(base + c.size);
                    if b <= a {
                        continue;
                    }
                    let (dst, rest) = tail[(a - pos) as usize..].split_at_mut((b - a) as usize);
                    tail = rest;
                    pos = b;
                    pending.push(Self::read_chunk(client, &obj.routes, c, a - base, dst));
                }
                futures_util::future::try_join_all(pending).await?;
            }
            return Ok(buf);
        }
        let mut order = Vec::new();
        if !e.chunks.is_sorted_by_key(|c| c.modified_ts_ns) {
            order.extend(0..e.chunks.len());
            order.sort_by_key(|&i| e.chunks[i].modified_ts_ns);
        }
        for i in 0..e.chunks.len() {
            let c = &e.chunks[order.get(i).copied().unwrap_or(i)];
            let base = u64::try_from(c.offset).map_err(|_| ErrorKind::InvalidData)?;
            let a = start.max(base);
            let b = (start + n as u64).min(base.checked_add(c.size).ok_or(ErrorKind::InvalidData)?);
            if b <= a {
                continue;
            }
            Self::read_chunk(
                client,
                &obj.routes,
                c,
                a - base,
                &mut buf[(a - start) as usize..(b - start) as usize],
            )
            .await?;
        }
        Ok(buf)
    }
    async fn read_chunk(
        client: &Volumes,
        routes: &Routes,
        c: &FileChunk,
        offset: u64,
        dst: &mut [u8],
    ) -> IoResult<()> {
        let id = fid(c)?;
        let volume = id.split_once(',').unwrap().0;
        let locations = routes.locations.get(volume).ok_or(ErrorKind::NotFound)?;
        let token = routes.tokens.get(&id);
        let mut last_error = None;
        for loc in &locations.locations {
            let result = Self::fetch(
                client,
                &loc.url,
                &id,
                token,
                offset,
                offset + dst.len() as u64,
                c.size,
                dst,
            )
            .await;
            match result {
                Ok(()) => return Ok(()),
                Err(e) => last_error = Some(e),
            }
        }
        Err(last_error.unwrap_or_else(|| IoError::other("no readable replica")))
    }
    #[allow(clippy::too_many_arguments)]
    async fn fetch(
        client: &Volumes,
        addr: &str,
        id: &str,
        token: Option<&String>,
        a: u64,
        b: u64,
        size: u64,
        mut dst: &mut [u8],
    ) -> IoResult<()> {
        tokio::time::timeout(Duration::from_secs(30), async {
            let uri = http::Uri::builder()
                .scheme("http")
                .authority(addr)
                .path_and_query(format!("/{id}"))
                .build()
                .map_err(IoError::other)?;
            let mut req = http::Request::get(uri).header("Accept-Encoding", "identity");
            if let Some(t) = token {
                req = req.header("Authorization", format!("Bearer {t}"));
            }
            if a != 0 || b != size {
                req = req.header("Range", format!("bytes={a}-{}", b - 1));
            }
            let mut resp = client
                .request(req.body(Empty::new()).map_err(IoError::other)?)
                .await
                .map_err(IoError::other)?;
            if a == 0 && b == size && resp.status() != 200 {
                return Err(ErrorKind::InvalidData.into());
            }
            if (a != 0 || b != size)
                && (resp.status() != 206
                    || resp
                        .headers()
                        .get("Content-Range")
                        .and_then(|h| h.to_str().ok())
                        != Some(&format!("bytes {a}-{}/{size}", b - 1)))
            {
                return Err(ErrorKind::InvalidData.into());
            }
            while let Some(frame) = resp.body_mut().frame().await {
                let Ok(data) = frame.map_err(IoError::other)?.into_data() else {
                    continue;
                };
                if data.len() > dst.len() {
                    return Err(ErrorKind::InvalidData.into());
                }
                dst[..data.len()].copy_from_slice(&data);
                dst = &mut dst[data.len()..];
            }
            if !dst.is_empty() {
                return Err(ErrorKind::UnexpectedEof.into());
            }
            Ok(())
        })
        .await
        .map_err(|_| ErrorKind::TimedOut)?
    }
    pub async fn read_many(
        &self,
        jobs: Vec<IoResult<(Object, u64, usize)>>,
    ) -> Vec<IoResult<Vec<u8>>> {
        // Avoid cross-thread dispatch on small batches. Keep the bulk
        // sockets on their own runtime so they progress even during local
        // reads, when only the caller's driver is polling the small pool.
        static DATA: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
        let max_len = jobs.iter().flatten().map(|(_, _, n)| *n).max().unwrap_or(0);
        let large = max_len > 64 << 10;
        // Allow a wider window for small responses. Divide the larger
        // transfer window between files and independent chunks.
        let width = if max_len <= 8192 { 64 } else { 32 };
        if large
            && DATA.get().is_none()
            && let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            && let Err(other) = DATA.set(rt)
        {
            other.shutdown_background();
        }
        let parallel = (width / jobs.len().max(1)).clamp(1, 8);
        let pool = if large { DATA.get() } else { None };
        // Keep the transport busy even when an early request is slow.
        let mut results: Vec<_> = (0..jobs.len()).map(|_| None).collect();
        let mut pending = stream::iter(jobs.into_iter().enumerate())
            .map(|(i, job)| async move {
                let result = match (pool, job) {
                    (_, Err(e)) => Err(e),
                    (Some(rt), Ok((obj, start, len))) if len > 64 << 10 => {
                        let client = self.bulk.clone();
                        rt.spawn(async move {
                            Self::read_from(&client, &obj, start, len, parallel).await
                        })
                        .await
                        .unwrap_or_else(|e| Err(IoError::other(e)))
                    }
                    (_, Ok((obj, start, len))) => self.read(&obj, start, len).await,
                };
                (i, result)
            })
            .buffer_unordered(width);
        while let Some((i, result)) = pending.next().await {
            results[i] = Some(result);
        }
        results.into_iter().map(Option::unwrap).collect()
    }

    pub async fn upload(&self, path: &str, bytes: &[u8], ts: i64) -> IoResult<(FileChunk, String)> {
        let a = self
            .filer
            .clone()
            .assign_volume(pb::AssignVolumeRequest {
                path: path.into(),
                count: 1,
                expected_data_size: bytes.len() as u64,
                ..Default::default()
            })
            .await
            .map_err(status)?
            .into_inner();
        if !a.error.is_empty() {
            return Err(server_error(&a.error));
        }
        let loc = a.location.ok_or(ErrorKind::InvalidData)?;
        let chunk = FileChunk {
            file_id: a.file_id,
            size: bytes.len() as u64,
            modified_ts_ns: ts,
            ..Default::default()
        };
        let mut req = self
            .http
            .post(format!("http://{}/{}?fsync=true", loc.url, fid(&chunk)?))
            .header("Content-Type", "application/octet-stream")
            .body(bytes.to_owned());
        if !a.auth.is_empty() {
            req = req.bearer_auth(a.auth)
        }
        let resp = req
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(IoError::other)?;
        let result = resp
            .json::<serde_json::Value>()
            .await
            .map_err(IoError::other)?;
        if result["size"].as_u64() != Some(bytes.len() as u64)
            || result["error"].as_str().is_some_and(|e| !e.is_empty())
        {
            return Err(IoError::other("volume rejected upload"));
        }
        Ok((chunk, a.assign_auth))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn size_covers_sparse_chunks_and_trailing_holes() {
        let mut e = Entry {
            attributes: Some(Default::default()),
            chunks: vec![
                FileChunk {
                    offset: 4096,
                    size: 3,
                    ..Default::default()
                },
                FileChunk {
                    offset: 0,
                    size: 1,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        assert_eq!(size(&e), 4099);
        e.attributes.as_mut().unwrap().file_size = 8192;
        assert_eq!(size(&e), 8192);
    }
    #[test]
    fn parallel_chunks_must_be_in_order_and_disjoint() {
        let chunk = |offset, size| FileChunk {
            offset,
            size,
            ..Default::default()
        };
        assert!(disjoint(&[chunk(0, 5), chunk(5, 2), chunk(10, 7)]));
        assert!(!disjoint(&[chunk(0, 5), chunk(4, 2)]));
        assert!(!disjoint(&[chunk(8, 1), chunk(1, 1)]));
        assert!(!disjoint(&[chunk(-1, 1)]));
        assert!(!disjoint(&[chunk(1, u64::MAX)]));
    }
}
