use std::ops::ControlFlow;
use vnfs::ScalarExt;
use vnfs::files::Vfsi;
use vnfs::nfs::Nfs;

pub fn run(fs: &impl Vfsi, path: &str) -> vnfs::IoResult<u64> {
    let mut bytes = 0_u64;
    fs.stream(path, |offset, chunk| {
        // Process each borrowed chunk here to keep memory use bounded.
        assert_eq!(offset, bytes);
        bytes += chunk.len() as u64;
        Ok(ControlFlow::Continue(()))
    })?;
    Ok(bytes)
}

fn main() -> vnfs::IoResult<()> {
    let args: Vec<_> = std::env::args().collect();
    if args.len() != 4 {
        eprintln!("usage: stream_file HOST EXPORT_ROOT FILE");
        std::process::exit(2);
    }
    let fs = Nfs::builder(&args[1]).root(&args[2]).connect()?;
    println!("processed {} bytes", run(&fs, &args[3])?);
    Ok(())
}
