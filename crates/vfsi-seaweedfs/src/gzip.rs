//! Decode one compressed SeaweedFS needle without allocating its full output.
use super::{ErrorKind, IoError, IoResult, remote::MAX_READ};
use flate2::write::MultiGzDecoder;
use http_body_util::BodyExt;
use std::io::Write;
use tonic::codegen::Bytes;

struct Window<'a> {
    dst: &'a mut [u8],
    start: usize,
    decoded: usize,
}

impl Write for Window<'_> {
    fn write(&mut self, data: &[u8]) -> IoResult<usize> {
        if data.len() > MAX_READ - self.decoded {
            return Err(ErrorKind::InvalidData.into());
        }
        let end = self.decoded + data.len();
        let lo = self.decoded.max(self.start);
        let hi = end.min(self.start + self.dst.len());
        if lo < hi {
            self.dst[lo - self.start..hi - self.start]
                .copy_from_slice(&data[lo - self.decoded..hi - self.decoded]);
        }
        self.decoded = end;
        Ok(data.len())
    }
    fn flush(&mut self) -> IoResult<()> {
        Ok(())
    }
}

pub(super) async fn read(
    mut body: impl BodyExt<Data = Bytes, Error = impl std::error::Error + Send + Sync + 'static> + Unpin,
    offset: u64,
    logical: u64,
    dst: &mut [u8],
) -> IoResult<()> {
    if logical > MAX_READ as u64 || offset > logical || dst.len() as u64 > logical - offset {
        return Err(ErrorKind::InvalidData.into());
    }
    let mut decoder = MultiGzDecoder::new(Window {
        dst,
        start: offset as usize,
        decoded: 0,
    });
    let mut remaining = MAX_READ;
    let mut last_yield = 0;
    let mut encoded_since_yield = 0;
    while let Some(frame) = body.frame().await {
        let Ok(data) = frame
            .map_err(|e| IoError::new(ErrorKind::ConnectionAborted, e))?
            .into_data()
        else {
            continue;
        };
        remaining = remaining
            .checked_sub(data.len())
            .ok_or(ErrorKind::InvalidData)?;
        // A full authenticated needle may arrive in one frame. Allow the
        // runtime to check deadlines even for highly compressed ranges.
        for slice in data.chunks(4096) {
            decoder
                .write_all(slice)
                .map_err(|_| ErrorKind::InvalidData)?;
            encoded_since_yield += slice.len();
            if encoded_since_yield >= 64 << 10
                || decoder.get_ref().decoded - last_yield >= 256 << 10
            {
                encoded_since_yield = 0;
                last_yield = decoder.get_ref().decoded;
                tokio::task::yield_now().await;
            }
        }
    }
    // Always check the trailer, even when the requested slice was filled
    // early. A truncated logical chunk may have a longer physical payload.
    if decoder
        .finish()
        .map_err(|_| ErrorKind::InvalidData)?
        .decoded
        < logical as usize
    {
        return Err(ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::GzEncoder};
    use http_body_util::Full;

    #[test]
    fn empty_members_still_yield_on_encoded_input() {
        let mut data = GzEncoder::new(Vec::new(), Compression::fast())
            .finish()
            .unwrap()
            .repeat(3300);
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(b"x").unwrap();
        data.extend(encoder.finish().unwrap());
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let mut out = [0];
        rt.block_on(async {
            let mut range = std::pin::pin!(read(Full::new(Bytes::from(data)), 0, 1, &mut out));
            assert!(futures_util::poll!(&mut range).is_pending());
            range.await.unwrap();
        });
        assert_eq!(out, *b"x");
    }

    #[test]
    fn large_single_frame_yields_before_completing_a_tiny_range() {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&vec![42; 2 << 20]).unwrap();
        let input = Full::new(Bytes::from(encoder.finish().unwrap()));
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let mut out = [0];
        rt.block_on(async {
            let mut range = std::pin::pin!(read(input, 999, 2 << 20, &mut out));
            assert!(futures_util::poll!(&mut range).is_pending());
            range.await.unwrap();
        });
        assert_eq!(out, [42]);
    }
    #[test]
    fn ranges_require_a_complete_valid_member() {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(b"abcdefghi").unwrap();
        let mut bytes = encoder.finish().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let decode = |bytes: &[u8], logical| {
            let mut out = [0; 3];
            rt.block_on(read(
                Full::new(Bytes::copy_from_slice(bytes)),
                2,
                logical,
                &mut out,
            ))?;
            Ok::<_, IoError>(out)
        };
        assert_eq!(decode(&bytes, 5).unwrap(), *b"cde");
        assert!(decode(&bytes, 10).is_err());
        assert!(decode(&bytes, MAX_READ as u64 + 1).is_err());
        for i in 0..bytes.len() {
            assert!(decode(&bytes[..i], 5).is_err());
        }
        let mut pair = bytes.repeat(2);
        let mut out = [0; 3];
        rt.block_on(read(Full::new(Bytes::from(pair.clone())), 8, 18, &mut out))
            .unwrap();
        assert_eq!(&out, b"iab");
        pair.pop();
        assert!(decode(&pair, 5).is_err());
        bytes.push(42);
        assert!(decode(&bytes, 5).is_err());
        bytes.pop();
        let crc = bytes.len() - 8;
        bytes[crc] ^= 1;
        assert!(decode(&bytes, 5).is_err());
        let mut sink = Window {
            dst: &mut [],
            start: 0,
            decoded: MAX_READ,
        };
        assert!(sink.write_all(b"x").is_err());
    }
}
