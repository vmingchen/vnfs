use super::{BatchResult, Vfsi};

pub(super) fn read_batch<'a, F: Vfsi + ?Sized>(
    fs: &F,
    ops: impl IntoIterator<Item = crate::api::ReadOp<'a, F::File>>,
    options: crate::api::ReadOptions,
) -> BatchResult<Vec<crate::api::ReadOutput>> {
    use super::super::read::ReadBounds;

    let mut count = 0;
    let mut first = None;
    let mut rest = Vec::new();
    let mut requested = Some(0usize);
    let (result, unconsumed) = {
        let mut ops = ops.into_iter().fuse().inspect(|op| {
            count += 1;
            let bounds = op.bounds();
            requested = requested.and_then(|bytes| bytes.checked_add(bounds.requested_len()));
            // One inline record covers a whole-file-only batch.
            if let ReadBounds::Whole(_) = bounds
                && let Some(ReadBounds::Whole(run)) = rest.last_mut().or(first.as_mut())
            {
                *run += 1;
            } else if first.is_none() {
                first = Some(bounds);
            } else {
                rest.push(bounds);
            }
        });
        let result = fs.vread(&mut ops, options);
        let unconsumed = result.is_ok() && ops.next().is_some();
        (result, unconsumed)
    };
    if unconsumed {
        return Err(crate::IndexedError::unattributed(
            crate::internal::errors::invalid_reply("read vector did not consume every request"),
        ));
    }
    let outcomes = result.map_err(crate::IndexedError::unattributed)?;
    let budget = options.max_total_bytes_or(fs.limits().max_read_bytes());
    let mut remaining = budget;
    let mut bounds = first
        .into_iter()
        .chain(rest)
        .flat_map(|run| std::iter::repeat_n(run, run.run_len()));
    let reads = crate::internal::collect_checked(Ok(outcomes), count, |_, read| {
        bounds
            .next()
            .expect("validated read outcome count")
            .check_success(read, &mut remaining)
            .map_err(crate::OpError::into_cause)
    })?;
    if requested.is_none_or(|bytes| bytes > budget) {
        return Err(crate::IndexedError::unattributed(
            crate::internal::errors::invalid_reply("read requests exceed aggregate byte budget"),
        ));
    }
    Ok(reads)
}
