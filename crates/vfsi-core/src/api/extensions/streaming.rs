use super::{BatchResult, DeliveryHistory, Path, Result, Vfsi};

pub(super) fn stream_files_with_options(
    fs: &(impl Vfsi + ?Sized),
    paths: &[impl AsRef<Path>],
    options: crate::api::StreamOptions,
    mut callback: impl FnMut(usize, u64, &[u8]) -> Result<std::ops::ControlFlow<()>>,
) -> BatchResult<Vec<crate::api::StreamCompletion>> {
    use crate::api::StreamCompletion;
    // Track the next accepted offset per file. None prevents any further
    // delivery for a rejected file. Keep small streams allocation-free.
    let mut history = DeliveryHistory::new(paths.len(), Some(0u64));
    let offsets = history.states();
    let mut stopped_by = None;
    let mut invalid_index = false;
    let mut result = fs.vstream_each(paths, options, |index, offset, data| {
        if invalid_index || index >= paths.len() {
            invalid_index = true;
            return Err(crate::internal::errors::invalid_reply(
                "invalid stream input index",
            ));
        }
        let expected = offsets[index].take();
        if stopped_by.is_some()
            || expected != Some(offset)
            || data.is_empty()
            || data.len() > options.chunk_size()
        {
            return Err(crate::internal::errors::invalid_reply(
                "unexpected stream offset or chunk size",
            ));
        }
        let next = offset
            .checked_add(data.len() as u64)
            .ok_or_else(|| crate::internal::errors::invalid_reply("stream offset overflow"))?;
        let control = callback(index, offset, data)?;
        offsets[index] = Some(next);
        if control.is_break() {
            stopped_by = Some(index);
        }
        Ok(control)
    });
    if invalid_index {
        return Err(crate::IndexedError::unattributed(
            crate::internal::errors::invalid_reply("invalid stream input index"),
        ));
    }
    if let Ok(slots) = &mut result {
        for (index, (offset, slot)) in offsets.iter().zip(slots).enumerate() {
            let inconsistent = match slot {
                Ok(StreamCompletion::Complete) => offset.is_none() || stopped_by == Some(index),
                Ok(StreamCompletion::Stopped { next_offset }) => {
                    stopped_by.is_none() || *offset != Some(*next_offset)
                }
                Err(error) => {
                    *offset != Some(0) && error.state() == crate::FailureState::NotAttempted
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
