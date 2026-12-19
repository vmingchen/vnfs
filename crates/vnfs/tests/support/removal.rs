use std::{num::NonZeroUsize, path::Path};
use vnfs::{Vfsi, VfsiExt, directory::RemoveOptions};

pub fn check(fs: &impl Vfsi, base: &Path) {
    let root = base.join("tree");
    let outside = base.join("outside");
    fs.create_dir(&outside).unwrap();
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
        fs.remove_tree_with_options(&root, opts).unwrap();
        assert_eq!(
            fs.attrs_nofollow(&root).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        assert_eq!(fs.read(outside.join("keep")).unwrap(), b"keep");
    }
}
