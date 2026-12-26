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
    let (tls, operands) = match &args[1..] {
        [flag, ca, cert, key, token, rest @ ..] if flag == "--mtls" => {
            let token = std::fs::read_to_string(token)?;
            let tls = vfsi_seaweedfs::Tls::mutual(
                std::fs::read(ca)?,
                std::fs::read(cert)?,
                std::fs::read(key)?,
            )?
            .with_filer_token(token.trim_end_matches(['\r', '\n']))?;
            let mut endpoints = Vec::new();
            let mut operands = rest;
            while let [flag, address, tail @ ..] = operands {
                if flag != "--volume" {
                    break;
                }
                endpoints.push(address.as_str());
                operands = tail;
            }
            let tls = if endpoints.is_empty() {
                tls
            } else {
                tls.with_volume_endpoints(endpoints)?
            };
            (Some(tls), operands)
        }
        [flag, rest @ ..] if flag == "--plaintext" => (None, rest),
        _ => return Err("choose --mtls CA CERT KEY TOKEN_FILE or --plaintext explicitly".into()),
    };
    let [address, root, reference, names @ ..] = operands else {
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
    let mut builder = SeaweedFs::builder(address).root(root).read_only();
    if let Some(tls) = tls {
        builder = builder.tls(tls);
    }
    let fs = builder.connect()?;
    let options = ReadOptions::new().with_max_total_bytes(NonZeroUsize::new(64 << 20).unwrap());
    let attrs = fs.vattrs(names)?;
    let data = fs.vread_with(names, options)?;
    for ((name, attr), bytes) in names.iter().zip(attrs).zip(data) {
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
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
