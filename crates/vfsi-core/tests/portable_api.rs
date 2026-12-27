//! This target depends only on vfsi-core: extensions must not require a backend.

#[path = "support/allocation.rs"]
mod allocation;

use std::{
    cell::{Cell, RefCell},
    path::{Path, PathBuf},
};
use vfsi_core::api::*;
use vfsi_core::{Vfsi, VfsiExt};

#[test]
fn unix_semantics_includes_all_unix_flags_and_excludes_server_copy() {
    let unix = Capabilities::UNIX_SEMANTICS;
    assert_eq!(unix.bits(), 0x3e);
    assert!(!unix.contains(Capabilities::SERVER_COPY));
    assert_eq!(
        unix,
        Capabilities::POSIX_METADATA
            | Capabilities::SYMLINKS
            | Capabilities::HARDLINKS
            | Capabilities::NON_UTF8_PATHS
            | Capabilities::LSTAT
    );
}

#[derive(Debug)]
struct TestFile;
impl OpenedFile for TestFile {
    fn path(&self) -> &Path {
        Path::new("/file")
    }
    fn try_close(&mut self) -> IoResult<()> {
        Ok(())
    }
    fn is_closed(&self) -> bool {
        false
    }
    fn close(self) -> IoResult<()> {
        Ok(())
    }
}

#[test]
fn object_handles_are_optional() {
    let fs = PortableFs::default();
    assert!(fs.vobject_handles(&[] as &[&str]).unwrap().is_empty());
    assert!(fs.vopen_handles(&[]).unwrap().is_empty());
    assert_eq!(
        fs.vobject_handles_each(&["a"]).unwrap_err().kind(),
        std::io::ErrorKind::Unsupported
    );
    let object = FsObjHandle::from_backend(());
    assert_eq!(
        fs.vopen_handles_each(&[object]).unwrap_err().kind(),
        std::io::ErrorKind::Unsupported
    );
    assert_eq!(fs.opens.get(), 0);
}

#[derive(Default)]
struct PortableFs {
    handle_replies: RefCell<Option<Vec<vfsi_core::OpResult<TestFile>>>>,
    fail_second: bool,
    opens: Cell<usize>,
    expected_open_flags: Cell<Option<OpenFlags>>,
    reject_attrs: Cell<bool>,
    short_link: bool,
    reject_copy: bool,
    mkdirs: Cell<usize>,
    mkdir_error: RefCell<Option<vfsi_core::OpError>>,
    reads: Cell<usize>,
    buffered_eof: bool,
    streams: Cell<usize>,
    writes: Cell<usize>,
    stream_index_shift: Cell<usize>,
    listings: Cell<usize>,
    shape: Cell<u8>,
    tree: Cell<bool>,
    publishing: Cell<bool>,
    publications: Cell<usize>,
    link_batches: RefCell<Vec<Vec<PathBuf>>>,
    hardlinks: bool,
    exchange: bool,
    existing_root: bool,
    case_insensitive: bool,
    metadata: Cell<usize>,
    updates: RefCell<Vec<Vec<SetAttrsOp<()>>>>,
    page_calls: Cell<usize>,
    closed: Cell<usize>,
    waves: RefCell<Vec<Vec<PathBuf>>>,
    replacement_paths: RefCell<Vec<PathBuf>>,
    directory_options: RefCell<Vec<ListDirOptions>>,
    removals: RefCell<Vec<(Vec<PathBuf>, RemoveMode, RemoveOptions)>>,
}
impl Vfsi for PortableFs {
    fn strict_child_attrs(
        &self,
        parent: &Path,
        name: &std::ffi::OsStr,
        _: Attributes,
    ) -> Option<IoResult<Attrs>> {
        self.case_insensitive.then(|| {
            assert_eq!(parent, Path::new("/tree"));
            if name.eq_ignore_ascii_case("ReadMe") {
                Ok(tree_entry(Path::new("/tree/ReadMe"), false).attrs().clone())
            } else {
                Err(std::io::ErrorKind::NotFound.into())
            }
        })
    }

    fn capabilities(&self) -> IoResult<vfsi_core::Capabilities> {
        Ok(if self.hardlinks {
            Capabilities::HARDLINKS
        } else if self.exchange {
            vfsi_core::Capabilities::RENAME_EXCHANGE | vfsi_core::Capabilities::RENAME_NOREPLACE
        } else {
            vfsi_core::Capabilities::empty()
        })
    }
    fn vsymlink_each(
        &self,
        _: &[(impl AsRef<Path>, impl AsRef<Path>)],
    ) -> vfsi_core::EachResult<()> {
        if self.short_link {
            return Ok(vec![Ok(())]);
        }
        assert!(self.fail_second);
        Ok(mixed_units())
    }
    fn vread_link_each(&self, _: &[impl AsRef<Path>]) -> vfsi_core::EachResult<std::path::PathBuf> {
        panic!("unexpected readlink")
    }
    fn vhard_link_each(
        &self,
        pairs: &[(impl AsRef<Path>, impl AsRef<Path>)],
    ) -> vfsi_core::EachResult<()> {
        assert!(self.hardlinks);
        if self.short_link {
            assert_eq!(pairs.len(), 2);
            return Ok(vec![Err(OpError::failed(
                ErrorKind::PermissionDenied.into(),
                None,
            ))]);
        }
        self.link_batches.borrow_mut().push(
            pairs
                .iter()
                .map(|(src, dst)| {
                    assert_eq!(src.as_ref().parent(), dst.as_ref().parent());
                    src.as_ref().to_owned()
                })
                .collect(),
        );
        Ok(pairs
            .iter()
            .map(
                |(_, dst)| match dst.as_ref().file_name().unwrap().to_str().unwrap() {
                    "lost" => Err(OpError::unknown(ErrorKind::Interrupted.into(), None)),
                    "unsupported" => Err(OpError::failed(ErrorKind::Unsupported.into(), None)),
                    _ => Ok(()),
                },
            )
            .collect())
    }

    fn vfilesystem_stats_each(
        &self,
        targets: &[impl vfsi_core::AsTarget<Self::File>],
    ) -> vfsi_core::EachResult<vfsi_core::FilesystemStats> {
        if targets.is_empty() {
            Ok(Vec::new())
        } else {
            Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
        }
    }
    fn vfsync_each(&self, files: &[&Self::File], _: SyncMode) -> vfsi_core::EachResult<()> {
        if self.fail_second {
            assert_eq!(files.len(), 2);
            return Ok(mixed_units());
        }
        if self.shape.get() == 63 {
            return Err(ErrorKind::Other.into());
        }
        Ok(files.iter().map(|_| Ok(())).collect())
    }
    fn vset_attrs_ops_each(
        &self,
        updates: &[vfsi_core::SetAttrsOp<impl vfsi_core::AsTarget<Self::File>>],
    ) -> vfsi_core::EachResult<()> {
        self.updates
            .borrow_mut()
            .push(updates.iter().map(|op| op.with_target(())).collect());
        if self.reject_attrs.get() {
            return Err(ErrorKind::PermissionDenied.into());
        }
        Ok(updates.iter().map(|_| Ok(())).collect())
    }

    type File = TestFile;
    type Dir = TestFile;
    fn limits(&self) -> ResourceLimits {
        ResourceLimits::default()
    }
    fn vattrs_each(
        &self,
        paths: &[impl AsTarget<Self::File>],
        options: AttrsOptions,
    ) -> vfsi_core::EachResult<Attrs> {
        if let [path] = paths
            && matches!(path.as_target(), Target::Path(p) if p == Path::new("src"))
        {
            let fields = vfsi_core::AttrMask::MODE | vfsi_core::AttrMask::SIZE;
            return Ok(vec![Ok(vfsi_core::metadata_from_attrs(
                vfsi_core::VfAttrs {
                    file: vfsi_core::FileOperand::from_path("src"),
                    masks: fields,
                    returned: fields,
                    ftype: vfsi_core::VfType::Regular,
                    ..Default::default()
                },
            ))]);
        }
        if self.exchange && self.existing_root {
            assert!(!options.follow_final_symlink());
            return Ok(paths
                .iter()
                .map(|_| Ok(tree_entry(Path::new("/out"), true).attrs().clone()))
                .collect());
        }
        if self.publishing.get() && self.shape.get() == 55 {
            return Ok(paths
                .iter()
                .map(|_| Ok(tree_entry(Path::new("/existing"), false).attrs().clone()))
                .collect());
        }
        if self.shape.get() == 90 {
            assert!(!options.follow_final_symlink());
            self.metadata.set(self.metadata.get() + 1);
            return Ok(paths
                .iter()
                .map(|_| Err(OpError::unknown(ErrorKind::NotFound.into(), None)))
                .collect());
        }
        if self.publishing.get() {
            assert!(!options.follow_final_symlink());
            return Ok(paths
                .iter()
                .map(|_| Err(OpError::failed(ErrorKind::NotFound.into(), None)))
                .collect());
        }
        assert!(self.tree.get(), "unexpected metadata");
        assert!(!options.follow_final_symlink());
        self.metadata.set(self.metadata.get() + 1);
        Ok(paths
            .iter()
            .map(|path| {
                tree_entry(
                    match path.as_target() {
                        Target::Path(path) => path,
                        Target::Opened(file) => OpenedFile::path(file),
                        Target::Handle(_) => panic!("unexpected object handle"),
                    },
                    true,
                )
                .attrs()
                .clone()
            })
            .map(Ok)
            .collect())
    }
    fn vopen_handles_each_with(
        &self,
        handles: &[FsObjHandle],
        _: OpenOptions,
    ) -> vfsi_core::EachResult<TestFile> {
        match self.handle_replies.take() {
            Some(results) => Ok(results),
            None if handles.is_empty() => Ok(Vec::new()),
            None => Err(ErrorKind::Unsupported.into()),
        }
    }

    fn vopen_ops_each(&self, requests: &[OpenOp]) -> vfsi_core::EachResult<TestFile> {
        self.opens.set(self.opens.get() + 1);
        if let Some(flags) = self.expected_open_flags.get() {
            assert!(requests.iter().all(|request| request.flags() == flags));
        }
        if self.publishing.get() && self.shape.get() == 55 {
            assert!(requests.iter().all(
                |op| op.creation_mode() == 0o600 && op.flags().contains(OpenFlags::CREATE_NEW)
            ));
        }
        if self.shape.get() == 59 {
            return Ok(vec![Ok(TestFile), Ok(TestFile)]);
        }
        if self.fail_second {
            assert_eq!(requests.len(), 2);
            return Ok(mixed_units()
                .into_iter()
                .map(|item| item.map(|()| TestFile))
                .collect());
        }
        if (60..=65).contains(&self.shape.get()) {
            let mut paths = self.replacement_paths.borrow_mut();
            assert!(paths.is_empty(), "one open vector");
            for request in requests {
                assert_eq!(request.flags(), OpenFlags::WRITE | OpenFlags::CREATE_NEW);
                assert_eq!(request.path().parent(), Some(Path::new("/dir")));
                assert_eq!(request.creation_mode(), 0o600);
                paths.push(request.path().to_owned());
            }
            if self.shape.get() == 60 {
                return Ok(vec![
                    Ok(TestFile),
                    Err(OpError::failed(ErrorKind::AlreadyExists.into(), None)),
                ]);
            }
        }
        Ok(requests.iter().map(|_| Ok(TestFile)).collect())
    }
    fn vread_ops_each<'a>(
        &self,
        ops: impl IntoIterator<Item = ReadOp<'a, TestFile>>,
        _: ReadOptions,
    ) -> vfsi_core::EachResult<ReadOutput> {
        self.reads.set(self.reads.get() + 1);
        if self.shape.get() == 6 {
            return Err(vfsi_core::internal::errors::transport(
                vfsi_core::TransportKind::Other,
                "rejected before dispatch",
            ));
        }
        if matches!(self.shape.get(), 23 | 24) {
            if self.reads.get() > 1 {
                return Ok(vec![Ok(ReadOutput::buffered(0, 0, true))]);
            }
            let progress = if self.shape.get() == 23 {
                IoProgress::Read(ReadOutput::buffered(1, 1, false))
            } else {
                IoProgress::Write { bytes_written: 1 }
            };
            return Ok(vec![Err(OpError::unknown(
                std::io::Error::from(ErrorKind::Interrupted),
                Some(progress),
            ))]);
        }
        let mut results: Vec<_> = ops
            .into_iter()
            .take(if matches!(self.shape.get(), 7 | 20) {
                1
            } else {
                usize::MAX
            })
            .enumerate()
            .map(|(index, mut op)| {
                if let Some((_, offset, buffer)) = op.buffer_parts_mut() {
                    buffer.fill(index as u8);
                    ReadOutput::buffered(offset, buffer.len(), self.buffered_eof)
                } else if let Some((_, offset, length)) = op.range_parts() {
                    ReadOutput::owned(offset, vec![index as u8; length.min(1)], false)
                } else {
                    assert!(op.whole_file_path().is_some());
                    ReadOutput::owned(0, vec![index as u8], true)
                }
            })
            .collect();
        match self.shape.get() {
            1 => {
                results.pop();
            }
            2 => results.push(ReadOutput::owned(0, vec![], true)),
            3 => results[0] = ReadOutput::buffered(0, 1, true),
            4 => results[0] = ReadOutput::owned(1, vec![0], true),
            5 => results[0] = ReadOutput::owned(0, vec![0], false),
            20 => results.push(ReadOutput::owned(0, vec![1], true)),
            _ => {}
        }
        Ok(results.into_iter().map(Ok).collect())
    }
    fn vwrite_ops_each<'a>(
        &self,
        ops: impl AsRef<[WriteOp<'a, TestFile>]>,
        _: WriteOptions,
    ) -> vfsi_core::EachResult<WriteOutput> {
        let ops = ops.as_ref();
        self.writes.set(self.writes.get() + 1);
        let (offset, bytes_written) = match self.shape.get() {
            65 if self.writes.get() == 1 => {
                return Ok(vec![Err(OpError::not_attempted(
                    ErrorKind::Interrupted.into(),
                ))]);
            }
            65 => {
                assert_eq!(ops[0].offset(), (self.writes.get() - 2) as u64);
                (ops[0].offset(), 1)
            }
            21 => return Ok(Vec::new()),
            55 | 58 => (0, 3),
            25 => (0, 1),
            26 => return Err(ErrorKind::PermissionDenied.into()),
            22 | 57 | 66 => {
                return Ok(vec![Err(OpError::failed(
                    std::io::Error::from(ErrorKind::Interrupted),
                    Some(if self.shape.get() == 57 {
                        IoProgress::Stream { next_offset: 1 }
                    } else {
                        IoProgress::Write { bytes_written: 2 }
                    }),
                ))]);
            }
            61 => (0, 1), // short successful write
            62..=64 => (0, 2),
            17 => (5, 1),
            18 => (5, 3),
            19 => (u64::MAX, 1),
            _ if self.hardlinks => (0, 3),
            _ => panic!("unexpected write"),
        };
        Ok(ops
            .iter()
            .map(|request| {
                Ok(WriteOutput {
                    offset,
                    bytes_written: if request.data().is_empty() {
                        0
                    } else {
                        bytes_written
                    },
                    stable: false,
                })
            })
            .collect())
    }
    fn vclose_each(&self, files: &mut [TestFile]) -> vfsi_core::EachResult<()> {
        self.closed.set(self.closed.get() + files.len());
        if self.fail_second && files.len() == 2 {
            return Ok(mixed_units());
        }
        if self.shape.get() == 66 {
            return Ok(vec![Err(OpError::unknown(ErrorKind::Other.into(), None))]);
        }
        if matches!(self.shape.get(), 58 | 62) {
            return Err(ErrorKind::Other.into());
        }
        Ok(files.iter().map(|_| Ok(())).collect())
    }
    fn vmkdir_ops_each(
        &self,
        ops: &[vfsi_core::CreateDirOp<impl AsRef<Path>>],
    ) -> vfsi_core::EachResult<()> {
        self.mkdirs.set(self.mkdirs.get() + 1);
        if let Some(error) = self.mkdir_error.take() {
            assert_eq!(ops.len(), 1);
            return Ok(vec![Err(error)]);
        }
        assert!(ops.iter().all(|op| op.mode() == 0o777));
        Ok(ops.iter().map(|_| Ok(())).collect())
    }
    fn vcopy_each(
        &self,
        _pairs: &[(impl AsRef<Path>, impl AsRef<Path>)],
        _: vfsi_core::api::CopyOptions,
    ) -> vfsi_core::EachResult<()> {
        assert!(self.reject_copy, "unexpected copy");
        Err(ErrorKind::PermissionDenied.into())
    }
    fn vrename_each(
        &self,
        pairs: &[(impl AsRef<Path>, impl AsRef<Path>)],
        mode: RenameMode,
    ) -> vfsi_core::EachResult<()> {
        if self.publishing.get() {
            assert_eq!(
                mode,
                if self.exchange && self.existing_root {
                    RenameMode::Exchange
                } else if self.shape.get() == 55 {
                    RenameMode::Replace
                } else {
                    RenameMode::NoReplace
                }
            );
            self.publications.set(self.publications.get() + 1);
            for (src, dst) in pairs {
                assert_eq!(src.as_ref().parent(), dst.as_ref().parent());
                assert!(
                    src.as_ref()
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .starts_with(".vnfs-")
                );
            }
            return Ok(pairs
                .iter()
                .map(|_| match self.shape.get() {
                    51 => Err(OpError::unknown(ErrorKind::TimedOut.into(), None)),
                    52 => Err(OpError::failed(ErrorKind::Unsupported.into(), None)),
                    53 => Err(OpError::unknown(ErrorKind::Interrupted.into(), None)),
                    54 => panic!("lost control during rename"),
                    _ => Ok(()),
                })
                .collect());
        }
        if (60..=65).contains(&self.shape.get()) {
            assert_eq!(
                self.shape.get(),
                64,
                "published after a preparation failure"
            );
            assert_eq!(self.closed.get(), 2);
            assert_eq!(pairs.len(), 2);
            return Ok(vec![
                Ok(()),
                Err(OpError::unknown(ErrorKind::TimedOut.into(), None)),
            ]);
        }
        if pairs.is_empty() {
            Ok(Vec::new())
        } else {
            Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
        }
    }
    fn vremove_each(
        &self,
        paths: &[impl AsRef<Path>],
        options: impl Into<RemoveOptions>,
    ) -> vfsi_core::EachResult<()> {
        let options = options.into();
        self.removals.borrow_mut().push((
            paths.iter().map(|path| path.as_ref().to_owned()).collect(),
            options.mode(),
            options.with_mode(RemoveMode::Entry),
        ));
        if self.shape.get() == 6 {
            Err(vfsi_core::internal::errors::transport(
                vfsi_core::TransportKind::Other,
                "lost removal reply",
            ))
        } else {
            Ok(paths.iter().map(|_| Ok(())).collect())
        }
    }
    fn vstream_each(
        &self,
        paths: &[impl AsRef<Path>],
        _: StreamOptions,
        mut callback: impl FnMut(usize, StreamChunk<'_>) -> IoResult<std::ops::ControlFlow<()>>,
    ) -> vfsi_core::EachResult<StreamCompletion> {
        let payload = StreamChunk {
            offset: 0,
            data: b"payload",
            eof: true,
        };
        if matches!(self.shape.get(), 30 | 31) {
            // Ignore a callback failure and incorrectly claim success.
            for _ in 0..2 {
                assert!(callback(0, payload).is_err());
            }
            if self.shape.get() == 31 {
                return Ok(vec![Err(vfsi_core::OpError::not_attempted(
                    std::io::Error::from_raw_os_error(libc::ENOENT),
                ))]);
            }
            return Ok(vec![Ok(StreamCompletion::Complete)]);
        }
        if let shape @ 70..=73 = self.shape.get() {
            // Missing EOF, empty nonterminal chunk, repeated EOF, or data after EOF.
            let _ = callback(
                0,
                StreamChunk {
                    offset: 0,
                    data: b"a",
                    eof: shape >= 72,
                },
            );
            if shape != 70 {
                let _ = callback(
                    0,
                    StreamChunk {
                        offset: 1,
                        data: if shape == 73 { b"b" } else { b"" },
                        eof: shape != 71,
                    },
                );
            }
            return Ok(vec![Ok(StreamCompletion::Complete)]);
        }
        if let shape @ 32..=37 = self.shape.get() {
            use StreamCompletion::{Complete, Stopped};
            // A faulty backend can ignore a rejected chunk or misreport a stop.
            let _ = callback(
                0,
                StreamChunk {
                    offset: 0,
                    data: b"a",
                    eof: false,
                },
            );
            let completion = match shape {
                32..=34 => {
                    let (offset, chunk): (_, &[u8]) = match shape {
                        32 => (0, b"duplicate"),
                        33 => (2, b"b"),
                        _ => (1, b"bc"),
                    };
                    let _ = callback(
                        0,
                        StreamChunk {
                            offset,
                            data: chunk,
                            eof: false,
                        },
                    );
                    Complete
                }
                35 => Stopped { next_offset: 2 },
                36 => Complete,
                _ => Stopped { next_offset: 1 },
            };
            return Ok(vec![Ok(completion)]);
        }
        assert!(self.shape.get() == 13, "unexpected stream");
        self.streams.set(self.streams.get() + 1);
        Ok(paths
            .iter()
            .enumerate()
            .map(|(index, _)| {
                if index == 1 {
                    Err(vfsi_core::OpError::failed(
                        std::io::Error::from_raw_os_error(libc::ENOENT),
                        None,
                    ))
                } else {
                    callback(index + self.stream_index_shift.get(), payload)
                        .map(|decision| {
                            if decision.is_break() {
                                StreamCompletion::Stopped { next_offset: 7 }
                            } else {
                                StreamCompletion::Complete
                            }
                        })
                        .map_err(|cause| vfsi_core::OpError::failed(cause, None))
                }
            })
            .collect())
    }
    fn vwalk_pages_each<C: Into<vfsi_core::api::ListDirControl>>(
        &self,
        paths: &[impl AsRef<Path>],
        options: ListDirOptions,
        mut callback: impl FnMut(usize, DirectoryListing) -> IoResult<C>,
    ) -> vfsi_core::EachResult<TraversalCompletion> {
        self.listings.set(self.listings.get() + 1);
        self.directory_options.borrow_mut().push(options);
        if self.tree.get() {
            self.waves
                .borrow_mut()
                .push(paths.iter().map(|p| p.as_ref().to_owned()).collect());
        }
        if matches!(self.shape.get(), 25 | 29) {
            assert_eq!(paths.len(), 2);
            for (index, name) in [(1, "x"), (0, "a"), (1, "y"), (0, "b")] {
                let path = paths[index].as_ref();
                let result = callback(
                    index,
                    DirectoryListing {
                        path: path.to_owned(),
                        entries: vec![tree_entry(&path.join(name), false)],
                    },
                );
                if self.shape.get() == 29 && index == 1 {
                    // A broken backend keeps emitting pages after a root error.
                    assert!(result.is_err());
                } else {
                    result?;
                }
            }
            return Ok(vec![
                Ok(TraversalCompletion::Complete),
                Ok(TraversalCompletion::Complete),
            ]);
        }
        let mut results = Vec::new();
        if self.tree.get() && self.shape.get() == 11 {
            return Err(std::io::Error::from_raw_os_error(libc::EIO));
        }
        for (index, path) in paths.iter().enumerate() {
            let outcome = (|| -> vfsi_core::OpResult<TraversalCompletion> {
                if self.shape.get() == 14 {
                    return Ok(TraversalCompletion::Stopped);
                }
                if self.shape.get() == 15 && index == 0 {
                    return Ok(TraversalCompletion::Complete);
                }
                let pages = if self.shape.get() == 16 {
                    vec![vec![tree_entry(&path.as_ref().join(".."), true)]]
                } else if self.tree.get() {
                    match path.as_ref().to_str().unwrap() {
                        "/tree" => vec![
                            vec![
                                tree_entry(Path::new("/tree/z"), false),
                                tree_entry(Path::new("/tree/prune"), true),
                            ],
                            vec![
                                tree_entry(Path::new("/tree/a"), false),
                                tree_entry(Path::new("/tree/keep"), true),
                                tree_entry(Path::new("/tree/other"), true),
                                tree_symlink(),
                            ],
                        ],
                        "/empty" => vec![vec![]],
                        _ => vec![vec![tree_entry(&path.as_ref().join("file"), false)]],
                    }
                } else {
                    vec![vec![]]
                };
                let mut stopped = false;
                for entries in pages {
                    self.page_calls.set(self.page_calls.get() + 1);
                    stopped = callback(
                        if self.tree.get() && self.shape.get() == 9 {
                            99
                        } else {
                            index
                        },
                        DirectoryListing {
                            path: if self.tree.get()
                                && (self.shape.get() == 10
                                    || (self.shape.get() == 28 && index == 1))
                            {
                                "/wrong-parent".into()
                            } else if self.shape.get() == 15 {
                                path.as_ref().components().collect()
                            } else {
                                path.as_ref().to_owned()
                            },
                            entries,
                        },
                    )
                    .map_err(|cause| vfsi_core::OpError::failed(cause, None))?
                    .into()
                        == vfsi_core::api::ListDirControl::Stop;
                    if stopped {
                        break;
                    }
                }
                Ok(if stopped && self.shape.get() != 38 {
                    TraversalCompletion::Stopped
                } else {
                    TraversalCompletion::Complete
                })
            })();
            let stopped = outcome
                .as_ref()
                .is_ok_and(|completion| *completion == TraversalCompletion::Stopped);
            results.push(outcome);
            if stopped {
                results.extend((index + 1..paths.len()).map(|_| Ok(TraversalCompletion::Stopped)));
                break;
            }
        }
        if self.shape.get() == 26 {
            return Err(std::io::Error::from_raw_os_error(libc::EIO));
        }
        if self.shape.get() == 27 && !results.is_empty() {
            results[0] = Err(vfsi_core::OpError::not_attempted(
                std::io::Error::from_raw_os_error(libc::EIO),
            ));
        }
        if self.shape.get() == 12 && !results.is_empty() {
            results[0] = Err(vfsi_core::OpError::failed(
                std::io::Error::from_raw_os_error(libc::EIO),
                Some(vfsi_core::IoProgress::Write { bytes_written: 1 }),
            ));
        }
        if self.tree.get() {
            match self.shape.get() {
                7 | 28 => {
                    results.pop();
                }
                8 => results.push(Ok(TraversalCompletion::Complete)),
                _ => {}
            }
        }
        Ok(results)
    }
}

fn tree_entry(path: &Path, directory: bool) -> DirEntry {
    DirEntry::new(
        path.to_owned(),
        vfsi_core::metadata_from_attrs(vfsi_core::VfAttrs {
            file: vfsi_core::FileOperand::from_path(path.to_str().unwrap()),
            masks: vfsi_core::AttrMask::MODE,
            returned: vfsi_core::AttrMask::MODE,
            ftype: if directory {
                vfsi_core::VfType::Directory
            } else {
                vfsi_core::VfType::Regular
            },
            ..Default::default()
        }),
    )
}
fn tree_symlink() -> DirEntry {
    DirEntry::new(
        "/tree/link".into(),
        vfsi_core::metadata_from_attrs(vfsi_core::VfAttrs {
            file: vfsi_core::FileOperand::from_path("/tree/link"),
            masks: vfsi_core::AttrMask::MODE,
            returned: vfsi_core::AttrMask::MODE,
            ftype: vfsi_core::VfType::Symlink,
            ..Default::default()
        }),
    )
}
fn tree_fs() -> PortableFs {
    PortableFs {
        tree: Cell::new(true),
        ..Default::default()
    }
}

#[test]
fn combined_metadata_preserves_all_fields_in_one_vector() {
    let fs = PortableFs::default();
    let file = TestFile;
    let mode = Permissions::from_mode(0o640);
    let changes = SetAttrs::new()
        .permissions(mode)
        .len(0)
        .uid(42)
        .gid(7)
        .accessed(std::time::UNIX_EPOCH)
        .modified(std::time::UNIX_EPOCH)
        .with_follow_final_symlink(false);
    let targets = [Target::Path(Path::new("a")), Target::opened(&file)];
    fs.vset_attrs(&targets[..0], changes).unwrap();
    fs.vset_attrs(&targets, changes).unwrap();
    fs.set_attrs("one", changes).unwrap();
    fs.vset_attrs(&["1", "2", "3", "4", "5"], changes).unwrap();
    let batches = fs.updates.take();
    assert_eq!(batches.iter().map(Vec::len).collect::<Vec<_>>(), [2, 1, 5]);
    for update in batches.iter().flatten() {
        assert_eq!(update.requested_permissions(), Some(mode));
        assert_eq!(update.requested_len(), Some(0));
        assert_eq!(update.requested_uid(), Some(42));
        assert_eq!(update.requested_gid(), Some(7));
        assert_eq!(update.requested_accessed(), Some(std::time::UNIX_EPOCH));
        assert_eq!(update.requested_modified(), Some(std::time::UNIX_EPOCH));
        assert!(!update.follow_final_symlink());
    }
    fs.vset_attrs_ops(&[
        changes.with_target("one"),
        changes.len(1).with_target("two"),
    ])
    .unwrap();
    assert_eq!(fs.updates.borrow()[0][1].requested_len(), Some(1));
}

#[test]
fn batch_nofollow_uses_one_metadata_request() {
    let fs = tree_fs();
    assert_eq!(fs.vattrs_nofollow(&["/tree", "/other"]).unwrap().len(), 2);
    assert_eq!(fs.metadata.get(), 1);
}

#[test]
fn uniform_metadata_changes_use_one_vector_per_call() {
    let fs = PortableFs::default();
    let file = TestFile;
    let targets = [
        Target::Path(Path::new("a")),
        Target::opened(&file),
        Target::Path(Path::new("b")),
    ];
    let mode = Permissions::from_mode(0o640);
    fs.vchmod(&targets, mode).unwrap();
    fs.vchown(&targets, Some(42), None).unwrap();
    fs.vchown(&targets, None, Some(7)).unwrap();
    fs.vchown(&targets, Some(42), Some(7)).unwrap();
    fs.vtruncate(&targets, 0).unwrap();
    fs.vtouch(&targets).unwrap();
    let batches = fs.updates.take();
    let [modes, owners, groups, both, lengths, times] = batches.as_slice() else {
        panic!("expected one batch per update");
    };
    assert!(batches.iter().all(|batch| batch.len() == targets.len()));
    for op in modes {
        assert_eq!(op.requested_permissions(), Some(mode));
    }
    for (batch, ids) in [
        (owners, (Some(42), None)),
        (groups, (None, Some(7))),
        (both, (Some(42), Some(7))),
    ] {
        for op in batch {
            assert_eq!((op.requested_uid(), op.requested_gid()), ids);
        }
    }
    assert!(lengths.iter().all(|op| op.requested_len() == Some(0)));
    let timestamp = times[0].requested_modified().unwrap();
    assert!(
        times
            .iter()
            .all(|op| op.requested_modified() == Some(timestamp))
    );
}

#[test]
fn empty_metadata_updates_skip_dispatch() {
    let fs = PortableFs::default();
    let mode = Permissions::from_mode(0o640);
    let empty: &[&str] = &[];
    fs.vchmod(empty, mode).unwrap();
    fs.vchown(empty, None, Some(42)).unwrap();
    fs.vtruncate(empty, 1).unwrap();
    fs.vtouch(empty).unwrap();
    assert!(fs.updates.borrow().is_empty());
}

#[test]
fn require_all_snapshots_the_effective_request() {
    let from_mask = AttrsOptions::from(Attributes::SIZE);
    assert!(from_mask.follow_final_symlink());
    assert_eq!(from_mask.fields(), Attributes::SIZE);
    assert!(from_mask.required_fields().is_empty());
    let query = AttrsOptions::nofollow(Attributes::SIZE).with_required_fields(Attributes::MODE);
    let strict = query.require_all();
    assert_eq!(strict.required_fields(), query.fields());
    assert!(!strict.follow_final_symlink());
    let listing = ListDirOptions::new().with_fields(Attributes::SIZE);
    assert_eq!(
        listing.require_all().required_fields(),
        Attributes::SIZE | Attributes::MODE
    );
    assert_eq!(
        ListDirOptions::new().require_all().required_fields(),
        ListDirOptions::new().fields()
    );
    let fs = tree_fs();
    let result: vfsi_core::VResult<_> = fs.vlist_with(&["/tree"], listing.require_all());
    assert!(result.is_err());
}

#[test]
fn close_files_accepts_owned_arrays_and_borrowed_slices() {
    let fs = PortableFs::default();
    let mut files = [TestFile, TestFile];
    fs.vclose(&mut files[..1]).unwrap();
    fs.vclose([TestFile, TestFile]).unwrap();
    assert_eq!(fs.closed.get(), 3);
}

#[test]
fn single_path_batches_do_not_allocate_request_vectors() {
    let fs = PortableFs::default();
    let (_, direct, _) =
        allocation::measure(|| fs.vmkdir_ops(&[CreateDirOp::new("a", 0o777)]).unwrap());
    let (_, batch, _) = allocation::measure(|| fs.vmkdir(&["a"]).unwrap());
    assert_eq!(direct, batch);
    let (_, direct, _) =
        allocation::measure(|| fs.vopen_ops(&[OpenOp::new("a", OpenFlags::READ)]).unwrap());
    let (_, batch, _) = allocation::measure(|| fs.vopen(&["a"]).unwrap());
    assert_eq!(direct, batch);
}

#[test]
fn small_metadata_batches_allocate_like_direct_requests() {
    let fs = PortableFs::default();
    fs.updates.borrow_mut().reserve(12);
    let paths = ["a", "b", "c", "d"];
    let ops = paths.map(|path| SetAttrsOp::new(path).len(0));
    for n in 1..=4 {
        let (_, direct, _) = allocation::measure(|| fs.vset_attrs_ops(&ops[..n]).unwrap());
        let (_, batch, _) = allocation::measure(|| fs.vtruncate(&paths[..n], 0).unwrap());
        let (_, combined, _) = allocation::measure(|| {
            fs.vset_attrs(&paths[..n], SetAttrs::new().len(0).gid(7))
                .unwrap()
        });
        assert_eq!(direct, batch);
        assert_eq!(direct, combined);
    }
}

#[test]
fn single_target_metadata_needs_no_extra_descriptor_allocation() {
    let fs = PortableFs::default();
    // Reserve the mock's recording space outside the measured calls.
    fs.updates.borrow_mut().reserve(3);
    let op = SetAttrsOp::new("a").len(0);
    let (_, direct, _) = allocation::measure(|| fs.vset_attrs_ops(&[op]).unwrap());
    let (_, scalar, _) = allocation::measure(|| fs.truncate("a", 0).unwrap());
    let (_, single, _) = allocation::measure(|| fs.vtruncate(&["a"], 0).unwrap());
    assert_eq!(scalar, direct);
    assert_eq!(single, direct);
}

#[test]
fn std_io_collecting_a_full_utf8_chunk_reuses_the_read_buffer() {
    use std::io::Read;

    let fs = PortableFs {
        buffered_eof: true,
        ..Default::default()
    };
    let file = TestFile;
    let mut bytes = Vec::new();
    let mut text = String::new();
    let (_, reads, read_bytes) =
        allocation::measure(|| fs.std_io(&file).read_to_end(&mut bytes).unwrap());
    let (_, strings, string_bytes) =
        allocation::measure(|| fs.std_io(&file).read_to_string(&mut text).unwrap());
    assert!(!bytes.is_empty());
    assert_eq!(bytes.len(), bytes.capacity());
    assert_eq!(bytes, text.as_bytes());
    assert_eq!((strings, string_bytes), (reads, read_bytes));
}

#[test]
fn std_io_collectors_reject_malformed_read_failures_without_retry() {
    use std::io::{Read, Seek};

    let file = TestFile;
    for shape in [23, 24] {
        let fs = PortableFs {
            shape: Cell::new(shape),
            ..Default::default()
        };
        let mut io = fs.std_io(&file);
        let mut output = b"existing".to_vec();
        let error = io.read_to_end(&mut output).unwrap_err();
        assert_eq!(
            vfsi_core::transport_kind(&error),
            Some(vfsi_core::TransportKind::InvalidReply),
        );
        assert_eq!(output, b"existing");
        assert_eq!(io.stream_position().unwrap(), 0);
        assert_eq!(fs.reads.get(), 1);
    }
}

#[test]
fn malformed_std_io_write_replies_require_cursor_recovery() {
    use std::io::{Seek, SeekFrom, Write};

    let fs = PortableFs::default();
    let file = TestFile;
    for shape in [18, 19, 21, 22] {
        let mut io = fs.std_io(&file);
        io.seek(SeekFrom::Start(5)).unwrap();
        fs.shape.set(shape);
        assert_eq!(
            vfsi_core::transport_kind(&io.write(b"x").unwrap_err()),
            Some(vfsi_core::TransportKind::InvalidReply),
        );

        let calls = fs.writes.get();
        fs.shape.set(17);
        assert!(io.stream_position().is_err(), "shape {shape}");
        assert!(io.write(b"y").is_err(), "shape {shape}");
        assert_eq!(fs.writes.get(), calls);

        io.seek(SeekFrom::Start(5)).unwrap();
        assert_eq!(io.write(b"z").unwrap(), 1);
        assert_eq!(io.stream_position().unwrap(), 6);
        assert_eq!(fs.writes.get(), calls + 1);
    }
}

#[test]
fn remove_dispatches_one_entry_without_metadata_or_replay() {
    let fs = PortableFs::default();
    let path = Path::new("/entry");
    fs.remove(path).unwrap();
    assert_eq!(
        *fs.removals.borrow(),
        [(
            vec![path.to_owned()],
            RemoveMode::Entry,
            RemoveOptions::default()
        )]
    );
    assert_eq!(fs.metadata.get(), 0);
    assert_eq!(fs.listings.get(), 0);

    fs.shape.set(6);
    let error = fs.remove(path).unwrap_err();
    assert_eq!(
        vfsi_core::transport_kind(&error),
        Some(vfsi_core::TransportKind::Other)
    );
    assert_eq!(
        fs.removals.borrow().len(),
        2,
        "a lost reply must not trigger a retry"
    );
}

#[test]
fn ensure_empty_tree_only_empties_after_a_confirmed_conflict() {
    use vfsi_core::OpError;
    let fs = tree_fs();
    fs.ensure_empty_tree("/new").unwrap();
    assert!(fs.removals.borrow().is_empty());
    let exists = || std::io::Error::from(ErrorKind::AlreadyExists);
    for error in [
        OpError::unknown(exists(), None),
        OpError::not_attempted(exists()),
    ] {
        fs.mkdir_error.replace(Some(error));
        assert_eq!(
            fs.ensure_empty_tree("/old").unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
        assert!(fs.removals.borrow().is_empty());
    }
    fs.mkdir_error
        .replace(Some(OpError::failed(exists(), None)));
    fs.ensure_empty_tree("/old").unwrap();
    assert_eq!(
        *fs.removals.borrow(),
        [(
            vec![PathBuf::from("/old")],
            RemoveMode::Contents,
            RemoveOptions::default()
        )]
    );
}

#[test]
fn empty_tree_helpers_dispatch_once_without_handles_or_listing() {
    let fs = tree_fs();
    let path = Path::new("/empty");
    let options = RemoveOptions::new()
        .with_batch_size(std::num::NonZeroUsize::new(2))
        .with_continue_on_error(true)
        .with_retries(1);
    fs.empty_tree(path).unwrap();
    fs.empty_tree_with(path, options).unwrap();
    assert_eq!(
        *fs.removals.borrow(),
        [
            (
                vec![path.to_owned()],
                RemoveMode::Contents,
                RemoveOptions::default()
            ),
            (vec![path.to_owned()], RemoveMode::Contents, options)
        ]
    );
    assert_eq!(fs.metadata.get(), 0, "backend validates the root");
    assert_eq!(
        fs.listings.get(),
        0,
        "do not collect entries in the extension"
    );

    fs.shape.set(6);
    let error = fs.empty_tree_with(path, options).unwrap_err();
    assert!(vfsi_core::transport_kind(&(error)).is_some());
    let _: &std::io::Error = &error;
    assert_eq!(
        fs.removals.borrow().len(),
        3,
        "never replay a lost mutation reply"
    );
    assert_eq!(fs.metadata.get(), 0);
}

#[test]
fn listdir_default_stops_before_next_page_without_metadata_or_root_events() {
    let fs = tree_fs();
    let mut seen = Vec::new();
    assert_eq!(
        fs.walk(
            "/tree",
            ListDirOptions::new().with_fields(Attributes::MODE),
            |event| {
                assert_eq!(event.kind, WalkEventKind::Entry);
                assert_eq!(event.depth, 1);
                seen.push(event.entry.path().to_owned());
                Ok(WalkControl::Stop)
            }
        )
        .unwrap(),
        TraversalCompletion::Stopped
    );
    assert_eq!(seen, [Path::new("/tree/z")]);
    assert_eq!(fs.page_calls.get(), 1);
    assert_eq!(fs.metadata.get(), 0);
}

#[test]
fn listdir_requires_a_root_page_even_for_an_empty_directory() {
    let fs = tree_fs();
    for recursive in [false, true] {
        let options = ListDirOptions::new().with_recursive(recursive);
        let visitor = |_: &WalkEvent| panic!("empty directory must not emit an entry");
        fs.shape.set(0);
        assert_eq!(
            fs.walk("/empty", options, visitor).unwrap(),
            TraversalCompletion::Complete
        );
        fs.shape.set(15);
        let error = fs.walk("/empty", options, visitor).unwrap_err();
        assert_eq!(
            vfsi_core::transport_kind(&error),
            Some(vfsi_core::TransportKind::InvalidReply)
        );
    }
    assert_eq!(fs.listings.get(), 4);
    assert_eq!(fs.page_calls.get(), 2);
}

#[test]
fn listdir_preserves_callback_error_provenance_in_every_presentation_mode() {
    for sort in [false, true] {
        for lifecycle in [false, true] {
            for expected in [
                std::io::Error::from_raw_os_error(libc::ENOSPC),
                vfsi_core::internal::errors::from_status(vfsi_core::StatusCode::Nfs(13)),
                vfsi_core::internal::errors::from_status(vfsi_core::StatusCode::Smb(0xc000_0022)),
                vfsi_core::internal::errors::transport(
                    vfsi_core::TransportKind::Connection,
                    "nested operation lost its reply",
                ),
                vfsi_core::internal::errors::transport(
                    vfsi_core::TransportKind::Other,
                    "unattributed nested failure",
                ),
            ] {
                let fs = tree_fs();
                let expected = vfsi_core::internal::errors::with_context(
                    expected,
                    "nested operation",
                    "/nested/file",
                );
                let facts = (
                    expected.kind(),
                    vfsi_core::native_status(&expected),
                    vfsi_core::transport_kind(&expected),
                    expected.to_string(),
                );
                let source =
                    expected.get_ref().unwrap() as *const (dyn std::error::Error + Send + Sync);
                let mut expected = Some(expected);
                let mut calls = 0;
                let actual = fs
                    .walk(
                        "/tree",
                        WalkOptions::new(ListDirOptions::new())
                            .with_sort_by_name(sort)
                            .with_enter_leave(lifecycle),
                        |_| {
                            calls += 1;
                            Err(expected.take().expect("callback error must not replay"))
                        },
                    )
                    .unwrap_err();
                assert_eq!(
                    (
                        actual.kind(),
                        vfsi_core::native_status(&actual),
                        vfsi_core::transport_kind(&actual),
                        actual.to_string()
                    ),
                    facts,
                    "sort={sort}, lifecycle={lifecycle}"
                );
                assert_eq!(
                    vfsi_core::internal::errors::operation(&actual),
                    Some("nested operation")
                );
                assert_eq!(
                    vfsi_core::internal::errors::path(&actual),
                    Some(Path::new("/nested/file"))
                );
                assert!(std::ptr::eq(actual.get_ref().unwrap(), source));
                assert_eq!(calls, 1, "stop immediately after the callback failure");
            }
        }
    }
}

#[test]
fn listdir_rejects_malformed_pages_and_preserves_unindexed_rejections_without_replay() {
    for shape in 7..=11 {
        let fs = tree_fs();
        fs.shape.set(shape);
        let mut calls = 0;
        let error = fs
            .walk("/tree", ListDirOptions::new(), |_| {
                calls += 1;
                Ok(WalkControl::Continue)
            })
            .unwrap_err();
        if shape == 11 {
            assert_eq!(error.raw_os_error(), Some(libc::EIO));
            assert_eq!(vfsi_core::transport_kind(&error), None);
        } else {
            assert_eq!(
                vfsi_core::transport_kind(&error),
                Some(vfsi_core::TransportKind::InvalidReply),
                "shape {shape}: {error}"
            );
        }
        assert_eq!(fs.listings.get(), 1, "never replay a malformed reply");
        if shape >= 9 {
            assert_eq!(calls, 0);
        }
    }
}

#[test]
fn paged_walk_rejects_sibling_skips_without_depth_first_order() {
    let fs = tree_fs();
    let error = fs
        .walk("/tree", ListDirOptions::tree(), |_| {
            Ok(WalkControl::SkipSiblings)
        })
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidInput);
    assert!(error.to_string().contains("enter_leave(true)"));
    assert_eq!(fs.waves.borrow().len(), 1);
}

#[test]
fn listdir_lifecycle_sorts_prunes_and_balances_directory_events() {
    let fs = tree_fs();
    let mut seen = Vec::new();
    fs.walk(
        "/tree",
        vfsi_core::api::WalkOptions::new(ListDirOptions::new().with_recursive(true))
            .with_enter_leave(true)
            .with_sort_by_name(true),
        |event| {
            seen.push((event.kind, event.entry.path().to_owned(), event.depth));
            Ok(
                if event.kind == WalkEventKind::Enter
                    && event.entry.path() == Path::new("/tree/prune")
                {
                    WalkControl::SkipSubtree
                } else {
                    WalkControl::Continue
                },
            )
        },
    )
    .unwrap();
    use WalkEventKind::{Enter, Entry, Leave};
    assert_eq!(
        seen,
        [
            (Enter, "/tree", 0),
            (Entry, "/tree/a", 1),
            (Enter, "/tree/keep", 1),
            (Entry, "/tree/keep/file", 2),
            (Leave, "/tree/keep", 1),
            (Entry, "/tree/link", 1),
            (Enter, "/tree/other", 1),
            (Entry, "/tree/other/file", 2),
            (Leave, "/tree/other", 1),
            (Enter, "/tree/prune", 1),
            (Leave, "/tree/prune", 1),
            (Entry, "/tree/z", 1),
            (Leave, "/tree", 0),
        ]
        .map(|(kind, path, depth)| (kind, Path::new(path).to_owned(), depth))
    );
    assert!(
        fs.waves
            .borrow()
            .iter()
            .flatten()
            .all(|p| p != Path::new("/tree/prune") && p != Path::new("/tree/link"))
    );
}

#[test]
fn strict_walk_preserves_backend_name_matching_and_requested_spelling() {
    let fs = PortableFs {
        case_insensitive: true,
        ..tree_fs()
    };
    let options = WalkOptions::new(ListDirOptions::tree().with_allow_symlink_components(false))
        .with_enter_leave(true);
    let mut seen = Vec::new();
    fs.walk("/tree/readme", options, |event| {
        seen.push(event.entry.path().to_owned());
        Ok(WalkControl::Continue)
    })
    .unwrap();
    assert_eq!(seen, [Path::new("/tree/readme")]);
    assert_eq!(
        fs.walk("/tree/missing", options, |_| panic!("missing root"))
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::NotFound
    );
    assert_eq!(fs.page_calls.get(), 0);
}

#[test]
fn listdir_lifecycle_root_pruning_stop_and_empty_directory_need_no_child_reads() {
    for decision in [WalkControl::SkipSubtree, WalkControl::Stop] {
        let fs = tree_fs();
        let mut kinds = Vec::new();
        let completion = fs
            .walk(
                "/tree",
                vfsi_core::api::WalkOptions::new(ListDirOptions::new().with_recursive(true))
                    .with_enter_leave(true),
                |event| {
                    kinds.push(event.kind);
                    Ok(if event.kind == WalkEventKind::Enter {
                        decision
                    } else {
                        WalkControl::Continue
                    })
                },
            )
            .unwrap();
        assert_eq!(fs.page_calls.get(), 0);
        if decision == WalkControl::Stop {
            assert_eq!(completion, TraversalCompletion::Stopped);
            assert_eq!(kinds, [WalkEventKind::Enter]);
        } else {
            assert_eq!(completion, TraversalCompletion::Complete);
            assert_eq!(kinds, [WalkEventKind::Enter, WalkEventKind::Leave]);
        }
    }
    let fs = tree_fs();
    let mut kinds = Vec::new();
    fs.walk(
        "/empty",
        vfsi_core::api::WalkOptions::new(ListDirOptions::new()).with_enter_leave(true),
        |event| {
            kinds.push(event.kind);
            Ok(WalkControl::Continue)
        },
    )
    .unwrap();
    assert_eq!(kinds, [WalkEventKind::Enter, WalkEventKind::Leave]);
}

#[test]
fn buffered_listdir_forwards_remaining_budgets_fields_and_resolution_policy() {
    // Scripted pages exercise the adapter, not a second implementation of
    // traversal limits. Real-backend policy cases live in directory_pages.rs.
    for (recursive, lifecycle, sort) in [
        (false, false, true),
        (true, false, true),
        (false, true, false),
        (true, true, false),
    ] {
        let fs = tree_fs();
        fs.walk(
            "/tree",
            vfsi_core::api::WalkOptions::new(
                ListDirOptions::new()
                    .with_recursive(recursive)
                    .with_fields(Attributes::MODE)
                    .with_max_entries(20)
                    .with_max_path_bytes(1024),
            )
            .with_enter_leave(lifecycle)
            .with_sort_by_name(sort),
            |_| Ok(WalkControl::Continue),
        )
        .unwrap();
        let calls = fs.directory_options.borrow();
        let first = calls[0].directory_options(fs.limits());
        assert_eq!(
            first.max_entries_or(vfsi_core::api::DEFAULT_DIRECTORY_MAX_ENTRIES),
            20 - usize::from(lifecycle)
        );
        assert_eq!(
            first.max_path_bytes_or(vfsi_core::api::DEFAULT_DIRECTORY_MAX_PATH_BYTES),
            1024 - if recursive || lifecycle {
                "/tree".len()
            } else {
                0
            }
        );
        for options in calls.iter() {
            assert_eq!(options.fields(), Attributes::MODE);
            assert!(!options.recursive());
            assert_eq!(options.allow_symlink_components(), !recursive && !lifecycle);
        }
    }
}

#[test]
fn blanket_extensions_preserve_vector_dispatch_and_root_grouping() {
    let fs = PortableFs::default();
    assert_eq!(fs.vread(&["/a", "/b"]).unwrap(), [vec![0], vec![1]]);
    assert_eq!(fs.reads.get(), 1);
    assert_eq!(fs.read("/a").unwrap(), [0]);
    assert_eq!(fs.reads.get(), 2);
    let listings = fs.vlist_with(&["/a", "/b"], ListDirOptions::new()).unwrap();
    assert_eq!(fs.listings.get(), 1);
    assert_eq!(listings[0].path, Path::new("/a"));
    assert_eq!(listings[1].path, Path::new("/b"));
}

#[test]
fn directory_visitors_do_not_publish_malformed_entries() {
    let fs = PortableFs::default();
    fs.shape.set(16);
    let error = fs
        .walk_pages(
            &["/tree"],
            ListDirOptions::new(),
            |_, _| -> IoResult<ControlFlow<()>> {
                panic!("malformed page must not reach the caller");
            },
        )
        .unwrap_err();
    assert_eq!(error.index(), Some(0));
    assert_eq!(
        vfsi_core::transport_kind(error.cause()),
        Some(vfsi_core::TransportKind::InvalidReply)
    );
}

#[test]
fn strict_read_and_write_helpers_validate_backend_successes() {
    let fs = PortableFs::default();
    let error = fs
        .vread_with(
            &["/a", "/b"],
            ReadOptions::new().with_max_total_bytes(std::num::NonZeroUsize::new(1).unwrap()),
        )
        .unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert_eq!(
        vfsi_core::transport_kind(error.cause()),
        Some(vfsi_core::TransportKind::InvalidReply)
    );

    let file = TestFile;
    let writes = [WriteOp::at(&file, 0, b"ab")];
    fs.shape.set(17);
    let short = fs.vwrite_ops(writes, WriteOptions::new()).unwrap();
    assert_eq!((short[0].offset, short[0].bytes_written), (5, 1));
    for shape in [17, 18, 19] {
        fs.shape.set(shape);
        let error = fs
            .vwrite_ops(writes, WriteOptions::new().with_write_all(true))
            .unwrap_err();
        assert_eq!(error.index(), Some(0));
        assert_eq!(
            vfsi_core::transport_kind(error.cause()),
            Some(vfsi_core::TransportKind::InvalidReply)
        );
    }
}

#[test]
fn text_batch_reuses_file_buffers_in_one_vector_read() {
    let fs = PortableFs::default();
    let paths = ["/file"; 128];
    let (_, byte_allocations, _) = allocation::measure(|| fs.vread(&paths).unwrap());
    let (strings, text_allocations, _) =
        allocation::measure(|| fs.vread_to_strings(&paths).unwrap());
    assert_eq!(fs.reads.get(), 2);
    assert_eq!(strings.len(), paths.len());
    for (index, text) in strings.iter().enumerate() {
        assert_eq!(text.as_bytes(), &[index as u8]);
    }
    assert!(text_allocations <= byte_allocations);
}

#[test]
fn whole_file_batch_adds_no_allocations_for_validation() {
    let fs = PortableFs::default();
    let ops = || (0..4096).map(|_| ReadOp::whole("/file"));
    let (_, backend_allocations, backend_bytes) =
        allocation::measure(|| fs.vread_ops_each(ops(), ReadOptions::new()).unwrap());
    let (results, allocations, bytes) =
        allocation::measure(|| fs.vread_ops(ops(), ReadOptions::new()).unwrap());
    assert_eq!(results.len(), 4096);
    assert!(
        results
            .iter()
            .all(|read| read.bytes_read() == 1 && read.eof())
    );
    assert_eq!((allocations, bytes), (backend_allocations, backend_bytes));
}

#[test]
fn read_batch_keeps_bounds_aligned_across_whole_file_runs() {
    let fs = PortableFs::default();
    let mut buffer = [0; 2];
    let results = fs
        .vread_ops(
            [
                ReadOp::whole("/a"),
                ReadOp::whole("/b"),
                ReadOp::range(&TestFile, 7, 2),
                ReadOp::whole("/c"),
                ReadOp::whole("/d"),
                ReadOp::into(&TestFile, 9, &mut buffer),
                ReadOp::whole("/e"),
                ReadOp::whole("/f"),
            ],
            ReadOptions::new(),
        )
        .unwrap();
    assert_eq!(
        results.iter().map(ReadOutput::offset).collect::<Vec<_>>(),
        [0, 0, 7, 0, 0, 9, 0, 0],
    );
    assert_eq!(results[2].data(), Some([2].as_slice()));
    assert_eq!(results[5].bytes_read(), 2);
    assert_eq!(buffer, [5, 5]);
}

#[test]
fn read_batch_checks_buffer_and_range_successes() {
    let fs = PortableFs::default();
    let file = TestFile;
    let mut buffer = [0; 2];
    let results = fs
        .vread_ops(
            [
                ReadOp::range(&file, 7, 2),
                ReadOp::into(&file, 9, &mut buffer),
            ],
            ReadOptions::new(),
        )
        .unwrap();
    assert_eq!(results[0].data(), Some([0].as_slice()));
    assert_eq!(results[1].bytes_read(), buffer.len());
    assert_eq!(buffer, [1, 1]);

    let error = fs
        .vread_ops(
            [ReadOp::range(&file, 7, 2), ReadOp::range(&file, 9, 2)],
            ReadOptions::new().with_max_total_bytes(std::num::NonZeroUsize::new(3).unwrap()),
        )
        .unwrap_err();
    assert_eq!(error.index(), None);
    assert_eq!(
        vfsi_core::transport_kind(error.cause()),
        Some(vfsi_core::TransportKind::InvalidReply)
    );

    let mut empty = [];
    fs.shape.set(3);
    let error = fs
        .vread_ops([ReadOp::into(&file, 0, &mut empty)], ReadOptions::new())
        .unwrap_err();
    assert_eq!(error.index(), Some(0));

    fs.shape.set(4);
    let error = fs
        .vread_ops([ReadOp::range(&file, 7, 2)], ReadOptions::new())
        .unwrap_err();
    assert_eq!(error.index(), Some(0));
    assert_eq!(
        vfsi_core::transport_kind(error.cause()),
        Some(vfsi_core::TransportKind::InvalidReply)
    );
}

#[test]
fn file_replacement_rejects_a_success_at_the_wrong_offset() {
    let fs = PortableFs::default();
    fs.shape.set(17);
    let error = fs.write("/file", b"x").unwrap_err();
    assert_eq!(
        vfsi_core::transport_kind(&error),
        Some(vfsi_core::TransportKind::InvalidReply)
    );
    let error = fs
        .vwrite(&[("/empty", b"".as_slice()), ("/bad", b"x")])
        .unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert_eq!(
        vfsi_core::transport_kind(error.cause()),
        Some(vfsi_core::TransportKind::InvalidReply)
    );
    assert_eq!(fs.closed.get(), 2);
}

#[test]
fn empty_directory_batches_do_not_dispatch() {
    let fs = tree_fs();
    let paths: &[&str] = &[];
    assert!(fs.vlist(paths).unwrap().is_empty());
    assert!(
        fs.vlist_each(paths, ListDirOptions::new())
            .unwrap()
            .is_empty()
    );
    assert!(
        fs.vtree_with(paths, ListDirOptions::tree())
            .unwrap()
            .is_empty()
    );
    assert!(
        fs.vlist_each(paths, ListDirOptions::tree())
            .unwrap()
            .is_empty()
    );
    assert_eq!(fs.listings.get(), 0);
}

#[test]
fn flat_collection_does_not_allocate_a_map_or_tree_per_root() {
    let fs = PortableFs::default();
    let paths = ["/empty"; 256];
    let (_, native, _) = allocation::measure(|| {
        fs.vwalk_pages_each(&paths, ListDirOptions::new(), |_, _| {
            Ok(ControlFlow::Continue(()))
        })
        .unwrap()
    });
    let (flat, strict, _) = allocation::measure(|| fs.vlist(&paths).unwrap());
    let (each, independent, _) =
        allocation::measure(|| fs.vlist_each(&paths, ListDirOptions::new()).unwrap());
    assert_eq!(flat.len(), paths.len());
    assert_eq!(each.len(), paths.len());
    // Allow a fixed number of buffers for slots, validation and final output.
    assert!(strict <= native + 4);
    assert!(independent <= native + 4);
}

#[test]
fn interleaved_pages_belong_to_input_slots_even_when_paths_match() {
    let fs = tree_fs();
    fs.shape.set(25);
    let paths = ["/same", "/same"];
    let strict = fs.vlist(&paths).unwrap();
    let each = fs.vlist_each(&paths, ListDirOptions::new()).unwrap();
    for listings in [strict, each.into_iter().map(|slot| slot.unwrap()).collect()] {
        let expected = [["a", "b"], ["x", "y"]];
        assert_eq!(listings.len(), 2);
        for (listing, names) in listings.iter().zip(expected) {
            assert_eq!(listing.entries.len(), 2);
            for (entry, name) in listing.entries.iter().zip(names) {
                assert_eq!(entry.path(), Path::new("/same").join(name));
            }
        }
    }
    assert_eq!(fs.listings.get(), 2);
}

#[test]
fn shallow_collection_keeps_duplicate_empty_and_failed_roots_in_one_visit() {
    let fs = tree_fs();
    let opts = ListDirOptions::new().with_fields(Attributes::MODE);
    let paths = ["/tree", "/empty", "/tree"];
    let listings = fs.vlist_each(&paths, opts).unwrap();
    assert_eq!(fs.listings.get(), 1);
    assert_eq!(fs.page_calls.get(), 5);
    assert_eq!(listings.len(), 3);
    for (path, result) in paths.iter().zip(listings) {
        let listing = result.unwrap();
        assert_eq!(listing.path, Path::new(path));
        assert_eq!(listing.entries.len(), if *path == "/empty" { 0 } else { 6 });
    }
    // The second page exceeds the aggregate limit. Discard that root's
    // first page but retain both independent empty siblings.
    let results = fs
        .vlist_each(&["/empty", "/tree", "/empty"], opts.with_max_entries(2))
        .unwrap();
    assert!(results[0].is_ok() && results[2].is_ok());
    assert_limit_error(results[1].as_ref().unwrap_err().cause());
    assert_eq!(fs.listings.get(), 2);
    let shallow = fs.vlist_each(&paths, opts.with_recursive(true)).unwrap();
    assert_eq!(shallow[0].as_ref().unwrap().entries.len(), 6);
    assert_eq!(fs.listings.get(), 3);
}

#[test]
fn shallow_collection_preserves_rejection_and_independent_outcome_errors() {
    let fs = tree_fs();
    let opts = ListDirOptions::new();
    fs.shape.set(11);
    assert_eq!(
        fs.vlist_each(&["/tree"], opts).unwrap_err().raw_os_error(),
        Some(libc::EIO)
    );
    for shape in [12, 27] {
        fs.shape.set(shape);
        let results = fs.vlist_each(&["/tree", "/empty"], opts).unwrap();
        let error = results[0].as_ref().unwrap_err();
        assert_eq!(error.state(), FailureState::Unknown);
        assert_eq!(
            vfsi_core::transport_kind(error.cause()),
            Some(TransportKind::InvalidReply)
        );
        assert!(error.progress().is_none());
        assert!(results[1].is_ok());
    }
    fs.shape.set(26);
    assert_eq!(fs.vlist(&["/tree", "/empty"]).unwrap_err().index(), None);
    let results = fs.vlist_each(&["/tree", "/empty"], opts).unwrap();
    for result in results {
        let error = result.unwrap_err();
        assert_eq!(error.state(), FailureState::Unknown);
        assert_eq!(error.cause().raw_os_error(), Some(libc::EIO));
    }
    for shape in [7, 8, 9, 10, 14, 15, 16] {
        fs.shape.set(shape);
        let results = fs.vlist_each(&["/tree"], opts).unwrap();
        assert_eq!(results.len(), 1);
        let error = results[0].as_ref().unwrap_err();
        assert_eq!(
            vfsi_core::transport_kind(error.cause()),
            Some(TransportKind::InvalidReply)
        );
    }
}

#[test]
fn missing_outcome_for_a_rejected_page_keeps_successful_siblings() {
    let fs = tree_fs();
    fs.shape.set(28);
    let results = fs
        .vlist_each(&["/empty", "/tree"], ListDirOptions::new())
        .unwrap();
    assert_eq!(results.len(), 2);
    assert!(results[0].as_ref().unwrap().entries.is_empty());
    let error = results[1].as_ref().unwrap_err();
    assert_eq!(error.state(), FailureState::Unknown);
    assert_eq!(
        vfsi_core::transport_kind(error.cause()),
        Some(TransportKind::InvalidReply)
    );
    assert_eq!(fs.listings.get(), 1);
}

#[test]
fn directory_collection_rejects_incomplete_or_misassociated_pages() {
    let fs = tree_fs();
    for shape in [10, 14, 15] {
        fs.shape.set(shape);
        let error = fs
            .vlist_with(&["/tree"], ListDirOptions::new())
            .unwrap_err();
        assert_eq!(error.index(), Some(0));
        assert_eq!(
            vfsi_core::transport_kind(error.cause()),
            Some(vfsi_core::TransportKind::InvalidReply)
        );
    }
}

fn assert_limit_error(error: &std::io::Error) {
    assert_eq!(error.kind(), std::io::ErrorKind::FileTooLarge);
    assert_eq!(
        vfsi_core::native_status(error),
        Some(vfsi_core::StatusCode::Errno(libc::EFBIG as u32))
    );
    #[cfg(not(windows))]
    assert_eq!(error.raw_os_error(), Some(libc::EFBIG));
}

#[test]
fn directory_collection_bounds_entries_and_retained_paths() {
    let fs = tree_fs();
    let error = fs
        .vlist_with(&["/one", "/two"], ListDirOptions::new().with_max_entries(1))
        .unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert_limit_error(error.cause());

    let fs = tree_fs();
    let options = ListDirOptions::new().with_recursive(true);
    let tree = fs.tree("/tree").unwrap();
    let listing = &tree[0];
    let path_bytes = listing.path.as_os_str().len()
        + listing
            .entries
            .iter()
            .map(|entry| entry.path().as_os_str().len())
            .sum::<usize>();
    assert_eq!(
        fs.tree_with("/tree", options.with_max_path_bytes(path_bytes))
            .unwrap()[0]
            .entries
            .len(),
        6,
        "count the directory path only once across its two pages",
    );
    let error = fs
        .vtree_with(&["/tree"], options.with_max_path_bytes(path_bytes - 1))
        .unwrap_err();
    assert_eq!(error.index(), Some(0));
    assert_limit_error(error.cause());
}

#[test]
fn extensions_reject_malformed_results_and_do_not_replay_transport_failures() {
    let fs = PortableFs::default();
    for shape in 1..=6 {
        fs.shape.set(shape);
        let before = fs.reads.get();
        let paths = ["/a", "/b"];
        let error = fs.vread(&paths).unwrap_err();
        let text_error = fs.vread_to_strings(&paths).unwrap_err();
        assert_eq!(text_error.index(), error.index());
        assert_eq!(
            vfsi_core::transport_kind(text_error.cause()),
            vfsi_core::transport_kind(error.cause())
        );
        assert!(
            vfsi_core::transport_kind(error.cause()).is_some(),
            "{error}"
        );
        assert_eq!(fs.reads.get(), before + 2);
        if shape == 6 {
            assert_eq!(error.index(), None);
        }
    }
}

#[test]
fn consuming_reads_release_caller_buffers_and_owned_counts_are_derived() {
    let fs = PortableFs::default();
    let file = TestFile;
    let mut buffer = [99; 3];
    let result = fs
        .vread_ops([ReadOp::into(&file, 7, &mut buffer)], ReadOptions::new())
        .unwrap();
    assert_eq!(buffer, [0; 3]);
    assert_eq!((result[0].offset(), result[0].bytes_read()), (7, 3));
    assert!(result[0].is_buffered());
    buffer.fill(42); // Results retain no borrow of caller storage.
    let owned = ReadOutput::owned(2, vec![1, 2, 3], true);
    assert_eq!(owned.bytes_read(), owned.data().unwrap().len());
}

impl OpenedDir for TestFile {
    fn path(&self) -> &Path {
        OpenedFile::path(self)
    }
    fn try_close(&mut self) -> IoResult<()> {
        OpenedFile::try_close(self)
    }
    fn is_closed(&self) -> bool {
        OpenedFile::is_closed(self)
    }
    fn close(self) -> IoResult<()> {
        OpenedFile::close(self)
    }
}

#[test]
fn directory_defaults_match_with_or_without_explicit_options() {
    let fs = PortableFs::default();
    fs.list("/a").unwrap();
    fs.list_with("/b", ListDirOptions::new()).unwrap();
    fs.vlist(&["/c"]).unwrap();
    fs.vlist_with(&["/d"], ListDirOptions::new()).unwrap();
    fs.walk_pages(&["/e"], ListDirOptions::new(), |_, _| {
        Ok(ControlFlow::Continue(()))
    })
    .unwrap();
    fs.walk("/f", ListDirOptions::new(), |_| Ok(WalkControl::Continue))
        .unwrap();
    let options = fs.directory_options.take();
    assert_eq!(options.len(), 6);
    for options in options {
        assert_eq!(options.fields(), Attributes::stat());
        assert!(!options.fields().intersects(
            Attributes::UID
                | Attributes::GID
                | Attributes::ATIME
                | Attributes::MTIME
                | Attributes::CTIME
                | Attributes::CHANGE
        ));
    }
    let selected = Attributes::UID | Attributes::GID | Attributes::MTIME | Attributes::CHANGE;
    fs.list_with("/g", ListDirOptions::new().with_fields(selected))
        .unwrap();
    assert_eq!(
        fs.directory_options.borrow()[0].fields(),
        selected | Attributes::MODE
    );
}

#[test]
fn listing_verbs_override_only_recursion() {
    let fs = PortableFs::default();
    let options = ListDirOptions::tree()
        .with_fields(Attributes::SIZE)
        .with_max_entries(12);
    fs.list_with("/dir", options).unwrap();
    fs.vlist_with(&["/dir"], options).unwrap();
    fs.vlist_each(&["/dir"], options).unwrap()[0]
        .as_ref()
        .unwrap();
    fs.tree_with("/dir", options.with_recursive(false)).unwrap();
    fs.vtree_with(&["/dir"], options.with_recursive(false))
        .unwrap();
    let seen = fs.directory_options.take();
    assert_eq!(seen.len(), 5);
    for (i, actual) in seen.iter().enumerate() {
        assert_eq!(actual.recursive(), i >= 3);
        assert_eq!(actual.fields(), options.fields());
        assert_eq!(actual.max_entries(), Some(12));
    }
}

#[test]
fn consuming_a_cursor_listing_does_not_allocate_per_entry() {
    let mut listing = CursorListing::default();
    listing.entries = (0..256)
        .map(|i| tree_entry(&PathBuf::from(format!("/child-{i}")), true))
        .collect();
    let (count, allocations, bytes) = allocation::measure(|| {
        listing
            .into_entries_with_cursors()
            .rev()
            .fold(0, |n, (entry, cursor)| {
                assert!(entry.attrs().is_dir());
                assert!(cursor.is_none());
                n + 1
            })
    });
    assert_eq!((count, allocations, bytes), (256, 0, 0));
}

#[test]
fn consuming_directory_entries_reuses_the_owned_path_allocation() {
    let path = PathBuf::from("/a/long-owned-directory-entry");
    let pointer = path.as_os_str().as_encoded_bytes().as_ptr();
    let attrs = vfsi_core::metadata_from_attrs(vfsi_core::VfAttrs {
        size: 27,
        returned: Attributes::SIZE,
        ..Default::default()
    });
    let (path, attrs) = DirEntry::new(path, attrs).into_parts();
    assert_eq!(path.as_os_str().as_encoded_bytes().as_ptr(), pointer);
    assert_eq!(attrs.len(), Some(27));
}

#[test]
fn directory_budget_overrides_remain_distinct_from_client_defaults() {
    let defaults = ResourceLimits::new()
        .with_max_directory_entries(7)
        .with_max_directory_path_bytes(11)
        .with_max_walk_depth(DepthLimit::new(3).unwrap());
    let inherited = ListDirOptions::new();
    assert_eq!(inherited.max_entries(), None);
    assert_eq!(inherited.max_path_bytes(), None);
    assert_eq!(inherited.max_depth(), None);
    let resolved = inherited.resolve(defaults);
    assert_eq!(resolved.max_entries(), Some(7));
    assert_eq!(resolved.max_path_bytes(), Some(11));
    assert_eq!(resolved.max_depth(), Some(DepthLimit::new(3).unwrap()));
    for budget in [0, 1, usize::MAX] {
        let options = inherited
            .with_max_entries(budget)
            .with_max_path_bytes(budget);
        assert_eq!(options.max_entries(), Some(budget));
        assert_eq!(options.max_path_bytes(), Some(budget));
        assert_eq!(options.resolve(defaults).max_entries(), Some(budget));
        assert_eq!(options.resolve(defaults).max_path_bytes(), Some(budget));
    }
    let walk = WalkOptions::new(inherited)
        .with_enter_leave(true)
        .with_sort_by_name(true)
        .with_listing_options(resolved);
    assert_eq!(walk.listing_options(), resolved);
    assert!(walk.enter_leave() && walk.sort_by_name());
}

#[test]
fn default_portable_paging_collects_complete_roots_without_backend_types() {
    let fs = tree_fs();
    let pages = fs
        .vlist_pages_each(
            &["/tree", "/empty"],
            vec![None, None],
            ListDirOptions::new().with_page_size(std::num::NonZeroUsize::new(1).unwrap()),
        )
        .unwrap()
        .into_iter()
        .collect::<std::result::Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(pages.len(), 2);
    assert_eq!(pages[0].listing.entries.len(), 6);
    assert!(pages[1].listing.entries.is_empty());
    assert!(
        pages
            .iter()
            .all(|p| p.continuation.is_none() && p.children.is_empty())
    );
    let fs = tree_fs();
    assert_eq!(
        vfsi_core::native_status(
            fs.vlist_pages_each(
                &["/tree"],
                vec![None],
                ListDirOptions::new()
                    .with_max_entries(1)
                    .with_page_size(std::num::NonZeroUsize::new(1).unwrap())
            )
            .unwrap()
            .remove(0)
            .unwrap_err()
            .cause()
        ),
        Some(vfsi_core::StatusCode::Errno(libc::EFBIG as u32))
    );
    assert_eq!(
        fs.page_calls.get(),
        1,
        "stop collecting before a second over-budget page"
    );
}

#[test]
fn read_batch_checks_unconsumed_inputs_without_replaying_the_vector() {
    for shape in [7, 20] {
        let fs = PortableFs::default();
        fs.shape.set(shape);
        let error = fs
            .vread_ops(
                [ReadOp::whole("/a"), ReadOp::whole("/b")],
                Default::default(),
            )
            .unwrap_err();
        assert_eq!(error.index(), None);
        assert_eq!(
            vfsi_core::transport_kind(error.cause()),
            Some(vfsi_core::TransportKind::InvalidReply)
        );
        assert_eq!(fs.reads.get(), 1);
    }
}

#[test]
fn read_batch_treats_the_first_none_as_iterator_exhaustion() {
    let fs = PortableFs::default();
    let mut requests = [Some(ReadOp::whole("/a")), None, Some(ReadOp::whole("/b"))].into_iter();
    let results = fs
        .vread_ops(
            std::iter::from_fn(|| requests.next().flatten()),
            ReadOptions::new(),
        )
        .unwrap();
    assert_eq!(results.len(), 1);
}

#[test]
fn fallback_pages_quarantine_inconsistent_outcomes_without_losing_healthy_roots() {
    for shape in [12, 27] {
        let fs = PortableFs::default();
        fs.shape.set(shape);
        let mut outcomes = fs
            .vlist_pages_each(
                &["/bad", "/healthy"],
                vec![None, None],
                ListDirOptions::new().with_page_size(std::num::NonZeroUsize::new(1).unwrap()),
            )
            .unwrap()
            .into_iter();
        let error = outcomes.next().unwrap().unwrap_err();
        assert_eq!(error.state(), vfsi_core::FailureState::Unknown);
        assert_eq!(
            vfsi_core::transport_kind(error.cause()),
            Some(vfsi_core::TransportKind::InvalidReply)
        );
        assert!(error.progress().is_none());
        assert!(outcomes.next().unwrap().is_ok());
        assert_eq!(fs.listings.get(), 1, "one vector, without replay");
    }
}

#[test]
fn visitor_rejects_completions_inconsistent_with_callback_stop() {
    use std::ops::ControlFlow;
    let fs = PortableFs::default();
    for (shape, decision) in [
        (14, ControlFlow::Continue(())),
        (38, ControlFlow::Break(())),
    ] {
        fs.shape.set(shape);
        let error = fs
            .walk_pages(&["/root"], ListDirOptions::new(), |_, _| Ok(decision))
            .unwrap_err();
        assert_eq!(error.index(), Some(0));
        assert_eq!(
            vfsi_core::transport_kind(error.cause()),
            Some(vfsi_core::TransportKind::InvalidReply)
        );
    }
}

#[test]
fn visitor_rejects_not_attempted_after_successful_delivery() {
    let fs = PortableFs::default();
    fs.shape.set(27);
    for count in [1, 32, 33] {
        let error = fs
            .walk_pages(&vec!["/root"; count], ListDirOptions::new(), |_, _| {
                Ok(std::ops::ControlFlow::Continue(()))
            })
            .unwrap_err();
        assert_eq!(error.index(), Some(0));
        assert_eq!(
            vfsi_core::transport_kind(error.cause()),
            Some(vfsi_core::TransportKind::InvalidReply)
        );
    }
}

#[test]
fn visitor_suppresses_repeated_failed_root_but_keeps_healthy_pages() {
    let fs = PortableFs::default();
    fs.shape.set(29);
    let mut seen = Vec::new();
    let error = fs
        .walk_pages(&["/healthy", "/bad"], ListDirOptions::new(), |index, _| {
            seen.push(index);
            if index == 1 {
                return Err(std::io::Error::other("callback failed"));
            }
            Ok(std::ops::ControlFlow::Continue(()))
        })
        .unwrap_err();
    assert_eq!(seen, [1, 0, 0]);
    assert_eq!(
        vfsi_core::transport_kind(error.cause()),
        Some(vfsi_core::TransportKind::InvalidReply)
    );
}

#[test]
fn visitor_does_not_redeliver_after_stop() {
    let fs = PortableFs::default();
    fs.shape.set(25);
    let mut calls = 0;
    let error = fs
        .walk_entries(&["/first", "/second"], ListDirOptions::new(), |_, _| {
            calls += 1;
            Ok(std::ops::ControlFlow::Break(()))
        })
        .unwrap_err();
    assert_eq!(calls, 1);
    assert_eq!(
        vfsi_core::transport_kind(error.cause()),
        Some(vfsi_core::TransportKind::InvalidReply)
    );
}

#[test]
fn fallback_pages_require_a_listing_even_for_an_empty_directory() {
    let fs = PortableFs::default();
    fs.shape.set(15);
    let mut outcomes = fs
        .vlist_pages_each(
            &["/missing-page", "/empty//"],
            vec![None, None],
            ListDirOptions::new().with_page_size(std::num::NonZeroUsize::new(1).unwrap()),
        )
        .unwrap()
        .into_iter();
    let error = outcomes.next().unwrap().unwrap_err();
    assert_eq!(error.state(), vfsi_core::FailureState::Unknown);
    assert_eq!(
        vfsi_core::transport_kind(error.cause()),
        Some(vfsi_core::TransportKind::InvalidReply)
    );
    let page = outcomes.next().unwrap().unwrap();
    assert_eq!(
        page.listing.path.as_os_str(),
        Path::new("/empty//").as_os_str()
    );
    assert!(page.listing.entries.is_empty());
    assert_eq!(fs.listings.get(), 1, "the missing page is not replayed");
}

#[test]
fn fallback_pages_keep_known_roots_when_completion_slots_are_missing() {
    let fs = tree_fs();
    fs.shape.set(7);
    let mut outcomes = fs
        .vlist_pages_each(
            &["/tree", "/empty"],
            vec![None, None],
            ListDirOptions::new().with_page_size(std::num::NonZeroUsize::new(1).unwrap()),
        )
        .unwrap()
        .into_iter();
    let page = outcomes.next().unwrap().unwrap();
    assert_eq!(page.listing.entries.len(), 6);
    let error = outcomes.next().unwrap().unwrap_err();
    assert_eq!(error.state(), vfsi_core::FailureState::Unknown);
    let _: &std::io::Error = error.cause();
    assert_eq!(fs.listings.get(), 1, "missing completion is not replayed");
}

#[test]
fn stream_checks_offsets_chunk_limits_and_stop_before_reporting_success() {
    use std::ops::ControlFlow;
    let fs = PortableFs::default();
    for shape in (32..=37).chain(70..=73) {
        fs.shape.set(shape);
        let options = StreamOptions::new().with_chunk_size(std::num::NonZeroUsize::MIN);
        let mut bytes = Vec::new();
        let mut calls = 0;
        let result = fs.stream_with("/a", options, |chunk| {
            calls += 1;
            bytes.extend_from_slice(chunk.data);
            Ok(if matches!(shape, 35 | 36) {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            })
        });
        assert_eq!(bytes, b"a");
        assert_eq!(calls, 1);
        assert_eq!(
            vfsi_core::transport_kind(&result.unwrap_err()),
            Some(vfsi_core::TransportKind::InvalidReply)
        );
    }
}

#[test]
fn scalar_stream_rejects_ignored_callback_errors_without_replay() {
    let fs = PortableFs::default();
    for shape in [30, 31] {
        fs.shape.set(shape);
        let mut calls = 0;
        let error = fs
            .stream("/file", |_| {
                calls += 1;
                Err(std::io::Error::other("consumer failed"))
            })
            .unwrap_err();
        assert_eq!(calls, 1);
        assert_eq!(
            vfsi_core::transport_kind(&error),
            Some(vfsi_core::TransportKind::InvalidReply)
        );
    }
}

#[test]
fn stream_files_checks_indices_and_stops_delivery_without_masking_sibling_errors() {
    let fs = PortableFs::default();
    fs.shape.set(13);
    fs.stream_index_shift.set(99);
    let error = fs
        .vstream_with(&["/a"], StreamOptions::new(), |_, _| {
            panic!("foreign stream input")
        })
        .unwrap_err();
    assert_eq!(error.index(), None);
    assert_eq!(
        vfsi_core::transport_kind(error.cause()),
        Some(vfsi_core::TransportKind::InvalidReply)
    );

    fs.stream_index_shift.set(0);
    let mut seen = Vec::new();
    let error = fs
        .vstream_with(
            &["/a", "/missing", "/b"],
            StreamOptions::new(),
            |index, _| {
                seen.push(index);
                Ok(std::ops::ControlFlow::Break(()))
            },
        )
        .unwrap_err();
    assert_eq!(seen, [0]);
    assert_eq!(error.index(), Some(1));
    assert_eq!(error.cause().kind(), std::io::ErrorKind::NotFound);
}

#[test]
fn strict_stream_collection_dispatches_once_and_does_not_invent_a_prefix() {
    let fs = PortableFs::default();
    fs.shape.set(13);
    let mut seen = Vec::new();
    let error = fs
        .vstream(&["/a", "/missing", "/b"], |index, chunk| {
            assert_eq!(chunk.data, b"payload");
            seen.push(index);
            Ok(std::ops::ControlFlow::Continue(()))
        })
        .unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert_eq!(error.cause().kind(), std::io::ErrorKind::NotFound);
    assert_eq!(
        seen,
        [0, 2],
        "strict collection does not suppress a healthy suffix"
    );
    assert_eq!(
        fs.streams.get(),
        1,
        "never replay callbacks to collect a prefix"
    );
}

#[test]
fn scalar_stream_preserves_nested_callback_error_after_rich_normalization() {
    let fs = PortableFs::default();
    fs.shape.set(13);
    let expected = vfsi_core::internal::errors::with_context(
        vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Other,
            "nested callback operation",
        ),
        "nested",
        "/nested",
    );
    let message = expected.to_string();
    let source = expected.get_ref().unwrap() as *const (dyn std::error::Error + Send + Sync);
    let mut expected = Some(expected);
    let actual = fs
        .stream_with("/a", StreamOptions::new(), |_| {
            Err(expected.take().expect("callback error must not replay"))
        })
        .unwrap_err();
    assert_eq!(actual.to_string(), message);
    assert_eq!(
        vfsi_core::transport_kind(&actual),
        Some(vfsi_core::TransportKind::Other)
    );
    assert_eq!(
        vfsi_core::internal::errors::operation(&actual),
        Some("nested")
    );
    assert_eq!(
        vfsi_core::internal::errors::path(&actual),
        Some(Path::new("/nested"))
    );
    assert!(std::ptr::eq(actual.get_ref().unwrap(), source));
    assert_eq!(fs.streams.get(), 1);
}

#[test]
fn scalar_stream_rejects_foreign_callback_indices_before_delivery() {
    for index in [0, 1, 99] {
        let fs = PortableFs::default();
        fs.shape.set(13);
        fs.stream_index_shift.set(index);
        let mut delivered = Vec::new();
        let result = fs.stream_with("/a", StreamOptions::new(), |chunk| {
            assert_eq!(chunk.offset, 0);
            delivered.extend_from_slice(chunk.data);
            Ok(std::ops::ControlFlow::Continue(()))
        });
        if index == 0 {
            assert_eq!(result.unwrap(), StreamCompletion::Complete);
            assert_eq!(delivered, b"payload");
        } else {
            let error = result.unwrap_err();
            assert_eq!(
                vfsi_core::transport_kind(&(error)),
                Some(vfsi_core::TransportKind::InvalidReply)
            );
            assert!(
                delivered.is_empty(),
                "never deliver a different input's bytes"
            );
        }
        assert_eq!(fs.streams.get(), 1, "never replay a malformed stream");
    }
}

#[test]
fn native_operand_preserves_vfsi_slash_base_and_path_spelling() {
    use vfsi_core::{FileOperand, VfPathBase};

    for (text, expected) in [
        ("/file//./entry", VfPathBase::Abs),
        ("file//./entry", VfPathBase::Cwd),
    ] {
        let native_path = std::path::Path::new(text);
        let operand = FileOperand::from_os_path(native_path);
        assert_eq!(operand, FileOperand::from_path(text));
        match operand {
            FileOperand::Path { base, path } => {
                assert_eq!(base, expected);
                assert_eq!(path.as_os_str(), native_path.as_os_str());
            }
            _ => panic!("path operand must retain its spelling"),
        }
    }
}

#[test]
fn visitor_projects_each_root_once_for_dispatch_and_validation() {
    struct Root(Cell<usize>);
    impl AsRef<Path> for Root {
        fn as_ref(&self) -> &Path {
            let calls = self.0.get();
            self.0.set(calls + 1);
            Path::new(if calls == 0 { "/empty" } else { "/other" })
        }
    }
    let roots = [Root(Cell::new(0))];
    let fs = PortableFs::default();
    let result = fs
        .walk_pages(&roots, ListDirOptions::new(), |index, page| {
            assert_eq!(index, 0);
            assert_eq!(page.path, Path::new("/empty"));
            Ok(std::ops::ControlFlow::Continue(()))
        })
        .unwrap();
    assert_eq!(result, [TraversalCompletion::Complete]);
    assert_eq!(roots[0].0.get(), 1);
    roots[0].0.set(0);
    assert_eq!(fs.vlist(&roots).unwrap()[0].path, Path::new("/empty"));
    assert_eq!(roots[0].0.get(), 1);
}

#[test]
fn collected_directory_requires_a_root_page_even_when_empty() {
    let fs = PortableFs::default();
    fs.shape.set(15);
    let error = fs.vlist(&["/missing-page", "/empty"]).unwrap_err();
    assert_eq!(error.index(), Some(0));
}

#[test]
fn recursive_walk_requires_fields_only_on_visible_entries() {
    let fs = tree_fs();
    let options = vfsi_core::api::WalkOptions::new(
        ListDirOptions::tree().with_required_fields(Attributes::SIZE),
    )
    .with_sort_by_name(true);
    let visitor = |_: &WalkEvent| panic!("no entry has the required metadata");
    assert_eq!(
        fs.walk("/empty", options, visitor).unwrap(),
        TraversalCompletion::Complete
    );
    assert_eq!(
        fs.walk("/empty", options.with_enter_leave(true), visitor)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::Unsupported
    );
}

#[test]
fn required_fields_reject_only_incomplete_results_without_retrying() {
    let fs = tree_fs();
    let options = ListDirOptions::new()
        .with_required_fields(Attributes::SIZE)
        .with_fields(Attributes::MODE);
    assert!(options.fields().contains(Attributes::SIZE));
    let results = fs
        .vlist_each(&["/empty", "/tree", "/empty"], options)
        .unwrap();
    assert!(results[0].is_ok() && results[2].is_ok());
    assert_eq!(
        results[1].as_ref().unwrap_err().cause().kind(),
        std::io::ErrorKind::Unsupported
    );
    assert_eq!(fs.listings.get(), 1);
    assert_eq!(
        fs.vlist_with(&["/empty", "/tree"], options)
            .unwrap_err()
            .index(),
        Some(1)
    );
    assert_eq!(fs.listings.get(), 2);
    assert!(
        fs.vlist_with(&["/empty"], ListDirOptions::tree()).unwrap()[0]
            .entries
            .is_empty()
    );
    assert_eq!(
        fs.vlist_with(&["/tree"], options.with_required_fields(Attributes::MODE))
            .unwrap()[0]
            .entries
            .len(),
        6
    );
    assert_eq!(fs.metadata.get(), 0);
    let query = AttrsOptions::nofollow(Attributes::MODE).with_required_fields(Attributes::SIZE);
    assert!(query.fields().contains(Attributes::SIZE));
    assert_eq!(
        fs.vattrs_with(&["/tree"], query).unwrap_err().index(),
        Some(0)
    );
    assert_eq!(fs.metadata.get(), 1);
    assert!(fs.list_with_cursors("/tree", None, options).is_err());
}

#[test]
fn retained_paths_respect_limits_and_preserve_policy() {
    let limits = ResourceLimits::default();
    let options = ListDirOptions::tree()
        .with_max_entries(10)
        .with_allow_symlink_components(false)
        .with_required_fields(Attributes::SIZE)
        .remaining_after(limits, 3, usize::MAX);
    assert_eq!(options.max_entries(), Some(7));
    assert_eq!(options.max_path_bytes(), Some(0));
    assert!(options.recursive() && !options.allow_symlink_components());
    assert_eq!(options.required_fields(), Attributes::SIZE);
    let unlimited = ListDirOptions::unlimited().remaining_after(limits, 1, 1);
    assert_eq!(unlimited.max_entries(), Some(usize::MAX));
    assert_eq!(unlimited.max_path_bytes(), Some(usize::MAX));
}

#[test]
fn replacement_cleans_only_confirmed_temporary_files_and_never_replays() {
    for shape in 60..=64 {
        let fs = PortableFs::default();
        fs.shape.set(shape);
        let options = ReplaceOptions::new().with_sync(SyncMode::Data);
        let error = fs
            .vreplace_with(&[("/dir/a", b"aa"), ("/dir/b", b"bb")], options)
            .unwrap_err();
        let paths = fs.replacement_paths.borrow();
        assert_ne!(paths[0], paths[1]);
        assert_eq!(fs.writes.get(), usize::from(shape != 60));
        let removals = fs.removals.borrow();
        match shape {
            60 => {
                assert_eq!(error.index(), Some(1));
                assert_eq!(error.cause().kind(), ErrorKind::AlreadyExists);
                assert_eq!(fs.closed.get(), 1);
                assert_eq!(removals[0].0, paths[..1]);
            }
            61..=63 => {
                assert_eq!(fs.closed.get(), 2);
                assert_eq!(removals[0].0, *paths);
            }
            64 => {
                assert_eq!(error.index(), Some(1));
                assert_eq!(error.cause().kind(), ErrorKind::TimedOut);
                assert!(removals.is_empty());
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn create_dir_all_uses_one_request_when_parent_exists() {
    let fs = PortableFs::default();
    fs.create_dir_all("/existing/parent/new").unwrap();
    assert_eq!(fs.mkdirs.get(), 1);
    assert_eq!(fs.metadata.get(), 0);
}

#[test]
fn exclusive_create_shortcuts_send_only_write_and_create_new() {
    let fs = PortableFs::default();
    fs.expected_open_flags
        .set(Some(OpenFlags::WRITE | OpenFlags::CREATE_NEW));
    OpenedFile::close(fs.create("one").unwrap()).unwrap();
    fs.vclose(fs.vcreate(&["two", "three"]).unwrap()).unwrap();
    assert_eq!(fs.opens.get(), 2);
    assert_eq!(fs.metadata.get(), 0);
}

#[test]
fn plural_helpers_submit_one_vector_per_call() {
    let fs = PortableFs::default();
    let paths = ["/a", "/b", "/c"];
    fs.vmkdir(&paths).unwrap();
    assert_eq!(fs.mkdirs.get(), 1);
    let files = fs.vcreate(&paths).unwrap();
    assert_eq!(files.len(), paths.len());
    assert_eq!(fs.opens.get(), 1);
    fs.vclose(files).unwrap();
    fs.vclose(fs.vopen(&paths).unwrap()).unwrap();
    assert_eq!(fs.opens.get(), 2);
    fs.vremove(&paths).unwrap();
    let removals = fs.removals.borrow();
    assert_eq!(removals.len(), 1);
    assert_eq!(removals[0].0, paths.map(PathBuf::from));
    assert_eq!(removals[0].1, RemoveMode::Entry);
    assert_eq!(fs.metadata.get(), 0);
}

fn mixed_units() -> Vec<vfsi_core::OpResult<()>> {
    vec![
        Ok(()),
        Err(OpError::failed(ErrorKind::PermissionDenied.into(), None)),
    ]
}

#[test]
fn aggregate_names_select_the_failed_input_while_each_keeps_siblings() {
    let fs = PortableFs {
        fail_second: true,
        ..Default::default()
    };
    let links = [("/a", "/x"), ("/b", "/y")];
    let files = [&TestFile, &TestFile];
    for outcomes in [
        fs.vsymlink_each(&links),
        fs.vfsync_each(&files, SyncMode::All),
        fs.vclose_each(&mut [TestFile, TestFile]),
    ] {
        let outcomes = outcomes.unwrap();
        assert!(outcomes[0].is_ok());
        assert_eq!(
            outcomes[1].as_ref().unwrap_err().cause().kind(),
            ErrorKind::PermissionDenied
        );
    }
    for result in [
        fs.vsymlink(&links),
        fs.vfsync(&files, SyncMode::All),
        fs.vclose([TestFile, TestFile]),
    ] {
        assert_eq!(result.unwrap_err().index(), Some(1));
    }
}

#[test]
fn malformed_open_replies_close_all_handles_before_reporting_unknown() {
    let fs = PortableFs::default();
    fs.shape.set(59);
    assert_eq!(
        fs.vopen_each(&["a"]).unwrap()[0]
            .as_ref()
            .unwrap_err()
            .state(),
        vfsi_core::FailureState::Unknown
    );
    assert_eq!(fs.closed.get(), 2);
    assert_eq!(
        fs.vwrite_each(&[("a", "x")]).unwrap()[0]
            .as_ref()
            .unwrap_err()
            .state(),
        vfsi_core::FailureState::Unknown
    );
    assert_eq!(fs.closed.get(), 4);
    // Two handles for three inputs cannot safely be mapped to any paths.
    let rows = fs
        .vwrite_each(&[("a", "x"), ("b", "y"), ("c", "z")])
        .unwrap();
    assert_eq!(rows.len(), 3);
    for row in rows {
        assert_eq!(row.unwrap_err().state(), vfsi_core::FailureState::Unknown);
    }
    assert_eq!(fs.closed.get(), 6);
}

#[test]
fn each_with_applies_shared_options_in_one_batch() {
    let fs = PortableFs::default();
    let paths = ["a", "b"];
    let options = ReadOptions::default().with_max_total_bytes(std::num::NonZeroUsize::MIN);
    let results = fs.vread_each_with(&paths, options).unwrap();
    assert!(results[0].is_ok());
    assert!(results[1].is_err());
    let options = OpenOptions::new().with_write(true).with_create_new(true);
    fs.expected_open_flags.set(Some(options.flags()));
    let files = fs.vopen_each_with(&paths, options).unwrap();
    assert_eq!(files.len(), 2);
    for file in files {
        OpenedFile::close(file.unwrap()).unwrap();
    }
    assert_eq!((fs.reads.get(), fs.opens.get()), (1, 1));
}

#[test]
fn exclusive_create_partial_failure_transfers_or_closes_successes() {
    let fs = PortableFs {
        fail_second: true,
        ..Default::default()
    };
    let paths = ["a", "b"];
    let options = OpenOptions::new().with_write(true).with_create_new(true);
    fs.expected_open_flags.set(Some(options.flags()));
    let mut results = fs.vopen_each_with(&paths, options).unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(
        results.pop().unwrap().unwrap_err().cause().kind(),
        ErrorKind::PermissionDenied
    );
    assert_eq!(fs.closed.get(), 0);
    OpenedFile::close(results.pop().unwrap().unwrap()).unwrap();
    assert_eq!(fs.vcreate(&paths).unwrap_err().index(), Some(1));
    assert_eq!(fs.closed.get(), 1);
    assert_eq!(fs.opens.get(), 2);
}

#[test]
fn reopen_closes_untransferred_files_and_checks_reply_counts() {
    let fs = PortableFs::default();
    let handles = [FsObjHandle::from_backend(()), FsObjHandle::from_backend(())];
    fs.handle_replies.replace(Some(vec![
        Ok(TestFile),
        Err(vfsi_core::OpError::not_attempted(
            ErrorKind::PermissionDenied.into(),
        )),
    ]));
    assert_eq!(fs.vopen_handles(&handles).unwrap_err().index(), Some(1));
    assert_eq!(fs.closed.get(), 1);

    fs.handle_replies
        .replace(Some(vec![Ok(TestFile), Ok(TestFile)]));
    let results = fs.vopen_handles_each(&handles[..1]).unwrap();
    assert_eq!(results.len(), 1);
    assert!(results[0].is_err());
    assert_eq!(fs.closed.get(), 3);

    fs.handle_replies.replace(Some(vec![Ok(TestFile)]));
    let results = fs.vopen_handles_each(&handles).unwrap();
    assert_eq!(results.len(), 2);
    assert!(
        results
            .iter()
            .all(|r| r.as_ref().unwrap_err().state() == vfsi_core::FailureState::Unknown)
    );
    assert_eq!(fs.closed.get(), 4);
}

#[test]
fn open_each_transfers_successes_while_aggregate_open_cleans_them_up() {
    let fs = PortableFs {
        fail_second: true,
        ..Default::default()
    };
    let paths = ["a", "b"];
    let mut results = fs.vopen_each(&paths).unwrap();
    assert_eq!(fs.closed.get(), 0);
    assert!(results.pop().unwrap().is_err());
    OpenedFile::close(results.pop().unwrap().unwrap()).unwrap();
    assert_eq!(fs.vopen(&paths).unwrap_err().index(), Some(1));
    assert_eq!(fs.closed.get(), 1);
}

#[test]
fn path_and_descriptor_reads_dispatch_once_and_respect_shared_limits() {
    let fs = PortableFs::default();
    let paths = ["a", "b"];
    let ops = || paths.iter().map(ReadOp::whole);
    let normal = ReadOptions::default();
    assert_eq!(fs.vread(&paths).unwrap(), [vec![0], vec![1]]);
    assert_eq!(fs.vread_each(&paths).unwrap()[1].as_ref().unwrap(), &[1]);
    assert_eq!(
        fs.vread_ops(ops(), normal).unwrap()[0].data(),
        Some(&[0][..])
    );
    assert_eq!(
        fs.vread_ops_each(ops(), normal).unwrap()[1]
            .as_ref()
            .unwrap()
            .data(),
        Some(&[1][..])
    );
    assert_eq!(fs.reads.get(), 4);
    let limited = normal.with_max_total_bytes(std::num::NonZeroUsize::MIN);
    let reads = fs.vread_each_with(&paths, limited).unwrap();
    assert!(reads[0].is_ok());
    assert!(reads[1].is_err());
    assert_eq!(fs.vread_with(&paths, limited).unwrap_err().index(), Some(1));
}

#[test]
fn whole_write_each_retains_progress_and_closes_after_failures() {
    let fs = PortableFs::default();
    let entries = [("file", b"abc")];
    for shape in [21, 22, 25, 26] {
        fs.shape.set(shape);
        let failure = fs
            .vwrite_each(&entries)
            .unwrap()
            .pop()
            .unwrap()
            .unwrap_err();
        assert_ne!(failure.state(), vfsi_core::FailureState::NotAttempted);
        if shape == 22 {
            assert_eq!(
                failure.progress(),
                Some(&IoProgress::Write { bytes_written: 2 })
            );
        }
    }
    assert_eq!(fs.closed.get(), 4);
    assert_eq!(fs.writes.get(), 4);
    assert!(fs.vwrite_each(&[entries[0], entries[0]]).is_err());
    assert_eq!(fs.opens.get(), 4);
}

#[test]
fn uncertain_close_preserves_partial_write_cause_and_progress() {
    let fs = PortableFs::default();
    fs.shape.set(66);
    let failure = fs
        .vwrite_each(&[("file", b"abc")])
        .unwrap()
        .pop()
        .unwrap()
        .unwrap_err();
    assert_eq!(failure.state(), vfsi_core::FailureState::Unknown);
    assert_eq!(failure.cause().kind(), ErrorKind::Interrupted);
    assert_eq!(
        failure.progress(),
        Some(&IoProgress::Write { bytes_written: 2 })
    );
}

#[test]
fn whole_write_each_reports_completed_bytes_when_close_fails() {
    let fs = PortableFs::default();
    fs.shape.set(58);
    let failure = fs
        .vwrite_each(&[("a", "abc")])
        .unwrap()
        .pop()
        .unwrap()
        .unwrap_err();
    assert_eq!(
        failure.progress(),
        Some(&IoProgress::Write { bytes_written: 3 })
    );
    assert_eq!(failure.state(), vfsi_core::FailureState::Failed);
    assert_eq!(fs.closed.get(), 1);
}

#[test]
fn whole_file_reads_reject_inconsistent_failure_progress() {
    let fs = PortableFs::default();
    for shape in [23, 24] {
        fs.shape.set(shape);
        fs.reads.set(0);
        let error = fs
            .vread_each(&["file"])
            .unwrap()
            .pop()
            .unwrap()
            .unwrap_err();
        assert_eq!(error.state(), vfsi_core::FailureState::Unknown);
        assert!(error.progress().is_none());
    }
}

#[test]
fn whole_file_writes_reject_inconsistent_failure_progress() {
    let fs = PortableFs::default();
    for shape in [22, 57] {
        fs.shape.set(shape);
        let error = fs
            .vwrite_each(&[("file", "x")])
            .unwrap()
            .pop()
            .unwrap()
            .unwrap_err();
        assert_eq!(error.state(), vfsi_core::FailureState::Unknown);
        assert!(error.progress().is_none());
    }
    assert_eq!(fs.closed.get(), 2);
}

#[test]
fn build_tree_mode_unknown_metadata_never_opens_files() {
    let fs = PortableFs::default();
    fs.shape.set(90);
    let opts = TreeOptions::new().with_mode(TreeBuildMode::MergeReplace);
    let entries = [TreeEntry::file("a", b""), TreeEntry::file("b", b"")];
    let results = fs.build_tree_each_with("out", entries, opts).unwrap();
    assert_eq!(results.len(), 2);
    assert!(
        results
            .iter()
            .all(|r| r.as_ref().unwrap_err().state() == FailureState::NotAttempted)
    );
    assert_eq!(fs.metadata.get(), 1);
    assert!(
        fs.tree_builder("out")
            .with_options(opts)
            .add_writer("a", |_| Ok(()))
            .build()
            .is_err()
    );
    assert_eq!(fs.opens.get(), 0);
}

#[test]
fn build_tree_mode_limits_before_root_setup() {
    let fs = PortableFs::default();
    fs.publishing.set(true);
    assert_eq!(TreeOptions::new().mode(), TreeBuildMode::MergeStrict);
    let options = TreeOptions::new()
        .with_mode(TreeBuildMode::Replace)
        .with_max_bytes(1);
    assert!(
        fs.build_tree_each_with("out", [TreeEntry::file("x", b"xx")], options)
            .is_err()
    );
    assert_eq!(fs.mkdirs.get(), 0);
    let options = TreeOptions::new().with_mode(TreeBuildMode::Atomic);
    fs.build_tree_with("out", [], options).unwrap();
    assert_eq!(fs.mkdirs.get(), 1);
}

#[test]
fn build_tree_batches_and_preserves_slots() {
    let fs = PortableFs::default();
    fs.publishing.set(true);
    fs.shape.set(25);
    let results = fs
        .build_tree_each(
            "out",
            [
                TreeEntry::file("a/b", b"x"),
                TreeEntry::dir("empty"),
                TreeEntry::dir("a"),
                TreeEntry::file("c", b"y"),
                TreeEntry::file("c", b"z"),
                TreeEntry::dir("c/sub"),
            ],
        )
        .unwrap();
    assert!(results[..4].iter().all(Result::is_ok));
    for r in &results[4..] {
        assert_eq!(r.as_ref().unwrap_err().state(), FailureState::NotAttempted);
    }
    assert_eq!(
        (
            fs.mkdirs.get(),
            fs.opens.get(),
            fs.writes.get(),
            fs.closed.get()
        ),
        (2, 1, 1, 2)
    );
}

#[test]
fn build_tree_rejects_bad_names_before_io() {
    let fs = PortableFs::default();
    for name in [
        "",
        "../escape",
        "/absolute",
        "a/../x",
        "a//x",
        "a/./b",
        "C:foo",
        "a\0b",
        r"..\escape",
    ] {
        let err = fs
            .build_tree_with(
                "out",
                [TreeEntry::dir(name)],
                TreeOptions::new().with_portable_names(true),
            )
            .unwrap_err();
        assert_eq!(err.index(), Some(0), "{name}");
    }
    fs.build_tree("out", []).unwrap();
    assert_eq!(fs.mkdirs.get(), 0);
}

#[test]
fn build_tree_stream_close_and_limits() {
    let fs = PortableFs::default();
    fs.publishing.set(true);
    let plan = || {
        fs.tree_builder("out")
            .with_options(TreeOptions::new().with_max_depth(1).with_max_bytes(1))
    };
    assert!(plan().add_directory("a/b").build().is_err());
    assert!(plan().add_file("a", b"xx").build().is_err());
    assert!(
        plan()
            .add_writer("a", |f| f.write_all(b"xx"))
            .build()
            .is_err()
    );
    assert_eq!(fs.closed.get(), 1);
    assert!(
        plan()
            .add_writer("dropped", |_| Err(IoError::other("abort")))
            .build()
            .is_err()
    );
    fs.shape.set(58);
    assert!(plan().add_writer("fail-close", |_| Ok(())).build().is_err());
    assert_eq!(fs.closed.get(), 3);
}

#[test]
fn build_tree_preserves_parent_diagnostics_and_uncertainty() {
    let fs = PortableFs::default();
    fs.tree.set(true);
    for make in [OpError::not_attempted as fn(IoError) -> OpError, |e| {
        OpError::unknown(e, None)
    }] {
        fs.mkdir_error
            .replace(Some(make(ErrorKind::AlreadyExists.into())));
        assert!(
            fs.tree_builder("out")
                .add_stream("a", std::io::empty())
                .build()
                .is_err()
        );
    }
    assert_eq!(fs.metadata.get(), 0);
    fs.mkdir_error.replace(Some(OpError::unknown(
        IoError::new(ErrorKind::AlreadyExists, "uncertain parent"),
        None,
    )));
    let results = fs
        .build_tree_each("/", [TreeEntry::dir("a"), TreeEntry::file("a/b/c", b"x")])
        .unwrap();
    assert_eq!(
        results[0].as_ref().unwrap_err().state(),
        FailureState::Unknown
    );
    let child = results[1].as_ref().unwrap_err();
    assert_eq!(child.state(), FailureState::NotAttempted);
    assert_eq!(child.cause().to_string(), "uncertain parent");
    assert_eq!(fs.opens.get(), 0);
}

#[test]
fn build_tree_stream_handles_short_writes_and_interruptions() {
    let fs = PortableFs::default();
    fs.publishing.set(true);
    fs.tree_builder("out")
        .with_options(TreeOptions::new().with_max_bytes(3))
        .add_writer("ok", |f| {
            fs.shape.set(65);
            f.write_all(b"abc")
        })
        .build()
        .unwrap();
    assert_eq!(fs.writes.get(), 4);
    fs.shape.set(22);
    let err = fs
        .tree_builder("out")
        .add_writer("partial", |f| f.write_all(b"abc"))
        .build()
        .unwrap_err()
        .into_cause();
    assert_ne!(err.kind(), ErrorKind::Interrupted);
    assert!(err.to_string().contains("interrupted"), "{err}");
    assert_eq!(fs.writes.get(), 5);
}

#[test]
fn stream_failure_stops_later_producers() {
    let fs = PortableFs::default();
    fs.publishing.set(true);
    let plan = fs
        .tree_builder("out")
        .with_options(TreeOptions::new().with_max_entries(1))
        .add_stream("a", std::io::empty())
        .add_writer("b", |_| panic!("over limit"));
    assert_eq!(plan.status().unwrap_err().index(), Some(1));
    assert_eq!(
        plan.add_writer("c", |_| panic!("already failed"))
            .build()
            .unwrap_err()
            .index(),
        Some(1)
    );
}

#[test]
fn build_tree_keeps_slots_across_batch_boundaries() {
    let fs = PortableFs::default();
    fs.publishing.set(true);
    fs.shape.set(25);
    let mut entries = (0..129)
        .map(|i| TreeEntry::file(format!("d{i}/f"), b"x"))
        .collect::<Vec<_>>();
    entries.insert(128, TreeEntry::dir("d0/f"));
    let results = fs.build_tree_each("out", entries).unwrap();
    assert_eq!(results.len(), 130);
    assert!(results[128].is_err());
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 129);
    assert_eq!(fs.publications.get(), 2);
    assert_eq!(
        (
            fs.mkdirs.get(),
            fs.opens.get(),
            fs.writes.get(),
            fs.closed.get()
        ),
        (3, 2, 2, 129)
    );
}

#[test]
fn tree_metadata_rejection_follows_confirmed_creation() {
    let fs = PortableFs::default();
    fs.shape.set(25);
    fs.reject_attrs.set(true);
    let attrs = SetAttrs::new().permissions(Permissions::from_mode(0o600));
    let entries = [
        TreeEntry::file("data", b"x").with_attrs(attrs),
        TreeEntry::reader("stream", &b"x"[..]).with_attrs(attrs),
    ];
    let rows = fs
        .build_tree_each_with(
            "out",
            entries,
            TreeOptions::new().with_mode(TreeBuildMode::Fresh),
        )
        .unwrap();
    assert_eq!(fs.closed.get(), 2);
    for row in rows {
        let error = row.unwrap_err();
        assert_eq!(error.state(), FailureState::Failed);
        assert_eq!(error.cause().kind(), ErrorKind::PermissionDenied);
    }
}

#[test]
fn tree_reader_preserves_failure_and_prefix_on_unknown_close() {
    let fs = PortableFs::default();
    fs.shape.set(66);
    let entries = [TreeEntry::reader("stream", &b"abc"[..])];
    let rows = fs
        .build_tree_each_with(
            "out",
            entries,
            TreeOptions::new().with_mode(TreeBuildMode::Fresh),
        )
        .unwrap();
    let error = rows[0].as_ref().unwrap_err();
    assert_eq!(error.state(), FailureState::Unknown);
    assert_eq!(error.cause().kind(), ErrorKind::Interrupted);
    assert_eq!(
        error.progress(),
        Some(&IoProgress::Write { bytes_written: 2 })
    );
}

#[test]
fn build_tree_reader_limits_errors_and_progress() {
    let fs = PortableFs::default();
    fs.publishing.set(true);
    use std::io::{self, Read};
    struct Broken;
    impl Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("broken input"))
        }
    }
    fs.shape.set(25);
    let entries = [
        TreeEntry::reader("partial", (&b"x"[..]).chain(Broken)),
        TreeEntry::reader("large", io::repeat(1)),
        TreeEntry::reader("exact", &b"y"[..]),
        TreeEntry::reader("empty", io::empty()),
    ];
    let results = fs
        .build_tree_each_with("out", entries, TreeOptions::new().with_max_bytes(2))
        .unwrap();
    let err = results[0].as_ref().unwrap_err();
    assert_eq!(err.cause().to_string(), "broken input");
    assert_eq!(
        err.progress(),
        Some(&IoProgress::Write { bytes_written: 1 })
    );
    assert_eq!(
        results[1].as_ref().unwrap_err().cause().kind(),
        ErrorKind::InvalidInput
    );
    assert!(results[2..].iter().all(Result::is_ok));
    assert_eq!(fs.closed.get(), 4);
    assert_eq!(fs.writes.get(), 2);
}

#[test]
fn build_tree_consumes_bounded_iterator_before_setup() {
    let fs = PortableFs::default();
    let mut count = 0;
    let iter = std::iter::from_fn(|| {
        count += 1;
        Some(TreeEntry::reader(format!("f{count}"), std::io::empty()))
    });
    assert!(
        fs.build_tree_with("out", iter, TreeOptions::new().with_max_entries(2))
            .is_err()
    );
    assert_eq!(count, 3);
    assert_eq!(fs.mkdirs.get(), 0);
}

#[test]
fn build_tree_atomic_cleanup_requires_definitive_ownership() {
    for (shape, cleanup) in [(51, 0), (52, 1)] {
        let fs = PortableFs::default();
        fs.publishing.set(true);
        fs.shape.set(shape);
        let err = fs
            .build_tree_with(
                "out",
                [TreeEntry::dir("d")],
                TreeOptions::new().with_mode(TreeBuildMode::Atomic),
            )
            .unwrap_err();
        assert_eq!(
            err.into_cause().kind(),
            if shape == 51 {
                ErrorKind::TimedOut
            } else {
                ErrorKind::Unsupported
            }
        );
        assert_eq!(fs.publications.get(), 1);
        assert_eq!(fs.removals.borrow().len(), cleanup);
        assert!(
            fs.tree_builder("out")
                .add_writer("a", |_| Ok(()))
                .build()
                .is_err()
        );
        assert_eq!(fs.removals.borrow().len(), 2 * cleanup);
    }
}

#[test]
fn build_tree_atomic_close_failure_never_publishes() {
    let fs = PortableFs::default();
    fs.publishing.set(true);
    fs.shape.set(58);
    for mode in [TreeBuildMode::MergeStrict, TreeBuildMode::Atomic] {
        let entry = TreeEntry::file("file", b"abc");
        assert!(
            fs.build_tree_with("out", [entry], TreeOptions::new().with_mode(mode))
                .is_err()
        );
    }
    assert_eq!(fs.publications.get(), 0);
    assert_eq!(fs.removals.borrow().len(), 2);
}

#[test]
fn build_tree_link_publication_batches_cleanup_and_preserves_uncertainty() {
    for mode in [TreeBuildMode::MergeStrict, TreeBuildMode::MergeSkip] {
        let fs = PortableFs {
            hardlinks: true,
            ..Default::default()
        };
        fs.publishing.set(true);
        let outcomes = fs
            .build_tree_each_with(
                "out",
                ["a", "lost", "unsupported", "b"].map(|name| TreeEntry::file(name, b"abc")),
                TreeOptions::new().with_mode(mode),
            )
            .unwrap();
        assert!(outcomes[0].is_ok() && outcomes[3].is_ok());
        let lost = outcomes[1].as_ref().unwrap_err();
        assert_eq!(lost.state(), FailureState::Unknown);
        assert_ne!(lost.cause().kind(), ErrorKind::Interrupted);
        assert!(
            lost.cause()
                .to_string()
                .contains("publication outcome unknown")
        );
        assert_eq!(
            outcomes[2].as_ref().unwrap_err().cause().kind(),
            ErrorKind::Unsupported
        );
        assert_eq!(fs.publications.get(), 0, "must not retry with rename");
        let batches = fs.link_batches.borrow();
        assert_eq!(batches.len(), 1);
        let staged = &batches[0];
        let cleanup = fs.removals.borrow();
        assert_eq!(cleanup.len(), 2);
        assert_eq!(cleanup[0].0, [staged[0].clone(), staged[3].clone()]);
        assert_eq!(cleanup[1].0, [staged[2].clone()]);
    }
}

#[test]
fn build_tree_link_cleanup_failure_does_not_undo_publication() {
    let fs = PortableFs {
        hardlinks: true,
        ..Default::default()
    };
    fs.publishing.set(true);
    fs.shape.set(6);
    fs.tree_builder("out")
        .add_file("data", b"abc")
        .build()
        .unwrap();
    assert_eq!(fs.link_batches.borrow().len(), 1);
    assert_eq!(fs.removals.borrow().len(), 1);
    assert_eq!(fs.publications.get(), 0);
}

#[test]
fn build_tree_uncertain_publication_is_not_retried_or_unlinked() {
    let fs = PortableFs::default();
    fs.publishing.set(true);
    fs.shape.set(53);
    let err = fs
        .tree_builder("out")
        .add_writer("a", |_| Ok(()))
        .add_writer("b", |_| panic!("no retry"))
        .build()
        .unwrap_err()
        .into_cause();
    assert_ne!(err.kind(), ErrorKind::Interrupted);
    assert!(err.to_string().contains("publication outcome unknown"));
    assert!(
        fs.tree_builder("out")
            .add_stream("a", std::io::empty())
            .build()
            .is_err()
    );
    assert_eq!(fs.publications.get(), 2);
    assert!(fs.removals.borrow().is_empty());
}

#[test]
fn build_tree_retries_definite_close_and_rename_failures() {
    for shape in [52, 58] {
        let fs = PortableFs::default();
        fs.publishing.set(true);
        fs.shape.set(shape);
        let plan = || {
            fs.tree_builder("out").with_options(
                TreeOptions::new()
                    .with_max_entries(1)
                    .with_max_path_bytes(1),
            )
        };
        assert!(plan().add_writer("a", |_| Ok(())).build().is_err());
        assert_eq!(fs.removals.borrow().len(), 1);
        fs.shape.set(0);
        plan().add_writer("a", |_| Ok(())).build().unwrap();
        assert_eq!(fs.closed.get(), 2);
        assert_eq!(fs.removals.borrow().len(), 1);
    }
}

#[test]
fn build_tree_unwind_during_rename_does_not_delete_a_reused_name() {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    let fs = PortableFs::default();
    fs.publishing.set(true);
    fs.shape.set(54);
    let err = catch_unwind(AssertUnwindSafe(|| {
        fs.build_tree_with(
            "out",
            [],
            TreeOptions::new().with_mode(TreeBuildMode::Atomic),
        )
    }));
    assert!(err.is_err());
    assert_eq!(fs.publications.get(), 1);
    assert!(fs.removals.borrow().is_empty());
}

#[test]
fn build_tree_reader_unwind_blocks_atomic_finish() {
    struct Broken;
    impl std::io::Read for Broken {
        fn read(&mut self, _: &mut [u8]) -> IoResult<usize> {
            panic!("reader unwound")
        }
    }
    let fs = PortableFs::default();
    fs.publishing.set(true);
    let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        fs.tree_builder("out")
            .with_mode(TreeBuildMode::Atomic)
            .add_stream("broken", Broken)
            .build()
    }));
    assert!(err.is_err());
    assert_eq!(fs.publications.get(), 0);
    assert_eq!(fs.removals.borrow().len(), 1);
    assert_eq!(fs.closed.get(), 1);
}

#[test]
fn build_tree_overwrite_uses_private_exclusive_staging() {
    let fs = PortableFs::default();
    fs.publishing.set(true);
    fs.shape.set(55);
    let opts = TreeOptions::new().with_mode(TreeBuildMode::MergeReplace);
    fs.build_tree_with(
        "out",
        [
            TreeEntry::file("a", b"abc"),
            TreeEntry::reader("b", &b"def"[..]),
        ],
        opts,
    )
    .unwrap();
    fs.tree_builder("out")
        .with_options(opts)
        .add_writer("c", |f| f.write_all(b"ghi"))
        .build()
        .unwrap();
    assert_eq!(fs.publications.get(), 3);
    assert!(fs.removals.borrow().is_empty());
}

#[test]
fn build_tree_replace_exchange_owns_only_the_staging_name() {
    let opts = TreeOptions::new().with_mode(TreeBuildMode::Replace);
    for (exists, shape, cleanup) in [
        (true, 0, 1),
        (true, 51, 0),
        (true, 52, 1),
        (false, 0, 0),
        (false, 52, 1),
    ] {
        let fs = PortableFs {
            exchange: true,
            existing_root: exists,
            ..Default::default()
        };
        fs.publishing.set(true);
        fs.shape.set(shape);
        let writer = fs
            .tree_builder("out")
            .with_options(opts)
            .add_directory("child");
        assert!(fs.removals.borrow().is_empty());
        assert_eq!(fs.publications.get(), 0);
        let result = writer.build().map_err(vfsi_core::IndexedError::into_cause);
        assert_eq!(result.is_ok(), shape == 0);
        if shape == 52 {
            assert_eq!(result.unwrap_err().kind(), ErrorKind::Unsupported);
        }
        assert_eq!(fs.publications.get(), 1);
        let removals = fs.removals.borrow();
        assert_eq!(removals.len(), cleanup);
        for (paths, mode, _) in removals.iter() {
            assert_eq!(*mode, RemoveMode::Tree);
            assert_eq!(paths.len(), 1);
            assert!(paths[0].to_string_lossy().starts_with(".vnfs-"));
        }
    }
}

#[test]
fn build_tree_replace_exchange_cancels_batch_and_writer_on_failure() {
    let fs = PortableFs {
        exchange: true,
        existing_root: true,
        ..Default::default()
    };
    fs.publishing.set(true);
    let opts = TreeOptions::new()
        .with_mode(TreeBuildMode::Replace)
        .with_max_bytes(0);
    let results = fs
        .build_tree_each_with(
            "out",
            [TreeEntry::dir("ok"), TreeEntry::reader("bad", &b"x"[..])],
            opts,
        )
        .unwrap();
    assert!(results.iter().all(Result::is_err));
    assert!(
        fs.tree_builder("out")
            .with_options(opts)
            .add_stream("bad", &b"x"[..])
            .build()
            .is_err()
    );
    assert!(
        fs.tree_builder("out")
            .with_options(opts)
            .add_stream("file", std::io::empty())
            .add_reader("x", &b"x"[..])
            .build()
            .is_err()
    );
    assert_eq!(fs.publications.get(), 0);
    assert_eq!(fs.removals.borrow().len(), 3);
    fs.build_tree_with("out", [], opts).unwrap();
    assert_eq!(fs.publications.get(), 1);
}

#[test]
fn short_publication_cannot_authorize_temporary_cleanup() {
    let fs = PortableFs {
        hardlinks: true,
        short_link: true,
        ..Default::default()
    };
    fs.publishing.set(true);
    let outcomes = fs
        .build_tree_each_with(
            "out",
            ["a", "b"].map(|name| TreeEntry::file(name, b"abc")),
            TreeOptions::new(),
        )
        .unwrap();
    assert_eq!(outcomes.len(), 2);
    for outcome in outcomes {
        let error = outcome.unwrap_err();
        assert_eq!(error.state(), FailureState::Unknown);
        assert!(error.to_string().contains("publication outcome unknown"));
    }
    assert!(fs.removals.borrow().is_empty());
}

#[test]
fn rejected_copy_after_reservation_is_a_failed_entry() {
    for reject_close in [false, true] {
        let fs = PortableFs {
            reject_copy: !reject_close,
            ..Default::default()
        };
        fs.publishing.set(true);
        if reject_close {
            fs.shape.set(58);
        }
        let outcomes = fs
            .build_tree_each_with(
                "out",
                [TreeEntry::copy("dst", "src")],
                TreeOptions::new().with_mode(TreeBuildMode::Fresh),
            )
            .unwrap();
        assert_eq!(fs.closed.get(), 1);
        assert_eq!(
            outcomes[0].as_ref().unwrap_err().state(),
            FailureState::Failed
        );
    }
}

#[test]
fn short_staged_symlink_reply_cannot_authorize_rename() {
    let fs = PortableFs {
        short_link: true,
        ..Default::default()
    };
    fs.publishing.set(true);
    let outcomes = fs
        .build_tree_each_with(
            "out",
            ["a", "b"].map(|name| TreeEntry::symlink(name, "target")),
            TreeOptions::new().with_mode(TreeBuildMode::MergeReplace),
        )
        .unwrap();
    assert_eq!(outcomes.len(), 2);
    assert!(
        outcomes
            .iter()
            .all(|r| r.as_ref().unwrap_err().state() == FailureState::Unknown)
    );
    assert_eq!(fs.publications.get(), 0);
    assert!(fs.removals.borrow().is_empty());
}

#[test]
fn replacement_rejects_directory_spellings_before_staging_any_sibling() {
    for suffix in [
        "/",
        "/.",
        #[cfg(windows)]
        "\\",
        #[cfg(windows)]
        "\\.",
    ] {
        let fs = PortableFs::default();
        let invalid = format!("dir/b{suffix}");
        let error = fs
            .vreplace(&[("dir/a", b"aa"), (&invalid, b"bb")])
            .unwrap_err();
        assert_eq!(error.index(), Some(1));
        assert_eq!(error.cause().kind(), ErrorKind::InvalidInput);
        assert_eq!(fs.opens.get(), 0);
    }
}

#[test]
fn prefetch_read_rejection_preserves_skipped_metadata() {
    let fs = PortableFs::default();
    fs.shape.set(6);
    let src = fs.vattrs_nofollow(&["src"]).unwrap().pop().unwrap();
    let entries = [tree_symlink(), DirEntry::new("src".into(), src)];
    let files = fs.vprefetch_entries(&entries, Default::default()).unwrap();
    assert!(files[0].as_ref().unwrap().attrs.is_symlink());
    assert_eq!(
        files[1].as_ref().unwrap_err().state(),
        vfsi_core::FailureState::NotAttempted
    );
    assert_eq!(fs.reads.get(), 1);
}
