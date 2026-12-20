use std::{num::NonZeroUsize, path::Path};
use vnfs::ScalarExt;
use vnfs::{Vfsi, VfsiExt, directory::RemoveOptions};

pub fn check(fs: &impl Vfsi, base: &Path) {
    let root = base.join("tree");
    let outside = base.join("outside");
    fs.mkdir(&outside).unwrap();
    fs.write(outside.join("keep"), b"keep").unwrap();
    assert!(fs.ensure_empty_tree(root.join("no-parent")).is_err());
    assert!(fs.empty_tree(&root).is_err());
    assert!(fs.remove_tree(&root).is_err());
    fs.ensure_empty_tree(&root).unwrap();
    fs.ensure_empty_tree(&root).unwrap();
    let file = root.join("file");
    fs.write(&file, b"data").unwrap();
    assert!(fs.ensure_empty_tree(&file).is_err());
    assert!(fs.remove_tree(&file).is_err());
    assert_eq!(fs.read(&file).unwrap(), b"data");
    for (index, target) in ["outside", "outside/keep", "missing"]
        .into_iter()
        .enumerate()
    {
        let link = base.join(format!("link-{index}"));
        fs.symlink(target, &link).unwrap();
        assert!(fs.ensure_empty_tree(&link).is_err());
        assert!(fs.remove_tree(&link).is_err());
        assert!(fs.empty_tree(&link).is_err());
        assert_eq!(fs.read_link(&link).unwrap(), Path::new(target));
    }
    fs.create_dir_all(root.join("child/sub")).unwrap();
    fs.symlink("../outside", root.join("link")).unwrap();
    fs.ensure_empty_tree(&root).unwrap();
    assert!(fs.list(&root).unwrap().is_empty());
    fs.remove_tree(&root).unwrap();
    for threads in [1, 4] {
        let opts = RemoveOptions::new().with_parallelism(NonZeroUsize::new(threads).unwrap());
        for n in 0..10 {
            let sub = root.join(format!("child-{n}"));
            fs.create_dir_all(&sub).unwrap();
            fs.write(sub.join("data"), b"x").unwrap();
        }
        fs.symlink("../outside", root.join("external")).unwrap();
        fs.symlink(".", root.join("cycle")).unwrap();
        fs.symlink("missing", root.join("dangling")).unwrap();
        fs.remove_tree_with(&root, opts).unwrap();
        assert_eq!(
            fs.attrs_nofollow(&root).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        assert_eq!(fs.read(outside.join("keep")).unwrap(), b"keep");
    }
}

pub fn check_empty_path(fs: &impl Vfsi) {
    fs.write("/keep", b"data").unwrap();
    fs.mkdir("/child").unwrap();
    fs.write("/child/remove", b"x").unwrap();
    let dirs = fs.vopen_dirs_each(&["", "/child", ""]).unwrap();
    assert_eq!(dirs.len(), 3);
    assert!(dirs[0].is_err() && dirs[1].is_ok() && dirs[2].is_err());
    drop(dirs);
    let results = fs
        .vremove_each(&["", "/child", ""], vnfs::directory::RemoveMode::Contents)
        .unwrap();
    assert_eq!(results.len(), 3);
    for index in [0, 2] {
        let error = results[index].as_ref().unwrap_err();
        assert_eq!(error.cause().kind(), std::io::ErrorKind::InvalidInput);
        assert_eq!(error.state(), vfsi_core::FailureState::NotAttempted);
    }
    assert!(results[1].is_ok());
    assert!(fs.list("/child").unwrap().is_empty());
    assert_eq!(fs.read("/keep").unwrap(), b"data");
}
