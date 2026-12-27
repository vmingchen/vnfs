//! Best-effort whole-file selection for applications that retain small payloads.
use super::{Attributes, Attrs, ReadOptions, Vfsi};
use crate::{EachResult, OpError};
use std::{num::NonZeroUsize, path::Path};

/// Size limits apply to the data, independently of metadata storage.
#[derive(Clone, Copy, Debug)]
#[must_use]
pub struct PrefetchOptions {
    per_file: usize,
    total: Option<usize>,
    fields: Attributes,
    minimum: usize,
}

impl Default for PrefetchOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl PrefetchOptions {
    /// Inherit the client's total read limit and allow any file that fits.
    pub const fn new() -> Self {
        Self {
            per_file: usize::MAX,
            total: None,
            fields: Attributes::empty(),
            minimum: 1,
        }
    }
    /// Skip files larger than this size.
    pub const fn with_max_bytes_per_file(mut self, bytes: usize) -> Self {
        self.per_file = bytes;
        self
    }
    /// Set a shared payload limit. Zero requests metadata only.
    pub const fn with_max_total_bytes(mut self, bytes: usize) -> Self {
        self.total = Some(bytes);
        self
    }
    /// Request extra metadata in addition to mode and size.
    pub const fn with_fields(mut self, fields: Attributes) -> Self {
        self.fields = fields;
        self
    }
    /// Skip the read phase when fewer than this many files qualify.
    pub const fn with_min_files(mut self, count: usize) -> Self {
        self.minimum = count;
        self
    }
    pub(super) fn fields(self) -> Attributes {
        self.fields | Attributes::MODE | Attributes::SIZE
    }
}

/// A metadata snapshot and optional complete contents.
#[derive(Debug)]
pub struct PrefetchedFile {
    /// Metadata observed before reading.
    pub attrs: Attrs,
    /// Skipped entries have no data. A successfully read empty file has an empty vector.
    pub data: Option<Vec<u8>>,
}

pub(super) fn read<'a, F: Vfsi + ?Sized>(
    fs: &F,
    entries: impl Iterator<Item = (&'a Path, crate::OpResult<Attrs>)>,
    options: PrefetchOptions,
) -> EachResult<PrefetchedFile> {
    let total = options
        .total
        .unwrap_or_else(|| fs.limits().max_read_bytes());
    let mut remaining = total;
    let mut paths = Vec::new();
    let mut indices = Vec::new();
    let mut out = Vec::with_capacity(entries.size_hint().0);
    for (index, (path, attrs)) in entries.enumerate() {
        out.push(attrs.map(|attrs| {
            if attrs.is_file()
                && let Some(size) = attrs.len().and_then(|n| usize::try_from(n).ok())
                && size <= options.per_file.min(remaining)
            {
                remaining -= size;
                paths.push(path);
                indices.push(index);
            }
            PrefetchedFile { attrs, data: None }
        }));
    }
    if let Some(limit) = NonZeroUsize::new(total)
        && !paths.is_empty()
        && paths.len() >= options.minimum
    {
        let reads = super::VfsiExt::vread_each_with(
            fs,
            &paths,
            ReadOptions::new().with_max_total_bytes(limit),
        );
        let reads = crate::internal::vec_result_slots(reads, paths.len());
        for (index, read) in indices.into_iter().zip(reads) {
            match read {
                Ok(bytes) if bytes.len() <= options.per_file => {
                    if let Ok(file) = &mut out[index] {
                        file.data = Some(bytes);
                    }
                }
                Ok(_) => {
                    out[index] = Err(OpError::failed(
                        std::io::ErrorKind::FileTooLarge.into(),
                        None,
                    ))
                }
                Err(e) => out[index] = Err(e),
            }
        }
    }
    Ok(out)
}
