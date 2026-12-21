use std::ops::ControlFlow;
use vnfs::ScalarExt;
use vnfs::files::Vfsi;
use vnfs::nfs::Nfs;

pub fn run(fs: &impl Vfsi, path: &str) -> vnfs::IoResult<u64> {
    let mut bytes = 0_u64;
    fs.stream(path, |chunk| {
        // Consume the final bytes before checking EOF.
        assert_eq!(chunk.offset, bytes);
        bytes += chunk.data.len() as u64;
        if chunk.eof {
            println!("{path}: {bytes} bytes");
        }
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
    run(&fs, &args[3])?;
    Ok(())
}
