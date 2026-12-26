//! Shared Python bindings for vectorized filesystem backends.
//!
//! This module exposes the [`vfsi_sync::backend::VectorBackend`] surface as a `NfsClient` PyO3 class
//! to protocol-specific extension crates. Every fsspec bulk operation funnels
//! through vectorized calls here, so round trips scale with batches and
//! directories rather than files.

#[cfg(all(feature = "nfs", target_os = "linux"))]
mod window;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use vfsi_core::IoResult;

#[cfg(test)]
use pyo3::exceptions::PyFileNotFoundError;
use pyo3::exceptions::{
    PyConnectionError, PyNotImplementedError, PyOSError, PyPermissionError, PyValueError,
};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyString};
#[cfg(test)]
use vfsi_core::{ERR_ACCES, ERR_NOENT};

use vfsi_core::{
    AttrMask, Capabilities, ExtentPair, FileOperand, IndexedError, ReadOp, ReadOutput, SeekFrom,
    VfAttrs, VfOffset, VfType, WriteOp, WriteOutput,
};
#[cfg(feature = "nfs-rpcsec-gss")]
use vfsi_nfs::RpcsecGssProtection;
#[cfg(feature = "nfs")]
use vfsi_nfs::compound::{compound_stats, rpc_stats};
#[cfg(feature = "nfs")]
use vfsi_nfs::{NfsAuth, NfsClientBuilder};
#[cfg(any(test, feature = "dummy"))]
use vfsi_posix::PosixBackend;
#[cfg(feature = "seaweedfs")]
mod seaweed;
#[cfg(feature = "smb")]
use vfsi_smb::{SmbConnectOptions, SmbVecFs};
use vfsi_sync::{ListDirOptions, ReadAllOptions};

#[cfg(not(feature = "nfs"))]
fn compound_stats() -> (u64, u64, u64, u64) {
    (0, 0, 0, 0)
}

#[cfg(not(feature = "nfs"))]
fn rpc_stats() -> (u64, u64) {
    (0, 0)
}

/// Complete failures retained until Python exception construction.
#[derive(Debug, Default)]
struct ErrorMap {
    failures: HashMap<usize, std::io::Error>,
    copy_progress: HashMap<usize, (vfsi_core::FailureState, u64)>,
}
impl ErrorMap {
    fn new() -> Self {
        Self::default()
    }
    fn insert(&mut self, index: usize, error: std::io::Error) -> Option<std::io::Error> {
        self.failures.insert(index, error)
    }
}
impl std::ops::Deref for ErrorMap {
    type Target = HashMap<usize, std::io::Error>;
    fn deref(&self) -> &Self::Target {
        &self.failures
    }
}
impl std::ops::DerefMut for ErrorMap {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.failures
    }
}
impl IntoIterator for ErrorMap {
    type Item = (usize, std::io::Error);
    type IntoIter = std::collections::hash_map::IntoIter<usize, std::io::Error>;
    fn into_iter(self) -> Self::IntoIter {
        self.failures.into_iter()
    }
}
impl<'py> IntoPyObject<'py> for ErrorMap {
    type Target = PyDict;
    type Output = Bound<'py, PyDict>;
    type Error = PyErr;
    fn into_pyobject(self, py: Python<'py>) -> Result<Self::Output, Self::Error> {
        let result = PyDict::new(py);
        for (index, error) in self.failures {
            let error = to_py_err(error, None, Some(index));
            let value = error.value(py);
            if let Some(&(state, confirmed)) = self.copy_progress.get(&index) {
                set_copy_progress(value, state, confirmed)?;
            }
            result.set_item(index, value)?;
        }
        Ok(result)
    }
}

#[cfg(test)]
fn error_codes(errors: &ErrorMap) -> HashMap<usize, u32> {
    errors
        .iter()
        .map(|(&i, error)| {
            let code = if error
                .get_ref()
                .is_some_and(|payload| payload.is::<SameFile>())
            {
                ERR_SAME_FILE
            } else {
                match vfsi_core::native_status(error) {
                    Some(
                        vfsi_core::StatusCode::Errno(code)
                        | vfsi_core::StatusCode::Nfs(code)
                        | vfsi_core::StatusCode::Smb(code),
                    ) => code,
                    _ => vfsi_core::internal::errors::to_errno(error) as u32,
                }
            };
            (i, code)
        })
        .collect()
}
/// Per-index attribute results plus failures.
type AttrsManyResult = vfsi_core::VResult<(Vec<Option<VfAttrs>>, ErrorMap)>;
/// Per-index attribute dicts (None on failure) plus failures.
type StatManyResult = (Vec<Option<Py<PyDict>>>, ErrorMap);
/// Per-index byte reads (None on failure) plus failures.
type ReadManyResult = (Vec<Option<Vec<u8>>>, ErrorMap);
/// Per-index copied byte counts (None on failure) plus failures.
type CopyManyResult = (Vec<Option<u64>>, ErrorMap);
// Historical Python encoding only; never use it as an OS errno.
const LEGACY_ERROR_UNSUPPORTED: u32 = u32::MAX - 1;
const ERR_SAME_FILE: u32 = u32::MAX - 2;

// Adapter-only wire sentinel. It is not an OS errno or protocol status.
#[derive(Debug)]
struct SameFile;
impl std::fmt::Display for SameFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("source and destination are the same file")
    }
}
impl std::error::Error for SameFile {}
fn same_file_error() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidInput, SameFile)
}

/// Map a vector-listing error back to the caller's original input positions.
/// Transport failures without a trustworthy backend index remain unattributed.
fn remap_aggregate_listdir_error(
    error: IndexedError,
    unique_to_original: &[usize],
    paths: &[PathBuf],
) -> (IndexedError, Option<usize>) {
    let error = remap_subset_error(error, unique_to_original);
    match error.index() {
        Some(index) if index >= paths.len() => (
            IndexedError::unattributed(vfsi_core::internal::errors::invalid_reply(
                "invalid original listing error index",
            )),
            None,
        ),
        index => (error, index),
    }
}

/// Validate a request prefix in original order without retaining directory data.
/// Used only after a semantic vector error or an early allocation-budget stop;
/// interleaved pages do not establish which original directory overflows first.
fn validate_aggregate_listdir_prefix(
    fs: &mut dyn vfsi_sync::backend::VectorBackend,
    paths: &[PathBuf],
    max_entries: usize,
    max_path_bytes: usize,
) -> vfsi_core::VResult<()> {
    let mut budget = vfsi_core::internal::TraversalBudget::new(max_entries, max_path_bytes);
    for (index, path) in paths.iter().enumerate() {
        let mut overflow = false;
        fs.visit_dir_impl(
            path,
            full_mask(),
            budget.remaining_entries().saturating_add(1),
            &mut |entry| {
                overflow = budget.charge_paths(entry.file.path()).is_err();
                !overflow
            },
        )
        .map_err(|cause| IndexedError::at(index, cause))?;
        if overflow {
            return Err(IndexedError::at(
                index,
                std::io::Error::from_raw_os_error(libc::EFBIG),
            ));
        }
    }
    Ok(())
}

fn aggregate_listdirs(
    fs: &mut dyn vfsi_sync::backend::VectorBackend,
    paths: &[PathBuf],
    max_entries: usize,
    max_path_bytes: usize,
) -> vfsi_core::VResult<Vec<Vec<VfAttrs>>> {
    let mut unique_paths = Vec::new();
    let mut unique_to_original = Vec::new();
    let mut unique_index_by_dir = HashMap::new();
    for (index, path) in paths.iter().enumerate() {
        if let std::collections::hash_map::Entry::Vacant(entry) =
            unique_index_by_dir.entry(path.as_path())
        {
            entry.insert(unique_paths.len());
            unique_paths.push(path.as_path());
            unique_to_original.push(index);
        }
    }
    let dirs = unique_paths;
    let mut unique_entries = vec![Vec::new(); dirs.len()];
    let mut budget = vfsi_core::internal::TraversalBudget::new(max_entries, max_path_bytes);
    let mut overflow = None;
    let mut invalid_directory = false;
    let result = fs.vlistdirs_impl(
        &dirs,
        full_mask(),
        max_entries.saturating_add(1),
        false,
        &mut |entry, directory| {
            let Some(&index) = unique_index_by_dir.get(directory) else {
                invalid_directory = true;
                return false;
            };
            if budget.charge_paths(entry.file.path()).is_err() {
                overflow = Some(unique_to_original[index]);
                return false;
            }
            unique_entries[index].push(entry.clone());
            true
        },
    );
    if invalid_directory {
        return Err(IndexedError::unattributed(
            vfsi_core::internal::errors::invalid_reply("invalid vlistdirs directory"),
        ));
    }
    if let Err(error) = result {
        let (error, index) = remap_aggregate_listdir_error(error, &unique_to_original, paths);
        // Never replay an ambiguous transport failure, even if it is indexed.
        if vfsi_core::transport_kind(error.cause()).is_none()
            && let Some(index) = index
        {
            validate_aggregate_listdir_prefix(fs, &paths[..index], max_entries, max_path_bytes)?;
        }
        return Err(error);
    }
    if let Some(index) = overflow {
        validate_aggregate_listdir_prefix(fs, paths, max_entries, max_path_bytes)?;
        // A concurrent shrink can make the second observation fit. The first
        // vector was interrupted, so its partial groups still cannot be used.
        return Err(IndexedError::at(
            index,
            std::io::Error::from_raw_os_error(libc::EFBIG),
        ));
    }

    // Without duplicates, insertion order and the callback budget already
    // match the caller-visible groups.
    if dirs.len() == paths.len() {
        return Ok(unique_entries);
    }

    // Complete unique listings are charged again in original request order,
    // including duplicates, while constructing the caller-visible groups.
    let mut budget = vfsi_core::internal::TraversalBudget::new(max_entries, max_path_bytes);
    let mut groups: Vec<Vec<VfAttrs>> = Vec::with_capacity(paths.len());
    for (index, path) in paths.iter().enumerate() {
        let unique = unique_index_by_dir[path.as_path()];
        let first = unique_to_original[unique];
        let entries = if index == first {
            &unique_entries[unique]
        } else {
            &groups[first]
        };
        for entry in entries {
            budget.charge_paths(entry.file.path()).map_err(|_| {
                IndexedError::at(index, std::io::Error::from_raw_os_error(libc::EFBIG))
            })?;
        }
        // Transfer each unique listing once. Only repeated operands require
        // independent copies, after charging their caller-visible budget.
        let entries = if index == first {
            std::mem::take(&mut unique_entries[unique])
        } else {
            groups[first].clone()
        };
        groups.push(entries);
    }
    Ok(groups)
}

fn sort_directory_entries(attrs: &mut [VfAttrs]) {
    if attrs
        .iter()
        .all(|entry| entry.file.path().is_none_or(|path| path.to_str().is_some()))
    {
        // OsStr ordering on valid UTF-8 matches the old full-string ordering,
        // without allocating a String for each comparison.
        attrs.sort_by(|a, b| {
            a.file
                .path()
                .unwrap_or(Path::new(""))
                .as_os_str()
                .cmp(b.file.path().unwrap_or(Path::new("")).as_os_str())
        });
    } else if attrs.len() <= 32 {
        // Avoid cached-key setup for small or already ordered directories.
        // Only actual lossy conversions allocate; valid keys remain borrowed.
        attrs.sort_by(|a, b| {
            a.file
                .path()
                .map(Path::to_string_lossy)
                .unwrap_or_default()
                .cmp(&b.file.path().map(Path::to_string_lossy).unwrap_or_default())
        });
    } else {
        // Preserve lossy Unicode ordering (including stable ties) for native
        // byte paths, but allocate each lossy key only once.
        attrs.sort_by_cached_key(|entry| {
            entry
                .file
                .path()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default()
        });
    }
}
/// Directory paths and their entries returned to Python by a tree walk.
type WalkResult = Vec<(Py<PyString>, Vec<Py<PyDict>>)>;

// ---------------------------------------------------------------------------
// Error mapping
// ---------------------------------------------------------------------------

fn lock_err<T>(_: std::sync::PoisonError<T>) -> PyErr {
    PyErr::new::<PyOSError, _>("vnfs client lock poisoned")
}

/// Preserve unsupported diagnostics; retain errno-compatible Python exceptions
/// for other filesystem errors.
fn to_py_err(e: std::io::Error, path: Option<&Path>, index: Option<usize>) -> PyErr {
    use std::io::ErrorKind as K;
    let path = path.or_else(|| vfsi_core::internal::errors::path(&e));
    let filename = path.map(|p| p.as_os_str().to_os_string());
    let mut diagnostic = e.to_string();
    if let Some(source) = std::error::Error::source(&e) {
        diagnostic.push_str(&format!(": {source}"));
    }
    // This private copy sentinel is translated by the fsspec boundary.
    let errno = if e.get_ref().is_some_and(|payload| payload.is::<SameFile>()) {
        i64::from(ERR_SAME_FILE)
    } else {
        i64::from(vfsi_core::internal::errors::to_errno(&e))
    };
    let args = (errno, diagnostic.clone(), filename);
    let error = match e.kind() {
        K::Unsupported => {
            if let Some(path) = path.filter(|p| Some(*p) != vfsi_core::internal::errors::path(&e)) {
                diagnostic.push_str(&format!(": '{}'", path.display()));
            }
            PyNotImplementedError::new_err(diagnostic)
        }
        K::TimedOut => pyo3::exceptions::PyTimeoutError::new_err(args),
        K::PermissionDenied => PyPermissionError::new_err(args),
        _ if vfsi_core::transport_kind(&e) == Some(vfsi_core::TransportKind::InvalidReply) => {
            PyOSError::new_err(args)
        }
        _ if vfsi_core::transport_kind(&e).is_some() => PyConnectionError::new_err(args),
        _ => PyOSError::new_err(args),
    };
    Python::attach(|py| {
        let value = error.value(py);
        if let Some(index) = index {
            let _ = value.setattr("index", index);
        }
        if let Some(kind) = vfsi_core::transport_kind(&e) {
            let _ = value.setattr(
                "transport_kind",
                match kind {
                    vfsi_core::TransportKind::Timeout => "timeout",
                    vfsi_core::TransportKind::Connection => "connection",
                    vfsi_core::TransportKind::InvalidReply => "invalid_reply",
                    vfsi_core::TransportKind::Auth => "auth",
                    _ => "other",
                },
            );
        }
        if let Some(status) = vfsi_core::native_status(&e) {
            let code = match status {
                vfsi_core::StatusCode::Errno(code)
                | vfsi_core::StatusCode::Nfs(code)
                | vfsi_core::StatusCode::Smb(code) => code,
                _ => 0,
            };
            let _ = value.setattr("status_code", code);
            let _ = value.setattr(
                "status_domain",
                match status {
                    vfsi_core::StatusCode::Errno(_) => "errno",
                    vfsi_core::StatusCode::Nfs(_) => "nfs",
                    vfsi_core::StatusCode::Smb(_) => "smb",
                    _ => "unknown",
                },
            );
        }
        if let Some(operation) = vfsi_core::internal::errors::operation(&e) {
            let _ = value.setattr("operation", operation);
        }
    });
    error
}

/// Attach the failing operation's path to an error from a batched call.
fn map_err_with_path(error: IndexedError, paths: &[PathBuf]) -> PyErr {
    let (index, cause) = error.into_parts();
    let path = index
        .and_then(|index| paths.get(index))
        .map(PathBuf::as_path);
    to_py_err(cause, path, index)
}

fn check_namespace_outcomes<'a>(
    operation: &str,
    paths: impl ExactSizeIterator<Item = &'a Path>,
    result: vfsi_core::EachResult<()>,
) -> PyResult<()> {
    let outcomes = result.map_err(|cause| to_py_err(cause, None, None))?;
    if outcomes.len() != paths.len() {
        return Err(contract_error(operation, "invalid vector outcome count"));
    }
    let mut first_known = None;
    let mut first_transport = None;
    for (index, (path, outcome)) in paths.zip(outcomes).enumerate() {
        let Err(error) = outcome else { continue };
        if error.state() == vfsi_core::FailureState::Unknown {
            return Python::attach(|py| Err(to_py_op_err(py, Some(path), Some(index), error)?));
        }
        let cause = error.into_cause();
        if vfsi_core::transport_kind(&cause).is_some() {
            first_transport.get_or_insert((index, path, cause));
        } else {
            first_known.get_or_insert((index, path, cause));
        }
    }
    match first_transport.or(first_known) {
        Some((index, path, cause)) => Err(to_py_err(cause, Some(path), Some(index))),
        None => Ok(()),
    }
}

fn to_py_indexed(error: IndexedError, path: Option<&Path>) -> PyErr {
    let (index, cause) = error.into_parts();
    to_py_err(cause, path, index)
}

/// Project the existing Rust operation error, retaining completion knowledge.
fn to_py_op_err(
    py: Python<'_>,
    path: Option<&Path>,
    index: Option<usize>,
    error: vfsi_core::OpError,
) -> PyResult<PyErr> {
    use vfsi_core::IoProgress;
    let (cause, state, progress) = error.into_parts();
    let error = to_py_err(cause, path, index);
    let value = error.value(py);
    value.setattr("failure_state", failure_state_name(state))?;
    if let Some(progress) = progress {
        match progress {
            IoProgress::Read(read) => {
                value.setattr("read_offset", read.offset())?;
                value.setattr("read_eof", read.eof())?;
                let data = read
                    .into_data()
                    .ok_or_else(|| contract_error("vector read", "expected owned prefix"))?;
                value.setattr("read_prefix", PyBytes::new(py, &data))?;
            }
            IoProgress::Write { bytes_written } => value.setattr("bytes_written", bytes_written)?,
            IoProgress::Stream { next_offset } => value.setattr("next_offset", next_offset)?,
        }
    }
    Ok(error)
}

fn operation_exception(
    py: Python<'_>,
    index: usize,
    error: vfsi_core::OpError,
) -> PyResult<Py<PyAny>> {
    Ok(to_py_op_err(py, None, Some(index), error)?
        .into_value(py)
        .into_any())
}

fn contract_error(operation: &str, detail: impl std::fmt::Display) -> PyErr {
    to_py_err(
        vfsi_core::internal::errors::invalid_reply(format!(
            "{operation}: backend contract violation: {detail}"
        )),
        None,
        None,
    )
}

fn one_read_result(
    operation: &str,
    op: &ReadOp,
    outcomes: vfsi_core::EachResult<ReadOutput>,
) -> PyResult<ReadOutput> {
    let outcomes = outcomes.map_err(|cause| to_py_err(cause, None, None))?;
    let [outcome] = <[_; 1]>::try_from(outcomes).map_err(|outcomes| {
        contract_error(
            operation,
            format!("expected 1 result, received {}", outcomes.len()),
        )
    })?;
    match outcome {
        Ok(result) => {
            validate_read_completion(operation, 0, op, &result)?;
            if op.length != 0 && result.data.is_empty() && !result.eof {
                return Err(contract_error(
                    operation,
                    "read made no progress without EOF",
                ));
            }
            Ok(result)
        }
        Err(error) if valid_read_failure(&error, op) => {
            Python::attach(|py| Err(to_py_op_err(py, None, None, error)?))
        }
        Err(_) => Err(contract_error(operation, "invalid read failure progress")),
    }
}

fn validate_read_completion(
    operation: &str,
    index: usize,
    op: &ReadOp,
    result: &ReadOutput,
) -> PyResult<()> {
    if result.file != op.file {
        return Err(contract_error(
            operation,
            format!("result {index} file does not match request"),
        ));
    }
    if let VfOffset::At(offset) = op.offset
        && result.offset != offset
    {
        return Err(contract_error(
            operation,
            format!(
                "result {index} offset {} does not match request {offset}",
                result.offset
            ),
        ));
    }
    if op.length == 0 && result.eof {
        return Err(contract_error(
            operation,
            format!("result {index} reported EOF for a zero-length read"),
        ));
    }
    if result.data.len() > op.length {
        return Err(contract_error(
            operation,
            format!(
                "result {index} returned {} bytes for a {}-byte request",
                result.data.len(),
                op.length
            ),
        ));
    }
    if result
        .offset
        .checked_add(result.data.len() as u64)
        .is_none()
    {
        return Err(contract_error(
            operation,
            format!("result {index} read position overflow"),
        ));
    }
    Ok(())
}

fn valid_read_failure(error: &vfsi_core::OpError, op: &ReadOp) -> bool {
    match error.progress() {
        None => true,
        Some(vfsi_core::IoProgress::Read(read)) => {
            error.state() != vfsi_core::FailureState::NotAttempted
                && read.data().is_some()
                && vfsi_core::internal::valid_read_prefix(op.offset, op.length, read)
        }
        _ => false,
    }
}

fn one_write_result(
    operation: &str,
    op: &WriteOp,
    outcomes: vfsi_core::EachResult<WriteOutput>,
    append: bool,
) -> PyResult<WriteOutput> {
    let outcomes = outcomes.map_err(|cause| to_py_err(cause, None, None))?;
    let [outcome] = <[_; 1]>::try_from(outcomes).map_err(|outcomes| {
        contract_error(
            operation,
            format!("expected 1 result, received {}", outcomes.len()),
        )
    })?;
    match outcome {
        Ok(result) => {
            validate_write_result(operation, 0, op, &result, append)?;
            Ok(result)
        }
        Err(error) if valid_write_failure(&error, op, append) => {
            Python::attach(|py| Err(to_py_op_err(py, None, None, error)?))
        }
        Err(_) => Err(contract_error(operation, "invalid write failure progress")),
    }
}

fn preferred_failed_slot<T>(outcomes: &[vfsi_core::OpResult<T>]) -> Option<usize> {
    outcomes
        .iter()
        .enumerate()
        .filter_map(|(index, result)| {
            result.as_ref().err().map(|error| {
                let priority = if error.state() == vfsi_core::FailureState::Unknown {
                    0
                } else if vfsi_core::transport_kind(error.cause()).is_some() {
                    1
                } else {
                    2
                };
                (index, priority)
            })
        })
        .min_by_key(|&(_, priority)| priority)
        .map(|(index, _)| index)
}

fn valid_write_failure(error: &vfsi_core::OpError, op: &WriteOp, append: bool) -> bool {
    match error.progress() {
        None => true,
        Some(vfsi_core::IoProgress::Write { bytes_written }) => {
            // Append ignores the requested position and reports only a count on failure.
            let offset = if append { VfOffset::End } else { op.offset() };
            error.state() != vfsi_core::FailureState::NotAttempted
                && vfsi_core::internal::valid_write_prefix(offset, op.data().len(), *bytes_written)
        }
        _ => false,
    }
}

fn validate_write_result(
    operation: &str,
    index: usize,
    op: &WriteOp,
    result: &WriteOutput,
    append: bool,
) -> PyResult<()> {
    if &result.file != op.file() {
        return Err(contract_error(
            operation,
            format!("result {index} file does not match request"),
        ));
    }
    if let VfOffset::At(offset) = op.offset()
        && !append
        && result.offset != offset
    {
        return Err(contract_error(
            operation,
            format!(
                "result {index} offset {} does not match request {offset}",
                result.offset
            ),
        ));
    }
    if result.bytes_written > op.data().len() {
        return Err(contract_error(
            operation,
            format!(
                "result {index} reported {} bytes for a {}-byte request",
                result.bytes_written,
                op.data().len()
            ),
        ));
    }
    if result
        .offset
        .checked_add(result.bytes_written as u64)
        .is_none()
    {
        return Err(contract_error(
            operation,
            format!("result {index} write position overflow"),
        ));
    }
    Ok(())
}

fn descriptor(operation: &str, file: &FileOperand) -> PyResult<i64> {
    file.fd()
        .map(i64::from)
        .ok_or_else(|| contract_error(operation, "backend did not return a descriptor"))
}

fn file_operand_from_fd(fd: i64) -> PyResult<FileOperand> {
    let fd = i32::try_from(fd)
        .map_err(|_| to_py_err(std::io::Error::from_raw_os_error(libc::EBADF), None, None))?;
    Ok(FileOperand::from_fd(fd))
}

// ---------------------------------------------------------------------------
// Attribute conversion
// ---------------------------------------------------------------------------

/// All attributes the Python layer wants for `ls`/`info` (skip NAMED_ATTR:
/// it costs the server a per-entry xattr enumeration).
// Native clients each represent one backend/server identity namespace.
fn fs_obj_id(attrs: &VfAttrs) -> Option<vfsi_core::FsObjId> {
    attrs
        .returned
        .contains(AttrMask::identity())
        .then(|| vfsi_core::FsObjId::new(attrs.fs_id, attrs.fileid))
}

fn check_copy_destination_identity(
    source: Option<vfsi_core::FsObjId>,
    destination: &VfAttrs,
) -> IoResult<()> {
    match (source, fs_obj_id(destination)) {
        (Some(source), Some(destination)) if source == destination => Err(same_file_error()),
        (Some(_), Some(_)) => Ok(()),
        // A successful GETATTR can omit optional identity fields. The
        // destination exists, so a truncating write cannot safely proceed.
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "cannot verify that copy source and existing destination are different files",
        )),
    }
}

fn checked_depth(depth: usize) -> PyResult<vfsi_core::api::DepthLimit> {
    if depth == usize::MAX {
        Ok(vfsi_core::api::DepthLimit::unlimited())
    } else {
        vfsi_core::api::DepthLimit::new(depth).ok_or_else(|| {
            PyValueError::new_err("depth must be at most 65533, or usize::MAX for unlimited")
        })
    }
}

fn full_mask() -> AttrMask {
    AttrMask::MODE
        .union(AttrMask::SIZE)
        .union(AttrMask::NLINK)
        .union(AttrMask::identity())
        .union(AttrMask::BLOCKS)
        .union(AttrMask::UID)
        .union(AttrMask::GID)
        .union(AttrMask::ATIME)
        .union(AttrMask::MTIME)
        .union(AttrMask::CTIME)
        .union(AttrMask::CHANGE)
}

fn attrs_to_dict(py: Python<'_>, a: &VfAttrs) -> PyResult<Py<PyDict>> {
    let d = PyDict::new(py);
    let r = a.returned;
    let name: Py<PyString> = match a.file.path() {
        Some(p) => p.as_os_str().into_pyobject(py)?.unbind(),
        None => "".into_pyobject(py)?.unbind(),
    };
    d.set_item("name", name)?;
    let ftype = match a.ftype {
        VfType::Regular => "file",
        VfType::Directory => "directory",
        VfType::Symlink => "symlink",
        VfType::BlockDevice => "block",
        VfType::CharDevice => "char",
        VfType::Fifo => "fifo",
        VfType::Socket => "socket",
        VfType::Other(_) => "other",
    };
    d.set_item("type", ftype)?;
    d.set_item("islink", matches!(a.ftype, VfType::Symlink))?;
    if r.contains(AttrMask::SIZE) {
        d.set_item("size", a.size)?;
    }
    if r.contains(AttrMask::MODE) {
        d.set_item("mode", a.mode)?;
    }
    if r.contains(AttrMask::UID) {
        d.set_item("uid", a.uid)?;
    }
    if r.contains(AttrMask::GID) {
        d.set_item("gid", a.gid)?;
    }
    if r.contains(AttrMask::NLINK) {
        d.set_item("nlink", a.nlink)?;
    }
    if r.contains(AttrMask::FILEID) {
        d.set_item("fileid", a.fileid)?;
    }
    if r.contains(AttrMask::FS_ID) {
        d.set_item("fs_id", a.fs_id)?;
    }
    if r.contains(AttrMask::CHANGE) {
        d.set_item("change", a.change)?;
    }
    if r.contains(AttrMask::BLOCKS) {
        d.set_item("blocks", a.blocks)?;
    }
    if r.contains(AttrMask::CTIME) {
        d.set_item("created", a.ctime_sec)?;
        d.set_item(
            "created_ns",
            i128::from(a.ctime_sec) * 1_000_000_000 + i128::from(a.ctime_nsec),
        )?;
    }
    if r.contains(AttrMask::MTIME) {
        d.set_item("modified", a.mtime_sec)?;
        d.set_item(
            "modified_ns",
            i128::from(a.mtime_sec) * 1_000_000_000 + i128::from(a.mtime_nsec),
        )?;
    }
    if r.contains(AttrMask::ATIME) {
        d.set_item("accessed", a.atime_sec)?;
        d.set_item(
            "accessed_ns",
            i128::from(a.atime_sec) * 1_000_000_000 + i128::from(a.atime_nsec),
        )?;
    }
    if r.intersects(AttrMask::CHANGE | AttrMask::MTIME) {
        let checksum = if r.contains(AttrMask::CHANGE) {
            a.change
        } else {
            a.fileid
                ^ (a.mtime_sec as u64).rotate_left(17)
                ^ u64::from(a.mtime_nsec).rotate_left(41)
                ^ a.size.rotate_left(7)
        };
        d.set_item("checksum", checksum)?;
    }
    Ok(d.into())
}

// ---------------------------------------------------------------------------
// Batched attribute helpers
// ---------------------------------------------------------------------------

/// Restore the caller's positions after a vector has been filtered or expanded.
/// Missing or out-of-range backend indices cannot be remapped reliably.
fn remap_subset_error(error: IndexedError, positions: &[usize]) -> IndexedError {
    match error.index() {
        Some(index) => match positions.get(index) {
            Some(&original) => error.map_index(|_| original),
            None => IndexedError::unattributed(vfsi_core::internal::errors::invalid_reply(
                "invalid subset backend error index",
            )),
        },
        None => error,
    }
}

/// Fetch metadata in one native vector and retain per-path semantic errors.
/// Batch rejection and transport uncertainty preserve the existing exception
/// convention. Successful siblings are never replayed to repair another input.
fn attrs_many_impl(
    fs: &mut dyn BindingBackend,
    paths: &[impl AsRef<Path>],
    masks: AttrMask,
    follow: bool,
) -> AttrsManyResult {
    if paths.is_empty() {
        return Ok((Vec::new(), ErrorMap::new()));
    }
    let mut attrs: Vec<_> = paths
        .iter()
        .map(|path| VfAttrs {
            file: FileOperand::from_os_path(path.as_ref()),
            masks,
            ..Default::default()
        })
        .collect();
    let outcomes = if follow {
        fs.vgetattrs_impl(&mut attrs)
    } else {
        fs.vgetattrs_nofollow_impl(&mut attrs)
    }
    .map_err(IndexedError::unattributed)?;
    if outcomes.len() != paths.len() {
        return Err(IndexedError::unattributed(
            vfsi_core::internal::errors::invalid_reply("invalid metadata outcome count"),
        ));
    }
    let mut values = Vec::with_capacity(paths.len());
    let mut errors = ErrorMap::new();
    for (index, (attrs, outcome)) in attrs.into_iter().zip(outcomes).enumerate() {
        match outcome {
            Ok(()) => values.push(Some(attrs)),
            Err(error) => {
                let cause = error.into_cause();
                if vfsi_core::transport_kind(&cause).is_some() {
                    return Err(IndexedError::at(index, cause));
                }
                values.push(None);
                errors.insert(index, cause);
            }
        }
    }
    Ok((values, errors))
}

fn read_all_outcomes_impl(
    fs: &mut dyn BindingBackend,
    paths: &[PathBuf],
    max_total_bytes: usize,
) -> vfsi_core::EachResult<Vec<u8>> {
    let files: Vec<_> = paths
        .iter()
        .map(|path| FileOperand::from_os_path(path))
        .collect();
    let outcomes = fs.vread_all_with_options_impl(
        &files,
        ReadAllOptions::new().with_max_total_bytes(max_total_bytes),
    )?;
    Ok(validate_read_all_outcomes(
        outcomes,
        paths.len(),
        max_total_bytes,
    ))
}

fn validate_read_all_outcomes(
    outcomes: Vec<vfsi_core::OpResult<Vec<u8>>>,
    count: usize,
    max_total_bytes: usize,
) -> Vec<vfsi_core::OpResult<Vec<u8>>> {
    if outcomes.len() != count {
        return (0..count)
            .map(|_| {
                Err(vfsi_core::OpError::unknown(
                    vfsi_core::internal::errors::invalid_reply(
                        "whole-file backend returned wrong outcome count",
                    ),
                    None,
                ))
            })
            .collect();
    }
    let mut remaining = max_total_bytes;
    outcomes
        .into_iter()
        .map(|outcome| {
            let bytes = match &outcome {
                Ok(data) => Some(data.len()),
                Err(error) => match error.progress() {
                    None => Some(0),
                    Some(vfsi_core::IoProgress::Read(read))
                        if error.state() != vfsi_core::FailureState::NotAttempted
                            && read.offset() == 0
                            && read.data().is_some() =>
                    {
                        Some(read.bytes_read())
                    }
                    _ => None,
                },
            };
            if let Some(bytes) = bytes.filter(|bytes| *bytes <= remaining) {
                // Malformed progress is discarded; it cannot consume the
                // return budget of a valid independent sibling.
                remaining -= bytes;
                outcome
            } else {
                Err(vfsi_core::OpError::unknown(
                    vfsi_core::internal::errors::invalid_reply(
                        "invalid whole-file progress or budget",
                    ),
                    None,
                ))
            }
        })
        .collect()
}

/// Read every file in full (offset 0 to EOF) in batched, no-stat reads.
/// Returns per-path bytes (None on failure) and an error map.
fn read_allv_impl(
    fs: &mut dyn BindingBackend,
    paths: &[PathBuf],
    max_total_bytes: usize,
) -> vfsi_core::VResult<ReadManyResult> {
    let outcomes =
        read_all_outcomes_impl(fs, paths, max_total_bytes).map_err(IndexedError::unattributed)?;
    split_read_all_outcomes(outcomes)
}

fn split_read_all_outcomes(
    outcomes: Vec<vfsi_core::OpResult<Vec<u8>>>,
) -> vfsi_core::VResult<ReadManyResult> {
    let mut results = Vec::with_capacity(outcomes.len());
    let mut errors = ErrorMap::new();
    for (index, outcome) in outcomes.into_iter().enumerate() {
        match outcome {
            Ok(data) => results.push(Some(data)),
            Err(error) => {
                let cause = error.into_cause();
                if vfsi_core::transport_kind(&cause).is_some() {
                    return Err(IndexedError::at(index, cause));
                }
                results.push(None);
                errors.insert(index, cause);
            }
        }
    }
    Ok((results, errors))
}

const COPY_CHUNK_SIZE: usize = 16 * 1024 * 1024;

fn copy_fast_path_budget(configured_limit: usize) -> usize {
    configured_limit.min(COPY_CHUNK_SIZE)
}

fn collect_directory_results(
    fs: &mut dyn BindingBackend,
    path: &Path,
    max_entries: usize,
    max_path_bytes: usize,
    follow_final: bool,
) -> IoResult<Vec<VfAttrs>> {
    let mut budget = vfsi_core::internal::TraversalBudget::new(max_entries, max_path_bytes);
    if follow_final {
        fs.listdir_following_path(path, full_mask(), &mut budget)
    } else {
        fs.listdir_budgeted_impl(path, full_mask(), &mut budget, None)
    }
}

fn failure_state_name(state: vfsi_core::FailureState) -> &'static str {
    use vfsi_core::FailureState;
    match state {
        FailureState::NotAttempted => "not_attempted",
        FailureState::Failed => "failed",
        FailureState::Unknown => "unknown",
    }
}

fn set_copy_progress(
    value: &Bound<'_, pyo3::exceptions::PyBaseException>,
    state: vfsi_core::FailureState,
    confirmed: u64,
) -> PyResult<()> {
    value.setattr("failure_state", failure_state_name(state))?;
    if confirmed != 0 {
        value.setattr("bytes_written", confirmed)?;
    }
    Ok(())
}

fn invalid_copy_reply(index: usize, confirmed: u64, message: &'static str) -> PyResult<PyErr> {
    let error = to_py_err(
        vfsi_core::internal::errors::invalid_reply(message),
        None,
        Some(index),
    );
    Python::attach(|py| {
        set_copy_progress(error.value(py), vfsi_core::FailureState::Unknown, confirmed)
    })?;
    Ok(error)
}

fn record_copy_failure(
    errors: &mut ErrorMap,
    index: usize,
    error: vfsi_core::OpError,
    already_copied: u64,
    requested: Option<u64>,
) -> PyResult<()> {
    use vfsi_core::{FailureState, IoProgress};
    let (cause, mut state, progress) = error.into_parts();
    let partial = match progress {
        None => 0,
        Some(IoProgress::Write { bytes_written })
            if state != FailureState::NotAttempted
                && requested.is_none_or(|limit| bytes_written as u64 <= limit) =>
        {
            bytes_written as u64
        }
        Some(_) => {
            return Err(invalid_copy_reply(
                index,
                already_copied,
                "invalid copy progress",
            )?);
        }
    };
    let Some(confirmed) = already_copied.checked_add(partial) else {
        return Err(invalid_copy_reply(
            index,
            already_copied,
            "copy progress overflow",
        )?);
    };
    if confirmed != 0 && state == FailureState::NotAttempted {
        state = FailureState::Failed;
    }
    if state == FailureState::Unknown || vfsi_core::transport_kind(&cause).is_some() {
        let error = to_py_err(cause, None, Some(index));
        Python::attach(|py| set_copy_progress(error.value(py), state, confirmed))?;
        return Err(error);
    }
    errors.insert(index, cause);
    errors.copy_progress.insert(index, (state, confirmed));
    Ok(())
}

fn copy_error_with_completed(error: PyErr, copied: &[Option<u64>]) -> PyErr {
    let completed: Vec<_> = copied
        .iter()
        .enumerate()
        .filter_map(|(slot, count)| count.map(|count| (slot, count)))
        .collect();
    if !completed.is_empty() {
        Python::attach(|py| {
            let _ = error.value(py).setattr("_completed_copies", completed);
        });
    }
    error
}

fn copy_destination_parents_are_empty<'a>(
    fs: &mut dyn BindingBackend,
    destinations: impl Iterator<Item = &'a Path>,
) -> bool {
    let Some(parents) = destinations
        .map(|path| {
            let name = path
                .as_os_str()
                .as_encoded_bytes()
                .rsplit(|&byte| byte == b'/')
                .next()?;
            match name {
                b"" | b"." | b".." => None,
                _ => path.parent(),
            }
        })
        .collect::<Option<HashSet<_>>>()
    else {
        return false;
    };
    if parents.is_empty() {
        return false;
    }
    let parents: Vec<_> = parents.into_iter().collect();
    let mut has_entry = false;
    let result = fs.vlistdirs_impl(&parents, AttrMask::MODE, 1, false, &mut |_, _| {
        has_entry = true;
        false
    });
    // Only successful enumeration through EOF with no entries certifies
    // emptiness. A missing spelling in a nonempty directory proves nothing.
    result.is_ok() && !has_entry
}

fn copy_destination_boundaries(
    fs: &mut dyn BindingBackend,
    dests: &[PathBuf],
    active: &[usize],
) -> PyResult<Vec<usize>> {
    if active.len() < 2 {
        return Ok(vec![dests.len()]);
    }
    let paths: Vec<&Path> = active.iter().map(|&index| dests[index].as_path()).collect();
    let (attrs, errors) = attrs_many_impl(fs, &paths, AttrMask::identity(), true)
        .map_err(|error| to_py_indexed(remap_subset_error(error, active), None))?;
    let identities: Vec<_> = attrs
        .iter()
        .map(|attrs| attrs.as_ref().and_then(fs_obj_id))
        .collect();
    if attrs
        .iter()
        .zip(&identities)
        .any(|(attrs, identity)| attrs.is_some() && identity.is_none())
        || errors
            .values()
            .any(|error| error.kind() != std::io::ErrorKind::NotFound)
    {
        // A failed lookup or an existing object without identity may alias
        // any other destination. Keep the original order in separate waves.
        return Ok(active
            .iter()
            .copied()
            .skip(1)
            .chain([dests.len()])
            .collect());
    }
    let mut seen = HashSet::new();
    let mut ends = Vec::new();
    for (&index, identity) in active.iter().zip(identities) {
        // Missing names can select the same future object through a dangling
        // link or server-specific filename comparison rules.
        if !seen.insert(identity) {
            ends.push(index);
            seen.clear();
            seen.insert(identity);
        }
    }
    ends.push(dests.len());
    Ok(ends)
}

fn write_buffered_copies(
    fs: &mut dyn BindingBackend,
    dests: &[PathBuf],
    data: &mut [Option<Vec<u8>>],
    indices: std::ops::Range<usize>,
    copied: &mut [Option<u64>],
    errors: &mut ErrorMap,
) -> PyResult<()> {
    let (write_indices, ops): (Vec<_>, Vec<_>) = indices
        .filter_map(|index| {
            Some((
                index,
                WriteOp::at(
                    FileOperand::from_os_path(&dests[index]),
                    0,
                    data[index].take()?,
                )
                .with_creation()
                .with_truncate(),
            ))
        })
        .unzip();
    if ops.is_empty() {
        return Ok(());
    }
    let outcomes = fs
        .vwrite_impl(&ops.iter().map(WriteOp::borrowed).collect::<Vec<_>>())
        .map_err(|error| copy_error_with_completed(to_py_err(error, None, None), copied))?;
    if outcomes.len() != ops.len() {
        return Err(copy_error_with_completed(
            contract_error(
                "copy_many",
                format!(
                    "expected {} results, received {}",
                    ops.len(),
                    outcomes.len()
                ),
            ),
            copied,
        ));
    }
    // Every accepted WRITE has already run independently. Consume
    // each outcome once; an error index never makes its suffix safe
    // to resubmit with CREATE/TRUNCATE.
    let mut terminal_error = None;
    for ((&index, op), outcome) in write_indices.iter().zip(&ops).zip(outcomes) {
        match outcome {
            Ok(result) => {
                if let Err(error) = validate_write_result("copy_many", index, op, &result, false) {
                    terminal_error.get_or_insert(error);
                } else if result.bytes_written == op.data().len() {
                    copied[index] = Some(result.bytes_written as u64);
                } else {
                    errors.copy_progress.insert(
                        index,
                        (vfsi_core::FailureState::Failed, result.bytes_written as u64),
                    );
                    errors.insert(index, std::io::Error::from_raw_os_error(libc::EIO));
                }
            }
            Err(error) => {
                if let Err(error) =
                    record_copy_failure(errors, index, error, 0, Some(op.data().len() as u64))
                {
                    terminal_error.get_or_insert(error);
                }
            }
        }
    }
    match terminal_error {
        Some(error) => Err(copy_error_with_completed(error, copied)),
        None => Ok(()),
    }
}

fn mode_to_flags(mode: &str) -> PyResult<i32> {
    use libc::{O_APPEND, O_CREAT, O_EXCL, O_RDONLY, O_RDWR, O_TRUNC, O_WRONLY};
    // A valid mode has one action, at most one update marker, and at most
    // one text or binary marker. Validate before opening any batch member.
    if mode.len() > 3 || mode.bytes().filter(|c| matches!(c, b'b' | b't')).count() > 1 {
        return Err(PyValueError::new_err(format!(
            "unsupported file mode: {mode:?}"
        )));
    }
    let base: String = mode.chars().filter(|c| *c != 'b' && *c != 't').collect();
    match base.as_str() {
        "r" => Ok(O_RDONLY),
        "r+" => Ok(O_RDWR),
        "w" => Ok(O_WRONLY | O_CREAT | O_TRUNC),
        "w+" => Ok(O_RDWR | O_CREAT | O_TRUNC),
        "a" => Ok(O_WRONLY | O_CREAT | O_APPEND),
        "a+" => Ok(O_RDWR | O_CREAT | O_APPEND),
        "x" => Ok(O_WRONLY | O_CREAT | O_EXCL),
        "x+" => Ok(O_RDWR | O_CREAT | O_EXCL),
        _ => Err(PyValueError::new_err(format!(
            "unsupported file mode: {:?}",
            mode
        ))),
    }
}

// ---------------------------------------------------------------------------
// The PyO3 client
// ---------------------------------------------------------------------------

/// Mount discovery recipe and shared resolved filesystem configuration.
#[pyclass(frozen)]
#[derive(Clone)]
struct MountConfiguration {
    #[cfg(all(feature = "nfs", target_os = "linux"))]
    spec: vfsi_nfs::mount::NfsMount,
    #[cfg(all(feature = "nfs", target_os = "linux"))]
    resolved: std::sync::Arc<std::sync::OnceLock<vfsi_nfs::mount::NfsMount>>,
}

#[cfg(all(feature = "nfs", target_os = "linux"))]
#[pymethods]
impl MountConfiguration {
    #[getter]
    fn host(&self) -> &str {
        self.spec.host()
    }
    #[getter]
    fn root(&self) -> PathBuf {
        self.spec.root().to_path_buf()
    }
    #[getter]
    fn local_path(&self) -> PathBuf {
        self.spec.local_path().to_path_buf()
    }
    #[getter]
    fn minor_version(&self) -> u32 {
        self.spec.minor_version()
    }
    #[getter]
    fn read_only(&self) -> bool {
        self.spec.read_only()
    }
    #[getter]
    fn _local_identity_domain(&self) -> Option<(u64, u128)> {
        self.resolved.get()?.local_identity_domain()
    }
}

#[cfg(feature = "nfs")]
#[pyfunction]
fn discover_mount(py: Python<'_>, path: PathBuf) -> PyResult<MountConfiguration> {
    #[cfg(all(feature = "nfs", target_os = "linux"))]
    {
        py.detach(|| {
            vfsi_nfs::mount::NfsMount::discover(&path)
                .map(|spec| MountConfiguration {
                    spec,
                    resolved: Default::default(),
                })
                .map_err(|error| mount_error(error, &path))
        })
    }
    #[cfg(not(all(feature = "nfs", target_os = "linux")))]
    {
        let _ = (py, path);
        Err(PyNotImplementedError::new_err(
            "NFS mount discovery requires Linux and the NFS backend",
        ))
    }
}

#[cfg(all(feature = "nfs", target_os = "linux"))]
fn mount_error(error: std::io::Error, path: &Path) -> PyErr {
    to_py_err(error, Some(path), None)
}

// Snapshots must remain available even while the backend is blocked in an RPC.
#[cfg(feature = "nfs")]
#[pyclass(frozen)]
#[derive(Default, Clone)]
struct NfsMetrics(vfsi_nfs::telemetry::Telemetry);

#[cfg(feature = "nfs")]
#[pymethods]
impl NfsMetrics {
    fn snapshot(&self) -> HashMap<&'static str, u64> {
        let stats = self.0.snapshot();
        HashMap::from([
            ("rpc_calls", stats.calls),
            ("operations", stats.operations),
            ("max_operations", stats.max_operations),
            ("request_bytes", stats.request_bytes),
            ("rpc_nanos", stats.rpc_nanos),
            ("transport_errors", stats.transport_errors),
            ("nfs_errors", stats.nfs_errors),
            ("permission_errors", self.0.permission_errors()),
            ("reconnect_attempts", self.0.reconnect_attempts()),
        ])
    }
}

#[cfg(all(feature = "nfs", target_os = "linux"))]
#[pyclass(frozen)]
struct NativeReadCache(vfsi_cache::integration::Engine);

#[cfg(all(feature = "nfs", target_os = "linux"))]
#[pymethods]
impl NativeReadCache {
    #[new]
    fn new(py: Python<'_>, directory: PathBuf, max_bytes: u64, block_size: u64) -> PyResult<Self> {
        py.detach(move || {
            vfsi_cache::Cache::builder()
                .directory(directory)
                .max_disk_bytes(max_bytes)
                .block_size(block_size)
                .consistency(vfsi_cache::Consistency::CloseToOpen)
                .nfs_engine()
                .map(Self)
                .map_err(|e| to_py_err(e, None, None))
        })
    }
    fn evict(&self, fs_id: u128, file_id: u64) {
        self.0.evict(Some(vfsi_core::FsObjId::new(fs_id, file_id)));
    }
    fn clear(&self) {
        self.0.evict(None);
    }
    fn stats(&self) -> HashMap<&'static str, u64> {
        let s = self.0.stats();
        HashMap::from([
            ("hits", s.hits),
            ("hit_bytes", s.hit_bytes),
            ("validations", s.validations),
            ("source_reads", s.source_reads),
            ("source_bytes", s.source_bytes),
            ("disk_bytes", s.disk_bytes),
            ("objects", s.objects),
            ("stored_bytes", s.stored_bytes),
            ("scan_bypasses", s.scan_bypasses),
            ("evictions", s.evictions),
            ("errors", s.errors),
            ("missing_evidence", s.missing_evidence),
            ("busy_store", s.busy_store as u64),
        ])
    }
}

/// One vectorized filesystem client behind a mutex.
#[pyclass]
struct NfsClient {
    // Always take this lease before the backend mutex. A shared lease pins
    // the entire open table while the planner releases the backend mutex.
    #[cfg(all(feature = "nfs", target_os = "linux"))]
    leases: std::sync::RwLock<()>,
    #[cfg(all(feature = "nfs", target_os = "linux"))]
    cache: std::sync::OnceLock<vfsi_nfs::nfs::cache::Session>,
    owner_pid: u32,
    fs: Mutex<Option<Box<dyn BindingBackend + Send>>>,
    // Updated only while holding fs, including descriptor reuse and cleanup.
    append_fds: Mutex<HashSet<i64>>,
    read_all_max_total_bytes: usize,
    directory_max_entries: usize,
    directory_max_path_bytes: usize,
    walk_max_depth: usize,
}

impl Drop for NfsClient {
    fn drop(&mut self) {
        if self.owner_pid != std::process::id() {
            // Dropping a session after fork would tear down the parent's
            // connection. Exclusive access to the mutex storage lets us
            // detach it without acquiring a lock inherited from the parent.
            let backend = self
                .fs
                .get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            std::mem::forget(backend);
        }
    }
}

impl NfsClient {
    fn remember_open_flags(
        &self,
        descriptors: impl IntoIterator<Item = (i64, i32)>,
    ) -> PyResult<()> {
        let mut append = self.append_fds.lock().map_err(lock_err)?;
        for (fd, flags) in descriptors {
            if flags & libc::O_APPEND != 0 {
                append.insert(fd);
            } else {
                append.remove(&fd);
            }
        }
        Ok(())
    }

    fn forget_closed(&self, descriptors: impl IntoIterator<Item = i64>) -> PyResult<()> {
        let mut append = self.append_fds.lock().map_err(lock_err)?;
        for fd in descriptors {
            #[cfg(all(feature = "nfs", target_os = "linux"))]
            if let Some(c) = self.cache.get() {
                c.forget([fd as i32]);
            }
            append.remove(&fd);
        }
        Ok(())
    }

    fn check_process(&self) -> PyResult<()> {
        if self.owner_pid != std::process::id() {
            return Err(PyConnectionError::new_err(
                "native client belongs to the parent process",
            ));
        }
        Ok(())
    }

    fn take_backend(&self) -> PyResult<Option<Box<dyn BindingBackend + Send>>> {
        let mut fs = self.fs.lock().map_err(lock_err)?;
        self.append_fds.lock().map_err(lock_err)?.clear();
        Ok(fs.take())
    }

    fn set_one_attr(&self, py: Python<'_>, attr: VfAttrs, path: Option<PathBuf>) -> PyResult<()> {
        self.with_fs(py, move |fs| {
            vfsi_core::internal::collect_vec_result(
                fs.vsetattrs_raw_impl(std::slice::from_ref(&attr)),
                1,
            )
            .map(|_| ())
            .map_err(|e| to_py_err(e.into_cause(), path.as_deref(), None))
        })
    }

    fn with_mutation<T: Send>(
        &self,
        py: Python<'_>,
        _mutating: bool,
        op: impl FnOnce(&mut (dyn BindingBackend + Send)) -> PyResult<T> + Send,
    ) -> PyResult<T> {
        self.with_open(py, _mutating, move |fs| op(fs).map(|value| move || value))
    }

    fn with_open<T: Send, Finish: FnOnce() -> T + Send>(
        &self,
        py: Python<'_>,
        _mutating: bool,
        op: impl FnOnce(&mut (dyn BindingBackend + Send)) -> PyResult<Finish> + Send,
    ) -> PyResult<T> {
        self.check_process()?;
        #[cfg(all(feature = "nfs", target_os = "linux"))]
        let guard = self
            .cache
            .get()
            .filter(|_| _mutating)
            .map(|c| c.engine.fence(None));
        let result = self.with_fs_then(py, op);
        #[cfg(all(feature = "nfs", target_os = "linux"))]
        if let Some(guard) = guard {
            // Inspect errors after releasing the backend lock. A definite
            // rejection must not permanently disable admissions.
            let uncertain = result.as_ref().is_err_and(|error| {
                let value = error.value(py);
                error.is_instance_of::<PyConnectionError>(py)
                    || error.is_instance_of::<pyo3::exceptions::PyTimeoutError>(py)
                    || value.getattr("transport_kind").is_ok()
                    || value
                        .getattr("failure_state")
                        .and_then(|v| v.extract::<String>())
                        .is_ok_and(|state| state == "unknown")
            });
            guard.resolve(true, uncertain);
        }
        result
    }

    /// Run Rust-only client work without keeping the Python interpreter
    /// attached. This is required for blocking network I/O and also prevents
    /// deadlocks when another Python thread is waiting on the client mutex.
    fn with_fs<T, F>(&self, py: Python<'_>, operation: F) -> PyResult<T>
    where
        T: Send,
        F: FnOnce(&mut (dyn BindingBackend + Send)) -> PyResult<T> + Send,
    {
        self.with_fs_then(py, move |fs| operation(fs).map(|value| move || value))
    }

    // Keep the descriptor lease through admission, but release the connection
    // before any local file creation, eviction or store I/O.
    fn with_fs_then<T: Send, Finish: FnOnce() -> T + Send>(
        &self,
        py: Python<'_>,
        operation: impl FnOnce(&mut (dyn BindingBackend + Send)) -> PyResult<Finish> + Send,
    ) -> PyResult<T> {
        self.check_process()?;
        py.detach(|| {
            #[cfg(all(feature = "nfs", target_os = "linux"))]
            let _lease = self.leases.write().map_err(lock_err)?;
            let mut guard = self.fs.lock().map_err(lock_err)?;
            let fs = guard
                .as_deref_mut()
                .ok_or_else(|| PyValueError::new_err("native client is closed"))?;
            let finish = operation(fs)?;
            drop(guard);
            Ok(finish())
        })
    }
}

impl NfsClient {
    fn check_open_signals(&self, py: Python<'_>, descriptors: &[i64]) -> PyResult<()> {
        // A Python signal handler can reenter the client. Run it after releasing
        // the backend lock, while this call still owns the unpublished handles.
        let Err(interrupted) = py.check_signals() else {
            return Ok(());
        };
        Err(self.abort_open_setup(py, descriptors, interrupted))
    }

    fn abort_open_setup(&self, py: Python<'_>, descriptors: &[i64], error: PyErr) -> PyErr {
        let cleanup = self.with_fs(py, |fs| {
            let files = descriptors
                .iter()
                .map(|&fd| file_operand_from_fd(fd))
                .collect::<PyResult<Vec<_>>>()?;
            let closed = fs.vclose_owned_impl(files);
            self.forget_closed(descriptors.iter().copied())?;
            vfsi_core::internal::collect_vec_result(closed, descriptors.len())
                .map(|_| ())
                .map_err(|error| to_py_err(error.into_cause(), None, None))
        });
        if let Err(cleanup) = cleanup {
            error.set_cause(py, Some(cleanup));
        }
        error
    }

    fn open_with_flags(
        &self,
        py: Python<'_>,
        path: PathBuf,
        flags: i32,
        permissions: Option<u32>,
        _bypass: bool,
    ) -> PyResult<i64> {
        let fd = self.with_open(
            py,
            flags & (libc::O_CREAT | libc::O_TRUNC) != 0,
            move |fs| {
                let permissions = permissions.unwrap_or_else(|| {
                    if fs.smb_dialect().is_some() {
                        0o666
                    } else {
                        0o644
                    }
                });
                let f = fs
                    .open_raw_impl(&path, flags, permissions)
                    .map_err(|e| to_py_err(e, Some(path.as_path()), None))?;
                let fd = descriptor("open", &f)?;
                #[cfg(all(feature = "nfs", target_os = "linux"))]
                let pending = self
                    .cache
                    .get()
                    .and_then(|c| c.prepare(fs, std::slice::from_ref(&f), &[flags], _bypass));
                self.remember_open_flags([(fd, flags)])?;
                Ok(move || {
                    #[cfg(all(feature = "nfs", target_os = "linux"))]
                    if let Some(finish) = pending {
                        finish()
                    }
                    fd
                })
            },
        )?;
        self.check_open_signals(py, &[fd])?;
        Ok(fd)
    }

    fn open_many_with_flags(
        &self,
        py: Python<'_>,
        paths: Vec<PathBuf>,
        flags: Vec<i32>,
        _bypass: bool,
    ) -> PyResult<Vec<i64>> {
        let descriptors = self.with_open(
            py,
            flags
                .iter()
                .any(|f| f & (libc::O_CREAT | libc::O_TRUNC) != 0),
            move |fs| {
                let permissions = if fs.smb_dialect().is_some() {
                    0o666
                } else {
                    0o644
                };
                let modes: Vec<u32> = vec![permissions; paths.len()];
                let refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
                let files = vfsi_sync::backend::helpers::open_raw_batch(fs, &refs, &flags, &modes)
                    .map_err(|e| map_err_with_path(e, &paths))?;
                if files.len() != paths.len() {
                    return Err(contract_error(
                        "open_many",
                        format!("expected {} results, received {}", paths.len(), files.len()),
                    ));
                }
                #[cfg(all(feature = "nfs", target_os = "linux"))]
                let pending = self
                    .cache
                    .get()
                    .and_then(|c| c.prepare(fs, &files, &flags, _bypass));
                let descriptors = files
                    .into_iter()
                    .map(|file| descriptor("open_many", &file))
                    .collect::<PyResult<Vec<_>>>()?;
                self.remember_open_flags(descriptors.iter().copied().zip(flags))?;
                Ok(move || {
                    #[cfg(all(feature = "nfs", target_os = "linux"))]
                    if let Some(finish) = pending {
                        finish()
                    }
                    descriptors
                })
            },
        )?;
        self.check_open_signals(py, &descriptors)?;
        Ok(descriptors)
    }

    fn remove_paths(
        &self,
        py: Python<'_>,
        paths: Vec<PathBuf>,
        directories: Option<bool>,
    ) -> PyResult<()> {
        let files: Vec<FileOperand> = paths
            .iter()
            .map(|path| FileOperand::from_os_path(path.as_path()))
            .collect();
        self.with_mutation(py, true, move |fs| {
            let results = match directories {
                Some(expected) => fs.remove_typed(&files, expected),
                None => fs.vremove_impl(&files),
            };
            check_namespace_outcomes("remove_many", paths.iter().map(PathBuf::as_path), results)
        })
    }

    fn vector_writes(
        &self,
        py: Python<'_>,
        fds: Vec<i64>,
        offsets: Option<Vec<u64>>,
        datas: Vec<Vec<u8>>,
    ) -> PyResult<Vec<vfsi_core::OpResult<WriteOutput>>> {
        if fds.len() != datas.len()
            || offsets
                .as_ref()
                .is_some_and(|offsets| offsets.len() != fds.len())
        {
            return Err(PyValueError::new_err(
                "fds, offsets, and datas must have equal lengths",
            ));
        }
        let ops: Vec<_> = fds
            .into_iter()
            .zip(datas)
            .enumerate()
            .map(|(index, (fd, data))| {
                Ok(WriteOp::new(
                    file_operand_from_fd(fd)?,
                    offsets
                        .as_ref()
                        .map_or(VfOffset::Cur, |offsets| VfOffset::At(offsets[index])),
                    data,
                ))
            })
            .collect::<PyResult<_>>()?;
        self.with_fs(py, move |fs| {
            let append = self.append_fds.lock().map_err(lock_err)?;
            let is_append = |op: &WriteOp| {
                append.contains(&(op.file().fd().expect("validated descriptor") as i64))
            };
            let admitted = |op: &WriteOp| offsets.is_some() || is_append(op);
            let requests: Vec<_> = ops
                .iter()
                .filter(|op| admitted(op))
                .map(WriteOp::borrowed)
                .collect();
            let outcomes = if requests.is_empty() {
                Vec::new()
            } else {
                fs.vwrite_impl(&requests)
                    .map_err(|error| to_py_err(error, None, None))?
            };
            let invalid_count = outcomes.len() != requests.len();
            let mut outcomes = outcomes.into_iter();
            Ok(ops
                .iter()
                .enumerate()
                .map(|(index, op)| {
                    if !admitted(op) {
                        return Err(vfsi_core::OpError::not_attempted(
                            std::io::Error::from_raw_os_error(libc::EBADF),
                        ));
                    }
                    if invalid_count {
                        return Err(vfsi_core::OpError::unknown(
                            vfsi_core::internal::errors::invalid_reply(
                                "invalid write outcome count",
                            ),
                            None,
                        ));
                    }
                    match outcomes.next().expect("validated write outcome count") {
                        Ok(write) => {
                            if validate_write_result("pwritev", index, op, &write, is_append(op))
                                .is_err()
                            {
                                return Err(vfsi_core::OpError::unknown(
                                    vfsi_core::internal::errors::invalid_reply(
                                        "invalid write completion",
                                    ),
                                    None,
                                ));
                            }
                            Ok(write)
                        }
                        Err(error) if valid_write_failure(&error, op, is_append(op)) => Err(error),
                        Err(_) => Err(vfsi_core::OpError::unknown(
                            vfsi_core::internal::errors::invalid_reply(
                                "invalid write failure progress",
                            ),
                            None,
                        )),
                    }
                })
                .collect())
        })
    }

    #[cfg(all(feature = "nfs", target_os = "linux"))]
    fn cached_reads(
        &self,
        py: Python<'_>,
        cache: &vfsi_nfs::nfs::cache::Session,
        ops: &[ReadOp],
    ) -> PyResult<Vec<vfsi_core::OpResult<ReadOutput>>> {
        self.check_process()?;
        py.detach(|| {
            let _lease = self.leases.read().map_err(lock_err)?;
            if self.fs.lock().map_err(lock_err)?.is_none() {
                return Err(PyValueError::new_err("native client is closed"));
            }
            cache
                .read(ops, usize::MAX, |batch| {
                    let mut fs = self
                        .fs
                        .lock()
                        .map_err(|_| std::io::Error::other("poisoned NFS client"))?;
                    fs.as_deref_mut()
                        .ok_or_else(|| std::io::Error::other("closed NFS client"))?
                        .vread_impl(batch)
                })
                .map_err(|error| to_py_err(error, None, None))
        })
    }

    fn positioned_reads(
        &self,
        py: Python<'_>,
        fds: Vec<i64>,
        offsets: Vec<u64>,
        lengths: Vec<usize>,
    ) -> PyResult<Vec<vfsi_core::OpResult<ReadOutput>>> {
        if fds.len() != offsets.len() || fds.len() != lengths.len() {
            return Err(PyValueError::new_err(
                "fds, offsets, and lengths must have equal lengths",
            ));
        }
        let ops: Vec<_> = fds
            .into_iter()
            .zip(offsets)
            .zip(lengths)
            .map(|((fd, offset), length)| Ok(ReadOp::at(file_operand_from_fd(fd)?, offset, length)))
            .collect::<PyResult<_>>()?;
        let direct = || {
            self.with_fs(py, |fs| {
                fs.vread_impl(&ops)
                    .map_err(|error| to_py_err(error, None, None))
            })
        };
        #[cfg(all(feature = "nfs", target_os = "linux"))]
        let outcomes = if let Some(c) = self.cache.get() {
            self.cached_reads(py, c, &ops)?
        } else {
            direct()?
        };
        #[cfg(not(all(feature = "nfs", target_os = "linux")))]
        let outcomes = direct()?;
        if outcomes.len() != ops.len() {
            return Ok(ops
                .iter()
                .map(|_| {
                    Err(vfsi_core::OpError::unknown(
                        vfsi_core::internal::errors::invalid_reply("invalid read outcome count"),
                        None,
                    ))
                })
                .collect());
        }
        Ok(outcomes
            .into_iter()
            .enumerate()
            .map(|(index, outcome)| match outcome {
                Ok(read)
                    if validate_read_completion("preadv", index, &ops[index], &read).is_ok()
                        && (ops[index].length == 0 || !read.data.is_empty() || read.eof) =>
                {
                    Ok(read)
                }
                Ok(_) => Err(vfsi_core::OpError::unknown(
                    vfsi_core::internal::errors::invalid_reply("invalid read completion"),
                    None,
                )),
                Err(error) if valid_read_failure(&error, &ops[index]) => Err(error),
                Err(_) => Err(vfsi_core::OpError::unknown(
                    vfsi_core::internal::errors::invalid_reply("invalid read failure progress"),
                    None,
                )),
            })
            .collect())
    }
}
#[pymethods]
impl NfsClient {
    #[cfg(all(feature = "nfs", target_os = "linux"))]
    fn _attach_cache(&self, py: Python<'_>, cache: &NativeReadCache) -> PyResult<()> {
        self.with_fs(py, |fs| {
            if self.cache.get().is_some() || !fs.attach_read_cache(cache.0.clone()) {
                return Err(PyValueError::new_err("cache requires a fresh NFS client"));
            }
            self.cache
                .set(vfsi_nfs::nfs::cache::Session::new(cache.0.clone()))
                .map_err(|_| PyValueError::new_err("already configured"))
        })
    }

    /// Connect to an NFS server (`backend="nfs"`, default), an SMB2/3 share
    /// (`backend="smb"`), or a local directory (`backend="dummy"`).
    #[new]
    #[pyo3(signature = (host, backend="nfs", root=None, compound_size_limit=None, minor_version=None, share=None, username="", password="", domain="", connect_timeout=10.0, request_timeout=5.0, read_all_max_total_bytes=16777216, directory_max_entries=100000, directory_max_path_bytes=16777216, walk_max_depth=128, auth=None, service_principal=None, mount_config=None, auto_reconnect=true, seaweed_options=None))]
    #[allow(clippy::too_many_arguments)]
    fn new(
        py: Python<'_>,
        host: &str,
        backend: &str,
        root: Option<PathBuf>,
        compound_size_limit: Option<usize>,
        minor_version: Option<u32>,
        share: Option<&str>,
        username: &str,
        password: &str,
        domain: &str,
        connect_timeout: f64,
        request_timeout: f64,
        read_all_max_total_bytes: usize,
        directory_max_entries: usize,
        directory_max_path_bytes: usize,
        walk_max_depth: usize,
        auth: Option<&str>,
        service_principal: Option<String>,
        mount_config: Option<Py<MountConfiguration>>,
        auto_reconnect: bool,
        seaweed_options: Option<Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        if seaweed_options.is_some() && backend != "seaweedfs" {
            return Err(PyValueError::new_err(
                "seaweed_options require backend='seaweedfs'",
            ));
        }
        #[cfg(feature = "seaweedfs")]
        let seaweed_options = seaweed_options
            .map(|value| value.extract::<seaweed::Options>())
            .transpose()?;
        checked_depth(walk_max_depth)?;
        let mount_config = mount_config.map(|config| config.borrow(py).clone());
        if mount_config.is_some() && (backend != "nfs" || root.is_some()) {
            return Err(PyValueError::new_err(
                "mount configuration requires backend='nfs' and no native root override",
            ));
        }
        let connect_timeout = Duration::try_from_secs_f64(connect_timeout)
            .map_err(|_| PyValueError::new_err("connect_timeout must be finite and positive"))?;
        let request_timeout = Duration::try_from_secs_f64(request_timeout)
            .map_err(|_| PyValueError::new_err("request_timeout must be finite and positive"))?;
        if connect_timeout.is_zero() || request_timeout.is_zero() {
            return Err(PyValueError::new_err("timeouts must be positive"));
        }
        // Each protocol extension enables only its own backend. Keep the
        // stable constructor ABI shared while allowing cfg-disabled arguments.
        let _ = (
            host,
            &root,
            compound_size_limit,
            minor_version,
            share,
            username,
            password,
            domain,
            &auth,
            &service_principal,
            &mount_config,
            auto_reconnect,
        );
        let fs = py.detach(|| -> PyResult<Box<dyn BindingBackend + Send>> {
            match backend {
                #[cfg(feature = "nfs")]
                "nfs" => {
                    let auth = auth.ok_or_else(|| {
                        PyValueError::new_err(
                            "auth must be explicitly set to 'auth_sys', 'krb5', or 'krb5i'",
                        )
                    })?;
                    if minor_version.is_some_and(|version| !matches!(version, 1 | 2)) {
                        return Err(PyValueError::new_err("minor_version must be 1, 2, or None"));
                    }
                    let nfs_authentication = match auth {
                        "auth_sys" => NfsAuth::AuthSys,
                        #[cfg(feature = "nfs-rpcsec-gss")]
                        "krb5" => NfsAuth::RpcsecGss {
                            service_principal: service_principal.clone(),
                            protection: RpcsecGssProtection::Auth,
                        },
                        #[cfg(feature = "nfs-rpcsec-gss")]
                        "krb5i" => NfsAuth::RpcsecGss {
                            service_principal: service_principal.clone(),
                            protection: RpcsecGssProtection::Integrity,
                        },
                        #[cfg(not(feature = "nfs-rpcsec-gss"))]
                        "krb5" | "krb5i" => {
                            return Err(PyNotImplementedError::new_err(
                                "this extension was built without RPCSEC_GSS support",
                            ));
                        }
                        other => {
                            return Err(PyValueError::new_err(format!(
                                "auth must be 'auth_sys', 'krb5', or 'krb5i', got {other:?}"
                            )));
                        }
                    };
                    #[cfg(target_os = "linux")]
                    let base = if let Some(config) = &mount_config {
                        if host != config.spec.host() {
                            return Err(PyValueError::new_err(
                                "host conflicts with discovered mount",
                            ));
                        }
                        NfsClientBuilder::from_mount_config(
                            config.resolved.get().unwrap_or(&config.spec).clone(),
                        )
                        .map_err(|error| mount_error(error, config.spec.local_path()))?
                    } else {
                        NfsClientBuilder::new(host)
                    };
                    #[cfg(not(target_os = "linux"))]
                    let base = NfsClientBuilder::new(host);
                    let mut builder = base
                        .connect_timeout(connect_timeout)
                        .request_timeout(request_timeout)
                        .auto_reconnect(auto_reconnect)
                        .pin_server_owner()
                        .authentication(nfs_authentication);
                    if let Some(root) = root {
                        builder = builder.root(root);
                    }
                    if minor_version.is_some() {
                        builder = builder.minor_version(minor_version);
                    }
                    if let Some(limit) = compound_size_limit {
                        builder = builder.max_compound_bytes(limit);
                    }
                    let nfs = builder.connect().map_err(|e| {
                        #[cfg(target_os = "linux")]
                        if let Some(config) = &mount_config {
                            return mount_error(e, config.spec.local_path());
                        }
                        to_py_err(e, Some(Path::new(host)), None)
                    })?;
                    #[cfg(target_os = "linux")]
                    if let Some(config) = &mount_config {
                        config.resolved.get_or_init(|| {
                            nfs.resolved_mount().expect("mount connection is resolved")
                        });
                    }
                    Ok(Box::new(nfs))
                }
                #[cfg(feature = "seaweedfs")]
                "seaweedfs" => {
                    if share.is_some()
                        || !username.is_empty()
                        || !password.is_empty()
                        || !domain.is_empty()
                        || minor_version.is_some()
                        || compound_size_limit.is_some()
                        || root.is_some()
                        || service_principal.is_some()
                        || !matches!(auth, None | Some("auth_sys"))
                    {
                        return Err(PyValueError::new_err(
                            "unsupported SeaweedFS connection options",
                        ));
                    }
                    let opts = seaweed_options
                        .ok_or_else(|| PyValueError::new_err("missing SeaweedFS configuration"))?;
                    let backend = opts
                        .connect(host, request_timeout)
                        .map_err(|e| to_py_err(e, Some(Path::new(host)), None))?;
                    Ok(Box::new(backend))
                }
                #[cfg(feature = "smb")]
                "smb" => {
                    if compound_size_limit.is_some() || minor_version.is_some() {
                        return Err(PyValueError::new_err(
                            "compound_size_limit and minor_version are NFS-only",
                        ));
                    }
                    let share = share.filter(|share| !share.is_empty()).ok_or_else(|| {
                        PyValueError::new_err("share is required for backend=\"smb\"")
                    })?;
                    let mut options =
                        SmbConnectOptions::default().with_auto_reconnect(auto_reconnect);
                    options.connect_timeout = connect_timeout;
                    options.request_timeout = request_timeout;
                    Ok(Box::new(
                        SmbVecFs::connect_with_options(
                            host, share, username, password, domain, options,
                        )
                        .map_err(|e| to_py_err(e, Some(Path::new(host)), None))?,
                    ))
                }
                #[cfg(feature = "dummy")]
                "dummy" => {
                    let root_path = match root {
                        Some(r) => r,
                        None => std::env::temp_dir().join(format!(
                            "vfsi_dummy_{}_{}",
                            std::process::id(),
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_nanos())
                                .unwrap_or(0)
                        )),
                    };
                    if root_path.exists() && !root_path.is_dir() {
                        return Err(PyValueError::new_err(format!(
                            "dummy root exists and is not a directory: {}",
                            root_path.display()
                        )));
                    }
                    std::fs::create_dir_all(&root_path)
                        .map_err(|e| PyOSError::new_err(format!("create dummy root: {}", e)))?;
                    Ok(Box::new(
                        vfsi_posix::backend(root_path)
                            .map_err(|error| PyOSError::new_err(error.to_string()))?,
                    ))
                }
                other => Err(PyValueError::new_err(format!("unknown backend: {other:?}"))),
            }
        })?;
        Ok(NfsClient {
            #[cfg(all(feature = "nfs", target_os = "linux"))]
            leases: Default::default(),
            #[cfg(all(feature = "nfs", target_os = "linux"))]
            cache: Default::default(),
            owner_pid: std::process::id(),
            fs: Mutex::new(Some(fs)),
            append_fds: Mutex::new(HashSet::new()),
            read_all_max_total_bytes,
            directory_max_entries,
            directory_max_path_bytes,
            walk_max_depth,
        })
    }

    /// Release all descriptors and the network session without holding the
    /// Python interpreter lock. A cleanup error is reported once. The client
    /// is closed even if shutdown fails.
    fn shutdown(&self, py: Python<'_>) -> PyResult<()> {
        self.check_process()?;
        py.detach(|| {
            #[cfg(all(feature = "nfs", target_os = "linux"))]
            let _lease = self.leases.write().map_err(lock_err)?;
            if let Some(fs) = self.take_backend()? {
                fs.shutdown_backend()
                    .map_err(|error| to_py_err(error, None, None))?;
            }
            Ok(())
        })
    }

    /// Preserve an inherited client until child exit without locking or
    /// dropping it. Parent threads may have held its locks at fork, and
    /// protocol cleanup would affect the parent's live connection.
    fn _abandon_after_fork(slf: Py<Self>) {
        std::mem::forget(slf);
    }

    #[cfg(feature = "nfs")]
    fn _enable_metrics(
        &self,
        py: Python<'_>,
        previous: Option<&NfsMetrics>,
    ) -> PyResult<NfsMetrics> {
        let metrics = previous.cloned().unwrap_or_default();
        self.with_fs(py, |fs| {
            fs.attach_metrics(metrics.0.clone());
            Ok(metrics)
        })
    }

    /// Negotiated NFS minor version, or None for the dummy backend.
    // The erased multi-protocol VectorBackend object cannot use a concrete backend's
    // extension trait; this protocol query is intentional at this seam.
    fn minor_version(&self, py: Python<'_>) -> PyResult<Option<u32>> {
        self.with_fs(py, |fs| Ok(fs.nfs_minorversion()))
    }

    /// File ID namespace for NFS session replacement in the shared adapter.
    fn _nfs_server_identity(&self, py: Python<'_>) -> PyResult<Option<(Py<PyBytes>, Py<PyBytes>)>> {
        let identity = self.with_fs(py, |fs| {
            Ok(fs
                .nfs_server_identity()
                .map(|(scope, owner)| (scope.to_vec(), owner.to_vec())))
        })?;
        Ok(identity.map(|(scope, owner)| {
            (
                PyBytes::new(py, &scope).unbind(),
                PyBytes::new(py, &owner).unbind(),
            )
        }))
    }

    /// Negotiated SMB dialect revision, or None for non-SMB backends.
    fn smb_dialect(&self, py: Python<'_>) -> PyResult<Option<u16>> {
        self.with_fs(py, |fs| Ok(fs.smb_dialect()))
    }

    /// Maximum READ operations this server safely accepts in one compound.
    fn max_reads_per_compound(&self, py: Python<'_>) -> PyResult<usize> {
        self.with_fs(py, |fs| Ok(fs.max_reads_per_compound()))
    }

    /// Current backend capability bitset (see CAP_SERVER_COPY).
    fn capabilities(&self, py: Python<'_>) -> PyResult<u64> {
        self.with_fs(py, |fs| Ok(fs.capabilities().bits()))
    }

    /// Whether the connected backend currently supports server-side copy.
    fn server_copy_enabled(&self, py: Python<'_>) -> PyResult<bool> {
        self.with_fs(py, |fs| {
            Ok(fs.capabilities().contains(Capabilities::SERVER_COPY))
        })
    }

    // -- single-op ------------------------------------------------------------------

    /// Stat `path` (follows symlinks), returning an attribute dict.
    fn stat(&self, py: Python<'_>, path: PathBuf) -> PyResult<Py<PyDict>> {
        let mut a = VfAttrs {
            file: FileOperand::from_os_path(&path),
            masks: full_mask(),
            ..VfAttrs::default()
        };
        let a = self.with_fs(py, move |fs| {
            vfsi_core::internal::collect_vec_result(
                fs.vgetattrs_impl(std::slice::from_mut(&mut a)),
                1,
            )
            .map_err(|e| to_py_err(e.into_cause(), Some(path.as_path()), None))?;
            Ok(a)
        })?;
        attrs_to_dict(py, &a)
    }

    /// lstat `path` (does not follow symlinks).
    fn lstat(&self, py: Python<'_>, path: PathBuf) -> PyResult<Py<PyDict>> {
        let mut a = VfAttrs {
            file: FileOperand::from_os_path(&path),
            masks: full_mask(),
            ..VfAttrs::default()
        };
        let a = self.with_fs(py, move |fs| {
            vfsi_core::internal::collect_vec_result(
                fs.vgetattrs_nofollow_impl(std::slice::from_mut(&mut a)),
                1,
            )
            .map_err(|e| to_py_err(e.into_cause(), Some(path.as_path()), None))?;
            Ok(a)
        })?;
        attrs_to_dict(py, &a)
    }

    fn exists(&self, py: Python<'_>, path: PathBuf) -> PyResult<bool> {
        Ok(self.exists_many(py, vec![path])?[0])
    }

    /// Open a file; returns the backend descriptor (an int).
    #[pyo3(signature = (path, mode, *, permissions=None, _defer_truncate=false, _bypass=false))]
    fn open(
        &self,
        py: Python<'_>,
        path: PathBuf,
        mode: &str,
        permissions: Option<u32>,
        _defer_truncate: bool,
        _bypass: bool,
    ) -> PyResult<i64> {
        let mut flags = mode_to_flags(mode)?;
        if _defer_truncate {
            flags &= !libc::O_TRUNC;
        }
        self.open_with_flags(py, path, flags, permissions, _bypass)
    }

    fn _open_nonblocking(&self, py: Python<'_>, path: PathBuf) -> PyResult<i64> {
        self.open_with_flags(py, path, libc::O_RDONLY | libc::O_NONBLOCK, None, true)
    }

    /// Open a write destination without truncating or waiting for a FIFO peer.
    fn _open_nonblocking_write(&self, py: Python<'_>, path: PathBuf) -> PyResult<i64> {
        self.open_with_flags(
            py,
            path,
            libc::O_WRONLY | libc::O_CREAT | libc::O_NONBLOCK,
            None,
            true,
        )
    }

    fn close(&self, py: Python<'_>, fd: i64) -> PyResult<()> {
        self.with_fs(py, move |fs| {
            let file = file_operand_from_fd(fd)?;
            #[cfg(all(feature = "nfs", target_os = "linux"))]
            if let Some(c) = self.cache.get() {
                c.forget([fd as i32]);
            }
            fs.close_impl(&file).map_err(|e| to_py_err(e, None, None))?;
            self.forget_closed([fd])
        })
    }

    /// Read `length` bytes at the descriptor's current position (advances it).
    fn read(&self, py: Python<'_>, fd: i64, length: usize) -> PyResult<Vec<u8>> {
        self.with_fs(py, move |fs| {
            let op = ReadOp::new(file_operand_from_fd(fd)?, VfOffset::Cur, length);
            let outcomes = fs.vread_impl(std::slice::from_ref(&op));
            Ok(one_read_result("read", &op, outcomes)?.data)
        })
    }

    /// Write `data` at the descriptor's current position (advances it).
    fn write(&self, py: Python<'_>, fd: i64, data: Vec<u8>) -> PyResult<usize> {
        self.with_fs(py, move |fs| {
            let op = WriteOp::new(file_operand_from_fd(fd)?, VfOffset::Cur, data);
            let w = fs.vwrite_impl(std::slice::from_ref(&op.borrowed()));
            Ok(one_write_result("write", &op, w, false)?.bytes_written)
        })
    }

    /// Write at the descriptor's current position and return
    /// `(written, resulting_position)`. For O_APPEND descriptors the backend
    /// resolves EOF before issuing a positional write. This is not atomic
    /// across NFS sessions or clients; callers must serialize writers.
    fn write_positioned(&self, py: Python<'_>, fd: i64, data: Vec<u8>) -> PyResult<(usize, u64)> {
        self.with_fs(py, move |fs| {
            let op = WriteOp::new(file_operand_from_fd(fd)?, VfOffset::Cur, data);
            let w = fs.vwrite_impl(std::slice::from_ref(&op.borrowed()));
            let w = one_write_result("write_positioned", &op, w, false)?;
            // one_write_result validates the end position for every write.
            let position = w.offset + w.bytes_written as u64;
            Ok((w.bytes_written, position))
        })
    }

    /// Read `length` bytes at an absolute offset (does not move the position).
    fn pread(&self, py: Python<'_>, fd: i64, length: usize, offset: u64) -> PyResult<Vec<u8>> {
        #[cfg(all(feature = "nfs", target_os = "linux"))]
        if let Some(c) = self.cache.get() {
            let op = ReadOp::at(file_operand_from_fd(fd)?, offset, length);
            return Ok(one_read_result(
                "pread",
                &op,
                Ok(self.cached_reads(py, c, std::slice::from_ref(&op))?),
            )?
            .data);
        }
        self.with_fs(py, move |fs| {
            let op = ReadOp::new(file_operand_from_fd(fd)?, VfOffset::At(offset), length);
            let outcomes = fs.vread_impl(std::slice::from_ref(&op));
            Ok(one_read_result("pread", &op, outcomes)?.data)
        })
    }

    /// Write `data` at an absolute offset.
    fn pwrite(&self, py: Python<'_>, fd: i64, data: Vec<u8>, offset: u64) -> PyResult<usize> {
        self.with_fs(py, move |fs| {
            let op = WriteOp::new(file_operand_from_fd(fd)?, VfOffset::At(offset), data);
            let w = fs.vwrite_impl(std::slice::from_ref(&op.borrowed()));
            let append = self.append_fds.lock().map_err(lock_err)?.contains(&fd);
            Ok(one_write_result("pwrite", &op, w, append)?.bytes_written)
        })
    }

    /// `fseek`; `whence` is 0=SET, 1=CUR, 2=END. Returns the new position.
    fn fseek(&self, py: Python<'_>, fd: i64, offset: i64, whence: i32) -> PyResult<i64> {
        let whence = match whence {
            0 => SeekFrom::Set,
            1 => SeekFrom::Cur,
            2 => SeekFrom::End,
            _ => return Err(PyValueError::new_err("whence must be 0, 1 or 2")),
        };
        self.with_fs(py, move |fs| {
            let file = file_operand_from_fd(fd)?;
            fs.seek_raw_impl(&file, offset, whence)
                .map_err(|e| to_py_err(e, None, None))
        })
    }

    fn fstat(&self, py: Python<'_>, fd: i64) -> PyResult<Py<PyDict>> {
        let mut a = VfAttrs {
            file: file_operand_from_fd(fd)?,
            masks: full_mask(),
            ..VfAttrs::default()
        };
        let a = self.with_fs(py, move |fs| {
            vfsi_core::internal::collect_vec_result(
                fs.vgetattrs_impl(std::slice::from_mut(&mut a)),
                1,
            )
            .map_err(|e| to_py_err(e.into_cause(), None, None))?;
            Ok(a)
        })?;
        attrs_to_dict(py, &a)
    }

    /// Fetch attributes for open descriptors in one vector operation.
    fn fstat_many(&self, py: Python<'_>, fds: Vec<i64>) -> PyResult<Vec<Py<PyDict>>> {
        let mut attrs: Vec<VfAttrs> = fds
            .into_iter()
            .map(|fd| {
                Ok(VfAttrs {
                    file: file_operand_from_fd(fd)?,
                    masks: full_mask(),
                    ..VfAttrs::default()
                })
            })
            .collect::<PyResult<_>>()?;
        let attrs = self.with_fs(py, move |fs| {
            vfsi_core::internal::collect_vec_result(fs.vgetattrs_impl(&mut attrs), attrs.len())
                .map_err(|e| to_py_indexed(e, None))?;
            Ok(attrs)
        })?;
        attrs.iter().map(|attrs| attrs_to_dict(py, attrs)).collect()
    }

    /// Independent positioned reads. Each slot is bytes or an exception with
    /// failure_state and, when available, read_prefix/read_offset/read_eof.
    /// Only rejection before dispatch raises a call-level exception.
    fn preadv(
        &self,
        py: Python<'_>,
        fds: Vec<i64>,
        offsets: Vec<u64>,
        lengths: Vec<usize>,
    ) -> PyResult<Vec<Py<PyAny>>> {
        let outcomes = self.positioned_reads(py, fds, offsets, lengths)?;
        Python::attach(|py| {
            outcomes
                .into_iter()
                .enumerate()
                .map(|(index, outcome)| match outcome {
                    Ok(read) => Ok(PyBytes::new(py, &read.data).unbind().into_any()),
                    Err(error) => operation_exception(py, index, error),
                })
                .collect::<PyResult<Vec<_>>>()
        })
    }

    /// Compatibility projection: semantic errors per index; transport errors raise.
    fn pread_many(
        &self,
        py: Python<'_>,
        fds: Vec<i64>,
        offsets: Vec<u64>,
        lengths: Vec<usize>,
    ) -> PyResult<ReadManyResult> {
        let outcomes = self.positioned_reads(py, fds, offsets, lengths)?;
        let mut results = vec![None; outcomes.len()];
        let mut errors = ErrorMap::new();
        for (index, outcome) in outcomes.into_iter().enumerate() {
            match outcome {
                Ok(read) => results[index] = Some(read.data),
                Err(error) => {
                    let cause = error.into_cause();
                    if vfsi_core::transport_kind(&cause).is_some() {
                        return Err(to_py_err(cause, None, Some(index)));
                    }
                    errors.insert(index, cause);
                }
            }
        }
        Ok((results, errors))
    }

    /// Independent positioned writes: each slot is a byte count or an
    /// exception carrying failure_state and optional bytes_written.
    fn pwritev(
        &self,
        py: Python<'_>,
        fds: Vec<i64>,
        offsets: Vec<u64>,
        datas: Vec<Vec<u8>>,
    ) -> PyResult<Vec<Py<PyAny>>> {
        let outcomes = self.vector_writes(py, fds, Some(offsets), datas)?;
        Python::attach(|py| {
            outcomes
                .into_iter()
                .enumerate()
                .map(|(index, outcome)| match outcome {
                    Ok(write) => Ok(write.bytes_written.into_pyobject(py)?.unbind().into_any()),
                    Err(error) => operation_exception(py, index, error),
                })
                .collect()
        })
    }

    /// Compatibility projection requiring every write to succeed.
    fn pwrite_many(
        &self,
        py: Python<'_>,
        fds: Vec<i64>,
        offsets: Vec<u64>,
        datas: Vec<Vec<u8>>,
    ) -> PyResult<Vec<usize>> {
        let count = fds.len();
        let outcomes = self.vector_writes(py, fds, Some(offsets), datas)?;
        vfsi_core::internal::collect_vec_result(Ok(outcomes), count)
            .map(|writes| {
                writes
                    .into_iter()
                    .map(|write| write.bytes_written)
                    .collect()
            })
            .map_err(|error| to_py_indexed(error, None))
    }

    /// Independent append outcomes for O_APPEND descriptors. Successful slots contain (count, end).
    /// Failed prefixes carry no invented append position.
    fn appendv(
        &self,
        py: Python<'_>,
        fds: Vec<i64>,
        datas: Vec<Vec<u8>>,
    ) -> PyResult<Vec<Py<PyAny>>> {
        let outcomes = self.vector_writes(py, fds, None, datas)?;
        Python::attach(|py| {
            outcomes
                .into_iter()
                .enumerate()
                .map(|(index, outcome)| match outcome {
                    Ok(write) => Ok((
                        write.bytes_written,
                        write.offset + write.bytes_written as u64,
                    )
                        .into_pyobject(py)?
                        .unbind()
                        .into_any()),
                    Err(error) => operation_exception(py, index, error),
                })
                .collect()
        })
    }

    /// Append to open O_APPEND descriptors in one vector operation, returning
    /// each byte count and resulting position. The server WRITE follows an EOF
    /// query and is not atomic across clients; callers must use one writer per
    /// file or coordinate writers externally.
    fn append_many(
        &self,
        py: Python<'_>,
        fds: Vec<i64>,
        datas: Vec<Vec<u8>>,
    ) -> PyResult<Vec<(usize, u64)>> {
        let mut outcomes = self.vector_writes(py, fds, None, datas)?;
        if let Some(index) = preferred_failed_slot(&outcomes) {
            let error = outcomes.swap_remove(index).unwrap_err();
            return Python::attach(|py| Err(to_py_op_err(py, None, Some(index), error)?));
        }
        Ok(outcomes
            .into_iter()
            .map(|outcome| {
                let write = outcome.unwrap();
                (
                    write.bytes_written,
                    write.offset + write.bytes_written as u64,
                )
            })
            .collect())
    }

    fn truncate(&self, py: Python<'_>, path: PathBuf, size: u64) -> PyResult<()> {
        let a = VfAttrs {
            file: FileOperand::from_os_path(&path),
            masks: AttrMask::SIZE,
            size,
            ..VfAttrs::default()
        };
        self.set_one_attr(py, a, Some(path))
    }

    /// Set the size of the object referenced by an open descriptor. Unlike
    /// path-based truncate, this remains bound to the original file after a
    /// rename or replacement of its directory entry.
    fn ftruncate(&self, py: Python<'_>, fd: i64, size: u64) -> PyResult<()> {
        let a = VfAttrs {
            file: file_operand_from_fd(fd)?,
            masks: AttrMask::SIZE,
            size,
            ..VfAttrs::default()
        };
        self.set_one_attr(py, a, None)
    }

    fn touch(&self, py: Python<'_>, path: PathBuf) -> PyResult<()> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| PyOSError::new_err("system clock is before the Unix epoch"))?;
        let a = VfAttrs {
            file: FileOperand::from_os_path(&path),
            masks: AttrMask::ATIME | AttrMask::MTIME,
            atime_sec: now.as_secs().min(i64::MAX as u64) as i64,
            atime_nsec: now.subsec_nanos(),
            mtime_sec: now.as_secs().min(i64::MAX as u64) as i64,
            mtime_nsec: now.subsec_nanos(),
            ..VfAttrs::default()
        };
        self.set_one_attr(py, a, Some(path))
    }

    fn chmod(&self, py: Python<'_>, path: PathBuf, mode: u32) -> PyResult<()> {
        let a = VfAttrs {
            file: FileOperand::from_os_path(&path),
            masks: AttrMask::MODE,
            mode,
            ..VfAttrs::default()
        };
        self.set_one_attr(py, a, Some(path))
    }

    fn mkdir(&self, py: Python<'_>, path: PathBuf, mode: u32) -> PyResult<()> {
        self.with_fs(py, move |fs| {
            fs.mkdir_raw_impl(&path, mode)
                .map_err(|e| to_py_err(e, Some(path.as_path()), None))
        })
    }

    /// Create `path` and all missing ancestors.
    fn ensure_dir(&self, py: Python<'_>, path: PathBuf, mode: u32) -> PyResult<()> {
        self.with_fs(py, move |fs| {
            fs.ensure_dir_impl(&path, mode)
                .map_err(|e| to_py_err(e, Some(path.as_path()), None))
        })
    }

    fn symlink(&self, py: Python<'_>, target: PathBuf, path: PathBuf) -> PyResult<()> {
        self.with_fs(py, move |fs| {
            fs.symlink_raw_impl(&target, &path)
                .map_err(|e| to_py_err(e, Some(path.as_path()), None))
        })
    }

    fn readlink(&self, py: Python<'_>, path: PathBuf) -> PyResult<Py<PyString>> {
        let target = self.with_fs(py, move |fs| {
            fs.readlink_raw_impl(&path)
                .map(|bytes| vfsi_core::path::path_from_bytes(&bytes))
                .map_err(|e| to_py_err(e, Some(path.as_path()), None))
        })?;
        Ok(target.as_os_str().into_pyobject(py)?.unbind())
    }

    fn hardlink(&self, py: Python<'_>, src: PathBuf, dst: PathBuf) -> PyResult<()> {
        self.with_fs(py, move |fs| {
            vfsi_core::internal::collect_vec_result(
                fs.vhardlink_impl(&[src.as_path()], &[dst.as_path()]),
                1,
            )
            .map(|_| ())
            .map_err(|e| to_py_err(e.into_cause(), Some(dst.as_path()), None))
        })
    }

    fn getcwd(&self, py: Python<'_>) -> PyResult<Py<PyString>> {
        let cwd = self.with_fs(py, |fs| Ok(fs.getcwd()))?;
        Ok(cwd.as_os_str().into_pyobject(py)?.unbind())
    }

    fn chdir(&self, py: Python<'_>, path: PathBuf) -> PyResult<()> {
        self.with_fs(py, move |fs| {
            fs.chdir(&path)
                .map_err(|e| to_py_err(e, Some(path.as_path()), None))
        })
    }

    // -- batched -------------------------------------------------------------------

    /// Stat many paths in batches. Returns `(results, errors)` where
    /// `results[i]` is the attribute dict (or None on failure) and `errors`
    /// maps an index to its exception.
    fn stat_many(&self, py: Python<'_>, paths: Vec<PathBuf>) -> PyResult<StatManyResult> {
        let (attrs, errors) = self.with_fs(py, move |fs| {
            attrs_many_impl(fs, &paths, full_mask(), true).map_err(|e| to_py_indexed(e, None))
        })?;
        let mut out = Vec::with_capacity(attrs.len());
        for a in attrs {
            out.push(match a {
                Some(a) => Some(attrs_to_dict(py, &a)?),
                None => None,
            });
        }
        Ok((out, errors))
    }

    /// lstat many paths in batches (used by `exists`/`exists_many`).
    fn lstat_many(&self, py: Python<'_>, paths: Vec<PathBuf>) -> PyResult<StatManyResult> {
        let (attrs, errors) = self.with_fs(py, move |fs| {
            let follow = !fs.capabilities().contains(Capabilities::LSTAT);
            attrs_many_impl(fs, &paths, full_mask(), follow).map_err(|e| to_py_indexed(e, None))
        })?;
        let mut out = Vec::with_capacity(attrs.len());
        for a in attrs {
            out.push(match a {
                Some(a) => Some(attrs_to_dict(py, &a)?),
                None => None,
            });
        }
        Ok((out, errors))
    }

    /// Whether each path exists (lstat semantics: a dangling symlink exists).
    /// Non-NOENT failures raise.
    fn exists_many(&self, py: Python<'_>, paths: Vec<PathBuf>) -> PyResult<Vec<bool>> {
        self.with_fs(py, move |fs| {
            let follow = !fs.capabilities().contains(Capabilities::LSTAT);
            let (attrs, mut errors) = attrs_many_impl(fs, &paths, AttrMask::stat(), follow)
                .map_err(|e| to_py_indexed(e, None))?;
            let mut first_err: Option<(usize, std::io::Error)> = None;
            let mut out = Vec::with_capacity(paths.len());
            for (i, a) in attrs.iter().enumerate() {
                if let Some(err) = errors.remove(&i) {
                    if err.kind() != std::io::ErrorKind::NotFound && first_err.is_none() {
                        first_err = Some((i, err));
                    }
                    out.push(false);
                } else {
                    out.push(a.is_some());
                }
            }
            match first_err {
                Some((index, cause)) => Err(to_py_err(
                    cause,
                    paths.get(index).map(PathBuf::as_path),
                    Some(index),
                )),
                None => Ok(out),
            }
        })
    }

    /// Read byte ranges in batches. `ends[i]` is the exclusive end (None =
    /// until EOF, requiring a batched size fetch). Returns `(data, errors)`
    /// with per-path bytes (None on failure) and an error map.
    #[pyo3(signature = (paths, starts, ends=None))]
    fn read_many(
        &self,
        py: Python<'_>,
        paths: Vec<PathBuf>,
        starts: Vec<u64>,
        ends: Option<Vec<Option<u64>>>,
    ) -> PyResult<ReadManyResult> {
        if starts.len() != paths.len() {
            return Err(PyValueError::new_err(
                "starts length must match paths length",
            ));
        }
        let ends = match ends {
            Some(e) => {
                if e.len() != paths.len() {
                    return Err(PyValueError::new_err("ends length must match paths length"));
                }
                e
            }
            None => vec![None; paths.len()],
        };

        self.with_fs(py, move |fs| {
            let mut results: Vec<Option<Vec<u8>>> = vec![None; paths.len()];
            let mut errors = ErrorMap::new();

            // Explicit ends need no metadata permissions or GETATTR requests.
            let mut lengths: Vec<usize> = ends
                .iter()
                .zip(&starts)
                .map(|(end, start)| {
                    end.map_or(0, |end| {
                        end.saturating_sub(*start).min(usize::MAX as u64) as usize
                    })
                })
                .collect();
            let size_count = ends.iter().filter(|end| end.is_none()).count();
            if size_count != 0 {
                // Keep the all-open-ended path allocation-free beyond the
                // existing metadata vector; mixed requests borrow only their subset.
                let size_indices: Vec<_> = if size_count == paths.len() {
                    Vec::new()
                } else {
                    ends.iter()
                        .enumerate()
                        .filter_map(|(i, end)| end.is_none().then_some(i))
                        .collect()
                };
                let fetched = if size_indices.is_empty() {
                    attrs_many_impl(fs, &paths, AttrMask::SIZE, true)
                } else {
                    let selected: Vec<_> =
                        size_indices.iter().map(|&i| paths[i].as_path()).collect();
                    attrs_many_impl(fs, &selected, AttrMask::SIZE, true)
                };
                let (attrs, errs) = fetched.map_err(|error| {
                    to_py_indexed(
                        if size_indices.is_empty() {
                            error
                        } else {
                            remap_subset_error(error, &size_indices)
                        },
                        None,
                    )
                })?;
                for (slot, error) in errs {
                    errors.insert(size_indices.get(slot).copied().unwrap_or(slot), error);
                }
                for (slot, attrs) in attrs.into_iter().enumerate() {
                    let index = size_indices.get(slot).copied().unwrap_or(slot);
                    if let Some(attrs) = attrs {
                        if attrs.ftype == VfType::Directory {
                            errors.insert(index, std::io::Error::from_raw_os_error(libc::EISDIR));
                        } else if attrs.returned.contains(AttrMask::SIZE) {
                            lengths[index] = attrs
                                .size
                                .saturating_sub(starts[index])
                                .min(usize::MAX as u64)
                                as usize;
                        } else {
                            errors.insert(index, std::io::Error::from_raw_os_error(libc::EIO));
                        }
                    }
                }
            }

            // Complete bounded ranges after legal short non-EOF reads.
            let mut progress = vec![0usize; paths.len()];
            let mut remaining: Vec<usize> = (0..paths.len())
                .filter(|&i| !errors.contains_key(&i))
                .collect();
            while !remaining.is_empty() {
                let ops: Vec<ReadOp> = remaining
                    .iter()
                    .map(|&i| {
                        let offset = starts[i]
                            .checked_add(progress[i] as u64)
                            .ok_or_else(|| contract_error("read_many", "range offset overflow"))?;
                        Ok(ReadOp::at(
                            FileOperand::from_os_path(&paths[i]),
                            offset,
                            lengths[i] - progress[i],
                        ))
                    })
                    .collect::<PyResult<Vec<_>>>()?;
                let outcomes = fs
                    .vread_impl(&ops)
                    .map_err(|error| to_py_err(error, None, None))?;
                if outcomes.len() != ops.len() {
                    return Err(contract_error("read_many", "invalid vector outcome count"));
                }
                let batch = std::mem::take(&mut remaining);
                for (slot, (index, outcome)) in batch.into_iter().zip(outcomes).enumerate() {
                    match outcome {
                        Ok(read) => {
                            validate_read_completion("read_many", slot, &ops[slot], &read)?;
                            let no_progress = read.data.is_empty();
                            progress[index] += read.data.len();
                            if results[index].is_none() && read.data.capacity() == read.data.len() {
                                // Move the first complete allocation; keep compacting
                                // oversized backend buffers and accumulating short reads.
                                results[index] = Some(read.data);
                            } else {
                                results[index]
                                    .get_or_insert_with(Vec::new)
                                    .extend(read.data);
                            }
                            if progress[index] < lengths[index] && !read.eof {
                                if no_progress {
                                    results[index] = None;
                                    errors.insert(
                                        index,
                                        std::io::Error::from_raw_os_error(libc::EIO),
                                    );
                                } else {
                                    remaining.push(index);
                                }
                            }
                        }
                        Err(error) => {
                            let cause = error.into_cause();
                            if vfsi_core::transport_kind(&cause).is_some() {
                                return Err(to_py_err(cause, None, Some(index)));
                            }
                            errors.insert(index, cause);
                            results[index] = None;
                        }
                    }
                }
            }
            Ok((results, errors))
        })
    }

    /// Independent whole-file outcomes, with one slot per path.
    #[pyo3(signature = (paths, max_total_bytes=None))]
    fn read_allv(
        &self,
        py: Python<'_>,
        paths: Vec<PathBuf>,
        max_total_bytes: Option<usize>,
    ) -> PyResult<Vec<Py<PyAny>>> {
        let limit = max_total_bytes
            .unwrap_or(self.read_all_max_total_bytes)
            .min(self.read_all_max_total_bytes);
        let outcomes = self.with_fs(py, move |fs| {
            read_all_outcomes_impl(fs, &paths, limit).map_err(|error| to_py_err(error, None, None))
        })?;
        Python::attach(|py| {
            outcomes
                .into_iter()
                .enumerate()
                .map(|(index, outcome)| match outcome {
                    Ok(data) => Ok(PyBytes::new(py, &data).unbind().into_any()),
                    Err(error) => operation_exception(py, index, error),
                })
                .collect()
        })
    }

    /// Compatibility projection of independent whole-file outcomes.
    #[pyo3(signature = (paths, max_total_bytes=None))]
    fn read_all_many(
        &self,
        py: Python<'_>,
        paths: Vec<PathBuf>,
        max_total_bytes: Option<usize>,
    ) -> PyResult<ReadManyResult> {
        let max_total_bytes = max_total_bytes
            .unwrap_or(self.read_all_max_total_bytes)
            .min(self.read_all_max_total_bytes);
        self.with_fs(py, move |fs| {
            read_allv_impl(fs, &paths, max_total_bytes).map_err(|e| to_py_indexed(e, None))
        })
    }

    #[cfg(feature = "seaweedfs")]
    fn seaweed_snapshot(
        &self,
        py: Python<'_>,
        path: PathBuf,
        exclusive: bool,
        append: bool,
    ) -> PyResult<(seaweed::Snapshot, Vec<u8>)> {
        self.with_fs(py, move |fs| {
            let writer = fs.seaweed_writer()?;
            let (guard, prefix) = if append {
                writer.snapshot_for_append(&path)
            } else {
                writer
                    .snapshot_for_write(&path, exclusive)
                    .map(|guard| (guard, Vec::new()))
            }
            .map_err(|e| to_py_err(e, Some(&path), None))?;
            Ok((
                seaweed::Snapshot {
                    pid: std::process::id(),
                    guard: Mutex::new(Some(guard)),
                },
                prefix,
            ))
        })
    }

    #[cfg(feature = "seaweedfs")]
    fn seaweed_publish(
        &self,
        py: Python<'_>,
        path: PathBuf,
        snapshot: Py<seaweed::Snapshot>,
        data: Vec<u8>,
    ) -> PyResult<()> {
        self.with_mutation(py, true, move |fs| {
            let snapshot = snapshot.get();
            if snapshot.pid != std::process::id() {
                return Err(PyConnectionError::new_err("inherited SeaweedFS write"));
            }
            let guard = snapshot
                .guard
                .lock()
                .map_err(lock_err)?
                .take()
                .ok_or_else(|| PyValueError::new_err("publication already attempted"))?;
            match fs.seaweed_writer()?.publish_snapshot(&path, guard, &data) {
                Ok(()) => Ok(()),
                Err(err) => Python::attach(|py| Err(to_py_op_err(py, Some(&path), None, err)?)),
            }
        })
    }

    /// Write files at offset 0 (creating them) through `VectorBackend::vwrite_impl`;
    /// with `truncate=True` each file is truncated before its data is written.
    /// A vector batch may span multiple protocol requests.
    /// Returns the number of bytes written per file.
    #[pyo3(signature = (paths, datas, truncate=true))]
    fn write_many(
        &self,
        py: Python<'_>,
        paths: Vec<PathBuf>,
        datas: Vec<Vec<u8>>,
        truncate: bool,
    ) -> PyResult<Vec<usize>> {
        if paths.len() != datas.len() {
            return Err(PyValueError::new_err("paths and datas length must match"));
        }
        let ops: Vec<WriteOp> = paths
            .iter()
            .zip(datas)
            .map(|(p, d)| {
                let op = WriteOp::at(FileOperand::from_os_path(p), 0, d).with_creation();
                if truncate { op.with_truncate() } else { op }
            })
            .collect();
        self.with_mutation(py, true, move |fs| {
            let mut outcomes = fs
                .vwrite_impl(
                    &ops.iter()
                        .map(vfsi_core::WriteOp::borrowed)
                        .collect::<Vec<_>>(),
                )
                .map_err(|cause| to_py_err(cause, None, None))?;
            let invalid = |message| {
                vfsi_core::OpError::unknown(
                    vfsi_core::internal::errors::invalid_reply(message),
                    None,
                )
            };
            if outcomes.len() != paths.len() {
                return Python::attach(|py| {
                    Err(to_py_op_err(
                        py,
                        None,
                        None,
                        invalid("write_many returned invalid outcome count"),
                    )?)
                });
            }
            // A malformed sibling may conceal an applied mutation. Classify
            // every slot before selecting a representative error.
            for (slot, (outcome, op)) in outcomes.iter_mut().zip(&ops).enumerate() {
                let valid = match outcome {
                    Ok(write) => {
                        validate_write_result("write_many", slot, op, write, false).is_ok()
                    }
                    Err(error) => valid_write_failure(error, op, false),
                };
                if !valid {
                    *outcome = Err(invalid("write_many returned invalid write progress"));
                }
            }
            if let Some(index) = preferred_failed_slot(&outcomes) {
                // An independent successful write may already be visible
                // even though this compatibility call must raise one error.
                let mut completed = Vec::new();
                let mut partial = Vec::new();
                for (slot, (outcome, op)) in outcomes.iter().zip(&ops).enumerate() {
                    if let Ok(write) = outcome {
                        if write.bytes_written == op.data().len() {
                            completed.push(slot);
                        } else if write.bytes_written > 0 {
                            partial.push((slot, write.bytes_written));
                        }
                    } else if slot != index
                        && let Err(error) = outcome
                        && let Some(vfsi_core::IoProgress::Write { bytes_written }) =
                            error.progress()
                        && *bytes_written > 0
                    {
                        partial.push((slot, *bytes_written));
                    }
                }
                let Err(error) = outcomes.swap_remove(index) else {
                    unreachable!("selected a failed write")
                };
                return Python::attach(|py| {
                    let error = to_py_op_err(py, Some(&paths[index]), Some(index), error)?;
                    error.value(py).setattr("_completed_writes", completed)?;
                    error.value(py).setattr("_partial_writes", partial)?;
                    Err(error)
                });
            }
            Ok(outcomes
                .into_iter()
                .map(|write| write.unwrap().bytes_written)
                .collect())
        })
    }

    /// Truncate many files to `sizes` in one setattrsv batch.
    fn truncate_many(&self, py: Python<'_>, paths: Vec<PathBuf>, sizes: Vec<u64>) -> PyResult<()> {
        if paths.len() != sizes.len() {
            return Err(PyValueError::new_err("paths and sizes length must match"));
        }
        let attrs: Vec<VfAttrs> = paths
            .iter()
            .zip(sizes)
            .map(|(p, s)| VfAttrs {
                file: FileOperand::from_os_path(p),
                masks: AttrMask::SIZE,
                size: s,
                ..VfAttrs::default()
            })
            .collect();
        self.with_fs(py, move |fs| {
            check_namespace_outcomes(
                "truncate_many",
                paths.iter().map(PathBuf::as_path),
                fs.vsetattrs_raw_impl(&attrs),
            )
        })
    }

    /// Create directories through one `VectorBackend::vmkdir_impl` vector batch.
    fn mkdir_many(&self, py: Python<'_>, paths: Vec<PathBuf>, mode: u32) -> PyResult<()> {
        let attrs: Vec<VfAttrs> = paths
            .iter()
            .map(|p| VfAttrs {
                file: FileOperand::from_os_path(p),
                masks: AttrMask::MODE,
                mode,
                ..VfAttrs::default()
            })
            .collect();
        self.with_fs(py, move |fs| {
            check_namespace_outcomes(
                "mkdir_many",
                paths.iter().map(PathBuf::as_path),
                fs.vmkdir_impl(&attrs),
            )
        })
    }

    /// Open many files through `VectorBackend::vopen_raw_impl`; returns descriptors.
    #[pyo3(signature=(paths,modes,*,_bypass=false))]
    fn open_many(
        &self,
        py: Python<'_>,
        paths: Vec<PathBuf>,
        modes: Vec<String>,
        _bypass: bool,
    ) -> PyResult<Vec<i64>> {
        if paths.len() != modes.len() {
            return Err(PyValueError::new_err("paths and modes length must match"));
        }
        let flags: Vec<i32> = modes
            .iter()
            .map(|m| mode_to_flags(m))
            .collect::<PyResult<_>>()?;
        self.open_many_with_flags(py, paths, flags, _bypass)
    }

    /// Open readers and return metadata from the opened objects.
    #[cfg(feature = "nfs")]
    #[pyo3(signature=(paths,_bypass=false))]
    fn _open_read_many_with_attrs(
        &self,
        py: Python<'_>,
        paths: Vec<PathBuf>,
        _bypass: bool,
    ) -> PyResult<(Vec<i64>, Vec<Py<PyDict>>)> {
        self.check_process()?;
        let (descriptors, attrs) = py.detach(move || {
            #[cfg(target_os = "linux")]
            let _lease = self.leases.write().map_err(lock_err)?;
            let mask = AttrMask::SIZE | AttrMask::identity();
            #[cfg(target_os = "linux")]
            let ticket = self
                .cache
                .get()
                .filter(|_| !_bypass)
                .and_then(|c| c.engine.begin_open());
            #[cfg(target_os = "linux")]
            let mask = if ticket.is_some() {
                mask | AttrMask::CHANGE
            } else {
                mask
            };
            let mut guard = self.fs.lock().map_err(lock_err)?;
            let fs = guard
                .as_deref_mut()
                .ok_or_else(|| PyValueError::new_err("native client is closed"))?;
            let refs: Vec<_> = paths.iter().map(PathBuf::as_path).collect();
            let (files, attrs) = fs
                .open_readers_with_attrs(&refs, mask)
                .map_err(|error| map_err_with_path(error, &paths))?;
            let fds = files
                .iter()
                .map(|file| descriptor("_open_read_many_with_attrs", file))
                .collect::<PyResult<Vec<_>>>()?;
            self.remember_open_flags(fds.iter().copied().map(|fd| (fd, libc::O_RDONLY)))?;
            #[cfg(target_os = "linux")]
            if let Some(c) = self.cache.get() {
                c.forget(files.iter().filter_map(FileOperand::fd));
                if let Some(ticket) = ticket {
                    let identities = files
                        .iter()
                        .map(|f| fs.cache_identity(f).ok().flatten())
                        .collect();
                    drop(guard);
                    c.register_observed(ticket, &attrs, identities);
                }
            }
            Ok::<_, PyErr>((fds, attrs))
        })?;
        let attrs = attrs
            .iter()
            .map(|attrs| attrs_to_dict(py, attrs))
            .collect::<PyResult<Vec<_>>>()
            .map_err(|error| self.abort_open_setup(py, &descriptors, error))?;
        self.check_open_signals(py, &descriptors)?;
        Ok((descriptors, attrs))
    }

    /// Open a cohort of read descriptors without waiting on a local FIFO.
    fn _open_many_nonblocking(&self, py: Python<'_>, paths: Vec<PathBuf>) -> PyResult<Vec<i64>> {
        let flags = vec![libc::O_RDONLY | libc::O_NONBLOCK; paths.len()];
        self.open_many_with_flags(py, paths, flags, true)
    }

    /// Close many descriptors through the backend vector engine.
    #[pyo3(signature = (fds, *, _deferred=false))]
    fn close_many(&self, py: Python<'_>, fds: Vec<i64>, _deferred: bool) -> PyResult<()> {
        let files: Vec<FileOperand> = fds
            .iter()
            .map(|&fd| file_operand_from_fd(fd))
            .collect::<PyResult<_>>()?;
        self.with_fs(py, move |fs| {
            #[cfg(all(feature = "nfs", target_os = "linux"))]
            if let Some(c) = self.cache.get() {
                c.forget(files.iter().filter_map(FileOperand::fd));
            }
            // Only the owning pool uses this cleanup path, after a failed
            // close may already have transferred ownership into the backend.
            let mut outcomes = if _deferred {
                Ok(files
                    .iter()
                    .map(|file| {
                        fs.close_deferred(file)
                            .map_err(|cause| vfsi_core::OpError::unknown(cause, None))
                    })
                    .collect())
            } else {
                fs.vclose_impl(&files)
            }
            .map_err(|cause| to_py_err(cause, None, None))?;
            if outcomes.len() != files.len() {
                return Err(contract_error(
                    "close_many",
                    "close outcome count differs from requests",
                ));
            }
            self.forget_closed(
                files
                    .iter()
                    .zip(&outcomes)
                    .filter(|(_, outcome)| outcome.is_ok())
                    .map(|(file, _)| file.fd().expect("validated descriptor") as i64),
            )?;
            // Report a lost session even if an earlier deferred cleanup
            // failure is also uncertain. The pool uses it to retire the owner.
            let lost_session = outcomes.iter().position(|result| {
                result.as_ref().err().is_some_and(|error| {
                    error.state() == vfsi_core::FailureState::Unknown
                        && vfsi_core::transport_kind(error.cause()).is_some_and(|kind| {
                            !matches!(
                                kind,
                                vfsi_core::TransportKind::InvalidReply
                                    | vfsi_core::TransportKind::Auth
                            )
                        })
                })
            });
            let Some(index) = lost_session.or_else(|| preferred_failed_slot(&outcomes)) else {
                return Ok(());
            };
            // Independent successes can follow the selected failure. Keep
            // this private metadata on the existing exception, allocating it
            // only on the error path.
            let closed: Vec<_> = outcomes
                .iter()
                .enumerate()
                .filter_map(|(index, result)| result.is_ok().then_some(index))
                .collect();
            let error = outcomes.swap_remove(index).unwrap_err();
            Python::attach(|py| {
                let error = to_py_op_err(py, None, Some(index), error)?;
                error.value(py).setattr("_closed_indices", closed)?;
                Err(error)
            })
        })
    }

    /// List one directory; returns entry attribute dicts.
    #[pyo3(signature = (path, *, max_entries=None, max_path_bytes=None, follow_final=false))]
    fn listdir(
        &self,
        py: Python<'_>,
        path: PathBuf,
        max_entries: Option<usize>,
        max_path_bytes: Option<usize>,
        follow_final: bool,
    ) -> PyResult<Vec<Py<PyDict>>> {
        let max_entries = max_entries
            .unwrap_or(self.directory_max_entries)
            .min(self.directory_max_entries);
        let max_path_bytes = max_path_bytes
            .unwrap_or(self.directory_max_path_bytes)
            .min(self.directory_max_path_bytes);
        let entries = self.with_fs(py, move |fs| {
            collect_directory_results(fs, &path, max_entries, max_path_bytes, follow_final)
                .map_err(|e| to_py_err(e, Some(path.as_path()), None))
        })?;
        entries.iter().map(|e| attrs_to_dict(py, e)).collect()
    }

    /// List several directories; one native call for the Python side.
    #[pyo3(signature = (paths, recursive=false, *, max_entries=None, max_path_bytes=None))]
    fn listdir_many(
        &self,
        py: Python<'_>,
        paths: Vec<PathBuf>,
        recursive: bool,
        max_entries: Option<usize>,
        max_path_bytes: Option<usize>,
    ) -> PyResult<Vec<Vec<Py<PyDict>>>> {
        // Walk callers pass a shared remaining budget; other callers retain
        // the existing independent per-directory limits.
        let aggregate = max_entries.is_some() || max_path_bytes.is_some();
        let mut max_entries = max_entries
            .unwrap_or(self.directory_max_entries)
            .min(self.directory_max_entries);
        let mut max_path_bytes = max_path_bytes
            .unwrap_or(self.directory_max_path_bytes)
            .min(self.directory_max_path_bytes);
        let max_depth = self.walk_max_depth;
        let groups = self.with_fs(py, move |fs| {
            if aggregate && !recursive {
                // Walk prefetches sibling directories with a shared remaining
                // budget. Route that batch through the backend's vector listing
                // operation so NFS can resolve and READDIR siblings together.
                aggregate_listdirs(fs, &paths, max_entries, max_path_bytes).map_err(|error| {
                    let path = error.index().and_then(|index| paths.get(index));
                    to_py_indexed(error, path.map(PathBuf::as_path))
                })
            } else {
                let mut groups = Vec::with_capacity(paths.len());
                for (index, p) in paths.iter().enumerate() {
                    let entries = if recursive {
                        let mut no_sort = |_dir: &Path, _attrs: &mut Vec<VfAttrs>| {};
                        fs.walk_with_options_impl(
                            p,
                            full_mask(),
                            ListDirOptions::new()
                                .with_recursive(true)
                                .with_max_entries(max_entries)
                                .with_max_path_bytes(max_path_bytes)
                                .with_max_depth(checked_depth(max_depth)?),
                            &mut no_sort,
                        )
                        .map_err(|e| to_py_err(e, Some(p.as_path()), Some(index)))?
                        .into_iter()
                        .flat_map(|entry| entry.entries)
                        .collect()
                    } else {
                        collect_directory_results(fs, p, max_entries, max_path_bytes, false)
                            .map_err(|e| to_py_err(e, Some(p.as_path()), Some(index)))?
                    };
                    if aggregate {
                        max_entries -= entries.len();
                        max_path_bytes -= entries
                            .iter()
                            .map(|entry| entry.file.path().map_or(0, |path| path.as_os_str().len()))
                            .sum::<usize>();
                    }
                    groups.push(entries);
                }
                Ok(groups)
            }
        })?;
        let mut out = Vec::with_capacity(groups.len());
        for entries in groups {
            out.push(
                entries
                    .iter()
                    .map(|e| attrs_to_dict(py, e))
                    .collect::<PyResult<Vec<_>>>()?,
            );
        }
        Ok(out)
    }

    /// Walk a tree in one call (the NFS backend lists each level in batched
    /// compounds). Returns `(dir_path, entries)` per directory in pre-order.
    #[pyo3(signature = (root, sort=true, max_depth=None))]
    fn walk(
        &self,
        py: Python<'_>,
        root: PathBuf,
        sort: bool,
        max_depth: Option<usize>,
    ) -> PyResult<WalkResult> {
        if let Some(depth) = max_depth {
            checked_depth(depth)?;
        }
        let options = ListDirOptions::new()
            .with_recursive(true)
            .with_max_entries(self.directory_max_entries)
            .with_max_path_bytes(self.directory_max_path_bytes)
            .with_max_depth(checked_depth(
                max_depth
                    .unwrap_or(self.walk_max_depth)
                    .min(self.walk_max_depth),
            )?)
            .with_truncate_at_max_depth(
                max_depth.is_some_and(|depth| depth <= self.walk_max_depth),
            );
        let tree = self.with_fs(py, move |fs| {
            let mut sort_fn = |_dir: &Path, attrs: &mut Vec<VfAttrs>| {
                if sort {
                    sort_directory_entries(attrs);
                }
            };
            fs.walk_with_options_impl(&root, full_mask(), options, &mut sort_fn)
                .map_err(|e| to_py_err(e, Some(root.as_path()), None))
        })?;
        let mut out = Vec::with_capacity(tree.len());
        for w in tree {
            let mut entries = Vec::with_capacity(w.entries.len());
            for e in &w.entries {
                entries.push(attrs_to_dict(py, e)?);
            }
            let dir = w.path.as_os_str().into_pyobject(py)?;
            out.push((dir.unbind(), entries));
        }
        Ok(out)
    }

    /// Remove paths through `VectorBackend::vremove_impl`. NFS groups siblings by
    /// parent and splits compounds to respect negotiated limits.
    fn remove_many(&self, py: Python<'_>, paths: Vec<PathBuf>) -> PyResult<()> {
        self.remove_paths(py, paths, None)
    }

    fn _remove_many_typed(
        &self,
        py: Python<'_>,
        paths: Vec<PathBuf>,
        directories: bool,
    ) -> PyResult<()> {
        self.remove_paths(py, paths, Some(directories))
    }

    /// Rename pairs through one `VectorBackend::vrename_impl` vector batch.
    fn rename_many(&self, py: Python<'_>, pairs: Vec<(PathBuf, PathBuf)>) -> PyResult<()> {
        let files: Vec<(FileOperand, FileOperand)> = pairs
            .iter()
            .map(|(a, b)| (FileOperand::from_os_path(a), FileOperand::from_os_path(b)))
            .collect();
        self.with_mutation(py, true, move |fs| {
            check_namespace_outcomes(
                "rename_many",
                pairs.iter().map(|(source, _)| source.as_path()),
                fs.vrename_impl(&files),
            )
        })
    }

    fn _directory_ignores_case(&self, py: Python<'_>, path: PathBuf) -> PyResult<bool> {
        self.with_fs(py, move |fs| {
            fs.directory_ignores_case(&path)
                .map_err(|error| to_py_err(error, Some(path.as_path()), None))
        })
    }

    fn _directory_is_empty(&self, py: Python<'_>, path: PathBuf) -> PyResult<bool> {
        self.with_fs(py, move |fs| {
            fs.directory_is_empty(&path)
                .map_err(|error| to_py_err(error, Some(path.as_path()), None))
        })
    }

    /// Copy whole files in bounded 16 MiB extents.
    /// Backends with server copy enabled can offload transfers. The default
    /// SMB build copies through the client.
    /// Returns `(copied_bytes, errors)`.
    fn copy_many(
        &self,
        py: Python<'_>,
        pairs: Vec<(PathBuf, PathBuf)>,
    ) -> PyResult<CopyManyResult> {
        let n = pairs.len();
        let (sources, dests): (Vec<PathBuf>, Vec<PathBuf>) = pairs.into_iter().unzip();
        let max_total_bytes = self.read_all_max_total_bytes;
        let max_directory_entries = self.directory_max_entries;
        let max_directory_path_bytes = self.directory_max_path_bytes;
        self.with_mutation(py, true, move |fs| {
            #[cfg(feature = "smb")]
            if let Some(result) =
                fs.copy_whole_files(&sources, &dests, copy_fast_path_budget(max_total_bytes))
            {
                return result;
            }
            let mut copied: Vec<Option<u64>> = vec![None; n];
            let mut errors = ErrorMap::new();

            // Preserve the low-round-trip path for small-file batches. Only
            // requests rejected by the allocation budget move to extent copy.
            let (mut data, read_errors) =
                read_allv_impl(fs, &sources, copy_fast_path_budget(max_total_bytes))
                    .map_err(|e| to_py_indexed(e, None))?;
            let mut oversized = Vec::new();
            for (index, err_no) in read_errors {
                if err_no.kind() == std::io::ErrorKind::FileTooLarge {
                    oversized.push(index);
                } else {
                    errors.insert(index, err_no);
                }
            }
            oversized.sort_unstable();
            // copy_file-style APIs must reject source and destination aliases.
            // Remove exact path aliases before either the small write or the
            // extent-copy path can truncate their shared inode.
            for index in 0..n {
                if sources[index] == dests[index] && !errors.contains_key(&index) {
                    data[index] = None;
                    errors.insert(index, same_file_error());
                }
            }

            oversized.retain(|index| !errors.contains_key(index));

            // A hard link or a symlink can give the destination a different
            // spelling for the source inode. Check the small-file path too:
            // its truncating WRITE would otherwise modify the source itself.
            let candidates: Vec<usize> = (0..n).filter(|&index| data[index].is_some()).collect();
            // Only a known empty parent proves absence for every spelling.
            // On a case-insensitive export a nonempty READDIR can omit the
            // requested spelling of an existing destination.
            let existing_candidates = if candidates.len() > 1
                && fs.nfs_minorversion().is_some()
                && max_directory_entries != 0
                && max_directory_path_bytes != 0
            {
                let parents: Vec<_> = candidates
                    .iter()
                    .filter_map(|&index| dests[index].parent())
                    .collect::<HashSet<_>>()
                    .into_iter()
                    .collect();
                if let [parent] = parents.as_slice() {
                    match fs.directory_is_empty(parent) {
                        Ok(true) => Vec::new(),
                        Err(error) if vfsi_core::transport_kind(&error).is_some() => {
                            return Err(to_py_err(error, Some(parent), None));
                        }
                        _ => candidates,
                    }
                } else if parents.len() > 1
                    && copy_destination_parents_are_empty(
                        fs,
                        candidates.iter().map(|&index| dests[index].as_path()),
                    )
                {
                    Vec::new()
                } else {
                    let mut nonempty = HashSet::new();
                    let mut entries = 0usize;
                    let mut path_bytes = 0usize;
                    let mut exhausted = false;
                    let listed = fs.vlistdirs_impl(
                        &parents,
                        AttrMask::MODE,
                        max_directory_entries.saturating_add(1),
                        false,
                        &mut |attr, parent| {
                            entries += 1;
                            if let Some(path) = attr.file.path() {
                                path_bytes = path_bytes.saturating_add(path.as_os_str().len());
                            }
                            if !nonempty.contains(parent) {
                                nonempty.insert(parent.to_path_buf());
                            }
                            exhausted = entries > max_directory_entries
                                || path_bytes > max_directory_path_bytes;
                            !exhausted
                        },
                    );
                    if listed.is_ok() && !exhausted {
                        candidates
                            .into_iter()
                            .filter(|&index| {
                                dests[index]
                                    .parent()
                                    .is_none_or(|parent| nonempty.contains(parent))
                            })
                            .collect()
                    } else {
                        candidates
                    }
                }
            } else {
                candidates
            };
            if !existing_candidates.is_empty() {
                let identity_paths: Vec<&Path> = existing_candidates
                    .iter()
                    .flat_map(|&index| [sources[index].as_path(), dests[index].as_path()])
                    .collect();
                let (attrs, mut identity_errors) = attrs_many_impl(
                    fs,
                    &identity_paths,
                    AttrMask::identity(),
                    true,
                )
                .map_err(|e| {
                    to_py_indexed(
                        remap_subset_error(e.map_index(|slot| slot / 2), &existing_candidates),
                        None,
                    )
                })?;
                for (pair_index, &index) in existing_candidates.iter().enumerate() {
                    // An absent destination cannot alias its source. Other
                    // identity failures must stop this pair before a truncating
                    // WRITE rather than silently bypass the alias check.
                    let identity_error = identity_errors.remove(&(2 * pair_index)).or_else(|| {
                        identity_errors
                            .remove(&(2 * pair_index + 1))
                            .filter(|error| error.kind() != std::io::ErrorKind::NotFound)
                    });
                    if let Some(code) = identity_error {
                        data[index] = None;
                        errors.insert(index, code);
                        continue;
                    }
                    let source = attrs[2 * pair_index].as_ref();
                    let destination = attrs[2 * pair_index + 1].as_ref();
                    if let Some(destination) = destination
                        && let Err(error) =
                            check_copy_destination_identity(source.and_then(fs_obj_id), destination)
                    {
                        data[index] = None;
                        errors.insert(index, error);
                    }
                }
            }

            // Small sources are already buffered. Let oversized sources
            // finish reading before a truncating small write can overwrite
            // one of them, including through another name for the same file.
            if oversized.is_empty() {
                write_buffered_copies(fs, &dests, &mut data, 0..n, &mut copied, &mut errors)?;
                return Ok((copied, errors));
            }
            let oversized_sources: Vec<&Path> = oversized
                .iter()
                .map(|&index| sources[index].as_path())
                .collect();
            let identity_mask = AttrMask::SIZE | AttrMask::identity();
            let (attrs, stat_errors) = attrs_many_impl(fs, &oversized_sources, identity_mask, true)
                .map_err(|e| to_py_indexed(remap_subset_error(e, &oversized), None))?;
            for (subset_index, err_no) in stat_errors {
                errors.insert(oversized[subset_index], err_no);
            }
            let mut sizes = vec![None; n];
            let mut identity_candidates = Vec::new();
            let mut source_ids = Vec::new();
            for (&index, attrs) in oversized.iter().zip(attrs) {
                if let Some(attrs) = attrs {
                    if !attrs.returned.contains(AttrMask::SIZE) {
                        errors.insert(
                            index,
                            vfsi_core::internal::errors::invalid_reply(
                                "copy source metadata omitted its size",
                            ),
                        );
                        continue;
                    }
                    sizes[index] = Some(attrs.size);
                    identity_candidates.push(index);
                    source_ids.push(fs_obj_id(&attrs));
                }
            }

            // Symlink aliases do not increase nlink. Check every oversized
            // source before any extent can truncate the shared inode.
            if !identity_candidates.is_empty() {
                let candidate_dests: Vec<&Path> = identity_candidates
                    .iter()
                    .map(|&index| dests[index].as_path())
                    .collect();
                let (dest_attrs, dest_errors) =
                    attrs_many_impl(fs, &candidate_dests, AttrMask::identity(), true).map_err(
                        |e| to_py_indexed(remap_subset_error(e, &identity_candidates), None),
                    )?;
                for (subset_index, err_no) in dest_errors {
                    if err_no.kind() != std::io::ErrorKind::NotFound {
                        let index = identity_candidates[subset_index];
                        sizes[index] = None;
                        errors.insert(index, err_no);
                    }
                }
                for ((index, source_id), attrs) in identity_candidates
                    .into_iter()
                    .zip(source_ids)
                    .zip(dest_attrs)
                {
                    if let Some(attrs) = attrs
                        && let Err(error) = check_copy_destination_identity(source_id, &attrs)
                    {
                        sizes[index] = None;
                        errors.insert(index, error);
                    }
                }
            }
            let mut offsets = vec![0u64; n];
            let active: Vec<_> = (0..n)
                .filter(|&index| sizes[index].is_some() || data[index].is_some())
                .collect();
            let ends = copy_destination_boundaries(fs, &dests, &active)?;
            let mut start = 0;
            // Finish extent reads before buffered writes within a wave, so
            // independent copies can still read the original source contents.
            // Complete aliased destinations in their original request order.
            for end in ends {
                let mut remaining: Vec<_> = (start..end)
                    .filter(|&index| sizes[index].is_some())
                    .collect();
                while !remaining.is_empty() {
                    let ops: Vec<ExtentPair> = remaining
                        .iter()
                        .map(|&index| {
                            let length = sizes[index]
                                .unwrap_or(0)
                                .saturating_sub(offsets[index])
                                .min(COPY_CHUNK_SIZE as u64);
                            ExtentPair::from_os_paths(
                                &sources[index],
                                offsets[index],
                                &dests[index],
                                offsets[index],
                                Some(length),
                            )
                        })
                        .collect();
                    let outcomes = fs.copy_extents_with_counts(&ops).map_err(|cause| {
                        copy_error_with_completed(to_py_err(cause, None, None), &copied)
                    })?;
                    if outcomes.len() != remaining.len() {
                        let error = to_py_err(
                            vfsi_core::internal::errors::invalid_reply(
                                "copy outcome count differs from requests",
                            ),
                            None,
                            None,
                        );
                        return Err(copy_error_with_completed(error, &copied));
                    }
                    let mut next = Vec::new();
                    let mut terminal_error = None;
                    for ((&index, op), result) in remaining.iter().zip(&ops).zip(outcomes) {
                        let length = op.length.expect("copy chunks have explicit lengths");
                        match result {
                            Ok(count) => {
                                if count > length {
                                    if terminal_error.is_none() {
                                        terminal_error = Some(invalid_copy_reply(
                                            index,
                                            offsets[index],
                                            "copy returned more bytes than requested",
                                        )?);
                                    }
                                    continue;
                                }
                                offsets[index] += count;
                                if count < length || offsets[index] == sizes[index].unwrap_or(0) {
                                    copied[index] = Some(offsets[index]);
                                } else {
                                    next.push(index);
                                }
                            }
                            Err(error) => {
                                if let Err(error) = record_copy_failure(
                                    &mut errors,
                                    index,
                                    error,
                                    offsets[index],
                                    Some(length),
                                ) {
                                    terminal_error.get_or_insert(error);
                                }
                            }
                        }
                    }
                    if let Some(error) = terminal_error {
                        return Err(copy_error_with_completed(error, &copied));
                    }
                    remaining = next;
                }
                write_buffered_copies(fs, &dests, &mut data, start..end, &mut copied, &mut errors)?;
                start = end;
            }
            Ok((copied, errors))
        })
    }

    /// Recursively copy with bounded directory pages and native file-copy batches.
    #[pyo3(signature = (src, dst, symlinks=false))]
    fn cp_recursive(
        &self,
        py: Python<'_>,
        src: PathBuf,
        dst: PathBuf,
        symlinks: bool,
    ) -> PyResult<()> {
        self.with_mutation(py, true, move |fs| {
            fs.copy_tree_impl(&src, &dst, symlinks, false)
                .map_err(|e| to_py_err(e, Some(src.as_path()), None))
        })
    }

    /// Remove paths, recursively when requested.
    fn rm(&self, py: Python<'_>, paths: Vec<PathBuf>, recursive: bool) -> PyResult<()> {
        self.with_mutation(py, true, move |fs| {
            let refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
            check_namespace_outcomes(
                "rm",
                paths.iter().map(PathBuf::as_path),
                fs.remove_paths_impl(&refs, recursive),
            )
        })
    }

    // -- diagnostics ---------------------------------------------------------------

    /// Aggregate compound statistics since the last read (reset-on-read).
    fn compound_stats(&self) -> (u64, u64, u64, u64) {
        compound_stats()
    }

    fn rpc_stats(&self) -> (u64, u64) {
        rpc_stats()
    }
}

/// Aggregate compound statistics (count, ops, bytes, max ops), resetting.
#[pyfunction]
fn compound_stats_py() -> (u64, u64, u64, u64) {
    compound_stats()
}

/// Aggregate RPC round-trip statistics (calls, microseconds), resetting.
#[pyfunction]
fn rpc_stats_py() -> (u64, u64) {
    rpc_stats()
}

/// Register the shared native API in one protocol package's extension module.
pub fn register(m: &Bound<'_, PyModule>, version: &str) -> PyResult<()> {
    #[cfg(feature = "seaweedfs")]
    m.add_class::<seaweed::SeaweedMetrics>()?;
    m.add_class::<NfsClient>()?;
    #[cfg(all(feature = "nfs", target_os = "linux"))]
    m.add_class::<NativeReadCache>()?;
    #[cfg(all(feature = "nfs", target_os = "linux"))]
    {
        m.add_class::<window::NativeMemoryCache>()?;
    }
    #[cfg(feature = "nfs")]
    {
        m.add_class::<MountConfiguration>()?;
        m.add_function(wrap_pyfunction!(discover_mount, m)?)?;
    }
    m.add_function(wrap_pyfunction!(compound_stats_py, m)?)?;
    m.add_function(wrap_pyfunction!(rpc_stats_py, m)?)?;
    m.add("__version__", version)?;
    m.add("CAP_SERVER_COPY", Capabilities::SERVER_COPY.bits())?;
    m.add("CAP_POSIX_METADATA", Capabilities::POSIX_METADATA.bits())?;
    m.add("CAP_SYMLINKS", Capabilities::SYMLINKS.bits())?;
    m.add("CAP_HARDLINKS", Capabilities::HARDLINKS.bits())?;
    m.add("CAP_NON_UTF8_PATHS", Capabilities::NON_UTF8_PATHS.bits())?;
    m.add("CAP_LSTAT", Capabilities::LSTAT.bits())?;
    m.add("ERR_UNSUPPORTED", LEGACY_ERROR_UNSUPPORTED)?;
    Ok(())
}

// Protocol inspection belongs to the bindings, outside the native operation contracts.
trait BindingBackend: vfsi_sync::backend::VectorBackend {
    #[cfg(feature = "seaweedfs")]
    fn seaweed_writer(&mut self) -> PyResult<&mut vfsi_seaweedfs::SeaweedFs> {
        Err(PyValueError::new_err("requires a SeaweedFS client"))
    }

    #[cfg(all(feature = "nfs", target_os = "linux"))]
    fn attach_read_cache(&mut self, _: vfsi_cache::integration::Engine) -> bool {
        false
    }
    fn shutdown_backend(self: Box<Self>) -> IoResult<()> {
        Ok(())
    }

    fn listdir_following_path(
        &mut self,
        path: &Path,
        masks: AttrMask,
        budget: &mut vfsi_core::internal::TraversalBudget,
    ) -> vfsi_core::IoResult<Vec<VfAttrs>> {
        self.listdir_budgeted_impl(path, masks, budget, None)
    }

    fn directory_ignores_case(&mut self, _path: &Path) -> IoResult<bool> {
        Ok(false)
    }

    fn directory_is_empty(&mut self, path: &Path) -> IoResult<bool> {
        let mut empty = true;
        self.vlistdirs_impl(&[path], AttrMask::MODE, 1, false, &mut |_, _| {
            empty = false;
            false
        })
        .map_err(IndexedError::into_cause)?;
        Ok(empty)
    }
    fn remove_typed(
        &mut self,
        _files: &[FileOperand],
        _directories: bool,
    ) -> vfsi_core::EachResult<()> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
    fn copy_extents_with_counts(&mut self, _pairs: &[ExtentPair]) -> vfsi_core::EachResult<u64> {
        Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
    }
    #[cfg(feature = "nfs")]
    fn open_readers_with_attrs(
        &mut self,
        _paths: &[&Path],
        _mask: AttrMask,
    ) -> vfsi_core::VResult<(Vec<FileOperand>, Vec<VfAttrs>)> {
        Err(IndexedError::unattributed(std::io::Error::from(
            std::io::ErrorKind::Unsupported,
        )))
    }
    #[cfg(feature = "nfs")]
    fn attach_metrics(&mut self, _metrics: vfsi_nfs::telemetry::Telemetry) {}
    fn nfs_minorversion(&self) -> Option<u32> {
        None
    }
    fn nfs_server_identity(&self) -> Option<(&[u8], &[u8])> {
        None
    }
    fn max_reads_per_compound(&self) -> usize {
        usize::MAX
    }
    fn smb_dialect(&self) -> Option<u16> {
        None
    }
    #[cfg(feature = "smb")]
    fn copy_whole_files(
        &mut self,
        _sources: &[PathBuf],
        _dests: &[PathBuf],
        _max_total_bytes: usize,
    ) -> Option<PyResult<CopyManyResult>> {
        None
    }
}
#[cfg(any(test, feature = "dummy"))]
impl BindingBackend for PosixBackend {
    fn listdir_following_path(
        &mut self,
        path: &Path,
        masks: AttrMask,
        budget: &mut vfsi_core::internal::TraversalBudget,
    ) -> vfsi_core::IoResult<Vec<VfAttrs>> {
        PosixBackend::listdir_following_path(self, path, masks, budget)
    }

    fn remove_typed(
        &mut self,
        files: &[FileOperand],
        directories: bool,
    ) -> vfsi_core::EachResult<()> {
        self.remove_entries(files, Some(directories))
    }
    fn directory_ignores_case(&mut self, path: &Path) -> IoResult<bool> {
        PosixBackend::directory_ignores_case(self, path)
    }

    fn copy_extents_with_counts(&mut self, pairs: &[ExtentPair]) -> vfsi_core::EachResult<u64> {
        self.copy_data_with_counts(pairs)
    }
}
#[cfg(feature = "nfs")]
impl BindingBackend for vfsi_nfs::NfsVecFs {
    #[cfg(all(feature = "nfs", target_os = "linux"))]
    fn attach_read_cache(&mut self, engine: vfsi_cache::integration::Engine) -> bool {
        self.attach_cache(engine);
        true
    }
    fn attach_metrics(&mut self, metrics: vfsi_nfs::telemetry::Telemetry) {
        self.set_telemetry(Some(metrics));
    }

    fn shutdown_backend(self: Box<Self>) -> IoResult<()> {
        (*self).shutdown()
    }

    fn directory_is_empty(&mut self, path: &Path) -> IoResult<bool> {
        self.directory_is_empty(path)
    }

    fn directory_ignores_case(&mut self, path: &Path) -> IoResult<bool> {
        vfsi_nfs::NfsVecFs::directory_ignores_case(self, path)
    }

    fn copy_extents_with_counts(&mut self, pairs: &[ExtentPair]) -> vfsi_core::EachResult<u64> {
        self.copy_data_with_counts(pairs)
    }

    fn open_readers_with_attrs(
        &mut self,
        paths: &[&Path],
        mask: AttrMask,
    ) -> vfsi_core::VResult<(Vec<FileOperand>, Vec<VfAttrs>)> {
        vfsi_nfs::NfsVecFs::open_readers_with_attrs(self, paths, mask)
    }

    fn nfs_minorversion(&self) -> Option<u32> {
        Some(self.minorversion())
    }

    fn nfs_server_identity(&self) -> Option<(&[u8], &[u8])> {
        Some(self.server_identity())
    }

    fn max_reads_per_compound(&self) -> usize {
        vfsi_nfs::NfsVecFs::max_reads_per_compound(self)
    }
}
#[cfg(feature = "smb")]
impl BindingBackend for SmbVecFs {
    fn shutdown_backend(self: Box<Self>) -> IoResult<()> {
        (*self).shutdown()
    }

    fn smb_dialect(&self) -> Option<u16> {
        Some(self.dialect() as u16)
    }

    fn copy_whole_files(
        &mut self,
        sources: &[PathBuf],
        dests: &[PathBuf],
        max_total_bytes: usize,
    ) -> Option<PyResult<CopyManyResult>> {
        Some((|| {
            let files: Vec<_> = sources
                .iter()
                .map(|path| FileOperand::from_os_path(path))
                .collect();
            let mut identities: Vec<_> = (0..files.len()).map(|_| None).collect();
            let outcomes = self
                .read_copy_sources(
                    &files,
                    ReadAllOptions::new().with_max_total_bytes(max_total_bytes),
                    &mut identities,
                )
                .map_err(|cause| to_py_err(cause, None, None))?;
            let (data, mut errors) = split_read_all_outcomes(validate_read_all_outcomes(
                outcomes,
                sources.len(),
                max_total_bytes,
            ))
            .map_err(|error| to_py_indexed(error, None))?;
            let mut copied = vec![None; sources.len()];
            let ends = if sources.len() > 1
                && errors
                    .values()
                    .any(|error| error.kind() == std::io::ErrorKind::FileTooLarge)
            {
                let active: Vec<_> = (0..sources.len())
                    .filter(|&index| {
                        sources[index] != dests[index]
                            && errors.get(&index).is_none_or(|error| {
                                error.kind() == std::io::ErrorKind::FileTooLarge
                            })
                    })
                    .collect();
                copy_destination_boundaries(self, dests, &active)?
            } else {
                vec![sources.len()]
            };
            let mut start = 0;
            for end in ends {
                let wave = start..end;
                start = end;
                // Reuse buffered bytes captured before any destination changes.
                let indices = wave
                    .clone()
                    .filter(|&index| data[index].is_some())
                    .chain(wave.filter(|&index| data[index].is_none()));
                for index in indices {
                    let source = &sources[index];
                    let destination = &dests[index];
                    if let Some(error) = errors.get(&index) {
                        if error.kind() != std::io::ErrorKind::FileTooLarge {
                            continue;
                        }
                        errors.remove(&index);
                    }
                    if source == destination {
                        errors.insert(index, same_file_error());
                        continue;
                    }
                    let buffered = data[index].as_deref().map(|data| {
                        let identity = identities[index].take().unwrap_or_else(|| {
                            Err(vfsi_core::internal::errors::invalid_reply(
                                "SMB buffered copy is missing source identity",
                            ))
                        });
                        (data, identity)
                    });
                    let requested = buffered.as_ref().map(|(data, _)| data.len() as u64);
                    match self.copy_whole_file_with_progress(source, destination, buffered) {
                        Ok(Some(bytes)) => copied[index] = Some(bytes),
                        Ok(None) => {
                            errors.insert(index, same_file_error());
                        }
                        Err(error) => {
                            record_copy_failure(&mut errors, index, error, 0, requested)
                                .map_err(|error| copy_error_with_completed(error, &copied))?;
                        }
                    }
                }
            }
            Ok((copied, errors))
        })())
    }
}

#[cfg(test)]
mod error_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registered_capability_bits_remain_compatible() {
        Python::initialize();
        Python::attach(|py| {
            let module = PyModule::new(py, "_test").unwrap();
            register(&module, "test").unwrap();
            for (name, bits) in [
                ("CAP_SERVER_COPY", 1),
                ("CAP_POSIX_METADATA", 2),
                ("CAP_SYMLINKS", 4),
                ("CAP_HARDLINKS", 8),
                ("CAP_NON_UTF8_PATHS", 16),
                ("CAP_LSTAT", 32),
            ] {
                let value = module.getattr(name).unwrap().extract::<u64>().unwrap();
                assert_eq!(value, bits, "{name}");
            }
        });
    }

    #[test]
    #[ignore = "manual paired directory-sort performance control"]
    fn directory_sort_performance_control() {
        use std::os::unix::ffi::OsStringExt;
        for count in [3, 8, 16, 32, 1024] {
            for invalid in [false, true] {
                for order in ["sorted", "reversed", "shuffled"] {
                    let input: Vec<_> = (0..count)
                        .map(|i| {
                            let key = match order {
                                "sorted" => i,
                                "reversed" => count - i - 1,
                                _ => (i * 17) % count,
                            };
                            let mut path = format!("/directory/{key:06}/entry").into_bytes();
                            if invalid && i % 3 == 0 {
                                path.push(255);
                            }
                            VfAttrs {
                                file: FileOperand::from_os_path(Path::new(
                                    &std::ffi::OsString::from_vec(path),
                                )),
                                size: i as u64,
                                ..Default::default()
                            }
                        })
                        .collect();
                    let mut times = [Vec::new(), Vec::new()];
                    for round in 0..9 {
                        for optimized in if round % 2 == 0 {
                            [false, true]
                        } else {
                            [true, false]
                        } {
                            let mut entries = input.clone();
                            let start = std::time::Instant::now();
                            if optimized {
                                sort_directory_entries(&mut entries);
                            } else {
                                entries.sort_by(|a, b| {
                                    a.file
                                        .path()
                                        .unwrap()
                                        .to_string_lossy()
                                        .into_owned()
                                        .cmp(&b.file.path().unwrap().to_string_lossy().into_owned())
                                });
                            }
                            times[usize::from(optimized)].push(start.elapsed().as_nanos());
                            std::hint::black_box(entries);
                        }
                    }
                    for samples in &mut times {
                        samples.sort_unstable();
                    }
                    eprintln!(
                        "directory_sort count={count} invalid={invalid} order={order} baseline_ns={} optimized_ns={}",
                        times[0][4], times[1][4]
                    );
                }
            }
        }
    }

    #[test]
    fn directory_sort_preserves_lossy_string_order_and_stable_ties() {
        use std::os::unix::ffi::OsStringExt;
        for invalid in [false, true] {
            let mut paths = vec![
                b"/a/z".to_vec(),
                b"/a.b".to_vec(),
                b"/a/a".to_vec(),
                b"/z".to_vec(),
                b"/a".to_vec(),
            ];
            if invalid {
                paths.extend([b"/a/\xff".to_vec(), b"/a/\xfe".to_vec()]);
            }
            for repetitions in [1, 5] {
                let mut entries: Vec<_> = paths
                    .iter()
                    .cycle()
                    .take(paths.len() * repetitions)
                    .enumerate()
                    .map(|(index, path)| VfAttrs {
                        file: FileOperand::from_os_path(Path::new(&std::ffi::OsString::from_vec(
                            path.clone(),
                        ))),
                        size: index as u64,
                        ..Default::default()
                    })
                    .collect();
                let mut expected = entries.clone();
                expected
                    .sort_by_key(|entry| entry.file.path().unwrap().to_string_lossy().into_owned());
                sort_directory_entries(&mut entries);
                assert_eq!(
                    entries.iter().map(|entry| entry.size).collect::<Vec<_>>(),
                    expected.iter().map(|entry| entry.size).collect::<Vec<_>>()
                );
            }
        }
    }

    #[test]
    fn walk_rejects_invalid_depth_before_clamping_or_backend_io() {
        Python::initialize();
        Python::attach(|py| {
            let root = prr_test_support::TestRoot::new();
            let backend = prr_test_support::FaultBackend::new(&root.0, None);
            let attrs_calls = backend.attrs_calls.clone();
            let client = prr_test_support::client(backend);
            for depth in [65534, 65535, usize::MAX - 1] {
                let error = client
                    .walk(py, PathBuf::from("/"), false, Some(depth))
                    .unwrap_err();
                assert!(error.is_instance_of::<PyValueError>(py));
            }
            assert!(attrs_calls.lock().unwrap().is_empty());
            assert_eq!(checked_depth(201).unwrap().get(), 201);
            assert!(checked_depth(usize::MAX).unwrap().is_unlimited());
        });
    }

    #[test]
    fn referral_exceptions_preserve_diagnostics_paths_and_optional_indices() {
        Python::initialize();
        Python::attach(|py| {
            for index in [None, Some(0usize), Some(7)] {
                for source in [
                    vfsi_core::internal::errors::with_context(
                        vfsi_core::internal::errors::from_status(vfsi_core::StatusCode::Nfs(10019)),
                        "vread",
                        "/referred/file",
                    ),
                    vfsi_core::internal::errors::with_context(
                        vfsi_core::internal::errors::from_status(vfsi_core::StatusCode::Smb(
                            0xc000_0257,
                        )),
                        "vremove",
                        "/referred/file",
                    ),
                    vfsi_core::internal::errors::with_context(
                        std::io::Error::from(std::io::ErrorKind::Unsupported),
                        "SMB DFS referrals are unsupported; connect directly to the destination server/share",
                        "namespace",
                    ),
                    vfsi_core::internal::errors::from_rpc(vfsi_core::RpcError::op(0, 10019)),
                ] {
                    let diagnostic = source.to_string();
                    let error = to_py_err(source, Some(Path::new("/caller-path")), index);
                    assert!(error.is_instance_of::<PyNotImplementedError>(py));
                    let message = error.value(py).str().unwrap().to_string();
                    for text in [
                        diagnostic.as_str(),
                        "unsupported",
                        "connect directly",
                        "/caller-path",
                    ] {
                        assert!(message.contains(text), "missing {text:?}: {message}");
                    }
                    if let Some(index) = index {
                        assert_eq!(
                            error
                                .value(py)
                                .getattr("index")
                                .unwrap()
                                .extract::<usize>()
                                .unwrap(),
                            index
                        );
                    } else {
                        assert!(!error.value(py).hasattr("index").unwrap());
                    }
                }
            }
        });
    }

    #[test]
    fn unsupported_mapping_preserves_context_without_changing_other_exception_classes() {
        Python::initialize();
        Python::attach(|py| {
            let path = Path::new("/file");
            let source = vfsi_core::internal::errors::with_context(
                std::io::Error::from(std::io::ErrorKind::Unsupported),
                "vsetattrs",
                path,
            );
            let error = to_py_err(source, Some(path), None);
            assert!(error.is_instance_of::<PyNotImplementedError>(py));
            let message = error.value(py).str().unwrap().to_string();
            assert!(message.contains("vsetattrs"));
            assert_eq!(message.matches("/file").count(), 1);

            let missing = to_py_err(
                vfsi_core::internal::errors::from_status(vfsi_core::StatusCode::Nfs(ERR_NOENT)),
                Some(path),
                None,
            );
            assert!(missing.is_instance_of::<PyFileNotFoundError>(py));
            assert_eq!(
                missing
                    .value(py)
                    .getattr("errno")
                    .unwrap()
                    .extract::<u32>()
                    .unwrap(),
                ERR_NOENT
            );
            assert_eq!(
                missing
                    .value(py)
                    .getattr("filename")
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "/file"
            );

            // A coincident raw errno is not an NFS referral.
            let ordinary = to_py_err(std::io::Error::from_raw_os_error(10019), Some(path), None);
            assert!(ordinary.is_instance_of::<PyOSError>(py));
            assert!(!ordinary.is_instance_of::<PyNotImplementedError>(py));
            let transport = to_py_err(
                vfsi_core::internal::errors::transport(
                    vfsi_core::TransportKind::Other,
                    "connection lost",
                ),
                Some(path),
                None,
            );
            assert!(transport.is_instance_of::<PyConnectionError>(py));
            assert!(
                transport
                    .value(py)
                    .str()
                    .unwrap()
                    .to_string()
                    .contains("connection lost")
            );
        });
    }

    #[test]
    fn copy_fast_path_is_capped_at_extent_size() {
        assert_eq!(copy_fast_path_budget(4 * 1024 * 1024), 4 * 1024 * 1024);
        assert_eq!(copy_fast_path_budget(32 * 1024 * 1024), COPY_CHUNK_SIZE);
    }

    #[test]
    fn scalar_read_progress_and_end_position_are_checked() {
        Python::initialize();
        let read = |offset, length, data: Vec<u8>, eof| {
            let op = ReadOp::at(FileOperand::from_fd(7), offset, length);
            let result = ReadOutput {
                file: op.file.clone(),
                offset,
                data,
                eof,
            };
            one_read_result("pread", &op, Ok(vec![Ok(result)]))
        };
        assert!(read(0, 1, vec![], false).is_err());
        assert!(read(0, 0, vec![], false).is_ok());
        assert!(read(0, 0, vec![], true).is_err());
        assert!(read(0, 1, vec![], true).is_ok());
        assert!(read(u64::MAX, 1, vec![1], true).is_err());
    }

    #[test]
    fn scalar_read_result_contract_is_validated() {
        Python::initialize();
        let op = ReadOp::at(FileOperand::from_fd(7), 11, 3);
        assert!(one_read_result("pread", &op, Ok(Vec::new())).is_err());
        assert!(
            one_read_result(
                "pread",
                &op,
                Ok(vec![Ok(ReadOutput {
                    file: FileOperand::from_fd(8),
                    offset: 11,
                    data: vec![1],
                    eof: false,
                })]),
            )
            .is_err()
        );

        let second = ReadOp::at(FileOperand::from_fd(8), 11, 3);
        let swapped = [
            ReadOutput {
                file: second.file.clone(),
                offset: 11,
                data: vec![2],
                eof: false,
            },
            ReadOutput {
                file: op.file.clone(),
                offset: 11,
                data: vec![1],
                eof: false,
            },
        ];
        assert!(validate_read_completion("read_many", 0, &op, &swapped[0]).is_err());
        assert!(validate_read_completion("read_many", 1, &second, &swapped[1]).is_err());
        assert!(
            one_read_result(
                "pread",
                &op,
                Ok(vec![Ok(ReadOutput {
                    file: FileOperand::from_fd(7),
                    offset: 12,
                    data: vec![1],
                    eof: false,
                })]),
            )
            .is_err()
        );
        assert!(
            one_read_result(
                "pread",
                &op,
                Ok(vec![Ok(ReadOutput {
                    file: FileOperand::from_fd(7),
                    offset: 11,
                    data: vec![1; 4],
                    eof: false,
                })]),
            )
            .is_err()
        );
    }

    #[test]
    fn scalar_read_failure_retains_confirmed_prefix() {
        Python::initialize();
        use vfsi_core::{IoProgress, OpError};
        Python::attach(|py| {
            let fd = FileOperand::from_fd(7);
            let failure = |start| {
                OpError::failed(
                    std::io::Error::from_raw_os_error(libc::EIO),
                    Some(IoProgress::Read(vfsi_core::api::ReadOutput::owned(
                        start,
                        b"ab".to_vec(),
                        false,
                    ))),
                )
            };
            for offset in [VfOffset::Cur, VfOffset::At(11)] {
                let op = ReadOp::new(fd.clone(), offset, 3);
                let error = one_read_result("read", &op, Ok(vec![Err(failure(11))])).unwrap_err();
                let error = error.value(py);
                assert_eq!(
                    error.getattr("errno").unwrap().extract::<i32>().unwrap(),
                    libc::EIO
                );
                assert_eq!(
                    error
                        .getattr("failure_state")
                        .unwrap()
                        .extract::<String>()
                        .unwrap(),
                    "failed"
                );
                assert_eq!(
                    error
                        .getattr("read_offset")
                        .unwrap()
                        .extract::<u64>()
                        .unwrap(),
                    11
                );
                assert!(
                    !error
                        .getattr("read_eof")
                        .unwrap()
                        .extract::<bool>()
                        .unwrap()
                );
                assert_eq!(
                    error
                        .getattr("read_prefix")
                        .unwrap()
                        .cast::<PyBytes>()
                        .unwrap()
                        .as_bytes(),
                    b"ab"
                );
            }

            let overflowing = ReadOp::at(fd.clone(), u64::MAX, 2);
            let invalid = one_read_result("pread", &overflowing, Ok(vec![Err(failure(u64::MAX))]))
                .unwrap_err();
            assert!(!invalid.value(py).hasattr("read_prefix").unwrap());

            let op = ReadOp::at(fd, 12, 3);
            let invalid = one_read_result("pread", &op, Ok(vec![Err(failure(11))])).unwrap_err();
            assert!(!invalid.value(py).hasattr("read_prefix").unwrap());
        });
    }

    #[test]
    fn positional_write_failure_must_fit_the_requested_offset() {
        Python::initialize();
        Python::attach(|py| {
            for (offset, append, valid) in [
                (u64::MAX, false, false),
                (u64::MAX - 1, false, true),
                (u64::MAX, true, true),
            ] {
                let op = WriteOp::at(FileOperand::from_fd(7), offset, vec![1, 2]);
                let failure = vfsi_core::OpError::failed(
                    std::io::Error::from_raw_os_error(libc::EIO),
                    Some(vfsi_core::IoProgress::Write { bytes_written: 1 }),
                );
                let err =
                    one_write_result("pwrite", &op, Ok(vec![Err(failure)]), append).unwrap_err();
                assert_eq!(err.value(py).hasattr("bytes_written").unwrap(), valid);
            }
        });
    }

    #[test]
    fn scalar_write_result_contract_is_validated() {
        Python::initialize();
        use vfsi_core::{IoProgress, OpError};
        Python::attach(|py| {
            let op = WriteOp::at(FileOperand::from_fd(7), 11, vec![1, 2, 3]);
            assert!(one_write_result("pwrite", &op, Ok(Vec::new()), false).is_err());
            assert!(
                one_write_result(
                    "pwrite",
                    &op,
                    Ok(vec![Ok(WriteOutput {
                        file: FileOperand::from_fd(7),
                        offset: 11,
                        bytes_written: 4,
                        stable: true,
                    })]),
                    false,
                )
                .is_err()
            );
            let error = OpError::failed(
                std::io::Error::from_raw_os_error(libc::EIO),
                Some(IoProgress::Write { bytes_written: 4 }),
            );
            let error = one_write_result("pwrite", &op, Ok(vec![Err(error)]), false).unwrap_err();
            assert_eq!(
                error
                    .value(py)
                    .getattr("transport_kind")
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "invalid_reply"
            );
            assert!(!error.value(py).hasattr("bytes_written").unwrap());
        });
    }

    #[test]
    fn uncertain_remove_outcome_has_priority_over_earlier_known_failure() {
        Python::initialize();
        let paths = [PathBuf::from("/missing"), PathBuf::from("/uncertain")];
        let missing = || {
            Err(vfsi_core::OpError::failed(
                std::io::Error::from_raw_os_error(libc::ENOENT),
                None,
            ))
        };
        Python::attach(|py| {
            let known = check_namespace_outcomes(
                "remove_many",
                paths.iter().map(PathBuf::as_path),
                Ok(vec![missing(), Ok(())]),
            )
            .unwrap_err();
            assert_eq!(
                known
                    .value(py)
                    .getattr("index")
                    .unwrap()
                    .extract::<usize>()
                    .unwrap(),
                0
            );
            let error = check_namespace_outcomes(
                "remove_many",
                paths.iter().map(PathBuf::as_path),
                Ok(vec![
                    missing(),
                    Err(vfsi_core::OpError::unknown(
                        std::io::Error::from_raw_os_error(libc::EIO),
                        None,
                    )),
                ]),
            )
            .unwrap_err();
            let value = error.value(py);
            assert_eq!(
                value.getattr("index").unwrap().extract::<usize>().unwrap(),
                1
            );
            assert_eq!(
                value
                    .getattr("filename")
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "/uncertain"
            );
            assert_eq!(
                value
                    .getattr("failure_state")
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "unknown"
            );
        });
    }

    #[test]
    fn uncertain_rename_outcome_has_priority_and_original_source_index() {
        Python::initialize();
        Python::attach(|py| {
            let root = prr_test_support::TestRoot::new();
            std::fs::write(root.0.join("known"), b"known").unwrap();
            std::fs::write(root.0.join("ambiguous"), b"ambiguous").unwrap();
            let mut backend = prr_test_support::FaultBackend::new(&root.0, None);
            backend.rename_item_errors.push((
                2,
                vfsi_core::OpError::unknown(std::io::Error::from_raw_os_error(libc::EIO), None),
            ));
            let client = prr_test_support::client(backend);
            let error = client
                .rename_many(
                    py,
                    [
                        ("/missing", "/ignored"),
                        ("/known", "/moved"),
                        ("/ambiguous", "/possibly-moved"),
                    ]
                    .into_iter()
                    .map(|(source, target)| (PathBuf::from(source), PathBuf::from(target)))
                    .collect(),
                )
                .unwrap_err();
            let value = error.value(py);
            assert_eq!(
                value.getattr("index").unwrap().extract::<usize>().unwrap(),
                2
            );
            assert_eq!(
                value
                    .getattr("filename")
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "/ambiguous"
            );
            assert_eq!(
                value
                    .getattr("failure_state")
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "unknown"
            );
            assert_eq!(std::fs::read(root.0.join("moved")).unwrap(), b"known");
            assert_eq!(
                std::fs::read(root.0.join("possibly-moved")).unwrap(),
                b"ambiguous"
            );
        });
    }

    #[test]
    fn malformed_sibling_takes_priority_over_a_definite_write_failure() {
        Python::initialize();
        Python::attach(|py| {
            for overreport in [true, false] {
                let root = prr_test_support::TestRoot::new();
                let mut backend = prr_test_support::FaultBackend::new(&root.0, None);
                backend.write_overreports = overreport;
                backend.write_item_errors.push((
                    1,
                    vfsi_core::OpError::failed(std::io::ErrorKind::PermissionDenied.into(), None),
                ));
                if !overreport {
                    backend.write_item_errors.push((
                        2,
                        vfsi_core::OpError::failed(
                            std::io::ErrorKind::WriteZero.into(),
                            Some(vfsi_core::IoProgress::Write { bytes_written: 5 }),
                        ),
                    ));
                }
                let client = prr_test_support::client(backend);
                let error = client
                    .write_many(
                        py,
                        ["/first", "/second", "/third"].map(PathBuf::from).to_vec(),
                        vec![b"data".to_vec(); 3],
                        true,
                    )
                    .unwrap_err();
                let value = error.value(py);
                assert_eq!(
                    value
                        .getattr("failure_state")
                        .unwrap()
                        .extract::<String>()
                        .unwrap(),
                    "unknown"
                );
                assert_eq!(
                    value.getattr("index").unwrap().extract::<usize>().unwrap(),
                    if overreport { 0 } else { 2 }
                );
                assert_eq!(
                    value
                        .getattr("_completed_writes")
                        .unwrap()
                        .extract::<Vec<usize>>()
                        .unwrap(),
                    if overreport { vec![2] } else { vec![0] }
                );
            }
        });
    }

    #[test]
    fn uncertain_named_write_reports_original_slot_and_confirmed_prefix() {
        Python::initialize();
        Python::attach(|py| {
            let root = prr_test_support::TestRoot::new();
            let mut backend = prr_test_support::FaultBackend::new(&root.0, None);
            backend.write_item_errors.extend([
                (
                    3,
                    vfsi_core::OpError::failed(
                        std::io::Error::from_raw_os_error(libc::ENOSPC),
                        Some(vfsi_core::IoProgress::Write { bytes_written: 1 }),
                    ),
                ),
                (
                    0,
                    vfsi_core::OpError::not_attempted(std::io::Error::from_raw_os_error(
                        libc::ENOENT,
                    )),
                ),
                (
                    2,
                    vfsi_core::OpError::unknown(
                        std::io::Error::from_raw_os_error(libc::ETIMEDOUT),
                        Some(vfsi_core::IoProgress::Write { bytes_written: 2 }),
                    ),
                ),
            ]);
            let client = prr_test_support::client(backend);
            let error = client
                .write_many(
                    py,
                    ["/missing/file", "/written", "/ambiguous", "/partial"]
                        .into_iter()
                        .map(PathBuf::from)
                        .collect(),
                    vec![b"data".to_vec(); 4],
                    true,
                )
                .unwrap_err();
            let value = error.value(py);
            assert_eq!(
                value.getattr("index").unwrap().extract::<usize>().unwrap(),
                2
            );
            assert_eq!(
                value
                    .getattr("filename")
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "/ambiguous"
            );
            assert_eq!(
                value
                    .getattr("failure_state")
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "unknown"
            );
            assert_eq!(
                value
                    .getattr("bytes_written")
                    .unwrap()
                    .extract::<usize>()
                    .unwrap(),
                2
            );
            assert_eq!(
                value
                    .getattr("_completed_writes")
                    .unwrap()
                    .extract::<Vec<usize>>()
                    .unwrap(),
                vec![1]
            );
            assert_eq!(
                value
                    .getattr("_partial_writes")
                    .unwrap()
                    .extract::<Vec<(usize, usize)>>()
                    .unwrap(),
                vec![(3, 1)]
            );
            assert_eq!(std::fs::read(root.0.join("written")).unwrap(), b"data");
        });
    }

    #[test]
    fn copy_failure_translates_prior_extent_progress() {
        Python::initialize();
        let mut errors = ErrorMap::new();
        let cause = std::io::Error::from_raw_os_error(libc::ENOENT);
        let partial = vfsi_core::IoProgress::Write { bytes_written: 4 };
        record_copy_failure(
            &mut errors,
            2,
            vfsi_core::OpError::failed(cause, Some(partial)),
            16,
            Some(8),
        )
        .unwrap();
        Python::attach(|py| {
            let result = errors.into_pyobject(py).unwrap();
            let error = result.get_item(2).unwrap().unwrap();
            assert_eq!(
                error.getattr("errno").unwrap().extract::<i32>().unwrap(),
                libc::ENOENT
            );
            assert_eq!(
                error
                    .getattr("bytes_written")
                    .unwrap()
                    .extract::<u64>()
                    .unwrap(),
                20
            );
        });
    }

    #[test]
    fn path_result_cannot_cross_the_descriptor_boundary() {
        Python::initialize();
        assert!(descriptor("open", &FileOperand::from_path("/not-a-descriptor")).is_err());
    }
}

#[cfg(test)]
mod object_identity_tests {
    use super::*;
    #[test]
    fn fs_obj_id_distinguishes_filesystems_and_requires_both_returned_fields() {
        let a = VfAttrs {
            fs_id: 0,
            fileid: 0,
            returned: AttrMask::identity(),
            ..Default::default()
        };
        let b = VfAttrs {
            fs_id: 1,
            ..a.clone()
        };
        assert_eq!(fs_obj_id(&a), Some(vfsi_core::FsObjId::new(0, 0)));
        assert_ne!(fs_obj_id(&a), fs_obj_id(&b));
        for returned in [AttrMask::FILEID, AttrMask::FS_ID, AttrMask::empty()] {
            assert_eq!(
                fs_obj_id(&VfAttrs {
                    returned,
                    ..a.clone()
                }),
                None
            );
        }
    }
}

#[cfg(test)]
mod aggregate_listdir_error_tests {
    use super::*;
    use vfsi_sync::backend::{HandleBackend, VectorBackend};

    #[derive(Default)]
    struct ListingBackend {
        pages: Vec<(PathBuf, VfAttrs)>,
        error: Option<IndexedError>,
        vector_entries: usize,
        scalar_entries: usize,
        visits: Vec<PathBuf>,
        empty_visits: bool,
    }

    impl HandleBackend for ListingBackend {
        fn vfsync_impl(
            &mut self,
            files: &[FileOperand],
            _mode: vfsi_sync::api::SyncMode,
        ) -> vfsi_sync::EachResult<()> {
            Ok(files
                .iter()
                .map(|file| {
                    self.sync_data(file)
                        .map_err(|cause| vfsi_sync::OpError::unknown(cause, None))
                })
                .collect())
        }
        fn sync_data(&mut self, _: &FileOperand) -> vfsi_core::IoResult<()> {
            unreachable!()
        }
        fn open_impl(&mut self, _: &vfsi_core::OpenOp) -> vfsi_core::IoResult<FileOperand> {
            unreachable!()
        }
        fn vclose_impl(&mut self, files: &[vfsi_core::FileOperand]) -> vfsi_core::EachResult<()> {
            Ok(files
                .iter()
                .map(|file| {
                    self.close_impl(file)
                        .map_err(|error| vfsi_core::OpError::unknown(error, None))
                })
                .collect())
        }

        fn close_impl(&mut self, _: &FileOperand) -> vfsi_core::IoResult<()> {
            unreachable!()
        }
        fn read_impl(&mut self, _: &ReadOp) -> vfsi_core::IoResult<ReadOutput> {
            unreachable!()
        }
        fn write_impl(
            &mut self,
            _: WriteOp<&FileOperand, &[u8]>,
        ) -> vfsi_core::IoResult<WriteOutput> {
            unreachable!()
        }
        fn seek_impl(&mut self, _: &FileOperand, _: std::io::SeekFrom) -> vfsi_core::IoResult<u64> {
            unreachable!()
        }
        fn metadata_impl(
            &mut self,
            _: vfsi_core::api::Target<'_, FileOperand>,
            _: vfsi_core::api::AttrsOptions,
        ) -> vfsi_core::IoResult<VfAttrs> {
            unreachable!()
        }
        fn set_attributes_impl(
            &mut self,
            _: &vfsi_core::api::SetAttrsOp<vfsi_core::api::Target<'_, FileOperand>>,
        ) -> vfsi_core::IoResult<()> {
            unreachable!()
        }
    }

    impl VectorBackend for ListingBackend {
        fn vopen_raw_impl(
            &mut self,
            paths: &[&std::path::Path],
            flags: &[i32],
            modes: &[u32],
        ) -> vfsi_sync::EachResult<vfsi_sync::FileOperand> {
            if paths.len() != flags.len() || paths.len() != modes.len() {
                return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
            }
            Ok(paths
                .iter()
                .zip(flags)
                .zip(modes)
                .map(|((path, flags), mode)| {
                    self.open_raw_impl(path, *flags, *mode).map_err(|cause| {
                        if vfsi_core::transport_kind(&cause).is_some() {
                            vfsi_sync::OpError::unknown(cause, None)
                        } else {
                            vfsi_sync::OpError::failed(cause, None)
                        }
                    })
                })
                .collect())
        }

        fn vread_impl(&mut self, _: &[ReadOp]) -> vfsi_sync::EachResult<vfsi_sync::ReadOutput> {
            unreachable!()
        }
        fn vlistdirs_impl(
            &mut self,
            dirs: &[&Path],
            _: AttrMask,
            _: usize,
            _: bool,
            callback: &mut dyn FnMut(&VfAttrs, &Path) -> bool,
        ) -> vfsi_core::VResult<()> {
            assert_eq!(
                dirs.iter().copied().collect::<HashSet<_>>().len(),
                dirs.len()
            );
            if let Some(error) = self.error.take() {
                return Err(error);
            }
            for (directory, entry) in &self.pages {
                self.vector_entries += 1;
                if !callback(entry, directory) {
                    break;
                }
            }
            Ok(())
        }
        fn listdir_budgeted_impl(
            &mut self,
            dir: &Path,
            masks: AttrMask,
            budget: &mut vfsi_core::internal::TraversalBudget,
            budget_operation: Option<&'static str>,
        ) -> vfsi_core::IoResult<Vec<VfAttrs>> {
            vfsi_sync::backend::helpers::collect_streamed_directory_entries(
                self,
                dir,
                masks,
                budget,
                budget_operation,
            )
        }

        fn visit_dir_impl(
            &mut self,
            dir: &Path,
            _: AttrMask,
            _: usize,
            callback: &mut dyn FnMut(&VfAttrs) -> bool,
        ) -> vfsi_core::IoResult<()> {
            self.visits.push(dir.to_path_buf());
            if !self.empty_visits {
                for (_, entry) in self.pages.iter().filter(|(directory, _)| directory == dir) {
                    self.scalar_entries += 1;
                    if !callback(entry) {
                        break;
                    }
                }
            }
            Ok(())
        }
    }

    impl BindingBackend for ListingBackend {}

    fn pages(names: &[&str]) -> Vec<(PathBuf, VfAttrs)> {
        names
            .iter()
            .map(|name| {
                let path = Path::new(name);
                (
                    path.parent().unwrap().to_path_buf(),
                    VfAttrs {
                        file: FileOperand::from_os_path(path),
                        ..VfAttrs::default()
                    },
                )
            })
            .collect()
    }

    #[test]
    fn scalar_listing_stops_at_the_first_over_budget_path() {
        let mut backend = ListingBackend {
            pages: pages(&["/dir/one", "/dir/two", "/dir/three"]),
            ..Default::default()
        };
        let limit = "/dir/one".len();
        let error = collect_directory_results(&mut backend, Path::new("/dir"), 10, limit, true)
            .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EFBIG));
        assert_eq!(backend.scalar_entries, 2);
    }

    #[test]
    fn cold_default_walk_stops_at_the_first_over_budget_path() {
        let mut backend = ListingBackend {
            pages: pages(&["/dir/one", "/dir/two", "/dir/three"]),
            ..Default::default()
        };
        let options = ListDirOptions::new()
            .with_recursive(true)
            .with_max_entries(10)
            .with_max_path_bytes("/dir/one".len());
        let error = match backend.walk_with_options_impl(
            Path::new("/dir"),
            full_mask(),
            options,
            &mut |_, _| {},
        ) {
            Ok(_) => panic!("walk exceeded its path budget"),
            Err(error) => error,
        };
        assert_eq!(vfsi_core::internal::errors::to_errno(&error), libc::EFBIG);
        assert_eq!(backend.scalar_entries, 2);
    }

    #[test]
    fn unique_listings_preserve_request_order_at_exact_budget() {
        let paths = vec!["/b".into(), "/empty".into(), "/a".into()];
        let mut backend = ListingBackend {
            pages: pages(&["/a/1", "/b/1", "/a/2"]),
            ..Default::default()
        };
        let groups = aggregate_listdirs(&mut backend, &paths, 3, 12).unwrap();
        assert_eq!(groups.iter().map(Vec::len).collect::<Vec<_>>(), [1, 0, 2]);
        assert_eq!(groups[0][0].file.path(), Some(Path::new("/b/1")));
        assert!(backend.visits.is_empty());
    }

    #[test]
    fn completed_interleaved_groups_preserve_duplicates_without_scalar_listing() {
        let paths = vec!["/a".into(), "/b".into(), "/a".into()];
        let mut backend = ListingBackend {
            pages: pages(&["/a/1", "/b/1", "/a/2"]),
            ..Default::default()
        };
        let groups = aggregate_listdirs(&mut backend, &paths, 5, 20).unwrap();
        assert_eq!(groups.iter().map(Vec::len).collect::<Vec<_>>(), [2, 1, 2]);
        assert_eq!(
            groups[0]
                .iter()
                .map(|entry| entry.file.path())
                .collect::<Vec<_>>(),
            groups[2]
                .iter()
                .map(|entry| entry.file.path())
                .collect::<Vec<_>>()
        );
        assert_eq!(backend.vector_entries, 3);
        assert!(backend.visits.is_empty());
    }

    #[test]
    fn interleaved_entry_overflow_checks_the_original_prefix() {
        let paths = vec!["/a".into(), "/b".into()];
        let mut backend = ListingBackend {
            pages: pages(&["/a/1", "/b/1", "/a/2", "/a/3", "/b/2"]),
            ..Default::default()
        };
        let error = aggregate_listdirs(&mut backend, &paths, 2, 100).unwrap_err();
        assert_eq!(
            (error.cause().raw_os_error(), error.index()),
            (Some(libc::EFBIG), Some(0))
        );
        assert_eq!(backend.vector_entries, 3);
        assert_eq!(backend.scalar_entries, 3);
        assert_eq!(backend.visits.as_slice(), &paths[..1]);
    }

    #[test]
    fn byte_overflow_stops_both_vector_and_prefix_before_unrelated_entries() {
        let paths = vec!["/a".into(), "/b".into()];
        let mut backend = ListingBackend {
            pages: pages(&["/a/too-long", "/b/1", "/b/2"]),
            ..Default::default()
        };
        let error = aggregate_listdirs(&mut backend, &paths, 100, 1).unwrap_err();
        assert_eq!(
            (error.cause().raw_os_error(), error.index()),
            (Some(libc::EFBIG), Some(0))
        );
        assert_eq!(backend.vector_entries, 1);
        assert_eq!(backend.scalar_entries, 1);
        assert_eq!(backend.visits.as_slice(), &paths[..1]);
    }

    #[test]
    fn indexed_and_unattributed_transport_errors_never_replay_listings() {
        let paths = vec!["/a".into(), "/b".into()];
        for index in [None, Some(1)] {
            let mut backend = ListingBackend {
                error: Some(match index {
                    Some(index) => IndexedError::at(
                        index,
                        vfsi_core::internal::errors::transport(
                            vfsi_core::TransportKind::Other,
                            "connection lost",
                        ),
                    ),
                    None => IndexedError::unattributed(vfsi_core::internal::errors::transport(
                        vfsi_core::TransportKind::Other,
                        "connection lost",
                    )),
                }),
                ..Default::default()
            };
            let error = aggregate_listdirs(&mut backend, &paths, 100, 100).unwrap_err();
            assert!(vfsi_core::transport_kind(error.cause()).is_some());
            assert_eq!(error.index(), index);
            assert!(backend.visits.is_empty());
        }
    }

    #[test]
    fn aggregate_error_mapping_rejects_indices_outside_the_unique_inputs() {
        let paths = vec!["/a".into(), "/a".into(), "/b".into()];
        for index in [2, 99] {
            for source in [
                std::io::Error::from_raw_os_error(libc::ENOENT),
                vfsi_core::internal::errors::transport(
                    vfsi_core::TransportKind::Other,
                    "connection lost",
                ),
            ] {
                let mut backend = ListingBackend {
                    error: Some(IndexedError::at(index, source)),
                    ..Default::default()
                };
                let error = aggregate_listdirs(&mut backend, &paths, 100, 100).unwrap_err();
                assert_eq!(error.index(), None);
                assert_eq!(
                    vfsi_core::transport_kind(error.cause()),
                    Some(vfsi_core::TransportKind::InvalidReply)
                );
                assert!(
                    backend.visits.is_empty(),
                    "malformed errors must not replay listings"
                );
            }
        }
    }

    #[test]
    fn a_concurrent_shrink_does_not_publish_interrupted_groups() {
        let paths = vec!["/a".into()];
        let mut backend = ListingBackend {
            pages: pages(&["/a/1", "/a/2"]),
            empty_visits: true,
            ..Default::default()
        };
        let error = aggregate_listdirs(&mut backend, &paths, 1, 100).unwrap_err();
        assert_eq!(
            (error.cause().raw_os_error(), error.index()),
            (Some(libc::EFBIG), Some(0))
        );
        assert_eq!(backend.vector_entries, 2);
        assert_eq!(backend.visits, paths);
    }

    #[test]
    fn unattributed_transport_error_does_not_name_first_input_path() {
        let paths = vec![PathBuf::from("/first"), PathBuf::from("/second")];
        let error = vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Other,
            "connection lost",
        );

        let (error, index) =
            remap_aggregate_listdir_error(IndexedError::unattributed(error), &[0, 1], &paths);

        assert_eq!(error.index(), None);
        assert_eq!(index, None);
    }
}

#[cfg(test)]
mod prr_oct13_round13;
#[cfg(test)]
mod prr_test_support;

#[cfg(test)]
mod prr_oct13_round14;

#[cfg(test)]
mod prr_oct13_round16;

#[cfg(test)]
mod prr_oct14b_round10;

#[cfg(test)]
mod prr_oct14c_round07;

#[cfg(test)]
mod copy_identity_tests;

#[cfg(all(test, feature = "smb"))]
mod smb_connection_tests;

#[cfg(test)]
mod vector_read_tests;

#[cfg(test)]
mod fork_tests {
    use super::*;

    #[test]
    fn abandoning_inherited_native_client_does_not_acquire_its_locks() {
        Python::initialize();
        Python::attach(|py| {
            let client = Py::new(
                py,
                NfsClient {
                    #[cfg(all(feature = "nfs", target_os = "linux"))]
                    leases: Default::default(),
                    #[cfg(all(feature = "nfs", target_os = "linux"))]
                    cache: Default::default(),
                    owner_pid: std::process::id(),
                    fs: Mutex::new(None),
                    append_fds: Mutex::new(HashSet::new()),
                    read_all_max_total_bytes: 1,
                    directory_max_entries: 1,
                    directory_max_path_bytes: 1,
                    walk_max_depth: 1,
                },
            )
            .unwrap();
            let bound = client.bind(py);
            let state = bound.borrow();
            let backend = state.fs.lock().unwrap();
            let append = state.append_fds.lock().unwrap();
            let client = client.clone_ref(py);
            let (done, completion) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                Python::attach(|py| {
                    let result = client.bind(py).call_method0("_abandon_after_fork");
                    done.send(result.is_ok()).unwrap();
                });
            });
            let (completion, finished_while_locked) = py.detach(move || {
                let finished = completion.recv_timeout(std::time::Duration::from_secs(2));
                (completion, finished.unwrap_or(false))
            });
            drop(append);
            drop(backend);
            py.detach(|| worker.join().unwrap());
            drop(completion);
            assert!(finished_while_locked);
        });
    }
}
