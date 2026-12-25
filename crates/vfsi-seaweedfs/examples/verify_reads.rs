//! Compare a stable SeaweedFS sample with an independent local reference.
#[cfg(not(target_os = "linux"))]
fn main() {
    panic!("vfsi-seaweedfs requires Linux");
}

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use std::io::Read;
    use std::num::NonZeroUsize;
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::{Component, Path};
    use vfsi_seaweedfs::{SeaweedFs, VfsiExt, api::ReadOptions};

    let args: Vec<_> = std::env::args().collect();
    let [_, address, root, reference, names @ ..] = args.as_slice() else {
        return Err("expected GRPC_ADDRESS FILER_ROOT LOCAL_ROOT FILE...".into());
    };
    if names.is_empty()
        || names.iter().any(|name| {
            name.is_empty()
                || Path::new(name)
                    .components()
                    .any(|c| !matches!(c, Component::Normal(_)))
        })
    {
        return Err("supply one or more relative file names without parent components".into());
    }
    let fs = SeaweedFs::builder(address)
        .root(root)
        .read_only()
        .connect()?;
    let options = ReadOptions::new().with_max_total_bytes(NonZeroUsize::new(64 << 20).unwrap());
    let attrs = fs.vattrs(names)?;
    let data = fs.vread_with(names, options)?;
    for ((name, attr), bytes) in names.iter().zip(attrs).zip(data) {
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(Path::new(reference).join(name))?;
        if !file.metadata()?.is_file() {
            return Err(format!("{name}: expected a regular reference file").into());
        }
        let mut expected = Vec::new();
        (&mut file)
            .take(bytes.len() as u64 + 1)
            .read_to_end(&mut expected)?;
        if attr.len() != Some(bytes.len() as u64) || expected != bytes {
            return Err(format!("{name}: size or content mismatch").into());
        }
        println!("ok {name} ({} bytes)", bytes.len());
    }
    Ok(())
}
