use std::{env, fs, os::unix::fs::symlink, path::Path};
use vfsi_posix::{self as posix, Vfsi, VfsiExt};

// Keep this in its own test process because chdir affects all threads.
#[test]
fn process_paths_follow_cwd_and_kernel_component_order() -> Result<(), Box<dyn std::error::Error>> {
    let original = env::current_dir()?;
    let root = tempfile::tempdir()?;
    let first = root.path().join("first");
    let second = root.path().join("second");
    let absolute = first.join("data");
    let client = posix::local();
    posix::vmkdir(&[&first, &second])?;
    env::set_current_dir(&first)?;
    posix::vwrite(&[("data", "first"), ("../second/data", "second")])?;
    let handles = client.vopen(&["data"])?;
    env::set_current_dir(&second)?;
    posix::vmkdir(&["nested"])?;
    symlink(second.join("nested"), first.join("link"))?;
    symlink(&absolute, "absolute")?;
    #[cfg(target_os = "linux")]
    {
        let strict = posix::api::ListDirOptions::new().with_allow_symlink_components(false);
        assert!(posix::vlist_with(&[""], strict).is_err());
        assert_eq!(posix::vlist_with(&["."], strict)?.len(), 1);
        assert_eq!(
            posix::vread(&["/"]).unwrap_err().into_cause().kind(),
            std::io::ErrorKind::IsADirectory
        );
    }
    let dirs = client.vopen_dirs_each(&["../first/link", "../first/link/", "../first/link/."])?;
    assert!(dirs.iter().all(Result::is_err));
    assert!(posix::vattrs_nofollow(&["../first/link/."]).is_err());
    let update = posix::api::SetAttrsOp::new("../first/link/.")
        .with_follow_final_symlink(false)
        .permissions(posix::api::Permissions::from_mode(0o700));
    assert!(posix::vset_attrs_ops(&[update]).is_err());
    fs::write("nested/protected", b"keep")?;
    assert!(posix::vempty_tree(&["../first/link/."]).is_err());
    assert_eq!(fs::read("nested/protected")?, b"keep");
    let paths = [
        Path::new("data"),
        &absolute,
        Path::new("../first/link/../data"),
        Path::new("absolute"),
    ];
    let expected = ["second", "first", "second", "first"];
    assert_eq!(posix::vread_to_strings(&paths)?, expected);
    assert_eq!(client.vread_to_strings(&paths)?, expected);
    assert_eq!(
        client.vattrs(&[posix::api::Target::File(&handles[0])])?[0].len(),
        Some(5)
    );
    client.vclose(handles)?;
    assert_eq!(posix::vattrs(&paths)?.len(), 4);
    assert_eq!(
        posix::vread_link(&["absolute"])?,
        std::slice::from_ref(&absolute)
    );
    assert_eq!(posix::vlist(&[".", "../first"])?.len(), 2);
    assert_eq!(posix::vtree(&["."])?.len(), 1);
    #[cfg(target_os = "linux")]
    assert_eq!(posix::vfilesystem_stats(&paths)?.len(), 4);
    let outcomes = posix::vread_each(&["missing", "data"])?;
    assert!(outcomes[0].is_err());
    assert_eq!(outcomes[1].as_ref().unwrap(), b"second");
    posix::vreplace(&[("data", "updated")])?;
    posix::vcopy(&[("data", "nested/copy")])?;
    posix::vrename(&[("nested/copy", "nested/moved")])?;
    assert_eq!(fs::read("nested/moved")?, b"updated");
    posix::vremove(&["absolute"])?;
    assert_eq!(fs::read(&absolute)?, b"first");
    assert!(posix::vremove_tree(&["nested/.."]).is_err());
    posix::vremove_tree(&["nested"])?;
    assert!(!second.join("nested").exists());
    env::set_current_dir(original)?;
    Ok(())
}

#[test]
fn standalone_tree_uses_absolute_root_without_client() {
    use posix::api::{TreeCreateMode, TreeEntry, TreeOptions};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("report");
    posix::tree_builder(&root)
        .with_mode(TreeCreateMode::Fresh)
        .add_file("docs/title", b"Summary")
        .build()
        .unwrap();
    assert_eq!(fs::read(root.join("docs/title")).unwrap(), b"Summary");
    let copy = dir.path().join("copy");
    posix::build_tree_with(
        &copy,
        [TreeEntry::copy("title", root.join("docs/title"))],
        TreeOptions::new().with_mode(TreeCreateMode::Fresh),
    )
    .unwrap();
    assert_eq!(fs::read(copy.join("title")).unwrap(), b"Summary");
}

#[test]
fn standalone_streams_release_borrowed_inputs_before_build() {
    use posix::api::TreeCreateMode;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("report");
    let mut plan = posix::tree_builder(&root)
        .with_mode(TreeCreateMode::Fresh)
        .add_file("docs/title", b"queued");
    for n in 0..3 {
        let value = format!("row {n}");
        let mut reader = value.as_bytes();
        plan = plan.add_stream(format!("docs/{n}"), &mut reader);
        plan.status().unwrap();
        assert!(reader.is_empty());
    }
    assert!(!root.join("docs/title").exists());
    plan.add_writer("docs/index", |out| writeln!(out, "rows: 3"))
        .build()
        .unwrap();
    assert_eq!(fs::read(root.join("docs/title")).unwrap(), b"queued");
    assert_eq!(fs::read(root.join("docs/index")).unwrap(), b"rows: 3\n");
    assert_eq!(fs::read(root.join("docs/2")).unwrap(), b"row 2");
}
