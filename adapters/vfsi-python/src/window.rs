//! Bridge immutable byte buffers to the native per-open planner.
//! Native backing files own local descriptors only. Remote sessions stay in the client.
use pyo3::prelude::*;
use pyo3::types::PyBytes;
use vfsi_cache::memory::{MemoryPool, ReadGroup, ReadWindow};

#[pyclass(frozen)]
pub(super) struct NativeMemoryCache(MemoryPool);

#[pymethods]
impl NativeMemoryCache {
    fn regions(
        &self,
        py: Python<'_>,
        entries: Vec<Region>,
        strict: bool,
    ) -> PyResult<NativeRegions> {
        let parts = entries
            .into_iter()
            .map(|((lo, hi), bytes)| (lo..hi, bytes))
            .collect();
        let data = Regions::new(parts, |b| b.bind(py).as_bytes().len()).ok_or_else(|| {
            pyo3::exceptions::PyValueError::new_err("inconsistent or overlapping known ranges")
        })?;
        Ok(NativeRegions { data, strict })
    }
    /// Called by Python open(opener=...), which takes ownership of the fd.
    fn open_complete(&self, py: Python<'_>, path: PathBuf, size: u64) -> PyResult<i32> {
        use std::os::fd::IntoRawFd;
        let file = py.detach(move || vfsi_cache::persistent::open_complete(&path, size))?;
        Ok(file.into_raw_fd())
    }

    fn create_backing(&self, py: Python<'_>, path: PathBuf, size: u64) -> PyResult<()> {
        py.detach(move || Backing::create(&path, size).map(drop))?;
        Ok(())
    }

    fn open_backing(&self, py: Python<'_>, path: PathBuf, size: u64) -> PyResult<NativeBacking> {
        let file = py.detach(move || Backing::open(&path, size))?;
        Ok(NativeBacking {
            file: Some(file),
            size,
        })
    }

    fn read_index(&self, py: Python<'_>, path: PathBuf) -> PyResult<IndexSnapshot> {
        let (bytes, m) = py.detach(move || read_index(&path))?;
        let ns = i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec());
        Ok((
            PyBytes::new(py, &bytes).unbind(),
            (m.dev(), m.ino(), m.len(), ns),
        ))
    }

    fn save_index(&self, py: Python<'_>, path: PathBuf, chunks: &Bound<'_, PyAny>) -> PyResult<()> {
        let mut writer = std::io::BufWriter::new(py.detach(move || IndexWriter::new(&path))?);
        for item in chunks.try_iter()? {
            let item = item?;
            let bytes = item.cast::<PyBytes>()?.as_bytes();
            py.detach(|| writer.write_all(bytes))?;
        }
        py.detach(move || writer.into_inner().map_err(|e| e.into_error())?.commit())?;
        Ok(())
    }
    #[pyo3(signature=(start,end,size,unit,limit,resident))]
    fn sparse_plan(
        &self,
        start: u64,
        end: u64,
        size: u64,
        unit: std::num::NonZeroU64,
        limit: Option<u64>,
        resident: &Bound<'_, pyo3::types::PySet>,
    ) -> PyResult<SparseResult> {
        let plan = vfsi_cache::sparse::SparsePlan::plan(
            start..end,
            size,
            unit,
            limit.unwrap_or(u64::MAX),
            |b| resident.contains(b),
        )?;
        Ok((
            plan.gaps.into_iter().map(|r| (r.start, r.end)).collect(),
            plan.hits,
            plan.publish,
        ))
    }
    #[new]
    fn new(limit: u64) -> Self {
        Self(MemoryPool::new(limit))
    }
    #[pyo3(signature=(capacity))]
    fn blocks(&self, capacity: Option<usize>) -> NativeBlocks {
        NativeBlocks(Lru::blocks(&self.0, capacity))
    }
    #[pyo3(signature=(capacity,ttl))]
    fn listings(&self, capacity: Option<usize>, ttl: Option<f64>) -> PyResult<NativeListings> {
        let ttl = ttl
            .map(|s| std::time::Duration::try_from_secs_f64(s.max(0.0)))
            .transpose()
            .map_err(|_| pyo3::exceptions::PyValueError::new_err("invalid listing expiry"))?;
        Ok(NativeListings(Lru::listings(capacity, ttl)))
    }
    fn window(&self) -> NativeReadWindow {
        NativeReadWindow {
            window: ReadWindow::new(&self.0),
        }
    }
    fn group(&self) -> NativeReadGroup {
        NativeReadGroup {
            group: ReadGroup::new(&self.0),
        }
    }
    fn stats(&self) -> std::collections::HashMap<&'static str, u64> {
        let s = self.0.stats();
        std::collections::HashMap::from([
            ("retained_bytes", s.retained_bytes),
            ("hits", s.hits),
            ("misses", s.misses),
            ("group_hits", s.group_hits),
            ("prefetched_bytes", s.prefetched_bytes),
            ("pressure", s.pressure),
        ])
    }
}

fn slice(py: Python<'_>, data: &Py<PyBytes>, start: usize, len: usize) -> Py<PyBytes> {
    let bytes = data.bind(py).as_bytes();
    if start == 0 && len >= bytes.len() {
        data.clone_ref(py)
    } else {
        PyBytes::new(py, &bytes[start..start + len.min(bytes.len() - start)]).unbind()
    }
}

#[pyclass]
pub(super) struct NativeReadWindow {
    window: ReadWindow<Py<PyBytes>>,
}

#[pymethods]
impl NativeReadWindow {
    #[allow(clippy::too_many_arguments)]
    fn range_plan(
        &self,
        py: Python<'_>,
        start: u64,
        end: u64,
        size: u64,
        block: u64,
        limit: u64,
        header: bool,
    ) -> PyResult<RangeResult> {
        if start >= end || end > size || end - start > limit || block == 0 {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "invalid range demand",
            ));
        }
        let plan = self
            .window
            .plan_range(policy(header, true), start..end, size, block, limit);
        let old = self.window.extent();
        let resident = if plan.fetch.is_empty() {
            start..end
        } else if plan.fetch.start > start {
            start..plan.fetch.start
        } else {
            plan.fetch.end..end
        };
        let part = if !resident.is_empty() && self.window.covers(resident.clone()) {
            Some(slice(
                py,
                self.window.data().unwrap(),
                (resident.start - old.start) as usize,
                (resident.end - resident.start) as usize,
            ))
        } else {
            None
        };
        Ok((part, plan.fetch.start, plan.fetch.end, plan.required_end))
    }

    fn prefetch(&self, consumed: u64, size: u64, limit: u64) -> Option<(u64, u64)> {
        self.window
            .prefetch(consumed, size, limit)
            .map(|r| (r.start, r.end))
    }

    fn fill_range(
        &mut self,
        py: Python<'_>,
        start: u64,
        data: Py<PyBytes>,
        block: u64,
        header: bool,
        trim: bool,
    ) -> PyResult<()> {
        let buf = data.bind(py).as_bytes();
        let end = start
            .checked_add(buf.len() as u64)
            .ok_or_else(|| pyo3::exceptions::PyOverflowError::new_err("range overflow"))?;
        let keep = self
            .window
            .retain_range(policy(header, trim), start..end, block);
        if keep.is_empty() {
            return Ok(());
        }
        let len = (keep.end - keep.start) as usize;
        let stored = if keep.start >= start && keep.end <= end {
            slice(py, &data, (keep.start - start) as usize, len)
        } else {
            let old = self.window.extent();
            let previous = self.window.data().unwrap().bind(py).as_bytes();
            PyBytes::new_with(py, len, |out| {
                for (offset, source) in [(start, buf), (old.start, previous)] {
                    let lo = keep.start.max(offset);
                    let hi = keep.end.min(offset + source.len() as u64);
                    if lo < hi {
                        out[(lo - keep.start) as usize..(hi - keep.start) as usize]
                            .copy_from_slice(
                                &source[(lo - offset) as usize..(hi - offset) as usize],
                            );
                    }
                }
                Ok(())
            })?
            .unbind()
        };
        self.window.fill(keep.start, len, stored);
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    fn plan(
        &mut self,
        py: Python<'_>,
        start: u64,
        end: u64,
        size: u64,
        block: u64,
        limit: u64,
        alignment: u64,
    ) -> PyResult<(Option<Py<PyBytes>>, u64, u64)> {
        if start >= end || end > size || end - start > limit {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "invalid read window",
            ));
        }
        let plan = self.window.plan(start..end, size, block, limit, alignment);
        let prefix = (!plan.prefix.is_empty()).then(|| {
            slice(
                py,
                self.window.data().expect("resident prefix"),
                plan.prefix.start,
                plan.prefix.len(),
            )
        });
        Ok((prefix, plan.fetch.start, plan.fetch.end))
    }
    fn covers(&self, start: u64, end: u64) -> bool {
        self.window.covers(start..end)
    }
    fn fill(&mut self, py: Python<'_>, offset: u64, data: Py<PyBytes>) {
        self.window
            .fill(offset, data.bind(py).as_bytes().len(), data)
    }
    #[getter]
    fn data(&self, py: Python<'_>) -> Option<Py<PyBytes>> {
        self.window.data().map(|d| d.clone_ref(py))
    }
}

#[pyclass]
pub(super) struct NativeReadGroup {
    group: ReadGroup<Py<PyBytes>>,
}

#[pymethods]
impl NativeReadGroup {
    #[getter]
    fn retained_bytes(&self) -> usize {
        self.group.bytes()
    }
    fn take(
        &mut self,
        py: Python<'_>,
        id: usize,
        start: u64,
        required: u64,
        end: u64,
    ) -> Option<Py<PyBytes>> {
        let (off, data) = self.group.take(id, start..required)?;
        Some(slice(py, &data, off, end.saturating_sub(start) as usize))
    }
    fn retain(&mut self, py: Python<'_>, id: usize, start: u64, data: Py<PyBytes>, budget: usize) {
        self.group
            .retain(id, start, data.bind(py).as_bytes().len(), data, budget)
    }
    #[pyo3(signature=(candidates,start,end,block,budget,count))]
    fn plan(
        &self,
        candidates: &Bound<'_, PyAny>,
        start: u64,
        end: Option<u64>,
        block: u64,
        budget: u64,
        count: usize,
    ) -> PyResult<(Vec<Py<PyAny>>, Vec<u64>)> {
        let mut batch = self.group.batch(start, end, block, budget, count);
        let mut files = Vec::new();
        let mut lengths = Vec::new();
        for item in candidates.try_iter()? {
            let (file, id, size, cursor): (Py<PyAny>, usize, u64, u64) = item?.extract()?;
            if let Some(length) = batch.select(id, size, cursor) {
                files.push(file);
                lengths.push(length);
            }
            if batch.full() {
                break;
            }
        }
        Ok((files, lengths))
    }
}

use vfsi_cache::lru::Lru;

#[pyclass]
struct NativeBlocks(Lru<u64, Py<PyBytes>>);

#[pymethods]
impl NativeBlocks {
    fn live_count(&mut self) -> usize {
        self.0.live_count()
    }

    fn get(&mut self, py: Python<'_>, offset: u64) -> Option<Py<PyBytes>> {
        self.0.get(&offset).map(|v| v.clone_ref(py))
    }
    fn fill(&mut self, py: Python<'_>, offset: u64, data: Py<PyBytes>) {
        let len = data.bind(py).as_bytes().len();
        self.0.insert(offset, data, len);
    }
    fn covers(&self, start: u64, _end: u64) -> bool {
        self.0.contains(&start)
    }
}

#[pyclass]
struct NativeListings(Lru<Vec<u8>, Py<PyAny>>);

#[pymethods]
impl NativeListings {
    fn get(&mut self, py: Python<'_>, key: Vec<u8>) -> Option<Py<PyAny>> {
        self.0.get(&key).map(|v| v.clone_ref(py))
    }
    fn put(&mut self, key: Vec<u8>, value: Py<PyAny>) {
        self.0.insert(key, value, 0);
    }
    fn remove(&mut self, key: Vec<u8>) -> bool {
        self.0.remove(&key)
    }
    fn live_count(&mut self) -> usize {
        self.0.live_count()
    }
    fn keys(&mut self, py: Python<'_>) -> Vec<Py<PyBytes>> {
        self.0
            .keys()
            .into_iter()
            .map(|k| PyBytes::new(py, &k).unbind())
            .collect()
    }
    fn clear(&mut self) {
        self.0.clear();
    }
}
type SparseResult = (Vec<(u64, u64)>, u64, bool);

use pyo3::types::{PySlice, PySliceMethods};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use vfsi_cache::persistent::{Backing, IndexWriter, read_index};

type IndexSnapshot = (Py<PyBytes>, (u64, u64, u64, i128));

#[pyclass]
struct NativeBacking {
    file: Option<Backing>,
    size: u64,
}

impl NativeBacking {
    fn region(&self, slice: &Bound<'_, PySlice>) -> PyResult<(&Backing, u64, usize)> {
        let file = self
            .file
            .as_ref()
            .ok_or_else(|| pyo3::exceptions::PyValueError::new_err("closed cache backing"))?;
        let indices = slice.indices(self.size.try_into().map_err(|_| {
            pyo3::exceptions::PyOverflowError::new_err("oversized cache backing")
        })?)?;
        if indices.step != 1 {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "expected a contiguous range",
            ));
        }
        Ok((file, indices.start as u64, indices.slicelength))
    }
}

#[pymethods]
impl NativeBacking {
    fn close(&mut self) {
        self.file = None;
    }

    fn __getitem__<'py>(
        &self,
        py: Python<'py>,
        slice: &Bound<'_, PySlice>,
    ) -> PyResult<Bound<'py, PyBytes>> {
        let (file, start, len) = self.region(slice)?;
        PyBytes::new_with(py, len, |data| {
            py.detach(|| file.read(start, data)).map_err(|e| {
                pyo3::exceptions::PyOSError::new_err((
                    e.raw_os_error().unwrap_or(libc::EIO),
                    e.to_string(),
                ))
            })
        })
    }

    fn __setitem__(&self, py: Python<'_>, slice: &Bound<'_, PySlice>, data: &[u8]) -> PyResult<()> {
        let (file, start, len) = self.region(slice)?;
        if len != data.len() {
            return Err(pyo3::exceptions::PyValueError::new_err(
                "cache fill length mismatch",
            ));
        }
        py.detach(|| file.fill(start, data))?;
        Ok(())
    }
}

use vfsi_cache::memory::policy::{RangePolicy, Regions};
type RangeResult = (Option<Py<PyBytes>>, u64, u64, u64);
type Region = ((u64, u64), Py<PyBytes>);
fn policy(header: bool, trim: bool) -> RangePolicy {
    if header {
        RangePolicy::Header
    } else {
        RangePolicy::Bytes { trim }
    }
}

#[pyclass(frozen)]
struct NativeRegions {
    data: Regions<Py<PyBytes>>,
    strict: bool,
}
#[pymethods]
impl NativeRegions {
    fn read<'py>(&self, py: Python<'py>, start: u64, end: u64) -> PyResult<Bound<'py, PyBytes>> {
        let len = end.saturating_sub(start);
        if len > isize::MAX as u64 {
            return Err(pyo3::exceptions::PyOverflowError::new_err(
                "range too large",
            ));
        }
        PyBytes::new_with(py, len as usize, |out| {
            let covered = self.data.visit(start..end, self.strict, |at, data, r| {
                out[at..at + r.len()].copy_from_slice(&data.bind(py).as_bytes()[r]);
            });
            if !covered {
                return Err(pyo3::exceptions::PyValueError::new_err(
                    "unknown file range",
                ));
            }
            Ok(())
        })
    }
}
