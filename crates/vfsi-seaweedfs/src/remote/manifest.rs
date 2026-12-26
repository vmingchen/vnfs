//! Expand only intersecting manifests. The outer chunk size describes
//! file coverage, never the serialized protobuf length.
use super::*;
use prost::Message;
use std::{collections::BTreeSet, io::Read, ops::Range};

const MAX_BYTES: usize = 1 << 20;
const MAX_CHUNKS: usize = 65536;

pub(super) fn decode(
    bytes: &[u8],
    parent: &FileChunk,
    remaining: &mut usize,
) -> IoResult<Vec<FileChunk>> {
    let mut input = bytes;
    let mut message = pb::FileChunkManifest::default();
    // Count entries before growing the vector. Tiny or empty protobuf
    // submessages can otherwise expand far beyond the payload limit.
    while !input.is_empty() {
        let (tag, wire) =
            prost::encoding::decode_key(&mut input).map_err(|_| ErrorKind::InvalidData)?;
        if tag == 1 {
            *remaining = remaining.checked_sub(1).ok_or(ErrorKind::InvalidData)?;
        }
        message
            .merge_field(tag, wire, &mut input, Default::default())
            .map_err(|_| ErrorKind::InvalidData)?;
    }
    let end = parent.offset as u64 + parent.size;
    for c in &mut message.chunks {
        check_chunk(c)?;
        if c.offset < parent.offset || c.size == 0 {
            return Err(ErrorKind::InvalidData.into());
        }
        c.size = c.size.min(end.saturating_sub(c.offset as u64));
    }
    message.chunks.retain(|c| c.size != 0);
    if message.chunks.is_empty() {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(message.chunks)
}

fn check_ancestors(children: &[FileChunk], id: &str, ancestors: &[String]) -> IoResult<()> {
    for child in children {
        let fid = fid(child)?;
        if fid == id || ancestors.contains(&fid) {
            return Err(ErrorKind::InvalidData.into());
        }
    }
    Ok(())
}

fn checked_children(
    data: &[u8],
    parent: &FileChunk,
    id: &str,
    ancestors: &[String],
    remaining: &mut usize,
    slot: Option<&cache::Slot<'_>>,
) -> IoResult<Vec<FileChunk>> {
    let before = *remaining;
    let children = decode(data, parent, remaining)?;
    check_ancestors(&children, id, ancestors)?;
    if let Some(slot) = slot {
        slot.store_manifest(&children, data.len(), before - *remaining);
    }
    Ok(children)
}

// Authenticate the complete needle before exposing even a one-byte range.
// SeaweedFS util.Encrypt prepends a 12-byte nonce and appends the GCM tag.
// Native SeaweedFS format from weed/util/cipher.go. The key goes only to
// the authenticated filer. The volume receives nonce || ciphertext || tag.
pub(super) fn encrypt(plain: &[u8]) -> IoResult<(Vec<u8>, Vec<u8>)> {
    use aws_lc_rs::{
        aead::{AES_256_GCM, Aad, RandomizedNonceKey},
        rand::{SecureRandom, SystemRandom},
    };
    let mut key = vec![0; 32];
    let mut wire = Vec::with_capacity(12 + plain.len() + AES_256_GCM.tag_len());
    wire.extend_from_slice(&[0; 12]);
    wire.extend_from_slice(plain);
    let failure = |_| IoError::other("could not encrypt SeaweedFS chunk");
    SystemRandom::new().fill(&mut key).map_err(failure)?;
    let (nonce, tag) = RandomizedNonceKey::new(&AES_256_GCM, &key)
        .map_err(failure)?
        .seal_in_place_separate_tag(Aad::empty(), &mut wire[12..])
        .map_err(failure)?;
    wire[..12].copy_from_slice(nonce.as_ref());
    wire.extend_from_slice(tag.as_ref());
    Ok((key, wire))
}

fn decrypt(data: &mut Vec<u8>, key: &[u8]) -> IoResult<()> {
    use aws_lc_rs::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
    let nonce = Nonce::try_assume_unique_for_key(data.get(..12).ok_or(ErrorKind::InvalidData)?)
        .map_err(|_| ErrorKind::InvalidData)?;
    let key =
        LessSafeKey::new(UnboundKey::new(&AES_256_GCM, key).map_err(|_| ErrorKind::InvalidData)?);
    let len = key
        .open_within(nonce, Aad::empty(), data, 12..)
        .map_err(|_| ErrorKind::InvalidData)?
        .len();
    data.truncate(len);
    Ok(())
}

// Keep the reservation until the last use of the authenticated payload.
type Payload = (Vec<u8>, Option<tokio::sync::SemaphorePermit<'static>>);

// Both manifests and encrypted data require the entire stored object.
pub(super) async fn fetch(
    client: &Volumes,
    addr: &str,
    id: &str,
    token: Option<&String>,
    chunk: &FileChunk,
) -> IoResult<Payload> {
    if !chunk.cipher_key.is_empty() && !matches!(client.transport, Transport::Secure(..)) {
        return Err(ErrorKind::Unsupported.into());
    }
    let req = volume_request(
        client,
        addr,
        id,
        token,
        chunk.is_compressed && chunk.cipher_key.is_empty(),
    )?;
    let response = client.request(req.body(Full::default()).map_err(IoError::other)?);
    collect(
        async {
            response
                .await
                .map_err(|e| IoError::new(ErrorKind::ConnectionAborted, e))
        },
        chunk,
    )
    .await
}

async fn collect<B>(
    response: impl Future<Output = IoResult<http::Response<B>>>,
    chunk: &FileChunk,
) -> IoResult<Payload>
where
    B: BodyExt<Data = Bytes> + Unpin,
    B::Error: std::error::Error + Send + Sync + 'static,
{
    let encrypted = !chunk.cipher_key.is_empty();
    let limit = if chunk.is_chunk_manifest {
        MAX_BYTES
    } else {
        MAX_READ
    };
    let compressed = chunk.is_compressed && !encrypted;
    let resp = response.await?;
    check_response(&resp, compressed, false)?;
    // A close-delimited prefix can be a valid protobuf with missing children.
    let expected = resp
        .headers()
        .get("Content-Length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0 && n <= limit + if encrypted { 28 } else { 0 })
        .ok_or(ErrorKind::InvalidData)?;
    // Don't hold scratch memory while waiting for DNS, TLS or response headers.
    // Reserve by size so a small delayed body only holds a small share.
    const UNIT: usize = 64 << 10;
    static SLOTS: tokio::sync::Semaphore =
        tokio::sync::Semaphore::const_new(2 * (MAX_READ + 28).div_ceil(UNIT));
    let permit = if encrypted {
        Some(
            SLOTS
                .acquire_many(expected.div_ceil(UNIT) as u32)
                .await
                .map_err(|_| ErrorKind::Interrupted)?,
        )
    } else {
        None
    };
    let mut data = Vec::with_capacity(expected);
    let mut body = resp.into_body();
    while let Some(frame) = body.frame().await {
        let Ok(bytes) = frame
            .map_err(|e| IoError::new(ErrorKind::ConnectionAborted, e))?
            .into_data()
        else {
            continue;
        };
        if bytes.len() > expected - data.len() {
            return Err(ErrorKind::InvalidData.into());
        }
        data.extend_from_slice(&bytes);
    }
    if data.len() != expected {
        return Err(ErrorKind::InvalidData.into());
    }
    if encrypted {
        decrypt(&mut data, &chunk.cipher_key)?;
    }
    if !chunk.is_compressed || !chunk.is_chunk_manifest {
        return Ok((data, permit));
    }
    let mut decoded = Vec::new();
    flate2::read::MultiGzDecoder::new(&data[..])
        .take(limit as u64 + 1)
        .read_to_end(&mut decoded)?;
    if decoded.len() > limit {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok((decoded, permit))
}

impl Remote {
    async fn resolve_volumes<'a>(
        &self,
        routes: &mut Routes,
        chunks: impl IntoIterator<Item = &'a FileChunk>,
        deadline: Instant,
    ) -> IoResult<()> {
        let mut missing = BTreeSet::new();
        for chunk in chunks {
            let id = fid(chunk)?;
            let volume = id.split_once(',').unwrap().0;
            if routes.locations_for(volume).is_none() {
                missing.insert(volume.to_owned());
            }
        }
        if !missing.is_empty() {
            let request = pb::LookupVolumeRequest {
                volume_ids: missing.into_iter().collect(),
            };
            let reply = self
                .with_filer_until(deadline, |mut peer| {
                    let request = request.clone();
                    async move { filer_response(peer.lookup_volume(request)).await }
                })
                .await
                .map_err(|e| {
                    if e.kind() == ErrorKind::NotFound {
                        IoError::from(ErrorKind::StaleNetworkFileHandle)
                    } else {
                        e
                    }
                })?;
            routes.locations.extend(reply.locations_map);
        }
        Ok(())
    }

    pub(super) async fn expand(
        &self,
        client: &Volumes,
        obj: &Object,
        window: Range<u64>,
        transfer: &Transfer,
    ) -> IoResult<Object> {
        let deadline = transfer.deadline.min(Instant::now() + RPC_TIMEOUT);
        tokio::time::timeout_at(deadline, async {
            let mut remaining = MAX_CHUNKS
                .checked_sub(obj.entry.chunks.len())
                .ok_or(ErrorKind::InvalidData)?;
            let mut routes = Routes {
                parent: Some(obj.routes.clone()),
                ..Default::default()
            };
            let mut flat = Vec::new();
            let mut stack: Vec<_> = obj
                .entry
                .chunks
                .iter()
                .rev()
                .cloned()
                .map(|c| (c, 0))
                .collect();
            let mut ancestors = Vec::new();
            let mut budget = 8 * MAX_BYTES;
            let mut count = 0;
            while let Some((chunk, depth)) = stack.pop() {
                let offset = chunk.offset as u64;
                if offset >= window.end || offset + chunk.size <= window.start {
                    continue;
                }
                if !chunk.is_chunk_manifest {
                    flat.push(chunk);
                    continue;
                }
                ancestors.truncate(depth);
                let id = fid(&chunk)?;
                count += 1;
                if depth >= 16 || count > 256 || ancestors.contains(&id) {
                    return Err(ErrorKind::InvalidData.into());
                }
                let slot = if let Some(cache) = &self.cache {
                    cache.acquire(&id, &chunk, offset, 0).await
                } else {
                    None
                };
                if let Some(slot) = &slot
                    && let Some(children) = slot.manifest(&mut budget, &mut remaining)?
                {
                    check_ancestors(&children, &id, &ancestors)?;
                    metrics::count(&self.metrics, |c| &c.manifest_hits);
                    ancestors.push(id);
                    stack.extend(
                        children
                            .iter()
                            .rev()
                            .cloned()
                            .map(|child| (child, depth + 1)),
                    );
                    continue;
                }
                self.resolve_volumes(&mut routes, std::slice::from_ref(&chunk), deadline)
                    .await?;
                let volume = id.split_once(',').unwrap().0;
                let locations = routes
                    .locations_for(volume)
                    .ok_or(ErrorKind::StaleNetworkFileHandle)?;
                let mut result = Err(ErrorKind::StaleNetworkFileHandle.into());
                for (i, loc) in transfer.replicas(locations).iter().enumerate() {
                    if i > 0 {
                        metrics::count(&client.metrics, |c| &c.volume_retries);
                    }
                    result = transfer
                        .attempt(
                            &loc.url,
                            deadline,
                            locations.locations.len() - i,
                            fetch(client, &loc.url, &id, routes.token(&id), &chunk),
                        )
                        .await
                        .and_then(|(data, _permit)| {
                            budget = budget
                                .checked_sub(data.len())
                                .ok_or(ErrorKind::InvalidData)?;
                            checked_children(
                                &data,
                                &chunk,
                                &id,
                                &ancestors,
                                &mut remaining,
                                slot.as_ref(),
                            )
                        });
                    if result.is_ok() {
                        break;
                    }
                }
                ancestors.push(id);
                stack.extend(result?.into_iter().rev().map(|child| (child, depth + 1)));
            }
            if disjoint(&flat) {
                self.resolve_volumes(&mut routes, &flat, deadline).await?;
            } else {
                let spans = plan::reads(&flat, window);
                self.resolve_volumes(&mut routes, spans.iter().map(|s| s.chunk), deadline)
                    .await?;
            }
            let mut attrs = obj.entry.attributes.clone().ok_or(ErrorKind::InvalidData)?;
            attrs.file_size = size(&obj.entry);
            Ok(Object {
                refresh_path: None,
                entry: Arc::new(Entry {
                    attributes: Some(attrs),
                    chunks: flat,
                    ..Default::default()
                }),
                cached: None,
                routes: Arc::new(routes),
            })
        })
        .await
        .map_err(|_| ErrorKind::TimedOut)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fresh_upload_keys() {
        let plain = b"fixture";
        let (key, mut wire) = encrypt(plain).unwrap();
        let (other, second) = encrypt(plain).unwrap();
        assert_ne!(wire, second);
        assert!(key != other);
        assert_eq!(wire.len(), plain.len() + 28);
        decrypt(&mut wire, &key).unwrap();
        assert_eq!(wire, plain);
    }
    #[test]
    fn authenticate_before_decoding() {
        use aws_lc_rs::aead::{AES_256_GCM, Aad, RandomizedNonceKey};
        let key = [7; 32];
        let mut data = b"valid data".to_vec();
        let nonce = RandomizedNonceKey::new(&AES_256_GCM, &key)
            .unwrap()
            .seal_in_place_append_tag(Aad::empty(), &mut data)
            .unwrap();
        let mut wire = [nonce.as_ref(), data.as_slice()].concat();
        for n in 0..wire.len() {
            assert!(decrypt(&mut wire[..n].to_vec(), &key).is_err());
        }
        assert!(decrypt(&mut wire.clone(), &[8; 32]).is_err());
        let mut changed = wire.clone();
        changed[12] ^= 1;
        assert!(decrypt(&mut changed, &key).is_err());
        decrypt(&mut wire, &key).unwrap();
        assert_eq!(wire, b"valid data");
    }

    #[test]
    fn stalled_headers_leave_scratch_available() {
        use aws_lc_rs::aead::{AES_256_GCM, Aad, RandomizedNonceKey};
        use http_body_util::Full;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let chunk = FileChunk {
                cipher_key: vec![5; 32],
                ..Default::default()
            };
            let stall = || {
                collect(
                    std::future::pending::<IoResult<http::Response<Full<Bytes>>>>(),
                    &chunk,
                )
            };
            let mut first = std::pin::pin!(stall());
            let mut second = std::pin::pin!(stall());
            assert!(futures_util::poll!(&mut first).is_pending());
            assert!(futures_util::poll!(&mut second).is_pending());
            let mut bytes = b"hello".to_vec();
            let nonce = RandomizedNonceKey::new(&AES_256_GCM, &chunk.cipher_key)
                .unwrap()
                .seal_in_place_append_tag(Aad::empty(), &mut bytes)
                .unwrap();
            let data = [nonce.as_ref(), bytes.as_slice()].concat();
            let resp = http::Response::builder()
                .header("Content-Length", data.len())
                .body(Full::new(Bytes::from(data)))
                .unwrap();
            let result =
                tokio::time::timeout(Duration::from_secs(1), collect(async { Ok(resp) }, &chunk))
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(result.0, b"hello");
        });
    }
    #[test]
    fn reject_close_delimited_manifest_prefix() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let thread = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut buf = [0; 1024];
            assert!(conn.read(&mut buf).unwrap() > 0);
            conn.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n\x0a\x02\x18\x01")
                .unwrap();
        });
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = rt.block_on(fetch(
            &volumes(8192),
            &addr,
            "1,0100000000",
            None,
            &FileChunk {
                is_chunk_manifest: true,
                ..Default::default()
            },
        ));
        thread.join().unwrap();
        assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidData);
    }

    #[test]
    fn reject_invalid_replicas_before_caching_children() {
        let cache = Cache::new(4096, Duration::from_secs(1));
        let parent = FileChunk {
            size: 3,
            is_chunk_manifest: true,
            ..Default::default()
        };
        let pack = |id: &str| {
            pb::FileChunkManifest {
                chunks: vec![FileChunk {
                    size: 3,
                    file_id: id.into(),
                    ..Default::default()
                }],
            }
            .encode_to_vec()
        };
        let id = "1,0100000000";
        let ancestors = vec!["2,0100000000".to_owned()];
        Driver::new()
            .unwrap()
            .run(async {
                for bad in ["bad", id, &ancestors[0]] {
                    let slot = cache.acquire(id, &parent, 0, 0).await.unwrap();
                    assert!(
                        checked_children(&pack(bad), &parent, id, &ancestors, &mut 5, Some(&slot))
                            .is_err()
                    );
                    assert!(slot.manifest(&mut 1024, &mut 5)?.is_none());
                }
                let slot = cache.acquire(id, &parent, 0, 0).await.unwrap();
                let nested = vec!["3,0100000000".to_owned()];
                assert!(
                    checked_children(
                        &pack("3,0100000000"),
                        &parent,
                        id,
                        &nested,
                        &mut 5,
                        Some(&slot)
                    )
                    .is_err()
                );
                let good = checked_children(
                    &pack("3,0100000000"),
                    &parent,
                    id,
                    &ancestors,
                    &mut 5,
                    Some(&slot),
                )?;
                let hit = slot.manifest(&mut 1024, &mut 5)?.unwrap();
                assert_eq!(hit.as_ref(), good);
                check_ancestors(&hit, id, &[])?;
                assert!(check_ancestors(&hit, id, &nested).is_err());
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn manifest_limits_and_truncation() {
        let parent = FileChunk {
            offset: 10,
            size: 7,
            is_chunk_manifest: true,
            ..Default::default()
        };
        let pack = |chunks| pb::FileChunkManifest { chunks }.encode_to_vec();
        let mut c = FileChunk {
            offset: 12,
            size: 10,
            ..Default::default()
        };
        let mut n = 2;
        let bytes = pack(vec![
            c.clone(),
            FileChunk {
                offset: 17,
                size: 5,
                ..Default::default()
            },
        ]);
        let children = decode(&bytes, &parent, &mut n).unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].size, 5);
        assert!(decode(&bytes, &parent, &mut n).is_err());
        let mut n = 8;
        assert!(decode(&[], &parent, &mut n).is_err());
        assert!(decode(&[10, 2, 0], &parent, &mut n).is_err());
        c.offset = 17;
        assert!(decode(&pack(vec![c.clone()]), &parent, &mut n).is_err());
        c.offset = 9;
        assert!(decode(&pack(vec![c.clone()]), &parent, &mut n).is_err());
        c.offset = 10;
        c.cipher_key = vec![1];
        assert_eq!(
            decode(&pack(vec![c]), &parent, &mut n).unwrap_err().kind(),
            ErrorKind::Unsupported
        );
    }
}
