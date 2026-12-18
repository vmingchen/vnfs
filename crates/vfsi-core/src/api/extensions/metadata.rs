use super::{AsTarget, Attrs, BatchResult, FileHandle, Result, SetAttrsOp, Vfsi, VfsiExt};

// Scalar callers pass a fixed-size slice. Fold away the other batch sizes.
#[inline(always)]
pub(super) fn update_targets<C: Vfsi + ?Sized>(
    client: &C,
    targets: &[impl AsTarget<C::File>],
    change: SetAttrsOp<()>,
) -> BatchResult<()> {
    // Keep small batches on the stack without splitting a vector request.
    let update = |target| change.with_target(AsTarget::as_target(target));
    match targets {
        [] => Ok(()),
        [a] => client.set_attrs_batch(&[update(a)]),
        [a, b] => client.set_attrs_batch(&[update(a), update(b)]),
        [a, b, c] => client.set_attrs_batch(&[update(a), update(b), update(c)]),
        [a, b, c, d] => client.set_attrs_batch(&[update(a), update(b), update(c), update(d)]),
        _ => client.set_attrs_batch(&targets.iter().map(update).collect::<Vec<_>>()),
    }
}

pub(super) fn attrs_query<C: Vfsi + ?Sized>(
    client: &C,
    target: impl AsTarget<C::File>,
    options: crate::api::AttrsOptions,
    operation: &'static str,
) -> Result<Attrs> {
    let target = target.as_target();
    let path = match target {
        crate::Target::Path(path) => path,
        crate::Target::File(file) => file.path(),
    };
    let result =
        crate::internal::collect_one(client.vgetattrs(&[target], options)).and_then(|attrs| {
            if !options.required_fields().is_empty() {
                attrs.require(options.required_fields())?;
            }
            Ok(attrs)
        });
    result.map_err(|error| crate::internal::errors::with_context(error, operation, path))
}
