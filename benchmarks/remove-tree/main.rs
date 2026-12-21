use remove_dir_all::RemoverBuilder;
use std::{fs, io, path::Path, time::Instant};
use vnfs::{IoResult, ScalarExt, VfsiExt};

fn populate(root: &Path, dirs: usize, files: usize) -> IoResult<()> {
    fs::create_dir(root)?;
    for j in 0..dirs.max(1) {
        let mut dir = root.to_owned();
        if dirs > 0 {
            dir.push(format!("dir-{j}"));
            fs::create_dir(&dir)?;
        }
        for i in 0..files {
            fs::File::create_new(dir.join(format!("file-{i}")))?;
        }
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().collect();
    let [_, server, mount, count] = &args[..] else {
        return Err("usage: run.sh SERVER EXPORT_ROOT_MOUNT ODD_ROUNDS".into());
    };
    let rounds: usize = count.parse()?;
    if rounds % 2 == 0 {
        return Err("choose a positive odd round count".into());
    }
    let metrics = vnfs::nfs::Telemetry::default();
    let client = vnfs::nfs::Nfs::builder(server.as_str())
        .root("/")
        .telemetry(metrics.clone())
        .connect()?;
    let serial = RemoverBuilder::new().serial().build();
    let parallel = RemoverBuilder::new().parallel().build();
    let scratch = tempfile::Builder::new()
        .prefix("vnfs-rm-")
        .tempdir_in(mount)?;
    let name = scratch.path().file_name().unwrap();
    let native = Path::new("/").join(name);
    fs::write(scratch.path().join("marker"), name.as_encoded_bytes())?;
    if client.read(native.join("marker"))? != name.as_encoded_bytes() {
        return Err("mount does not match server export root".into());
    }
    println!("shape,round,client,elapsed_us,rpcs,rpc_us");
    for (shape, dirs, files) in [("flat", 0, 128), ("wide", 32, 1), ("mixed", 8, 16)] {
        let labels = ["serial", "parallel", "vnfs"];
        let mut samples: [Vec<_>; 3] = Default::default();
        for round in 0..=rounds {
            for index in 0..3 {
                let which = (index + round) % 3;
                let leaf = format!("{shape}-{round}-{which}");
                let path = scratch.path().join(&leaf);
                let remote = native.join(&leaf);
                populate(&path, dirs, files)?;
                let before = metrics.snapshot();
                let start = Instant::now();
                match which {
                    0 => serial.remove_dir_all(&path)?,
                    1 => parallel.remove_dir_all(&path)?,
                    _ => client.remove_tree(&remote)?,
                }
                let elapsed = start.elapsed().as_micros();
                let after = metrics.snapshot();
                match client.attrs_nofollow(&remote) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                    Ok(_) => {
                        return Err(format!("{} remained after removal", remote.display()).into());
                    }
                }
                if round > 0 {
                    samples[which].push(elapsed);
                    println!(
                        "{shape},{round},{},{elapsed},{},{}",
                        labels[which],
                        after.calls - before.calls,
                        (after.rpc_nanos - before.rpc_nanos) / 1000
                    );
                }
            }
        }
        for (label, mut times) in labels.into_iter().zip(samples) {
            times.sort_unstable();
            eprintln!("{shape} {label} median {} us", times[rounds / 2]);
        }
    }
    scratch.close()?;
    Ok(())
}
