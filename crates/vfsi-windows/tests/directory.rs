#![cfg(windows)]
use std::{fs, io, num::NonZeroUsize};
use vfsi_sync::backend::DirectorySymlinkPolicy;
use vfsi_sync::{AttrMask, backend::VectorBackend};
use vfsi_windows::{VfsiExt, WindowsBackend, WindowsIo, api::ListDirOptions, local};

mod support;
use support::TempDir;
#[test]
fn bounded_pages_and_sibling_errors() -> io::Result<()> {
    let temp = TempDir::new()?;
    let root = &temp.0;
    let empty = root.join("empty");
    fs::create_dir(&empty)?;
    let file = root.join("文.txt");
    fs::write(&file, b"abc")?;
    fs::write(root.join("zero"), b"")?;
    let client = local();
    let options = ListDirOptions::new()
        .with_page_size(NonZeroUsize::new(1).unwrap())
        .with_fields(AttrMask::MODE | AttrMask::SIZE | AttrMask::MTIME);
    let results = client.vlist_each(&[root, &root.join("missing"), &empty, root], options)?;
    assert_eq!(results.len(), 4);
    assert_eq!(
        results[1].as_ref().unwrap_err().cause().kind(),
        io::ErrorKind::NotFound
    );
    assert!(results[2].as_ref().unwrap().entries.is_empty());
    for i in [0, 3] {
        let entries = &results[i].as_ref().unwrap().entries;
        assert_eq!(entries.len(), 3);
        let entry = entries.iter().find(|e| e.path() == file).unwrap();
        assert_eq!(entry.attrs().len(), Some(3));
        assert_eq!(
            entry.attrs().modified(),
            Some(fs::metadata(&file)?.modified()?)
        );
        assert!(
            entries
                .iter()
                .any(|e| e.path() == empty && e.attrs().is_dir())
        );
        assert!(
            entries
                .iter()
                .any(|e| e.attrs().is_file() && e.attrs().is_empty() == Some(true))
        );
    }
    let err = client
        .vlist_with(&[root], options.with_max_entries(2))
        .unwrap_err();
    assert_eq!(err.cause().kind(), io::ErrorKind::FileTooLarge);
    Ok(())
}

#[test]
fn cursor_and_strict_resolution() -> io::Result<()> {
    let temp = TempDir::new()?;
    let root = &temp.0;
    for n in 0..4 {
        fs::write(root.join(n.to_string()), [0])?;
    }
    let mut backend = WindowsBackend::process(WindowsIo);
    let mut page = |dir: &std::path::Path, cursor, size, follow| {
        backend.listdir_page_impl(dir, AttrMask::SIZE, cursor, size, 0, follow)
    };
    assert_eq!(
        page(root, None, 0, DirectorySymlinkPolicy::Follow)
            .err()
            .unwrap()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        page(root, None, 1, DirectorySymlinkPolicy::NoFollow)?
            .0
            .len(),
        1
    );
    let (first, more) = page(root, None, 2, DirectorySymlinkPolicy::Follow)?;
    assert!(more.is_some());
    let (last, done) = page(root, more, 2, DirectorySymlinkPolicy::Follow)?;
    assert_eq!((first.len(), last.len()), (2, 2));
    assert!(done.is_none());
    let (_, cursor) = page(root, None, 1, DirectorySymlinkPolicy::Follow)?;
    assert_eq!(
        page(
            &root.join("other"),
            cursor,
            1,
            DirectorySymlinkPolicy::Follow
        )
        .err()
        .unwrap()
        .kind(),
        io::ErrorKind::InvalidInput
    );
    Ok(())
}

#[test]
fn listing_crosses_native_page_boundary() -> io::Result<()> {
    let temp = TempDir::new()?;
    let root = &temp.0;
    let expected: Vec<_> = (0..131)
        .map(|i| root.join(format!("entry-{i:03}")))
        .collect();
    for path in &expected {
        fs::write(path, [])?;
    }
    let listing = local().vlist(&[root]).unwrap().pop().unwrap();
    let mut paths: Vec<_> = listing
        .entries
        .into_iter()
        .map(|e| e.into_parts().0)
        .collect();
    paths.sort();
    assert_eq!(paths, expected);
    let mut backend = WindowsBackend::process(WindowsIo);
    assert_eq!(
        backend.listdir_impl(root, AttrMask::SIZE, 5, false)?.len(),
        5
    );
    let mut visited = 0;
    backend.visit_dir_impl(root, AttrMask::SIZE, 0, &mut |_| {
        visited += 1;
        false
    })?;
    assert_eq!(visited, 1);
    Ok(())
}

#[test]
fn recursive_and_renamed_directory() -> io::Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.0.join("root");
    let child = root.join("nested");
    fs::create_dir_all(&child)?;
    fs::write(child.join("leaf"), b"content")?;
    fs::write(root.join("first"), b"x")?;
    let fs = local();
    let tree = fs.tree(&root)?;
    assert_eq!(tree.len(), 2);
    assert!(tree.iter().any(|d| d.path == child && d.entries.len() == 1));
    let mut backend = WindowsBackend::process(WindowsIo);
    let (first, cursor) = backend.listdir_page_impl(
        &root,
        AttrMask::stat(),
        None,
        1,
        0,
        DirectorySymlinkPolicy::NoFollow,
    )?;
    let old = tmp.0.join("moved");
    fs::rename(&root, &old)?;
    fs::create_dir(&root)?;
    fs::write(root.join("replacement"), b"x")?;
    let (last, next) = backend.listdir_page_impl(
        &root,
        AttrMask::stat(),
        cursor,
        1,
        0,
        DirectorySymlinkPolicy::NoFollow,
    )?;
    assert!(next.is_none());
    assert_eq!(first.len() + last.len(), 2);
    assert_ne!(
        last[0].file.path(),
        Some(root.join("replacement").as_path())
    );
    Ok(())
}
#[test]
fn independent_root_cursors_and_recursive_limits() -> io::Result<()> {
    use std::path::Path;
    let temp = TempDir::new()?;
    let dir = temp.0.join("sub");
    fs::create_dir(&dir)?;
    fs::write(dir.join("leaf"), b"abc")?;
    for n in 0..260 {
        fs::write(temp.0.join(format!("item-{n}")), [])?;
    }
    let mut backend = vfsi_windows::backend(&temp.0)?;
    let root = Path::new("/");
    let fields = AttrMask::stat();
    let (first, cursor) =
        backend.listdir_page_impl(root, fields, None, 1, 0, DirectorySymlinkPolicy::NoFollow)?;
    assert_eq!(backend.listdir_impl(root, fields, 0, true)?.len(), 262);
    assert_eq!(backend.listdir_impl(root, fields, 3, true)?.len(), 3);
    let mut count = first.len();
    let mut next = cursor;
    while next.is_some() {
        let (page, end) = backend.listdir_page_impl(
            root,
            fields,
            next,
            300,
            0,
            DirectorySymlinkPolicy::NoFollow,
        )?;
        count += page.len();
        next = end;
    }
    assert_eq!(count, 261);
    let child = backend
        .strict_child_attrs_impl(Path::new("/sub"), "leaf".as_ref(), fields)?
        .unwrap();
    assert_eq!(child.size, 3);
    Ok(())
}

#[test]
fn stream_pins_source_and_stops_before_next_group() -> Result<(), Box<dyn std::error::Error>> {
    use vfsi_sync::FileOperand;
    let temp = TempDir::new()?;
    let path = temp.0.join("source");
    fs::write(&path, b"abcdef")?;
    let mut backend = WindowsBackend::process(WindowsIo);
    let source = FileOperand::from_path_buf(path.clone());
    let mut bytes = vec![];
    backend.vstream_impl(
        std::slice::from_ref(&source),
        2,
        4,
        &mut |_, offset, data, _| {
            assert_eq!(offset as usize, bytes.len());
            if offset == 0 {
                fs::rename(&path, temp.0.join("old")).unwrap();
                fs::write(&path, b"changed").unwrap();
            }
            bytes.extend_from_slice(data);
            true
        },
    )?;
    assert_eq!(bytes, b"abcdef");
    let missing = FileOperand::from_path_buf(temp.0.join("missing"));
    let mut calls = 0;
    backend.vstream_impl(&[source, missing], 2, 2, &mut |_, _, _, _| {
        calls += 1;
        false
    })?;
    assert_eq!(calls, 1);
    Ok(())
}
