use super::{AsTarget, Attrs, IoResult, OpenedFile, SetAttrs, VResult, Vfsi, VfsiExt};

// Scalar callers pass a fixed-size slice. Fold away the other batch sizes.
#[inline(always)]
pub(super) fn update_targets<C: Vfsi + ?Sized>(
    client: &C,
    targets: &[impl AsTarget<C::File>],
    change: SetAttrs,
) -> VResult<()> {
    // Keep small batches on the stack without splitting a vector request.
    let update = |target| change.with_target(AsTarget::as_target(target));
    match targets {
        [] => Ok(()),
        [a] => client.vset_attrs_ops(&[update(a)]),
        [a, b] => client.vset_attrs_ops(&[update(a), update(b)]),
        [a, b, c] => client.vset_attrs_ops(&[update(a), update(b), update(c)]),
        [a, b, c, d] => client.vset_attrs_ops(&[update(a), update(b), update(c), update(d)]),
        _ => client.vset_attrs_ops(&targets.iter().map(update).collect::<Vec<_>>()),
    }
}

pub(super) fn attrs_query<C: Vfsi + ?Sized>(
    client: &C,
    target: impl AsTarget<C::File>,
    options: crate::api::AttrsOptions,
    operation: &'static str,
) -> IoResult<Attrs> {
    let target = target.as_target();
    let path = match target {
        crate::Target::Path(path) => path,
        crate::Target::Opened(file) => file.path(),
        crate::Target::Handle(_) => std::path::Path::new(""),
    };
    let result =
        crate::internal::collect_one(client.vattrs_each(&[target], options)).and_then(|attrs| {
            if !options.required_fields().is_empty() {
                attrs.require(options.required_fields())?;
            }
            Ok(attrs)
        });
    result.map_err(|error| crate::internal::errors::with_context(error, operation, path))
}
