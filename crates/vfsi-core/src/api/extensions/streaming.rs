use super::{DeliveryHistory, IoResult, Path, VResult, Vfsi};

pub(super) fn stream_files_with_options(
    fs: &(impl Vfsi + ?Sized),
    paths: &[impl AsRef<Path>],
    options: crate::api::StreamOptions,
    mut callback: impl FnMut(usize, crate::api::StreamChunk<'_>) -> IoResult<std::ops::ControlFlow<()>>,
) -> VResult<Vec<crate::api::StreamCompletion>> {
    use crate::api::StreamCompletion;
    #[derive(Clone, Copy, PartialEq)]
    enum StreamState {
        Pending(u64),
        Stopped(u64),
        Eof,
        Rejected,
    }
    use StreamState::*;
    let mut history = DeliveryHistory::new(paths.len(), Pending(0));
    let states = history.states();
    let mut stopped = false;
    let mut invalid_index = false;
    let mut result = fs.vstream_each(paths, options, |index, chunk| {
        let crate::api::StreamChunk { offset, data, eof } = chunk;
        if invalid_index || index >= paths.len() {
            invalid_index = true;
            return Err(crate::internal::errors::invalid_reply(
                "invalid stream input index",
            ));
        }
        let expected = std::mem::replace(&mut states[index], Rejected);
        if stopped
            || expected != Pending(offset)
            || (data.is_empty() && !eof)
            || data.len() > options.chunk_size()
        {
            return Err(crate::internal::errors::invalid_reply(
                "unexpected stream offset or chunk size",
            ));
        }
        let next = offset
            .checked_add(data.len() as u64)
            .ok_or_else(|| crate::internal::errors::invalid_reply("stream offset overflow"))?;
        let control = callback(index, chunk)?;
        states[index] = if control.is_break() {
            stopped = true;
            Stopped(next)
        } else if eof {
            Eof
        } else {
            Pending(next)
        };
        Ok(control)
    });
    if invalid_index {
        return Err(crate::IndexedError::unattributed(
            crate::internal::errors::invalid_reply("invalid stream input index"),
        ));
    }
    if let Ok(slots) = &mut result {
        for (state, slot) in states.iter().zip(slots) {
            let inconsistent = match slot {
                Ok(StreamCompletion::Complete) => *state != Eof,
                Ok(StreamCompletion::Stopped { next_offset }) => {
                    !stopped || !matches!(*state, Pending(n) | Stopped(n) if n == *next_offset)
                }
                Err(error) => {
                    *state != Pending(0) && error.state() == crate::FailureState::NotAttempted
                }
            };
            if inconsistent {
                *slot = Err(crate::OpError::unknown(
                    crate::internal::errors::invalid_reply("outcome contradicts stream delivery"),
                    None,
                ));
            }
        }
    }
    crate::internal::collect_vec_result(result, paths.len())
}
