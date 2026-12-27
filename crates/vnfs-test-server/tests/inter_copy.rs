//! Real RPCs between independent source and destination server processes.
use std::{
    fs,
    io::{BufRead, BufReader},
    net::{SocketAddr, TcpListener},
    os::fd::OwnedFd,
    path::PathBuf,
    process::{Child, Command, Stdio},
};
use vfsi_nfs::nfs::NfsVecFs;

struct Server {
    root: PathBuf,
    child: Child,
    addr: SocketAddr,
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}
impl Server {
    fn start(listener: TcpListener, peer: Option<SocketAddr>, extra: &[&str]) -> Self {
        let addr = listener.local_addr().unwrap();
        let root =
            std::env::temp_dir().join(format!("vnfs-copy-{}-{}", std::process::id(), addr.port()));
        fs::create_dir(&root).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_vnfs-test-server"));
        cmd.arg("--rw").args(extra);
        if extra.contains(&"--delay-on") {
            cmd.stderr(Stdio::piped());
        }
        if let Some(peer) = peer {
            cmd.arg("--copy-peer").arg(peer.to_string());
        }
        let child = cmd
            .arg("--listen-stdin")
            .stdin(Stdio::from(OwnedFd::from(listener)))
            .arg(&root)
            .arg(addr.to_string())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut server = Self { root, child, addr };
        let mut line = String::new();
        BufReader::new(server.child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line.trim(), format!("LISTEN {addr}"));
        server
    }
    fn client(&self, minor: u32) -> NfsVecFs {
        NfsVecFs::connect_minor(&self.addr.to_string(), minor).unwrap()
    }
}

fn pair(src: bool, dst: bool, extra: &[&str]) -> (Server, Server) {
    let a = TcpListener::bind("127.0.0.1:0").unwrap();
    let b = TcpListener::bind("127.0.0.1:0").unwrap();
    let peer = a.local_addr().unwrap();
    (
        Server::start(a, src.then(|| b.local_addr().unwrap()), &[]),
        Server::start(b, dst.then_some(peer), extra),
    )
}

#[test]
fn remote_short_copy_and_streaming() {
    let data = (0..(2 << 20) + 71)
        .map(|n| (n % 251) as u8)
        .collect::<Vec<_>>();
    for (source, destination, minor, dst_minor, requests, fallbacks) in [
        (true, true, 2, 2, 3, 0),
        (false, true, 2, 2, 0, 1),
        (true, false, 2, 2, 1, 1),
        (true, true, 1, 2, 0, 0),
        (true, true, 2, 1, 0, 0),
    ] {
        let (a, b) = pair(source, destination, &["--short-copy", "1048576"]);
        fs::write(a.root.join("in"), &data).unwrap();
        fs::write(b.root.join("out"), vec![0; data.len() + 100]).unwrap();
        let mut src = a.client(minor);
        let mut dst = b.client(dst_minor);
        assert_eq!(
            src.copy_to("/in", &mut dst, "/out").unwrap(),
            data.len() as u64
        );
        assert_eq!(dst.server_copy_stats().requests, requests);
        assert_eq!(dst.server_copy_stats().fallbacks, fallbacks);
        assert!(fs::read(b.root.join("out")).unwrap() == data);
        fs::write(a.root.join("empty"), []).unwrap();
        assert_eq!(src.copy_to("/empty", &mut dst, "/out").unwrap(), 0);
        assert_eq!(fs::metadata(b.root.join("out")).unwrap().len(), 0);
    }
}

#[test]
fn rejection_after_progress_does_not_restart() {
    let (a, b) = pair(
        true,
        true,
        &[
            "--short-copy",
            "1048576",
            "--fail-on",
            "COPY:2:OFFLOAD_DENIED",
        ],
    );
    let data = vec![17; (1 << 20) + 10];
    fs::write(a.root.join("in"), &data).unwrap();
    let mut src = a.client(2);
    let mut dst = b.client(2);
    let error = src.copy_to("/in", &mut dst, "/out").unwrap_err();
    assert!(error.progress().is_some());
    assert_eq!(dst.server_copy_stats().operations, 1);
    assert_eq!(dst.server_copy_stats().fallbacks, 0);
    assert!(fs::read(b.root.join("out")).unwrap() == data[..1 << 20]);
}

#[test]
fn wrapped_clients_and_alias_checks() {
    use vfsi_nfs::FsClient;
    let (a, b) = pair(true, true, &[]);
    fs::write(a.root.join("in"), b"abcdef").unwrap();
    let src = FsClient::new(a.client(2));
    let dst = FsClient::new(b.client(2));
    assert_eq!(src.copy_to_client("/in", &dst, "/new").unwrap(), 6);
    assert_eq!(fs::read(b.root.join("new")).unwrap(), b"abcdef");
    assert!(src.copy_to_client("/in", &src.clone(), "/in").is_err());
    assert!(
        src.copy_to_client("/in", &FsClient::new(a.client(2)), "/in")
            .is_err()
    );
    assert!(src.copy_to_client("/in", &dst, "/bad/").is_err());
    assert!(!b.root.join("bad").exists());
    assert_eq!(fs::read(a.root.join("in")).unwrap(), b"abcdef");
}

#[test]
fn source_shrink_during_streaming_does_not_truncate_target() {
    let listen = || TcpListener::bind("127.0.0.1:0").unwrap();
    let mut a = Server::start(listen(), None, &["--delay-on", "READ:1:1000"]);
    let b = Server::start(listen(), None, &[]);
    let path = a.root.join("in");
    fs::write(&path, b"original").unwrap();
    fs::write(b.root.join("out"), b"keep this file").unwrap();
    let mut src = a.client(2);
    let mut dst = b.client(2);
    let mut events = BufReader::new(a.child.stderr.take().unwrap());
    let shrink = std::thread::spawn(move || {
        // Wait for the first READ after the source size was sampled.
        let mut line = String::new();
        events.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "FAULT delaying operation 25");
        fs::write(path, b"x").unwrap();
    });
    let result = src.copy_to("/in", &mut dst, "/out");
    drop(src);
    // Close stderr even if a regression prevented the expected READ.
    drop(a);
    shrink.join().unwrap();
    assert_eq!(
        result.unwrap_err().cause().kind(),
        std::io::ErrorKind::UnexpectedEof
    );
    assert_eq!(fs::read(b.root.join("out")).unwrap(), b"keep this file");
}
