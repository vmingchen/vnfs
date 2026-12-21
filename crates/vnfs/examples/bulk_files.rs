use vnfs::ScalarExt;
use vnfs::files::{Vfsi, VfsiExt};
use vnfs::nfs::Nfs;

// The parent directory must exist.
pub fn run(fs: &impl Vfsi, fresh_root: &str) -> vnfs::IoResult<Vec<Vec<u8>>> {
    // Only clean up a directory we created ourselves.
    fs.mkdir(fresh_root)?;
    let result = (|| {
        let paths = [
            format!("{fresh_root}/file-1"),
            format!("{fresh_root}/file-2"),
        ];
        fs.vwrite(&[
            (&paths[0], b"hello".as_slice()),
            (&paths[1], b"world".as_slice()),
        ])?;
        fs.vread(&paths)
    })();
    let cleanup = fs.remove_tree(fresh_root);
    // Preserve an operation error, but report cleanup failure after successful I/O.
    let contents = result.map_err(vnfs::error::IndexedError::into_cause)?;
    cleanup?;
    Ok(contents)
}

fn main() -> vnfs::IoResult<()> {
    let args: Vec<_> = std::env::args().collect();
    if args.len() != 4 {
        eprintln!("usage: bulk_files HOST EXPORT_ROOT FRESH_DIRECTORY");
        std::process::exit(2);
    }
    let fs = Nfs::builder(&args[1]).root(&args[2]).connect()?;
    let contents = run(&fs, &args[3])?;
    assert_eq!(contents, [b"hello".to_vec(), b"world".to_vec()]);
    Ok(())
}
