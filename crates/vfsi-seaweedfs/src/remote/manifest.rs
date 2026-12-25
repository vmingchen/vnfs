//! Expand only intersecting manifests. The outer chunk size describes
//! file coverage, never the serialized protobuf length.
use super::*;
use prost::Message;
use std::{collections::BTreeSet, io::Read, ops::Range};

const MAX_BYTES: usize = 1 << 20;
const MAX_CHUNKS: usize = 65536;

fn decode(bytes: &[u8], parent: &FileChunk, remaining: &mut usize) -> IoResult<Vec<FileChunk>> {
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

async fn fetch(
    client: &Volumes,
    addr: &str,
    id: &str,
    token: Option<&String>,
    compressed: bool,
) -> IoResult<Vec<u8>> {
    let req = volume_request(client, addr, id, token, compressed)?;
    let resp = client
        .request(req.body(Empty::new()).map_err(IoError::other)?)
        .await
        .map_err(|e| IoError::new(ErrorKind::ConnectionAborted, e))?;
    check_response(&resp, compressed, false)?;
    // A close-delimited prefix can be a valid protobuf with missing children.
    let expected = resp
        .headers()
        .get("Content-Length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0 && n <= MAX_BYTES)
        .ok_or(ErrorKind::InvalidData)?;
    let data = http_body_util::Limited::new(resp.into_body(), MAX_BYTES)
        .collect()
        .await
        .map_err(|e| {
            if e.is::<http_body_util::LengthLimitError>() {
                IoError::from(ErrorKind::InvalidData)
            } else {
                IoError::new(ErrorKind::ConnectionAborted, e)
            }
        })?
        .to_bytes();
    if data.len() != expected {
        return Err(ErrorKind::InvalidData.into());
    }
    if !compressed {
        return Ok(data.to_vec());
    }
    let mut decoded = Vec::new();
    flate2::read::MultiGzDecoder::new(&data[..])
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut decoded)?;
    if decoded.len() > MAX_BYTES {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(decoded)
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
                self.resolve_volumes(&mut routes, std::slice::from_ref(&chunk), deadline)
                    .await?;
                let volume = id.split_once(',').unwrap().0;
                let locations = routes
                    .locations_for(volume)
                    .ok_or(ErrorKind::StaleNetworkFileHandle)?;
                let mut result = Err(ErrorKind::StaleNetworkFileHandle.into());
                for (i, loc) in transfer.replicas(locations).iter().enumerate() {
                    result = transfer
                        .attempt(
                            &loc.url,
                            deadline,
                            locations.locations.len() - i,
                            fetch(
                                client,
                                &loc.url,
                                &id,
                                routes.token(&id),
                                chunk.is_compressed,
                            ),
                        )
                        .await
                        .and_then(|data| {
                            budget = budget
                                .checked_sub(data.len())
                                .ok_or(ErrorKind::InvalidData)?;
                            decode(&data, &chunk, &mut remaining)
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
                entry: Entry {
                    attributes: Some(attrs),
                    chunks: flat,
                    ..Default::default()
                },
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
        let result = rt.block_on(fetch(&volumes(8192), &addr, "1,0100000000", None, false));
        thread.join().unwrap();
        assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidData);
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
