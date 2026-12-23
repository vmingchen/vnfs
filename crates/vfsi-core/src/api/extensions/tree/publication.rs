//! Track names acquired exclusively. Never unlink a name after an ambiguous rename.
use super::*;
use crate::{FailureState, OpResult, api::RenameMode, internal::vec_result_slots};

// Preserve uncertainty even for scalar callers that only receive io::Error.
// Interrupted must not invite an automatic retry after a lost rename reply.
pub(super) fn rename(
    fs: &(impl Vfsi + ?Sized),
    pairs: &[(impl AsRef<Path>, impl AsRef<Path>)],
    mode: RenameMode,
) -> Vec<OpResult<()>> {
    vec_result_slots(fs.vrename_each(pairs, mode), pairs.len())
        .into_iter()
        .zip(pairs)
        .map(|(result, (_, target))| {
            result.map_err(|e| {
                if e.state() != FailureState::Unknown && e.progress().is_none() {
                    return e;
                }
                let cause = crate::internal::errors::append_message(
                    suppress_interrupted(e.into_cause()),
                    format!(
                        "publication outcome unknown for {}, inspect before retrying",
                        target.as_ref().display()
                    ),
                );
                OpError::unknown(cause, None)
            })
        })
        .collect()
}

pub(super) struct Stage<'a, F: Vfsi + ?Sized> {
    pub(super) client: builder::Client<'a, F>,
    pub path: PathBuf,
    destination: Option<PathBuf>,
    rename: RenameMode,
    directory: bool,
    owned: bool,
}

impl<'a, F: Vfsi + ?Sized> Stage<'a, F> {
    fn new(
        client: builder::Client<'a, F>,
        target: PathBuf,
        stage: bool,
        rename: RenameMode,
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
        }
    }
    pub(super) fn root(
        client: builder::Client<'a, F>,
        root: &Path,
        mode: TreeCreateMode,
        consumes_source: bool,
    ) -> IoResult<Self> {
        let fs = client.get();
        if consumes_source
            && mode == TreeCreateMode::Fresh
            && !fs
                .capabilities()?
                .contains(crate::Capabilities::RENAME_NOREPLACE)
        {
            return Err(ErrorKind::Unsupported.into());
        }
        let target = root.components().as_path().to_owned();
        // Linux PosixBackend (including the io_uring engine) advertises exchange.
        // Choose once, before setup. Never retry a rejected exchange by clearing the root.
        let exchange = mode == TreeCreateMode::Replace
            && fs
                .capabilities()?
                .contains(crate::Capabilities::RENAME_EXCHANGE);
        let staged = mode == TreeCreateMode::Atomic || exchange;
        let mut rename = RenameMode::NoReplace;
        if staged {
            if consumes_source
                || target.file_name().is_none()
                || root.as_os_str().as_encoded_bytes().contains(&0)
            {
                return Err(invalid());
            }
            // A missing destination may appear while staging. Do not exchange
            // a competing creator's directory in that case.
            let opts = crate::api::AttrsOptions::nofollow(crate::api::Attributes::stat());
            let outcome = vec_result_slots(fs.vattrs_each(&[&target], opts), 1)
                .pop()
                .unwrap();
            match outcome {
                Ok(attrs) if exchange && attrs.is_dir() => rename = RenameMode::Exchange,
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
            if staged { TreeCreateMode::Atomic } else { mode },
        )?;
        stage.owned = staged;
        Ok(stage)
    }

    pub fn staged(&self) -> bool {
        self.destination.is_some()
    }

    pub fn file(
        fs: &'a F,
        target: PathBuf,
        mode: TreeCreateMode,
        existing: bool,
    ) -> IoResult<Self> {
        if existing && mode != TreeCreateMode::MergeOverwrite {
            return Err(ErrorKind::AlreadyExists.into());
        }
        let staged = matches!(mode, TreeCreateMode::Merge | TreeCreateMode::MergeOverwrite);
        let rename = if existing {
            RenameMode::Replace
        } else {
            RenameMode::NoReplace
        };
        Ok(Self::new(
            builder::Client::Borrowed(fs),
            target,
            staged,
            rename,
            false,
        ))
    }

    pub fn open(fs: &'a F, target: PathBuf, mode: TreeCreateMode) -> OpResult<(Self, F::File)> {
        let existing = matches!(mode, TreeCreateMode::Merge | TreeCreateMode::MergeOverwrite)
            && overwrite_checks(fs, std::slice::from_ref(&target))
                .next()
                .unwrap()
                .map_err(OpError::not_attempted)?;
        let mut stage = Self::file(fs, target, mode, existing).map_err(OpError::not_attempted)?;
        let opts = OpenOptions::new().with_write(true).with_create_new(true);
        let opts = if existing {
            opts.with_mode(0o600)
        } else {
            opts
        };
        let file = vec_result_slots(fs.vopen_each_with(&[&stage.path], opts), 1)
            .pop()
            .unwrap()?;
        stage.acquire();
        Ok((stage, file))
    }
    pub fn acquire(&mut self) {
        self.owned = self.destination.is_some();
    }
    fn complete(&mut self, result: &OpResult<()>) {
        self.owned = match result {
            // After a successful exchange the staging path names the old tree.
            // Drop removes it best-effort without changing the publication result.
            Ok(()) => self.rename == RenameMode::Exchange,
            Err(error) => error.state() != FailureState::Unknown,
        };
    }
    pub fn publish(mut self) -> OpResult<()> {
        let Some(target) = &self.destination else {
            return Ok(());
        };
        // Once dispatched, even unwinding cannot prove the temporary name
        // still belongs to us. Re-arm cleanup only for a definite rejection.
        self.owned = false;
        let result = rename(self.client.get(), &[(&self.path, target)], self.rename)
            .pop()
            .unwrap();
        self.complete(&result);
        result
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
    mode: TreeCreateMode,
    batch: &[(usize, &PathBuf, &[u8])],
    results: &mut [OpResult<()>],
) {
    let paths = batch
        .iter()
        .map(|(_, p, _)| root.join(p))
        .collect::<Vec<_>>();
    let checks = if mode == TreeCreateMode::MergeOverwrite {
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
            Ok(stage) => {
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
        .map(|stage| {
            let op = crate::OpenOp::for_positioned_io(
                &stage.path,
                crate::OpenFlags::WRITE | crate::OpenFlags::CREATE_NEW,
            );
            // Avoid making replacement contents more widely readable through
            // the temporary sibling or the new file's default permissions.
            if stage.rename == RenameMode::Replace {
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
    for rename in [RenameMode::NoReplace, RenameMode::Replace] {
        let ready = stages
            .iter()
            .enumerate()
            .filter_map(|(i, stage)| {
                (stage.owned && stage.rename == rename && results[batch[indices[i]].0].is_ok())
                    .then_some(i)
            })
            .collect::<Vec<_>>();
        if ready.is_empty() {
            continue;
        }
        for &i in &ready {
            stages[i].owned = false;
        }
        let pairs = ready
            .iter()
            .map(|&i| (&stages[i].path, stages[i].destination.as_ref().unwrap()))
            .collect::<Vec<_>>();
        let outcomes = self::rename(fs, &pairs, rename);
        for (i, outcome) in ready.into_iter().zip(outcomes) {
            stages[i].complete(&outcome);
            results[batch[indices[i]].0] = outcome;
        }
    }
}
