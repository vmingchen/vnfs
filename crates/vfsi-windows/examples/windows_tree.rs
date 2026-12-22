//! Run with `cargo run -p vfsi-windows --example windows_tree`.
#[cfg(not(windows))]
fn main() {
    eprintln!("Run this example on Windows.");
}

#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::{
        env, fs,
        io::{self, Read},
        path::Path,
    };
    use vfsi_windows::{
        ScalarExt, VfsiExt,
        api::{TreeCreateMode, TreeEntry, TreeOptions},
        rooted_client,
    };

    fn assemble(dir: &Path) -> Result<(), Box<dyn std::error::Error>> {
        let fs = rooted_client(dir)?;
        fs.write("template", b"shared")?;
        fs.write("staged", b"finished")?;

        // Destinations are relative to release. Source paths use the client root.
        fs.create_tree_with(
            "release",
            [
                TreeEntry::dir("cache"),
                TreeEntry::file("version", b"1"),
                TreeEntry::reader("data", io::repeat(42).take(1024 * 1024)),
                TreeEntry::copy("assets/template", "template"),
            ],
            TreeOptions::new().with_mode(TreeCreateMode::Atomic),
        )?;
        let mut writer = fs.tree_writer("release", TreeOptions::new())?;
        // Merge publishes each entry separately. Only this step consumes the staged input.
        writer.add(TreeEntry::rename("report", "staged"))?;
        writer.add(TreeEntry::reader("notes", &b"ready"[..]))?;
        writer.finish()?;

        assert_eq!(fs.attrs("release/data")?.len(), Some(1024 * 1024));
        assert_eq!(fs.read("release/assets/template")?, fs.read("template")?);
        assert_eq!(fs.read("release/report")?, b"finished");
        assert_eq!(fs.read("release/notes")?, b"ready");
        println!("Verified the release tree");
        Ok(())
    }
    let dir = env::temp_dir().join(format!("vfsi-tree-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let result = assemble(&dir);
    fs::remove_dir_all(dir)?;
    result
}
