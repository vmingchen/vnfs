use std::{
    fs,
    io::{BufRead, BufReader},
    path::PathBuf,
    process::{Child, Command, Stdio},
};
pub struct Server {
    command: Command,
    child: Option<Child>,
    base: PathBuf,
    pub path: PathBuf,
    pub host: String,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
        let _ = fs::remove_dir_all(&self.base);
    }
}
impl Server {
    pub fn start(args: &[&str]) -> Self {
        Self::start_with_options(args, false)
    }

    pub fn start_with_options(args: &[&str], recovery: bool) -> Self {
        use std::os::unix::fs::DirBuilderExt;

        let base = std::env::temp_dir().join(format!(
            "vnfs-extension-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::DirBuilder::new().mode(0o700).create(&base).unwrap();
        let path = base.join("export");
        fs::create_dir(&path).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_vnfs-test-server"));
        if recovery {
            let state = base.join("state");
            fs::DirBuilder::new().mode(0o700).create(&state).unwrap();
            command.arg("--state-dir").arg(state);
        }
        command
            .args(args)
            .arg(&path)
            .arg("127.0.0.1:0")
            .stdout(Stdio::piped());
        let mut server = Self {
            command,
            child: None,
            base,
            path,
            host: String::new(),
        };
        server.restart();
        server
    }

    pub fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    // Preserve the export and recovery ledger across an abrupt process exit.
    pub fn restart(&mut self) {
        self.stop();
        let child = self.child.insert(self.command.spawn().unwrap());
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        self.host = line.trim().strip_prefix("LISTEN ").unwrap().to_owned();
    }
}
