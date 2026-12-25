//! Finalize files before publication, links after their primaries and directories last.
use super::*;
use crate::{OpResult, internal::vec_result_slots};

pub(super) fn attributes<'p>(
    fs: &(impl Vfsi + ?Sized),
    updates: impl Iterator<Item = (usize, &'p Path, SetAttrs)>,
    results: &mut [OpResult<()>],
) {
    let (indices, ops): (Vec<_>, Vec<_>) = updates
        .filter(|(i, _, _)| results[*i].is_ok())
        .map(|(i, path, attrs)| (i, attrs.with_follow_final_symlink(false).with_target(path)))
        .unzip();
    if ops.is_empty() {
        return;
    }
    for (i, outcome) in indices
        .into_iter()
        .zip(vec_result_slots(fs.vset_attrs_ops_each(&ops), ops.len()))
    {
        // The entry already exists even if its attribute update was rejected.
        results[i] = outcome.map_err(|error| {
            if error.state() == crate::FailureState::NotAttempted {
                OpError::failed(error.into_cause(), None)
            } else {
                error
            }
        });
    }
}

pub(super) fn directories(
    fs: &(impl Vfsi + ?Sized),
    root: &Path,
    mut dirs: Vec<(usize, usize, PathBuf, SetAttrs)>,
    batch_size: usize,
    results: &mut [OpResult<()>],
    primary: Option<usize>,
) {
    let mut secondary = None;
    dirs.sort_unstable_by_key(|d| std::cmp::Reverse(d.0));
    for level in dirs.chunk_by(|a, b| a.0 == b.0) {
        for batch in level.chunks(batch_size) {
            let paths = batch.iter().map(|d| root.join(&d.2)).collect::<Vec<_>>();
            if primary.is_some() {
                // A single-result build already failed. Still restore all
                // requested modes, retaining a bounded secondary diagnostic.
                let mut outcomes = Vec::with_capacity(batch.len());
                outcomes.resize_with(batch.len(), || Ok(()));
                attributes(
                    fs,
                    batch
                        .iter()
                        .zip(&paths)
                        .enumerate()
                        .map(|(i, (d, p))| (i, p.as_path(), d.3)),
                    &mut outcomes,
                );
                if secondary.is_none() {
                    secondary = outcomes.into_iter().find_map(Result::err);
                }
            } else {
                attributes(
                    fs,
                    batch
                        .iter()
                        .zip(&paths)
                        .map(|(d, p)| (d.1, p.as_path(), d.3)),
                    results,
                );
            }
        }
    }
    if let (Some(i), Some(error)) = (primary, secondary)
        && let Err(cause) = &mut results[i]
    {
        cause.append_diagnostic(format!(
            "directory finalization also failed: {}",
            error.cause()
        ));
    }
}

pub(super) fn links(
    fs: &(impl Vfsi + ?Sized),
    root: &Path,
    mut links: Vec<(usize, PathBuf, PathBuf, Option<usize>)>,
    options: &TreeOptions,
    results: &mut [OpResult<()>],
) {
    links.retain(|(i, _, _, primary)| {
        if let Some(j) = *primary
            && let Err(error) = &mut results[j]
        {
            // The alias may be the first failed slot in declaration order.
            // Preserve the primary's actual cause for single-result builds.
            let cause = share_op_cause(error);
            results[*i] = Err(OpError::not_attempted(from_shared(&cause)));
            return false;
        }
        true
    });
    links.sort_by_key(|l| l.3.is_some());
    for group in links.chunk_by(|a, b| a.3.is_some() == b.3.is_some()) {
        let hard = group[0].3.is_some();
        for batch in group.chunks(options.batch) {
            let targets = batch.iter().map(|l| root.join(&l.1)).collect::<Vec<_>>();
            let replace = options.mode == TreeBuildMode::MergeReplace;
            let mut ready = Vec::new();
            if replace || options.mode == TreeBuildMode::MergeSkip {
                for (j, check) in overwrite_checks(fs, &targets).enumerate() {
                    match check {
                        Ok(true) if !replace => continue,
                        Ok(_) => ready.push(j),
                        Err(e) => results[batch[j].0] = Err(OpError::not_attempted(e)),
                    }
                }
            } else {
                ready.extend(0..batch.len());
            }
            if ready.is_empty() {
                continue;
            }
            let pairs = ready
                .iter()
                .map(|&j| {
                    let dst = if replace {
                        targets[j].with_file_name(crate::api::replace::temp_prefix())
                    } else {
                        targets[j].clone()
                    };
                    (&batch[j].2, dst)
                })
                .collect::<Vec<_>>();
            let outcomes = if hard {
                fs.vhard_link_each(&pairs)
            } else {
                fs.vsymlink_each(&pairs)
            };
            let mut publish = Vec::new();
            for ((&j, (_, temp)), outcome) in ready
                .iter()
                .zip(&pairs)
                .zip(vec_result_slots(outcomes, pairs.len()))
            {
                if replace && outcome.is_ok() {
                    publish.push((j, temp));
                } else {
                    results[batch[j].0] = if options.mode == TreeBuildMode::MergeSkip {
                        publication::skip_collision(fs, &targets[j], outcome)
                    } else {
                        outcome
                    };
                }
            }
            if !publish.is_empty() {
                let pairs = publish
                    .iter()
                    .map(|&(j, temp)| (temp, &targets[j]))
                    .collect::<Vec<_>>();
                let outcomes =
                    publication::publish_files(fs, &pairs, crate::api::RenameMode::Replace);
                let mut cleanup = Vec::new();
                for ((j, temp), r) in publish.into_iter().zip(outcomes) {
                    if r.as_ref()
                        .is_err_and(|e| e.state() != crate::FailureState::Unknown)
                    {
                        cleanup.push(temp);
                    }
                    results[batch[j].0] = r;
                }
                if !cleanup.is_empty() {
                    let _ = fs.vremove_each(&cleanup, crate::api::RemoveMode::File);
                }
            }
        }
    }
}
