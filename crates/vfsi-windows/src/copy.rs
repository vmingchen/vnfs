use crate::{WindowsBackend, native};
use std::{
    fs::{self, OpenOptions},
    io::{self, ErrorKind, Seek, SeekFrom, Write},
    os::windows::fs::{FileExt, MetadataExt, OpenOptionsExt},
};
use vfsi_core::internal::{add_copy_write_prefix, validate_copy_paths};
use vfsi_sync::{Adb, EachResult, ExtentPair, OpError, OpResult};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_FLAG_OPEN_REPARSE_POINT,
};

fn failed(e: io::Error) -> OpError {
    OpError::failed(e, None)
}

impl<E: crate::DescriptorIo> WindowsBackend<E> {
    /// Copy each range and truncate its destination at the actual end of the copy.
    pub fn copy_data_with_counts(&mut self, pairs: &[ExtentPair]) -> EachResult<u64> {
        Ok(pairs.iter().map(|pair| copy(self, pair, true)).collect())
    }
}

pub(crate) fn copy<E: crate::DescriptorIo>(
    backend: &WindowsBackend<E>,
    pair: &ExtentPair,
    follow: bool,
) -> OpResult<u64> {
    validate_copy_paths(pair)?;
    backend
        .io
        .check_write_admission()
        .map_err(OpError::not_attempted)?;
    let root = backend.root.as_ref();
    let src_path = backend.process_path(&pair.src_path);
    let dst_path = backend.process_path(&pair.dst_path);
    let mut options = OpenOptions::new();
    options.read(true);
    if !follow && let Some(root) = root {
        let source = root
            .attrs(&pair.src_path, false, false, false)
            .map_err(failed)?;
        if source.metadata().map_err(failed)?.is_symlink() {
            let target = native::relative_target(&source, true).map_err(failed)?;
            return root
                .symlink(&target, &pair.dst_path)
                .map(|_| 0)
                .map_err(failed);
        }
    }
    if !follow && root.is_none() {
        let md = fs::symlink_metadata(&src_path).map_err(failed)?;
        if md.is_symlink() {
            let target = fs::read_link(&src_path).map_err(failed)?;
            let link = if md.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0 {
                std::os::windows::fs::symlink_dir(&target, &dst_path)
            } else {
                std::os::windows::fs::symlink_file(&target, &dst_path)
            };
            return link.map(|_| 0).map_err(failed);
        }
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let src = match root {
        Some(r) => r.open(&pair.src_path, libc::O_RDONLY),
        None => options.open(&src_path),
    }
    .map_err(failed)?;
    let meta = src.metadata().map_err(failed)?;
    let invalid = || failed(ErrorKind::InvalidInput.into());
    if !meta.is_file()
        || (pair.length != Some(0) && pair.src_offset > i64::MAX as u64)
        || pair.dst_offset > i64::MAX as u64
    {
        return Err(invalid());
    }
    let available = meta.len().saturating_sub(pair.src_offset);
    let length = pair.length.unwrap_or(available).min(available);
    if length > i64::MAX as u64 - pair.dst_offset {
        return Err(invalid());
    }
    let (volume, id, _) = native::identity(&src).map_err(failed)?;
    let dst = match root {
        Some(r) => r.open(&pair.dst_path, libc::O_CREAT | libc::O_WRONLY),
        None => OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&dst_path),
    }
    .map_err(failed)?;
    let (dst_volume, dst_id, _) = native::identity(&dst).map_err(failed)?;
    if (volume, id) == (dst_volume, dst_id)
        && pair.dst_offset > pair.src_offset
        && (pair.length.is_none() || pair.dst_offset - pair.src_offset < length)
    {
        return Err(invalid());
    }
    let mut copied = 0;
    let mut buffer = vec![0; length.min(1024 * 1024) as usize];
    while copied < length {
        let request = (length - copied).min(buffer.len() as u64) as usize;
        let n = src
            .seek_read(&mut buffer[..request], pair.src_offset + copied)
            .map_err(|e| add_copy_write_prefix(failed(e), copied))?;
        if n == 0 {
            break;
        }
        let mut rest = &buffer[..n];
        while !rest.is_empty() {
            let written = dst
                .seek_write(rest, pair.dst_offset + copied)
                .map_err(|e| add_copy_write_prefix(failed(e), copied))?;
            if written == 0 {
                return Err(add_copy_write_prefix(
                    failed(ErrorKind::WriteZero.into()),
                    copied,
                ));
            }
            copied += written as u64;
            rest = &rest[written..];
        }
    }
    dst.set_len(pair.dst_offset + copied)
        .map_err(|e| add_copy_write_prefix(failed(e), copied))?;
    Ok(copied)
}

pub(crate) fn write_blocks<E>(backend: &WindowsBackend<E>, p: &Adb) -> io::Result<usize> {
    let mut layout = vfsi_core::internal::adb_layout(p)?;
    let last = layout.next_back();
    if let Some((_, number, pattern)) = last {
        for (offset, len) in [(number, 8), (pattern, p.adb_pattern_data.len() as u64)] {
            if len > 0 && offset.is_some_and(|n| n + len > i64::MAX as u64) {
                return Err(ErrorKind::InvalidInput.into());
            }
        }
    }
    let mut file = match &backend.root {
        Some(r) => r.open(&p.path, libc::O_CREAT | libc::O_WRONLY),
        None => OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(backend.process_path(&p.path)),
    }?;
    for (number, n, pattern) in layout.chain(last) {
        if let Some(offset) = n {
            file.seek(SeekFrom::Start(offset))?;
            file.write_all(&number.to_be_bytes())?;
        }
        if let Some(offset) = pattern
            && !p.adb_pattern_data.is_empty()
        {
            file.seek(SeekFrom::Start(offset))?;
            file.write_all(&p.adb_pattern_data)?;
        }
    }
    Ok(p.adb_block_count)
}
