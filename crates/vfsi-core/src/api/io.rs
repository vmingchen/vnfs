//! Explicit standard-I/O interoperability through the portable vector API.
use super::{
    Attributes, AttrsOptions, Error, ReadOp, ReadOptions, Target, Vfsi, VfsiExt, WriteOp,
    WriteOptions,
};
use std::io::{self, Read, Seek, SeekFrom, Write};

/// Durability requested for every handle in a synchronization vector.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncMode {
    /// File data, using fdatasync where available.
    Data,
    /// File data and metadata supported by the backend.
    All,
}

/// Borrowed standard-I/O adapter with its own cursor, initially zero.
/// Every I/O request uses the supplied client's vector engine. The file stays
/// owned by the caller. `read_to_end` and `read_to_string` bound newly collected
/// bytes by the client's read budget. A failed read returns its error at
/// the current position. Collecting reads retain bytes from earlier successful
/// reads and advance the cursor only for those successes.
/// Explicitly allocated caller buffers remain caller-managed. `write_all` uses
/// the standard `Write` loop over single-wave vector writes: acknowledged short
/// writes advance the cursor, and interruption retries only the remaining bytes.
/// A prefix carried by a failed write is acknowledged first; the saved error is
/// reported before further I/O, on flush, or on seek. Re-establish that unresolved
/// cursor with an explicit seek after observing the error. Nonempty write_all
/// reports its saved failure even when the entire payload was acknowledged.
/// An uncertain write without a confirmed prefix or a malformed write reply
/// also leaves the cursor unresolved. Reconcile the file and seek explicitly
/// before resuming I/O.
pub(super) struct StdIo<'a, C: Vfsi + ?Sized> {
    client: &'a C,
    file: &'a C::File,
    cursor: Cursor,
}

enum Cursor {
    At(u64),
    // A failed write may have changed the file without reporting its offset.
    Unresolved(Option<io::Error>),
}
impl<'a, C: Vfsi + ?Sized> StdIo<'a, C> {
    pub(super) fn new(client: &'a C, file: &'a C::File) -> Self {
        Self {
            client,
            file,
            cursor: Cursor::At(0),
        }
    }

    fn report_pending_error(&mut self) -> io::Result<()> {
        let error = match &mut self.cursor {
            Cursor::At(_) => return Ok(()),
            Cursor::Unresolved(pending) => pending,
        };
        error.take().map_or(Ok(()), Err)
    }

    fn known_position(&self) -> io::Result<u64> {
        match self.cursor {
            Cursor::At(position) => Ok(position),
            Cursor::Unresolved(_) => Err(io::Error::other(
                "failed write left the cursor unresolved; inspect the error and seek explicitly",
            )),
        }
    }

    fn read_at(&mut self, buffer: &mut [u8], budget: usize) -> io::Result<(usize, bool)> {
        if buffer.is_empty() {
            return Ok((0, false));
        }
        self.report_pending_error()?;
        let position = self.known_position()?;
        let length = buffer.len().min(budget);
        if !buffer.is_empty() && length == 0 {
            return Err(std::io::Error::from_raw_os_error(libc::EFBIG));
        }
        position
            .checked_add(length as u64)
            .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EOVERFLOW))?;
        let values = self.client.vread(
            [ReadOp::into(self.file, position, &mut buffer[..length])],
            ReadOptions::new().with_max_total_bytes(std::num::NonZeroUsize::new(budget).unwrap()),
        )?;
        if values.len() != 1 {
            return Err(invalid("invalid read count"));
        }
        let value = values
            .into_iter()
            .next()
            .expect("validated read count")
            .map_err(|error| {
                if error.progress().is_some() {
                    return invalid("unexpected progress on failed read");
                }
                error.into_std_read_cause()
            })?;
        if value.offset() != position
            || value.data().is_some()
            || value.bytes_read() > length
            || (length != 0 && value.bytes_read() == 0 && !value.eof())
        {
            return Err(invalid("invalid read progress"));
        }
        self.cursor = Cursor::At(position + value.bytes_read() as u64);
        Ok((value.bytes_read(), value.eof()))
    }
    fn read_uninterrupted(
        &mut self,
        buffer: &mut [u8],
        budget: usize,
    ) -> io::Result<(usize, bool)> {
        loop {
            match self.read_at(buffer, budget) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => return result,
            }
        }
    }
    fn invalid_write_reply(&mut self, message: &'static str) -> Error {
        self.cursor = Cursor::Unresolved(None);
        invalid(message)
    }

    fn write_at(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.report_pending_error()?;
        let position = self.known_position()?;
        // The backend applies append semantics before validating the range;
        // the requested cursor may be ignored by an append handle.
        let mut values = self.client.vwrite(
            &[WriteOp::at(self.file, position, buffer)],
            WriteOptions::new(),
        )?;
        if values.len() != 1 {
            return Err(self.invalid_write_reply("invalid write count"));
        }
        let value = match values.pop().expect("one write outcome") {
            Ok(value) => value,
            Err(error) => {
                let valid = match error.progress() {
                    None => true,
                    Some(crate::IoProgress::Write { bytes_written }) => {
                        error.state() != crate::FailureState::NotAttempted
                            && *bytes_written <= buffer.len()
                    }
                    Some(crate::IoProgress::Read(_) | crate::IoProgress::Stream { .. }) => false,
                };
                if !valid {
                    return Err(self.invalid_write_reply("invalid write failure progress"));
                }
                // The standard write_all implementation retries Interrupted.
                // Never let that replay an uncertain or acknowledged prefix.
                let uncertain = error.state() == crate::FailureState::Unknown;
                let suppress = uncertain || error.progress().is_some();
                let confirmed = match error.progress() {
                    Some(crate::IoProgress::Write { bytes_written }) => *bytes_written,
                    _ => 0,
                };
                let cause = error.into_cause();
                let error = if suppress {
                    crate::internal::errors::suppress_interrupted(cause)
                } else {
                    cause
                };
                if confirmed > 0 {
                    // Write must acknowledge consumed bytes. Surface the saved
                    // failure before another operation can replay its suffix.
                    // Progress has no actual append offset, so do not invent
                    // a cursor even when this adapter's requested offset is known.
                    self.cursor = Cursor::Unresolved(Some(error));
                    return Ok(confirmed);
                }
                if uncertain {
                    self.cursor = Cursor::Unresolved(None);
                }
                return Err(error);
            }
        };
        if value.bytes_written > buffer.len() {
            return Err(self.invalid_write_reply("invalid write progress"));
        }
        if value.bytes_written == 0 {
            return Ok(0);
        }
        // Append descriptors report the actual position selected by the backend.
        let end = value
            .offset
            .checked_add(value.bytes_written as u64)
            .ok_or_else(|| self.invalid_write_reply("write offset overflow"))?;
        self.cursor = Cursor::At(end);
        Ok(value.bytes_written)
    }
}
fn invalid(message: &'static str) -> Error {
    crate::internal::errors::transport(crate::TransportKind::InvalidReply, message)
}
impl<C: Vfsi + ?Sized> Read for StdIo<'_, C> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        self.read_at(buffer, self.client.limits().max_read_bytes())
            .map(|(count, _)| count)
    }
    fn read_to_end(&mut self, output: &mut Vec<u8>) -> io::Result<usize> {
        self.report_pending_error()?;
        let budget = self.client.limits().max_read_bytes();
        let mut added = 0;
        loop {
            let remaining = budget - added;
            let length = remaining.min(super::DEFAULT_READ_STREAM_CHUNK_BYTES);
            if length == 0 {
                // Distinguish exact-budget EOF from oversized content without
                // allocating beyond the budget. A one-byte success advances the cursor.
                let (count, _) = self.read_uninterrupted(&mut [0; 1], 1)?;
                self.report_pending_error()?;
                return if count == 0 {
                    Ok(added)
                } else {
                    Err(std::io::Error::from_raw_os_error(libc::EFBIG))
                };
            }
            // Reserve before I/O and fill caller storage directly. Reuse the
            // stream chunk policy without an additional scratch allocation.
            output
                .try_reserve(length)
                .map_err(|_| io::Error::from(io::ErrorKind::OutOfMemory))?;
            let start = output.len();
            output.resize(start + length, 0);
            let result = self.read_uninterrupted(&mut output[start..], remaining);
            output.truncate(start + result.as_ref().map_or(0, |(count, _)| *count));
            let (count, eof) = result?;
            added += count;
            self.report_pending_error()?;
            if eof {
                return Ok(added);
            }
        }
    }
    fn read_to_string(&mut self, output: &mut String) -> io::Result<usize> {
        let mut bytes = Vec::new();
        let result = self.read_to_end(&mut bytes);
        match String::from_utf8(bytes) {
            Ok(text) => {
                // Reuse a full buffer without retaining chunk-sized slack for small reads.
                if output.capacity() == 0 && text.len() == text.capacity() {
                    *output = text;
                } else {
                    output.push_str(&text);
                }
                result
            }
            Err(_) => result.and_then(|_| Err(io::ErrorKind::InvalidData.into())),
        }
    }
}
impl<C: Vfsi + ?Sized> Write for StdIo<'_, C> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        self.write_at(buffer)
    }
    fn write_all(&mut self, mut buffer: &[u8]) -> io::Result<()> {
        if buffer.is_empty() {
            return Ok(());
        }
        // Preserve the standard short-write/interruption loop, then report
        // even an error following acknowledgement of the entire last chunk.
        while !buffer.is_empty() {
            match self.write_at(buffer) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(count) => buffer = &buffer[count..],
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        self.report_pending_error()
    }

    fn flush(&mut self) -> io::Result<()> {
        self.report_pending_error()?;
        self.client.sync_data(self.file)
    }
}
impl<C: Vfsi + ?Sized> Seek for StdIo<'_, C> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.report_pending_error()?;
        let (base, offset) = match position {
            SeekFrom::Start(position) => {
                self.cursor = Cursor::At(position);
                return Ok(position);
            }
            SeekFrom::Current(offset) => (self.known_position()?, offset),
            SeekFrom::End(offset) => {
                let values = self
                    .client
                    .attrs_targets_with_options(
                        &[Target::file(self.file)],
                        AttrsOptions::new().with_fields(Attributes::SIZE),
                    )
                    .map_err(crate::IndexedError::into_cause)?;
                let [value] = values.as_slice() else {
                    return Err(invalid("invalid metadata count"));
                };
                (
                    value
                        .len()
                        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::Unsupported))?,
                    offset,
                )
            }
        };
        let position = i128::from(base) + i128::from(offset);
        let position =
            u64::try_from(position).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        self.cursor = Cursor::At(position);
        Ok(position)
    }
}
