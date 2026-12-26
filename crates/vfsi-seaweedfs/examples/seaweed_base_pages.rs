//! Launch a dedicated reader with Linux transparent huge pages disabled.
//! The setting survives exec and fork. Never apply it from a library constructor.
#[cfg(not(target_os = "linux"))]
fn main() {
    panic!("requires Linux");
}

#[cfg(target_os = "linux")]
fn main() -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;
    let mut args = std::env::args_os().skip(1);
    let program = args.next().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "expected PROGRAM [ARG ...]",
        )
    })?;
    // SAFETY: these prctl operations take only scalar unsigned-long arguments.
    // The launcher has no other threads and immediately replaces its own image.
    let result = unsafe { libc::prctl(libc::PR_SET_THP_DISABLE, 1usize, 0usize, 0usize, 0usize) };
    if result == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Err(std::process::Command::new(program).args(args).exec())
}
