#![cfg(all(feature = "posix", unix))]

use std::{cell::RefCell, ops::ControlFlow, path::Path};
use vfsi_sync::test_support::test_native_code;
use vnfs::{directory::*, error::*, files::*, helpers::*, posix::*};

#[derive(Default)]
struct Calls {
    opens: Vec<usize>,
    reads: Vec<usize>,
    writes: Vec<usize>,
    copies: Vec<usize>,
}
struct Counted {
    fs: Posix,
    calls: RefCell<Calls>,
}
impl Vfsi for Counted {
    type File = <Posix as Vfsi>::File;
    type Dir = <Posix as Vfsi>::Dir;
    fn capabilities(&self) -> IoResult<Capabilities> {
        self.fs.capabilities()
    }
    fn limits(&self) -> ResourceLimits {
        self.fs.limits()
    }
    fn vfilesystem_stats_each(
        &self,
        p: &[impl AsTarget<Self::File>],
    ) -> vfsi_core::EachResult<FilesystemStats> {
        self.fs.vfilesystem_stats_each(p)
    }
    fn vattrs_each(
        &self,
        p: &[impl AsTarget<Self::File>],
        o: AttrsOptions,
    ) -> vfsi_core::EachResult<Attrs> {
        self.fs.vattrs_each(p, o)
    }
    fn vset_attrs_ops_each(
        &self,
        p: &[SetAttrsOp<impl AsTarget<Self::File>>],
    ) -> vfsi_core::EachResult<()> {
        self.fs.vset_attrs_ops_each(p)
    }
    fn vfsync_each(&self, p: &[&Self::File], o: SyncMode) -> vnfs::EachResult<()> {
        self.fs.vfsync_each(p, o)
    }
    fn vsymlink_each(
        &self,
        p: &[(impl AsRef<Path>, impl AsRef<Path>)],
    ) -> vfsi_core::EachResult<()> {
        self.fs.vsymlink_each(p)
    }
    fn vread_link_each(&self, p: &[impl AsRef<Path>]) -> vfsi_core::EachResult<std::path::PathBuf> {
        self.fs.vread_link_each(p)
    }
    fn vhard_link_each(
        &self,
        p: &[(impl AsRef<Path>, impl AsRef<Path>)],
    ) -> vfsi_core::EachResult<()> {
        self.fs.vhard_link_each(p)
    }
    fn vopen_ops_each(&self, p: &[OpenOp]) -> vnfs::EachResult<Self::File> {
        self.calls.borrow_mut().opens.push(p.len());
        self.fs.vopen_ops_each(p)
    }
    fn vread_ops_each<'a>(
        &self,
        p: impl IntoIterator<Item = ReadOp<'a, Self::File>>,
        o: ReadOptions,
    ) -> vnfs::EachResult<ReadOutput> {
        let p: Vec<_> = p.into_iter().collect();
        self.calls.borrow_mut().reads.push(p.len());
        self.fs.vread_ops_each(p, o)
    }
    fn vwrite_ops_each<'a>(
        &self,
        ops: impl AsRef<[WriteOp<'a, Self::File>]>,
        o: WriteOptions,
    ) -> vnfs::EachResult<WriteOutput> {
        let ops = ops.as_ref();
        self.calls.borrow_mut().writes.push(ops.len());
        self.fs.vwrite_ops_each(ops, o)
    }
    fn vclose_each(&self, p: &mut [Self::File]) -> vnfs::EachResult<()> {
        self.fs.vclose_each(p)
    }
    fn vmkdir_ops_each(&self, p: &[CreateDirOp<impl AsRef<Path>>]) -> vfsi_core::EachResult<()> {
        self.fs.vmkdir_ops_each(p)
    }
    fn vcopy_each(
        &self,
        p: &[(impl AsRef<Path>, impl AsRef<Path>)],
        o: CopyOptions,
    ) -> vfsi_core::EachResult<()> {
        self.calls.borrow_mut().copies.push(p.len());
        self.fs.vcopy_each(p, o)
    }
    fn vremove_each(
        &self,
        p: &[impl AsRef<Path>],
        o: impl Into<RemoveOptions>,
    ) -> vfsi_core::EachResult<()> {
        self.fs.vremove_each(p, o)
    }
    fn vrename_each(
        &self,
        p: &[(impl AsRef<Path>, impl AsRef<Path>)],
        o: RenameMode,
    ) -> vfsi_core::EachResult<()> {
        self.fs.vrename_each(p, o)
    }
    fn vwalk_pages_each<C: Into<vfsi_core::api::ListDirControl>>(
        &self,
        p: &[impl AsRef<Path>],
        o: ListDirOptions,
        c: impl FnMut(usize, DirectoryListing) -> IoResult<C>,
    ) -> vfsi_core::EachResult<TraversalCompletion> {
        self.fs.vwalk_pages_each(p, o, c)
    }
    fn vstream_each(
        &self,
        p: &[impl AsRef<Path>],
        o: StreamOptions,
        c: impl FnMut(usize, StreamChunk<'_>) -> IoResult<ControlFlow<()>>,
    ) -> vfsi_core::EachResult<StreamCompletion> {
        self.fs.vstream_each(p, o, c)
    }
}
fn fixture() -> (tempfile::TempDir, Counted) {
    let root = tempfile::tempdir().unwrap();
    for dir in ["left/nested", "right/nested"] {
        std::fs::create_dir_all(root.path().join(dir)).unwrap();
    }
    for (path, data) in [
        ("left/same", b"first".as_slice()),
        ("right/same", b"second"),
        ("left/nested/item", b"left nested"),
        ("right/nested/item", b"right nested"),
    ] {
        std::fs::write(root.path().join(path), data).unwrap();
    }
    let fs = Counted {
        fs: Posix::new(root.path()).unwrap(),
        calls: RefCell::new(Calls::default()),
    };
    (root, fs)
}

#[test]
fn contents_replace_colliding_regular_roots_in_input_order() {
    for batch in [1, 64] {
        for preexisting in [false, true] {
            for preserve in [false, true] {
                let (root, fs) = fixture();
                if preexisting {
                    std::fs::create_dir(root.path().join("out")).unwrap();
                    std::fs::write(root.path().join("out/same"), b"old").unwrap();
                }
                let summary = copy_items(
                    &fs,
                    &["/left/same", "/right/same"],
                    "/out",
                    TransferOptions::new()
                        .with_layout(CopyLayout::Contents)
                        .with_existing(Existing::Replace)
                        .with_batch_size(
                            std::num::NonZeroUsize::new(batch).expect("nonzero tuning value"),
                        )
                        .with_preserve_permissions(preserve),
                )
                .unwrap();
                assert_eq!(
                    std::fs::read(root.path().join("out/same")).unwrap(),
                    b"second"
                );
                assert_eq!(summary.files_copied, 2);
                assert_eq!(
                    std::fs::read(root.path().join("left/same")).unwrap(),
                    b"first"
                );
            }
        }
    }
}

#[test]
fn contents_conflicts_error_or_skip_after_first_completed_root() {
    for batch in [1, 64] {
        for policy in [Existing::Error, Existing::Skip] {
            let (root, fs) = fixture();
            let result = copy_items(
                &fs,
                &["/left/same", "/right/same"],
                "/out",
                TransferOptions::new()
                    .with_layout(CopyLayout::Contents)
                    .with_existing(policy)
                    .with_batch_size(
                        std::num::NonZeroUsize::new(batch).expect("nonzero tuning value"),
                    ),
            );
            if policy == Existing::Error {
                assert_eq!(result.unwrap_err().index(), Some(1));
            } else {
                let summary = result.unwrap();
                assert_eq!(summary.files_copied, 1);
                assert_eq!(summary.entries_skipped, 1);
            }
            assert_eq!(
                std::fs::read(root.path().join("out/same")).unwrap(),
                b"first"
            );
        }
    }
}

#[test]
fn contents_directory_roots_complete_before_later_regular_roots() {
    for batch in [1, 64] {
        for reverse in [false, true] {
            let (root, fs) = fixture();
            let sources = if reverse {
                ["/right/same", "/left"]
            } else {
                ["/left", "/right/same"]
            };
            let summary = copy_items(
                &fs,
                &sources,
                "/out",
                TransferOptions::new()
                    .with_layout(CopyLayout::Contents)
                    .with_existing(Existing::Replace)
                    .with_batch_size(
                        std::num::NonZeroUsize::new(batch).expect("nonzero tuning value"),
                    ),
            )
            .unwrap();
            assert_eq!(
                std::fs::read(root.path().join("out/same")).unwrap(),
                if reverse {
                    b"first".as_slice()
                } else {
                    b"second"
                }
            );
            assert_eq!(
                std::fs::read(root.path().join("out/nested/item")).unwrap(),
                b"left nested"
            );
            assert_eq!(summary.files_copied, 3);
        }
    }
}

#[test]
fn contents_directory_collisions_follow_root_order_at_every_depth() {
    for batch in [1, 64] {
        let (root, fs) = fixture();
        let summary = copy_items(
            &fs,
            &["/left", "/right"],
            "/out",
            TransferOptions::new()
                .with_layout(CopyLayout::Contents)
                .with_existing(Existing::Replace)
                .with_batch_size(std::num::NonZeroUsize::new(batch).expect("nonzero tuning value")),
        )
        .unwrap();
        assert_eq!(
            std::fs::read(root.path().join("out/same")).unwrap(),
            b"second"
        );
        assert_eq!(
            std::fs::read(root.path().join("out/nested/item")).unwrap(),
            b"right nested"
        );
        assert_eq!(summary.files_copied, 4);
    }
}

#[test]
fn disjoint_regular_roots_keep_vector_io_in_both_layouts() {
    for layout in [CopyLayout::Container, CopyLayout::Contents] {
        for native in [false, true] {
            let (root, fs) = fixture();
            let summary = copy_items(
                &fs,
                &["/left/same", "/right/nested/item"],
                "/out",
                TransferOptions::new()
                    .with_layout(layout)
                    .with_existing(if native {
                        Existing::Replace
                    } else {
                        Existing::Error
                    }),
            )
            .unwrap();
            assert_eq!(summary.files_copied, 2);
            assert_eq!(
                std::fs::read(root.path().join("out/same")).unwrap(),
                b"first"
            );
            assert_eq!(
                std::fs::read(root.path().join("out/item")).unwrap(),
                b"right nested"
            );
            let calls = fs.calls.borrow();
            if native {
                assert_eq!(calls.copies, [2]);
                assert_eq!(calls.opens, [2]);
            } else {
                assert_eq!(calls.opens, [2, 2]);
                assert_eq!(calls.reads, [2]);
                assert_eq!(calls.writes, [2]);
            }
        }
    }
}

#[test]
fn contents_cohorts_share_traversal_budget() {
    let (root, fs) = fixture();
    let error = copy_items(
        &fs,
        &["/left", "/right"],
        "/out",
        TransferOptions::new()
            .with_layout(CopyLayout::Contents)
            .with_existing(Existing::Replace)
            .with_max_entries(5),
    )
    .unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert_eq!(test_native_code(error.cause()), libc::EFBIG as u32);
    assert_eq!(
        std::fs::read(root.path().join("out/same")).unwrap(),
        b"first"
    );
    assert_eq!(
        std::fs::read(root.path().join("out/nested/item")).unwrap(),
        b"left nested"
    );
}

#[test]
fn contents_cancellation_keeps_later_conflicting_root_unstarted() {
    let (root, fs) = fixture();
    let summary = copy_items_with_progress(
        &fs,
        &["/left/same", "/right/same"],
        "/out",
        TransferOptions::new()
            .with_layout(CopyLayout::Contents)
            .with_existing(Existing::Replace),
        |_| Ok(ControlFlow::Break(())),
    )
    .unwrap();
    assert!(summary.stopped);
    assert_eq!(summary.files_copied, 1);
    assert_eq!(
        std::fs::read(root.path().join("out/same")).unwrap(),
        b"first"
    );
    assert_eq!(fs.calls.borrow().opens, [1, 1]);
}

#[test]
fn contents_collision_splits_only_the_necessary_file_cohort() {
    let (root, fs) = fixture();
    let summary = copy_items(
        &fs,
        &["/left/same", "/right/nested/item", "/right/same"],
        "/out",
        TransferOptions::new()
            .with_layout(CopyLayout::Contents)
            .with_existing(Existing::Replace),
    )
    .unwrap();
    assert_eq!(summary.files_copied, 3);
    assert_eq!(
        std::fs::read(root.path().join("out/same")).unwrap(),
        b"second"
    );
    assert_eq!(
        std::fs::read(root.path().join("out/item")).unwrap(),
        b"right nested"
    );
    assert_eq!(fs.calls.borrow().copies, [2, 1]);
    assert_eq!(fs.calls.borrow().opens, [2, 1]);
}
