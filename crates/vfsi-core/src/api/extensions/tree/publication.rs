//! Track names acquired exclusively. Never unlink a name after an ambiguous publication.
use super::*;
use crate::{Capabilities, FailureState, OpResult, api::RenameMode, internal::vec_result_slots};

fn rename(
    fs: &(impl Vfsi + ?Sized),
    pairs: &[(&PathBuf, &PathBuf)],
    mode: RenameMode,
) -> Vec<OpResult<()>> {
    publication_results(fs.vrename_each(pairs, mode), pairs)
}

// Only completed temporary regular files can use LINK. Publishing a directory
// still requires an atomic rename.
pub(super) fn publish_files(
    fs: &(impl Vfsi + ?Sized),
    pairs: &[(&PathBuf, &PathBuf)],
    mode: RenameMode,
) -> Vec<OpResult<()>> {
    if mode != RenameMode::NoReplace {
        return rename(fs, pairs, mode);
    }
    let caps = match fs.capabilities() {
        Ok(caps) => caps,
        Err(e) => return publication_results(Err(e), pairs),
    };
    if caps.contains(Capabilities::RENAME_NOREPLACE) || !caps.contains(Capabilities::HARDLINKS) {
        return rename(fs, pairs, mode);
    }

    // LINK creates the final name exclusively. Publication has succeeded
    // even if removing the temporary sibling later fails. The caller still
    // owns cleanup for definite rejections and leaves unknown outcomes alone.
    let results = publication_results(fs.vhard_link_each(pairs), pairs);
    let published = pairs
        .iter()
        .zip(&results)
        .filter_map(|(&(temp, _), result)| result.is_ok().then_some(temp))
        .collect::<Vec<_>>();
    if !published.is_empty() {
        let _ = fs.vremove_each(&published, crate::api::RemoveMode::File);
    }
    results
}

// Preserve uncertainty even for scalar callers that only receive io::Error.
// Interrupted must not invite an automatic retry after a lost reply.
fn publication_results(
    results: EachResult<()>,
    pairs: &[(&PathBuf, &PathBuf)],
) -> Vec<OpResult<()>> {
    ownership_slots(results, pairs.len())
        .into_iter()
        .zip(pairs)
        .map(|(result, (_, target))| {
            result.map_err(|e| {
                if e.state() != FailureState::Unknown && e.progress().is_none() {
                    return finish::after_creation(e);
                }
                let cause = crate::internal::errors::append_message(
                    suppress_interrupted(e.into_cause()),
                    format!(
                        "publication outcome unknown for {}, inspect before retrying",
                        target.display()
                    ),
                );
                OpError::unknown(cause, None)
            })
        })
        .collect()
}

// A concurrent creator may win after the initial check. Preserve the
// original cleanup decision and only forgive a definite regular-file conflict.
pub(super) fn skip_collision(
    fs: &(impl Vfsi + ?Sized),
    target: &PathBuf,
    result: OpResult<()>,
) -> OpResult<()> {
    if result.as_ref().is_err_and(|e| {
        e.state() == FailureState::Failed && e.cause().kind() == ErrorKind::AlreadyExists
    }) && matches!(
        overwrite_checks(fs, std::slice::from_ref(target)).next(),
        Some(Ok(true))
    ) {
        return Ok(());
    }
    result
}

pub(super) struct Stage<'a, F: Vfsi + ?Sized> {
    pub(super) client: builder::Client<'a, F>,
    pub path: PathBuf,
    destination: Option<PathBuf>,
    rename: RenameMode<'static>,
    directory: bool,
    owned: bool,
    skip_existing: bool,
    overwrite: bool,
    root_attrs: Option<Box<SetAttrs>>,
    guard: Option<crate::api::RenameGuard>,
}

impl<'a, F: Vfsi + ?Sized> Stage<'a, F> {
    fn new(
        client: builder::Client<'a, F>,
        target: PathBuf,
        stage: bool,
        rename: RenameMode<'static>,
        directory: bool,
    ) -> Self {
        let (path, destination) = if stage {
            (
                target.with_file_name(crate::api::replace::temp_prefix()),
                Some(target),
            )
        } else {
            (target, None)
        };
        Self {
            client,
            path,
            destination,
            rename,
            directory,
            owned: false,
            skip_existing: false,
            overwrite: false,
            root_attrs: None,
            guard: None,
        }
    }
    pub(super) fn root(
        client: builder::Client<'a, F>,
        root: &Path,
        options: &TreeOptions,
    ) -> IoResult<Self> {
        let mode = options.mode;
        if options.root_attrs.is_some_and(invalid_attrs) {
            return Err(invalid());
        }
        let fs = client.get();
        let target = root.components().as_path().to_owned();
        // Choose once before setup. A rejected exchange must never clear the root.
        let caps = if mode == TreeBuildMode::Replace {
            fs.capabilities()?
        } else {
            Capabilities::empty()
        };
        let exchange = caps.contains(Capabilities::RENAME_EXCHANGE);
        let mut guard = None;
        let staged = mode == TreeBuildMode::Atomic || exchange;
        let mut rename = RenameMode::NoReplace;
        if staged {
            if target.file_name().is_none() || root.as_os_str().as_encoded_bytes().contains(&0) {
                return Err(invalid());
            }
            // A missing destination may appear while staging. Do not exchange
            // a competing creator's directory in that case.
            let outcome = if exchange && caps.contains(Capabilities::RENAME_CONDITIONAL) {
                match fs.rename_guard(&target) {
                    Ok(observed) => {
                        let directory = observed.is_dir();
                        guard = Some(observed);
                        Ok(directory)
                    }
                    Err(e) if e.kind() == ErrorKind::NotFound => Err(OpError::failed(e, None)),
                    Err(e) => return Err(e),
                }
            } else {
                let opts = crate::api::AttrsOptions::nofollow(crate::api::Attributes::stat());
                vec_result_slots(fs.vattrs_each(&[&target], opts), 1)
                    .pop()
                    .unwrap()
                    .map(|a| a.is_dir())
            };
            match outcome {
                Ok(true) if exchange => rename = RenameMode::Exchange,
                Ok(_) if exchange => return Err(ErrorKind::NotADirectory.into()),
                Ok(_) => return Err(ErrorKind::AlreadyExists.into()),
                Err(e)
                    if e.state() == FailureState::Failed
                        && e.cause().kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e.into_cause()),
            }
        }
        let mut stage = Self::new(client, target, staged, rename, true);
        setup(
            stage.client.get(),
            &stage.path,
            if staged { TreeBuildMode::Atomic } else { mode },
            options.root_attrs.is_some(),
        )?;
        stage.owned = staged;
        stage.guard = guard;
        stage.root_attrs = options.root_attrs.map(Box::new);
        Ok(stage)
    }

    pub fn staged(&self) -> bool {
        self.destination.is_some()
    }

    fn file(
        fs: &'a F,
        target: PathBuf,
        mode: TreeBuildMode,
        existing: bool,
    ) -> IoResult<Option<Self>> {
        if existing {
            match mode {
                TreeBuildMode::MergeSkip => return Ok(None),
                TreeBuildMode::MergeReplace | TreeBuildMode::MergeOverwrite => (),
                _ => return Err(ErrorKind::AlreadyExists.into()),
            }
        }
        let mut stage = Self::new(
            builder::Client::Borrowed(fs),
            target,
            mode.stages_files(),
            mode.file_rename(),
            false,
        );
        stage.overwrite = existing && mode == TreeBuildMode::MergeOverwrite;
        stage.skip_existing = mode == TreeBuildMode::MergeSkip;
        Ok(Some(stage))
    }

    pub fn open(
        fs: &'a F,
        target: PathBuf,
        mode: TreeBuildMode,
        private: bool,
    ) -> OpResult<Option<(Self, F::File)>> {
        let existing = mode.is_merge()
            && overwrite_checks(fs, std::slice::from_ref(&target))
                .next()
                .unwrap()
                .map_err(OpError::not_attempted)?;
        let Some(mut stage) =
            Self::file(fs, target, mode, existing).map_err(OpError::not_attempted)?
        else {
            return Ok(None);
        };
        let opts = OpenOptions::new()
            .with_write(true)
            .with_create_new(!stage.overwrite)
            .with_truncate(stage.overwrite);
        let opts = if private || mode == TreeBuildMode::MergeReplace {
            opts.with_mode(0o600)
        } else {
            opts
        };
        let file = vec_result_slots(fs.vopen_each_with(&[&stage.path], opts), 1)
            .pop()
            .unwrap()?;
        stage.acquire();
        Ok(Some((stage, file)))
    }
    pub fn acquire(&mut self) {
        self.owned = self.destination.is_some();
    }
    fn complete(&mut self, result: OpResult<()>) -> OpResult<()> {
        self.owned = match &result {
            // After a successful exchange the staging path names the old tree.
            // Drop removes it best-effort without changing the publication result.
            Ok(()) => self.rename == RenameMode::Exchange,
            Err(error) => error.state() != FailureState::Unknown,
        };
        if self.skip_existing {
            return skip_collision(
                self.client.get(),
                self.destination.as_ref().unwrap(),
                result,
            );
        }
        result
    }
    pub fn publish(mut self) -> OpResult<()> {
        if let Some(attrs) = self.root_attrs.take() {
            vec_result_slots(
                self.client.get().vset_attrs_ops_each(&[attrs
                    .with_follow_final_symlink(false)
                    .with_target(&self.path)]),
                1,
            )
            .pop()
            .unwrap()?;
        }
        let Some(target) = &self.destination else {
            return Ok(());
        };
        // Once dispatched, even unwinding cannot prove the temporary name
        // still belongs to us. Re-arm cleanup only for a definite rejection.
        self.owned = false;
        let pairs = [(&self.path, target)];
        let result = if self.directory {
            let mode = self
                .guard
                .as_ref()
                .map_or(self.rename, RenameMode::ExchangeIf);
            rename(self.client.get(), &pairs, mode)
        } else {
            publish_files(self.client.get(), &pairs, self.rename)
        }
        .pop()
        .unwrap();
        self.complete(result)
    }
}

impl<F: Vfsi + ?Sized> Drop for Stage<'_, F> {
    fn drop(&mut self) {
        if self.owned {
            if self.directory {
                let _ = self.client.get().remove_tree(&self.path);
            } else {
                let _ = self.client.get().remove_file(&self.path);
            }
        }
    }
}

/// Keep the open, write, close and publication phases vectorized. Only
/// successful opens establish ownership, even on malformed batch replies.
pub(super) fn write_batch<F: Vfsi + ?Sized>(
    fs: &F,
    root: &Path,
    mode: TreeBuildMode,
    batch: &[(usize, &PathBuf, &[u8], Option<SetAttrs>)],
    results: &mut [OpResult<()>],
) {
    let paths = batch
        .iter()
        .map(|(_, p, _, _)| root.join(p))
        .collect::<Vec<_>>();
    let checks = if mode.is_merge() && mode != TreeBuildMode::MergeStrict {
        Some(overwrite_checks(fs, &paths).collect::<Vec<_>>())
    } else {
        None
    };
    let mut stages = Vec::new();
    let mut indices = Vec::new();
    let mut checks = checks.into_iter().flatten();
    for (j, path) in paths.into_iter().enumerate() {
        let checked = checks
            .next()
            .unwrap_or(Ok(false))
            .and_then(|exists| Stage::file(fs, path, mode, exists));
        match checked {
            Ok(None) => continue,
            Ok(Some(stage)) => {
                stages.push(stage);
                indices.push(j);
            }
            Err(e) => results[batch[j].0] = Err(OpError::not_attempted(e)),
        }
    }
    if stages.is_empty() {
        return;
    }
    let opens = stages
        .iter()
        .zip(&indices)
        .map(|(stage, &j)| {
            let op = crate::OpenOp::for_positioned_io(
                &stage.path,
                crate::OpenFlags::WRITE
                    | if stage.overwrite {
                        crate::OpenFlags::TRUNCATE
                    } else {
                        crate::OpenFlags::CREATE_NEW
                    },
            );
            // Avoid making replacement contents more widely readable through
            // the temporary sibling or the new file's default permissions.
            if stage.rename == RenameMode::Replace || batch[j].3.is_some() {
                op.mode(0o600)
            } else {
                op
            }
        })
        .collect::<Vec<_>>();
    let opened = vec_result_slots(super::super::open_each(fs, &opens), stages.len());
    drop(opens);
    for (stage, outcome) in stages.iter_mut().zip(&opened) {
        if outcome.is_ok() {
            stage.acquire();
        }
    }
    let requests = stages
        .iter()
        .zip(&indices)
        .map(|(stage, &j)| (&stage.path, batch[j].2))
        .collect::<Vec<_>>();
    let writes = super::super::writes::write_opened_each(fs, &requests, opened);
    for (&j, outcome) in indices.iter().zip(writes) {
        results[batch[j].0] = outcome;
    }
    finish::attributes(
        fs,
        stages
            .iter()
            .zip(&indices)
            .filter_map(|(stage, &j)| batch[j].3.map(|a| (batch[j].0, stage.path.as_path(), a))),
        results,
    );
    if !mode.stages_files() {
        return;
    }
    let ready = stages
        .iter()
        .enumerate()
        .filter_map(|(i, stage)| (stage.owned && results[batch[indices[i]].0].is_ok()).then_some(i))
        .collect::<Vec<_>>();
    if ready.is_empty() {
        return;
    }
    for &i in &ready {
        stages[i].owned = false;
    }
    let pairs = ready
        .iter()
        .map(|&i| (&stages[i].path, stages[i].destination.as_ref().unwrap()))
        .collect::<Vec<_>>();
    let outcomes = publish_files(fs, &pairs, mode.file_rename());
    for (i, outcome) in ready.into_iter().zip(outcomes) {
        results[batch[indices[i]].0] = stages[i].complete(outcome);
    }
}
