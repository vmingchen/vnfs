use super::{BatchResult, Path, Vfsi};
use crate::api::{ReadOp, ReadOptions, ReadOutput};

pub(super) fn read_files<F: Vfsi + ?Sized, T>(
    fs: &F,
    paths: &[impl AsRef<Path>],
    options: ReadOptions,
    convert: impl Fn(usize, Vec<u8>) -> std::io::Result<T>,
) -> BatchResult<Vec<T>> {
    let ops = paths.iter().map(ReadOp::whole);
    read_batch(fs, ops, options, |index, read| {
        convert(index, read.into_data().expect("validated whole-file read"))
    })
}

pub(super) fn read_batch<'a, F: Vfsi + ?Sized, T>(
    fs: &F,
    ops: impl IntoIterator<Item = ReadOp<'a, F::File>>,
    options: ReadOptions,
    convert: impl Fn(usize, ReadOutput) -> std::io::Result<T>,
) -> BatchResult<Vec<T>> {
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
        let result = fs.vread_ops_each(&mut ops, options);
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
    // Convert each success before checking later outcomes to preserve error order.
    let reads = crate::internal::collect_checked(Ok(outcomes), count, |index, read| {
        bounds
            .next()
            .expect("validated read outcome count")
            .check_success(read, &mut remaining)
            .map_err(crate::OpError::into_cause)
            .and_then(|read| convert(index, read))
    })?;
    if requested.is_none_or(|bytes| bytes > budget) {
        return Err(crate::IndexedError::unattributed(
            crate::internal::errors::invalid_reply("read requests exceed aggregate byte budget"),
        ));
    }
    Ok(reads)
}

pub(super) fn decode_utf8(
    bytes: Vec<u8>,
    operation: &'static str,
    path: impl AsRef<Path>,
) -> std::io::Result<String> {
    String::from_utf8(bytes).map_err(|error| {
        crate::internal::errors::with_context(
            std::io::Error::new(std::io::ErrorKind::InvalidData, error.utf8_error()),
            operation,
            path.as_ref(),
        )
    })
}

pub(super) fn read_each<F: Vfsi + ?Sized>(
    fs: &F,
    paths: &[impl AsRef<Path>],
    options: ReadOptions,
) -> crate::VecResult<Vec<u8>> {
    use super::super::read::ReadBounds;
    let mut ops = paths.iter().map(ReadOp::whole);
    let outcomes = fs.vread_ops_each(&mut ops, options)?;
    let consumed = paths.len() - ops.len();
    let mut remaining = options.max_total_bytes_or(fs.limits().max_read_bytes());
    Ok(crate::internal::vec_result_slots(Ok(outcomes), paths.len())
        .into_iter()
        .enumerate()
        .map(|(index, outcome)| {
            let read = outcome.map_err(|error| {
                if error.progress().is_some() {
                    crate::OpError::unknown(
                        crate::internal::errors::invalid_reply(
                            "unexpected progress on failed read",
                        ),
                        None,
                    )
                } else {
                    error
                }
            })?;
            if index >= consumed {
                return Err(crate::OpError::unknown(
                    crate::internal::errors::invalid_reply(
                        "successful read for an unconsumed request",
                    ),
                    None,
                ));
            }
            let read = ReadBounds::Whole(1).check_success(read, &mut remaining)?;
            Ok(read.into_data().expect("validated whole-file read"))
        })
        .collect())
}
