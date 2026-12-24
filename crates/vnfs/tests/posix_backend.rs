//! Tests for the `std::fs`-backed [`PosixBackend`]. These need no NFS server:
//! the suite runs against a temporary directory, proving the `VectorBackend` API
//! works on non-NFS filesystems too.

use vfsi_sync::backend::{HandleBackend, VectorBackend};
use vfsi_sync::test_support as common;
use vfsi_sync::test_support::borrow_writes;
use vfsi_sync::test_support::test_native_code;
use vfsi_sync::*;

use std::path::Path;
use tempfile::TempDir;
use vfsi_posix::PosixBackend;
use vfsi_sync::VfOffset;

#[test]
fn application_walk_prunes_before_io_selects_metadata_and_allows_reentry() {
    if common::supervise_with_deadline(
        "application_walk_prunes_before_io_selects_metadata_and_allows_reentry",
    ) {
        return;
    }
    let (_root, backend) = dummy();
    let client = vfsi_sync::FsClient::new(backend);
    client.create_dir_all("/blocked").unwrap();
    client.write("/blocked/hidden", b"hidden").unwrap();
    client.write("/a", b"hello").unwrap();
    let mut visited = Vec::new();
    client
        .walk(
            "/",
            vfsi_core::api::WalkOptions::new(
                vfsi_core::api::ListDirOptions::default()
                    .with_recursive(true)
                    .with_fields(vnfs::directory::Attributes::MODE),
            )
            .with_enter_leave(true)
            .with_sort_by_name(true),
            |event| {
                visited.push(event.entry.path().to_path_buf());
                assert!(event.entry.attrs().uid().is_none());
                assert!(event.entry.attrs().modified().is_none());
                client.attrs("/a").unwrap();
                if event.kind == vnfs::directory::WalkEventKind::Enter
                    && event.entry.path() == Path::new("/blocked")
                {
                    client.remove_tree("/blocked").unwrap();
                    Ok(vnfs::directory::WalkControl::SkipSubtree)
                } else {
                    Ok(vnfs::directory::WalkControl::Continue)
                }
            },
        )
        .unwrap();
    assert_eq!(
        visited,
        ["/", "/a", "/blocked", "/blocked", "/"].map(std::path::PathBuf::from)
    );
}

#[test]
fn bounded_open_file_collection_keeps_identity_across_rename_and_replacement() {
    use std::io::Read;
    let (_root, backend) = dummy();
    let client =
        vfsi_sync::FsClient::new(backend).with_limits(ResourceLimits::new().with_max_read_bytes(6));
    client.write("/original", b"opened").unwrap();
    let file = client.open("/original").unwrap();
    client.rename("/original", "/moved").unwrap();
    client.write("/original", b"replacement").unwrap();
    let mut io = client.std_io(&file);
    let mut output = Vec::new();
    assert_eq!(io.read_to_end(&mut output).unwrap(), 6);
    assert_eq!(output, b"opened");
    assert_eq!(io.read_to_end(&mut output).unwrap(), 0);
    let limited = client
        .clone()
        .with_limits(ResourceLimits::new().with_max_read_bytes(5));
    assert_eq!(
        limited
            .std_io(&file)
            .read_to_end(&mut Vec::new())
            .unwrap_err()
            .kind(),
        vnfs::error::ErrorKind::FileTooLarge
    );
    drop(io);
    file.close().unwrap();
    assert_eq!(
        std::fs::read(_root.path().join("original")).unwrap(),
        b"replacement"
    );
}

#[test]
fn native_paged_tree_honors_budget_overrides_and_allows_reentry() {
    if common::supervise_with_deadline(
        "native_paged_tree_honors_budget_overrides_and_allows_reentry",
    ) {
        return;
    }
    use vfsi_sync::FsClient;
    use vnfs::directory::{ListDirOptions, TraversalCompletion};
    use vnfs::files::ResourceLimits;
    let (_root, backend) = dummy();
    let client =
        FsClient::new(backend).with_limits(ResourceLimits::new().with_max_directory_entries(3));
    client.create_dir_all("/tree/sub").unwrap();
    client.write("/tree/a", b"a").unwrap();
    client.write("/tree/sub/b", b"b").unwrap();
    client.symlink("sub", "/tree/link").unwrap();
    let mut seen = Vec::new();
    let clone = client.clone();
    let error = client
        .walk(
            "/tree",
            vfsi_core::api::ListDirOptions::new().with_recursive(true),
            |entry| {
                clone.attrs_nofollow(entry.entry.path()).unwrap();
                seen.push(entry.entry.path().to_path_buf());
                Ok(vfsi_core::api::WalkControl::Continue)
            },
        )
        .unwrap_err();
    assert_eq!(error.kind(), vnfs::error::ErrorKind::FileTooLarge);
    assert_eq!(seen.len(), 3);
    seen.clear();
    let options = ListDirOptions::new()
        .with_recursive(true)
        .with_max_entries(10);
    assert_eq!(
        client
            .walk("/tree", options, |entry| {
                seen.push(entry.entry.path().to_path_buf());
                Ok(vfsi_core::api::WalkControl::Continue)
            })
            .unwrap(),
        TraversalCompletion::Complete
    );
    assert_eq!(seen.len(), 4);
    seen.sort();
    assert_eq!(
        seen,
        ["/tree/a", "/tree/link", "/tree/sub", "/tree/sub/b"].map(std::path::PathBuf::from)
    );
    client.remove_tree("/tree").unwrap();
}

#[cfg(feature = "test-faults")]
use std::sync::Arc;
#[cfg(feature = "test-faults")]
use vfsi_sync::internal::faults::{FaultScript, OpenFaultPoint};

/// A `PosixBackend` rooted at a fresh unique temp directory.
fn dummy() -> (TempDir, PosixBackend) {
    let root = TempDir::new().unwrap();
    let backend = vfsi_posix::backend(root.path()).unwrap();
    (root, backend)
}

#[test]
fn one_shot_file_vectors_roundtrip_and_bound_returned_bytes() {
    use vfsi_sync::FsClient;
    use vfsi_sync::ReadOptions;

    let (_root, backend) = dummy();
    let client = FsClient::new(backend);
    client
        .vwrite(&[
            ("/file-1", b"hello".as_slice()),
            ("/file-2", b"world".as_slice()),
        ])
        .unwrap();
    assert_eq!(
        client.vread(&["/file-1", "/file-2"]).unwrap(),
        vec![b"hello".to_vec(), b"world".to_vec()]
    );
    let error = client
        .vread_with(
            &["/file-1", "/file-2"],
            ReadOptions::new().with_max_total_bytes(std::num::NonZeroUsize::new(9).unwrap()),
        )
        .unwrap_err();
    assert_eq!(test_native_code(error.cause()), libc::EFBIG as u32);
    assert_eq!(
        vfsi_core::internal::errors::path(error.cause()),
        Some(Path::new("/file-2"))
    );
    // The failed bounded read leaves the client usable.
    assert_eq!(client.vread(&["/file-1"]).unwrap(), vec![b"hello".to_vec()]);
}

#[test]
fn write_files_opens_the_destinations_it_validated() {
    struct Destination(&'static str, std::cell::Cell<bool>);
    impl AsRef<Path> for Destination {
        fn as_ref(&self) -> &Path {
            Path::new(if self.1.replace(true) {
                "/other"
            } else {
                self.0
            })
        }
    }

    let (_root, backend) = dummy();
    let client = FsClient::new(backend);
    client.write("/other", b"keep").unwrap();
    client
        .vwrite(&[
            (Destination("/a", false.into()), b"A"),
            (Destination("/b", false.into()), b"B"),
        ])
        .unwrap();
    assert_eq!(client.read("/other").unwrap(), b"keep");
    assert_eq!(client.read("/a").unwrap(), b"A");
    assert_eq!(client.read("/b").unwrap(), b"B");
}

#[test]
fn one_shot_file_vectors_handle_empty_batches_and_replace_files() {
    use vfsi_sync::FsClient;

    let (_root, backend) = dummy();
    let client = FsClient::new(backend);
    client.vwrite(&[] as &[(&str, &[u8])]).unwrap();
    assert!(client.vread(&[] as &[&str]).unwrap().is_empty());
    client.vwrite(&[("/file", b"longer".as_slice())]).unwrap();
    client.vwrite(&[("/file", b"x".as_slice())]).unwrap();
    assert_eq!(client.vread(&["/file"]).unwrap(), vec![b"x".to_vec()]);

    let error = client
        .vwrite(&[
            ("/file", b"first".as_slice()),
            ("/file", b"second".as_slice()),
        ])
        .unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert_eq!(
        vfsi_core::internal::errors::path(error.cause()),
        Some(Path::new("/file"))
    );
    assert_eq!(client.vread(&["/file"]).unwrap(), vec![b"x".to_vec()]);
}

#[test]
fn application_directory_vectors_preserve_fields_and_limits() {
    use vfsi_sync::FsClient;
    use vnfs::directory::{Attributes, ListDirOptions};

    let (_root, backend) = dummy();
    let client = FsClient::new(backend);
    client.mkdir("/a").unwrap();
    client.mkdir("/b").unwrap();
    client.write("/a/one", b"1").unwrap();
    client.write("/b/two", b"22").unwrap();

    let fields = Attributes::MODE | Attributes::SIZE | Attributes::BLOCKS;
    let listed = client
        .vlist_with(&["/a", "/b"], ListDirOptions::new().with_fields(fields))
        .unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].path, Path::new("/a"));
    assert_eq!(listed[0].entries[0].path(), Path::new("/a/one"));
    assert_eq!(listed[1].entries[0].attrs().len().unwrap(), 2);
    assert!(listed[0].entries[0].attrs().mode().is_some());
    assert!(listed[0].entries[0].attrs().blocks().is_some());
    assert_eq!(listed[0].entries[0].attrs().device_id(), None);

    let error = client
        .vlist_with(
            &["/a", "/b"],
            ListDirOptions::new()
                .with_fields(fields)
                .with_max_entries(1),
        )
        .unwrap_err();
    assert_eq!(test_native_code(error.cause()), libc::EFBIG as u32);
    let repeated = client
        .vlist_with(&["/a", "/a"], ListDirOptions::new().with_fields(fields))
        .unwrap();
    assert_eq!(repeated.len(), 2);
    assert_eq!(repeated[0], repeated[1]);
    let error = client
        .vlist_with(
            &["/a", "/a"],
            ListDirOptions::new()
                .with_fields(fields)
                .with_max_entries(1),
        )
        .unwrap_err();
    assert_eq!(error.index(), Some(1));

    let tree = client
        .tree_with("/", ListDirOptions::new().with_fields(fields))
        .unwrap();
    assert!(
        tree.iter()
            .any(|directory| directory.path == Path::new("/a"))
    );
    assert!(
        tree.iter()
            .any(|directory| directory.path == Path::new("/b"))
    );
    let error = client
        .tree_with(
            "/",
            ListDirOptions::new()
                .with_max_entries(1)
                .with_fields(fields),
        )
        .unwrap_err();
    assert_eq!(test_native_code(&error), libc::EFBIG as u32);
}

#[test]
fn application_metadata_and_batch_mutations() {
    use vfsi_sync::FsClient;
    use vnfs::directory::Attributes;

    let (_root, backend) = dummy();
    let client = FsClient::new(backend);
    client.write("/source-1", b"abc").unwrap();
    client.write("/source-2", b"defg").unwrap();
    client.symlink("/source-1", "/link").unwrap();
    let metadata = client
        .attrs_with(
            "/link",
            vnfs::directory::AttrsOptions::new()
                .with_fields(Attributes::MODE | Attributes::BLOCKS)
                .with_follow_final_symlink(false),
        )
        .unwrap();
    assert!(metadata.is_symlink());
    assert!(metadata.mode().is_some());
    assert_eq!(metadata.device_id(), None);

    client
        .vcopy(&[("/source-1", "/copy-1"), ("/source-2", "/copy-2")])
        .unwrap();
    assert_eq!(client.read("/copy-1").unwrap(), b"abc");
    assert_eq!(client.read("/copy-2").unwrap(), b"defg");
    client.vcopy(&[("/link", "/followed")]).unwrap();
    assert_eq!(client.read("/followed").unwrap(), b"abc");
    assert!(!client.attrs_nofollow("/followed").unwrap().is_symlink());
    client
        .vcopy_with(
            &[("/link", "/preserved")],
            vnfs::files::CopyOptions::new().with_follow_source_symlinks(false),
        )
        .unwrap();
    assert_eq!(
        client.read_link("/preserved").unwrap(),
        Path::new("/source-1")
    );
    client
        .copy_with(
            "/link",
            "/link-copy",
            vnfs::files::CopyOptions::new().with_follow_source_symlinks(false),
        )
        .unwrap();
    assert_eq!(
        client.read_link("/link-copy").unwrap(),
        Path::new("/source-1")
    );
    assert!(client.attrs_nofollow("/link-copy").unwrap().is_symlink());
    client.vremove(&["/copy-1", "/copy-2"]).unwrap();
    assert!(client.read("/copy-1").is_err());
}

#[test]
fn application_directory_cohorts_preserve_global_error_index() {
    use vfsi_sync::FsClient;
    use vnfs::directory::Attributes;

    let (_root, backend) = dummy();
    let client = FsClient::new(backend);
    let mut paths = Vec::new();
    for index in 0..32 {
        let path = format!("/d{index}");
        client.mkdir(&path).unwrap();
        paths.push(path);
    }
    paths.push(paths[0].clone());
    let listings = client
        .vlist_with(&paths, ListDirOptions::new().with_fields(Attributes::MODE))
        .unwrap();
    assert_eq!(listings[0], listings[32]);
    paths.push("/missing".to_string());
    let error = client
        .vlist_with(&paths, ListDirOptions::new().with_fields(Attributes::MODE))
        .unwrap_err();
    assert_eq!(error.index(), Some(33));
}

#[test]
fn dummy_full_suite() {
    let (_root, mut fs) = dummy();
    common::run_suite(&mut fs, "/");
}

#[test]
fn dummy_getcwd() {
    let (_root, mut fs) = dummy();
    assert_eq!(fs.getcwd(), Path::new("/"));
    fs.ensure_dir_impl(Path::new("/a/b"), 0o755).unwrap();
    fs.chdir(Path::new("/a/b")).unwrap();
    assert_eq!(fs.getcwd(), Path::new("/a/b"));
}

#[test]
fn stream_files_inherits_client_limits_and_accepts_a_per_call_override() {
    use std::num::NonZeroUsize;
    use std::ops::ControlFlow;
    use vnfs::files::{ResourceLimits, StreamCompletion, StreamOptions};

    let (_root, backend) = dummy();
    let client = FsClient::new(backend)
        .with_limits(ResourceLimits::new().with_stream_chunk_size(NonZeroUsize::new(3).unwrap()));
    client.write("/a", b"abcdefg").unwrap();
    client.write("/empty", b"").unwrap();
    client.write("/b", b"xyz").unwrap();
    let paths = ["/a", "/empty", "/b"];
    let mut contents = [Vec::new(), Vec::new(), Vec::new()];
    let mut ends = [None; 3];
    let completions = client
        .vstream(&paths, |index, chunk| {
            assert_eq!(chunk.offset as usize, contents[index].len());
            assert_eq!(ends[index], None, "no delivery after EOF");
            assert!(chunk.data.len() <= 3);
            if chunk.eof {
                ends[index] = Some(chunk.offset + chunk.data.len() as u64);
            }
            contents[index].extend_from_slice(chunk.data);
            Ok(ControlFlow::Continue(()))
        })
        .unwrap();
    assert_eq!(completions, [StreamCompletion::Complete; 3]);
    assert_eq!(ends, [Some(7), Some(0), Some(3)]);
    assert_eq!(contents, [b"abcdefg".to_vec(), vec![], b"xyz".to_vec()]);

    let options = StreamOptions::new().with_chunk_size(NonZeroUsize::new(5).unwrap());
    let mut calls = 0;
    let stopped = client
        .vstream_with(&paths, options, |index, chunk| {
            calls += 1;
            assert!(!chunk.eof);
            assert_eq!((index, chunk.offset, chunk.data), (0, 0, &b"abcde"[..]));
            Ok(ControlFlow::Break(()))
        })
        .unwrap();
    assert_eq!(calls, 1);
    assert_eq!(stopped[0], StreamCompletion::Stopped { next_offset: 5 });
    assert_eq!(stopped[2], StreamCompletion::Stopped { next_offset: 0 });

    let mut first = 0;
    client
        .stream("/a", |chunk| {
            first = chunk.data.len();
            Ok(ControlFlow::Break(()))
        })
        .unwrap();
    assert_eq!(first, 3);
}

#[test]
fn single_file_stream_is_bounded_ordered_and_cancellable() {
    use vfsi_sync::FsClient;

    use vnfs::files::StreamOptions;

    let (_root, backend) = dummy();
    let client = FsClient::new(backend);
    let payload: Vec<u8> = (0..(2 * 1024 * 1024 + 37))
        .map(|index| (index % 251) as u8)
        .collect();
    client.write("/stream", &payload).unwrap();

    let mut actual = Vec::new();
    let mut next_offset = 0u64;
    client
        .stream_with(
            "/stream",
            StreamOptions::new().with_chunk_size(std::num::NonZeroUsize::new(64 * 1024).unwrap()),
            |chunk| {
                assert_eq!(chunk.offset, next_offset);
                assert!(chunk.eof || !chunk.data.is_empty());
                assert!(chunk.data.len() <= 64 * 1024);
                next_offset += chunk.data.len() as u64;
                actual.extend_from_slice(chunk.data);
                Ok(std::ops::ControlFlow::Continue(()))
            },
        )
        .unwrap();
    assert_eq!(actual, payload);

    let mut default_bytes = 0usize;
    client
        .stream("/stream", |chunk| {
            assert_eq!(chunk.offset, default_bytes as u64);
            assert!(chunk.data.len() <= vfsi_sync::DEFAULT_READ_STREAM_CHUNK_BYTES);
            default_bytes += chunk.data.len();
            Ok(std::ops::ControlFlow::Continue(()))
        })
        .unwrap();
    assert_eq!(default_bytes, payload.len());

    let mut seen = 0usize;
    client
        .stream_with(
            "/stream",
            StreamOptions::new().with_chunk_size(std::num::NonZeroUsize::new(1234).unwrap()),
            |chunk| {
                seen += chunk.data.len();
                Ok(std::ops::ControlFlow::Break(()))
            },
        )
        .unwrap();
    assert_eq!(seen, 1234);

    let error = client
        .stream("/stream", |_| {
            Err(std::io::Error::from_raw_os_error(libc::EIO))
        })
        .unwrap_err();
    assert_eq!(test_native_code(&(error)), libc::EIO as u32);

    client.write("/empty", &[]).unwrap();
    let mut empty_callbacks = 0;
    client
        .stream("/empty", |chunk| {
            assert_eq!(
                chunk,
                vnfs::files::StreamChunk {
                    offset: 0,
                    data: &[],
                    eof: true
                }
            );
            empty_callbacks += 1;
            Ok(std::ops::ControlFlow::Continue(()))
        })
        .unwrap();
    assert_eq!(empty_callbacks, 1);

    // Breaking on EOF still cancels all later files, even at offset zero.
    let outcomes = client
        .vstream(&["/empty", "/stream"], |index, chunk| {
            assert_eq!(index, 0);
            assert!(chunk.eof);
            Ok(std::ops::ControlFlow::Break(()))
        })
        .unwrap();
    assert_eq!(
        outcomes,
        [vnfs::files::StreamCompletion::Stopped { next_offset: 0 }; 2]
    );
}

#[test]
fn read_allv_default_rejects_more_than_sixteen_mibibytes() {
    use vfsi_sync::FsClient;
    use vfsi_sync::{
        DEFAULT_READ_ALLV_MAX_TOTAL_BYTES, DEFAULT_READ_MAX_BYTES, FileOperand, VfOffset, WriteOp,
    };

    let (_root, mut fs) = dummy();
    let path = FileOperand::from_path("/too-large");
    fs.vwrite_impl(&borrow_writes(&[WriteOp::new(
        path.clone(),
        VfOffset::At(0),
        vec![0; DEFAULT_READ_ALLV_MAX_TOTAL_BYTES + 1],
    )
    .with_creation()]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();

    let error = fs
        .vread_all_impl(&[path])
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap_err();
    assert_eq!(error.index(), Some(0));
    assert_eq!(test_native_code(error.cause()), libc::EFBIG as u32);

    assert_eq!(DEFAULT_READ_MAX_BYTES, DEFAULT_READ_ALLV_MAX_TOTAL_BYTES);
    let client = FsClient::new(fs);
    let error = client.read("/too-large").unwrap_err();
    assert_eq!(test_native_code(&(error)), libc::EFBIG as u32);
    assert_eq!(
        vfsi_core::internal::errors::operation(&(error)),
        Some("read")
    );
}

#[test]
fn dummy_errors_on_missing_file() {
    use vfsi_sync::{ReadOp, VfOffset};

    let (_root, mut fs) = dummy();
    fs.ensure_dir_impl(Path::new("/data"), 0o755).unwrap();
    let res = fs
        .vread_impl(&[ReadOp::from_path("/data/missing", VfOffset::At(0), 8)])
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        });
    match res {
        Err(e) => {
            assert_eq!(e.index(), Some(0));
            assert_eq!(test_native_code(e.cause()), 2, "ENOENT");
        }
        Ok(_) => panic!("readv of missing file must fail"),
    }
}

#[test]
fn dummy_stays_under_root() {
    // Absolute paths map inside the root, never to the real filesystem root.
    let name = format!("vnfs_root_{}", std::process::id());
    let root = std::env::temp_dir().join(&name);
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir(&root).unwrap();
    let mut fs = vfsi_posix::backend(root.clone()).unwrap();

    fs.ensure_dir_impl(Path::new(&format!("/{}", name)), 0o755)
        .unwrap();
    let inside_root = root.join(&name);
    assert!(inside_root.is_dir(), "created inside the root");

    let real = std::path::Path::new("/").join(&name);
    assert!(
        !real.exists(),
        "must not create anything under the real filesystem root"
    );

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&real);
}

#[test]
fn non_utf8_filenames_roundtrip() {
    use std::os::unix::ffi::OsStringExt;
    use vfsi_sync::{ReadOp, VfOffset, WriteOp};

    let (_root, mut fs) = dummy();
    let raw = b"n\xffb";
    let path = std::path::PathBuf::from(std::ffi::OsString::from_vec(raw.to_vec()));
    fs.vwrite_impl(&borrow_writes(&[WriteOp::from_os_path(
        &path,
        VfOffset::At(0),
        b"data".to_vec(),
    )
    .with_creation()]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    let listed = fs
        .listdir_impl(Path::new("/"), vfsi_sync::AttrMask::stat(), 0, false)
        .unwrap();
    assert_eq!(listed.len(), 1);
    let got = listed[0]
        .file
        .path()
        .unwrap()
        .file_name()
        .unwrap()
        .to_os_string();
    assert_eq!(got.into_vec(), raw);
    let r = &fs
        .vread_impl(&[ReadOp::from_os_path(&path, VfOffset::At(0), 4)])
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap()[0];
    assert_eq!(r.data, b"data");
}

#[test]
fn native_path_adapters_preserve_relative_paths() {
    let (_root, mut fs) = dummy();
    fs.mkdir_raw_impl(Path::new("/x"), 0o755).unwrap();
    assert!(fs.exists_impl(Path::new("/x")).unwrap());
    assert_eq!(
        fs.stat_impl(Path::new("/x")).unwrap().ftype,
        vnfs::directory::FileType::Directory
    );
    fs.chdir(Path::new("/x")).unwrap();
    fs.symlink_raw_impl(Path::new("missing"), Path::new("dangling"))
        .unwrap();
    assert!(fs.exists_impl(Path::new("dangling")).unwrap());
    fs.unlink_impl(Path::new("dangling")).unwrap();
    vfsi_sync::backend::helpers::remove_tree(&mut fs, Path::new("/x")).unwrap();
}

#[test]
fn rm_contents_keeps_the_directory() {
    let (_root, mut fs) = dummy();
    fs.mkdir_raw_impl(Path::new("/keep"), 0o755).unwrap();
    fs.mkdir_raw_impl(Path::new("/keep/sub"), 0o755).unwrap();
    for path in ["/keep/a", "/keep/sub/b"] {
        fs.vwrite_impl(&borrow_writes(&[vfsi_sync::WriteOp::from_path(
            path,
            VfOffset::At(0),
            b"x".to_vec(),
        )
        .with_creation()]))
            .map_err(vfsi_core::IndexedError::unattributed)
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
            })
            .unwrap();
    }
    fs.remove_dir_contents_path_impl(Path::new("/keep"))
        .unwrap();
    assert!(fs.exists_impl(Path::new("/keep")).unwrap(), "root is kept");
    assert!(
        fs.listdir_impl(
            std::path::Path::new("/keep"),
            vfsi_sync::AttrMask::default(),
            0,
            false
        )
        .unwrap()
        .is_empty(),
        "contents are gone"
    );
}

#[test]
fn rm_contents_rejects_a_symlink_to_a_directory() {
    let (_root, mut fs) = dummy();
    fs.mkdir_raw_impl(Path::new("/target"), 0o755).unwrap();
    fs.vwrite_impl(&borrow_writes(&[vfsi_sync::WriteOp::from_path(
        "/target/keep",
        VfOffset::At(0),
        b"k".to_vec(),
    )
    .with_creation()]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    fs.symlink_raw_impl(Path::new("target"), Path::new("link"))
        .unwrap();

    assert!(
        fs.remove_dir_contents_path_impl(Path::new("/link"))
            .is_err()
    );
    assert!(fs.exists_impl(Path::new("/target/keep")).unwrap());
}

#[test]
fn recursive_rm_removes_a_symlink_not_its_target() {
    let (_root, mut fs) = dummy();
    fs.mkdir_raw_impl(Path::new("/target"), 0o755).unwrap();
    fs.vwrite_impl(&borrow_writes(&[vfsi_sync::WriteOp::from_path(
        "/target/keep",
        VfOffset::At(0),
        b"k".to_vec(),
    )
    .with_creation()]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    fs.symlink_raw_impl(Path::new("target"), Path::new("link"))
        .unwrap();

    {
        let remove_roots: &[&std::path::Path] = &[Path::new("/link")];
        vfsi_core::internal::collect_vec_result(
            fs.remove_paths_impl(remove_roots, true),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .unwrap();
    assert!(!fs.exists_impl(Path::new("/link")).unwrap());
    assert!(fs.exists_impl(Path::new("/target/keep")).unwrap());
}

#[test]
fn ensure_empty_dir_creates_empties_and_rejects_files() {
    let (_root, mut fs) = dummy();
    fs.ensure_empty_dir_impl(Path::new("/made")).unwrap();
    assert!(fs.exists_impl(Path::new("/made")).unwrap());
    assert!(
        fs.listdir_impl(Path::new("/made"), vfsi_sync::AttrMask::default(), 0, false)
            .unwrap()
            .is_empty()
    );

    fs.mkdir_raw_impl(Path::new("/full"), 0o755).unwrap();
    fs.vwrite_impl(&borrow_writes(&[vfsi_sync::WriteOp::from_path(
        "/full/child",
        VfOffset::At(0),
        b"x".to_vec(),
    )
    .with_creation()]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    fs.ensure_empty_dir_impl(Path::new("/full")).unwrap();
    assert!(
        fs.listdir_impl(Path::new("/full"), vfsi_sync::AttrMask::default(), 0, false)
            .unwrap()
            .is_empty()
    );

    fs.vwrite_impl(&borrow_writes(&[vfsi_sync::WriteOp::from_path(
        "/afile",
        VfOffset::At(0),
        b"f".to_vec(),
    )
    .with_creation()]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    assert!(fs.ensure_empty_dir_impl(Path::new("/afile")).is_err());
    assert!(fs.exists_impl(Path::new("/afile")).unwrap());
}

#[test]
fn open_dir_handle_empties_contents() {
    let (_root, mut fs) = dummy();
    fs.mkdir_raw_impl(Path::new("/d"), 0o755).unwrap();
    fs.mkdir_raw_impl(Path::new("/d/sub"), 0o755).unwrap();
    fs.vwrite_impl(&borrow_writes(&[vfsi_sync::WriteOp::from_path(
        "/d/a",
        VfOffset::At(0),
        b"a".to_vec(),
    )
    .with_creation()]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    fs.vwrite_impl(&borrow_writes(&[vfsi_sync::WriteOp::from_path(
        "/d/sub/b",
        VfOffset::At(0),
        b"b".to_vec(),
    )
    .with_creation()]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();

    let handle = fs.open_dir_impl(Path::new("/d")).unwrap();
    fs.remove_dir_contents_handle_impl(&handle).unwrap();
    fs.close_dir_impl(&handle).unwrap();
    assert!(fs.exists_impl(Path::new("/d")).unwrap());
    assert!(
        fs.listdir_impl(Path::new("/d"), vfsi_sync::AttrMask::default(), 0, false)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn owned_directory_handle_survives_rename_and_rejects_unsupported_options() {
    use vfsi_sync::FsClient;
    use vnfs::directory::RemoveOptions;
    use vnfs::files::VfsiExt;

    let (_root, backend) = dummy();
    let client = FsClient::new(backend);
    client.mkdir("/d").unwrap();
    client.write("/d/keep", b"x").unwrap();
    let dir = client.vopen_dirs_each(&["/d"]).unwrap().remove(0).unwrap();
    client.rename("/d", "/moved").unwrap();
    client.mkdir("/d").unwrap();
    client.write("/d/keep", b"x").unwrap();
    for _ in 0..2 {
        client.write("/moved/file", b"x").unwrap();
        client
            .vempty_open_dirs_each(&[&dir], RemoveOptions::default())
            .unwrap()
            .remove(0)
            .unwrap();
        assert!(client.list("/moved").unwrap().is_empty());
        assert_eq!(client.read("/d/keep").unwrap(), b"x");
    }

    let options = RemoveOptions::new().with_continue_on_error(true);
    assert!(VfsiExt::empty_tree_with(&client, "/d", options).is_err());
    assert!(VfsiExt::remove_tree_with(&client, "/d", options).is_err());
    assert!(
        {
            let remove_roots: &[&std::path::Path] = &[std::path::Path::new("/d/keep")];
            vfsi_core::internal::collect_vec_result(
                client.vremove_impl(remove_roots, vfsi_core::api::RemoveMode::Entry, options),
                remove_roots.len(),
            )
            .map(|_| ())
        }
        .is_err()
    );
    assert_eq!(client.read("/d/keep").unwrap(), b"x");
    VfsiExt::remove_tree_with(&client, "/d", RemoveOptions::default()).unwrap();
}

#[test]
fn generic_remover_rejects_options_it_cannot_honor() {
    let (_root, mut fs) = dummy();
    fs.mkdir_raw_impl(Path::new("/d"), 0o755).unwrap();
    fs.vwrite_impl(&borrow_writes(&[vfsi_sync::WriteOp::from_path(
        "/d/keep",
        VfOffset::At(0),
        b"x".to_vec(),
    )
    .with_creation()]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    let handle = fs.open_dir_impl(Path::new("/d")).unwrap();
    for options in [
        vfsi_sync::RemoveOptions::new().with_continue_on_error(true),
        vfsi_sync::RemoveOptions::new().with_batch_size(std::num::NonZeroUsize::new(2)),
        vfsi_sync::RemoveOptions::new().with_retries(0),
    ] {
        assert!(
            {
                let remove_roots: &[&std::path::Path] = &[Path::new("/d/keep")];
                vfsi_core::internal::collect_vec_result(
                    fs.remove_paths_with_options_impl(
                        remove_roots,
                        vfsi_core::api::RemoveMode::Entry,
                        options,
                    ),
                    remove_roots.len(),
                )
                .map(|_| ())
            }
            .is_err()
        );
        assert!(
            fs.remove_dir_contents_path_with_options_impl(Path::new("/d"), options)
                .is_err()
        );
        assert!(
            fs.remove_dir_contents_handle_with_options_impl(&handle, options)
                .is_err()
        );
    }
    assert!(
        fs.exists_impl(Path::new("/d/keep")).unwrap(),
        "rejected options must not mutate"
    );
    fs.close_dir_impl(&handle).unwrap();
}

#[test]
fn standard_io_adapter_borrows_an_owned_raii_handle() {
    use std::io::{Read, Seek, SeekFrom, Write};
    let (_root, backend) = dummy();
    let client = FsClient::new(backend);
    {
        let file = client
            .open_with(
                "/standard-io",
                vnfs::files::OpenOptions::new()
                    .with_read(true)
                    .with_write(true)
                    .with_create(true)
                    .with_truncate(true),
            )
            .unwrap();
        {
            let mut io = client.std_io(&file);
            io.write_all(b"abcdef").unwrap();
            io.seek(SeekFrom::Start(2)).unwrap();
            let mut out = [0; 3];
            io.read_exact(&mut out).unwrap();
            assert_eq!(&out, b"cde");
        }
        assert!(!file.is_closed());
        assert_eq!(client.attrs(Target::opened(&file)).unwrap().len(), Some(6));
    }
    // Dropped handles release their ownership and allow deferred close to drain.
    assert!(client.into_inner().is_ok());
}

#[test]
fn closed_handle_rejects_standard_io() {
    use std::io::{Read, Write};
    let (_root, backend) = dummy();
    let client = FsClient::new(backend);
    let mut file = client
        .open_with(
            "/try-close",
            vnfs::files::OpenOptions::new()
                .with_read(true)
                .with_write(true)
                .with_create(true),
        )
        .unwrap();
    file.try_close().unwrap();
    file.try_close().unwrap();
    assert!(file.is_closed());
    for error in [
        client.std_io(&file).read(&mut [0u8; 1]).unwrap_err(),
        client.std_io(&file).write(b"x").unwrap_err(),
    ] {
        assert_eq!(
            vfsi_core::native_status(&error),
            Some(vfsi_core::StatusCode::Errno(libc::EBADF as u32))
        );
    }
}

#[test]
fn standard_open_options_validate_access_modes() {
    let (_root, backend) = dummy();
    let client = FsClient::new(backend);
    assert_eq!(
        client
            .open_with("/invalid", vnfs::files::OpenOptions::new())
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidInput
    );
    assert_eq!(
        client
            .open_with(
                "/invalid",
                vnfs::files::OpenOptions::new()
                    .with_read(true)
                    .with_truncate(true)
            )
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidInput
    );
    assert_eq!(
        client
            .open_with("/missing", vnfs::files::OpenOptions::new().with_read(true))
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::NotFound
    );
}

#[test]
fn owned_client_supports_multiple_live_files_and_typed_requests() {
    use std::io::{Read, Seek, SeekFrom, Write};
    use vfsi_sync::FsClient;
    use vnfs::files::{OpenFlags, OpenOptions};

    let (_root, backend) = dummy();
    let client = FsClient::new(backend);
    let flags = OpenFlags::READ | OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE;
    let options = OpenOptions::from_flags(flags);
    let first = client.open_with("/first", options).unwrap();
    let second = client.open_with("/second", options).unwrap();

    client
        .vwrite_native(&[
            first.write_request_at(0, b"one"),
            second.write_request_at(0, b"two"),
        ])
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    let read_results = client
        .vread_native(&[first.read_request_at(0, 3), second.read_request_at(0, 3)])
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    assert_eq!(read_results[0].data, b"one");
    assert_eq!(read_results[1].data, b"two");
    let mut one_buffer = [0; 3];
    let mut two_buffer = [0; 3];
    let lengths = client
        .vread_into_native(&mut [
            first.read_request_at_into(0, &mut one_buffer),
            second.read_request_at_into(0, &mut two_buffer),
        ])
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    assert_eq!(
        lengths
            .iter()
            .map(|result| result.bytes_read)
            .collect::<Vec<_>>(),
        [3, 3]
    );
    assert_eq!(&one_buffer, b"one");
    assert_eq!(&two_buffer, b"two");
    let (_other_root, other_backend) = dummy();
    let other_client = FsClient::new(other_backend);
    assert_eq!(
        (other_client
            .vread_native(&[first.read_request_at(0, 1)])
            .map_err(vfsi_core::IndexedError::unattributed)
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
            })
            .unwrap_err()
            .cause())
        .kind(),
        std::io::ErrorKind::InvalidInput
    );
    let mut first_io = client.std_io(&first);
    let mut second_io = client.std_io(&second);
    first_io.flush().unwrap();
    second_io.flush().unwrap();
    first_io.seek(SeekFrom::Start(0)).unwrap();
    second_io.seek(SeekFrom::Start(0)).unwrap();
    let mut one = String::new();
    let mut two = String::new();
    first_io.read_to_string(&mut one).unwrap();
    second_io.read_to_string(&mut two).unwrap();
    assert_eq!((one.as_str(), two.as_str()), ("one", "two"));

    drop(first_io);
    drop(second_io);
    first.close().unwrap();
    second.close().unwrap();
}

#[test]
fn create_dir_all_preserves_parent_steps_and_rejects_regular_files() {
    let (_root, backend) = dummy();
    let fs = FsClient::new(backend);
    fs.create_dir_all("/a/../b/c").unwrap();
    assert!(fs.attrs("/a").unwrap().is_dir());
    fs.create_dir_all("/b/c/").unwrap();
    fs.symlink("b/c", "/alias").unwrap();
    fs.create_dir_all("/alias/one/two/three").unwrap();
    assert!(fs.attrs("/b/c/one/two/three").unwrap().is_dir());
    fs.write("/b/file", b"keep").unwrap();
    for path in ["/b/file", "/b/file/child"] {
        assert_eq!(
            fs.create_dir_all(path).unwrap_err().kind(),
            std::io::ErrorKind::NotADirectory
        );
    }
    assert_eq!(fs.read("/b/file").unwrap(), b"keep");
}

#[test]
fn native_client_covers_idiomatic_file_and_namespace_workflows() {
    use vfsi_sync::FsClient;
    use vnfs::directory::FileType as VfType;

    let (_root, backend) = dummy();
    let client = FsClient::new(backend);
    client.create_dir_all("/tree/nested").unwrap();
    client.create_dir_all("/../../root-clamped").unwrap();
    assert!(client.attrs("/root-clamped").unwrap().is_dir());
    client.remove_dir("/root-clamped").unwrap();
    client.write("/tree/nested/file", b"hello").unwrap();
    assert_eq!(client.read_to_string("/tree/nested/file").unwrap(), "hello");

    let metadata = client.attrs("/tree/nested/file").unwrap();
    assert!(metadata.is_file());
    assert_eq!(metadata.len(), Some(5));
    assert!(!metadata.permissions().unwrap().readonly());

    let entries = client.list("/tree/nested").unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].file_name().unwrap(), "file");
    assert_eq!(entries[0].file_type(), VfType::Regular);

    let file = client
        .open_with(
            "/tree/nested/file",
            vnfs::files::OpenOptions::new()
                .with_read(true)
                .with_write(true),
        )
        .unwrap();
    assert_eq!(
        client
            .vwrite_ops(
                [vnfs::files::WriteOp::at(&file, 1, b"a")],
                Default::default()
            )
            .unwrap()[0]
            .bytes_written,
        1
    );
    let mut bytes = [0; 5];
    assert_eq!(
        client
            .vread_ops(
                [vnfs::files::ReadOp::into(&file, 0, &mut bytes)],
                Default::default()
            )
            .unwrap()[0]
            .bytes_read(),
        5
    );
    assert_eq!(&bytes, b"hallo");
    assert_eq!(
        client
            .attrs(vfsi_core::Target::opened(&file))
            .unwrap()
            .len()
            .unwrap(),
        5
    );
    client
        .truncate(vfsi_core::Target::opened(&file), 4)
        .unwrap();
    client
        .chmod(
            vfsi_core::Target::opened(&file),
            vnfs::directory::Permissions::from_mode(0o600),
        )
        .unwrap();
    let metadata = client.attrs(vfsi_core::Target::opened(&file)).unwrap();
    assert_eq!(metadata.len(), Some(4));
    assert_eq!(metadata.permissions().unwrap().mode(), 0o600);
    file.close().unwrap();
    client
        .vset_attrs_ops(&[vnfs::directory::SetAttrsOp::new("/tree/nested/file")
            .permissions(vnfs::directory::Permissions::from_mode(0o400))
            .len(4)])
        .unwrap();
    let metadata = client.attrs("/tree/nested/file").unwrap();
    assert_eq!(metadata.len(), Some(4));
    assert_eq!(metadata.permissions().unwrap().mode(), 0o400);

    client
        .rename("/tree/nested/file", "/tree/nested/renamed")
        .unwrap();
    client
        .copy("/tree/nested/renamed", "/tree/nested/copied")
        .unwrap();
    assert_eq!(client.read("/tree/nested/copied").unwrap(), b"hall");
    client.symlink("renamed", "/tree/nested/symlink").unwrap();
    assert_eq!(
        client.read_link("/tree/nested/symlink").unwrap(),
        Path::new("renamed")
    );
    assert!(
        client
            .attrs_nofollow("/tree/nested/symlink")
            .unwrap()
            .is_symlink()
    );
    client
        .hard_link("/tree/nested/renamed", "/tree/nested/hardlink")
        .unwrap();
    assert_eq!(client.read("/tree/nested/hardlink").unwrap(), b"hall");
    assert_eq!(
        test_native_code(&(client.remove_dir("/tree/nested/hardlink").unwrap_err())),
        vfsi_sync::ERR_NOTDIR
    );
    assert_eq!(
        test_native_code(&(client.remove_file("/tree/nested").unwrap_err())),
        vfsi_sync::ERR_ISDIR
    );
    client.remove_tree("/tree").unwrap();
}

#[test]
fn native_vector_operations_are_composable() {
    use vfsi_sync::FsClient;

    let (_root, backend) = dummy();
    let client = FsClient::new(backend);
    let files = client
        .vopen_with(
            &["/one", "/two"],
            vnfs::files::OpenOptions::new()
                .with_read(true)
                .with_write(true)
                .with_create(true)
                .with_truncate(true)
                .with_mode(0o640),
        )
        .unwrap();

    let writes = client
        .vwrite_native(&[
            files[0].write_request_at(0, b"one"),
            files[1].write_request_at(0, b"two"),
        ])
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    assert_eq!(writes.len(), 2);

    let reads = client
        .vread_native(&[
            files[0].read_request_at(0, 3),
            files[1].read_request_at(0, 3),
        ])
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    let values = reads;
    assert_eq!(values[0].data, b"one");
    assert_eq!(values[1].data, b"two");
    client.vclose_owned(files).unwrap();

    client.write("/present", b"ok").unwrap();
    let error = client
        .vopen_with(
            &["/present", "/missing", "/later"],
            vnfs::files::OpenOptions::new().with_read(true),
        )
        .unwrap_err();
    assert_eq!(error.index(), Some(1));
}

#[cfg(feature = "test-faults")]
#[test]
fn openv_fault_before_dispatch_has_no_effects_or_handles() {
    let (_root, mut fs) = dummy();
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::BeforeDispatch { chunk: 0 },
        vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Other,
            "injected pre-dispatch failure",
        ),
    ));
    fs.set_fault_injector(script.clone());
    let error = vfsi_sync::backend::helpers::open_raw_batch(
        &mut fs,
        &[Path::new("/f0"), Path::new("/f1")],
        &[libc::O_CREAT | libc::O_EXCL | libc::O_RDWR; 2],
        &[0o644; 2],
    )
    .unwrap_err();
    assert!(vfsi_core::transport_kind(error.cause()).is_some());
    assert_eq!(error.index(), None);
    assert!(
        script.is_consumed(),
        "unused faults: {:?}",
        script.remaining()
    );
    assert_eq!(fs.test_open_handle_count(), 0);
    assert!(!fs.exists_impl(Path::new("/f0")).unwrap());
    assert!(!fs.exists_impl(Path::new("/f1")).unwrap());
}

#[cfg(feature = "test-faults")]
#[test]
fn openv_fault_injection_closes_the_successful_prefix() {
    let (_root, mut fs) = dummy();
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::BeforeRegister { index: 2 },
        vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Other,
            "injected registration failure",
        ),
    ));
    fs.set_fault_injector(script.clone());
    let error = vfsi_sync::backend::helpers::open_raw_batch(
        &mut fs,
        &[Path::new("/f0"), Path::new("/f1"), Path::new("/f2")],
        &[libc::O_CREAT | libc::O_RDWR; 3],
        &[0o644; 3],
    )
    .unwrap_err();
    assert_eq!(error.index(), Some(2));
    assert!(
        script.is_consumed(),
        "unused faults: {:?}",
        script.remaining()
    );
    assert_eq!(fs.test_open_handle_count(), 0);
}

#[cfg(feature = "test-faults")]
#[test]
fn openv_fault_after_registration_closes_the_injected_handle() {
    let (_root, mut fs) = dummy();
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::AfterRegister { index: 1 },
        vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Other,
            "injected post-registration failure",
        ),
    ));
    fs.set_fault_injector(script.clone());
    let error = vfsi_sync::backend::helpers::open_raw_batch(
        &mut fs,
        &[Path::new("/f0"), Path::new("/f1"), Path::new("/f2")],
        &[libc::O_CREAT | libc::O_RDWR; 3],
        &[0o644; 3],
    )
    .unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert!(
        script.is_consumed(),
        "unused faults: {:?}",
        script.remaining()
    );
    assert_eq!(fs.test_open_handle_count(), 0);
}

#[cfg(feature = "test-faults")]
#[test]
fn openv_cleanup_fault_does_not_mask_primary_error_or_leak_handles() {
    let (_root, mut fs) = dummy();
    fs.vwrite_impl(&borrow_writes(&[vfsi_sync::WriteOp::from_path(
        "/exists",
        VfOffset::At(0),
        b"existing".to_vec(),
    )
    .with_creation()]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::BeforeCleanup { index: 0 },
        vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Other,
            "injected cleanup failure",
        ),
    ));
    fs.set_fault_injector(script.clone());
    let error = vfsi_sync::backend::helpers::open_raw_batch(
        &mut fs,
        &[Path::new("/created"), Path::new("/exists")],
        &[libc::O_CREAT | libc::O_EXCL | libc::O_RDWR; 2],
        &[0o644; 2],
    )
    .unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert_eq!(test_native_code(error.cause()), libc::EEXIST as u32);
    assert!(
        script.is_consumed(),
        "unused faults: {:?}",
        script.remaining()
    );
    assert_eq!(fs.test_open_handle_count(), 0);
}

#[cfg(feature = "test-faults")]
#[test]
fn recursive_remove_propagates_type_lookup_failure_without_unlinking() {
    let (_root, mut fs) = dummy();
    fs.vwrite_impl(&borrow_writes(&[vfsi_sync::WriteOp::from_path(
        "/kept",
        VfOffset::At(0),
        b"data".to_vec(),
    )
    .with_creation()]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::BeforeRemoveType { index: 0 },
        vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Other,
            "injected type lookup failure",
        ),
    ));
    fs.set_fault_injector(script.clone());
    let error = {
        let remove_roots: &[&std::path::Path] = &[Path::new("/kept")];
        vfsi_core::internal::collect_vec_result(
            fs.remove_paths_impl(remove_roots, true),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .unwrap_err();
    assert!(vfsi_core::transport_kind(error.cause()).is_some());
    assert!(script.is_consumed());
    assert!(fs.exists_impl(Path::new("/kept")).unwrap());
}

#[cfg(feature = "test-faults")]
#[test]
fn create_mode_failure_is_reported_instead_of_ignored() {
    let (_root, mut fs) = dummy();
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::BeforeSetPermissions { index: 0 },
        std::io::Error::from_raw_os_error(libc::EPERM),
    ));
    fs.set_fault_injector(script.clone());
    let error = fs
        .open_raw_impl(Path::new("/created"), libc::O_CREAT | libc::O_RDWR, 0o600)
        .unwrap_err();
    assert_eq!(test_native_code(&(error)), libc::EPERM as u32);
    assert!(script.is_consumed());
    assert_eq!(fs.test_open_handle_count(), 0);
}

#[cfg(feature = "test-faults")]
#[test]
fn mkdir_mode_failure_is_reported_instead_of_ignored() {
    let (_root, mut fs) = dummy();
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::BeforeSetPermissions { index: 0 },
        std::io::Error::from_raw_os_error(libc::EPERM),
    ));
    fs.set_fault_injector(script.clone());
    let error = fs
        .mkdir_raw_impl(Path::new("/created-dir"), 0o700)
        .unwrap_err();
    assert_eq!(test_native_code(&(error)), libc::EPERM as u32);
    assert!(script.is_consumed());
}

#[test]
fn strict_collection_selects_failure_without_rollback_or_prefix_guarantee() {
    use vfsi_sync::FileOperand;

    let (_root, mut fs) = dummy();
    fs.vwrite_impl(&borrow_writes(&[
        vfsi_sync::WriteOp::from_path("/first", VfOffset::At(0), Vec::new()).with_creation(),
        vfsi_sync::WriteOp::from_path("/third", VfOffset::At(0), Vec::new()).with_creation(),
    ]))
    .map_err(vfsi_core::IndexedError::unattributed)
    .and_then(|outcomes| {
        let count = outcomes.len();
        vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
    })
    .unwrap();
    let error = {
        let remove_files = &[
            FileOperand::from_path("/first"),
            FileOperand::from_path("/missing"),
            FileOperand::from_path("/third"),
        ];
        vfsi_core::internal::collect_vec_result(fs.vremove_impl(remove_files), remove_files.len())
            .map(|_| ())
    }
    .unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert!(!fs.exists_impl(Path::new("/first")).unwrap());
    assert!(
        !fs.exists_impl(Path::new("/third")).unwrap(),
        "strict collection does not restore ordered execution"
    );
}

#[test]
fn native_scalar_contract_separates_metadata_query_from_update() {
    use vfsi_sync::api::AttrsOptions;
    use vfsi_sync::backend::HandleBackend;
    use vfsi_sync::{AttrMask, SetAttrsOp, Target};
    use vnfs::files::{OpenFlags, OpenOp};

    let (_root, mut fs) = dummy();
    let file = HandleBackend::open_impl(
        &mut fs,
        &OpenOp::new("/metadata", OpenFlags::WRITE | OpenFlags::CREATE),
    )
    .unwrap();
    HandleBackend::close_impl(&mut fs, &file).unwrap();

    let attrs = HandleBackend::metadata_impl(
        &mut fs,
        Target::Path(Path::new("/metadata")),
        AttrsOptions::new().with_fields(AttrMask::MODE | AttrMask::SIZE),
    )
    .unwrap();
    assert!(attrs.returned.contains(AttrMask::MODE | AttrMask::SIZE));

    let update = SetAttrsOp::new(Target::Path(Path::new("/metadata")))
        .permissions(vnfs::directory::Permissions::from_mode(0o640));
    HandleBackend::set_attributes_impl(&mut fs, &update).unwrap();
    assert_eq!(
        fs.stat_impl(Path::new("/metadata")).unwrap().mode & 0o777,
        0o640
    );
}

#[test]
fn allocating_directory_apis_enforce_entry_path_and_depth_limits() {
    use vfsi_sync::FsClient;
    use vfsi_sync::{AttrMask, WriteOp};
    use vnfs::directory::ListDirOptions;

    let (_root, mut fs) = dummy();
    fs.ensure_dir_impl(Path::new("/tree/sub"), 0o755).unwrap();
    fs.vwrite_impl(&borrow_writes(&[
        WriteOp::from_path("/tree/one", VfOffset::At(0), Vec::new()).with_creation(),
        WriteOp::from_path("/tree/two", VfOffset::At(0), Vec::new()).with_creation(),
    ]))
    .map_err(vfsi_core::IndexedError::unattributed)
    .and_then(|outcomes| {
        let count = outcomes.len();
        vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
    })
    .unwrap();

    let error = fs
        .walk_with_options_impl(
            Path::new("/tree"),
            AttrMask::stat(),
            ListDirOptions::new()
                .with_recursive(true)
                .with_max_entries(2),
            &mut |_, _| {},
        )
        .unwrap_err();
    assert_eq!(test_native_code(&(error)), libc::EFBIG as u32);

    let error = fs
        .walk_with_options_impl(
            Path::new("/tree"),
            AttrMask::stat(),
            ListDirOptions::new()
                .with_recursive(true)
                .with_max_depth(vfsi_core::api::DepthLimit::new(0).expect("finite depth")),
            &mut |_, _| {},
        )
        .unwrap_err();
    assert_eq!(test_native_code(&(error)), libc::EFBIG as u32);

    let client = FsClient::new(fs);
    let error = client
        .list_with("/tree", ListDirOptions::new().with_max_entries(1))
        .unwrap_err();
    assert_eq!(test_native_code(&(error)), libc::EFBIG as u32);

    let error = client
        .list_with("/tree", ListDirOptions::new().with_max_path_bytes(1))
        .unwrap_err();
    assert_eq!(test_native_code(&(error)), libc::EFBIG as u32);

    assert_eq!(client.list("/tree").unwrap().len(), 3);
}

#[test]
fn directory_visitor_callback_can_reenter_client_and_drop_a_file() {
    if common::supervise_with_deadline(
        "directory_visitor_callback_can_reenter_client_and_drop_a_file",
    ) {
        return;
    }
    use std::sync::mpsc;
    use std::time::Duration;
    use vfsi_sync::FsClient;

    let (_root, backend) = dummy();
    let client = FsClient::new(backend);
    client.mkdir("/tree").unwrap();
    // First page, one full continuation, and a final partial page.
    for index in 0..130 {
        client
            .write(format!("/tree/item-{index:04}"), b"x")
            .unwrap();
    }
    let held_file = client.open("/tree/item-0000").unwrap();
    let (sender, receiver) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let mut held_file = Some(held_file);
        let mut seen = 0;
        let result = client.walk("/tree", vfsi_core::api::ListDirOptions::new(), |entry| {
            // Both operations acquire the same backend mutex. In particular,
            // dropping an owned file must not block directory enumeration.
            assert_eq!(client.attrs(entry.entry.path())?.len(), Some(1));
            if let Some(file) = held_file.take() {
                drop(file);
            }
            seen += 1;
            Ok(vfsi_core::api::WalkControl::Continue)
        });
        sender.send((result, seen)).unwrap();
    });
    let (result, seen) = receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("directory callback deadlocked on its own client");
    result.unwrap();
    assert_eq!(seen, 130);
    worker.join().unwrap();
}

#[test]
fn optional_operation_capabilities_match_local_and_routed_dispatch() {
    let root = tempfile::tempdir().unwrap();
    let local = vnfs::posix::Posix::new(root.path()).unwrap();
    let caps = local.capabilities().unwrap();
    assert!(caps.contains(Capabilities::DIRECTORY_HANDLES));
    assert!(caps.contains(Capabilities::ANCHORED_REMOVAL));
    #[cfg(target_os = "linux")]
    assert!(caps.contains(Capabilities::RENAME_NOREPLACE | Capabilities::RENAME_EXCHANGE));
    #[cfg(all(feature = "auto", target_os = "linux"))]
    {
        let routed = vnfs::mounted::Auto::new(root.path()).unwrap();
        assert!(
            !routed
                .capabilities()
                .unwrap()
                .intersects(Capabilities::RENAME_NOREPLACE | Capabilities::RENAME_EXCHANGE)
        );
    }
}

#[test]
fn shared_pruning_contract_on_dummy() {
    if vfsi_sync::test_support::supervise_with_deadline("shared_pruning_contract_on_dummy") {
        return;
    }
    let (_root, backend) = dummy();
    let fs = FsClient::new(backend);
    common::run_pruning_suite(&fs, &fs, "/pruning", true);
}

#[test]
fn recursive_removal_rejects_the_root_before_deleting_descendants() {
    use vnfs::directory::{RemoveMode, RemoveOptions};

    let root = tempfile::tempdir().unwrap();
    let fs = vnfs::posix::Posix::new(root.path()).unwrap();
    std::fs::write(root.path().join("keep"), b"preserve").unwrap();
    std::fs::create_dir(root.path().join("valid")).unwrap();
    std::fs::write(root.path().join("valid/child"), b"remove").unwrap();

    let results = fs
        .vremove_each(
            &["/", "/omitted/..", ".", "/valid"],
            RemoveOptions::default().with_mode(RemoveMode::EntryOrTree),
        )
        .unwrap();
    assert_eq!(results.len(), 4);
    for result in &results[..3] {
        let error = result.as_ref().unwrap_err();
        assert_eq!(error.state(), vfsi_core::FailureState::NotAttempted);
        assert_eq!(
            vfsi_core::native_status(error.cause()),
            Some(vfsi_core::StatusCode::Errno(libc::EBUSY as u32))
        );
    }
    assert!(results[3].is_ok());
    assert!(!root.path().join("valid").exists());
    assert_eq!(
        std::fs::read(root.path().join("keep")).unwrap(),
        b"preserve"
    );

    fs.empty_tree("/").unwrap();
    assert!(!root.path().join("keep").exists());
    assert!(root.path().is_dir());
}

#[test]
fn replace_validates_paths_and_cleans_up_after_errors() {
    use std::os::unix::fs::PermissionsExt;
    use vnfs::files::{ReplaceOptions, VfsiExt};
    let root = TempDir::new().unwrap();
    let fs = vnfs::posix::Posix::new(root.path()).unwrap();
    fs.vreplace(&[] as &[(&str, &[u8])]).unwrap();
    let options = ReplaceOptions::new()
        .with_overwrite(false)
        .with_permissions(vnfs::directory::Permissions::from_mode(0o640));
    fs.replace_with("/file", b"old", options).unwrap();
    let file = root.path().join("file");
    let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode & !0o640, 0);
    assert_eq!(mode & 0o600, 0o600);
    assert_eq!(
        fs.replace_with("/file", b"bad", options)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::AlreadyExists
    );
    let err = fs
        .vreplace(&[("/file", b"a"), ("/file", b"b")])
        .unwrap_err();
    assert_eq!(err.index(), Some(1));
    for path in ["", "/", "/file/", "/file/.", "/file/..", "/bad\0name"] {
        assert_eq!(
            fs.replace(path, b"bad").unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
    }
    assert!(
        fs.vreplace(&[("/file", b"a"), ("/absent/b", b"b")])
            .is_err()
    );
    assert_eq!(std::fs::read(file).unwrap(), b"old");
    fs.mkdir("/dir").unwrap();
    let err = fs.vreplace(&[("/file", b"a"), ("/dir", b"b")]).unwrap_err();
    assert_eq!(err.index(), Some(1));
    assert_eq!(fs.read("/file").unwrap(), b"a");
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 2);
}

#[test]
fn concurrent_replacements_publish_only_complete_versions() {
    let root = TempDir::new().unwrap();
    let path = root.path().join("file");
    let len = 128 * 1024;
    std::fs::write(&path, vec![0; len]).unwrap();
    let start = std::sync::Barrier::new(5);
    std::thread::scope(|scope| {
        for id in 1..=4u8 {
            let start = &start;
            let root = root.path();
            scope.spawn(move || {
                let fs = vnfs::posix::Posix::new(root).unwrap();
                let bytes = vec![id; len];
                start.wait();
                for _ in 0..12 {
                    fs.replace("/file", &bytes).unwrap();
                }
            });
        }
        start.wait();
        for _ in 0..48 {
            let bytes = std::fs::read(&path).unwrap();
            assert_eq!(bytes.len(), len);
            assert!(bytes.iter().all(|&byte| byte == bytes[0]));
        }
    });
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
}
