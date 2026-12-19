#![cfg(all(feature = "auto", target_os = "linux"))]
use vnfs::error::ErrorKind;
use vnfs::files::{FileHandle, ReadOp, ReadOptions, ResourceLimits, Vfsi, VfsiExt};
use vnfs::posix::Posix;

fn mixed<C: Vfsi>(fs: &C) {
    fs.write_files(&[
        ("/a", b"abcdef".as_slice()),
        ("/b", b"xyz"),
        ("/empty", b""),
    ])
    .unwrap();
    let file = fs.open("/a").unwrap();
    let mut buffer = [0xcc; 4];
    let results = fs
        .read_batch(
            [
                ReadOp::whole("/b"),
                ReadOp::range(&file, 2, 2),
                ReadOp::into(&file, 5, &mut buffer),
                ReadOp::whole("/empty"),
            ],
            ReadOptions::new().with_max_total_bytes(std::num::NonZeroUsize::new(9).unwrap()),
        )
        .unwrap();
    assert_eq!(results[0].data(), Some(b"xyz".as_slice()));
    assert_eq!(results[1].data(), Some(b"cd".as_slice()));
    assert_eq!(results[2].data(), None);
    assert_eq!(results[2].bytes_read(), 1);
    assert!(
        !results[2].eof(),
        "a positive local short read is not proof of EOF"
    );
    let eof = fs
        .read_batch([ReadOp::range(&file, 6, 1)], ReadOptions::new())
        .unwrap();
    assert_eq!(eof[0].bytes_read(), 0);
    assert!(eof[0].eof());
    assert_eq!(results[3].data(), Some(b"".as_slice()));
    assert_eq!(
        results.iter().map(|r| r.offset()).collect::<Vec<_>>(),
        [0, 2, 5, 0]
    );
    assert_eq!(buffer, [b'f', 0xcc, 0xcc, 0xcc]);
    buffer.fill(0); // No result retains the borrow, even while results remain live.
    assert_eq!(results[2].bytes_read(), 1);
    let mut first = [0];
    std::io::Read::read_exact(&mut fs.std_io(&file), &mut first).unwrap();
    assert_eq!(&first, b"a");
    file.close().unwrap();
}
#[test]
fn mixed_destinations_on_mounted_and_auto() {
    let temp = tempfile::tempdir().unwrap();
    mixed(&Posix::new(temp.path()).unwrap());
    mixed(&vnfs::mounted::Auto::new(temp.path()).unwrap());
}
#[test]
fn budgets_are_shared_and_preflight_buffer_lengths() {
    let temp = tempfile::tempdir().unwrap();
    let fs = Posix::new(temp.path())
        .unwrap()
        .with_limits(ResourceLimits::new().with_max_read_bytes(4));
    fs.write_files(&[("/a", b"abc"), ("/b", b"xyz")]).unwrap();
    assert_eq!(
        fs.read_batch(
            [ReadOp::whole("/a"), ReadOp::whole("/b")],
            Default::default()
        )
        .unwrap_err()
        .cause()
        .kind(),
        ErrorKind::FileTooLarge
    );
    assert_eq!(
        fs.read_batch(
            [ReadOp::whole("/a"), ReadOp::whole("/b")],
            ReadOptions::new().with_max_total_bytes(std::num::NonZeroUsize::new(6).unwrap())
        )
        .unwrap()
        .len(),
        2
    );
    let file = fs.open("/a").unwrap();
    let mut buffer = [0xaa; 3];
    let error = fs
        .read_batch(
            [
                ReadOp::into(&file, 0, &mut buffer),
                ReadOp::range(&file, 0, 2),
            ],
            Default::default(),
        )
        .unwrap_err();
    assert_eq!(error.index(), None);
    assert_eq!(error.cause().kind(), std::io::ErrorKind::FileTooLarge);
    assert_eq!(buffer, [0xaa; 3]);
    let error = fs
        .read_batch(
            [ReadOp::whole("/b"), ReadOp::into(&file, 0, &mut buffer)],
            Default::default(),
        )
        .unwrap_err();
    assert_eq!(error.index(), Some(0));
    assert_eq!(&buffer, b"abc"); // Reads are not atomic; earlier buffers may be filled.
    assert!(fs.read_batch([], ReadOptions::new()).unwrap().is_empty());
}
#[test]
fn failure_indices_and_buffer_borrows_survive_consumption() {
    let temp = tempfile::tempdir().unwrap();
    let fs = Posix::new(temp.path()).unwrap();
    fs.write("/a", b"abc").unwrap();
    let file = fs.open("/a").unwrap();
    let mut buffer = [0; 1];
    let error = fs
        .read_batch(
            [
                ReadOp::whole("/a"),
                ReadOp::into(&file, 0, &mut buffer),
                ReadOp::whole("/missing"),
            ],
            Default::default(),
        )
        .unwrap_err();
    assert_eq!(error.cause().kind(), ErrorKind::NotFound);
    assert_eq!(error.index(), Some(2));
    buffer.fill(7);
    let other = Posix::new(temp.path()).unwrap();
    let foreign = other.open("/a").unwrap();
    let error = fs
        .read_batch(
            [
                ReadOp::whole("/missing"),
                ReadOp::into(&foreign, 0, &mut buffer),
            ],
            Default::default(),
        )
        .unwrap_err();
    assert_eq!(error.index(), Some(0));
    assert_eq!(error.cause().kind(), ErrorKind::NotFound);
    assert_eq!(buffer, [7]);
}
#[test]
fn zero_length_buffers_and_owned_reads_keep_distinct_data_ownership() {
    let temp = tempfile::tempdir().unwrap();
    let fs = Posix::new(temp.path()).unwrap();
    fs.write("/a", b"abc").unwrap();
    let file = fs.open("/a").unwrap();
    let results = fs
        .read_batch(
            [ReadOp::range(&file, 0, 0), ReadOp::into(&file, 0, &mut [])],
            Default::default(),
        )
        .unwrap();
    assert_eq!(results[0].data(), Some([].as_slice()));
    assert_eq!(results[1].data(), None);
    assert_eq!(
        results.iter().map(|r| r.bytes_read()).collect::<Vec<_>>(),
        [0, 0]
    );
}

#[test]
fn path_conversions_and_iterators_construct_whole_file_operations() {
    let temp = tempfile::tempdir().unwrap();
    let fs = Posix::new(temp.path()).unwrap();
    fs.write_files(&[("/a", b"abc"), ("/b", b"xyz")]).unwrap();
    let results = fs
        .read_batch(
            ["/a".into(), std::path::Path::new("/b").into()],
            Default::default(),
        )
        .unwrap();
    assert_eq!(
        results.iter().map(|r| r.bytes_read()).collect::<Vec<_>>(),
        [3, 3]
    );
    let results = fs
        .read_batch(
            ["/a", "/b"].into_iter().map(ReadOp::whole),
            Default::default(),
        )
        .unwrap();
    assert_eq!(results[0].data(), Some(b"abc".as_slice()));
    assert_eq!(results[1].data(), Some(b"xyz".as_slice()));
}
#[test]
fn external_clients_can_inspect_sources_without_private_fields() {
    let temp = tempfile::tempdir().unwrap();
    let fs = Posix::new(temp.path()).unwrap();
    fs.write("/a", b"abc").unwrap();
    let file = fs.open("/a").unwrap();
    let whole: ReadOp<'_, vnfs::posix::PosixFile> = ReadOp::whole("/a");
    assert_eq!(whole.whole_file_path(), Some(std::path::Path::new("/a")));
    assert!(whole.range_parts().is_none());
    let range = ReadOp::range(&file, 0, 1);
    let (handle, offset, length) = range.range_parts().unwrap();
    assert!(std::ptr::eq(handle, &file));
    assert_eq!((offset, length), (0, 1));
    assert!(range.whole_file_path().is_none());
    let mut bytes = [0; 1];
    let mut into = ReadOp::into(&file, 0, &mut bytes);
    let (handle, offset, buffer) = into.buffer_parts_mut().unwrap();
    assert!(std::ptr::eq(handle, &file));
    assert_eq!((offset, buffer.len()), (0, 1));
    buffer[0] = 42;
    assert!(into.range_parts().is_none());
    assert_eq!(bytes, [42]);
}

#[test]
fn result_constructors_preserve_storage_invariants_without_retaining_borrows() {
    let owned = vnfs::files::ReadOutput::owned(17, vec![1, 2, 3], true);
    assert_eq!(owned.offset(), 17);
    assert_eq!(owned.bytes_read(), 3);
    assert!(owned.eof());
    assert!(!owned.is_buffered());
    assert_eq!(owned.data(), Some([1, 2, 3].as_slice()));
    assert_eq!(owned.into_data(), Some(vec![1, 2, 3]));
    let borrowed = vnfs::files::ReadOutput::buffered(5, 2, false);
    assert!(borrowed.is_buffered());
    assert_eq!(borrowed.bytes_read(), 2);
    assert!(!borrowed.eof());
    assert_eq!(borrowed.data(), None);
    assert_eq!(borrowed.into_data(), None);
    assert_eq!(
        vnfs::files::ReadOutput::owned(0, Vec::new(), true).bytes_read(),
        0
    );
}

#[test]
fn an_exhausted_internal_budget_never_restores_the_default() {
    let root = tempfile::tempdir().unwrap();
    let fs = Posix::new(root.path())
        .unwrap()
        .with_limits(vnfs::files::ResourceLimits::new().with_max_read_bytes(3));
    fs.write("/a", b"abc").unwrap();
    fs.write("/empty", b"").unwrap();
    fs.write("/extra", b"x").unwrap();
    let file = fs.open("/a").unwrap();
    let mut buffer = [0; 3];
    let results = fs
        .read_batch(
            [ReadOp::into(&file, 0, &mut buffer), ReadOp::whole("/empty")],
            Default::default(),
        )
        .unwrap();
    assert_eq!(&buffer, b"abc");
    assert_eq!(results[1].data(), Some(&b""[..]));
    let error = fs
        .read_batch(
            [ReadOp::into(&file, 0, &mut buffer), ReadOp::whole("/extra")],
            Default::default(),
        )
        .unwrap_err();
    assert_eq!(error.cause().kind(), vnfs::error::ErrorKind::FileTooLarge);
    assert_eq!(error.index(), Some(1));
    assert_eq!(&buffer, b"abc");
    let fs = fs.with_limits(vnfs::files::ResourceLimits::new().with_max_read_bytes(0));
    assert_eq!(fs.read_files(&["/empty"]).unwrap(), vec![Vec::<u8>::new()]);
    assert_eq!(
        fs.read_files(&["/extra"]).unwrap_err().cause().kind(),
        vnfs::error::ErrorKind::FileTooLarge
    );
    assert_eq!(fs.read_to_string("/empty").unwrap(), "");
    assert_eq!(
        fs.read_to_string("/a").unwrap_err().kind(),
        vnfs::error::ErrorKind::FileTooLarge
    );
    assert_eq!(
        fs.read_to_string_with_options("/empty", ReadOptions::default())
            .unwrap(),
        ""
    );
}

#[test]
fn text_options_inherit_or_override_budgets_and_preserve_utf8_errors() {
    let root = tempfile::tempdir().unwrap();
    let fs = vnfs::posix::Posix::new(root.path())
        .unwrap()
        .with_limits(vnfs::files::ResourceLimits::new().with_max_read_bytes(2));
    fs.write("/text", b"hello").unwrap();
    fs.write("/invalid", &[0xff]).unwrap();
    assert_eq!(
        fs.read_to_string_with_options("/text", ReadOptions::default())
            .unwrap_err()
            .kind(),
        vnfs::error::ErrorKind::FileTooLarge
    );
    let options = ReadOptions::new().with_max_total_bytes(std::num::NonZeroUsize::new(5).unwrap());
    assert_eq!(
        fs.read_to_string_with_options("/text", options).unwrap(),
        "hello"
    );
    assert_eq!(
        fs.read_to_string_with_options("/invalid", options)
            .unwrap_err()
            .kind(),
        vnfs::error::ErrorKind::InvalidData
    );
}

#[test]
fn text_batches_share_a_byte_budget_and_preserve_order() {
    let root = tempfile::tempdir().unwrap();
    let fs = Posix::new(root.path())
        .unwrap()
        .with_limits(ResourceLimits::new().with_max_read_bytes(2));
    fs.write("/text", "é".as_bytes()).unwrap();
    fs.write("/empty", b"").unwrap();
    fs.write("/other", b"x").unwrap();
    assert!(fs.read_to_strings(&[] as &[&str]).unwrap().is_empty());
    let paths = ["/text", "/empty", "/other"];
    let error = fs.read_to_strings(&paths).unwrap_err();
    assert_eq!(error.index(), Some(2));
    assert_eq!(error.cause().kind(), ErrorKind::FileTooLarge);
    let options = ReadOptions::new().with_max_total_bytes(std::num::NonZeroUsize::new(3).unwrap());
    assert_eq!(
        fs.read_to_strings_with_options(&paths, options).unwrap(),
        ["é", "", "x"]
    );
}

#[test]
fn text_batches_report_the_first_read_or_decoding_error() {
    let root = tempfile::tempdir().unwrap();
    let fs = Posix::new(root.path()).unwrap();
    fs.write("/valid", b"ok").unwrap();
    fs.write("/invalid", &[0xff]).unwrap();
    let error = fs
        .read_to_strings(&["/valid", "/invalid", "/missing"])
        .unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert_eq!(error.cause().kind(), ErrorKind::InvalidData);
    assert_eq!(
        vfsi_core::internal::errors::path(error.cause()),
        Some(std::path::Path::new("/invalid"))
    );
    let error = fs.read_to_strings(&["/missing", "/invalid"]).unwrap_err();
    assert_eq!(error.index(), Some(0));
    assert_eq!(error.cause().kind(), ErrorKind::NotFound);
}
