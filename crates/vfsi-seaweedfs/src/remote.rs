use super::*;
mod endpoint;
mod inventory;
mod manifest;
pub(super) use endpoint::valid_endpoint;
mod origins;
mod pool;
use origins::Origins;
mod watch;
use futures_util::{StreamExt, stream};
use http_body_util::{BodyExt, Full, Limited};
use hyper_util::{
    client::legacy::{Client as HttpClient, connect::HttpConnector},
    rt::TokioExecutor,
};
use pb::{
    Entry, FileChunk, LookupDirectoryEntryRequest as Key, seaweed_filer_client::SeaweedFilerClient,
};
use std::time::Duration;
use tokio::time::Instant;
use tonic::codegen::{Bytes, http};
use tonic::transport::{Channel, Endpoint};
pub(super) use watch::Watch;

// Don't pin inline content, extended attributes or remote storage descriptors
// for the lifetime of a paging cursor or a recursive listing.
fn listing_entry(e: Entry) -> Entry {
    // Filers may still return chunks despite the listing projection.
    // Preserve their logical end before dropping them, just as in a lookup.
    let file_size = size(&e);
    let mut attrs = e.attributes;
    if let Some(a) = &mut attrs {
        a.file_size = file_size;
    }
    Entry {
        name: e.name,
        hard_link_counter: e.hard_link_counter,
        is_directory: e.is_directory,
        attributes: attrs,
        ..Default::default()
    }
}

struct Transfer {
    blocks: Option<Cache>,
    deadline: Instant,
    stalled: std::sync::Mutex<std::collections::HashSet<String>>,
}

impl Transfer {
    fn new(deadline: Instant) -> Self {
        Self {
            deadline,
            blocks: None,
            stalled: Default::default(),
        }
    }
    fn replicas<'a>(&self, locations: &'a pb::Locations) -> std::borrow::Cow<'a, [pb::Location]> {
        let peers = &locations.locations;
        if peers.len() > 1 {
            let stalled = self.stalled.lock().unwrap();
            if !stalled.is_empty() && peers.iter().any(|loc| stalled.contains(&loc.url)) {
                let mut ordered = peers.clone();
                ordered.sort_by_key(|p| stalled.contains(&p.url));
                return std::borrow::Cow::Owned(ordered);
            }
        }
        std::borrow::Cow::Borrowed(peers)
    }
    // Preserve a share for later replicas and avoid repeatedly waiting
    // for a stalled server on each chunk of the same file.
    async fn attempt<T>(
        &self,
        addr: &str,
        deadline: Instant,
        left: usize,
        request: impl Future<Output = IoResult<T>>,
    ) -> IoResult<T> {
        if left <= 1 {
            return request.await;
        }
        let share = deadline.saturating_duration_since(Instant::now()) / left as u32;
        let result = tokio::time::timeout(share, request)
            .await
            .unwrap_or_else(|_| Err(ErrorKind::TimedOut.into()));
        if matches!(&result, Err(e) if e.kind() == ErrorKind::TimedOut) {
            self.stalled.lock().unwrap().insert(addr.to_owned());
        }
        result
    }
}
const RPC_TIMEOUT: Duration = Duration::from_secs(30);

// The channel timeout covers response headers. Also bound decoding the
// body so a stalled filer cannot hold the synchronous client indefinitely.
async fn filer_response<T>(
    rpc: impl Future<Output = Result<tonic::Response<T>, tonic::Status>>,
) -> IoResult<T> {
    filer_response_with_timeout(RPC_TIMEOUT, rpc).await
}

async fn filer_response_with_timeout<T>(
    timeout: Duration,
    rpc: impl Future<Output = Result<tonic::Response<T>, tonic::Status>>,
) -> IoResult<T> {
    Ok(tokio::time::timeout(timeout, rpc)
        .await
        .map_err(|_| ErrorKind::TimedOut)?
        .map_err(status)?
        .into_inner())
}

pub(crate) const MAX_READ: usize = 64 << 20;

fn volume_request(
    client: &Volumes,
    addr: &str,
    id: &str,
    token: Option<&String>,
    compressed: bool,
) -> IoResult<http::request::Builder> {
    let uri = volume_uri(client, addr, id)?;
    let mut req = http::Request::get(uri).header(
        "Accept-Encoding",
        if compressed { "gzip" } else { "identity" },
    );
    if let Some(t) = token {
        req = authorize_volume(req, t)?;
    }
    Ok(req)
}

fn authorize_volume(req: http::request::Builder, token: &str) -> IoResult<http::request::Builder> {
    let mut header =
        http::HeaderValue::from_str(&tls::bearer(token)?).map_err(|_| ErrorKind::InvalidData)?;
    header.set_sensitive(true);
    Ok(req.header("Authorization", header))
}

fn volume_uri(client: &Volumes, addr: &str, id: &str) -> IoResult<http::Uri> {
    if !valid_endpoint(addr) {
        return Err(ErrorKind::InvalidData.into());
    }
    if let Transport::Secure(_, Some(allowed)) = &client.transport
        && !allowed.contains(addr)
    {
        return Err(ErrorKind::PermissionDenied.into());
    }
    http::Uri::builder()
        .scheme(match &client.transport {
            Transport::Plain(_) => "http",
            Transport::Secure(..) => "https",
        })
        .authority(addr)
        .path_and_query(format!("/{id}"))
        .build()
        .map_err(IoError::other)
}
fn check_response<T>(resp: &http::Response<T>, compressed: bool, range: bool) -> IoResult<()> {
    match resp.status().as_u16() {
        401 | 403 => return Err(ErrorKind::PermissionDenied.into()),
        404 | 410 => return Err(ErrorKind::StaleNetworkFileHandle.into()),
        408 | 504 => return Err(ErrorKind::TimedOut.into()),
        429 | 503 => return Err(ErrorKind::WouldBlock.into()),
        200 if !range => {}
        206 if range => {}
        _ => return Err(ErrorKind::InvalidData.into()),
    }
    let mut enc = resp.headers().get_all("Content-Encoding").iter();
    let ok = match enc.next() {
        None => !compressed,
        Some(h) => {
            h.as_bytes()
                .eq_ignore_ascii_case(if compressed { b"gzip" } else { b"identity" })
        }
    };
    if !ok || enc.next().is_some() || resp.headers().contains_key("Content-Range") != range {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(())
}

#[derive(Clone)]
struct Volumes {
    transport: Transport,
    metrics: Option<Metrics>,
}
#[derive(Clone)]
enum Transport {
    Plain(Arc<Origins<HttpClient<HttpConnector, Full<Bytes>>>>),
    Secure(
        Arc<Origins<HttpClient<hyper_rustls::HttpsConnector<HttpConnector>, Full<Bytes>>>>,
        Option<Arc<std::collections::HashSet<String>>>,
    ),
}
impl Volumes {
    fn new(
        buffer: usize,
        concurrency: usize,
        tls: Option<&Tls>,
        metrics: Option<&Metrics>,
    ) -> Self {
        Self::configured(buffer, concurrency, tls, metrics, true)
    }
    fn configured(
        buffer: usize,
        concurrency: usize,
        tls: Option<&Tls>,
        metrics: Option<&Metrics>,
        retry_unsent: bool,
    ) -> Self {
        let mut connector = HttpConnector::new();
        connector.set_nodelay(true);
        let mut builder = HttpClient::builder(TokioExecutor::new());
        builder
            .retry_canceled_requests(retry_unsent)
            .pool_timer(hyper_util::rt::TokioTimer::new())
            .pool_idle_timeout(Duration::from_secs(10))
            .pool_max_idle_per_host(concurrency)
            .http1_read_buf_exact_size(buffer);
        let transport = if let Some(tls) = tls {
            connector.enforce_http(false);
            let https = hyper_rustls::HttpsConnectorBuilder::new()
                .with_tls_config(tls.volume.clone())
                .https_only()
                .enable_http1()
                .wrap_connector(connector);
            Transport::Secure(
                Arc::new(Origins::new(move || builder.build(https.clone()))),
                tls.allowed.clone(),
            )
        } else {
            Transport::Plain(Arc::new(Origins::new(move || {
                builder.build(connector.clone())
            })))
        };
        Self {
            transport,
            metrics: metrics.cloned(),
        }
    }
    fn request(
        &self,
        req: http::Request<Full<Bytes>>,
    ) -> hyper_util::client::legacy::ResponseFuture {
        if let Some(metrics) = &self.metrics {
            metrics.volume();
        }
        let authority = req.uri().authority().expect("validated volume authority");
        match &self.transport {
            Transport::Plain(client) => client.get(authority).request(req),
            Transport::Secure(client, _) => client.get(authority).request(req),
        }
    }
}
#[cfg(test)]
fn volumes(buffer: usize) -> Volumes {
    Volumes::new(buffer, 16, None, None)
}

// Never derive Debug here. A grant can include a write credential.
pub(super) struct Grant {
    url: String,
    token: String,
}
impl Grant {
    fn authorize(&self, req: http::request::Builder) -> IoResult<http::request::Builder> {
        if self.token.is_empty() {
            Ok(req)
        } else {
            authorize_volume(req, &self.token)
        }
    }
}
pub(super) struct Upload {
    pub chunk: FileChunk,
    pub auth: String,
    pub grant: Grant,
}
#[derive(Clone)]
pub(crate) struct Remote {
    pub(super) cache: Option<Cache>,
    pub(super) metrics: Option<Metrics>,
    pub(super) policy: ReadPolicy,
    pub filer: pool::Filer,
    pool: Option<Arc<pool::Pool>>,
    recursive_disabled: bool,
    uploads: Volumes,
    cipher: bool,
    small: Volumes,
    medium: Volumes,
    bulk: Volumes,
}
#[derive(Default)]
pub(crate) struct Routes {
    // A manifest read adds only newly resolved child volumes here.
    parent: Option<Arc<Routes>>,
    pub locations: HashMap<String, pb::Locations>,
    pub tokens: HashMap<String, String>,
}
impl Routes {
    fn locations_for(&self, volume: &str) -> Option<&pb::Locations> {
        self.locations
            .get(volume)
            .or_else(|| self.parent.as_ref()?.locations.get(volume))
    }
    fn token(&self, id: &str) -> Option<&String> {
        self.tokens
            .get(id)
            .or_else(|| self.parent.as_ref()?.tokens.get(id))
    }
}
#[derive(Clone)]
pub(crate) struct Object {
    // Only exact chunk lookups can refresh volume routes. Never used
    // for a cached read or a projected metadata row.
    pub refresh_path: Option<Arc<str>>,
    pub entry: Arc<Entry>,
    pub cached: Option<Arc<Vec<u8>>>,
    pub routes: Arc<Routes>,
}

fn refreshable(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::StaleNetworkFileHandle
            | ErrorKind::NotConnected
            | ErrorKind::PermissionDenied
            | ErrorKind::ConnectionAborted
            | ErrorKind::TimedOut
            | ErrorKind::WouldBlock
            | ErrorKind::UnexpectedEof
    )
}

// Compare the complete entry, including chunk IDs, offsets, logical sizes,
// timestamps, flags and immutable metadata. Only locations and credentials
// may change. Conservatively reject even a metadata-only change.
fn pin_refresh(original: &Entry, refreshed: IoResult<Object>) -> IoResult<Object> {
    match refreshed {
        Ok(fresh) if fresh.entry.as_ref() == original => Ok(fresh),
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e),
        _ => Err(ErrorKind::StaleNetworkFileHandle.into()),
    }
}

pub(crate) fn status(e: tonic::Status) -> IoError {
    use tonic::Code;
    let kind = match e.code() {
        Code::NotFound => ErrorKind::NotFound,
        Code::AlreadyExists => ErrorKind::AlreadyExists,
        Code::PermissionDenied | Code::Unauthenticated => ErrorKind::PermissionDenied,
        Code::InvalidArgument => ErrorKind::InvalidInput,
        Code::Unimplemented => ErrorKind::Unsupported,
        Code::Unavailable => ErrorKind::NotConnected,
        // Locally generated tonic statuses retain the source transport
        // error. A remote application cancellation carries no source.
        Code::Cancelled | Code::Unknown | Code::Internal
            if std::error::Error::source(&e).is_some() =>
        {
            ErrorKind::ConnectionAborted
        }
        Code::DeadlineExceeded => ErrorKind::TimedOut,
        _ => return server_error(e.message()),
    };
    IoError::new(kind, e.message().to_owned())
}
pub(super) fn refusal(code: i32) -> Option<ErrorKind> {
    use pb::FilerError::*;
    Some(match pb::FilerError::try_from(code).ok()? {
        EntryAlreadyExists | ExistingIsFile => ErrorKind::AlreadyExists,
        ExistingIsDirectory => ErrorKind::IsADirectory,
        ParentIsFile => ErrorKind::NotADirectory,
        PreconditionFailed => ErrorKind::WouldBlock,
        ReadOnly => ErrorKind::PermissionDenied,
        TtlNotAllowed => ErrorKind::Unsupported,
        EntryNameTooLong => ErrorKind::InvalidInput,
        _ => return None,
    })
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
fn synthetic_root() -> Entry {
    Entry {
        is_directory: true,
        attributes: Some(pb::FuseAttributes {
            file_mode: 0o755,
            ..Default::default()
        }),
        ..Default::default()
    }
}

// Only a per-key negative response can establish a missing file.
fn batch_error(error: IoError) -> IoError {
    if error.kind() == ErrorKind::NotFound {
        IoError::other(error)
    } else {
        error
    }
}
fn failed_group(paths: &[String], error: IoError) -> Vec<IoResult<Object>> {
    let kind = error.kind();
    let cause = Arc::new(error);
    paths
        .iter()
        .map(|path| {
            if path == "/" {
                Ok(Object {
                    entry: Arc::new(synthetic_root()),
                    cached: None,
                    routes: Default::default(),
                    refresh_path: None,
                })
            } else {
                Err(IoError::new(kind, cause.clone()))
            }
        })
        .collect()
}

fn lookup_error(item: pb::LookupDirectoryEntryResult, routes: &Routes) -> IoError {
    // The batch RPC can find a path but report a missing volume in its
    // per-item error. Keep the filer diagnostic and distinguish this from
    // a path miss or unrelated lookup failure.
    if item.found
        && item.entry.as_ref().is_some_and(|e| {
            e.chunks.iter().any(|c| {
                let Ok(id) = fid(c) else { return false };
                let volume = id.split_once(',').unwrap().0;
                routes
                    .locations_for(volume)
                    .is_some_and(|loc| loc.locations.is_empty())
                    && item
                        .error
                        .starts_with(&format!("volume {volume} has no locations"))
            })
        })
    {
        IoError::new(ErrorKind::StaleNetworkFileHandle, item.error)
    } else {
        IoError::other(item.error)
    }
}
pub(crate) fn split(path: &str) -> IoResult<(String, String)> {
    let (d, n) = path.rsplit_once('/').ok_or(ErrorKind::InvalidInput)?;
    if n.is_empty() {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok((if d.is_empty() { "/" } else { d }.into(), n.into()))
}
pub(crate) fn fid(c: &FileChunk) -> IoResult<String> {
    file_id(&c.file_id, c.fid.as_ref())
}

pub(super) fn file_id(text: &str, structured: Option<&pb::FileId>) -> IoResult<String> {
    if text.len() > 35 {
        return Err(ErrorKind::InvalidData.into());
    }
    let id = if !text.is_empty() {
        text.to_owned()
    } else {
        let f = structured.ok_or(ErrorKind::InvalidData)?;
        let width = (64 - f.file_key.leading_zeros() as usize).div_ceil(8) * 2;
        format!("{},{:0width$x}{:08x}", f.volume_id, f.file_key, f.cookie)
    };
    let (vol, key) = id.split_once(',').ok_or(ErrorKind::InvalidData)?;
    if !vol.bytes().all(|b| b.is_ascii_digit())
        || vol.len() > 10
        || vol.parse::<u32>().is_err()
        || !(9..=24).contains(&key.len())
        || !key.bytes().all(|b| b.is_ascii_hexdigit())
    {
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
#[cfg(test)]
pub(crate) fn check_file(e: &Entry) -> IoResult<()> {
    validate(e, false)
}

fn validate(e: &Entry, secure: bool) -> IoResult<()> {
    if e.is_directory {
        return Err(ErrorKind::IsADirectory.into());
    }
    let a = e.attributes.as_ref().ok_or(ErrorKind::InvalidData)?;
    if file_type(e.is_directory, a)?.0 != VfType::Regular
        || e.remote_entry.is_some()
        // SeaweedFS can mark SSE at entry level even for inline data.
        || e.extended.keys().any(|key| {
            let key = key.to_ascii_lowercase();
            key.starts_with("x-seaweedfs-sse-") || key.starts_with("x-amz-server-side-encryption")
        })
        || (!e.content.is_empty() && !e.chunks.is_empty())
    {
        return Err(ErrorKind::Unsupported.into());
    }
    e.chunks.iter().try_for_each(|c| {
        if !secure && !c.cipher_key.is_empty() {
            return Err(ErrorKind::Unsupported.into());
        }
        check_chunk(c)
    })
}

fn check_chunk(c: &FileChunk) -> IoResult<()> {
    if !matches!(c.cipher_key.len(), 0 | 32) || c.sse_type != 0 || !c.sse_metadata.is_empty() {
        return Err(ErrorKind::Unsupported.into());
    }
    if c.offset < 0 || (c.offset as u64).checked_add(c.size).is_none() {
        return Err(ErrorKind::InvalidData.into());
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
    pub(crate) fn check_read(&self, e: &Entry) -> IoResult<()> {
        validate(e, matches!(self.small.transport, Transport::Secure(..)))
    }
    async fn single(
        address: &str,
        read_only: bool,
        policy: ReadPolicy,
        tls: Option<&Tls>,
        metrics: Option<&Metrics>,
    ) -> IoResult<(Self, pb::GetFilerConfigurationResponse)> {
        let scheme = if tls.is_some() { "https" } else { "http" };
        let endpoint = Endpoint::from_shared(format!("{scheme}://{address}"))
            .map_err(IoError::other)?
            .connect_timeout(Duration::from_secs(5))
            .timeout(RPC_TIMEOUT)
            .tcp_nodelay(true);
        let endpoint = if let Some(tls) = tls {
            endpoint
                .tls_config(tls.filer.clone())
                .map_err(IoError::other)?
        } else {
            endpoint
        };
        let filer = SeaweedFilerClient::with_interceptor(
            endpoint.connect().await.map_err(IoError::other)?,
            tls::FilerAuth::new(tls, metrics),
        )
        .max_decoding_message_size(64 << 20);
        let config = filer_response(
            filer
                .clone()
                .get_filer_configuration(pb::GetFilerConfigurationRequest {}),
        )
        .await?;
        // Older servers can silently ignore no-replace flags. Cipher clusters
        // also require a different upload format, even for newly created files.
        if config.cipher && tls.is_none() {
            return Err(IoError::new(
                ErrorKind::Unsupported,
                "encrypted filers require TLS",
            ));
        }
        if !read_only && !config.capabilities.iter().any(|s| s == "rename-noreplace") {
            return Err(IoError::new(
                ErrorKind::Unsupported,
                "writable clients require rename-noreplace",
            ));
        }
        Ok((
            Self {
                cache: None,
                pool: None,
                recursive_disabled: false,
                metrics: metrics.cloned(),
                policy,
                filer,
                uploads: Volumes::configured(8192, 4, tls, None, false),
                cipher: config.cipher,
                small: Volumes::new(8192, policy.concurrency, tls, metrics),
                medium: Volumes::new(128 << 10, policy.concurrency.min(32), tls, metrics),
                bulk: Volumes::new(128 << 10, policy.concurrency.min(32), tls, metrics),
            },
            config,
        ))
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
        if matches!(usage, Use::Attrs | Use::UncachedAttrs)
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
                        refresh_path: None,
                        entry: Arc::new(entry),
                        routes: routes.clone(),
                        cached: None,
                    })
                })
                .collect());
        }
        let reply = self
            .with_filer(|peer| Self::lookup_group(peer, paths, false))
            .await;
        // Once a read group is submitted, its failure belongs only to
        // that group. Keep local, cached and successful remote siblings.
        // Mutation preflight must still abort before submitting any writes.
        match reply {
            Err(e) if usage != Use::Fresh => Ok(failed_group(paths, e)),
            other => other,
        }
    }
    pub async fn lookup(&self, paths: &[String]) -> IoResult<Vec<IoResult<Object>>> {
        self.resolve(paths, Use::Fresh).await
    }
    async fn lookup_group(
        mut peer: pool::Filer,
        group: &[String],
        authoritative: bool,
    ) -> IoResult<Vec<IoResult<Object>>> {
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
            filer_response(
                peer.lookup_directory_entries(pb::LookupDirectoryEntriesRequest {
                    requests,
                    unavailable_volume_is_miss: authoritative,
                }),
            )
            .await
            .map_err(batch_error)?
        };
        if reply.results.len() != n {
            return Err(ErrorKind::InvalidData.into());
        }
        let routes = Arc::new(Routes {
            parent: None,
            locations: reply.locations_map,
            tokens: reply.read_auth,
        });
        let mut results = reply.results.into_iter();
        for p in group {
            let entry = if p == "/" {
                Ok(synthetic_root())
            } else {
                let item = results.next().unwrap();
                if !item.error.is_empty() {
                    Err(lookup_error(item, &routes))
                } else if !item.found {
                    Err(ErrorKind::NotFound.into())
                } else {
                    item.entry
                        .filter(|e| p.rsplit('/').next() == Some(e.name.as_str()))
                        .ok_or_else(|| ErrorKind::InvalidData.into())
                }
            };
            out.push(entry.map(|entry| Object {
                refresh_path: (!entry.chunks.is_empty()).then(|| Arc::from(p.as_str())),
                entry: Arc::new(entry),
                routes: routes.clone(),
                cached: None,
            }));
        }
        Ok(out)
    }

    pub async fn object(&self, path: &str) -> IoResult<Object> {
        self.resolve_group(&[path.to_owned()], Use::Fresh)
            .await?
            .pop()
            .unwrap()
    }

    pub async fn check_directory(&self, path: &str) -> IoResult<()> {
        if path == "/" {
            return Ok(());
        }
        let e = self
            .with_filer(|mut peer| async move {
                let (directory, name) = split(path)?;
                filer_response(peer.lookup_directory_entry(Key {
                    directory,
                    name,
                    ..Default::default()
                }))
                .await
            })
            .await?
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
        self.with_filer(|peer| Self::scan_once(peer, path, &after, expected, limit))
            .await
    }
    async fn scan_once(
        mut peer: pool::Filer,
        path: &str,
        after: &str,
        expected: Option<&[String]>,
        limit: u32,
    ) -> IoResult<Vec<Entry>> {
        let inclusive = expected.is_some();
        let mut response = filer_response(peer.list_entries(pb::ListEntriesRequest {
            directory: path.into(),
            start_from_file_name: after.to_owned(),
            inclusive_start_from: inclusive,
            limit,
            omit_chunks: true,
            ..Default::default()
        }))
        .await?;
        let mut rows: Vec<Entry> = Vec::with_capacity(limit as usize);
        tokio::time::timeout(RPC_TIMEOUT, async {
            while let Some(row) = response.message().await.map_err(status)? {
                let e = row.entry.ok_or(ErrorKind::InvalidData)?;
                let last = rows
                    .last()
                    .map_or(if inclusive { "" } else { after }, |e| e.name.as_str());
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
                rows.push(listing_entry(e));
            }
            IoResult::Ok(())
        })
        .await
        .map_err(|_| ErrorKind::TimedOut)??;
        Ok(rows)
    }

    fn cached_range(&self, obj: &Object, data: &[u8], start: u64, len: usize) -> IoResult<Vec<u8>> {
        self.check_read(&obj.entry)?;
        let n = size(&obj.entry).saturating_sub(start).min(len as u64);
        if n == 0 {
            return Ok(Vec::new());
        }
        if n > self.policy.max_bytes as u64 {
            return Err(ErrorKind::FileTooLarge.into());
        }
        let offset = usize::try_from(start).map_err(|_| ErrorKind::InvalidData)?;
        Ok(data
            .get(offset..)
            .and_then(|tail| tail.get(..n as usize))
            .ok_or(ErrorKind::InvalidData)?
            .to_vec())
    }

    pub async fn read(&self, obj: &Object, start: u64, len: usize) -> IoResult<Vec<u8>> {
        self.read_with(&self.small, obj, start, len, 1).await
    }
    async fn read_with(
        &self,
        client: &Volumes,
        obj: &Object,
        start: u64,
        len: usize,
        parallel: usize,
    ) -> IoResult<Vec<u8>> {
        if let Some(data) = &obj.cached {
            return self.cached_range(obj, data, start, len);
        }
        if size(&obj.entry).saturating_sub(start).min(len as u64) > self.policy.max_bytes as u64 {
            return Err(ErrorKind::FileTooLarge.into());
        }
        let deadline = Instant::now() + self.policy.timeout;
        let mut transfer = Transfer::new(deadline);
        if len <= 65536 && (start != 0 || (len as u64) < size(&obj.entry)) {
            transfer.blocks = self.cache.clone();
        }
        let transfer = &transfer;
        tokio::time::timeout_at(deadline, async {
            let mut result = self
                .read_once(client, obj, start, len, parallel, transfer)
                .await;
            for attempt in 0..self.policy.max_refreshes {
                let (Err(error), Some(path)) = (&result, obj.refresh_path.as_deref()) else {
                    break;
                };
                if !refreshable(error.kind()) && !pool::transient(error) {
                    break;
                }
                if !self.policy.backoff.is_zero() {
                    tokio::time::sleep(self.policy.backoff * (1u32 << attempt)).await;
                }
                metrics::count(&self.metrics, |c| &c.route_refreshes);
                // The stock filer bypasses its route cache only in validation
                // mode. Convert a miss to stale, never switch generations.
                let keys = [path.to_owned()];
                let refreshed = self
                    .with_filer_until(deadline, |peer| Self::lookup_group(peer, &keys, true))
                    .await
                    .and_then(|mut entries| entries.pop().ok_or(ErrorKind::InvalidData)?);
                let fresh = match pin_refresh(&obj.entry, refreshed) {
                    Err(e) if pool::transient(&e) => {
                        result = Err(e);
                        continue;
                    }
                    other => other?,
                };
                result = self
                    .read_once(client, &fresh, start, len, parallel, transfer)
                    .await;
            }
            result
        })
        .await
        .map_err(|_| ErrorKind::TimedOut)?
    }
    async fn read_once(
        &self,
        client: &Volumes,
        obj: &Object,
        start: u64,
        len: usize,
        parallel: usize,
        transfer: &Transfer,
    ) -> IoResult<Vec<u8>> {
        if obj.entry.chunks.iter().any(|c| c.is_chunk_manifest) {
            self.check_read(&obj.entry)?;
            let n = size(&obj.entry).saturating_sub(start).min(len as u64);
            if n == 0 {
                return Ok(Vec::new());
            }
            if n > MAX_READ as u64 {
                return Err(ErrorKind::FileTooLarge.into());
            }
            let flat = self.expand(client, obj, start..start + n, transfer).await?;
            Self::read_from(client, &flat, start, len, parallel, transfer).await
        } else {
            Self::read_from(client, obj, start, len, parallel, transfer).await
        }
    }
    async fn read_from(
        client: &Volumes,
        obj: &Object,
        start: u64,
        len: usize,
        parallel: usize,
        transfer: &Transfer,
    ) -> IoResult<Vec<u8>> {
        let e = &obj.entry;
        validate(e, matches!(client.transport, Transport::Secure(..)))?;
        let n = size(e).saturating_sub(start).min(len as u64) as usize;
        if n == 0 {
            return Ok(Vec::new());
        }
        if n > MAX_READ {
            return Err(ErrorKind::FileTooLarge.into());
        }
        if !e.content.is_empty() {
            // Like filer.WriteInlineContent, return zeros past the inline
            // prefix up to the declared EOF, even for a range in the hole.
            let mut data = vec![0; n];
            if start < e.content.len() as u64 {
                let tail = &e.content[start as usize..];
                let count = n.min(tail.len());
                data[..count].copy_from_slice(&tail[..count]);
            }
            return Ok(data);
        }
        let mut buf = vec![0; n];
        let end = start + n as u64;
        if e.chunks.len() > 1 && !disjoint(&e.chunks) {
            // Read only winning bytes. Fetching every overlapping chunk can
            // make a live read fail when an obsolete replica is unavailable.
            for span in plan::reads(&e.chunks, start..end) {
                let a = span.range.start;
                let b = span.range.end;
                Self::read_chunk(
                    client,
                    &obj.routes,
                    span.chunk,
                    a - span.chunk.offset as u64,
                    &mut buf[(a - start) as usize..(b - start) as usize],
                    transfer,
                )
                .await?;
            }
            return Ok(buf);
        }

        // Ordered disjoint extents need no sort or per-chunk plan.
        let mut tail = &mut buf[..];
        let mut pos = start;
        for group in e.chunks.chunks(parallel) {
            let mut pending = Vec::new();
            for c in group {
                let base = c.offset as u64;
                let a = start.max(base);
                let b = end.min(base + c.size);
                if b <= a {
                    continue;
                }
                let (dst, rest) = tail[(a - pos) as usize..].split_at_mut((b - a) as usize);
                tail = rest;
                pos = b;
                let read = Self::read_chunk(client, &obj.routes, c, a - base, dst, transfer);
                if group.len() == 1 {
                    read.await?;
                } else {
                    pending.push(read);
                }
            }
            if !pending.is_empty() {
                futures_util::future::try_join_all(pending).await?;
            }
        }
        Ok(buf)
    }
    async fn read_chunk(
        client: &Volumes,
        routes: &Routes,
        c: &FileChunk,
        offset: u64,
        dst: &mut [u8],
        transfer: &Transfer,
    ) -> IoResult<()> {
        if c.is_chunk_manifest {
            return Err(ErrorKind::InvalidData.into());
        }
        let id = fid(c)?;
        let slot = if let Some(cache) = &transfer.blocks {
            cache.acquire(&id, c, offset, dst.len()).await
        } else {
            None
        };
        if slot.as_ref().is_some_and(|s| s.read(dst)) {
            metrics::count(&client.metrics, |c| &c.range_hits);
            return Ok(());
        }
        let volume = id.split_once(',').unwrap().0;
        // A missing replica is a data-plane failure, not a missing path.
        let locations = routes
            .locations_for(volume)
            .ok_or(ErrorKind::StaleNetworkFileHandle)?;
        let token = routes.token(&id);
        let mut last_error = None;
        for (i, loc) in transfer.replicas(locations).iter().enumerate() {
            if i > 0 {
                metrics::count(&client.metrics, |c| &c.volume_retries);
            }
            let result = transfer
                .attempt(
                    &loc.url,
                    transfer.deadline,
                    locations.locations.len() - i,
                    Self::fetch(client, &loc.url, &id, token, offset, c, dst),
                )
                .await;
            match result {
                Ok(()) => {
                    if let Some(s) = slot {
                        s.store(dst);
                    }
                    return Ok(());
                }
                Err(e) => last_error = Some(e),
            }
        }
        Err(last_error.unwrap_or_else(|| ErrorKind::StaleNetworkFileHandle.into()))
    }
    #[allow(clippy::too_many_arguments)]
    async fn fetch(
        client: &Volumes,
        addr: &str,
        id: &str,
        token: Option<&String>,
        a: u64,
        chunk: &FileChunk,
        mut dst: &mut [u8],
    ) -> IoResult<()> {
        let size = chunk.size;
        let compressed = chunk.is_compressed;
        tokio::time::timeout(RPC_TIMEOUT, async {
            if !chunk.cipher_key.is_empty() {
                if size > MAX_READ as u64 {
                    return Err(ErrorKind::FileTooLarge.into());
                }
                let (data, _permit) = manifest::fetch(client, addr, id, token, chunk).await?;
                if compressed {
                    return gzip::read(http_body_util::Full::new(Bytes::from(data)), a, size, dst)
                        .await;
                }
                if (data.len() as u64) < size {
                    return Err(ErrorKind::InvalidData.into());
                }
                dst.copy_from_slice(
                    data.get(a as usize..a as usize + dst.len())
                        .ok_or(ErrorKind::InvalidData)?,
                );
                return Ok(());
            }
            let b = a + dst.len() as u64;
            let request = |range: bool| async move {
                let mut req = volume_request(client, addr, id, token, compressed)?;
                if range {
                    req = req.header("Range", format!("bytes={a}-{}", b - 1));
                }
                client
                    .request(req.body(Full::default()).map_err(IoError::other)?)
                    .await
                    .map_err(|e| IoError::new(ErrorKind::ConnectionAborted, e))
            };
            let mut range = !compressed && (a != 0 || b != size);
            let mut resp = request(range).await?;
            // TruncateChunks can shorten a logical chunk without replacing
            // the physical needle. Require a complete response for the visible
            // bytes, never accept the prefix of a failed or abandoned GET.
            if !compressed
                && !range
                && resp.status() == 200
                && resp
                    .headers()
                    .get("Content-Length")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<u64>().ok())
                    .is_some_and(|n| n > size)
            {
                drop(resp);
                range = true;
                resp = request(range).await?;
            }
            // HTTP framing alone cannot tell us whether the bytes are
            // the original file. Reject transformed bodies and stale ranges.
            check_response(&resp, compressed, range)?;
            if compressed {
                return gzip::read(resp.into_body(), a, size, dst).await;
            }
            if range {
                let mut values = resp.headers().get_all("Content-Range").iter();
                let total = values
                    .next()
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.strip_prefix(&format!("bytes {a}-{}/", b - 1)))
                    .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
                    .and_then(|v| v.parse::<u64>().ok());
                if values.next().is_some() || total.is_none_or(|n| n < size) {
                    return Err(ErrorKind::InvalidData.into());
                }
            }
            while let Some(frame) = resp.body_mut().frame().await {
                let Ok(data) = frame
                    .map_err(|e| IoError::new(ErrorKind::ConnectionAborted, e))?
                    .into_data()
                else {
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
    // Merge consecutive overlapping ranges only on the same pinned entry,
    // wholly within a single data chunk. Never combine unrelated failure
    // domains, EOF probes, manifest reads or cache window keys.
    pub(super) async fn read_windows(
        &self,
        windows: Vec<(Object, u64, usize)>,
    ) -> Vec<IoResult<Vec<u8>>> {
        if let [(obj, at, len)] = windows.as_slice() {
            return vec![self.read(obj, *at, *len).await];
        }
        if self.cache.is_some() {
            return self.read_many(windows.into_iter().map(Ok).collect()).await;
        }
        let limit = self.policy.max_bytes.min(64 << 10);
        let mut groups: Vec<(Object, u64, usize)> = Vec::with_capacity(windows.len());
        let mut logical = Vec::with_capacity(windows.len());
        for (obj, at, len) in windows {
            let index = groups.len();
            if let Some((previous, start, total)) = groups.last_mut()
                && Arc::ptr_eq(&previous.entry, &obj.entry)
                && let [chunk] = obj.entry.chunks.as_slice()
                && !chunk.is_chunk_manifest
                && chunk.offset == 0
                && !obj.entry.is_directory
                && at >= *start
                && at - *start < *total as u64
                && len != 0
                && let Some(end) = at.checked_add(len as u64)
                && end <= chunk.size.min(size(&obj.entry))
                && end - *start <= limit as u64
                && *total <= limit
                && *total as u64 <= chunk.size.min(size(&obj.entry)).saturating_sub(*start)
            {
                *total = (*total).max((end - *start) as usize);
                logical.push((index - 1, (at - *start) as usize, len));
            } else {
                logical.push((groups.len(), 0, len));
                groups.push((obj, at, len));
            }
        }
        let data = self.read_many(groups.into_iter().map(Ok).collect()).await;
        if logical.len() == data.len() {
            return data;
        }
        let mut results = Vec::with_capacity(logical.len());
        for (value, parts) in data.into_iter().zip(logical.chunk_by(|a, b| a.0 == b.0)) {
            if parts.len() == 1 {
                results.push(value);
                continue;
            }
            match value {
                Err(error) => {
                    results.extend(vfsi_core::internal::errors::fanout(error, parts.len()).map(Err))
                }
                Ok(data) => results.extend(parts.iter().map(|&(_, off, len)| {
                    data.get(off..off + len)
                        .map(|p| p.to_vec())
                        .ok_or_else(|| ErrorKind::UnexpectedEof.into())
                })),
            }
        }
        results
    }

    pub async fn read_many(
        &self,
        jobs: Vec<IoResult<(Object, u64, usize)>>,
    ) -> Vec<IoResult<Vec<u8>>> {
        // Keep narrow batches up to 128 KiB per job on the caller's driver.
        // Medium reads need larger HTTP buffers to avoid extra round trips
        // under network delay, but worker dispatch dominates locally.
        // Keep bulk sockets on their own runtime so they also progress
        // when only the caller's driver is polling the small pool.
        static DATA: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
        // A reconnected Python session after fork cannot use the parent's
        // worker threads. Claim the PID before any OnceLock initialization
        // so a child also avoids waiting on an inherited initializer.
        static OWNER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let max_len = jobs.iter().flatten().map(|(_, _, n)| *n).max().unwrap_or(0);
        let bulk_threshold = if self.policy.concurrency <= 8 {
            128 << 10
        } else {
            64 << 10
        };
        let large = max_len > bulk_threshold;
        // A hot small batch needs neither async scheduling nor replica timers.
        if !large
            && jobs
                .iter()
                .flatten()
                .all(|(obj, _, _)| obj.cached.is_some())
        {
            return jobs
                .into_iter()
                .map(|job| {
                    let (obj, start, len) = job?;
                    self.cached_range(&obj, obj.cached.as_deref().unwrap(), start, len)
                })
                .collect();
        }
        // Allow a wider window for small responses. Divide the larger
        // transfer window between files and independent chunks.
        let width = self
            .policy
            .concurrency
            .min(if max_len <= 8192 { 64 } else { 32 });
        let use_workers = large && {
            use std::sync::atomic::Ordering::Relaxed;
            let pid = std::process::id();
            OWNER.load(Relaxed) == pid || OWNER.compare_exchange(0, pid, Relaxed, Relaxed).is_ok()
        };
        if use_workers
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
        let pool = if use_workers { DATA.get() } else { None };
        // Keep the transport busy even when an early request is slow.
        let mut results: Vec<_> = (0..jobs.len()).map(|_| None).collect();
        // When a large prefix would occupy every slot, interleave small
        // requests before dispatch without widening the shared transfer cap.
        let indexed = jobs.into_iter().enumerate();
        let scheduled = if large && indexed.len() > width {
            let mut indexed = indexed.collect::<Vec<_>>();
            let mut next = 0;
            for i in 0..indexed.len() {
                if indexed[i].1.as_ref().is_ok_and(|(_, _, len)| *len <= 8192) {
                    let target = next.min(i);
                    indexed.swap(target, i);
                    next = target + 2;
                }
            }
            futures_util::future::Either::Left(stream::iter(indexed))
        } else {
            futures_util::future::Either::Right(stream::iter(indexed))
        };
        let mut pending = scheduled
            .map(|(i, job)| async move {
                let result = match (pool, job) {
                    (_, Err(e)) => Err(e),
                    (Some(rt), Ok((obj, start, len))) if len > bulk_threshold => {
                        let remote = self.clone();
                        rt.spawn(async move {
                            remote
                                .read_with(&remote.bulk, &obj, start, len, parallel)
                                .await
                        })
                        .await
                        .unwrap_or_else(|e| Err(IoError::other(e)))
                    }
                    (_, Ok((obj, start, len))) if len > 64 << 10 => {
                        self.read_with(&self.medium, &obj, start, len, parallel)
                            .await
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

    // Use a single pinned source and one destination compare-and-swap. Never
    // share physical chunks between files: deleting either file frees them.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn upload_copy(
        &self,
        path: &str,
        ts: i64,
        inline: &[u8],
        source: &Object,
        start: u64,
        at: u64,
        length: u64,
        retained: usize,
    ) -> IoResult<Vec<Upload>> {
        const PART: u64 = 4 << 20;
        let limit = self.policy.max_bytes.min(16 << 20) as u64;
        // Keep each full window aligned to part boundaries when possible.
        let window = if limit >= PART {
            limit / PART * PART
        } else {
            limit
        };
        let count = length.div_ceil(window.min(PART))
            + (inline.len() as u64).div_ceil(PART)
            + retained as u64;
        if count > 4096 {
            return Err(ErrorKind::FileTooLarge.into());
        }
        let mut uploaded = self.upload_parts(path, inline, ts, 0).await?;
        let mut offset = 0;
        while offset < length {
            let n = (length - offset).min(window) as usize;
            let next = async {
                let bytes = self
                    .read_with(
                        &self.bulk,
                        source,
                        start + offset,
                        n,
                        self.policy.concurrency,
                    )
                    .await?;
                if bytes.len() != n {
                    return Err(ErrorKind::UnexpectedEof.into());
                }
                self.upload_parts(path, &bytes, ts, at + offset).await
            }
            .await;
            match next {
                Ok(parts) => uploaded.extend(parts),
                Err(error) => {
                    self.discard(uploaded.into_iter().map(|p| p.grant)).await;
                    return Err(error);
                }
            }
            offset += n as u64;
        }
        Ok(uploaded)
    }

    pub(super) async fn upload_parts(
        &self,
        path: &str,
        data: &[u8],
        ts: i64,
        at: u64,
    ) -> IoResult<Vec<Upload>> {
        const PART: usize = 4 << 20;
        const WIDTH: usize = 4;
        let mut uploaded = Vec::with_capacity(data.len().div_ceil(PART));
        // Finish a bounded group before submitting the next. This caps
        // in-flight request bodies at 16 MiB and keeps offsets deterministic.
        for group in data.chunks(WIDTH * PART) {
            let results = futures_util::future::join_all(
                group.chunks(PART).map(|part| self.upload(path, part, ts)),
            )
            .await;
            let mut failure = None;
            for result in results {
                match result {
                    Ok(mut part) => {
                        part.chunk.offset = (at + (uploaded.len() * PART) as u64) as i64;
                        uploaded.push(part);
                    }
                    Err(e) => {
                        failure.get_or_insert(e);
                    }
                }
            }
            if let Some(e) = failure {
                self.discard(uploaded.into_iter().map(|part| part.grant))
                    .await;
                return Err(e);
            }
        }
        Ok(uploaded)
    }

    // Only consume fresh grants before submission or on an explicit
    // filer refusal. Never clean up after an ambiguous CreateEntry.
    pub(super) async fn discard(&self, grants: impl IntoIterator<Item = Grant>) {
        let cleanup = stream::iter(grants).for_each_concurrent(4, |grant| async move {
            metrics::count(&self.metrics, |c| &c.discard_attempts);
            if let Ok(req) = grant
                .authorize(http::Request::delete(&grant.url))
                .and_then(|r| r.body(Full::default()).map_err(IoError::other))
                && self
                    .uploads
                    .request(req)
                    .await
                    .is_ok_and(|response| response.status().is_success())
            {
                metrics::count(&self.metrics, |c| &c.discard_confirmed);
            }
        });
        let _ = tokio::time::timeout(Duration::from_secs(5), cleanup).await;
    }

    async fn upload(&self, path: &str, bytes: &[u8], ts: i64) -> IoResult<Upload> {
        let (cipher_key, payload) = if self.cipher {
            manifest::encrypt(bytes)?
        } else {
            (Vec::new(), bytes.to_owned())
        };
        // Assign once on the writable filer. Bound only this grant request,
        // leaving successful sibling uploads available for cleanup.
        let a = filer_response_with_timeout(
            self.policy.metadata_timeout,
            self.filer.clone().assign_volume(pb::AssignVolumeRequest {
                path: path.into(),
                count: 1,
                require_no_ttl: true,
                expected_data_size: payload.len() as u64,
                ..Default::default()
            }),
        )
        .await?;
        if a.error_code != 0 || !a.error.is_empty() {
            return Err(refusal(a.error_code).map_or_else(
                || server_error(&a.error),
                |kind| IoError::new(kind, a.error.clone()),
            ));
        }
        let loc = a
            .location
            .filter(|loc| valid_endpoint(&loc.url))
            .ok_or(ErrorKind::InvalidData)?;
        let chunk = FileChunk {
            file_id: a.file_id,
            cipher_key,
            size: bytes.len() as u64,
            modified_ts_ns: ts,
            ..Default::default()
        };
        if matches!(self.small.transport, Transport::Secure(..)) {
            // Require both the per-file volume token and the filer's scoped
            // assignment proof before transmitting any data.
            tls::bearer(&a.auth)?;
            tls::bearer(&a.assign_auth)?;
        }
        let grant = Grant {
            url: volume_uri(&self.small, &loc.url, &fid(&chunk)?)?.to_string(),
            token: a.auth,
        };
        metrics::count(&self.metrics, |c| &c.upload_attempts);
        if let Err(e) = tokio::time::timeout(RPC_TIMEOUT, self.put_part(&grant, payload))
            .await
            .unwrap_or_else(|_| Err(ErrorKind::TimedOut.into()))
        {
            metrics::count(&self.metrics, |c| &c.upload_errors);
            self.discard([grant]).await;
            return Err(e);
        }
        if let Some(metrics) = &self.metrics {
            metrics
                .0
                .upload_bytes
                .fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(Upload {
            chunk,
            auth: a.assign_auth,
            grant,
        })
    }

    async fn put_part(&self, grant: &Grant, bytes: Vec<u8>) -> IoResult<()> {
        let size = bytes.len() as u64;
        let req = grant
            .authorize(http::Request::post(format!("{}?fsync=true", grant.url)))?
            .header("Content-Type", "application/octet-stream")
            .body(Full::new(Bytes::from(bytes)))
            .map_err(IoError::other)?;
        let resp = self.uploads.request(req).await.map_err(IoError::other)?;
        if matches!(resp.status().as_u16(), 401 | 403) {
            return Err(ErrorKind::PermissionDenied.into());
        }
        if !resp.status().is_success() {
            return Err(IoError::other("unexpected volume upload status"));
        }
        let reply = Limited::new(resp.into_body(), 65536)
            .collect()
            .await
            .map_err(|_| ErrorKind::InvalidData)?
            .to_bytes();
        check_upload(&reply, size)
    }
}

fn check_upload(reply: &[u8], size: u64) -> IoResult<()> {
    let result =
        serde_json::from_slice::<serde_json::Value>(reply).map_err(|_| ErrorKind::InvalidData)?;
    if result["size"].as_u64() != Some(size)
        || result.get("error").is_some_and(|e| e.as_str() != Some(""))
    {
        return Err(IoError::other("volume rejected upload"));
    }
    Ok(())
}

#[cfg(feature = "fuzzing")]
pub(super) fn fuzz_input(data: &[u8]) {
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = valid_endpoint(text);
        let _ = fid(&FileChunk {
            file_id: text.to_string(),
            ..Default::default()
        });
    }
    let parent = FileChunk {
        size: u64::MAX,
        ..Default::default()
    };
    let mut remaining = 256;
    if let Ok(chunks) = manifest::decode(data, &parent, &mut remaining) {
        for span in plan::reads(&chunks, 0..u64::MAX) {
            assert!(span.range.start < span.range.end);
            assert!(span.range.start >= span.chunk.offset as u64);
            assert!(span.range.end <= span.chunk.offset as u64 + span.chunk.size);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stalled_assignment_honors_the_metadata_deadline() {
        let result = crate::Driver::new().unwrap().run(async {
            tokio::time::timeout(
                Duration::from_secs(2),
                filer_response_with_timeout::<pb::AssignVolumeResponse>(
                    Duration::from_millis(10),
                    std::future::pending(),
                ),
            )
            .await
            .expect("assignment ignored the configured deadline")
        });
        assert_eq!(result.unwrap_err().kind(), ErrorKind::TimedOut);
    }

    #[test]
    fn require_positive_upload_receipt() {
        check_upload(br#"{"size":3}"#, 3).unwrap();
        check_upload(br#"{"size":3,"error":""}"#, 3).unwrap();
        for invalid in [
            r#"{"size":2}"#,
            r#"{"size":3,"error":true}"#,
            r#"{"size":3,"error":"rejected"}"#,
            r#"{}"#,
        ] {
            assert!(check_upload(invalid.as_bytes(), 3).is_err());
        }
    }

    #[test]
    #[ignore = "requires a live disposable filer"]
    fn live_discard_only_unpublished_uploads() -> IoResult<()> {
        let address = std::env::var("VFSI_SEAWEEDFS").unwrap();
        let driver = Driver::new()?;
        let remote = driver.run(Remote::connect(
            address,
            false,
            vec![],
            ReadPolicy::default(),
            None,
            None,
        ))?;
        driver.run(async {
            let upload = remote.upload("/vfsi-unpublished", b"pending", 1).await?;
            let url = upload.grant.url.clone();
            let get = || {
                remote
                    .small
                    .request(http::Request::get(&url).body(Full::default()).unwrap())
            };
            let before = get().await.map_err(IoError::other)?.status();
            remote.discard([upload.grant]).await;
            assert!(before.is_success());
            assert_eq!(
                get().await.map_err(IoError::other)?.status(),
                http::StatusCode::NOT_FOUND
            );
            Ok(())
        })
    }
    #[test]
    #[ignore = "requires a live disposable filer"]
    fn live_stale_routes_refresh_only_for_original_entry() -> IoResult<()> {
        let address = std::env::var("VFSI_SEAWEEDFS").unwrap();
        let admin = SeaweedFs::connect(address.clone())?;
        let dir = format!("/vfsi-route-refresh-{}", std::process::id());
        admin.mkdir(&dir)?;
        let path = format!("{dir}/file");
        admin.write(&path, b"old")?;
        let driver = Driver::new()?;
        let mut remote = driver.run(Remote::connect(
            address,
            true,
            vec![],
            ReadPolicy::default(),
            None,
            None,
        ))?;
        let mut pinned = driver.run(remote.object(&path))?;
        assert!(!pinned.entry.chunks.is_empty());
        pinned.routes = Default::default();
        remote.policy.max_refreshes = 0;
        assert_eq!(
            driver.run(remote.read(&pinned, 0, 3)).unwrap_err().kind(),
            ErrorKind::StaleNetworkFileHandle
        );
        remote.policy.max_refreshes = 1;
        remote.policy.timeout = Duration::from_millis(10);
        remote.policy.backoff = Duration::from_secs(1);
        assert_eq!(
            driver.run(remote.read(&pinned, 0, 3)).unwrap_err().kind(),
            ErrorKind::TimedOut
        );
        remote.policy = ReadPolicy::default();
        remote.policy.max_bytes = 2;
        assert_eq!(
            driver.run(remote.read(&pinned, 0, 3)).unwrap_err().kind(),
            ErrorKind::FileTooLarge
        );
        assert_eq!(driver.run(remote.read(&pinned, 1, 3))?, b"ld");
        remote.policy = ReadPolicy::default();
        assert_eq!(driver.run(remote.read(&pinned, 0, 3))?, b"old");
        admin.write(&path, b"new")?;
        assert_eq!(
            driver.run(remote.read(&pinned, 0, 3)).unwrap_err().kind(),
            ErrorKind::StaleNetworkFileHandle
        );
        admin.remove_tree(&dir)?;
        assert_eq!(
            driver.run(remote.read(&pinned, 0, 3)).unwrap_err().kind(),
            ErrorKind::StaleNetworkFileHandle
        );
        Ok(())
    }
    #[test]
    fn logical_truncate_requires_a_complete_range_response() {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let server = std::thread::spawn(move || {
            for (range, response) in [
                (false, "200 OK\r\nContent-Length: 100\r\n\r\nbadtail"),
                (
                    true,
                    "206 Partial Content\r\nContent-Range: bytes 0-2/100\r\nContent-Length: 3\r\n\r\nyes",
                ),
            ] {
                let (mut socket, _) = listener.accept().unwrap();
                let headers = BufReader::new(&socket)
                    .lines()
                    .map(Result::unwrap)
                    .take_while(|line| !line.is_empty())
                    .collect::<Vec<_>>();
                assert_eq!(
                    range,
                    headers
                        .iter()
                        .any(|h| h.eq_ignore_ascii_case("range: bytes=0-2"))
                );
                write!(socket, "HTTP/1.1 {response}").unwrap();
            }
        });
        let driver = Driver::new().unwrap();
        let mut buf = [0; 3];
        driver
            .run(Remote::fetch(
                &volumes(8192),
                &addr,
                "1,0100000000",
                None,
                0,
                &FileChunk {
                    size: 3,
                    ..Default::default()
                },
                &mut buf,
            ))
            .unwrap();
        assert_eq!(&buf, b"yes");
        server.join().unwrap();
    }

    #[test]
    fn refresh_only_replaces_routes_for_the_pinned_entry() {
        let obj = Object {
            entry: Arc::new(Entry {
                chunks: vec![FileChunk {
                    file_id: "42,0100000000".into(),
                    size: 8,
                    ..Default::default()
                }],
                ..Default::default()
            }),
            routes: Default::default(),
            refresh_path: Some("/file".into()),
            cached: None,
        };
        let mut fresh = obj.clone();
        let mut routes = Routes::default();
        routes.tokens.insert("42,0100000000".into(), "new".into());
        fresh.routes = Arc::new(routes);
        let next = pin_refresh(&obj.entry, Ok(fresh.clone())).unwrap();
        assert_eq!(next.routes.token("42,0100000000").unwrap(), "new");
        Arc::make_mut(&mut fresh.entry).chunks[0].file_id = "42,0100000001".into();
        for result in [Ok(fresh), Err(ErrorKind::NotFound.into())] {
            assert_eq!(
                pin_refresh(&obj.entry, result).err().unwrap().kind(),
                ErrorKind::StaleNetworkFileHandle
            );
        }
        assert!(refreshable(ErrorKind::PermissionDenied));
        assert!(!refreshable(ErrorKind::InvalidData));
        assert!(!refreshable(ErrorKind::NotFound));
    }

    #[test]
    fn group_errors_preserve_root_and_duplicate_positions() {
        let paths = ["/a".to_owned(), "/".to_owned(), "/a".to_owned()];
        for (source, kind) in [
            (ErrorKind::NotFound, ErrorKind::Other),
            (ErrorKind::TimedOut, ErrorKind::TimedOut),
        ] {
            let rows = failed_group(&paths, batch_error(source.into()));
            assert_eq!(rows.len(), 3);
            assert!(rows[1].as_ref().unwrap().entry.is_directory);
            for i in [0, 2] {
                assert_eq!(rows[i].as_ref().err().unwrap().kind(), kind);
            }
        }
    }

    #[test]
    fn missing_volume_in_native_batch_reply_is_stale() {
        let item = pb::LookupDirectoryEntryResult {
            found: true,
            entry: Some(Entry {
                chunks: vec![FileChunk {
                    file_id: "1,0100000000".into(),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            error: "volume 1 has no locations: master unavailable".into(),
            ..Default::default()
        };
        let mut routes = Routes::default();
        routes.locations.insert("1".into(), Default::default());
        let err = lookup_error(item.clone(), &routes);
        assert_eq!(err.kind(), ErrorKind::StaleNetworkFileHandle);
        assert_eq!(err.to_string(), item.error);
        assert_eq!(
            lookup_error(
                pb::LookupDirectoryEntryResult {
                    error: "unrelated".into(),
                    ..item
                },
                &routes
            )
            .kind(),
            ErrorKind::Other
        );
    }

    #[test]
    fn replica_failures_never_return_partial_or_encoded_data() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = listener.local_addr().unwrap().to_string();
        let server = std::thread::spawn(move || {
            for response in [
                "403 Forbidden\r\nContent-Length: 0\r\n\r\n",
                "206 Partial Content\r\nContent-Range: bytes 1-3/+5\r\nContent-Length: 3\r\n\r\nbad",
                "206 Partial Content\r\nContent-Range: bytes 1-3/5\r\nContent-Range: bytes 0-2/5\r\nContent-Length: 3\r\n\r\nbad",
                "206 Partial Content\r\nContent-Range: bytes 0-2/5\r\nContent-Length: 3\r\n\r\nbad",
                "206 Partial Content\r\nContent-Range: bytes 1-3/5\r\nContent-Encoding: gzip\r\nContent-Length: 3\r\n\r\nbad",
                "206 Partial Content\r\nContent-Range: bytes 1-3/5\r\nContent-Length: 3\r\n\r\nxx",
                "206 Partial Content\r\nContent-Range: bytes 1-3/5\r\nContent-Length: 3\r\n\r\nyes",
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                let headers = BufReader::new(&stream)
                    .lines()
                    .map(Result::unwrap)
                    .take_while(|l| !l.is_empty())
                    .collect::<Vec<_>>();
                assert!(
                    headers
                        .iter()
                        .any(|h| h.eq_ignore_ascii_case("range: bytes=1-3"))
                );
                let (status, headers) = response.split_once("\r\n").unwrap();
                write!(
                    stream,
                    "HTTP/1.1 {status}\r\nConnection: close\r\n{headers}"
                )
                .unwrap();
            }
        });
        let driver = Driver::new().unwrap();
        let client = volumes(8192);
        let mut routes = Routes::default();
        let chunk = FileChunk {
            file_id: "1,0100000000".into(),
            size: 5,
            ..Default::default()
        };
        let mut data = [0; 3];
        let read = |routes: &Routes, dst: &mut [u8]| {
            driver.run(Remote::read_chunk(
                &client,
                routes,
                &chunk,
                1,
                dst,
                &Transfer::new(Instant::now() + RPC_TIMEOUT),
            ))
        };
        assert_eq!(
            read(&routes, &mut data).unwrap_err().kind(),
            ErrorKind::StaleNetworkFileHandle
        );
        routes.locations.insert("1".into(), Default::default());
        assert_eq!(
            read(&routes, &mut data).unwrap_err().kind(),
            ErrorKind::StaleNetworkFileHandle
        );
        let loc = pb::Location {
            url,
            ..Default::default()
        };
        routes.locations.insert(
            "1".into(),
            pb::Locations {
                locations: vec![loc.clone()],
            },
        );
        for kind in [
            ErrorKind::PermissionDenied,
            ErrorKind::InvalidData,
            ErrorKind::InvalidData,
            ErrorKind::InvalidData,
            ErrorKind::InvalidData,
        ] {
            assert_eq!(read(&routes, &mut data).unwrap_err().kind(), kind);
        }
        routes.locations.get_mut("1").unwrap().locations.push(loc);
        read(&routes, &mut data).unwrap();
        assert_eq!(&data, b"yes");
        server.join().unwrap();
    }

    #[test]
    fn inline_holes_are_zero_filled_until_eof() {
        let obj = Object {
            refresh_path: None,
            entry: Arc::new(Entry {
                attributes: Some(FuseAttributes {
                    file_size: 10,
                    ..Default::default()
                }),
                content: b"abc".to_vec(),
                ..Default::default()
            }),
            cached: None,
            routes: Default::default(),
        };
        let driver = Driver::new().unwrap();
        let client = volumes(8192);
        for (start, len, expected) in [(1, 4, &b"bc\0\0"[..]), (7, 10, b"\0\0\0"), (10, 1, b"")] {
            assert_eq!(
                driver
                    .run(Remote::read_from(
                        &client,
                        &obj,
                        start,
                        len,
                        1,
                        &Transfer::new(Instant::now() + RPC_TIMEOUT)
                    ))
                    .unwrap(),
                expected
            );
        }
    }

    #[test]
    fn unsupported_inline_layouts_are_never_served_as_plaintext() {
        let mut entry = Entry {
            attributes: Some(Default::default()),
            content: vec![1],
            ..Default::default()
        };
        for key in ["X-Amz-Server-Side-Encryption", "x-seaweedfs-sse-s3-key"] {
            entry.extended.insert(key.into(), vec![1]);
            assert_eq!(
                check_file(&entry).unwrap_err().kind(),
                ErrorKind::Unsupported
            );
            entry.extended.clear();
        }
        entry.chunks.push(FileChunk::default());
        assert_eq!(
            check_file(&entry).unwrap_err().kind(),
            ErrorKind::Unsupported
        );
    }
    #[test]
    fn invalid_extents_cannot_appear_as_eof() {
        for (offset, size) in [(-1, 1), (1, u64::MAX)] {
            let entry = Entry {
                attributes: Some(Default::default()),
                chunks: vec![FileChunk {
                    offset,
                    size,
                    ..Default::default()
                }],
                ..Default::default()
            };
            assert_eq!(
                check_file(&entry).unwrap_err().kind(),
                ErrorKind::InvalidData
            );
        }
    }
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
        let listed = listing_entry(e.clone());
        assert!(listed.chunks.is_empty());
        assert_eq!(size(&listed), 4099);
        e.attributes.as_mut().unwrap().file_size = 8192;
        assert_eq!(size(&e), 8192);
        assert_eq!(size(&listing_entry(e)), 8192);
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
