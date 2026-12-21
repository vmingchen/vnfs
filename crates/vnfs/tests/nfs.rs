#![cfg_attr(
    test,
    allow(clippy::undocumented_unsafe_blocks, unsafe_op_in_unsafe_fn)
)]
//! Native and high-level NFS integration tests. The server defaults to
//! 127.0.0.1 with writable export `/`; override its address with VNFS_TEST_HOST.
//! Select NFSv4.1 or v4.2 with VNFS_TEST_MINOR.
//!
//! ```sh
//! cargo test -p vnfs --test nfs --all-features -- --test-threads=1
//! ```

use nfsv41_sys::nfsstat4_NFS4ERR_EXIST;
use std::io::{Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
#[cfg(feature = "test-faults")]
use vfsi_nfs::NfsConnectOptions;
use vfsi_nfs::{NfsEvent, NfsObserver, NfsVecFs};
use vfsi_sync::backend::{HandleBackend, VectorBackend};
use vfsi_sync::test_support::borrow_writes;
use vfsi_sync::test_support::test_native_code;
use vfsi_sync::*;
use vnfs::files::VfsiExt;
use vnfs::nfs::{Nfs, NfsReadPoolOptions};

#[cfg(feature = "rpcsec-gss")]
#[test]
fn failed_gss_negotiation_does_not_fall_back_to_a_working_auth_sys_export() {
    // Establish that a downgrade could actually succeed on this fixture.
    let mut ordinary = client();
    assert!(ordinary.exists_impl(Path::new("/")).unwrap());
    let error = NfsVecFs::builder(test_host())
        .minor_version(
            std::env::var("VNFS_TEST_MINOR")
                .ok()
                .map(|minor| minor.parse().unwrap()),
        )
        .connect_timeout(std::time::Duration::from_secs(2))
        .request_timeout(std::time::Duration::from_secs(2))
        .authentication(vnfs::nfs::NfsAuth::RpcsecGss {
            service_principal: Some("nfs@vnfs-nonexistent-service.invalid".into()),
            protection: vnfs::nfs::RpcsecGssProtection::Integrity,
        })
        .connect()
        .err()
        .expect("failed GSS must not silently connect with AUTH_SYS");
    assert!(
        vfsi_core::transport_kind(&(error)).is_some(),
        "authentication setup must fail: {error}"
    );
    assert_eq!(vfsi_core::native_status(&(error)), None);
    let message = error.to_string();
    assert!(
        message.contains("RPCSEC_GSS") || message.contains("RPC authentication setup failed"),
        "{message}"
    );
}

#[cfg(feature = "test-faults")]
use std::io;
#[cfg(feature = "test-faults")]
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
#[cfg(feature = "test-faults")]
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, Ordering},
};
#[cfg(feature = "test-faults")]
use std::thread::JoinHandle;
#[cfg(feature = "test-faults")]
use std::time::Duration;
#[cfg(feature = "test-faults")]
use vfsi_sync::internal::faults::{FaultScript, OpenFaultPoint};

/// Test-only ONC-RPC record proxy. It forwards complete TCP records until
/// armed, then consumes and drops exactly one server reply before closing the
/// connection. That models a reply lost after the server executed a request.
#[cfg(feature = "test-faults")]
struct DropReplyProxy {
    address: SocketAddr,
    armed: Arc<AtomicBool>,
    replies: Arc<std::sync::atomic::AtomicUsize>,
    dropped: Arc<(Mutex<bool>, Condvar)>,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

#[cfg(feature = "test-faults")]
impl DropReplyProxy {
    fn start(target: SocketAddr) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind NFS fault proxy");
        let address = listener.local_addr().expect("proxy local address");
        let armed = Arc::new(AtomicBool::new(false));
        let replies = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accept_replies = Arc::clone(&replies);
        let dropped = Arc::new((Mutex::new(false), Condvar::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let accept_armed = Arc::clone(&armed);
        let accept_dropped = Arc::clone(&dropped);
        let accept_stop = Arc::clone(&stop);
        let accept_thread = std::thread::spawn(move || {
            while let Ok((client, _)) = listener.accept() {
                if accept_stop.load(Ordering::SeqCst) {
                    break;
                }
                let server = TcpStream::connect(target).expect("connect proxy to NFS");
                client.set_nodelay(true).ok();
                server.set_nodelay(true).ok();
                let request_client = client.try_clone().expect("clone proxy client");
                let request_server = server.try_clone().expect("clone proxy server");
                std::thread::spawn(move || {
                    let mut source = request_client;
                    let mut destination = request_server;
                    let _ = io::copy(&mut source, &mut destination);
                });
                let armed = Arc::clone(&accept_armed);
                let replies = Arc::clone(&accept_replies);
                let dropped = Arc::clone(&accept_dropped);
                std::thread::spawn(move || {
                    forward_rpc_replies(server, client, &armed, &dropped, &replies)
                });
            }
        });
        Self {
            address,
            armed,
            replies,
            dropped,
            stop,
            accept_thread: Some(accept_thread),
        }
    }

    fn endpoint(&self) -> String {
        self.address.to_string()
    }

    fn arm(&self) {
        assert!(!self.armed.swap(true, Ordering::SeqCst));
    }

    fn wait_for_drop(&self) {
        let (state, changed) = &*self.dropped;
        let state = state.lock().expect("reply-loss state poisoned");
        let (state, timeout) = changed
            .wait_timeout_while(state, Duration::from_secs(5), |dropped| !*dropped)
            .expect("reply-loss state poisoned");
        assert!(*state && !timeout.timed_out(), "proxy did not drop a reply");
    }
}

#[cfg(feature = "test-faults")]
fn reply_loss_target() -> SocketAddr {
    let host = std::env::var("VNFS_TEST_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    resolve_reply_loss_target(&host)
}

#[cfg(feature = "test-faults")]
fn resolve_reply_loss_target(host: &str) -> SocketAddr {
    let mut addresses = host
        .to_socket_addrs()
        .or_else(|_| (host, 2049).to_socket_addrs())
        .expect("resolve NFS fault proxy target");
    addresses
        .next()
        .expect("NFS fault proxy target has no address")
}

#[cfg(feature = "test-faults")]
#[test]
fn reply_loss_target_accepts_hostname_with_explicit_port() {
    let target = resolve_reply_loss_target("localhost:2050");
    assert_eq!(target.port(), 2050);
    assert!(target.ip().is_loopback());
}

#[cfg(feature = "test-faults")]
impl Drop for DropReplyProxy {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.address);
        if let Some(thread) = self.accept_thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(feature = "test-faults")]
fn forward_rpc_replies(
    mut server: TcpStream,
    mut client: TcpStream,
    armed: &AtomicBool,
    dropped: &(Mutex<bool>, Condvar),
    replies: &std::sync::atomic::AtomicUsize,
) {
    loop {
        let mut header = [0u8; 4];
        if server.read_exact(&mut header).is_err() {
            return;
        }
        replies.fetch_add(1, Ordering::SeqCst);
        let discard = armed.swap(false, Ordering::SeqCst);
        loop {
            let marker = u32::from_be_bytes(header);
            let final_fragment = marker & 0x8000_0000 != 0;
            let length = (marker & 0x7fff_ffff) as usize;
            let mut fragment = vec![0; length];
            if server.read_exact(&mut fragment).is_err() {
                return;
            }
            if !discard
                && (client.write_all(&header).is_err() || client.write_all(&fragment).is_err())
            {
                return;
            }
            if final_fragment {
                break;
            }
            if server.read_exact(&mut header).is_err() {
                return;
            }
        }
        if discard {
            let (state, changed) = dropped;
            *state.lock().expect("reply-loss state poisoned") = true;
            changed.notify_all();
            let _ = server.shutdown(Shutdown::Both);
            let _ = client.shutdown(Shutdown::Both);
            return;
        }
    }
}

#[test]
fn builder_root_confines_absolute_and_parent_paths() {
    let mut admin = client();
    let root = setup_dir("builder_root");
    let mut confined = NfsVecFs::builder(test_host())
        .root(&root)
        .max_compound_bytes(128 * 1024)
        .connect()
        .expect("connect with namespace root");
    confined
        .vwrite_impl(&borrow_writes(&[
            WriteOp::from_path("/absolute", VfOffset::At(0), b"a".to_vec()).with_creation(),
            WriteOp::from_path("../../clamped", VfOffset::At(0), b"b".to_vec()).with_creation(),
        ]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    assert!(
        admin
            .exists_impl(Path::new(&format!("{root}/absolute")))
            .unwrap()
    );
    assert!(
        admin
            .exists_impl(Path::new(&format!("{root}/clamped")))
            .unwrap()
    );
    confined
        .symlink_raw_impl(Path::new("/absolute"), Path::new("/absolute-link"))
        .unwrap();
    let linked = confined
        .vread_impl(&[ReadOp::from_path("/absolute-link", VfOffset::At(0), 1)])
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    assert_eq!(linked[0].data, b"a");
    confined
        .symlink_raw_impl(Path::new("../../clamped"), Path::new("/relative-link"))
        .unwrap();
    let linked = confined
        .vread_impl(&[ReadOp::from_path("/relative-link", VfOffset::At(0), 1)])
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    assert_eq!(linked[0].data, b"b");
    let descriptor = confined
        .open_raw_impl(Path::new("/absolute"), libc::O_RDONLY, 0)
        .unwrap();
    confined.reconnect().unwrap();
    let reopened = confined
        .vread_impl(&[ReadOp::new(descriptor.clone(), VfOffset::At(0), 1)])
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    assert_eq!(reopened[0].data, b"a");
    confined.close_impl(&descriptor).unwrap();
    assert_eq!(confined.getcwd(), Path::new("/"));
    confined.shutdown().unwrap();
    {
        let remove_roots: &[&std::path::Path] = &[Path::new(&root)];
        vfsi_core::internal::collect_vec_result(
            admin.remove_paths_impl(remove_roots, true),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .unwrap();
}

#[test]
fn builder_observer_receives_lifecycle_events() {
    #[derive(Default)]
    struct Observer(std::sync::Mutex<Vec<&'static str>>);
    impl NfsObserver for Observer {
        fn on_event(&self, event: &NfsEvent) {
            let name = match event {
                NfsEvent::Connected { .. } => "connected",
                NfsEvent::ReconnectStarted => "reconnect-started",
                NfsEvent::ReconnectSucceeded => "reconnect-succeeded",
                NfsEvent::ReconnectFailed { .. } => "reconnect-failed",
                NfsEvent::Shutdown { .. } => "shutdown",
                _ => "other",
            };
            self.0.lock().unwrap().push(name);
        }
    }

    let observer = std::sync::Arc::new(Observer::default());
    let filesystem = NfsVecFs::builder(test_host())
        .observer(observer.clone())
        .connect()
        .unwrap();
    filesystem.shutdown().unwrap();
    assert_eq!(*observer.0.lock().unwrap(), ["connected", "shutdown"]);
}

#[test]
fn lifecycle_observer_panics_do_not_interrupt_connect_or_shutdown() {
    use std::sync::{Arc, Mutex};

    struct Observer {
        panic_on_connect: bool,
        events: Mutex<Vec<&'static str>>,
    }

    impl NfsObserver for Observer {
        fn on_event(&self, event: &NfsEvent) {
            let name = match event {
                NfsEvent::Connected { .. } => "connected",
                NfsEvent::ReconnectStarted => "reconnect-started",
                NfsEvent::ReconnectSucceeded => "reconnect-succeeded",
                NfsEvent::Shutdown { result: Ok(()) } => "shutdown",
                _ => "other",
            };
            self.events.lock().unwrap().push(name);
            if self.panic_on_connect || name != "connected" {
                panic!("observer panicked on {name}");
            }
        }
    }

    let minor = std::env::var("VNFS_TEST_MINOR")
        .ok()
        .map(|minor| minor.parse().unwrap());
    let mut observations = Vec::new();
    for panic_on_connect in [false, true] {
        let observer = Arc::new(Observer {
            panic_on_connect,
            events: Mutex::new(Vec::new()),
        });
        let scenario = std::panic::catch_unwind(|| {
            if panic_on_connect {
                let _fs = Nfs::builder(test_host())
                    .version(vnfs::nfs::NfsVersion::try_from(minor).unwrap())
                    .observer(observer.clone())
                    .connect()
                    .unwrap();
            } else {
                let mut fs = NfsVecFs::builder(test_host())
                    .minor_version(minor)
                    .observer(observer.clone())
                    .connect()
                    .unwrap();
                fs.reconnect().unwrap();
                fs.shutdown().unwrap();
            }
        });
        observations.push((scenario.is_ok(), observer.events.lock().unwrap().clone()));
    }
    assert_eq!(
        observations,
        [
            (
                true,
                vec![
                    "connected",
                    "reconnect-started",
                    "reconnect-succeeded",
                    "shutdown"
                ],
            ),
            (true, vec!["connected"]),
        ]
    );
}

#[test]
fn telemetry_is_client_scoped_counts_payloads_and_survives_reconnect() {
    use vnfs::files::WriteOp;
    use vnfs::nfs::Telemetry;
    let minor = std::env::var("VNFS_TEST_MINOR")
        .ok()
        .map(|s| s.parse::<u32>().unwrap())
        .unwrap_or(2);
    let version = if minor == 1 {
        vnfs::nfs::NfsVersion::V4_1
    } else {
        vnfs::nfs::NfsVersion::V4_2
    };
    let metrics = Telemetry::default();
    let isolated = Telemetry::default();
    let fs = Nfs::builder(test_host())
        .version(version)
        .telemetry(metrics.clone())
        .connect()
        .unwrap();
    let other = Nfs::builder(test_host())
        .version(version)
        .telemetry(isolated.clone())
        .connect()
        .unwrap();
    assert_eq!(metrics.snapshot().calls, 0, "handshake excluded");
    fs.attrs("/").unwrap();
    let before = metrics.snapshot();
    assert!(before.calls > 0 && before.operations > 0 && before.request_bytes > 0);
    other.attrs("/").unwrap();
    assert_eq!(
        metrics.snapshot(),
        before,
        "independent clients cannot drain or contaminate counters"
    );
    assert!(isolated.snapshot().calls > 0);
    let dir = setup_dir("scoped-telemetry");
    assert!(fs.attrs(format!("{dir}/missing")).is_err());
    assert!(
        metrics.snapshot().nfs_errors >= 1,
        "count RPC errors, not logical calls"
    );
    let file = fs.create(format!("{dir}/data")).unwrap();
    let before_write = metrics.snapshot();
    fs.vwrite_ops(
        [WriteOp::at(&file, 0, &vec![7; 128 * 1024])],
        Default::default(),
    )
    .unwrap();
    let written = metrics.snapshot();
    assert!(
        written.request_bytes - before_write.request_bytes > 128 * 1024,
        "count actual scatter/gather XDR payload, not just its first segment"
    );
    assert!(
        written.request_bytes - before_write.request_bytes < 256 * 1024,
        "no diagnostic second encode"
    );
    drop(file);
    let pool_metrics = Telemetry::default();
    let pool = Nfs::builder(test_host())
        .version(version)
        .telemetry(pool_metrics.clone())
        .connect_pool(2)
        .unwrap();
    for i in 0..2 {
        let before = pool_metrics.snapshot().calls;
        pool.client(i).unwrap().attrs("/").unwrap();
        assert!(pool_metrics.snapshot().calls > before);
    }
    let reconnect_metrics = Telemetry::default();
    let mut raw = NfsVecFs::builder(test_host())
        .minor_version(Some(minor))
        .telemetry(reconnect_metrics.clone())
        .connect()
        .unwrap();
    raw.exists_impl(Path::new("/")).unwrap();
    let before = reconnect_metrics.snapshot().calls;
    raw.reconnect().unwrap();
    raw.exists_impl(Path::new("/")).unwrap();
    assert!(reconnect_metrics.snapshot().calls > before);
    client()
        .remove_paths_impl(&[Path::new(&dir)], true)
        .unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn telemetry_counts_rpc_attempts_with_real_lost_replies() {
    let proxy = DropReplyProxy::start(reply_loss_target());
    let metrics = vnfs::nfs::Telemetry::default();
    let mut fs = NfsVecFs::builder(proxy.endpoint())
        .telemetry(metrics.clone())
        .minor_version(
            std::env::var("VNFS_TEST_MINOR")
                .ok()
                .map(|s| s.parse().unwrap()),
        )
        .auto_reconnect(false)
        .request_timeout(Duration::from_millis(500))
        .connect()
        .unwrap();
    assert_eq!(metrics.snapshot().calls, 0);
    proxy.arm();
    assert!(vfsi_core::transport_kind(&(fs.exists_impl(Path::new("/")).unwrap_err())).is_some());
    proxy.wait_for_drop();
    let snapshot = metrics.snapshot();
    assert_eq!(snapshot.calls, 1);
    assert_eq!(snapshot.transport_errors, 1);
    assert_eq!(snapshot.nfs_errors, 0);
    assert!(snapshot.request_bytes > 0 && snapshot.rpc_nanos > 0);
}

#[test]
fn rust_native_client_workflow_on_nfs() {
    let dir = setup_dir("rust_native_client");
    let host = std::env::var("VNFS_TEST_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let builder =
        vnfs::nfs::Nfs::builder(&host).version(match std::env::var("VNFS_TEST_MINOR").as_deref() {
            Ok("1") => vnfs::nfs::NfsVersion::V4_1,
            Ok("2") => vnfs::nfs::NfsVersion::V4_2,
            _ => vnfs::nfs::NfsVersion::Auto,
        });
    let client = builder.connect().unwrap();
    let nested = format!("{dir}/nested");
    client.create_dir_all(&nested).unwrap();
    let paths = [format!("{nested}/one"), format!("{nested}/two")];
    let files = client
        .vopen_with(
            &paths,
            vnfs::files::OpenOptions::new()
                .with_read(true)
                .with_write(true)
                .with_create(true)
                .with_truncate(true),
        )
        .unwrap();
    client
        .vwrite_ops(
            [
                vnfs::files::WriteOp::at(&files[0], 0, b"one"),
                vnfs::files::WriteOp::at(&files[1], 0, b"two"),
            ],
            Default::default(),
        )
        .unwrap();
    let values = client
        .vread_ops(
            [
                vnfs::files::ReadOp::range(&files[0], 0, 3),
                vnfs::files::ReadOp::range(&files[1], 0, 3),
            ],
            vnfs::files::ReadOptions::default(),
        )
        .unwrap();
    assert_eq!(values[0].data().unwrap(), b"one");
    assert_eq!(values[1].data().unwrap(), b"two");
    let mut first = [0u8; 8];
    let mut second = [0u8; 8];
    let _ = vfsi_nfs::compound::thread_compound_stats();
    let lengths = client
        .vread_ops(
            [
                vnfs::files::ReadOp::into(&files[0], 0, &mut first),
                vnfs::files::ReadOp::into(&files[1], 0, &mut second),
            ],
            Default::default(),
        )
        .unwrap();
    assert_eq!(
        lengths
            .iter()
            .map(|result| result.bytes_read())
            .collect::<Vec<_>>(),
        [3, 3]
    );
    assert_eq!(&first[..3], b"one");
    assert_eq!(&second[..3], b"two");
    assert!(lengths.iter().all(|result| result.is_buffered()));
    assert_eq!(vfsi_nfs::compound::thread_compound_stats().0, 1);
    assert_eq!(client.attrs(&paths[0]).unwrap().len().unwrap(), 3);
    assert_eq!(client.list(&nested).unwrap().len(), 2);
    let mut visited = Vec::new();
    let mut held_during_visit = Some(client.open(&paths[0]).unwrap());
    client
        .walk(&nested, vfsi_core::api::ListDirOptions::new(), |entry| {
            // The application callback must run outside the NFS session lock.
            assert_eq!(client.attrs(entry.entry.path())?.len(), Some(3));
            drop(held_during_visit.take());
            visited.push(entry.entry.path().to_path_buf());
            Ok(vfsi_core::api::WalkControl::Continue)
        })
        .unwrap();
    assert_eq!(visited.len(), 2);
    let mut early_count = 0;
    client
        .walk(&nested, vfsi_core::api::ListDirOptions::new(), |_| {
            early_count += 1;
            Ok(vfsi_core::api::WalkControl::Stop)
        })
        .unwrap();
    assert_eq!(early_count, 1);
    let large = vec![0xa5; 2 * 1024 * 1024];
    client.std_io(&files[0]).write_all(&large).unwrap();
    let mut large_buffer = vec![0; large.len() + 16];
    let read = client.std_io(&files[0]).read(&mut large_buffer).unwrap();
    assert_eq!(read, large.len());
    assert_eq!(&large_buffer[..read], large);
    client.vclose(files).unwrap();

    // The short application API must work through the same native NFS backend.
    client
        .vwrite(&[
            (paths[0].as_str(), b"first".as_slice()),
            (paths[1].as_str(), b"second".as_slice()),
        ])
        .unwrap();
    let _ = vfsi_nfs::compound::thread_compound_stats();
    assert_eq!(
        client.vread(&paths).unwrap(),
        vec![b"first".to_vec(), b"second".to_vec()]
    );
    let compounds = vfsi_nfs::compound::thread_compound_stats().0;
    assert!(
        (1..=3).contains(&compounds),
        "small whole-file reads should share batched OPEN, READ, and CLOSE, got {compounds}"
    );

    for follow in [true, false] {
        let _ = vfsi_nfs::compound::thread_compound_stats();
        let attrs = client
            .vattrs_with(
                &paths,
                vnfs::directory::AttrsOptions::new()
                    .with_fields(
                        vnfs::directory::Attributes::MODE | vnfs::directory::Attributes::SIZE,
                    )
                    .with_follow_final_symlink(follow),
            )
            .unwrap();
        assert_eq!(
            attrs.iter().map(|m| m.len().unwrap()).collect::<Vec<_>>(),
            [5, 6]
        );
        assert_eq!(
            vfsi_nfs::compound::thread_compound_stats().0,
            1,
            "metadata must remain one vector compound"
        );
    }
    let link = format!("{nested}/link");
    let dangling = format!("{nested}/dangling");
    let mut backend = self::client();
    backend
        .symlink_raw_impl(Path::new("one"), Path::new(&link))
        .unwrap();
    backend
        .symlink_raw_impl(Path::new("missing"), Path::new(&dangling))
        .unwrap();
    assert!(client.attrs(&link).unwrap().is_file());
    assert!(client.attrs_nofollow(&link).unwrap().is_symlink());
    assert!(client.attrs_nofollow(&dangling).unwrap().is_symlink());
    assert_eq!(
        client
            .vattrs_with(
                &[paths[0].as_str(), dangling.as_str()],
                vnfs::directory::AttrsOptions::new()
            )
            .unwrap_err()
            .index(),
        Some(1)
    );
    let renamed = [
        format!("{nested}/renamed-one"),
        format!("{nested}/renamed-two"),
    ];
    let _ = vfsi_nfs::compound::thread_compound_stats();
    vnfs::files::Vfsi::vrename_each(
        &client,
        &[(&paths[0], &renamed[0]), (&paths[1], &renamed[1])],
        vnfs::directory::RenameMode::Replace,
    )
    .unwrap();
    assert_eq!(
        vfsi_nfs::compound::thread_compound_stats().0,
        1,
        "the new rename vector must not become a scalar loop"
    );
    assert_eq!(
        client.vread(&renamed).unwrap(),
        [b"first".to_vec(), b"second".to_vec()]
    );
    client.remove_tree(&dir).unwrap();
}

#[test]
fn native_removal_modes_forward_policy_across_roots() {
    use vnfs::directory::{RemoveMode, RemoveOptions};
    use vnfs::files::Vfsi;
    let dir = setup_dir("native_removal_modes");
    let client = Nfs::builder(test_host())
        .version(match std::env::var("VNFS_TEST_MINOR").as_deref() {
            Ok("1") => vnfs::nfs::NfsVersion::V4_1,
            Ok("2") => vnfs::nfs::NfsVersion::V4_2,
            _ => vnfs::nfs::NfsVersion::Auto,
        })
        .connect()
        .unwrap();
    let keep = format!("{dir}/keep");
    let file = format!("{keep}/file");
    let missing = format!("{dir}/missing");
    client.create_dir_all(&keep).unwrap();
    let roots = [missing.as_str(), keep.as_str()];
    for continue_on_error in [false, true] {
        client.write(&file, b"payload").unwrap();
        let outcomes = client
            .vremove_each(
                &roots,
                RemoveOptions::new()
                    .with_continue_on_error(continue_on_error)
                    .with_mode(RemoveMode::Contents),
            )
            .unwrap();
        assert_eq!(outcomes.len(), 2);
        assert!(outcomes[0].is_err());
        assert!(outcomes[1].is_ok(), "independent root must still complete");
        assert!(client.list(&keep).unwrap().is_empty());
        assert!(client.attrs(&keep).unwrap().is_dir());
    }
    // Selecting the stack-based remover must preserve the same dependency
    // order as the default compound, even with retries disabled.
    for mode in [RemoveMode::Entry, RemoveMode::Directory] {
        for options in [RemoveOptions::new(), RemoveOptions::new().with_retries(0)] {
            client.create_dir_all(&file).unwrap();
            let results = client
                .vremove_each(&[&file, &keep], options.with_mode(mode))
                .unwrap();
            assert_eq!(results.len(), 2);
            assert!(results.iter().all(Result::is_ok), "{mode:?}: {results:?}");
            assert_eq!(
                client.attrs(&keep).unwrap_err().kind(),
                std::io::ErrorKind::NotFound
            );
        }
    }
    client
        .vremove_with(
            &[&dir],
            RemoveOptions::new().with_mode(RemoveMode::EntryOrTree),
        )
        .unwrap();
}

#[test]
fn unified_directory_visits_on_nfs() {
    use vnfs::directory::{Attributes, ControlFlow, ListDirOptions, TraversalCompletion};
    let dir = setup_dir("unified_directory_visits");
    let client = Nfs::builder(test_host())
        .version(match std::env::var("VNFS_TEST_MINOR").as_deref() {
            Ok("1") => vnfs::nfs::NfsVersion::V4_1,
            Ok("2") => vnfs::nfs::NfsVersion::V4_2,
            _ => vnfs::nfs::NfsVersion::Auto,
        })
        .connect()
        .unwrap();
    let sub = format!("{dir}/sub");
    let file = format!("{sub}/file");
    client.create_dir_all(&sub).unwrap();
    client.write(&file, b"payload").unwrap();
    let options = ListDirOptions::new()
        .with_fields(Attributes::SIZE)
        .with_max_entries(2);
    for (recursive, count) in [(false, 1), (true, 2)] {
        let mut seen = 0;
        client
            .walk_entries(
                &[&dir],
                options.with_recursive(recursive),
                |index, entry| {
                    assert_eq!(index, 0);
                    if entry.path() == Path::new(&file) {
                        assert_eq!(entry.attrs().len().unwrap(), 7);
                    }
                    seen += 1;
                    assert!(client.attrs(entry.path()).is_ok());
                    Ok(ControlFlow::Continue(()))
                },
            )
            .unwrap();
        assert_eq!(seen, count);
    }
    assert_eq!(
        client
            .walk_entries(
                &[dir.as_str(), "/absent-visitor-root"],
                options.with_recursive(true),
                |_, _| Ok(ControlFlow::Break(()))
            )
            .unwrap(),
        [TraversalCompletion::Stopped; 2]
    );
    client.remove_tree(&dir).unwrap();
}

fn file_helper_client() -> Nfs {
    file_helper_client_at("/")
}

fn file_helper_client_at(root: &str) -> Nfs {
    let version = vnfs::nfs::NfsVersion::try_from(
        std::env::var("VNFS_TEST_MINOR")
            .ok()
            .map(|v| v.parse().unwrap()),
    )
    .unwrap();
    Nfs::builder(test_host())
        .version(version)
        .root(root)
        .connect()
        .unwrap()
}

#[test]
fn create_dir_all_skips_existing_ancestors() {
    use vfsi_nfs::compound::thread_compound_stats;
    let dir = setup_dir("mkdir-ancestors");
    let fs = file_helper_client();
    let parent = format!("{dir}/a/b");
    fs.create_dir_all(&parent).unwrap();
    fs.create_dir_all(&parent).unwrap();
    let _ = thread_compound_stats();
    fs.mkdir(format!("{parent}/baseline")).unwrap();
    let baseline = thread_compound_stats().0;
    fs.create_dir_all(format!("{parent}/new")).unwrap();
    let actual = thread_compound_stats().0;
    assert!(
        actual > 0 && actual <= baseline,
        "create_dir_all={actual}, create_dir={baseline}"
    );
    // One missing parent costs a failed leaf mkdir, parent mkdir and leaf retry,
    // independent of how many ancestors already exist.
    fs.create_dir_all(format!("{parent}/new/missing/leaf"))
        .unwrap();
    let nested = thread_compound_stats().0;
    assert!(
        nested > 0 && nested <= 3 * baseline,
        "nested={nested}, baseline={baseline}"
    );
    fs.remove_tree(dir).unwrap();
}

#[test]
fn plural_file_helpers_preserve_native_batching() {
    use vfsi_nfs::compound::thread_compound_stats;
    use vnfs::files::{OpenFlags, OpenOp};
    let dir = setup_dir("plural-files");
    let fs = file_helper_client();
    let names = |prefix: &str| {
        (0..8)
            .map(|i| format!("{dir}/{prefix}{i}"))
            .collect::<Vec<_>>()
    };
    let paths = names("a");
    let baseline = names("b");
    fs.attrs(&dir).unwrap();
    for create in [true, false] {
        let flags = if create {
            OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE
        } else {
            OpenFlags::READ
        };
        let requests: Vec<_> = baseline
            .iter()
            .map(|path| OpenOp::new(path, flags))
            .collect();
        let _ = thread_compound_stats();
        let files = fs.vopen_ops(&requests).unwrap();
        let expected = thread_compound_stats().0;
        fs.vclose(files).unwrap();
        let _ = thread_compound_stats();
        let files = if create {
            fs.vcreate(&paths)
        } else {
            fs.vopen(&paths)
        }
        .unwrap();
        let actual = thread_compound_stats().0;
        fs.vclose(files).unwrap();
        assert!(
            actual > 0 && actual <= expected,
            "create={create}, helper={actual}, open_batch={expected}"
        );
    }
    let entries: Vec<_> = paths.iter().map(|p| (p, b"data")).collect();
    let _ = thread_compound_stats();
    fs.vwrite(&entries).unwrap();
    let write_count = thread_compound_stats().0;
    let writes = fs.vwrite_each(&entries).unwrap();
    assert!(writes.iter().all(Result::is_ok));
    let each_count = thread_compound_stats().0;
    assert!(each_count > 0 && each_count <= write_count);
    let expected = fs.vread(&paths).unwrap();
    let read_count = thread_compound_stats().0;
    let actual = fs
        .vread_each(&paths)
        .unwrap()
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(actual, expected);
    let each_count = thread_compound_stats().0;
    assert!(each_count > 0 && each_count <= read_count);
    let mixed = fs
        .vread_each(&[&paths[0], &format!("{dir}/absent"), &paths[1]])
        .unwrap();
    assert_eq!(mixed[0].as_deref().unwrap(), b"data");
    assert!(mixed[1].is_err());
    assert_eq!(mixed[2].as_deref().unwrap(), b"data");
    fs.remove_tree(dir).unwrap();
}

#[test]
fn application_collection_preserves_native_batching_and_root_groups() {
    use vnfs::directory::{Attributes, ListDirOptions};
    let dir = setup_dir("application_collection_batch");
    let client = Nfs::builder(test_host())
        .version(match std::env::var("VNFS_TEST_MINOR").as_deref() {
            Ok("1") => vnfs::nfs::NfsVersion::V4_1,
            Ok("2") => vnfs::nfs::NfsVersion::V4_2,
            _ => vnfs::nfs::NfsVersion::Auto,
        })
        .connect()
        .unwrap();
    let roots: Vec<_> = (0..10).map(|index| format!("{dir}/d{index}")).collect();
    client.vmkdir(&roots).unwrap();
    let files: Vec<_> = roots
        .iter()
        .map(|root| (format!("{root}/file"), b"data"))
        .collect();
    client.vwrite(&files).unwrap();
    let fields = Attributes::MODE | Attributes::SIZE;
    let _ = vfsi_nfs::compound::thread_compound_stats();
    let listings = client
        .vlist_with(&roots, ListDirOptions::new().with_fields(fields))
        .unwrap();
    let count = vfsi_nfs::compound::thread_compound_stats().0;
    assert!(
        count <= 6,
        "shallow collection lost batching: {count} compounds"
    );
    assert_eq!(listings.len(), roots.len());
    for (index, listing) in listings.iter().enumerate() {
        assert_eq!(listing.path, Path::new(&roots[index]));
        assert_eq!(listing.entries[0].attrs().len().unwrap(), 4);
    }
    let error = client
        .vlist_with(
            &roots,
            ListDirOptions::new()
                .with_fields(fields)
                .with_max_entries(5),
        )
        .unwrap_err();
    assert_eq!(test_native_code(error.cause()), libc::EFBIG as u32);
    let _ = vfsi_nfs::compound::thread_compound_stats();
    let tree = client
        .tree_with(&dir, ListDirOptions::new().with_fields(fields))
        .unwrap();
    let count = vfsi_nfs::compound::thread_compound_stats().0;
    assert_eq!(tree.len(), 11);
    assert!(
        count <= 9,
        "recursive collection lost native directory batching: {count}"
    );
    client.remove_tree(&dir).unwrap();
}

#[test]
fn whole_file_readv_honors_the_client_budget() {
    let dir = setup_dir("whole_file_readv_budget");
    let host = std::env::var("VNFS_TEST_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let version = match std::env::var("VNFS_TEST_MINOR").as_deref() {
        Ok("1") => vnfs::nfs::NfsVersion::V4_1,
        Ok("2") => vnfs::nfs::NfsVersion::V4_2,
        _ => vnfs::nfs::NfsVersion::Auto,
    };
    const BYTES: usize = 1024 * 1024 + 17;
    let client = Nfs::builder(host)
        .version(version)
        .limits(vnfs::files::ResourceLimits::new().with_max_read_bytes(BYTES))
        .connect()
        .unwrap();
    let path = format!("{dir}/file");
    let data = vec![b'x'; BYTES];
    client.write(&path, &data).unwrap();
    assert_eq!(
        client
            .vread_ops(
                [vnfs::files::ReadOp::whole(&path)],
                vnfs::files::ReadOptions::default()
            )
            .unwrap()[0]
            .data()
            .unwrap(),
        data
    );
    assert_eq!(
        client
            .vread_ops(
                [vnfs::files::ReadOp::whole(&path)],
                vnfs::files::ReadOptions::new()
                    .with_max_total_bytes(std::num::NonZeroUsize::new(BYTES - 1).unwrap())
            )
            .unwrap_err()
            .cause()
            .kind(),
        vnfs::error::ErrorKind::FileTooLarge
    );
    client.remove_tree(&dir).unwrap();
}

#[test]
fn rust_native_client_pool_uses_independent_sessions() {
    let dir = setup_dir("rust_native_client_pool");
    let host = std::env::var("VNFS_TEST_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let pool = Nfs::builder(host)
        .version(match std::env::var("VNFS_TEST_MINOR").as_deref() {
            Ok("1") => vnfs::nfs::NfsVersion::V4_1,
            Ok("2") => vnfs::nfs::NfsVersion::V4_2,
            _ => vnfs::nfs::NfsVersion::Auto,
        })
        .client_owner(b"vnfs-integration-pool".to_vec())
        .connect_pool(2)
        .unwrap();
    assert_eq!(pool.len(), 2);
    assert!(!pool.is_empty());
    assert!(pool.client(2).is_none());
    assert!(std::ptr::eq(pool.client(0).unwrap(), pool.next_client()));
    assert!(std::ptr::eq(pool.client(1).unwrap(), pool.next_client()));
    let first = pool.client(0).unwrap();
    let paths: Vec<_> = (0..2).map(|index| format!("{dir}/file-{index}")).collect();
    for path in &paths {
        let file = first
            .open_with(
                path,
                vnfs::files::OpenOptions::new()
                    .with_write(true)
                    .with_create(true)
                    .with_truncate(true),
            )
            .unwrap();
        first.std_io(&file).write_all(b"pool").unwrap();
        file.close().unwrap();
    }
    let threads: Vec<_> = paths
        .into_iter()
        .map(|path| {
            let client = pool.next_client().clone();
            std::thread::spawn(move || {
                let file = client.open(&path).unwrap();
                let mut bytes = [0; 4];
                assert_eq!(client.std_io(&file).read(&mut bytes).unwrap(), 4);
                assert_eq!(&bytes, b"pool");
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    first.remove_tree(&dir).unwrap();
}

fn test_host() -> String {
    std::env::var("VNFS_TEST_HOST").unwrap_or_else(|_| "127.0.0.1".into())
}

fn client() -> NfsVecFs {
    // CI servers normally register NFS with rpcbind. Local test daemons often
    // listen directly on 2049 without registration, so allow an explicit
    // endpoint (for example, `127.0.0.1:2049`) for those environments.
    let host = std::env::var("VNFS_TEST_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    match std::env::var("VNFS_TEST_MINOR").as_deref() {
        Ok("1") => NfsVecFs::connect_minor(&host, 1),
        Ok("2") => NfsVecFs::connect_minor(&host, 2),
        _ => NfsVecFs::connect(&host),
    }
    .expect("connect to local nfs server")
}

/// Unique export-relative prefix for this test-binary invocation. A caller can
/// provide a stable identifier for diagnostics; otherwise PID plus wall-clock
/// nanoseconds keeps concurrent and repeated runs disjoint.
fn test_run_prefix() -> &'static str {
    static PREFIX: OnceLock<String> = OnceLock::new();
    PREFIX.get_or_init(|| {
        let run_id = std::env::var("VNFS_TEST_RUN_ID").unwrap_or_else(|_| {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock before Unix epoch")
                .as_nanos();
            format!("{}-{nanos}", std::process::id())
        });
        assert!(
            !run_id.is_empty()
                && run_id.len() <= 128
                && run_id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'),
            "VNFS_TEST_RUN_ID must be 1-128 ASCII letters, digits, '-' or '_'"
        );
        let prefix = format!("/.vnfs-test-{run_id}");
        let mut c = client();
        c.ensure_dir_impl(Path::new(&prefix), 0o755)
            .expect("create per-run test prefix");
        prefix
    })
}

/// Unique working directory for one test inside this run's prefix.
fn workdir(name: &str) -> String {
    format!("{}/{}", test_run_prefix(), name)
}

/// Make sure the work directory exists (create ancestors, then itself).
fn setup_dir(name: &str) -> String {
    let dir = workdir(name);
    let c = client();
    let mut c = c;
    c.ensure_dir_impl(Path::new(&dir), 0o755)
        .expect("ensure_dir workdir");
    dir
}

#[test]
fn public_stream_cohorts_reduce_compounds_without_regressing_single_file_streams() {
    use vnfs::files::{StreamCompletion, StreamOptions};
    let dir = setup_dir("stream-cohorts");
    let telemetry = vnfs::nfs::Telemetry::default();
    let version = vnfs::nfs::NfsVersion::try_from(
        std::env::var("VNFS_TEST_MINOR")
            .ok()
            .map(|value| value.parse().unwrap()),
    )
    .unwrap();
    let fs = Nfs::builder(test_host())
        .version(version)
        .telemetry(telemetry.clone())
        .connect()
        .unwrap();
    for (count, size, chunk) in [
        (20, 4096, 4096),
        (20, 4096, 1024 * 1024),
        (1, 3 * 1024 * 1024 + 17, 1024 * 1024),
        (3, 3 * 1024 * 1024 + 17, 1024 * 1024),
    ] {
        let paths: Vec<_> = (0..count)
            .map(|index| format!("{dir}/{count}-{size}-{chunk}-{index}"))
            .collect();
        let payload = vec![42; size];
        fs.vwrite(
            &paths
                .iter()
                .map(|path| (path, payload.as_slice()))
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let options =
            StreamOptions::new().with_chunk_size(std::num::NonZeroUsize::new(chunk).unwrap());
        let mut sequential_calls = 0;
        let mut vector_calls = 0;
        let mut sequential_ns = 0;
        let mut vector_ns = 0;
        for round in 0..8 {
            for vector in if round % 2 == 0 {
                [false, true]
            } else {
                [true, false]
            } {
                let before = telemetry.snapshot().calls;
                let started = std::time::Instant::now();
                let mut lengths = vec![0; count];
                if vector {
                    let completions = fs
                        .vstream_with(&paths, options, |index, chunk| {
                            assert_eq!(chunk.offset, lengths[index] as u64);
                            assert!(chunk.data.iter().all(|&value| value == 42));
                            lengths[index] += chunk.data.len();
                            Ok(std::ops::ControlFlow::Continue(()))
                        })
                        .unwrap();
                    assert_eq!(completions, vec![StreamCompletion::Complete; count]);
                } else {
                    for (index, path) in paths.iter().enumerate() {
                        fs.stream_with(path, options, |chunk| {
                            assert_eq!(chunk.offset, lengths[index] as u64);
                            assert!(chunk.data.iter().all(|&value| value == 42));
                            lengths[index] += chunk.data.len();
                            Ok(std::ops::ControlFlow::Continue(()))
                        })
                        .unwrap();
                    }
                }
                let elapsed = started.elapsed().as_nanos();
                let calls = telemetry.snapshot().calls - before;
                assert_eq!(lengths, vec![size; count]);
                if vector {
                    vector_calls += calls;
                    vector_ns += elapsed;
                } else {
                    sequential_calls += calls;
                    sequential_ns += elapsed;
                }
            }
        }
        eprintln!(
            "stream count={count} size={size} chunk={chunk}: scalar={sequential_calls} compounds/{sequential_ns}ns vector={vector_calls} compounds/{vector_ns}ns"
        );
        if count == 1 {
            assert_eq!(vector_calls, sequential_calls);
        } else {
            assert!(
                vector_calls < sequential_calls,
                "cohorts must reduce real compounds"
            );
        }
    }
    fs.remove_tree(&dir).unwrap();
}

#[test]
fn public_writer_round_robin_batches_continuation_reads() {
    use std::num::NonZeroUsize;
    use vnfs::files::StreamOptions;
    use vnfs::helpers::{WriterCopyOptions, copy_to_writers};

    let dir = setup_dir("writer-round-robin");
    let telemetry = vnfs::nfs::Telemetry::default();
    let version = vnfs::nfs::NfsVersion::try_from(
        std::env::var("VNFS_TEST_MINOR")
            .ok()
            .map(|value| value.parse().unwrap()),
    )
    .unwrap();
    let fs = Nfs::builder(test_host())
        .version(version)
        .telemetry(telemetry.clone())
        .connect()
        .unwrap();
    let paths: Vec<_> = (0..4).map(|index| format!("{dir}/{index}")).collect();
    let payloads: Vec<_> = (0..4)
        .map(|index| vec![index as u8 + 1; 1024 * 1024 + 17])
        .collect();
    for (path, data) in paths.iter().zip(&payloads) {
        fs.write(path, data).unwrap();
    }
    let stream = StreamOptions::new().with_chunk_size(NonZeroUsize::new(64 * 1024).unwrap());
    let mut counts = Vec::new();
    for round_robin in [false, true] {
        let mut writers = vec![Vec::new(); paths.len()];
        let before = telemetry.snapshot().calls;
        let sizes = if round_robin {
            copy_to_writers(
                &fs,
                &paths,
                &mut writers,
                WriterCopyOptions::from(stream)
                    .with_round_robin(NonZeroUsize::new(128 * 1024).unwrap()),
            )
        } else {
            copy_to_writers(&fs, &paths, &mut writers, stream)
        }
        .unwrap();
        counts.push(telemetry.snapshot().calls - before);
        assert_eq!(sizes, vec![(1024 * 1024 + 17) as u64; paths.len()]);
        assert_eq!(writers, payloads);
    }
    assert!(
        counts[1] < counts[0],
        "round-robin must batch continuation reads: {counts:?}"
    );
    eprintln!(
        "writer copies: ordered={} compounds, round-robin={}",
        counts[0], counts[1]
    );
    fs.remove_tree(&dir).unwrap();
}

#[test]
fn public_stream_cohorts_follow_file_and_parent_symlinks() {
    use vnfs::files::{ResourceLimits, StreamCompletion, StreamOptions};
    let dir = setup_dir("stream-cohort-symlinks");
    let fs = Nfs::builder(test_host())
        .root(&dir)
        .version(
            vnfs::nfs::NfsVersion::try_from(
                std::env::var("VNFS_TEST_MINOR")
                    .ok()
                    .map(|v| v.parse().unwrap()),
            )
            .unwrap(),
        )
        .connect()
        .unwrap();
    fs.mkdir("/real").unwrap();
    fs.vwrite(&[
        ("/real/a", b"first-payload".as_slice()),
        ("/real/b", b"second".as_slice()),
    ])
    .unwrap();
    fs.symlink("real/a", "/leaf").unwrap();
    fs.symlink("leaf", "/chain").unwrap();
    fs.symlink("real", "/parent").unwrap();
    let regular = "/real/b";
    for chunk in [4, 1024 * 1024] {
        // Three handles per cohort, including a symlink in a later cohort.
        let fs = fs
            .clone()
            .with_limits(ResourceLimits::new().with_max_read_bytes(3 * chunk));
        let options =
            StreamOptions::new().with_chunk_size(std::num::NonZeroUsize::new(chunk).unwrap());
        for paths in [
            vec!["/leaf", regular],
            vec![regular, "/chain"],
            vec!["/parent/a", regular],
            vec![regular, "/parent/a"],
            vec!["/leaf", "/parent/a", "/chain"],
            vec![regular, regular, regular, "/parent/a", "/leaf"],
        ] {
            let mut expected = Vec::new();
            for path in &paths {
                let mut bytes = Vec::new();
                let completion = fs
                    .stream_with(path, options, |chunk| {
                        bytes.extend_from_slice(chunk.data);
                        Ok(std::ops::ControlFlow::Continue(()))
                    })
                    .unwrap();
                assert_eq!(completion, StreamCompletion::Complete);
                assert_eq!(
                    bytes,
                    if *path == regular {
                        b"second".as_slice()
                    } else {
                        b"first-payload".as_slice()
                    }
                );
                expected.push(bytes);
            }
            let mut actual = vec![Vec::new(); paths.len()];
            let mut last = 0;
            let completions = fs
                .vstream_with(&paths, options, |index, chunk| {
                    assert!(index >= last, "callbacks must retain input order");
                    last = index;
                    assert_eq!(chunk.offset, actual[index].len() as u64);
                    actual[index].extend_from_slice(chunk.data);
                    Ok(std::ops::ControlFlow::Continue(()))
                })
                .unwrap_or_else(|error| panic!("{paths:?}, chunk={chunk}: {error}"));
            assert_eq!(completions, vec![StreamCompletion::Complete; paths.len()]);
            assert_eq!(actual, expected);
        }
    }
    fs.remove_tree("/real").unwrap();
    fs.remove_file("/leaf").unwrap();
    fs.remove_file("/chain").unwrap();
    fs.remove_file("/parent").unwrap();
    Nfs::connect(test_host()).unwrap().remove_dir(&dir).unwrap();
}

#[test]
fn public_stream_cohorts_preserve_symlink_errors_and_early_stop() {
    use vnfs::files::{ResourceLimits, StreamCompletion, StreamOptions};
    let dir = setup_dir("stream-cohort-symlink-errors");
    let fs = Nfs::builder(test_host())
        .root(&dir)
        .version(
            vnfs::nfs::NfsVersion::try_from(
                std::env::var("VNFS_TEST_MINOR")
                    .ok()
                    .map(|v| v.parse().unwrap()),
            )
            .unwrap(),
        )
        .connect()
        .unwrap()
        .with_limits(ResourceLimits::new().with_max_read_bytes(12));
    fs.write("/regular", b"hello").unwrap();
    fs.symlink("missing", "/dangling").unwrap();
    fs.symlink("loop", "/loop").unwrap();
    let options = StreamOptions::new().with_chunk_size(std::num::NonZeroUsize::new(4).unwrap());
    for bad in ["/dangling", "/loop"] {
        let expected = fs
            .stream_with(bad, options, |_| panic!("invalid target"))
            .unwrap_err();
        for failing_index in [0, 1, 4] {
            let mut paths = vec!["/regular"; failing_index + 2];
            paths[failing_index] = bad;
            let mut actual = vec![Vec::new(); paths.len()];
            let outcomes = fs
                .vstream_each(&paths, options, |index, chunk| {
                    assert_ne!(index, failing_index);
                    assert_eq!(chunk.offset, actual[index].len() as u64);
                    actual[index].extend_from_slice(chunk.data);
                    Ok(std::ops::ControlFlow::Continue(()))
                })
                .unwrap();
            assert_eq!(outcomes.len(), paths.len());
            let error = outcomes[failing_index].as_ref().unwrap_err();

            assert_eq!(error.cause().kind(), expected.kind(), "{bad}: {error}");
            assert_eq!(
                vfsi_core::native_status(error.cause()),
                vfsi_core::native_status(&(expected)),
                "{bad}: {error}"
            );
            for (index, outcome) in outcomes.into_iter().enumerate() {
                if index == failing_index {
                    assert!(outcome.is_err());
                    assert!(actual[index].is_empty());
                } else {
                    assert_eq!(outcome.unwrap(), StreamCompletion::Complete);
                    assert_eq!(actual[index], b"hello");
                }
            }
        }
        let mut calls = 0;
        let result = fs
            .vstream_each(&["/regular", bad, "/regular"], options, |index, chunk| {
                calls += 1;
                assert_eq!(
                    (index, chunk.offset, chunk.data),
                    (0, 0, b"hell".as_slice())
                );
                Ok(std::ops::ControlFlow::Break(()))
            })
            .unwrap();
        assert_eq!(calls, 1);
        assert_eq!(result.len(), 3);
        assert_eq!(
            result[0].as_ref().unwrap(),
            &StreamCompletion::Stopped { next_offset: 4 }
        );
        assert!(
            result[1].is_err(),
            "early stop retains the already failed symlink OPEN"
        );
        assert_eq!(
            result[2].as_ref().unwrap(),
            &StreamCompletion::Stopped { next_offset: 0 }
        );
    }
    fs.remove_file("/regular").unwrap();
    fs.remove_file("/dangling").unwrap();
    fs.remove_file("/loop").unwrap();
    Nfs::connect(test_host()).unwrap().remove_dir(&dir).unwrap();
}

// ---------------------------------------------------------------------------
// init / deinit
// ---------------------------------------------------------------------------

#[test]
fn init_deinit() {
    // tc_init / tc_deinit: connect must succeed and drop must not panic; the
    // session cleanup (DESTROY_SESSION + DESTROY_CLIENTID) runs in Drop.
    let c = client();
    let cwd = c.getcwd();
    assert_eq!(cwd, Path::new("/"));
    drop(c);
}

#[test]
fn read_pool_streams_ordered_ranges_and_recovers_after_cancellation() {
    let dir = setup_dir("read_pool");
    let path = format!("{dir}/large.bin");
    let expected: Vec<u8> = (0usize..(3 * 1024 * 1024 + 173))
        .map(|index| (index.wrapping_mul(31) % 251) as u8)
        .collect();
    let version = vnfs::nfs::NfsVersion::try_from(
        std::env::var("VNFS_TEST_MINOR")
            .ok()
            .map(|value| value.parse().unwrap()),
    )
    .unwrap();
    let client = Nfs::builder(test_host())
        .version(version)
        .connect()
        .expect("connect NFS client");
    client.write(&path, &expected).expect("write fixture");

    let options = NfsReadPoolOptions::new()
        .with_worker_count(std::num::NonZeroUsize::new(3).expect("nonzero tuning value"))
        .with_chunk_size(std::num::NonZeroUsize::new(64 * 1024).expect("nonzero tuning value"))
        .with_max_in_flight(std::num::NonZeroUsize::new(5).expect("nonzero tuning value"))
        .with_max_buffered_bytes(5 * 64 * 1024);
    let mut pool = Nfs::builder(test_host())
        .version(version)
        .connect_read_pool(options)
        .expect("connect read pool");

    let mut actual = Vec::with_capacity(expected.len());
    let mut next_offset = 0u64;
    let completion = pool
        .read_stream(&path, |offset, data| {
            assert_eq!(offset, next_offset, "callbacks are delivered in order");
            next_offset += data.len() as u64;
            actual.extend_from_slice(data);
            Ok(std::ops::ControlFlow::Continue(()))
        })
        .expect("stream complete file");
    assert_eq!(completion, vnfs::files::StreamCompletion::Complete);
    assert_eq!(actual, expected);

    let mut callbacks = 0;
    let completion = pool
        .read_stream(&path, |_, _| {
            callbacks += 1;
            Ok(std::ops::ControlFlow::Break(()))
        })
        .expect("cancel stream");
    assert_eq!(
        completion,
        vnfs::files::StreamCompletion::Stopped {
            next_offset: 64 * 1024
        }
    );
    assert_eq!(callbacks, 1);

    let callback_panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = pool.read_stream(&path, |_, _| -> vnfs::IoResult<std::ops::ControlFlow<()>> {
            panic!("injected callback panic")
        });
    }));
    assert!(
        callback_panic.is_err(),
        "callback panic should resume to caller"
    );

    // Cancellation and callback unwinding must close worker descriptors and
    // leave the pool usable for another complete stream.
    let mut reread = Vec::with_capacity(expected.len());
    pool.read_stream(&path, |_, data| {
        reread.extend_from_slice(data);
        Ok(std::ops::ControlFlow::Continue(()))
    })
    .expect("reuse pool after cancellation");
    assert_eq!(reread, expected);
    client.remove_file(&path).expect("remove fixture");
}

// ---------------------------------------------------------------------------
// open / close
// ---------------------------------------------------------------------------

#[test]
fn open_by_path_and_close() {
    let dir = setup_dir("open_close");
    let f = format!("{}/f.txt", dir);
    let mut c = client();
    let tf = c
        .open_raw_impl(Path::new(&f), libc::O_CREAT | libc::O_RDWR, 0o644)
        .expect("open/create");
    assert!(tf.is_fd());
    c.close_impl(&tf).expect("close");
}

#[test]
fn open_excl_fails_if_exists() {
    let dir = setup_dir("open_excl");
    let f = format!("{}/exists.txt", dir);
    let mut c = client();
    let first = c
        .open_raw_impl(Path::new(&f), libc::O_CREAT | libc::O_WRONLY, 0o644)
        .unwrap();
    c.close_impl(&first).unwrap();
    let r = c.open_raw_impl(
        Path::new(&f),
        libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY,
        0o644,
    );
    // O_EXCL on an existing file must fail with NFS4ERR_EXIST (17), surfaced
    // directly by the structured error (no string parsing).
    match r {
        Err(e) => assert_eq!(
            test_native_code(&(e)),
            nfsstat4_NFS4ERR_EXIST,
            "got {:?}",
            e
        ),
        Ok(_) => panic!("O_EXCL on existing file must fail"),
    }
}

#[test]
fn open_excl_rejects_a_second_attempt_after_its_own_create() {
    let dir = setup_dir("open_excl_repeat");
    let f = format!("{}/created.txt", dir);
    let mut c = client();
    let first = c
        .open_raw_impl(
            Path::new(&f),
            libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY,
            0o600,
        )
        .expect("exclusive create");
    c.close_impl(&first).expect("close created file");
    assert_eq!(
        c.stat_impl(Path::new(&f)).unwrap().mode & 0o777,
        0o600,
        "exclusive creation mode was applied"
    );

    let error = c
        .open_raw_impl(
            Path::new(&f),
            libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY,
            0o600,
        )
        .expect_err("a new O_EXCL request must reject the file created earlier");
    assert_eq!(
        test_native_code(&(error)),
        nfsstat4_NFS4ERR_EXIST,
        "got {error:?}"
    );
    {
        let remove_roots: &[&std::path::Path] = &[Path::new(&dir)];
        vfsi_core::internal::collect_vec_result(
            c.remove_paths_impl(remove_roots, true),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .expect("remove fixture");
}

#[test]
fn openv_excl_rejects_a_second_entry_for_the_same_path() {
    let dir = setup_dir("openv_excl_duplicate");
    let f = format!("{}/created.txt", dir);
    let paths = [Path::new(&f), Path::new(&f)];
    let mut c = client();
    let flags = libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY;
    let error =
        vfsi_sync::backend::helpers::open_raw_batch(&mut c, &paths, &[flags; 2], &[0o600; 2])
            .expect_err("the second exclusive create must fail");
    assert_eq!(error.index(), Some(1), "got {error:?}");
    assert_eq!(
        test_native_code(error.cause()),
        nfsstat4_NFS4ERR_EXIST,
        "got {error:?}"
    );
    assert!(c.exists_impl(Path::new(&f)).expect("stat created prefix"));
    assert_eq!(
        c.stat_impl(Path::new(&f)).unwrap().mode & 0o777,
        0o600,
        "mode was applied after the OPEN compound"
    );
    {
        let remove_roots: &[&std::path::Path] = &[Path::new(&dir)];
        vfsi_core::internal::collect_vec_result(
            c.remove_paths_impl(remove_roots, true),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .expect("remove fixture");
}

#[test]
fn openv_closev() {
    let dir = setup_dir("openv");
    let paths = [
        format!("{}/a.txt", dir),
        format!("{}/b.txt", dir),
        format!("{}/c.txt", dir),
    ];
    let refs: Vec<&Path> = paths.iter().map(Path::new).collect();
    let mut c = client();
    let files = c
        .vopen_raw_simple_impl(&refs, libc::O_CREAT | libc::O_RDWR, 0o644)
        .expect("openv_simple");
    assert_eq!(files.len(), 3);
    assert!(
        c.vclose_impl(&files)
            .expect("closev")
            .into_iter()
            .all(|result| result.is_ok())
    );
}

#[test]
fn openv_append_writes_at_end() {
    let dir = setup_dir("openv_append");
    let paths = [
        format!("{}/a.txt", dir),
        format!("{}/b.txt", dir),
        format!("{}/c.txt", dir),
    ];
    let refs: Vec<&Path> = paths.iter().map(Path::new).collect();
    let mut c = client();
    let files = c
        .vopen_raw_simple_impl(&refs, libc::O_CREAT | libc::O_RDWR | libc::O_APPEND, 0o644)
        .expect("openv_simple append");
    for f in &files {
        c.vwrite_impl(&borrow_writes(&[WriteOp::new(
            f.clone(),
            VfOffset::At(0),
            b"ab".to_vec(),
        )]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
        c.vwrite_impl(&borrow_writes(&[WriteOp::new(
            f.clone(),
            VfOffset::At(0),
            b"cd".to_vec(),
        )]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    }
    assert!(
        c.vclose_impl(&files)
            .expect("closev")
            .into_iter()
            .all(|result| result.is_ok())
    );
    for p in &paths {
        assert_eq!(
            c.stat_impl(Path::new(p)).unwrap().size,
            4,
            "append via openv"
        );
        assert_eq!(
            c.read_raw_impl(&FileOperand::from_path(p), 0, 4).unwrap(),
            b"abcd"
        );
    }
}

// ---------------------------------------------------------------------------
// chdir / getcwd
// ---------------------------------------------------------------------------

#[test]
fn chdir_getcwd() {
    let dir = setup_dir("chdir");
    let mut c = client();
    assert_eq!(c.getcwd(), Path::new("/"));
    c.chdir(Path::new(&dir)).expect("chdir");
    assert_eq!(c.getcwd(), Path::new(&dir));

    // Relative resolution now happens against the new cwd.
    c.mkdir_raw_impl(Path::new("rel"), 0o755)
        .expect("mkdir relative");
    let st = c
        .stat_impl(Path::new("/"))
        .expect("stat export root via absolute path");
    assert_eq!(st.ftype, VfType::Directory, "root is a directory");
}

// ---------------------------------------------------------------------------
// readv / writev
// ---------------------------------------------------------------------------

#[test]
fn non_utf8_filenames_roundtrip() {
    let dir = setup_dir("non_utf8");
    let mut c = client();
    let raw = b"n\xffb";
    let child =
        PathBuf::from(dir.clone()).join(PathBuf::from(std::ffi::OsString::from_vec(raw.to_vec())));
    write_file(&mut c, &child, b"data");
    assert_eq!(read_all(&mut c, &child), b"data");
    let entries = c
        .listdir_impl(Path::new(&dir), AttrMask::stat(), 0, false)
        .unwrap();
    assert_eq!(entries.len(), 1);
    let name = entries[0].file.path().unwrap().file_name().unwrap();
    assert_eq!(name.as_bytes(), raw);
}

#[test]
fn readv_eof() {
    let dir = setup_dir("readv_eof");
    let f = format!("{}/short.txt", dir);
    let mut c = client();
    let payload = b"abcdefghij".to_vec();
    c.vwrite_impl(&borrow_writes(&[WriteOp::from_path(
        &f,
        VfOffset::At(0),
        payload.clone(),
    )
    .with_creation()]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();

    // Ask for more than exists: must not fail and must hit EOF.
    let r = &c
        .vread_impl(&[ReadOp::from_path(&f, VfOffset::At(0), 100)])
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .expect("readv")[0];
    assert_eq!(r.data.len(), payload.len());
    assert!(r.eof, "short read must set eof");

    // A zero-length request conveys no EOF information, even at the file end.
    let zero = ReadOp::from_path(&f, VfOffset::At(payload.len() as u64), 0);
    let empty = c.vread_impl(&[zero]).unwrap().pop().unwrap().unwrap();
    assert!(empty.data.is_empty());
    assert!(!empty.eof);

    let fd = c.open_raw_impl(Path::new(&f), libc::O_RDONLY, 0).unwrap();
    let zero = ReadOp::at(fd.clone(), payload.len() as u64, 0);
    let buffered = c
        .vread_into_impl(&[zero], &mut [&mut []])
        .unwrap()
        .pop()
        .unwrap()
        .unwrap();
    assert_eq!(buffered.bytes_read, 0);
    assert!(!buffered.eof);
    c.close_impl(&fd).unwrap();
}

// ---------------------------------------------------------------------------
// getattrs / stat / lstat / fstat / exists
// ---------------------------------------------------------------------------

fn make_file(path: &str, content: &[u8]) -> NfsVecFs {
    let mut c = client();
    c.vwrite_impl(&borrow_writes(&[WriteOp::from_path(
        path,
        VfOffset::At(0),
        content.to_vec(),
    )
    .with_creation()]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    c
}

#[cfg(feature = "test-faults")]
#[test]
fn recursive_remove_finishes_each_root_before_starting_the_next() {
    use vnfs::directory::{RemoveMode, RemoveOptions};
    let dir = setup_dir("remove_root_order");
    let fs = file_helper_client();
    let paths = [format!("{dir}/first"), format!("{dir}/second")];
    fs.vmkdir(&paths).unwrap();
    fs.write(format!("{}/child", paths[0]), b"payload").unwrap();
    let mut backend = client();
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::BeforeRemoveChunk {
            first_name: b"second".to_vec(),
        },
        vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Other,
            "second root unavailable",
        ),
    ));
    backend.set_fault_injector(script.clone());
    let results = backend
        .remove_paths_with_options_impl(
            &paths.each_ref().map(Path::new),
            RemoveMode::Tree,
            RemoveOptions::default(),
        )
        .unwrap();
    assert!(script.is_consumed());
    assert_eq!(results.len(), 2);
    assert!(results[0].is_ok(), "{results:?}");
    assert_eq!(
        results[1].as_ref().unwrap_err().state(),
        vfsi_core::FailureState::NotAttempted
    );
    assert_eq!(
        fs.attrs(&paths[0]).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    assert!(fs.attrs(&paths[1]).unwrap().is_dir());
    fs.remove_tree(dir).unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn recursive_remove_scopes_exhausted_names_to_one_root() {
    use vnfs::directory::{RemoveMode, RemoveOptions};
    let dir = setup_dir("remove_retry_scope");
    let fs = file_helper_client();
    let child = format!("{dir}/child");
    fs.write(&child, b"payload").unwrap();
    let mut backend = client();
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::BeforeRemoveChunk {
            first_name: b"child".to_vec(),
        },
        vfsi_core::internal::errors::from_status(vfsi_core::StatusCode::Nfs(
            nfsv41_sys::nfsstat4_NFS4ERR_DELAY,
        )),
    ));
    backend.set_fault_injector(script.clone());
    let results = backend
        .remove_paths_with_options_impl(
            &[Path::new(&dir); 2],
            RemoveMode::Contents,
            RemoveOptions::new()
                .with_retries(0)
                .with_continue_on_error(true),
        )
        .unwrap();
    assert!(script.is_consumed());
    assert!(
        matches!(results.as_slice(), [Err(_), Ok(())]),
        "{results:?}"
    );
    assert!(fs.list(&dir).unwrap().is_empty());
    fs.remove_dir(dir).unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn remove_aborts_before_mutation_on_trailing_slash_lookup_loss() {
    use vnfs::directory::{RemoveMode, RemoveOptions};
    let dir = setup_dir("remove_slash_loss");
    let fs = file_helper_client();
    let paths = [format!("{dir}/first"), format!("{dir}/second/")];
    fs.vmkdir(&paths).unwrap();
    let mut backend = client();
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::AfterLookupChunkReply { first: 0 },
        vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Other,
            "lost directory lookup",
        ),
    ));
    backend.set_fault_injector(script.clone());
    let results = backend
        .remove_paths_with_options_impl(
            &paths.each_ref().map(Path::new),
            RemoveMode::Entry,
            RemoveOptions::default(),
        )
        .unwrap();
    assert!(script.is_consumed());
    assert_eq!(results.len(), 2);
    for (result, path) in results.into_iter().zip(paths) {
        let error = result.unwrap_err();
        assert_eq!(error.state(), vfsi_core::FailureState::NotAttempted);
        assert!(vfsi_core::transport_kind(error.cause()).is_some());
        assert!(fs.attrs(path).unwrap().is_dir());
    }
    fs.remove_tree(dir).unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn oversized_remove_preserves_siblings_and_stops_after_lost_reply() {
    use vnfs::directory::{RemoveMode, RemoveOptions};
    let dir = setup_dir("oversized_remove");
    let fs = file_helper_client();
    let deep = format!("{dir}/a/b/c/d/e/f/g/h/i/j");
    let paths = [
        format!("{dir}/first"),
        format!("{deep}/child"),
        format!("{dir}/last"),
    ];
    for path in &paths {
        fs.create_dir_all(path).unwrap();
    }
    let mut backend = client();
    backend.test_limit_compound_operations(8);
    let outcomes = backend
        .remove_paths_with_options_impl(
            &paths.each_ref().map(Path::new),
            RemoveMode::Directory,
            RemoveOptions::default(),
        )
        .unwrap();
    assert_eq!(outcomes.len(), 3);
    assert!(outcomes.iter().all(Result::is_ok), "{outcomes:?}");
    for path in &paths {
        assert_eq!(
            fs.attrs(path).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
    }

    let paths = [format!("{deep}/b/one"), format!("{deep}/a/two")];
    for path in &paths {
        fs.create_dir_all(path).unwrap();
    }
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::AfterRemoveCompoundReply { first: 0 },
        vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Other,
            "lost removal reply",
        ),
    ));
    backend.set_fault_injector(script.clone());
    let outcomes = backend
        .remove_paths_with_options_impl(
            &paths.each_ref().map(Path::new),
            RemoveMode::Entry,
            RemoveOptions::default(),
        )
        .unwrap();
    assert!(script.is_consumed());
    assert_eq!(
        outcomes[0].as_ref().unwrap_err().state(),
        vfsi_core::FailureState::Unknown
    );
    assert_eq!(
        outcomes[1].as_ref().unwrap_err().state(),
        vfsi_core::FailureState::NotAttempted
    );
    assert!(fs.attrs(&paths[1]).unwrap().is_dir());
    fs.remove_tree(dir).unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn oversized_rename_preserves_chained_dependencies() {
    let dir = setup_dir("oversized_rename");
    let fs = file_helper_client();
    let deep = format!("{dir}/a/b/c/d/e/f/g/h/i/j");
    fs.create_dir_all(&deep).unwrap();
    for limit in [8, 12] {
        let mut backend = client();
        backend.test_limit_compound_operations(limit);
        let paths = [
            format!("{deep}/source"),
            format!("{dir}/middle"),
            format!("{dir}/last"),
        ];
        fs.write(&paths[0], b"original").unwrap();
        let pairs = paths
            .windows(2)
            .map(|pair| {
                (
                    FileOperand::from_path(&pair[0]),
                    FileOperand::from_path(&pair[1]),
                )
            })
            .collect::<Vec<_>>();
        let results = backend.vrename_impl(&pairs).unwrap();
        assert_eq!(results.len(), 2);
        assert!(results.iter().all(Result::is_ok), "{results:?}");
        assert_eq!(fs.read(&paths[2]).unwrap(), b"original");
        fs.remove_file(&paths[2]).unwrap();
    }
    fs.remove_tree(dir).unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn oversized_setattr_keeps_shallow_siblings() {
    let dir = setup_dir("oversized_setattr");
    let fs = file_helper_client();
    let deep = format!("{dir}/a/b/c/d/e/f/g/h/i/j");
    fs.create_dir_all(&deep).unwrap();
    let paths = [
        format!("{dir}/first"),
        format!("{deep}/child"),
        format!("{dir}/last"),
    ];
    let mut backend = client();
    backend.test_limit_compound_operations(8);
    let updates = paths.each_ref().map(|path| {
        fs.write(path, b"data").unwrap();
        VfAttrs {
            file: FileOperand::from_path(path),
            masks: AttrMask::MODE,
            mode: 0o640,
            ..VfAttrs::default()
        }
    });
    let results = backend.vsetattrs_raw_impl(&updates).unwrap();
    assert_eq!(results.len(), paths.len());
    assert!(results.iter().all(Result::is_ok), "{results:?}");
    for path in paths {
        assert_eq!(fs.attrs(path).unwrap().mode().unwrap() & 0o777, 0o640);
    }
    fs.remove_tree(dir).unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn oversized_getattr_keeps_independent_shallow_siblings() {
    let dir = setup_dir("oversized_getattr");
    let fs = file_helper_client();
    let deep = format!("{dir}/a/b/c/d/e/f/g/h/i/j");
    fs.create_dir_all(&deep).unwrap();
    let mut c = client();
    c.test_limit_compound_operations(8);
    for paths in [[&deep, &dir, &dir], [&dir, &deep, &dir]] {
        let mut attrs = paths.map(|path| VfAttrs {
            file: FileOperand::from_path(path),
            masks: AttrMask::MODE,
            ..VfAttrs::default()
        });
        let results = c.vgetattrs_impl(&mut attrs).unwrap();
        assert_eq!(results.len(), paths.len());
        assert!(results.iter().all(Result::is_ok), "{results:?}");
        assert!(attrs.iter().all(|attr| attr.ftype == VfType::Directory));
    }
    fs.remove_tree(dir).unwrap();
}

#[test]
fn getattrsv() {
    let dir = setup_dir("getattrsv");
    let mut c = client();
    let mut attrs = Vec::new();
    for name in ["g0", "g1", "g2"] {
        let f = format!("{}/{}.txt", dir, name);
        c.vwrite_impl(&borrow_writes(&[WriteOp::from_path(
            &f,
            VfOffset::At(0),
            vec![b'x'; 3],
        )
        .with_creation()]))
            .map_err(vfsi_core::IndexedError::unattributed)
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
            })
            .unwrap();
        attrs.push(VfAttrs {
            file: FileOperand::from_path(&f),
            masks: AttrMask::MODE | AttrMask::SIZE | AttrMask::NLINK | AttrMask::FILEID,
            ..VfAttrs::default()
        });
    }
    c.vgetattrs_impl(&mut attrs).expect("getattrsv");
    for a in &attrs {
        assert_eq!(a.size, 3);
        assert!(a.fileid != 0);
    }
}

// ---------------------------------------------------------------------------
// setattrs / lsetattrs
// ---------------------------------------------------------------------------

#[test]
fn setattrsv_mode() {
    let dir = setup_dir("setattrs");
    let f = format!("{}/perm.txt", dir);
    let mut c = make_file(&f, b"data");
    c.vsetattrs_raw_impl(&[VfAttrs {
        file: FileOperand::from_path(&f),
        masks: AttrMask::MODE,
        mode: 0o600,
        ..VfAttrs::default()
    }])
    .expect("setattrsv");
    let st = c.stat_impl(Path::new(&f)).expect("stat");
    assert_eq!(st.mode & 0o777, 0o600);
}

#[test]
fn lsetattrsv() {
    let dir = setup_dir("lsetattrs");
    let f = format!("{}/l.txt", dir);
    let mut c = make_file(&f, b"data");
    c.vsetattrs_raw_nofollow_impl(&[VfAttrs {
        file: FileOperand::from_path(&f),
        masks: AttrMask::MODE,
        mode: 0o640,
        ..VfAttrs::default()
    }])
    .expect("lsetattrsv");
    assert_eq!(c.stat_impl(Path::new(&f)).unwrap().mode & 0o777, 0o640);
}

#[test]
fn setattr_following_symlink_changes_target_timestamp_only() {
    let dir = setup_dir("setattr-follow-symlink-mtime");
    let target = format!("{dir}/target");
    let link = format!("{dir}/link");
    let mut c = client();
    write_file(&mut c, Path::new(&target), b"target");
    c.symlink_raw_impl(Path::new("target"), Path::new(&link))
        .unwrap();

    let read_mtime = |c: &mut NfsVecFs, path: &str, follow: bool| {
        let mut attrs = [VfAttrs {
            file: FileOperand::from_path(path),
            masks: AttrMask::MTIME,
            ..VfAttrs::default()
        }];
        if follow {
            c.vgetattrs_impl(&mut attrs).unwrap();
        } else {
            c.vgetattrs_nofollow_impl(&mut attrs).unwrap();
        }
        assert!(attrs[0].returned.contains(AttrMask::MTIME));
        attrs.into_iter().next().unwrap()
    };
    let link_before = read_mtime(&mut c, &link, false);
    let requested_sec = link_before.mtime_sec + 10_000;
    let requested_nsec = 123_456_789;
    c.vsetattrs_raw_impl(&[VfAttrs {
        file: FileOperand::from_path(&link),
        masks: AttrMask::MTIME,
        mtime_sec: requested_sec,
        mtime_nsec: requested_nsec,
        ..VfAttrs::default()
    }])
    .unwrap();

    let target_after = read_mtime(&mut c, &target, true);
    let link_after = read_mtime(&mut c, &link, false);
    assert_eq!(target_after.mtime_sec, requested_sec);
    assert_eq!(target_after.mtime_nsec, requested_nsec);
    assert_eq!(
        (link_after.mtime_sec, link_after.mtime_nsec),
        (link_before.mtime_sec, link_before.mtime_nsec),
        "following a symlink must not update the link object's timestamp"
    );
}

// ---------------------------------------------------------------------------
// listdir
// ---------------------------------------------------------------------------

#[test]
fn listdir_recursive() {
    let dir = setup_dir("listdir_rec");
    let mut c = client();
    c.ensure_dir_impl(Path::new(&format!("{}/d1/d2", dir)), 0o755)
        .unwrap();
    for f in [format!("{}/top.txt", dir), format!("{}/d1/deep.txt", dir)] {
        c.vwrite_impl(&borrow_writes(&[WriteOp::from_path(
            &f,
            VfOffset::At(0),
            b"ok".to_vec(),
        )
        .with_creation()]))
            .map_err(vfsi_core::IndexedError::unattributed)
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
            })
            .unwrap();
    }
    let contents = c
        .listdir_impl(Path::new(&dir), AttrMask::default(), 0, true)
        .expect("listdir recursive");
    let joined: Vec<String> = contents
        .iter()
        .map(|a| a.file.path().unwrap().to_string_lossy().to_string())
        .collect();
    assert!(
        joined.iter().any(|p| p.ends_with("deep.txt")),
        "recursive listing finds deep.txt: {:?}",
        joined
    );
    assert!(joined.iter().any(|p| p.ends_with("top.txt")));
}

#[test]
fn bounded_walk_limits_nfs_accumulation() {
    use vnfs::directory::ListDirOptions;

    let dir = setup_dir("bounded_walk");
    let mut c = client();
    c.ensure_dir_impl(Path::new(&format!("{}/d1/d2", dir)), 0o755)
        .unwrap();
    let one = format!("{}/one", dir);
    c.vwrite_impl(&borrow_writes(&[WriteOp::from_path(
        &one,
        VfOffset::At(0),
        Vec::new(),
    )
    .with_creation()]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();

    let error = c
        .walk_with_options_impl(
            Path::new(&dir),
            AttrMask::stat(),
            ListDirOptions::new()
                .with_recursive(true)
                .with_max_entries(1),
            &mut |_, _| {},
        )
        .unwrap_err();
    assert_eq!(test_native_code(&(error)), libc::EFBIG as u32);

    let error = c
        .walk_with_options_impl(
            Path::new(&dir),
            AttrMask::stat(),
            ListDirOptions::new()
                .with_recursive(true)
                .with_max_depth(vfsi_core::api::DepthLimit::new(0).expect("finite depth")),
            &mut |_, _| {},
        )
        .unwrap_err();
    assert_eq!(test_native_code(&(error)), libc::EFBIG as u32);

    let walked = c
        .walk_with_options_impl(
            Path::new(&dir),
            AttrMask::stat(),
            ListDirOptions::new()
                .with_recursive(true)
                .with_max_entries(16)
                .with_max_path_bytes(4096)
                .with_max_depth(vfsi_core::api::DepthLimit::new(4).expect("finite depth")),
            &mut |_, entries| entries.sort_by(|a, b| a.file.path().cmp(&b.file.path())),
        )
        .unwrap();
    assert_eq!(walked.len(), 3);
}

// ---------------------------------------------------------------------------
// rename
// ---------------------------------------------------------------------------

#[test]
fn renamev() {
    let dir = setup_dir("rename");
    let f = format!("{}/old.txt", dir);
    let g = format!("{}/new.txt", dir);
    let mut c = make_file(&f, b"rename me");
    let pairs = [(FileOperand::from_path(&f), FileOperand::from_path(&g))];
    {
        let rename_pairs = &pairs;
        vfsi_core::internal::collect_vec_result(c.vrename_impl(rename_pairs), rename_pairs.len())
            .map(|_| ())
    }
    .expect("renamev");
    assert!(!c.exists_impl(Path::new(&f)).unwrap(), "old name gone");
    assert!(c.exists_impl(Path::new(&g)).unwrap(), "new name present");
    assert_eq!(c.stat_impl(Path::new(&g)).unwrap().size, 9);
}

// ---------------------------------------------------------------------------
// remove / unlink
// ---------------------------------------------------------------------------

#[test]
fn unlink_and_exists() {
    let dir = setup_dir("unlink");
    let f = format!("{}/u.txt", dir);
    let mut c = make_file(&f, b"bye");
    assert!(c.exists_impl(Path::new(&f)).unwrap());
    c.unlink_impl(Path::new(&f)).expect("unlink");
    assert!(!c.exists_impl(Path::new(&f)).unwrap());
}

#[test]
fn unlinkv() {
    let dir = setup_dir("unlinkv");
    let mut c = client();
    let files = [
        format!("{}/u1", dir),
        format!("{}/u2", dir),
        format!("{}/u3", dir),
    ];
    let refs: Vec<&Path> = files.iter().map(Path::new).collect();
    for f in &files {
        c.vwrite_impl(&borrow_writes(&[WriteOp::from_path(
            f,
            VfOffset::At(0),
            b"z".to_vec(),
        )
        .with_creation()]))
            .map_err(vfsi_core::IndexedError::unattributed)
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
            })
            .unwrap();
    }
    c.vunlink_impl(&refs).expect("unlinkv");
    for f in &files {
        assert!(!c.exists_impl(Path::new(f)).unwrap());
    }
}

#[test]
fn removev() {
    let dir = setup_dir("removev");
    let mut c = client();
    let f = format!("{}/rv.txt", dir);
    c.vwrite_impl(&borrow_writes(&[WriteOp::from_path(
        &f,
        VfOffset::At(0),
        b"r".to_vec(),
    )
    .with_creation()]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    {
        let remove_files = &[FileOperand::from_path(&f)];
        vfsi_core::internal::collect_vec_result(c.vremove_impl(remove_files), remove_files.len())
            .map(|_| ())
    }
    .expect("removev");
    assert!(!c.exists_impl(Path::new(&f)).unwrap());
}

// ---------------------------------------------------------------------------
// mkdir
// ---------------------------------------------------------------------------

#[test]
fn mkdirv() {
    let dir = setup_dir("mkdirv");
    let d = format!("{}/nd", dir);
    let mut c = client();
    c.vmkdir_impl(&[VfAttrs {
        file: FileOperand::from_path(&d),
        masks: AttrMask::MODE,
        mode: 0o750,
        ..VfAttrs::default()
    }])
    .map_err(vfsi_core::IndexedError::unattributed)
    .and_then(|outcomes| {
        let count = outcomes.len();
        vfsi_core::internal::collect_vec_result(Ok(outcomes), count).map(|_| ())
    })
    .expect("mkdirv");
    let st = c.stat_impl(Path::new(&d)).expect("stat dir");
    assert_eq!(st.ftype, VfType::Directory, "NF4DIR");
    assert_eq!(st.mode & 0o777, 0o750);
}

#[test]
fn mkdir() {
    let dir = setup_dir("mkdir");
    let d = format!("{}/simple", dir);
    let mut c = client();
    c.mkdir_raw_impl(Path::new(&d), 0o755).expect("mkdir");
    assert!(c.exists_impl(Path::new(&d)).unwrap());
}

// ---------------------------------------------------------------------------
// symlink / readlink
// ---------------------------------------------------------------------------

#[test]
fn symlink_readlink() {
    let dir = setup_dir("symlink");
    let target = format!("{}/real.txt", dir);
    let link = format!("{}/link.txt", dir);
    let mut c = make_file(&target, b"real content");
    c.symlink_raw_impl(Path::new(&target), Path::new(&link))
        .expect("symlink");
    let got = c.readlink_raw_impl(Path::new(&link)).expect("readlink");
    assert_eq!(String::from_utf8_lossy(&got), target);
}

#[test]
fn symlinkv_readlinkv() {
    let dir = setup_dir("symlinkv");
    let mut c = client();
    let olds: Vec<String> = (0..2).map(|i| format!("{}/src{}", dir, i)).collect();
    let news: Vec<String> = (0..2).map(|i| format!("{}/ln{}", dir, i)).collect();
    let old_refs: Vec<&Path> = olds.iter().map(Path::new).collect();
    let new_refs: Vec<&Path> = news.iter().map(Path::new).collect();
    c.vsymlink_impl(&old_refs, &new_refs)
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_core::internal::collect_vec_result(Ok(outcomes), count).map(|_| ())
        })
        .expect("symlinkv");
    let targets =
        vfsi_core::internal::collect_vec_result(c.vreadlink_impl(&new_refs), new_refs.len())
            .expect("readlinkv");
    for (t, o) in targets.iter().zip(&olds) {
        assert_eq!(String::from_utf8_lossy(t), *o);
    }
}

#[test]
fn intermediate_symlink_components_followed() {
    let dir = setup_dir("intermediate_link");
    let mut c = client();
    c.mkdir_raw_impl(Path::new(&format!("{}/realdir", dir)), 0o755)
        .unwrap();
    write_file(&mut c, Path::new(&format!("{}/realdir/file", dir)), b"data");
    c.symlink_raw_impl(Path::new("realdir"), Path::new(&format!("{}/dirlink", dir)))
        .unwrap();

    let st = c
        .stat_impl(Path::new(&format!("{}/dirlink/file", dir)))
        .unwrap();
    assert_eq!(st.ftype, VfType::Regular);
    assert_eq!(st.size, 4);
    assert_eq!(
        read_all(&mut c, Path::new(&format!("{}/dirlink/file", dir))),
        b"data"
    );

    // Path-based operations (unlink) resolve through the intermediate link.
    let f = format!("{}/dirlink/other", dir);
    write_file(&mut c, Path::new(&f), b"x");
    c.unlink_impl(Path::new(&f)).unwrap();
    assert!(!c.exists_impl(Path::new(&f)).unwrap());

    // lstat of a path under the link still reports the final object.
    assert_eq!(
        c.lstat_impl(Path::new(&format!("{}/dirlink/file", dir)))
            .unwrap()
            .ftype,
        VfType::Regular
    );
}

#[test]
fn path_readv_is_batched() {
    let dir = setup_dir("path_batch");
    let mut c = client();
    let paths: Vec<String> = (0..5)
        .map(|i| {
            let p = format!("{}/f{}", dir, i);
            write_file(&mut c, Path::new(&p), b"x");
            p
        })
        .collect();
    let _ = vfsi_nfs::compound::thread_compound_stats(); // reset counters
    let ops: Vec<ReadOp> = paths
        .iter()
        .map(|p| ReadOp::at(FileOperand::from_path(p), 0, 1))
        .collect();
    let res = c
        .vread_impl(&ops)
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    assert_eq!(res.len(), 5);
    let compounds = vfsi_nfs::compound::thread_compound_stats().0;
    // Batching must beat the per-op open+read+close round trips.
    assert!(
        compounds < 3 * paths.len() as u64,
        "path readv used {} compounds for {} reads",
        compounds,
        paths.len()
    );
}

#[test]
fn writev_path_is_one_compound_per_dir() {
    let dir = setup_dir("writev1");
    let mut c = client();
    let paths: Vec<String> = (0..5).map(|i| format!("{}/f{}", dir, i)).collect();
    let _ = vfsi_nfs::compound::thread_compound_stats(); // reset counters
    let ops: Vec<WriteOp> = paths
        .iter()
        .map(|p| WriteOp::at(FileOperand::from_path(p), 0, b"x".to_vec()).with_creation())
        .collect();
    let res = c
        .vwrite_impl(&borrow_writes(&ops))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    assert_eq!(res.len(), 5);
    let compounds = vfsi_nfs::compound::thread_compound_stats().0;
    assert_eq!(
        compounds, 1,
        "path writev of N files in one dir must be a single compound, got {}",
        compounds
    );
}

#[test]
fn readv_path_is_one_compound_per_dir() {
    let dir = setup_dir("readv1");
    let mut c = client();
    let paths: Vec<String> = (0..5).map(|i| format!("{}/f{}", dir, i)).collect();
    write_file(&mut c, Path::new(&paths[0]), b"hello world");
    let payloads: Vec<Vec<u8>> = paths
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let data = format!("data-{}", i).into_bytes();
            write_file(&mut c, Path::new(p), &data);
            data
        })
        .collect();
    let _ = vfsi_nfs::compound::thread_compound_stats(); // reset counters
    let ops: Vec<ReadOp> = paths
        .iter()
        .zip(&payloads)
        .map(|(p, d)| ReadOp::at(FileOperand::from_path(p), 0, d.len()))
        .collect();
    let res = c
        .vread_impl(&ops)
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    assert_eq!(res.len(), 5);
    let compounds = vfsi_nfs::compound::thread_compound_stats().0;
    assert_eq!(
        compounds, 1,
        "path readv of N files in one dir must be a single compound, got {}",
        compounds
    );
    for (r, d) in res.iter().zip(&payloads) {
        assert_eq!(&r.data, d);
    }
}

#[test]
fn writev_path_openwrite_form_is_two_compounds() {
    // The portable fallback: one open+write compound, one close compound.
    let dir = setup_dir("writev2");
    let mut c = client();
    c.set_merged_mode("openwrite");
    let paths: Vec<String> = (0..5).map(|i| format!("{}/f{}", dir, i)).collect();
    let payloads: Vec<Vec<u8>> = (0..5).map(|i| format!("data-{}", i).into_bytes()).collect();
    let _ = vfsi_nfs::compound::thread_compound_stats(); // reset counters
    let ops: Vec<WriteOp> = paths
        .iter()
        .zip(&payloads)
        .map(|(p, d)| WriteOp::at(FileOperand::from_path(p), 0, d.clone()).with_creation())
        .collect();
    let res = c
        .vwrite_impl(&borrow_writes(&ops))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    assert_eq!(res.len(), 5);
    let compounds = vfsi_nfs::compound::thread_compound_stats().0;
    assert_eq!(
        compounds, 2,
        "openwrite form must use 2 compounds, got {}",
        compounds
    );
    // Data round-trips.
    let back = c
        .vread_impl(
            &paths
                .iter()
                .zip(&payloads)
                .map(|(p, d)| ReadOp::at(FileOperand::from_path(p), 0, d.len()))
                .collect::<Vec<_>>(),
        )
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    for (r, d) in back.iter().zip(&payloads) {
        assert_eq!(&r.data, d);
    }
}

#[test]
fn phased_create_batch_continues_after_missing_middle_lookup() {
    // A failed LOOKUP stops an NFS COMPOUND, so the third item is unexecuted,
    // not another NOENT. The failure-aware planner must submit that suffix in
    // a fresh compound or the existing third file is incorrectly opened with
    // CREATE_GUARDED and the vector fails with NFS4ERR_EXIST.
    let dir = setup_dir("planner_lookup_suffix");
    let paths = [
        format!("{dir}/existing-a"),
        format!("{dir}/missing-b"),
        format!("{dir}/existing-c"),
    ];
    let mut c = client();
    write_file(&mut c, Path::new(&paths[0]), b"old-a");
    write_file(&mut c, Path::new(&paths[2]), b"old-c");
    c.set_merged_mode("off");

    let payloads = [b"new-a".to_vec(), b"new-b".to_vec(), b"new-c".to_vec()];
    let writes: Vec<WriteOp> = paths
        .iter()
        .zip(&payloads)
        .map(|(path, data)| {
            WriteOp::at(FileOperand::from_path(path), 0, data.clone()).with_creation()
        })
        .collect();
    let results = c
        .vwrite_impl(&borrow_writes(&writes))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .expect("mixed existence create batch");
    assert_eq!(results.len(), paths.len());

    let reads: Vec<ReadOp> = paths
        .iter()
        .zip(&payloads)
        .map(|(path, data)| ReadOp::at(FileOperand::from_path(path), 0, data.len()))
        .collect();
    let roundtrip = c
        .vread_impl(&reads)
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .expect("read mixed existence batch");
    for (result, expected) in roundtrip.iter().zip(&payloads) {
        assert_eq!(&result.data, expected);
    }
}

#[test]
fn readv_path_openwrite_form_is_two_compounds() {
    let dir = setup_dir("readv2");
    let mut c = client();
    let paths: Vec<String> = (0..5).map(|i| format!("{}/f{}", dir, i)).collect();
    let payloads: Vec<Vec<u8>> = (0..5).map(|i| format!("data-{}", i).into_bytes()).collect();
    for (p, d) in paths.iter().zip(&payloads) {
        write_file(&mut c, Path::new(p), d);
    }
    c.set_merged_mode("openwrite");
    let _ = vfsi_nfs::compound::thread_compound_stats(); // reset counters
    let ops: Vec<ReadOp> = paths
        .iter()
        .zip(&payloads)
        .map(|(p, d)| ReadOp::at(FileOperand::from_path(p), 0, d.len()))
        .collect();
    let res = c
        .vread_impl(&ops)
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    assert_eq!(res.len(), 5);
    let compounds = vfsi_nfs::compound::thread_compound_stats().0;
    assert_eq!(
        compounds, 2,
        "openwrite form must use 2 compounds, got {}",
        compounds
    );
    for (r, d) in res.iter().zip(&payloads) {
        assert_eq!(&r.data, d);
    }
}

#[test]
fn getattrsv_path_is_one_compound() {
    let dir = setup_dir("getattrv1");
    let mut c = client();
    let paths: Vec<String> = (0..5).map(|i| format!("{}/f{}", dir, i)).collect();
    for p in &paths {
        write_file(&mut c, Path::new(p), b"x");
    }
    let _ = vfsi_nfs::compound::thread_compound_stats(); // reset counters
    let mut attrs: Vec<VfAttrs> = paths
        .iter()
        .map(|p| VfAttrs {
            file: FileOperand::from_path(p),
            masks: AttrMask::stat(),
            ..VfAttrs::default()
        })
        .collect();
    c.vgetattrs_impl(&mut attrs).unwrap();
    let compounds = vfsi_nfs::compound::thread_compound_stats().0;
    assert_eq!(
        compounds, 1,
        "getattrsv must be one compound, got {}",
        compounds
    );
    for a in &attrs {
        assert_eq!(a.ftype, VfType::Regular);
        assert!(a.returned.contains(AttrMask::SIZE));
    }
}

#[test]
fn setattrsv_path_is_one_compound() {
    let dir = setup_dir("setattrv1");
    let mut c = client();
    let paths: Vec<String> = (0..5).map(|i| format!("{}/f{}", dir, i)).collect();
    for p in &paths {
        write_file(&mut c, Path::new(p), b"long content");
    }
    let _ = vfsi_nfs::compound::thread_compound_stats(); // reset counters
    let attrs: Vec<VfAttrs> = paths
        .iter()
        .map(|p| VfAttrs {
            file: FileOperand::from_path(p),
            masks: AttrMask::SIZE,
            size: 3,
            ..VfAttrs::default()
        })
        .collect();
    c.vsetattrs_raw_impl(&attrs).unwrap();
    let compounds = vfsi_nfs::compound::thread_compound_stats().0;
    assert_eq!(
        compounds, 1,
        "setattrsv must be one compound, got {}",
        compounds
    );
    for p in &paths {
        assert_eq!(c.stat_impl(Path::new(p)).unwrap().size, 3);
    }
}

#[test]
fn openv_closev_path_is_one_compound_each() {
    let dir = setup_dir("openv1");
    let mut c = client();
    let paths: Vec<String> = (0..5).map(|i| format!("{}/f{}", dir, i)).collect();
    let refs: Vec<&Path> = paths.iter().map(Path::new).collect();
    let _ = vfsi_nfs::compound::thread_compound_stats(); // reset counters
    let files = vfsi_sync::backend::helpers::open_raw_batch(
        &mut c,
        &refs,
        &[libc::O_CREAT | libc::O_RDWR; 5],
        &[0o644; 5],
    )
    .unwrap();
    let compounds = vfsi_nfs::compound::thread_compound_stats().0;
    assert_eq!(
        compounds, 1,
        "openv must be one compound, got {}",
        compounds
    );
    let _ = vfsi_nfs::compound::thread_compound_stats(); // reset counters
    assert!(
        c.vclose_impl(&files)
            .unwrap()
            .into_iter()
            .all(|result| result.is_ok())
    );
    let compounds = vfsi_nfs::compound::thread_compound_stats().0;
    assert_eq!(
        compounds, 1,
        "closev must be one compound, got {}",
        compounds
    );
}

#[test]
fn removev_path_is_one_compound() {
    let dir = setup_dir("removev1");
    let mut c = client();
    let paths: Vec<String> = (0..5).map(|i| format!("{}/f{}", dir, i)).collect();
    for p in &paths {
        write_file(&mut c, Path::new(p), b"x");
    }
    let files: Vec<FileOperand> = paths.iter().map(|p| FileOperand::from_path(p)).collect();
    let _ = vfsi_nfs::compound::thread_compound_stats(); // reset counters
    {
        let remove_files = &files;
        vfsi_core::internal::collect_vec_result(c.vremove_impl(remove_files), remove_files.len())
            .map(|_| ())
    }
    .unwrap();
    let compounds = vfsi_nfs::compound::thread_compound_stats().0;
    assert_eq!(
        compounds, 1,
        "removev must be one compound, got {}",
        compounds
    );
    for p in &paths {
        assert!(!c.exists_impl(Path::new(p)).unwrap());
    }
}

#[test]
fn renamev_path_is_one_compound() {
    let dir = setup_dir("renamev1");
    let mut c = client();
    let srcs: Vec<String> = (0..5).map(|i| format!("{}/f{}", dir, i)).collect();
    let dsts: Vec<String> = (0..5).map(|i| format!("{}/g{}", dir, i)).collect();
    for p in &srcs {
        write_file(&mut c, Path::new(p), b"x");
    }
    let pairs: Vec<(FileOperand, FileOperand)> = srcs
        .iter()
        .zip(&dsts)
        .map(|(s, d)| (FileOperand::from_path(s), FileOperand::from_path(d)))
        .collect();
    let _ = vfsi_nfs::compound::thread_compound_stats(); // reset counters
    {
        let rename_pairs = &pairs;
        vfsi_core::internal::collect_vec_result(c.vrename_impl(rename_pairs), rename_pairs.len())
            .map(|_| ())
    }
    .unwrap();
    let compounds = vfsi_nfs::compound::thread_compound_stats().0;
    assert_eq!(
        compounds, 1,
        "renamev must be one compound, got {}",
        compounds
    );
    for d in &dsts {
        assert!(c.exists_impl(Path::new(d)).unwrap());
    }
}

#[test]
fn path_writev_follows_final_symlink() {
    // The merged compound cannot OPEN a symlink (NFS4ERR_SYMLINK); the
    // backend must fall back to the phased path and write the target.
    let dir = setup_dir("wrsymlink");
    let mut c = client();
    let target = format!("{}/target", dir);
    let link = format!("{}/link", dir);
    write_file(&mut c, Path::new(&target), b"");
    let rel = std::path::Path::new(&target)
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    c.symlink_raw_impl(Path::new(&rel), Path::new(&link))
        .unwrap();
    c.vwrite_impl(&borrow_writes(&[WriteOp::at(
        FileOperand::from_path(&link),
        0,
        b"via-link".to_vec(),
    )]))
    .map_err(vfsi_core::IndexedError::unattributed)
    .and_then(|outcomes| {
        let count = outcomes.len();
        vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
    })
    .unwrap();
    assert_eq!(
        c.read_raw_impl(&FileOperand::from_path(&target), 0, 8)
            .unwrap(),
        b"via-link"
    );
    // And a readv through the link reads the target.
    let r = c
        .vread_impl(&[ReadOp::at(FileOperand::from_path(&link), 0, 8)])
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    assert_eq!(r[0].data, b"via-link");
}

#[test]
fn scalar_write_follows_final_symlink_chains_and_creates_dangling_targets() {
    let dir = setup_dir("scalar_wrsymlink");
    let mut backend = self::client();
    let fs = Nfs::builder(test_host())
        .version(match std::env::var("VNFS_TEST_MINOR").as_deref() {
            Ok("1") => vnfs::nfs::NfsVersion::V4_1,
            Ok("2") => vnfs::nfs::NfsVersion::V4_2,
            _ => vnfs::nfs::NfsVersion::Auto,
        })
        .connect()
        .unwrap();
    let target = format!("{dir}/target");
    let link = format!("{dir}/link");
    let chain = format!("{dir}/chain");
    let dangling = format!("{dir}/dangling");
    let missing = format!("{dir}/missing");
    fs.write(&target, b"old contents longer than replacement")
        .unwrap();
    backend
        .symlink_raw_impl(Path::new("target"), Path::new(&link))
        .unwrap();
    backend
        .symlink_raw_impl(Path::new("link"), Path::new(&chain))
        .unwrap();
    backend
        .symlink_raw_impl(Path::new("missing"), Path::new(&dangling))
        .unwrap();

    fs.write(&chain, b"new").unwrap();
    assert_eq!(fs.vread(&[&target]).unwrap(), [b"new".to_vec()]);
    fs.write(&dangling, b"created").unwrap();
    assert_eq!(fs.vread(&[&missing]).unwrap(), [b"created".to_vec()]);
    fs.write(&link, b"").unwrap();
    assert_eq!(fs.attrs(&target).unwrap().len().unwrap(), 0);
    for path in [&link, &chain, &dangling] {
        assert!(fs.attrs_nofollow(path).unwrap().is_symlink());
    }
    fs.remove_tree(&dir).unwrap();
}

#[test]
fn writev_path_compresses_shared_prefix() {
    // Files in nested directories sharing a prefix: the shared directory walk
    // happens once (relative LOOKUPs from the saved fh), not per file.
    let dir = setup_dir("compress");
    let mut c = client();
    let base = format!("{}/p/a", dir);
    let f0 = format!("{}/f0", base);
    let f1 = format!("{}/b/f1", base);
    let f2 = format!("{}/b/c/f2", base);
    c.ensure_dir_impl(Path::new(&format!("{}/b/c", base)), 0o755)
        .unwrap();
    let _ = vfsi_nfs::compound::thread_compound_stats(); // reset counters
    let res = c
        .vwrite_impl(&borrow_writes(&[
            WriteOp::at(FileOperand::from_path(&f0), 0, b"0".to_vec()).with_creation(),
            WriteOp::at(FileOperand::from_path(&f1), 0, b"1".to_vec()).with_creation(),
            WriteOp::at(FileOperand::from_path(&f2), 0, b"2".to_vec()).with_creation(),
        ]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    assert_eq!(res.len(), 3);
    let (compounds, ops, _, _) = vfsi_nfs::compound::thread_compound_stats();
    assert_eq!(compounds, 1, "compressed writev must stay one compound");
    // Re-walking /p/a from the root for each new directory would cost more
    // ops than the relative LOOKUP walk from the saved directory.
    // Each OPEN now pins its object with GETFH before data can fail.
    // Exclude those mandatory per-file cleanup pins when bounding the
    // directory walk; the old budget included one final GETFH.
    assert!(
        ops.saturating_sub(res.len() as u64) < 23,
        "shared prefix should be walked once; used {} ops including {} cleanup pins",
        ops,
        res.len()
    );
    assert_eq!(
        c.read_raw_impl(&FileOperand::from_path(&f2), 0, 1).unwrap(),
        b"2"
    );
}

#[test]
fn readv_writev_mixes_descriptors_and_paths() {
    let dir = setup_dir("mixed");
    let mut c = client();
    let fpath = format!("{}/pathfile", dir);
    let fdpath = format!("{}/fdfile", dir);
    let fd = c
        .open_raw_impl(Path::new(&fdpath), libc::O_CREAT | libc::O_RDWR, 0o644)
        .unwrap();

    let _ = vfsi_nfs::compound::thread_compound_stats(); // reset counters
    let w = c
        .vwrite_impl(&borrow_writes(&[
            WriteOp::new(fd.clone(), VfOffset::At(0), b"fd-data".to_vec()),
            WriteOp::at(FileOperand::from_path(&fpath), 0, b"path-data".to_vec()).with_creation(),
        ]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    assert_eq!(w.len(), 2);
    let compounds = vfsi_nfs::compound::thread_compound_stats().0;
    assert_eq!(compounds, 1, "mixed writev must be one compound");

    let _ = vfsi_nfs::compound::thread_compound_stats(); // reset counters
    let r = c
        .vread_impl(&[
            ReadOp::new(fd.clone(), VfOffset::At(0), 7),
            ReadOp::at(FileOperand::from_path(&fpath), 0, 9),
        ])
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    assert_eq!(r[0].data, b"fd-data");
    assert_eq!(r[1].data, b"path-data");
    assert!(r[0].file.is_fd(), "result echoes the descriptor op");
    assert!(r[1].file.path().is_some(), "result echoes the path op");
    let compounds = vfsi_nfs::compound::thread_compound_stats().0;
    assert_eq!(compounds, 1, "mixed readv must be one compound");
    c.close_impl(&fd).unwrap();
}

#[test]
fn writev_respects_compound_size_limit() {
    let dir = setup_dir("payload");
    let mut c = client();
    // 4 files x 64 KiB; a 100 KiB cap allows one file per compound.
    c.set_max_compound_bytes(100 * 1024);
    let paths: Vec<String> = (0..4).map(|i| format!("{}/f{}", dir, i)).collect();
    let payload = vec![b'x'; 64 * 1024];
    let _ = vfsi_nfs::compound::thread_compound_stats(); // reset counters
    let ops: Vec<WriteOp> = paths
        .iter()
        .map(|p| WriteOp::at(FileOperand::from_path(p), 0, payload.clone()).with_creation())
        .collect();
    let res = c
        .vwrite_impl(&borrow_writes(&ops))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    assert_eq!(res.len(), 4);
    let compounds = vfsi_nfs::compound::thread_compound_stats().0;
    assert_eq!(compounds, 4, "payload cap must split into 4 compounds");
    for p in &paths {
        assert_eq!(
            c.stat_impl(Path::new(p)).unwrap().size,
            payload.len() as u64
        );
    }
}

#[test]
fn writev_partial_failure_reports_failing_index() {
    // Strict compatibility selects the first error by input position after
    // independent writes have completed; it does not imply a completed prefix.
    let dir = setup_dir("resume");
    let mut c = client();
    let f0 = format!("{}/f0", dir);
    // A missing PARENT (not a missing file: UNCHECKED create would make one).
    let missing = format!("{}/no/such/dir/f1", dir);
    let f2 = format!("{}/f2", dir);
    let e = c
        .vwrite_impl(&borrow_writes(&[
            WriteOp::at(FileOperand::from_path(&f0), 0, b"x".to_vec()).with_creation(),
            WriteOp::at(FileOperand::from_path(&missing), 0, b"y".to_vec()).with_creation(),
            WriteOp::at(FileOperand::from_path(&f2), 0, b"z".to_vec()).with_creation(),
        ]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap_err();
    assert_eq!(
        e.index(),
        Some(1),
        "failure must be attributed to the missing file"
    );
    // Successful inputs on both sides keep their actual effects.
    assert!(c.exists_impl(Path::new(&f0)).unwrap());
    assert!(!c.exists_impl(Path::new(&format!("{}/no", dir))).unwrap());
    assert_eq!(
        c.read_raw_impl(&FileOperand::from_path(&f0), 0, 1).unwrap(),
        b"x"
    );
    assert_eq!(
        c.read_raw_impl(&FileOperand::from_path(&f2), 0, 1).unwrap(),
        b"z"
    );
}

#[test]
fn openv_strict_collection_keeps_independent_suffix_effects_without_replay() {
    // O_EXCL makes this discriminating: a whole-batch fallback would re-open
    // f0 (already created by the merged prefix) and fail with NFS4ERR_EXIST
    // at index 0. The driver keeps that owner, reports the missing parent at
    // index 1, and still executes the independent suffix. Strict collection
    // cleans up both successful owners without rolling back created files.
    let dir = setup_dir("openv_resume");
    let mut c = client();
    let f0 = format!("{}/f0", dir);
    let bad = format!("{}/no/such/dir/f1", dir);
    let f2 = format!("{}/f2", dir);
    let refs = [Path::new(&f0), Path::new(&bad), Path::new(&f2)];
    let flags = [libc::O_CREAT | libc::O_EXCL | libc::O_RDWR; 3];
    let modes = [0o644; 3];
    let e = vfsi_sync::backend::helpers::open_raw_batch(&mut c, &refs, &flags, &modes).unwrap_err();
    assert_eq!(e.index(), Some(1), "resume must fail at the missing parent");
    assert_eq!(
        vfsi_core::native_status(e.cause()),
        Some(StatusCode::Nfs(test_native_code(e.cause()))),
        "the raw NFS status must retain its protocol domain"
    );
    assert!(
        c.exists_impl(Path::new(&f0)).unwrap(),
        "prefix open created f0"
    );
    assert!(
        c.exists_impl(Path::new(&f2)).unwrap(),
        "independent suffix must still be attempted"
    );
}

#[cfg(feature = "test-faults")]
#[test]
fn openv_symlink_resume_keeps_prefix_and_cleans_up_suffix_transport_failures() {
    use vfsi_sync::internal::faults::FaultInjector;
    struct FailResumedBatch {
        after_reply: Option<bool>,
        dispatches: std::sync::atomic::AtomicUsize,
    }
    impl FaultInjector for FailResumedBatch {
        fn check(&self, point: &OpenFaultPoint) -> vfsi_core::IoResult<()> {
            if matches!(point, OpenFaultPoint::BeforeOpenChunk { .. }) {
                self.dispatches.fetch_add(1, Ordering::SeqCst);
            }
            let fail_here = match self.after_reply {
                Some(false) => matches!(point, OpenFaultPoint::BeforeOpenChunk { .. }),
                Some(true) => matches!(point, OpenFaultPoint::AfterOpenChunkReply { .. }),
                None => false,
            };
            if fail_here && self.dispatches.load(Ordering::SeqCst) == 2 {
                return Err(vfsi_core::internal::errors::transport(
                    vfsi_core::TransportKind::Other,
                    "resumed OPEN transport failure",
                ));
            }
            Ok(())
        }
    }
    let dir = setup_dir("openv-symlink-resume");
    for (case, after_reply) in [
        ("success", None),
        ("before", Some(false)),
        ("after", Some(true)),
    ] {
        let mut client = client();
        let dir = format!("{dir}/{case}");
        client.ensure_dir_impl(Path::new(&dir), 0o755).unwrap();
        write_file(&mut client, Path::new(&format!("{dir}/target")), b"target");
        client
            .symlink_raw_impl(Path::new("target"), Path::new(&format!("{dir}/link")))
            .unwrap();
        let injector = Arc::new(FailResumedBatch {
            after_reply,
            dispatches: std::sync::atomic::AtomicUsize::new(0),
        });
        client.set_fault_injector(injector.clone());
        let paths = [
            format!("{dir}/prefix"),
            format!("{dir}/link"),
            format!("{dir}/suffix"),
        ];
        let refs: Vec<_> = paths.iter().map(Path::new).collect();
        let exclusive = libc::O_CREAT | libc::O_EXCL | libc::O_RDWR;
        let result = vfsi_sync::backend::helpers::open_raw_batch(
            &mut client,
            &refs,
            &[exclusive, libc::O_RDONLY, exclusive],
            &[0o644; 3],
        );
        if after_reply.is_some() {
            let error = result.unwrap_err();
            assert!(
                vfsi_core::transport_kind(error.cause()).is_some(),
                "{error}"
            );
            assert_eq!(
                error.index(),
                Some(2),
                "strict collection selects the suffix input; core outcomes retain certainty"
            );
            assert!(error.to_string().contains("resumed OPEN transport failure"));
        } else {
            let handles = result.unwrap();
            assert_eq!(handles.len(), 3);
            assert_eq!(client.test_open_handle_count(), 3);
            assert!(
                client
                    .vclose_impl(&handles)
                    .unwrap()
                    .into_iter()
                    .all(|result| result.is_ok())
            );
        }
        assert_eq!(
            injector.dispatches.load(Ordering::SeqCst),
            2,
            "never replay the prefix or an ambiguous suffix"
        );
        assert_eq!(
            client.test_open_handle_count(),
            0,
            "every confirmed descriptor must be closed"
        );
        assert!(
            client.exists_impl(Path::new(&paths[0])).unwrap(),
            "the exclusive prefix was created exactly once"
        );
        assert_eq!(
            client.exists_impl(Path::new(&paths[2])).unwrap(),
            after_reply != Some(false)
        );
        {
            let remove_roots: &[&std::path::Path] = &[Path::new(&dir)];
            vfsi_core::internal::collect_vec_result(
                client.remove_paths_impl(remove_roots, true),
                remove_roots.len(),
            )
            .map(|_| ())
        }
        .unwrap();
    }
    Nfs::connect(test_host()).unwrap().remove_dir(&dir).unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn openv_injected_registration_failure_closes_every_confirmed_handle() {
    let dir = setup_dir("openv_fault_register");
    let mut client = client();
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::BeforeRegister { index: 1 },
        vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Other,
            "injected registration failure",
        ),
    ));
    client.set_fault_injector(script.clone());
    let paths = [
        format!("{dir}/f0"),
        format!("{dir}/f1"),
        format!("{dir}/f2"),
    ];
    let refs: Vec<&Path> = paths.iter().map(Path::new).collect();
    let error = vfsi_sync::backend::helpers::open_raw_batch(
        &mut client,
        &refs,
        &[libc::O_CREAT | libc::O_EXCL | libc::O_RDWR; 3],
        &[0o644; 3],
    )
    .unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert!(
        script.is_consumed(),
        "unused faults: {:?}",
        script.remaining()
    );
    assert_eq!(client.test_open_handle_count(), 0);
    {
        let remove_roots: &[&std::path::Path] = &[Path::new(&dir)];
        vfsi_core::internal::collect_vec_result(
            client.remove_paths_impl(remove_roots, true),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn closev_failure_keeps_handles_available_for_cleanup() {
    let dir = setup_dir("closev_fault_retains_handles");
    let mut client = client();
    let paths = [format!("{dir}/f0"), format!("{dir}/f1")];
    let refs: Vec<&Path> = paths.iter().map(Path::new).collect();
    let files = vfsi_sync::backend::helpers::open_raw_batch(
        &mut client,
        &refs,
        &[libc::O_CREAT | libc::O_RDWR; 2],
        &[0o644; 2],
    )
    .unwrap();
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::BeforeCloseDispatch { index: 0 },
        vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Other,
            "injected close failure",
        ),
    ));
    client.set_fault_injector(script.clone());
    let error = client.vclose_impl(&files).unwrap_err();
    assert!(vfsi_core::transport_kind(&(error)).is_some());
    assert_eq!(client.test_open_handle_count(), 2);
    assert!(script.is_consumed());
    assert!(
        client
            .vclose_impl(&files)
            .unwrap()
            .into_iter()
            .all(|result| result.is_ok())
    );
    assert_eq!(client.test_open_handle_count(), 0);
    {
        let remove_roots: &[&std::path::Path] = &[Path::new(&dir)];
        vfsi_core::internal::collect_vec_result(
            client.remove_paths_impl(remove_roots, true),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn closev_rejected_item_does_not_prevent_later_close() {
    let dir = setup_dir("closev_semantic_prefix");
    let mut client = client();
    let paths = [
        format!("{dir}/f0"),
        format!("{dir}/f1"),
        format!("{dir}/f2"),
    ];
    let refs: Vec<&Path> = paths.iter().map(Path::new).collect();
    let files = vfsi_sync::backend::helpers::open_raw_batch(
        &mut client,
        &refs,
        &[libc::O_CREAT | libc::O_RDWR; 3],
        &[0o644; 3],
    )
    .unwrap();
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::BeforeCloseItem { index: 1 },
        vfsi_core::internal::errors::from_status(vfsi_core::StatusCode::Nfs(
            nfsv41_sys::nfsstat4_NFS4ERR_IO,
        )),
    ));
    client.set_fault_injector(script.clone());
    let outcomes = client.vclose_impl(&files).unwrap();
    assert!(outcomes[0].is_ok() && outcomes[2].is_ok());
    let error = outcomes[1].as_ref().unwrap_err();
    assert_eq!(error.state(), vfsi_core::FailureState::NotAttempted);

    assert!(script.is_consumed());
    assert_eq!(client.test_open_handle_count(), 1);
    assert!(
        client
            .vclose_impl(&files[1..2])
            .unwrap()
            .into_iter()
            .all(|result| result.is_ok())
    );
    assert_eq!(client.test_open_handle_count(), 0);
    {
        let remove_roots: &[&std::path::Path] = &[Path::new(&dir)];
        vfsi_core::internal::collect_vec_result(
            client.remove_paths_impl(remove_roots, true),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn scalar_open_registration_failure_closes_remote_open() {
    let dir = setup_dir("scalar_open_fault_cleanup");
    let mut client = client();
    let path = format!("{dir}/file");
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::BeforeRegister { index: 0 },
        vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Other,
            "injected scalar registration failure",
        ),
    ));
    client.set_fault_injector(script.clone());
    let error = client
        .open_raw_impl(Path::new(&path), libc::O_CREAT | libc::O_RDWR, 0o600)
        .unwrap_err();
    assert!(vfsi_core::transport_kind(&(error)).is_some());
    assert!(script.is_consumed());
    assert_eq!(client.test_open_handle_count(), 0);
    assert_eq!(client.test_confirmed_path_closes(), 1);
    {
        let remove_roots: &[&std::path::Path] = &[Path::new(&dir)];
        vfsi_core::internal::collect_vec_result(
            client.remove_paths_impl(remove_roots, true),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn confirmed_write_chunk_advances_descriptor_after_later_failure() {
    let dir = setup_dir("partial_write_cursor");
    let mut client = client();
    // The request cap includes the RPC envelope and COMPOUND framing. This
    // value leaves a 4096-byte first WRITE chunk after those reservations.
    client.set_max_compound_bytes(6144);
    let path = format!("{dir}/file");
    let file = client
        .open_raw_impl(Path::new(&path), libc::O_CREAT | libc::O_RDWR, 0o600)
        .unwrap();
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::AfterWriteChunk { chunk: 0 },
        vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Other,
            "injected failure after confirmed write",
        ),
    ));
    client.set_fault_injector(script.clone());
    let error = client
        .vwrite_impl(&borrow_writes(&[WriteOp::new(
            file.clone(),
            VfOffset::Cur,
            vec![b'a'; 8192],
        )]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap_err();
    assert!(vfsi_core::transport_kind(error.cause()).is_some());
    assert!(script.is_consumed());
    client
        .vwrite_impl(&borrow_writes(&[WriteOp::new(
            file.clone(),
            VfOffset::Cur,
            vec![b'b'],
        )]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    let read = client
        .vread_impl(&[ReadOp::new(file.clone(), VfOffset::At(4096), 1)])
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    assert_eq!(read[0].data, b"b");
    client.close_impl(&file).unwrap();
    {
        let remove_roots: &[&std::path::Path] = &[Path::new(&dir)];
        vfsi_core::internal::collect_vec_result(
            client.remove_paths_impl(remove_roots, true),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn typed_remove_aborts_the_batch_on_type_lookup_transport_failure() {
    use vnfs::directory::{RemoveMode, RemoveOptions};
    let dir = setup_dir("typed_remove_fault");
    let fs = file_helper_client();
    let mut backend = client();
    for mode in [
        RemoveMode::File,
        RemoveMode::Directory,
        RemoveMode::Contents,
        RemoveMode::Tree,
    ] {
        let paths = [format!("{dir}/a"), format!("{dir}/b")];
        if mode == RemoveMode::File {
            fs.vwrite(&[(&paths[0], b"a"), (&paths[1], b"b")]).unwrap();
        } else {
            fs.vmkdir(&paths).unwrap();
        }
        let recursive = matches!(mode, RemoveMode::Tree | RemoveMode::Contents);
        if recursive {
            for path in &paths {
                fs.write(format!("{path}/kept"), b"keep").unwrap();
            }
        }
        let script = Arc::new(FaultScript::one(
            OpenFaultPoint::BeforeRemoveType { index: 1 },
            vfsi_core::internal::errors::transport(
                vfsi_core::TransportKind::Other,
                "injected type lookup failure",
            ),
        ));
        backend.set_fault_injector(script.clone());
        let outcomes = backend
            .remove_paths_with_options_impl(
                &paths.each_ref().map(Path::new),
                mode,
                RemoveOptions::default(),
            )
            .unwrap();
        assert!(script.is_consumed());
        assert_eq!(outcomes.len(), paths.len());
        for (path, outcome) in paths.iter().zip(outcomes) {
            let error = outcome.unwrap_err();
            assert_eq!(error.state(), vfsi_core::FailureState::NotAttempted);
            assert!(vfsi_core::transport_kind(error.cause()).is_some());
            fs.attrs_nofollow(path).unwrap();
            if recursive {
                fs.attrs(format!("{path}/kept")).unwrap();
            }
        }
        if recursive {
            fs.vremove_tree(&paths).unwrap();
        } else {
            fs.vremove(&paths).unwrap();
        }
    }
    fs.remove_dir(dir).unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn recursive_remove_propagates_type_lookup_transport_failure() {
    let dir = setup_dir("remove_type_fault");
    let mut client = client();
    let path = format!("{dir}/kept");
    client
        .vwrite_impl(&borrow_writes(&[WriteOp::from_path(
            &path,
            VfOffset::At(0),
            b"data".to_vec(),
        )
        .with_creation()]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::BeforeRemoveType { index: 0 },
        vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Other,
            "injected type lookup failure",
        ),
    ));
    client.set_fault_injector(script.clone());
    assert!(
        vfsi_core::transport_kind(
            {
                let remove_roots: &[&std::path::Path] = &[Path::new(&path)];
                vfsi_core::internal::collect_vec_result(
                    client.remove_paths_impl(remove_roots, true),
                    remove_roots.len(),
                )
                .map(|_| ())
            }
            .unwrap_err()
            .cause()
        )
        .is_some()
    );
    assert!(script.is_consumed());
    assert!(client.exists_impl(Path::new(&path)).unwrap());
    {
        let remove_roots: &[&std::path::Path] = &[Path::new(&dir)];
        vfsi_core::internal::collect_vec_result(
            client.remove_paths_impl(remove_roots, true),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn openv_injected_post_reply_failure_keeps_each_input_indeterminate() {
    let dir = setup_dir("openv_fault_reply");
    let mut client = client();
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::AfterReply { chunk: 0 },
        vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Other,
            "injected lost reply",
        ),
    ));
    client.set_fault_injector(script.clone());
    let paths = [format!("{dir}/f0"), format!("{dir}/f1")];
    let refs: Vec<&Path> = paths.iter().map(Path::new).collect();
    let outcomes = client
        .vopen_raw_impl(
            &refs,
            &[libc::O_CREAT | libc::O_EXCL | libc::O_RDWR; 2],
            &[0o644; 2],
        )
        .unwrap();
    assert_eq!(outcomes.len(), paths.len());
    for outcome in outcomes {
        let error = outcome.unwrap_err();
        assert_eq!(error.state(), vfsi_core::FailureState::Unknown);
        assert!(vfsi_core::transport_kind(error.cause()).is_some());
    }
    assert!(
        client.exists_impl(Path::new(&paths[0])).unwrap(),
        "the completed mutating open must not be replayed"
    );
    assert!(
        client.exists_impl(Path::new(&paths[1])).unwrap(),
        "the completed mutating open must not be replayed"
    );
    assert!(
        script.is_consumed(),
        "unused faults: {:?}",
        script.remaining()
    );
    assert_eq!(client.test_open_handle_count(), 0);
    {
        let remove_roots: &[&std::path::Path] = &[Path::new(&dir)];
        vfsi_core::internal::collect_vec_result(
            client.remove_paths_impl(remove_roots, true),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn open_many_later_failure_closes_successful_prefix() {
    let dir = setup_dir("open_many_prefix_cleanup");
    let mut client = client();
    client.set_merged_mode("off");
    let file = format!("{dir}/created");
    let directory = format!("{dir}/directory");
    client
        .vmkdir_impl(&[VfAttrs {
            file: FileOperand::from_path(&directory),
            masks: AttrMask::MODE,
            mode: 0o700,
            ..VfAttrs::default()
        }])
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_core::internal::collect_vec_result(Ok(outcomes), count).map(|_| ())
        })
        .unwrap();

    let before = client.test_open_handle_count();
    let error = client
        .vwrite_impl(&borrow_writes(&[
            WriteOp::at(FileOperand::from_path(&file), 0, b"x".to_vec()).with_creation(),
            WriteOp::at(FileOperand::from_path(&directory), 0, b"y".to_vec()).with_creation(),
        ]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap_err();

    assert_eq!(error.index(), Some(1), "the directory OPEN should fail");
    assert!(
        client.exists_impl(Path::new(&file)).unwrap(),
        "the successful prefix still created the file"
    );
    assert_eq!(
        client
            .read_raw_impl(&FileOperand::from_path(&file), 0, 1)
            .unwrap(),
        b"x"
    );
    assert_eq!(
        client.test_open_handle_count(),
        before,
        "temporary public OPEN owners must be retired after the later failure"
    );
}

#[cfg(feature = "test-faults")]
#[test]
fn openv_later_chunk_failure_closes_confirmed_earlier_opens() {
    let dir = setup_dir("openv_later_chunk_cleanup");
    let mut client = client();
    client.set_max_compound_bytes(4096);
    let paths: Vec<String> = (0..32).map(|index| format!("{dir}/f{index}")).collect();
    let refs: Vec<&Path> = paths.iter().map(Path::new).collect();
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::BeforeOpenChunk { chunk: 1 },
        vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Other,
            "injected failure before second open compound",
        ),
    ));
    client.set_fault_injector(script.clone());
    let error = vfsi_sync::backend::helpers::open_raw_batch(
        &mut client,
        &refs,
        &vec![libc::O_CREAT | libc::O_EXCL | libc::O_RDWR; paths.len()],
        &vec![0o600; paths.len()],
    )
    .unwrap_err();
    assert!(
        vfsi_core::transport_kind(error.cause()).is_some(),
        "unexpected error: {error:?}"
    );
    let first_unattempted = paths
        .iter()
        .position(|path| !client.exists_impl(Path::new(path)).unwrap())
        .expect("later inputs were not dispatched");
    assert!(first_unattempted > 0);
    assert_eq!(error.index(), Some(first_unattempted));
    assert!(script.is_consumed());
    // Earlier successful inputs now become registered descriptors. Strict
    // collection retires those owners rather than the temporary path pool.
    assert_eq!(client.test_deferred_descriptor_close_count(), 0);
    assert_eq!(client.test_deferred_path_close_count(), 0);
    assert_eq!(client.test_open_handle_count(), 0);
    {
        let remove_roots: &[&std::path::Path] = &[Path::new(&dir)];
        vfsi_core::internal::collect_vec_result(
            client.remove_paths_impl(remove_roots, true),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn failed_open_cleanup_is_retained_and_retried_before_the_next_openv() {
    let dir = setup_dir("openv_deferred_cleanup");
    let mut client = client();
    client.set_max_compound_bytes(4096);
    let paths: Vec<String> = (0..32).map(|index| format!("{dir}/f{index}")).collect();
    let refs: Vec<&Path> = paths.iter().map(Path::new).collect();
    let script = Arc::new(FaultScript::new([
        (
            OpenFaultPoint::BeforeOpenChunk { chunk: 1 },
            vfsi_core::internal::errors::transport(
                vfsi_core::TransportKind::Other,
                "injected second-compound failure",
            ),
        ),
        (
            OpenFaultPoint::BeforeCloseDispatch { index: 0 },
            vfsi_core::internal::errors::transport(
                vfsi_core::TransportKind::Other,
                "injected cleanup failure",
            ),
        ),
    ]));
    client.set_fault_injector(script.clone());
    assert!(
        vfsi_core::transport_kind(
            vfsi_sync::backend::helpers::open_raw_batch(
                &mut client,
                &refs,
                &vec![libc::O_CREAT | libc::O_EXCL | libc::O_RDWR; paths.len()],
                &vec![0o600; paths.len()],
            )
            .unwrap_err()
            .cause()
        )
        .is_some()
    );
    assert!(script.is_consumed());
    assert!(client.test_deferred_descriptor_close_count() > 0);

    let next_path = format!("{dir}/next");
    let next = vfsi_sync::backend::helpers::open_raw_batch(
        &mut client,
        &[Path::new(&next_path)],
        &[libc::O_CREAT | libc::O_RDWR],
        &[0o600],
    )
    .unwrap();
    assert_eq!(client.test_deferred_descriptor_close_count(), 0);
    assert_eq!(
        client.test_open_handle_count(),
        1,
        "only the newly returned descriptor remains"
    );
    assert_eq!(client.test_deferred_path_close_count(), 0);
    assert!(
        client
            .vclose_impl(&next)
            .unwrap()
            .into_iter()
            .all(|result| result.is_ok())
    );
    {
        let remove_roots: &[&std::path::Path] = &[Path::new(&dir)];
        vfsi_core::internal::collect_vec_result(
            client.remove_paths_impl(remove_roots, true),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn openv_does_not_replay_exclusive_create_after_real_reply_loss() {
    let dir = setup_dir("openv_proxy_reply_loss");
    let proxy = DropReplyProxy::start(reply_loss_target());
    let endpoint = proxy.endpoint();
    let mut proxied = NfsVecFs::connect_with_options(&endpoint, {
        let mut options = NfsConnectOptions::default().with_auto_reconnect(false);
        options.minorversion = match std::env::var("VNFS_TEST_MINOR").as_deref() {
            Ok("1") => Some(1),
            Ok("2") => Some(2),
            _ => None,
        };
        options.request_timeout = Duration::from_millis(500);
        options
    })
    .expect("connect through NFS reply-loss proxy");
    let paths = [format!("{dir}/f0"), format!("{dir}/f1")];
    let refs: Vec<&Path> = paths.iter().map(Path::new).collect();

    proxy.arm();
    let outcomes = proxied
        .vopen_raw_impl(
            &refs,
            &[libc::O_CREAT | libc::O_EXCL | libc::O_RDWR; 2],
            &[0o644; 2],
        )
        .unwrap();
    proxy.wait_for_drop();
    assert_eq!(outcomes.len(), paths.len());
    for outcome in outcomes {
        let error = outcome.unwrap_err();
        assert_eq!(error.state(), vfsi_core::FailureState::Unknown);
        assert!(
            vfsi_core::transport_kind(error.cause()).is_some(),
            "unexpected replay result: {error:?}"
        );
    }
    assert_eq!(proxied.test_open_handle_count(), 0);
    let mut admin = client();
    assert!(admin.exists_impl(Path::new(&paths[0])).unwrap());
    assert!(admin.exists_impl(Path::new(&paths[1])).unwrap());
    {
        let remove_roots: &[&std::path::Path] = &[Path::new(&dir)];
        vfsi_core::internal::collect_vec_result(
            admin.remove_paths_impl(remove_roots, true),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn directory_visit_recovers_if_reply_is_lost_before_first_entry() {
    let dir = setup_dir("visit_dir_proxy_reply_loss");
    let path = format!("{dir}/entry");
    let mut admin = client();
    write_file(&mut admin, Path::new(&path), b"data");

    let proxy = DropReplyProxy::start(reply_loss_target());
    let visitor = Nfs::builder(proxy.endpoint())
        .version(match std::env::var("VNFS_TEST_MINOR").as_deref() {
            Ok("1") => vnfs::nfs::NfsVersion::V4_1,
            Ok("2") => vnfs::nfs::NfsVersion::V4_2,
            _ => vnfs::nfs::NfsVersion::Auto,
        })
        .request_timeout(Duration::from_millis(500))
        .connect()
        .unwrap();
    proxy.arm();
    let mut seen = Vec::new();
    visitor
        .walk(&dir, vfsi_core::api::ListDirOptions::new(), |entry| {
            seen.push(entry.entry.path().to_path_buf());
            Ok(vfsi_core::api::WalkControl::Continue)
        })
        .expect("read-only directory visit should reconnect before delivering entries");
    proxy.wait_for_drop();
    assert_eq!(seen, [PathBuf::from(path)]);
    {
        let remove_roots: &[&std::path::Path] = &[Path::new(&dir)];
        vfsi_core::internal::collect_vec_result(
            admin.remove_paths_impl(remove_roots, true),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn directory_visit_does_not_replay_after_delivering_an_entry() {
    let dir = setup_dir("visit_dir_no_partial_replay");
    let mut admin = client();
    let names: Vec<_> = (0..300)
        .map(|index| format!("{dir}/entry-{index:03}-{}", "x".repeat(96)))
        .collect();
    // Exceed the bounded 32 KiB wire page so the proxy drops an actual
    // continuation, rather than an unnecessary EOF probe.
    let writes: Vec<_> = names
        .iter()
        .map(|name| WriteOp::at(FileOperand::from_path(name), 0, b"x".to_vec()).with_creation())
        .collect();
    admin
        .vwrite_impl(&borrow_writes(&writes))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();

    let proxy = DropReplyProxy::start(reply_loss_target());
    let visitor = Nfs::builder(proxy.endpoint())
        .version(match std::env::var("VNFS_TEST_MINOR").as_deref() {
            Ok("1") => vnfs::nfs::NfsVersion::V4_1,
            Ok("2") => vnfs::nfs::NfsVersion::V4_2,
            _ => vnfs::nfs::NfsVersion::Auto,
        })
        .request_timeout(Duration::from_millis(500))
        .max_compound_bytes(8 * 1024)
        .connect()
        .unwrap();
    let mut delivered = 0;
    let mut unique = std::collections::HashSet::new();
    let error = visitor
        .walk(&dir, vfsi_core::api::ListDirOptions::new(), |entry| {
            delivered += 1;
            assert!(
                unique.insert(entry.entry.path().to_path_buf()),
                "entry replayed"
            );
            if delivered == 1 {
                proxy.arm();
            }
            Ok(vfsi_core::api::WalkControl::Continue)
        })
        .unwrap_err();
    proxy.wait_for_drop();
    assert!(vfsi_core::transport_kind(&(error)).is_some());
    assert!(delivered > 0 && delivered <= names.len());
    {
        let remove_roots: &[&std::path::Path] = &[Path::new(&dir)];
        vfsi_core::internal::collect_vec_result(
            admin.remove_paths_impl(remove_roots, true),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn pipelined_read_recovers_after_a_lost_read_reply() {
    use vnfs::nfs::{Nfs, NfsReadPoolOptions};

    let dir = setup_dir("read_pool_proxy_reply_loss");
    let path = format!("{dir}/large.bin");
    let expected: Vec<u8> = (0usize..(2 * 1024 * 1024 + 19))
        .map(|index| (index.wrapping_mul(17) % 251) as u8)
        .collect();
    let mut admin = client();
    write_file(&mut admin, Path::new(&path), &expected);

    let proxy = DropReplyProxy::start(reply_loss_target());
    let mut pool = Nfs::builder(proxy.endpoint())
        .connect_read_pool(
            NfsReadPoolOptions::new()
                .with_worker_count(std::num::NonZeroUsize::new(3).expect("nonzero tuning value"))
                .with_chunk_size(
                    std::num::NonZeroUsize::new(32 * 1024).expect("nonzero tuning value"),
                )
                .with_max_in_flight(std::num::NonZeroUsize::new(6).expect("nonzero tuning value"))
                .with_max_buffered_bytes(6 * 32 * 1024),
        )
        .expect("connect read pool through NFS reply-loss proxy");

    let mut actual = Vec::with_capacity(expected.len());
    let mut first_chunk = true;
    pool.read_stream(&path, |_, data| {
        if first_chunk {
            first_chunk = false;
            proxy.arm();
        }
        actual.extend_from_slice(data);
        Ok(std::ops::ControlFlow::Continue(()))
    })
    .expect("read should recover after the lost read response");
    proxy.wait_for_drop();
    assert_eq!(actual, expected);
    {
        let remove_files = &[FileOperand::from_path(&path)];
        vfsi_core::internal::collect_vec_result(
            admin.vremove_impl(remove_files),
            remove_files.len(),
        )
        .map(|_| ())
    }
    .unwrap();
}

#[test]
fn removev_preserves_nonprefix_successes_without_replaying_completed_names() {
    let dir = setup_dir("removev_resume");
    let mut backend = client();
    let paths = [
        format!("{dir}/first"),
        format!("{dir}/missing"),
        format!("{dir}/last"),
    ];
    for path in [&paths[0], &paths[2]] {
        write_file(&mut backend, Path::new(path), b"x");
    }
    let files: Vec<_> = paths
        .iter()
        .map(|path| FileOperand::from_path(path))
        .collect();
    let _ = vfsi_nfs::compound::thread_compound_stats();
    let results = backend.vremove_impl(&files).unwrap();
    let calls = vfsi_nfs::compound::thread_compound_stats().0;
    assert_eq!(results.len(), 3);
    assert!(results[0].is_ok() && results[2].is_ok());
    let error = results[1].as_ref().unwrap_err();
    assert_eq!(error.state(), vfsi_core::FailureState::Failed);

    assert_eq!(error.cause().kind(), std::io::ErrorKind::NotFound);
    let error = vfsi_core::internal::collect_vec_result(Ok(results), 3).unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert_eq!(
        calls, 2,
        "resume only the known untouched suffix after a wire failure"
    );
    assert!(!backend.exists_impl(Path::new(&paths[0])).unwrap());
    assert!(!backend.exists_impl(Path::new(&paths[2])).unwrap());
}

#[test]
fn listdirv_batches_many_directories() {
    // 10 sibling directories: resolve + READDIR in a few compounds instead of
    // one round trip per directory.
    let dir = setup_dir("listdirv_batch");
    let mut c = client();
    for i in 0..10 {
        c.ensure_dir_impl(Path::new(&format!("{}/d{}", dir, i)), 0o755)
            .unwrap();
        write_file(&mut c, Path::new(&format!("{}/d{}/f", dir, i)), b"x");
    }
    let dirs: Vec<String> = (0..10).map(|i| format!("{}/d{}", dir, i)).collect();
    let refs: Vec<&Path> = dirs.iter().map(Path::new).collect();
    let _ = vfsi_nfs::compound::thread_compound_stats(); // reset counters
    let mut seen = 0usize;
    let mut cb = |_: &VfAttrs, _: &Path| {
        seen += 1;
        true
    };
    c.vlistdirs_impl(&refs, AttrMask::stat(), 0, false, &mut cb)
        .unwrap();
    let compounds = vfsi_nfs::compound::thread_compound_stats().0;
    assert_eq!(seen, 10);
    assert!(
        compounds <= 6,
        "10 directories should list in a few compounds, got {}",
        compounds
    );
}

#[test]
fn native_read_dirs_batches_and_reports_bounded_errors() {
    use vnfs::directory::{Attributes, ListDirOptions};

    let dir = setup_dir("native_read_dirs_batch");
    let mut backend = client();
    for i in 0..10 {
        backend
            .ensure_dir_impl(Path::new(&format!("{dir}/d{i}")), 0o755)
            .unwrap();
        write_file(&mut backend, Path::new(&format!("{dir}/d{i}/f")), b"x");
    }
    let client = vfsi_sync::FsClient::new(backend);
    let directories: Vec<String> = (0..10).map(|i| format!("{dir}/d{i}")).collect();
    let _ = vfsi_nfs::compound::thread_compound_stats();
    let listings = client
        .vlist_with(
            &directories,
            ListDirOptions::new()
                .with_fields(Attributes::MODE | Attributes::SIZE | Attributes::BLOCKS),
        )
        .unwrap();
    let compounds = vfsi_nfs::compound::thread_compound_stats().0;
    assert_eq!(listings.len(), 10);
    assert!(listings.iter().all(|root| root.entries.len() == 1));
    assert!(
        listings
            .iter()
            .all(|root| root.entries[0].attrs().blocks().is_some())
    );
    assert!(
        compounds <= 6,
        "expected batched directory listing, got {compounds} compounds"
    );

    let error = client
        .vlist_with(
            &directories,
            ListDirOptions::new()
                .with_fields(Attributes::MODE)
                .with_max_entries(5),
        )
        .unwrap_err();
    assert_eq!(test_native_code(error.cause()), libc::EFBIG as u32);

    let missing = [directories[0].clone(), format!("{dir}/missing")];
    let error = client
        .vlist_with(
            &missing,
            ListDirOptions::new().with_fields(Attributes::MODE),
        )
        .unwrap_err();
    assert_eq!(error.index(), Some(1));
}

#[test]
fn large_writev_readv_roundtrip() {
    // A single op larger than the server's per-op READ/WRITE limit must be
    // chunked across multiple READ/WRITE ops and round-trip correctly.
    let dir = setup_dir("large_rw");
    let mut c = client();
    let p = format!("{}/big.bin", dir);
    let data = vec![b'x'; 2 * 1024 * 1024 + 123];
    // The 2 MiB payload must travel as a single WRITE op (the XDR I/O cap is
    // 64 MiB, so the per-op limit is the compound budget, not 1 MiB).
    let _ = vfsi_nfs::compound::thread_compound_stats(); // reset counters
    let w = c
        .vwrite_impl(&borrow_writes(&[WriteOp::at(
            FileOperand::from_path(&p),
            0,
            data.clone(),
        )
        .with_creation()]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    assert_eq!(w[0].bytes_written, data.len());
    assert_eq!(
        vfsi_nfs::compound::thread_compound_stats().0,
        1,
        "writev must be 1 compound"
    );
    let _ = vfsi_nfs::compound::thread_compound_stats(); // reset counters
    let r = c
        .vread_impl(&[ReadOp::at(FileOperand::from_path(&p), 0, data.len())])
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    assert_eq!(r[0].data, data);
    assert_eq!(
        vfsi_nfs::compound::thread_compound_stats().0,
        1,
        "readv must be 1 compound"
    );
    assert_eq!(c.stat_impl(Path::new(&p)).unwrap().size, data.len() as u64);
}

#[test]
fn read_allv_is_no_stat_whole_file_read() {
    // Whole-file reads discover EOF from READ replies. One batched OPEN
    // and CLOSE keep the original handles pinned through those replies.
    let dir = setup_dir("read_all");
    let mut c = client();
    let mut files = Vec::new();
    for i in 0..4 {
        let p = format!("{}/f{}.bin", dir, i);
        let data = vec![b'a' + i as u8; 2 * 1024 * 1024 + 123];
        c.vwrite_impl(&borrow_writes(&[WriteOp::at(
            FileOperand::from_path(&p),
            0,
            data.clone(),
        )
        .with_creation()]))
            .map_err(vfsi_core::IndexedError::unattributed)
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
            })
            .unwrap();
        files.push((p, data));
    }
    let refs: Vec<FileOperand> = files
        .iter()
        .map(|(p, _)| FileOperand::from_path(p))
        .collect();
    let _ = vfsi_nfs::compound::thread_compound_stats(); // reset counters
    let out = c
        .vread_all_impl(&refs)
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    for (i, (_, data)) in files.iter().enumerate() {
        assert_eq!(&out[i], data);
    }
    // The fixture needs up to three response-bounded READ waves. One OPEN
    // and one CLOSE vector bound the handle lifecycle within five calls.
    let compounds = vfsi_nfs::compound::thread_compound_stats().0;
    assert!(
        compounds <= 5,
        "read_allv(4 x 2 MiB) should use at most five compounds, got {compounds}"
    );
}

#[test]
fn read_allv_many_files_respects_aggregate_reply_budget() {
    let dir = setup_dir("read_all_many");
    let mut c = client();
    let data = vec![b'x'; 16 * 1024];
    let mut paths = Vec::new();
    for i in 0..8 {
        let p = format!("{}/f{}.bin", dir, i);
        write_file(&mut c, Path::new(&p), &data);
        paths.push(p);
    }
    let files: Vec<FileOperand> = paths.iter().map(|p| FileOperand::from_path(p)).collect();
    c.set_max_compound_bytes(256 * 1024);
    let out = c
        .vread_all_impl(&files)
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .expect("read_allv many files");
    assert_eq!(out.len(), files.len());
    assert!(out.iter().all(|contents| contents == &data));
}

#[test]
fn mkdirv_batches_parent_resolution() {
    let dir = setup_dir("mkdirv_batch");
    let mut c = client();
    let paths: Vec<String> = (0..8).map(|i| format!("{}/d{}", dir, i)).collect();
    let attrs: Vec<VfAttrs> = paths
        .iter()
        .map(|p| VfAttrs {
            file: FileOperand::from_path(p),
            masks: AttrMask::MODE,
            mode: 0o751,
            ..VfAttrs::default()
        })
        .collect();
    let _ = vfsi_nfs::compound::thread_compound_stats(); // reset counters
    c.vmkdir_impl(&attrs)
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_core::internal::collect_vec_result(Ok(outcomes), count).map(|_| ())
        })
        .unwrap();
    let compounds = vfsi_nfs::compound::thread_compound_stats().0;
    assert!(
        compounds <= 8,
        "mkdirv of 8 dirs should batch parent resolution, got {}",
        compounds
    );
    for p in &paths {
        assert_eq!(c.stat_impl(Path::new(p)).unwrap().mode & 0o777, 0o751);
    }
}

#[test]
fn mkdirv_partial_failure_applies_modes_to_all_confirmed_creates() {
    // A mid-batch EEXIST must still apply the requested modes to the
    // directories that were created before the failure.
    let dir = setup_dir("mkdirv_resume");
    let mut c = client();
    let d1 = format!("{}/d1", dir);
    c.mkdir_raw_impl(Path::new(&d1), 0o755).unwrap();
    let d0 = format!("{}/d0", dir);
    let d2 = format!("{}/d2", dir);
    let attrs: Vec<VfAttrs> = [d0.as_str(), d1.as_str(), d2.as_str()]
        .iter()
        .map(|p| VfAttrs {
            file: FileOperand::from_path(p),
            masks: AttrMask::MODE,
            mode: 0o711,
            ..VfAttrs::default()
        })
        .collect();
    let e = c
        .vmkdir_impl(&attrs)
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_core::internal::collect_vec_result(Ok(outcomes), count).map(|_| ())
        })
        .unwrap_err();
    assert_eq!(e.index(), Some(1), "EEXIST on the pre-created directory");
    assert_eq!(
        c.stat_impl(Path::new(&d0)).unwrap().mode & 0o777,
        0o711,
        "prefix mode applied despite the failure"
    );
    assert_eq!(
        c.stat_impl(Path::new(&d2)).unwrap().mode & 0o777,
        0o711,
        "the independent suffix create also receives its requested mode"
    );
}

#[test]
fn symlinkv_readlinkv_hardlinkv_batch_resolution() {
    let dir = setup_dir("link_batch");
    let mut c = client();
    // 5 symlinks in one directory: one batched parent resolve + one CREATE.
    let targets: Vec<String> = (0..5).map(|i| format!("target{}", i)).collect();
    let links: Vec<String> = (0..5).map(|i| format!("{}/l{}", dir, i)).collect();
    let t_refs: Vec<&Path> = targets.iter().map(Path::new).collect();
    let l_refs: Vec<&Path> = links.iter().map(Path::new).collect();
    let _ = vfsi_nfs::compound::thread_compound_stats(); // reset counters
    c.vsymlink_impl(&t_refs, &l_refs)
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_core::internal::collect_vec_result(Ok(outcomes), count).map(|_| ())
        })
        .unwrap();
    let compounds = vfsi_nfs::compound::thread_compound_stats().0;
    assert!(
        compounds <= 4,
        "symlinkv of 5 links should batch parent resolution, got {}",
        compounds
    );
    // readlinkv of all links: one batched resolve + one READLINK.
    let _ = vfsi_nfs::compound::thread_compound_stats(); // reset counters
    let got =
        vfsi_core::internal::collect_vec_result(c.vreadlink_impl(&l_refs), l_refs.len()).unwrap();
    assert_eq!(got.len(), 5);
    let compounds = vfsi_nfs::compound::thread_compound_stats().0;
    assert!(
        compounds <= 4,
        "readlinkv of 5 links should batch resolution, got {}",
        compounds
    );
    // hardlinkv: sources + destination parents batched, then one LINK.
    let hard: Vec<String> = (0..5).map(|i| format!("{}/h{}", dir, i)).collect();
    let h_refs: Vec<&Path> = hard.iter().map(Path::new).collect();
    let _ = vfsi_nfs::compound::thread_compound_stats(); // reset counters
    c.vhardlink_impl(&l_refs, &h_refs)
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_core::internal::collect_vec_result(Ok(outcomes), count).map(|_| ())
        })
        .unwrap();
    let compounds = vfsi_nfs::compound::thread_compound_stats().0;
    assert!(
        compounds <= 7,
        "hardlinkv of 5 links should batch resolution, got {}",
        compounds
    );
    for (i, h) in hard.iter().enumerate() {
        assert_eq!(
            c.readlink_raw_impl(Path::new(h)).unwrap(),
            targets[i].as_bytes()
        );
    }
}

#[test]
fn openv_ocreat_preserves_existing_mode() {
    let dir = setup_dir("openv_mode");
    let mut c = client();
    let f = format!("{}/existing.txt", dir);
    let fd = c
        .open_raw_impl(Path::new(&f), libc::O_CREAT | libc::O_RDWR, 0o600)
        .unwrap();
    c.close_impl(&fd).unwrap();

    let g = format!("{}/new.txt", dir);
    vfsi_sync::backend::helpers::open_raw_batch(
        &mut c,
        &[Path::new(&f), Path::new(&g)],
        &[libc::O_CREAT | libc::O_RDWR, libc::O_CREAT | libc::O_RDWR],
        &[0o777, 0o640],
    )
    .unwrap();
    assert_eq!(
        c.stat_impl(Path::new(&f)).unwrap().mode & 0o7777,
        0o600,
        "openv O_CREAT must not chmod an existing file"
    );
    assert_eq!(
        c.stat_impl(Path::new(&g)).unwrap().mode & 0o7777,
        0o640,
        "new file mode"
    );
}

#[test]
fn transport_error_on_unreachable_server() {
    let e = match NfsVecFs::connect("127.0.0.1:1") {
        Ok(_) => panic!("must fail to connect"),
        Err(e) => e,
    };
    assert!(
        vfsi_core::transport_kind(&(e)).is_some(),
        "unreachable server is a transport error"
    );
    assert_eq!(vfsi_core::native_status(&e), None);
}

// ---------------------------------------------------------------------------
// hardlink
// ---------------------------------------------------------------------------

#[test]
fn hardlinkv() {
    let dir = setup_dir("hardlink");
    let src = format!("{}/orig.txt", dir);
    let dst = format!("{}/hard.txt", dir);
    let mut c = make_file(&src, b"linked data");
    let olds = [Path::new(&src)];
    let news = [Path::new(&dst)];
    c.vhardlink_impl(&olds, &news)
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_core::internal::collect_vec_result(Ok(outcomes), count).map(|_| ())
        })
        .expect("hardlinkv");
    assert!(c.exists_impl(Path::new(&dst)).unwrap());
    let s1 = c.stat_impl(Path::new(&src)).unwrap();
    let s2 = c.stat_impl(Path::new(&dst)).unwrap();
    assert_eq!(s1.fileid, s2.fileid, "same inode");
    assert!(s1.nlink >= 2, "nlink bumped to >= 2");
}

// ---------------------------------------------------------------------------
// ensure_dir / rm
// ---------------------------------------------------------------------------

#[test]
fn ensure_dir() {
    let dir = setup_dir("ensure_dir");
    let nested = format!("{}/a/b/c/d", dir);
    let mut c = client();
    c.ensure_dir_impl(Path::new(&nested), 0o755)
        .expect("ensure_dir nested");
    assert!(c.exists_impl(Path::new(&format!("{}/a", dir))).unwrap());
    assert!(c.exists_impl(Path::new(&nested)).unwrap());
}

#[test]
fn rm_recursive_api() {
    let dir = setup_dir("rm_rec");
    let mut c = client();
    c.ensure_dir_impl(Path::new(&format!("{}/x/y", dir)), 0o755)
        .unwrap();
    for f in [
        format!("{}/top", dir),
        format!("{}/x/deep", dir),
        format!("{}/x/y/deep2", dir),
    ] {
        c.vwrite_impl(&borrow_writes(&[WriteOp::from_path(
            &f,
            VfOffset::At(0),
            b"d".to_vec(),
        )
        .with_creation()]))
            .map_err(vfsi_core::IndexedError::unattributed)
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
            })
            .unwrap();
    }
    assert!(
        c.exists_impl(Path::new(&format!("{}/x/deep", dir)))
            .unwrap()
    );
    vfsi_sync::backend::helpers::remove_tree(&mut c, Path::new(&dir)).expect("rm_recursive");
    assert!(
        !c.exists_impl(Path::new(&dir)).unwrap(),
        "whole tree removed"
    );
}

#[test]
fn rm_contents_keeps_the_directory() {
    let dir = setup_dir("rm_contents");
    let mut c = client();
    c.ensure_dir_impl(Path::new(&format!("{}/x/y", dir)), 0o755)
        .unwrap();
    write_file(&mut c, Path::new(&format!("{}/top", dir)), b"t");
    write_file(&mut c, Path::new(&format!("{}/x/deep", dir)), b"d");
    write_file(&mut c, Path::new(&format!("{}/x/y/deep2", dir)), b"e");

    c.remove_dir_contents_path_impl(Path::new(&dir)).unwrap();

    assert!(c.exists_impl(Path::new(&dir)).unwrap(), "root is kept");
    assert!(
        c.listdir_impl(Path::new(&dir), vfsi_sync::AttrMask::default(), 0, false)
            .unwrap()
            .is_empty(),
        "contents are gone"
    );
}

#[test]
fn remove_typed_files_batches_the_check_and_the_delete() {
    use vfsi_nfs::compound::thread_compound_stats;
    use vnfs::directory::{RemoveMode, RemoveOptions};
    let root = setup_dir("remove_typed_files");
    let fs = file_helper_client();
    let paths = (0..5).map(|i| format!("{root}/f{i}")).collect::<Vec<_>>();
    for path in &paths {
        fs.write(path, b"data").unwrap();
    }
    let _ = thread_compound_stats();
    fs.vremove_with(&paths, RemoveOptions::new().with_mode(RemoveMode::File))
        .unwrap();
    assert_eq!(
        thread_compound_stats().0,
        2,
        "one type check and one delete vector"
    );
    fs.remove_dir(&root).unwrap();
}

#[test]
fn remove_typed_roots_preserves_mismatches_and_processes_independent_roots() {
    let dir = setup_dir("remove_typed");
    let fs = file_helper_client();
    let tree = format!("{dir}/tree");
    let link = format!("{dir}/link");
    let file = format!("{dir}/file");
    fs.mkdir(&tree).unwrap();
    fs.write(&file, b"keep").unwrap();
    fs.symlink("tree", &link).unwrap();
    assert!(fs.remove_file(&tree).is_err());
    assert!(fs.remove_dir(&file).is_err());
    assert!(fs.remove_dir(&link).is_err());
    fs.write(format!("{tree}/child"), b"x").unwrap();
    assert_eq!(
        fs.vempty_tree(&[&link, &tree]).unwrap_err().index(),
        Some(0)
    );
    assert!(fs.list(&tree).unwrap().is_empty());
    fs.write(format!("{tree}/child"), b"x").unwrap();
    assert_eq!(
        fs.vremove_tree(&[&tree, &link, &file]).unwrap_err().index(),
        Some(1)
    );
    assert!(fs.attrs_nofollow(&tree).is_err());
    assert_eq!(fs.read(&file).unwrap(), b"keep");
    fs.remove_file(&link).unwrap();
    fs.remove_file(&file).unwrap();
    fs.remove_dir(&dir).unwrap();
}

#[test]
fn rm_contents_rejects_a_symlink_to_a_directory() {
    let dir = setup_dir("rm_contents_symlink");
    let mut c = client();
    c.ensure_dir_impl(Path::new(&format!("{}/target", dir)), 0o755)
        .unwrap();
    write_file(&mut c, Path::new(&format!("{}/target/keep", dir)), b"k");
    c.symlink_raw_impl(Path::new("target"), Path::new(&format!("{}/link", dir)))
        .unwrap();

    assert!(
        c.remove_dir_contents_path_impl(Path::new(&format!("{}/link", dir)))
            .is_err(),
        "a symlink to a directory must not be emptied"
    );
    assert!(
        c.exists_impl(Path::new(&format!("{}/target/keep", dir)))
            .unwrap(),
        "the symlink target is preserved"
    );
}

#[test]
fn recursive_rm_removes_a_symlink_not_its_target() {
    let dir = setup_dir("rm_symlink");
    let mut c = client();
    c.ensure_dir_impl(Path::new(&format!("{}/target", dir)), 0o755)
        .unwrap();
    write_file(&mut c, Path::new(&format!("{}/target/keep", dir)), b"k");
    c.symlink_raw_impl(Path::new("target"), Path::new(&format!("{}/link", dir)))
        .unwrap();

    {
        let link_path = format!("{}/link", dir);
        let remove_roots: &[&std::path::Path] = &[Path::new(&link_path)];
        vfsi_core::internal::collect_vec_result(
            c.remove_paths_impl(remove_roots, true),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .unwrap();
    assert!(
        !c.exists_impl(Path::new(&format!("{}/link", dir))).unwrap(),
        "the symlink itself is removed"
    );
    assert!(
        c.exists_impl(Path::new(&format!("{}/target/keep", dir)))
            .unwrap(),
        "the symlink target is preserved"
    );
}

#[test]
fn ensure_empty_dir_creates_empties_and_rejects_files() {
    let dir = setup_dir("ensure_empty");
    let mut c = client();
    let missing = format!("{}/made", dir);
    c.ensure_empty_dir_impl(Path::new(&missing)).unwrap();
    assert!(c.exists_impl(Path::new(&missing)).unwrap());
    assert!(
        c.listdir_impl(
            Path::new(&missing),
            vfsi_sync::AttrMask::default(),
            0,
            false
        )
        .unwrap()
        .is_empty()
    );

    c.ensure_dir_impl(Path::new(&format!("{}/full", dir)), 0o755)
        .unwrap();
    write_file(&mut c, Path::new(&format!("{}/full/child", dir)), b"x");
    c.ensure_empty_dir_impl(Path::new(&format!("{}/full", dir)))
        .unwrap();
    assert!(
        c.listdir_impl(
            Path::new(&format!("{}/full", dir)),
            vfsi_sync::AttrMask::default(),
            0,
            false
        )
        .unwrap()
        .is_empty()
    );

    let file = format!("{}/afile", dir);
    write_file(&mut c, Path::new(&file), b"f");
    assert!(c.ensure_empty_dir_impl(Path::new(&file)).is_err());
    assert!(c.exists_impl(Path::new(&file)).unwrap());
}

#[test]
fn open_dir_handle_empties_without_following_symlinks() {
    let dir = setup_dir("open_dir");
    let mut c = client();
    c.ensure_dir_impl(Path::new(&format!("{}/d/sub", dir)), 0o755)
        .unwrap();
    write_file(&mut c, Path::new(&format!("{}/d/a", dir)), b"a");
    write_file(&mut c, Path::new(&format!("{}/d/sub/b", dir)), b"b");

    let handle = c.open_dir_impl(Path::new(&format!("{}/d", dir))).unwrap();
    c.remove_dir_contents_handle_impl(&handle).unwrap();
    c.close_dir_impl(&handle).unwrap();
    assert!(
        c.exists_impl(Path::new(&format!("{}/d", dir))).unwrap(),
        "kept"
    );
    assert!(
        c.listdir_impl(
            Path::new(&format!("{}/d", dir)),
            vfsi_sync::AttrMask::default(),
            0,
            false
        )
        .unwrap()
        .is_empty()
    );

    c.symlink_raw_impl(Path::new("d"), Path::new(&format!("{}/link", dir)))
        .unwrap();
    assert!(
        c.open_dir_impl(Path::new(&format!("{}/link", dir)))
            .is_err(),
        "opening a symlink to a directory is rejected"
    );
}

#[test]
fn directory_handle_is_bound_to_its_client() {
    let dir = setup_dir("dir_handle_owner");
    let mut a = client();
    let mut b = client();
    for name in ["a", "b"] {
        a.ensure_dir_impl(Path::new(&format!("{dir}/{name}")), 0o755)
            .unwrap();
        write_file(&mut a, Path::new(&format!("{dir}/{name}/keep")), b"x");
    }
    let a_handle = a.open_dir_impl(Path::new(&format!("{dir}/a"))).unwrap();
    let b_handle = b.open_dir_impl(Path::new(&format!("{dir}/b"))).unwrap();
    assert!(b.remove_dir_contents_handle_impl(&a_handle).is_err());
    assert!(b.close_dir_impl(&a_handle).is_err());
    assert!(b.exists_impl(Path::new(&format!("{dir}/b/keep"))).unwrap());
    b.remove_dir_contents_handle_impl(&b_handle).unwrap();
    b.close_dir_impl(&b_handle).unwrap();
    assert!(!b.exists_impl(Path::new(&format!("{dir}/b/keep"))).unwrap());
    assert!(a.exists_impl(Path::new(&format!("{dir}/a/keep"))).unwrap());
    a.close_dir_impl(&a_handle).unwrap();
}

#[test]
fn directory_handle_survives_reconnect() {
    let dir = setup_dir("dir_handle_reconnect");
    let mut c = client();
    let child = format!("{dir}/keep");
    write_file(&mut c, Path::new(&child), b"x");
    let handle = c.open_dir_impl(Path::new(&dir)).unwrap();
    c.reconnect().unwrap();
    c.remove_dir_contents_handle_impl(&handle).unwrap();
    c.close_dir_impl(&handle).unwrap();
    assert!(!c.exists_impl(Path::new(&child)).unwrap());
}

#[test]
fn open_dir_accepts_namespace_root() {
    let mut c = client();
    let handle = c.open_dir_impl(Path::new("/")).unwrap();
    c.close_dir_impl(&handle).unwrap();
}

#[test]
fn retained_directory_vector_survives_rename_and_exposes_options() {
    use vfsi_sync::FsClient;
    use vnfs::Vfsi;
    use vnfs::directory::RemoveOptions;

    let root = setup_dir("owned_remove_dir");
    let original = format!("{root}/original");
    let moved = format!("{root}/moved");
    let file = format!("{moved}/file");
    let c = FsClient::new(client());
    c.mkdir(&original).unwrap();
    c.write(format!("{original}/file"), b"data").unwrap();

    let handle = c.vopen_dirs_each(&[&original]).unwrap().remove(0).unwrap();
    c.rename(&original, &moved).unwrap();
    let outcomes = c
        .vempty_open_dirs_each(
            &[&handle],
            RemoveOptions::new().with_batch_size(std::num::NonZeroUsize::new(2)),
        )
        .unwrap();
    assert!(matches!(outcomes.as_slice(), [Ok(())]), "{outcomes:?}");
    assert_eq!(handle.path(), Path::new(&original));
    assert!(c.list(&moved).unwrap().is_empty());
    assert!(c.attrs(&file).is_err());
    handle.close().unwrap();
    let extra = format!("{moved}/extra");
    c.write(&extra, b"data").unwrap();
    {
        let remove_roots: &[&std::path::Path] = &[Path::new(&extra)];
        vfsi_core::internal::collect_vec_result(
            c.vremove_impl(
                remove_roots,
                vfsi_core::api::RemoveMode::Entry,
                RemoveOptions::new().with_batch_size(std::num::NonZeroUsize::new(2)),
            ),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .unwrap();
    assert!(c.attrs(&extra).is_err());
    c.remove_tree_with(
        &moved,
        RemoveOptions::new().with_batch_size(std::num::NonZeroUsize::new(2)),
    )
    .unwrap();
    assert!(c.attrs(&moved).is_err());
}

#[test]
fn empty_tree_with_options_drains_large_directory_and_nested_children() {
    use vfsi_sync::FsClient;
    use vnfs::directory::RemoveOptions;

    let root = setup_dir("paged_remove_dir");
    let c = FsClient::new(client());
    for index in 0..1200 {
        c.write(format!("{root}/file-{index:04}"), b"x").unwrap();
    }
    for index in 0..24 {
        let child = format!("{root}/dir-{index:03}");
        c.mkdir(&child).unwrap();
        c.write(format!("{child}/file"), b"x").unwrap();
    }
    c.empty_tree_with(
        &root,
        RemoveOptions::new().with_batch_size(std::num::NonZeroUsize::new(32)),
    )
    .unwrap();
    assert!(c.list(&root).unwrap().is_empty());
    c.remove_tree(&root).unwrap();
}

#[test]
fn rm_strict_collection_does_not_suppress_independent_roots() {
    let dir = setup_dir("rm_independent_roots");
    let mut c = client();
    let missing = format!("{dir}/missing/leaf");
    let victim = format!("{dir}/victim");
    for continue_on_error in [false, true] {
        write_file(&mut c, Path::new(&victim), b"x");
        let roots = &[Path::new(&missing), Path::new(&victim)];
        let results = c
            .remove_paths_with_options_impl(
                roots,
                vfsi_core::api::RemoveMode::EntryOrTree,
                vfsi_sync::RemoveOptions::new().with_continue_on_error(continue_on_error),
            )
            .unwrap();
        assert_eq!(results.len(), 2);
        assert!(results[0].is_err());
        assert!(results[1].is_ok());
        let error = vfsi_core::internal::collect_vec_result(Ok(results), roots.len()).unwrap_err();
        assert_eq!(error.index(), Some(0));
        assert!(!c.exists_impl(Path::new(&victim)).unwrap());
    }
}

#[test]
fn rm_with_options_honors_batch_size() {
    let dir = setup_dir("rm_options");
    let mut c = client();
    for batch in [1, 2, 8] {
        let root = format!("{dir}/batch-{batch}");
        c.ensure_dir_impl(Path::new(&root), 0o755).unwrap();
        for index in 0..17 {
            write_file(&mut c, Path::new(&format!("{root}/f{index}")), b"x");
        }
        let _ = vfsi_nfs::compound::thread_compound_stats();
        {
            let remove_roots: &[&std::path::Path] = &[Path::new(&root)];
            vfsi_core::internal::collect_vec_result(
                c.remove_paths_with_options_impl(
                    remove_roots,
                    vfsi_core::api::RemoveMode::EntryOrTree,
                    vfsi_sync::RemoveOptions::new()
                        .with_batch_size(std::num::NonZeroUsize::new(batch)),
                ),
                remove_roots.len(),
            )
            .map(|_| ())
        }
        .unwrap();
        let (compounds, _, _, max_ops) = vfsi_nfs::compound::thread_compound_stats();
        // A flat directory costs SEQUENCE + PUTFH + up to `batch`
        // REMOVEs. Lookup/READDIR compounds have at most six operations.
        assert!(
            max_ops <= (batch + 2).max(6) as u64,
            "batch={batch}, max_ops={max_ops}"
        );
        assert!(compounds >= 17usize.div_ceil(batch) as u64);
        assert!(!c.exists_impl(Path::new(&root)).unwrap());
    }
    {
        let remove_roots: &[&std::path::Path] = &[Path::new(&dir)];
        vfsi_core::internal::collect_vec_result(
            c.remove_paths_impl(remove_roots, true),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .unwrap();
}

#[test]
fn recursive_rm_learns_larger_batches_from_useful_compounds() {
    let dir = setup_dir("rm_adaptive_batches");
    let mut c = client();
    let adaptive = format!("{dir}/adaptive");
    let fixed = format!("{dir}/fixed");
    for subdir in [&adaptive, &fixed] {
        c.ensure_dir_impl(Path::new(subdir), 0o755).unwrap();
        for index in 0..160 {
            write_file(&mut c, Path::new(&format!("{subdir}/f{index:03}")), b"x");
        }
    }

    let _ = vfsi_nfs::compound::thread_compound_stats();
    {
        let remove_roots: &[&std::path::Path] = &[Path::new(&adaptive)];
        vfsi_core::internal::collect_vec_result(
            c.remove_paths_impl(remove_roots, true),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .unwrap();
    let learned_compounds = vfsi_nfs::compound::thread_compound_stats().0;

    let _ = vfsi_nfs::compound::thread_compound_stats();
    {
        let remove_roots: &[&std::path::Path] = &[Path::new(&fixed)];
        vfsi_core::internal::collect_vec_result(
            c.remove_paths_with_options_impl(
                remove_roots,
                vfsi_core::api::RemoveMode::EntryOrTree,
                vfsi_sync::RemoveOptions::new().with_batch_size(std::num::NonZeroUsize::new(24)),
            ),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .unwrap();
    let fixed_compounds = vfsi_nfs::compound::thread_compound_stats().0;

    assert!(
        learned_compounds < fixed_compounds,
        "adaptive batching should use fewer compounds than fixed-size batching: {learned_compounds} vs {fixed_compounds}"
    );
}

#[test]
fn rm_nonrecursive_keeps_subdirs() {
    let dir = setup_dir("rm_norec");
    let mut c = client();
    let file = format!("{}/keepdir/target", dir);
    c.ensure_dir_impl(Path::new(&format!("{}/keepdir", dir)), 0o755)
        .unwrap();
    c.vwrite_impl(&borrow_writes(&[WriteOp::from_path(
        &file,
        VfOffset::At(0),
        b"k".to_vec(),
    )
    .with_creation()]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
    // Non-recursive removal of the directory fails because it is not empty.
    let r = {
        let remove_roots: &[&std::path::Path] = &[Path::new(&dir)];
        vfsi_core::internal::collect_vec_result(
            c.remove_paths_impl(remove_roots, false),
            remove_roots.len(),
        )
        .map(|_| ())
    };
    assert!(
        r.is_err(),
        "non-empty dir cannot be removed non-recursively"
    );
    assert!(c.exists_impl(Path::new(&file)).unwrap());
}

// ---------------------------------------------------------------------------
// Helpers used by the new-call tests
// ---------------------------------------------------------------------------

fn write_file(c: &mut NfsVecFs, path: &Path, data: &[u8]) {
    c.vwrite_impl(&borrow_writes(&[WriteOp::from_os_path(
        path,
        VfOffset::At(0),
        data.to_vec(),
    )
    .with_creation()]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap();
}

fn read_all(c: &mut NfsVecFs, path: &Path) -> Vec<u8> {
    let size = c.stat_impl(path).expect("stat").size as usize;
    let r = &c
        .vread_impl(&[ReadOp::from_os_path(path, VfOffset::At(0), size)])
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .expect("readv")[0];
    assert_eq!(r.data.len(), size, "read full file");
    r.data.clone()
}

// ---------------------------------------------------------------------------
// tc_openv (per-file flags and modes)
// ---------------------------------------------------------------------------

#[test]
fn openv_per_file_flags_and_modes() {
    let dir = setup_dir("openv_flags");
    let mut c = client();
    let paths = [format!("{}/a.txt", dir), format!("{}/b.txt", dir)];
    let refs: Vec<&Path> = paths.iter().map(Path::new).collect();
    let flags = [libc::O_CREAT | libc::O_RDWR, libc::O_CREAT | libc::O_RDONLY];
    let modes = [0o600, 0o640];
    let files =
        vfsi_sync::backend::helpers::open_raw_batch(&mut c, &refs, &flags, &modes).expect("openv");
    assert_eq!(files.len(), 2);
    assert_eq!(
        c.stat_impl(Path::new(&paths[0])).unwrap().mode & 0o777,
        0o600
    );
    assert_eq!(
        c.stat_impl(Path::new(&paths[1])).unwrap().mode & 0o777,
        0o640
    );
    assert!(
        c.vclose_impl(&files)
            .unwrap()
            .into_iter()
            .all(|result| result.is_ok())
    );
}

// ---------------------------------------------------------------------------
// tc_fseek
// ---------------------------------------------------------------------------

#[test]
fn fseek_set_cur_end() {
    let dir = setup_dir("fseek");
    let f = format!("{}/seek.bin", dir);
    let mut c = client();
    let tf = c
        .open_raw_impl(Path::new(&f), libc::O_CREAT | libc::O_RDWR, 0o644)
        .expect("open");

    let payload = b"0123456789".to_vec();
    c.vwrite_impl(&borrow_writes(&[WriteOp::from_fd(
        tf.fd().unwrap(),
        VfOffset::At(0),
        payload,
    )]))
    .map_err(vfsi_core::IndexedError::unattributed)
    .and_then(|outcomes| {
        let count = outcomes.len();
        vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
    })
    .unwrap();
    assert_eq!(c.seek_raw_impl(&tf, 0, SeekFrom::End).unwrap(), 10);

    // SeekFrom::Set then read via VfOffset::Cur.
    assert_eq!(c.seek_raw_impl(&tf, 4, SeekFrom::Set).unwrap(), 4);
    let r = &c
        .vread_impl(&[ReadOp::from_fd(tf.fd().unwrap(), VfOffset::Cur, 6)])
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap()[0];
    assert_eq!(r.data, b"456789", "read at current offset after fseek");

    // SeekFrom::Cur advances from the tracked offset (4 + 6 = 10).
    assert_eq!(c.seek_raw_impl(&tf, -4, SeekFrom::Cur).unwrap(), 6);
    let r = &c
        .vread_impl(&[ReadOp::from_fd(tf.fd().unwrap(), VfOffset::Cur, 4)])
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .unwrap()[0];
    assert_eq!(r.data, b"6789");

    // Seeking before the start is refused.
    assert!(c.seek_raw_impl(&tf, -100, SeekFrom::Set).is_err());
    c.close_impl(&tf).unwrap();
}

// ---------------------------------------------------------------------------
// tc_dupv / tc_copyv (extent copy)
// ---------------------------------------------------------------------------

#[test]
fn dupv_copies_extent() {
    let dir = setup_dir("dupv");
    let src = format!("{}/src.bin", dir);
    let dst = format!("{}/dst.bin", dir);
    let mut c = client();
    write_file(&mut c, Path::new(&src), b"abcdefghij");

    let pairs = [ExtentPair::new(&src, 4, &dst, 0, Some(4))];
    {
        let copy_pairs = &pairs;
        vfsi_core::internal::collect_vec_result(c.vcopy_data_impl(copy_pairs), copy_pairs.len())
            .map(|_| ())
    }
    .expect("dupv");
    assert_eq!(read_all(&mut c, Path::new(&dst)), b"efgh");

    // ExtentPair length None copies to end-of-file.
    let whole = format!("{}/whole.bin", dir);
    let mut c42 = NfsVecFs::connect_minor(&test_host(), 2).expect("connect with NFSv4.2");
    {
        let copy_pairs = &[ExtentPair::new(&src, 2, &whole, 0, None)];
        vfsi_core::internal::collect_vec_result(
            c42.vcopy_impl(copy_pairs, vfsi_core::CopyOptions::new()),
            copy_pairs.len(),
        )
        .map(|_| ())
    }
    .expect("copyv whole file");
    assert_eq!(read_all(&mut c42, Path::new(&whole)), b"cdefghij");
}

#[test]
fn copyv_batches_nfs42_server_copies_or_falls_back() {
    let dir = setup_dir("copyv42");
    let mut c = NfsVecFs::connect_minor(&test_host(), 2).expect("connect with NFSv4.2");
    let mut pairs = Vec::new();
    // More than two internal eight-file batches proves that COPY batching
    // continues correctly across compound boundaries.
    for i in 0..17 {
        let src = format!("{}/src{}", dir, i);
        let dst = format!("{}/dst{}", dir, i);
        write_file(&mut c, Path::new(&src), format!("payload-{i}").as_bytes());
        pairs.push(ExtentPair::new(&src, 0, &dst, 0, None));
    }
    let before = c.server_copy_stats();
    let _ = vfsi_nfs::compound::thread_compound_stats();
    {
        let copy_pairs = &pairs;
        vfsi_core::internal::collect_vec_result(
            c.vcopy_impl(copy_pairs, vfsi_core::CopyOptions::new()),
            copy_pairs.len(),
        )
        .map(|_| ())
    }
    .expect("batched NFSv4.2 COPY");
    let compounds = vfsi_nfs::compound::thread_compound_stats().0;
    let server_copy_enabled = c.server_copy_enabled();
    let copy_stats = c.server_copy_stats();
    if std::env::var_os("VNFS_TEST_REQUIRE_SERVER_COPY").is_some() {
        assert!(
            server_copy_enabled,
            "server rejected NFSv4.2 COPY and forced the client-side fallback"
        );
        assert!(
            copy_stats.requests > before.requests,
            "no COPY request sent"
        );
        assert!(
            copy_stats.operations - before.operations >= pairs.len() as u64,
            "server acknowledged too few COPY operations: {copy_stats:?}"
        );
        assert_eq!(
            copy_stats.fallbacks, before.fallbacks,
            "client-side COPY fallback was used: {copy_stats:?}"
        );
    }
    // Some NFSv4.2 servers negotiate the protocol but reject COPY at runtime.
    // In that case copyv disables server-side copying and transparently
    // retries through dupv; only enforce batching when COPY stayed enabled.
    if server_copy_enabled {
        assert!(
            compounds < (pairs.len() * 4) as u64,
            "copyv did not amortize RPCs: {compounds} compounds"
        );
    }
    for i in 0..17 {
        let dst = format!("{}/dst{}", dir, i);
        assert_eq!(
            read_all(&mut c, Path::new(&dst)),
            format!("payload-{i}").into_bytes()
        );
    }
}

#[test]
fn copyv_extent_semantics_and_server_telemetry() {
    let dir = setup_dir("copyv_extents");
    let mut c = NfsVecFs::connect_minor(&test_host(), 2).expect("connect with NFSv4.2");

    let digits = format!("{dir}/digits");
    write_file(&mut c, Path::new(&digits), b"0123456789");

    let partial = format!("{dir}/partial");
    let offset = format!("{dir}/offset");
    let past_eof = format!("{dir}/past-eof");
    let through_eof = format!("{dir}/through-eof");
    let zero = format!("{dir}/zero");
    for path in [&partial, &offset, &past_eof, &through_eof, &zero] {
        write_file(&mut c, Path::new(path), b"stale-trailing-data");
    }

    let sparse = format!("{dir}/sparse");
    c.vwrite_impl(&borrow_writes(&[WriteOp::from_path(
        &sparse,
        VfOffset::At(1024 * 1024),
        b"tail".to_vec(),
    )
    .with_creation()
    .with_truncate()]))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .expect("create sparse source");
    let sparse_copy = format!("{dir}/sparse-copy");

    let pairs = [
        ExtentPair::new(&digits, 2, &partial, 0, Some(4)),
        ExtentPair::new(&digits, 3, &offset, 4, Some(3)),
        ExtentPair::new(&digits, 8, &past_eof, 0, Some(20)),
        ExtentPair::new(&digits, 5, &through_eof, 0, None),
        ExtentPair::new(&digits, 0, &zero, 0, Some(0)),
        ExtentPair::new(&sparse, 0, &sparse_copy, 0, None),
    ];
    let before = c.server_copy_stats();
    for (i, pair) in pairs.iter().enumerate() {
        {
            let copy_pairs = std::slice::from_ref(pair);
            vfsi_core::internal::collect_vec_result(
                c.vcopy_impl(copy_pairs, vfsi_core::CopyOptions::new()),
                copy_pairs.len(),
            )
            .map(|_| ())
        }
        .unwrap_or_else(|error| panic!("copy extent variant {i}: {error:?}"));
        if std::env::var_os("VNFS_TEST_REQUIRE_SERVER_COPY").is_some() {
            assert!(
                c.server_copy_enabled(),
                "copy extent variant {i} used client fallback"
            );
        }
    }
    let after = c.server_copy_stats();

    assert_eq!(read_all(&mut c, Path::new(&partial)), b"2345");
    assert_eq!(read_all(&mut c, Path::new(&offset)), b"stal345");
    assert_eq!(read_all(&mut c, Path::new(&past_eof)), b"89");
    assert_eq!(read_all(&mut c, Path::new(&through_eof)), b"56789");
    assert_eq!(read_all(&mut c, Path::new(&zero)), b"");
    let sparse_data = read_all(&mut c, Path::new(&sparse_copy));
    assert_eq!(sparse_data.len(), 1024 * 1024 + 4);
    assert!(sparse_data[..1024 * 1024].iter().all(|byte| *byte == 0));
    assert_eq!(&sparse_data[1024 * 1024..], b"tail");

    if std::env::var_os("VNFS_TEST_REQUIRE_SERVER_COPY").is_some() {
        assert!(c.server_copy_enabled());
        assert!(after.requests > before.requests);
        assert!(after.operations - before.operations >= 5);
        assert_eq!(after.fallbacks, before.fallbacks);

        // Ganesha rejects both same-file and overlapping COPY requests. Make
        // sure those errors are surfaced without corrupting or truncating the
        // source file.
        let same = format!("{dir}/same");
        for (src_offset, dst_offset, length) in [(0, 10, 5), (0, 2, 6), (11, 0, 1), (0, 0, 0)] {
            write_file(&mut c, Path::new(&same), b"abcdefghij");
            let error = {
                let copy_pairs = &[ExtentPair::new(
                    &same,
                    src_offset,
                    &same,
                    dst_offset,
                    Some(length),
                )];
                vfsi_core::internal::collect_vec_result(
                    c.vcopy_impl(copy_pairs, vfsi_core::CopyOptions::new()),
                    copy_pairs.len(),
                )
                .map(|_| ())
            }
            .expect_err("same-file server COPY must be rejected");
            assert!(matches!(
                test_native_code(error.cause()),
                ERR_EXIST | ERR_INVAL
            ));
            assert_eq!(read_all(&mut c, Path::new(&same)), b"abcdefghij");
        }
    }
}

#[test]
fn copyv_reports_mid_batch_failure_index() {
    let dir = setup_dir("copyv_failure");
    let mut c = client();
    let src0 = format!("{dir}/src0");
    let missing = format!("{dir}/missing");
    let src2 = format!("{dir}/src2");
    let dst0 = format!("{dir}/dst0");
    let dst1 = format!("{dir}/dst1");
    let dst2 = format!("{dir}/dst2");
    write_file(&mut c, Path::new(&src0), b"zero");
    write_file(&mut c, Path::new(&src2), b"two");
    let error = {
        let copy_pairs = &[
            ExtentPair::new(&src0, 0, &dst0, 0, None),
            ExtentPair::new(&missing, 0, &dst1, 0, None),
            ExtentPair::new(&src2, 0, &dst2, 0, None),
        ];
        vfsi_core::internal::collect_vec_result(
            c.vcopy_impl(copy_pairs, vfsi_core::CopyOptions::new()),
            copy_pairs.len(),
        )
        .map(|_| ())
    }
    .expect_err("missing middle source must fail");
    assert_eq!(error.index(), Some(1));
    assert_eq!(test_native_code(error.cause()), libc::ENOENT as u32);
    assert_eq!(read_all(&mut c, Path::new(&dst0)), b"zero");
    assert!(!c.exists_impl(Path::new(&dst1)).unwrap());
    assert_eq!(read_all(&mut c, Path::new(&dst2)), b"two");
}

#[test]
fn copyv_falls_back_on_nfs41() {
    let dir = setup_dir("copyv41");
    let src = format!("{}/src", dir);
    let dst = format!("{}/dst", dir);
    let mut c = NfsVecFs::connect_minor(&test_host(), 1).expect("connect with NFSv4.1");
    assert_eq!(c.minorversion(), 1);
    assert!(!c.server_copy_enabled());
    write_file(&mut c, Path::new(&src), b"client-side-fallback");
    {
        let copy_pairs = &[ExtentPair::new(&src, 0, &dst, 0, None)];
        vfsi_core::internal::collect_vec_result(
            c.vcopy_impl(copy_pairs, vfsi_core::CopyOptions::new()),
            copy_pairs.len(),
        )
        .map(|_| ())
    }
    .expect("v4.1 copyv fallback");
    assert_eq!(read_all(&mut c, Path::new(&dst)), b"client-side-fallback");
}

#[cfg(feature = "test-faults")]
#[test]
fn client_side_copy_closes_source_when_destination_open_fails() {
    let dir = setup_dir("copy_destination_open_failure");
    let src = format!("{dir}/src");
    // The destination parent resolves, but opening the directory itself for
    // write fails after the source OPEN has succeeded.
    let dst = dir.clone();
    let mut client = NfsVecFs::connect_minor(&test_host(), 1).unwrap();
    write_file(&mut client, Path::new(&src), b"source");
    let before = client.test_confirmed_path_closes();
    let error = {
        let copy_pairs = &[ExtentPair::new(&src, 0, &dst, 0, None)];
        vfsi_core::internal::collect_vec_result(
            client.vcopy_impl(copy_pairs, vfsi_core::CopyOptions::new()),
            copy_pairs.len(),
        )
        .map(|_| ())
    }
    .unwrap_err();
    assert!(!vfsi_core::transport_kind(error.cause()).is_some());
    assert_eq!(client.test_confirmed_path_closes(), before + 1);
    {
        let remove_roots: &[&std::path::Path] = &[Path::new(&dir)];
        vfsi_core::internal::collect_vec_result(
            client.remove_paths_impl(remove_roots, true),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn client_side_copy_surfaces_close_failure_and_continues_cleanup() {
    let dir = setup_dir("copy_close_failure");
    let src = format!("{dir}/src");
    let dst = format!("{dir}/dst");
    let mut client = NfsVecFs::connect_minor(&test_host(), 1).unwrap();
    write_file(&mut client, Path::new(&src), b"source");
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::BeforePathClose,
        vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Other,
            "injected source close failure",
        ),
    ));
    client.set_fault_injector(script.clone());
    let before = client.test_confirmed_path_closes();
    let copy_pairs = &[ExtentPair::new(&src, 0, &dst, 0, None)];
    let results = client
        .vcopy_impl(copy_pairs, vfsi_core::CopyOptions::new())
        .unwrap();
    assert_eq!(results.len(), copy_pairs.len());
    let error = results[0].as_ref().unwrap_err();
    assert!(vfsi_core::transport_kind(error.cause()).is_some());
    assert_eq!(
        error.progress(),
        Some(&vfsi_core::IoProgress::Write { bytes_written: 6 })
    );
    assert!(script.is_consumed());
    assert_eq!(
        client.test_deferred_path_close_count(),
        1,
        "the failed source close retains its owner"
    );
    assert_eq!(
        client.test_confirmed_path_closes(),
        before + 1,
        "destination cleanup must still run after source CLOSE fails"
    );
    {
        let remove_roots: &[&std::path::Path] = &[Path::new(&dir)];
        vfsi_core::internal::collect_vec_result(
            client.remove_paths_impl(remove_roots, true),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .unwrap();
}

#[test]
fn extent_copy_options_regular_files() {
    let dir = setup_dir("copy-options");
    let src = format!("{}/s.txt", dir);
    let d1 = format!("{}/d1.txt", dir);
    let d2 = format!("{}/d2.txt", dir);
    let mut c = client();
    write_file(&mut c, Path::new(&src), b"0123456789");
    {
        let copy_pairs = &[ExtentPair::new(&src, 0, &d1, 0, Some(5))];
        vfsi_core::internal::collect_vec_result(c.vcopy_data_impl(copy_pairs), copy_pairs.len())
            .map(|_| ())
    }
    .unwrap();
    {
        let copy_pairs = &[ExtentPair::new(&src, 5, &d2, 0, Some(5))];
        vfsi_core::internal::collect_vec_result(
            c.vcopy_impl(
                copy_pairs,
                vfsi_core::CopyOptions::new().with_follow_source_symlinks(false),
            ),
            copy_pairs.len(),
        )
        .map(|_| ())
    }
    .unwrap();
    assert_eq!(read_all(&mut c, Path::new(&d1)), b"01234");
    assert_eq!(read_all(&mut c, Path::new(&d2)), b"56789");
}

// ---------------------------------------------------------------------------
// tc_write_adb
// ---------------------------------------------------------------------------

#[test]
fn write_adb_blocknums_and_pattern() {
    let dir = setup_dir("adb");
    let f = format!("{}/adb.bin", dir);
    let mut c = client();

    // Three ADB blocks of 1024 bytes; write the ADBN (8 bytes, BE) at the
    // start of each block, and the pattern "PAT" 8 bytes into each block.
    let a = Adb {
        path: PathBuf::from(f.clone()),
        adb_offset: 0,
        adb_block_size: 1024,
        adb_block_count: 3,
        adb_reloff_blocknum: Some(0),
        adb_block_num: 100,
        adb_reloff_pattern: Some(8),
        adb_pattern_data: b"PAT".to_vec(),
    };
    let counts = c.vwrite_adb_impl(&[a]).expect("write_adb");
    assert_eq!(counts[0], 3, "all blocks written");

    for (i, expected_adbn) in [100u64, 101, 102].iter().enumerate() {
        let base = i as u64 * 1024;
        let bn = &c
            .vread_impl(&[ReadOp::from_path(&f, VfOffset::At(base), 8)])
            .map_err(vfsi_core::IndexedError::unattributed)
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
            })
            .unwrap()[0];
        assert_eq!(
            u64::from_be_bytes(bn.data[0..8].try_into().unwrap()),
            *expected_adbn,
            "ADBN of block {}",
            i
        );
        let pt = &c
            .vread_impl(&[ReadOp::from_path(&f, VfOffset::At(base + 8), 3)])
            .map_err(vfsi_core::IndexedError::unattributed)
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
            })
            .unwrap()[0];
        assert_eq!(pt.data, b"PAT", "pattern of block {}", i);
    }
}

// ---------------------------------------------------------------------------
// tc_listdirv (callback)
// ---------------------------------------------------------------------------

#[test]
fn listdirv_callback() {
    let dir = setup_dir("listdirv");
    let mut c = client();
    c.ensure_dir_impl(Path::new(&format!("{}/sub", dir)), 0o755)
        .unwrap();
    for name in ["a.txt", "b.txt"] {
        write_file(&mut c, Path::new(&format!("{}/{}", dir, name)), b"x");
    }

    let mut seen: Vec<String> = Vec::new();
    let mut cb = |e: &VfAttrs, d: &Path| {
        assert_eq!(d, Path::new(&dir));
        seen.push(e.file.path().unwrap().to_string_lossy().into_owned());
        true
    };
    c.vlistdirs_impl(&[Path::new(&dir)], AttrMask::default(), 0, false, &mut cb)
        .expect("listdirv");
    assert!(seen.iter().any(|p| p.ends_with("a.txt")));
    assert!(seen.iter().any(|p| p.ends_with("sub")));

    // A callback returning false stops early.
    let mut count = 0usize;
    let mut stop = |_: &VfAttrs, _: &Path| {
        count += 1;
        false
    };
    c.vlistdirs_impl(&[Path::new(&dir)], AttrMask::default(), 0, false, &mut stop)
        .unwrap();
    assert_eq!(count, 1, "early-stop after first entry");
}

// ---------------------------------------------------------------------------
// tc_cp_recursive
// ---------------------------------------------------------------------------

#[test]
fn cp_recursive_copies_tree() {
    let dir = setup_dir("cp_rec");
    let src = format!("{}/src", dir);
    let dst = format!("{}/dst", dir);
    let mut c = client();
    c.ensure_dir_impl(Path::new(&format!("{}/sub", src)), 0o755)
        .unwrap();
    write_file(&mut c, Path::new(&format!("{}/a.txt", src)), b"aaa");
    write_file(&mut c, Path::new(&format!("{}/sub/b.txt", src)), b"bbbb");

    c.copy_tree_impl(Path::new(&src), Path::new(&dst), true, false)
        .expect("cp_recursive");
    assert_eq!(
        read_all(&mut c, Path::new(&format!("{}/a.txt", dst))),
        b"aaa"
    );
    assert_eq!(
        read_all(&mut c, Path::new(&format!("{}/sub/b.txt", dst))),
        b"bbbb"
    );
    // An ordinary merge still works after all destination directories exist.
    c.copy_tree_impl(Path::new(&src), Path::new(&dst), true, false)
        .expect("cp_recursive merge");
}

#[test]
fn cp_recursive_rejects_destination_directory_link_into_source() {
    let dir = setup_dir("cp_rec_alias");
    let src = Path::new(&dir).join("src");
    let dst = Path::new(&dir).join("dst");
    let mut c = client();
    let deeper = src.join("sub/deeper");
    c.ensure_dir_impl(&deeper, 0o755).unwrap();
    write_file(&mut c, &src.join("sub/contents"), b"payload");
    c.ensure_dir_impl(&dst, 0o755).unwrap();
    c.symlink_raw_impl(Path::new("../src/sub/deeper"), &dst.join("sub"))
        .unwrap();

    let error = c.copy_tree_impl(&src, &dst, false, false).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    assert!(
        c.listdir_impl(&deeper, AttrMask::MODE, 0, false)
            .unwrap()
            .is_empty()
    );
}

// ---------------------------------------------------------------------------
// Compound batching
// ---------------------------------------------------------------------------

#[test]
fn resolve_deep_path_single_compound() {
    // A 6-component path must resolve (and read/write) correctly; resolve now
    // walks the whole path in one [PUTFH root, LOOKUP x6, GETFH] compound.
    let dir = setup_dir("resolve_deep");
    let deep = format!("{}/a/b/c/d/e", dir);
    let mut c = client();
    c.ensure_dir_impl(Path::new(&deep), 0o755).unwrap();
    write_file(&mut c, Path::new(&format!("{}/file.txt", deep)), b"deep");
    assert_eq!(
        read_all(&mut c, Path::new(&format!("{}/file.txt", deep))),
        b"deep"
    );
}

#[test]
fn batched_readv_writev_many_files() {
    let dir = setup_dir("batch_rw");
    let mut c = client();

    // Open five files; batched WRITEs and READs go through the descriptor
    // fast path (one compound per chunk of `[PUTFH, WRITE/READ]` pairs).
    let mut tfs = Vec::new();
    for i in 0..5u8 {
        let f = format!("{}/f{}.txt", dir, i);
        tfs.push(
            c.open_raw_impl(Path::new(&f), libc::O_CREAT | libc::O_RDWR, 0o644)
                .unwrap(),
        );
    }

    let writes: Vec<WriteOp> = tfs
        .iter()
        .map(|tf| {
            WriteOp::from_fd(
                tf.fd().unwrap(),
                VfOffset::At(0),
                vec![b'a' + (tf.fd().unwrap() - 1) as u8; 3],
            )
        })
        .collect();
    let wres = c
        .vwrite_impl(&borrow_writes(&writes))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .expect("batched writev");
    for (i, w) in wres.iter().enumerate() {
        assert_eq!(w.bytes_written, 3, "write {} wrote 3 bytes", i);
    }

    let reads: Vec<ReadOp> = tfs
        .iter()
        .map(|tf| ReadOp::from_fd(tf.fd().unwrap(), VfOffset::At(0), 3))
        .collect();
    let rres = c
        .vread_impl(&reads)
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .expect("batched readv");
    for (i, r) in rres.iter().enumerate() {
        let expect = vec![b'a' + i as u8; 3];
        assert_eq!(r.data, expect, "read {} content", i);
    }

    assert!(
        c.vclose_impl(&tfs)
            .unwrap()
            .into_iter()
            .all(|result| result.is_ok())
    );
}

#[test]
fn batched_unlinkv() {
    // unlinkv groups same-parent paths into one compound of REMOVEs.
    let dir = setup_dir("batch_unlink");
    let mut c = client();
    let files = [
        format!("{}/u1", dir),
        format!("{}/u2", dir),
        format!("{}/u3", dir),
    ];
    for f in &files {
        write_file(&mut c, Path::new(f), b"x");
    }
    let refs: Vec<&Path> = files.iter().map(Path::new).collect();
    c.vunlink_impl(&refs).expect("batched unlinkv");
    for f in &files {
        assert!(!c.exists_impl(Path::new(f)).unwrap());
    }
}

#[cfg(feature = "test-faults")]
#[test]
fn batch_exceeds_compound_op_limit() {
    // Force a deterministic ceiling below the negotiated server maximum;
    // do not assume the fixture server grants exactly sixteen operations.
    let dir = setup_dir("batch_many");
    let mut c = client();
    let limit = c.test_limit_compound_operations(8);
    let n = 10u8;
    let paths: Vec<_> = (0..n).map(|index| format!("{dir}/f{index}.txt")).collect();
    let _ = vfsi_nfs::compound::thread_compound_stats();
    let files = c
        .vopen_raw_simple_impl(
            &paths.iter().map(Path::new).collect::<Vec<_>>(),
            libc::O_CREAT | libc::O_RDWR,
            0o600,
        )
        .unwrap();
    let (count, _, _, max_ops) = vfsi_nfs::compound::thread_compound_stats();
    assert!(count > 1, "OPEN must split across compounds");
    assert!(max_ops <= limit as u64);

    // Batched writev across all 10 open files.
    let writes: Vec<WriteOp> = files
        .iter()
        .enumerate()
        .map(|(index, tf)| {
            WriteOp::from_fd(
                tf.fd().unwrap(),
                VfOffset::At(0),
                vec![b'a' + index as u8; 2],
            )
        })
        .collect();
    let _ = vfsi_nfs::compound::thread_compound_stats();
    c.vwrite_impl(&borrow_writes(&writes))
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .expect("batched writev (10 files)");
    let (count, _, _, max_ops) = vfsi_nfs::compound::thread_compound_stats();
    assert!(count > 1, "WRITE must split across compounds");
    assert!(max_ops <= limit as u64);

    // Batched getattrsv / setattrsv on all 10 paths.
    let mut attrs: Vec<VfAttrs> = paths
        .iter()
        .map(|p| VfAttrs {
            file: FileOperand::from_path(p),
            masks: AttrMask::MODE | AttrMask::SIZE,
            ..VfAttrs::default()
        })
        .collect();
    let _ = vfsi_nfs::compound::thread_compound_stats();
    c.vgetattrs_impl(&mut attrs).expect("getattrsv (10 files)");
    for a in &attrs {
        assert_eq!(a.size, 2);
        assert_eq!(a.mode & 0o777, 0o600);
    }
    c.vsetattrs_raw_impl(&attrs).expect("setattrsv (10 files)");

    // Batched readv back.
    let reads: Vec<ReadOp> = files
        .iter()
        .map(|tf| ReadOp::from_fd(tf.fd().unwrap(), VfOffset::At(0), 2))
        .collect();
    let rres = c
        .vread_impl(&reads)
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_sync::internal::collect_vec_result(Ok(outcomes), count)
        })
        .expect("batched readv (10 files)");
    for (i, r) in rres.iter().enumerate() {
        assert_eq!(r.data, vec![b'a' + i as u8; 2], "read {} content", i);
    }

    // Batched closev.
    assert!(
        c.vclose_impl(&files)
            .expect("closev (10 files)")
            .into_iter()
            .all(|result| result.is_ok())
    );
    let (_, _, _, max_ops) = vfsi_nfs::compound::thread_compound_stats();
    assert!(
        max_ops <= limit as u64,
        "metadata/READ/CLOSE exceeded ceiling"
    );
    c.vunlink_impl(&paths.iter().map(Path::new).collect::<Vec<_>>())
        .expect("unlinkv (10 files)");
}

#[test]
fn recovery_notifications_are_delivered_after_unlock_and_allow_reentry() {
    use std::sync::{Arc, Mutex, mpsc};
    type Callback = Arc<dyn Fn() + Send + Sync>;
    struct Observer {
        events: Mutex<Vec<&'static str>>,
        callback: Mutex<Option<Callback>>,
    }
    impl NfsObserver for Observer {
        fn on_event(&self, event: &NfsEvent) {
            let name = match event {
                NfsEvent::Connected { .. } => "connected",
                NfsEvent::ReconnectStarted => "started",
                NfsEvent::ReconnectSucceeded => "succeeded",
                _ => "other",
            };
            self.events.lock().unwrap().push(name);
            if matches!(event, NfsEvent::ReconnectStarted) {
                let callback = self.callback.lock().unwrap().clone();
                if let Some(callback) = callback {
                    callback();
                }
            }
        }
    }
    let observer = Arc::new(Observer {
        events: Mutex::new(Vec::new()),
        callback: Mutex::new(None),
    });
    let mut backend = NfsVecFs::builder(test_host())
        .minor_version(
            std::env::var("VNFS_TEST_MINOR")
                .ok()
                .map(|v| v.parse().unwrap()),
        )
        .observer(observer.clone())
        .connect()
        .unwrap();
    backend.reconnect().unwrap();
    assert_eq!(
        *observer.events.lock().unwrap(),
        ["connected"],
        "backend must defer recovery notifications"
    );
    let client = vfsi_sync::FsClient::new(backend);
    let reentrant = client.clone();
    let (tx, rx) = mpsc::channel();
    *observer.callback.lock().unwrap() = Some(Arc::new(move || {
        reentrant.capabilities().unwrap();
        tx.send(()).unwrap();
    }));
    let worker = std::thread::spawn(move || {
        client.capabilities().unwrap();
        client
    });
    rx.recv_timeout(std::time::Duration::from_secs(3))
        .expect("observer must be able to reenter");
    let client = worker.join().unwrap();
    *observer.callback.lock().unwrap() = None;
    assert_eq!(
        *observer.events.lock().unwrap(),
        ["connected", "started", "succeeded"]
    );
    client.into_inner().unwrap().shutdown().unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn deferred_cleanup_reconciles_backend_owned_failed_close() {
    let dir = setup_dir("deferred_cleanup");
    let path = format!("{dir}/file");
    let mut backend = client();
    let script = Arc::new(FaultScript::one(
        OpenFaultPoint::BeforeCloseDispatch { index: 0 },
        vfsi_core::internal::errors::transport(
            vfsi_core::TransportKind::Other,
            "injected deferred close failure",
        ),
    ));
    backend.set_fault_injector(script.clone());
    let owned = vfsi_sync::FsClient::new(backend);
    drop(owned.create(&path).unwrap());
    assert!(vfsi_core::transport_kind(&(owned.drain_cleanup().unwrap_err())).is_some());
    assert!(script.is_consumed());
    owned.drain_cleanup().unwrap();
    let mut backend = owned.into_inner().unwrap();
    assert_eq!(backend.test_open_handle_count(), 0);
    assert_eq!(backend.test_deferred_descriptor_close_count(), 0);
    {
        let remove_roots: &[&std::path::Path] = &[Path::new(&dir)];
        vfsi_core::internal::collect_vec_result(
            backend.remove_paths_impl(remove_roots, true),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .unwrap();
}

#[test]
fn directory_page_collection_preserves_batching_empty_roots_and_ordered_cancellation() {
    use vnfs::directory::{ControlFlow, ListDirOptions};
    use vnfs::files::Vfsi;
    let dir = setup_dir("directory_pages");
    let fs = Nfs::builder(test_host())
        .version(match std::env::var("VNFS_TEST_MINOR").as_deref() {
            Ok("2") => vnfs::nfs::NfsVersion::V4_2,
            _ => vnfs::nfs::NfsVersion::V4_1,
        })
        .connect()
        .unwrap();
    let roots: Vec<_> = (0..40).map(|i| format!("{dir}/d{i}")).collect();
    fs.vmkdir_ops_each(
        &roots
            .iter()
            .map(|path| vnfs::directory::CreateDirOp::new(path, 0o777))
            .collect::<Vec<_>>(),
    )
    .map_err(vfsi_core::IndexedError::unattributed)
    .and_then(|outcomes| {
        let count = outcomes.len();
        vfsi_core::internal::collect_vec_result(Ok(outcomes), count).map(|_| ())
    })
    .unwrap();
    let files: Vec<_> = roots
        .iter()
        .enumerate()
        .filter(|(i, _)| i % 2 == 0)
        .map(|(_, path)| (format!("{path}/file"), b"x"))
        .collect();
    fs.vwrite(&files).unwrap();
    let _ = vfsi_nfs::compound::thread_compound_stats();
    let listings = fs.vlist_with(&roots, ListDirOptions::new()).unwrap();
    let compounds = vfsi_nfs::compound::thread_compound_stats().0;
    assert!(
        compounds < 20,
        "forty directories must use bounded cohorts, got {compounds} compounds"
    );
    assert_eq!(listings.len(), roots.len());
    for (index, listing) in listings.iter().enumerate() {
        assert_eq!(listing.path, Path::new(&roots[index]));
        assert_eq!(listing.entries.len(), usize::from(index % 2 == 0));
    }
    let missing = format!("{dir}/missing");
    let mut callbacks = 0;
    let mut outcomes = fs
        .vwalk_pages_each(
            &[roots[1].as_str(), missing.as_str()],
            ListDirOptions::new(),
            |index, page| {
                callbacks += 1;
                assert_eq!(index, 0);
                assert!(page.entries.is_empty());
                assert!(fs.attrs(&page.path).unwrap().is_dir());
                Ok(ControlFlow::Break(()))
            },
        )
        .unwrap()
        .into_iter();
    assert_eq!(
        outcomes.next().unwrap().unwrap(),
        vnfs::directory::TraversalCompletion::Stopped
    );
    let error = outcomes.next().unwrap().unwrap_err();
    assert_eq!(error.state(), vfsi_core::FailureState::Failed);
    assert_eq!(error.cause().kind(), std::io::ErrorKind::NotFound);

    assert_eq!(
        callbacks, 1,
        "stop prevents later delivery without hiding a known failure"
    );
    assert_eq!(
        fs.vlist_with(
            &[roots[1].as_str(), missing.as_str()],
            ListDirOptions::new()
        )
        .unwrap_err()
        .index(),
        Some(1)
    );
    let large = &roots[0];
    let names: Vec<_> = (0..300).map(|i| (format!("{large}/f{i}"), b"x")).collect();
    fs.vwrite(&names).unwrap();
    let mut counts = Vec::new();
    fs.walk_pages(&[large], ListDirOptions::new(), |_, page| {
        counts.push(page.entries.len());
        Ok(ControlFlow::Continue(()))
    })
    .unwrap();
    assert_eq!(counts[0], 1);
    assert!(counts.iter().all(|&n| n <= 128));
    assert_eq!(counts.iter().sum::<usize>(), 301);
    fs.remove_tree(&dir).unwrap();
}

#[test]
fn recursive_directory_pages_reject_a_child_replaced_by_a_symlink() {
    let options = vnfs::directory::ListDirOptions::new().with_recursive(true);
    for mode in [
        DirectoryVisit::Pages,
        DirectoryVisit::Events(options.into()),
        DirectoryVisit::Events(vfsi_core::api::WalkOptions::new(options).with_sort_by_name(true)),
        DirectoryVisit::Events(vfsi_core::api::WalkOptions::new(options).with_enter_leave(true)),
        DirectoryVisit::Events(
            vfsi_core::api::WalkOptions::new(options)
                .with_sort_by_name(true)
                .with_enter_leave(true),
        ),
    ] {
        directory_replacement_is_not_followed(mode, ReplacedDirectory::Child);
    }
}

#[test]
fn buffered_directory_walk_does_not_follow_an_ancestor_replaced_by_a_symlink() {
    let options = vnfs::directory::ListDirOptions::new().with_recursive(true);
    for options in [
        vfsi_core::api::WalkOptions::new(options).with_sort_by_name(true),
        vfsi_core::api::WalkOptions::new(options).with_enter_leave(true),
        vfsi_core::api::WalkOptions::new(options)
            .with_sort_by_name(true)
            .with_enter_leave(true),
    ] {
        directory_replacement_is_not_followed(
            DirectoryVisit::Events(options),
            ReplacedDirectory::Ancestor,
        );
    }
}

#[test]
fn directory_pages_do_not_follow_an_ancestor_replaced_by_a_symlink() {
    directory_replacement_is_not_followed(DirectoryVisit::Pages, ReplacedDirectory::Ancestor);
}

#[derive(Clone, Copy, Debug)]
enum DirectoryVisit {
    Pages,
    Ordered,
    Events(vnfs::directory::WalkOptions),
}

#[derive(Clone, Copy, Debug)]
enum ReplacedDirectory {
    Child,
    Ancestor,
}

fn directory_replacement_is_not_followed(mode: DirectoryVisit, replacement: ReplacedDirectory) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use vnfs::directory::{ControlFlow, ListDirOptions};
    use vnfs::files::Vfsi;
    // Several symlink tests run this helper concurrently in the same export.
    static NEXT_CASE: AtomicUsize = AtomicUsize::new(0);
    let case = NEXT_CASE.fetch_add(1, Ordering::Relaxed);
    let dir = setup_dir(&format!("page_child_symlink_{case}"));
    let fs = Nfs::builder(test_host())
        .version(if std::env::var("VNFS_TEST_MINOR").as_deref() == Ok("2") {
            vnfs::nfs::NfsVersion::V4_2
        } else {
            vnfs::nfs::NfsVersion::V4_1
        })
        .connect()
        .unwrap();
    let tree = format!("{dir}/tree");
    let child = format!("{tree}/child");
    let saved = format!("{dir}/saved");
    let target = format!("{dir}/outside");
    fs.vmkdir_ops_each(&[
        vnfs::directory::CreateDirOp::new(&tree, 0o777),
        vnfs::directory::CreateDirOp::new(&target, 0o777),
    ])
    .map_err(vfsi_core::IndexedError::unattributed)
    .and_then(|outcomes| {
        let count = outcomes.len();
        vfsi_core::internal::collect_vec_result(Ok(outcomes), count).map(|_| ())
    })
    .unwrap();
    fs.vmkdir_ops_each(&[vnfs::directory::CreateDirOp::new(&child, 0o777)])
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_core::internal::collect_vec_result(Ok(outcomes), count).map(|_| ())
        })
        .unwrap();
    let retained_path = format!("{child}/retained");
    fs.write(&retained_path, b"original directory").unwrap();
    let target = if matches!(replacement, ReplacedDirectory::Ancestor) {
        let target_child = format!("{target}/child");
        fs.vmkdir_ops_each(&[vnfs::directory::CreateDirOp::new(&target_child, 0o777)])
            .map_err(vfsi_core::IndexedError::unattributed)
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_core::internal::collect_vec_result(Ok(outcomes), count).map(|_| ())
            })
            .unwrap();
        target_child
    } else {
        target
    };
    fs.write(format!("{target}/secret"), b"must not be traversed")
        .unwrap();
    let mut changed = false;
    let mut escaped = false;
    let mut retained = false;
    let (victim, link_target) = match replacement {
        ReplacedDirectory::Child => (&child, "../outside"),
        ReplacedDirectory::Ancestor => (&tree, "outside"),
    };
    let mut on_entry = |entry: &vnfs::directory::DirEntry| -> vnfs::IoResult<()> {
        if entry.path() == Path::new(&child) && !changed {
            fs.vrename(&[(victim, &saved)])
                .map_err(vfsi_core::IndexedError::into_cause)?;
            fs.symlink(link_target, victim)?;
            changed = true;
        }
        escaped |= entry.path().ends_with("secret");
        retained |= entry.path() == Path::new(&retained_path);
        Ok(())
    };
    let result = match mode {
        DirectoryVisit::Ordered => fs
            .walk_ordered(
                &tree,
                ListDirOptions::new(),
                |a, b| a.path().cmp(b.path()),
                |_| true,
                |listing, _| {
                    for entry in &listing.entries {
                        on_entry(entry)?;
                    }
                    Ok(vnfs::directory::WalkControl::Continue)
                },
            )
            .map(|_| ()),
        DirectoryVisit::Events(options) => fs
            .walk(&tree, options, |event| {
                on_entry(&event.entry)?;
                Ok(vnfs::directory::WalkControl::Continue)
            })
            .map(|_| ()),
        DirectoryVisit::Pages => fs
            .walk_pages(
                &[&tree],
                ListDirOptions::new().with_recursive(true),
                |_, page| {
                    for entry in &page.entries {
                        on_entry(entry)?;
                    }
                    Ok(ControlFlow::Continue(()))
                },
            )
            .map(|_| ())
            .map_err(vfsi_core::IndexedError::into_cause),
    };
    fs.remove_tree(&dir).unwrap();
    assert!(changed);
    assert!(
        !escaped,
        "replacement symlink followed: {mode:?}, {replacement:?}"
    );
    if matches!(replacement, ReplacedDirectory::Ancestor) {
        // Native directory traversal retains the observed parent.
        // The replaced ancestor's spelling is diagnostic, not a new lookup.
        // Success must still enumerate the original directory, never merely
        // skip it or follow the replacement symlink.
        result.unwrap();
        assert!(retained, "lost retained original directory: {mode:?}");
        return;
    }
    assert!(
        !retained,
        "unexpected traversal after no-follow failure: {mode:?}"
    );
    let error = result.unwrap_err();
    assert!(
        matches!(
            test_native_code(&error),
            nfsv41_sys::nfsstat4_NFS4ERR_SYMLINK | nfsv41_sys::nfsstat4_NFS4ERR_NOTDIR
        ),
        "{error}"
    );
}

#[test]
fn directory_path_resolution_preserves_shallow_symlinks_and_rejects_strict_aliases() {
    use vnfs::directory::ListDirOptions;
    let dir = setup_dir("directory_path_policy");
    let fs = Nfs::builder(test_host())
        .version(if std::env::var("VNFS_TEST_MINOR").as_deref() == Ok("2") {
            vnfs::nfs::NfsVersion::V4_2
        } else {
            vnfs::nfs::NfsVersion::V4_1
        })
        .connect()
        .unwrap();
    let target = format!("{dir}/target");
    let child = format!("{target}/child");
    fs.create_dir_all(&child).unwrap();
    fs.write(format!("{child}/file"), b"x").unwrap();
    let link = format!("{dir}/link");
    fs.symlink("target", &link).unwrap();
    let linked_child = format!("{link}/child");
    let strict = vnfs::directory::WalkOptions::new(
        ListDirOptions::tree().with_allow_symlink_components(false),
    )
    .with_enter_leave(true);
    let _ = vfsi_nfs::compound::thread_compound_stats();
    fs.walk(&link, strict, |event| {
        assert!(event.entry.attrs().is_symlink());
        Ok(vnfs::directory::WalkControl::Stop)
    })
    .unwrap();
    assert_eq!(vfsi_nfs::compound::thread_compound_stats().0, 1);
    assert!(
        fs.walk(&linked_child, strict, |_| panic!("followed ancestor"))
            .is_err()
    );
    assert!(
        fs.walk(format!("{link}/"), strict, |_| panic!("followed leaf"))
            .is_err()
    );
    for path in [&link, &linked_child] {
        assert_eq!(fs.list_with(path, ListDirOptions::new()).unwrap().len(), 1);
        assert!(
            fs.list_with(
                path,
                ListDirOptions::new().with_allow_symlink_components(false)
            )
            .is_err()
        );
    }
    fs.remove_tree(&dir).unwrap();
}

#[test]
fn recursive_directory_pages_keep_linear_deep_tree_compound_counts() {
    use vnfs::directory::ListDirOptions;
    let dir = setup_dir("page_deep_tree");
    let fs = Nfs::builder(test_host())
        .version(if std::env::var("VNFS_TEST_MINOR").as_deref() == Ok("2") {
            vnfs::nfs::NfsVersion::V4_2
        } else {
            vnfs::nfs::NfsVersion::V4_1
        })
        .connect()
        .unwrap();
    let depth = 32;
    let mut path = dir.clone();
    let mut paths = Vec::new();
    for _ in 0..depth {
        path.push_str("/d");
        paths.push(path.clone());
    }
    // Parents exist before children are created.
    for path in &paths {
        fs.vmkdir_ops_each(&[vnfs::directory::CreateDirOp::new(path, 0o777)])
            .map_err(vfsi_core::IndexedError::unattributed)
            .and_then(|outcomes| {
                let count = outcomes.len();
                vfsi_core::internal::collect_vec_result(Ok(outcomes), count).map(|_| ())
            })
            .unwrap();
    }
    fs.write(format!("{path}/leaf"), b"x").unwrap();
    let strict = vnfs::directory::WalkOptions::new(
        ListDirOptions::tree().with_allow_symlink_components(false),
    )
    .with_enter_leave(true);
    fs.walk(&path, strict, |event| {
        assert!(event.entry.attrs().is_dir());
        Ok(vnfs::directory::WalkControl::Stop)
    })
    .unwrap();
    let _ = vfsi_nfs::compound::thread_compound_stats();
    let tree = fs.tree(&dir).unwrap();
    let compounds = vfsi_nfs::compound::thread_compound_stats().0;
    let mut entries = 0;
    let mut maximum_depth = 0;
    fs.walk(&dir, ListDirOptions::new().with_recursive(true), |event| {
        assert_eq!(event.kind, vnfs::directory::WalkEventKind::Entry);
        entries += 1;
        maximum_depth = maximum_depth.max(event.depth);
        Ok(vnfs::directory::WalkControl::Continue)
    })
    .unwrap();
    let visitor_compounds = vfsi_nfs::compound::thread_compound_stats().0;
    assert_eq!(
        visitor_compounds, compounds,
        "listdir must preserve native anchored traversal cost"
    );
    assert_eq!(entries, depth + 1);
    assert_eq!(maximum_depth, depth + 1);
    fs.remove_tree(&dir).unwrap();
    eprintln!("depth {depth}: {compounds} compounds");
    assert_eq!(tree.len(), depth + 1);
    assert!(
        compounds <= (depth + 8) as u64,
        "descendants must use anchored LOOKUP + READDIR, got {compounds} compounds for depth {depth}"
    );
}

#[test]
fn recursive_directory_pages_retain_the_parent_handle_after_rename() {
    use vnfs::directory::{ControlFlow, ListDirOptions};
    use vnfs::files::Vfsi;
    let dir = setup_dir("page_parent_rename");
    let fs = Nfs::builder(test_host())
        .version(if std::env::var("VNFS_TEST_MINOR").as_deref() == Ok("2") {
            vnfs::nfs::NfsVersion::V4_2
        } else {
            vnfs::nfs::NfsVersion::V4_1
        })
        .connect()
        .unwrap();
    let tree = format!("{dir}/tree");
    let moved = format!("{dir}/moved");
    let children: Vec<_> = (0..4).map(|i| format!("{tree}/child{i}")).collect();
    fs.vmkdir_ops_each(&[vnfs::directory::CreateDirOp::new(&tree, 0o777)])
        .map_err(vfsi_core::IndexedError::unattributed)
        .and_then(|outcomes| {
            let count = outcomes.len();
            vfsi_core::internal::collect_vec_result(Ok(outcomes), count).map(|_| ())
        })
        .unwrap();
    fs.vmkdir_ops_each(
        &children
            .iter()
            .map(|path| vnfs::directory::CreateDirOp::new(path, 0o777))
            .collect::<Vec<_>>(),
    )
    .map_err(vfsi_core::IndexedError::unattributed)
    .and_then(|outcomes| {
        let count = outcomes.len();
        vfsi_core::internal::collect_vec_result(Ok(outcomes), count).map(|_| ())
    })
    .unwrap();
    fs.vwrite(
        &children
            .iter()
            .map(|child| (format!("{child}/data"), b"x"))
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let mut renamed = false;
    let mut data = 0;
    let result = fs.walk_pages(
        &[&tree],
        ListDirOptions::new().with_recursive(true),
        |_, page| {
            if page.path == Path::new(&tree) && !renamed {
                fs.vrename(&[(&tree, &moved)])
                    .map_err(vfsi_core::IndexedError::into_cause)?;
                renamed = true;
            }
            data += page
                .entries
                .iter()
                .filter(|entry| entry.path().ends_with("data"))
                .count();
            Ok(ControlFlow::Continue(()))
        },
    );
    fs.remove_tree(&dir).unwrap();
    assert_eq!(
        result.unwrap(),
        [vnfs::directory::TraversalCompletion::Complete]
    );
    assert!(renamed);
    assert_eq!(
        data, 4,
        "batched children must use the retained parent handle"
    );
}

#[cfg(feature = "test-faults")]
#[test]
fn recursive_directory_pages_do_not_retry_an_ambiguous_child_reply() {
    use vnfs::directory::{ControlFlow, ListDirOptions};
    let dir = setup_dir("page_child_reply_loss");
    let mut admin = client();
    let child = format!("{dir}/child");
    admin.mkdir_raw_impl(Path::new(&child), 0o755).unwrap();
    write_file(&mut admin, Path::new(&format!("{child}/data")), b"x");
    let proxy = DropReplyProxy::start(reply_loss_target());
    let visitor = Nfs::builder(proxy.endpoint())
        .version(if std::env::var("VNFS_TEST_MINOR").as_deref() == Ok("2") {
            vnfs::nfs::NfsVersion::V4_2
        } else {
            vnfs::nfs::NfsVersion::V4_1
        })
        .request_timeout(Duration::from_millis(500))
        .connect()
        .unwrap();
    let mut delivered = 0;
    let result = visitor.walk_pages(
        &[&dir],
        ListDirOptions::new().with_recursive(true),
        |_, page| {
            assert_eq!(
                page.path,
                Path::new(&dir),
                "a child page must not be replayed after the lost reply"
            );
            delivered += 1;
            proxy.arm();
            Ok(ControlFlow::Continue(()))
        },
    );
    proxy.wait_for_drop();
    {
        let remove_roots: &[&std::path::Path] = &[Path::new(&dir)];
        vfsi_core::internal::collect_vec_result(
            admin.remove_paths_impl(remove_roots, true),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .unwrap();
    assert!(vfsi_core::transport_kind(result.unwrap_err().cause()).is_some());
    assert_eq!(delivered, 1);
}

#[path = "support/vsetattrs.rs"]
mod vsetattrs_support;

#[test]
fn vsetattrs_many_nfs_files() {
    let directory = setup_dir("vsetattrs-many");
    let fs = Nfs::builder(test_host())
        .version(match std::env::var("VNFS_TEST_MINOR").as_deref() {
            Ok("1") => vnfs::nfs::NfsVersion::V4_1,
            Ok("2") => vnfs::nfs::NfsVersion::V4_2,
            _ => vnfs::nfs::NfsVersion::Auto,
        })
        .connect()
        .unwrap();
    vsetattrs_support::check_many(&fs, &directory);
    vsetattrs_support::check_handles(&fs, &directory);
    vsetattrs_support::check_ownership(&fs, &directory);
    let other = Nfs::builder(test_host()).connect().unwrap();
    vsetattrs_support::check_foreign(&fs, &other, &format!("{directory}/foreign"));
    // A handle vector must not degrade into one RPC per scalar update.
    use vnfs::files::{OpenFlags, OpenOp, Target};
    let paths: Vec<_> = (0..64).map(|i| format!("{directory}/file-{i}")).collect();
    let requests: Vec<_> = paths
        .iter()
        .map(|path| OpenOp::new(path, OpenFlags::WRITE))
        .collect();
    let mut files = fs.vopen_ops(&requests).unwrap();
    let updates: Vec<_> = files
        .iter()
        .map(|file| {
            vnfs::directory::SetAttrsOp::new(Target::File(file))
                .len(4)
                .uid(unsafe { libc::geteuid() })
                .gid(unsafe { libc::getegid() })
        })
        .collect();
    let _ = vfsi_nfs::compound::thread_compound_stats();
    fs.vset_attrs_ops(&updates).unwrap();
    let compounds = vfsi_nfs::compound::thread_compound_stats().0;
    assert!(
        compounds < 16,
        "64 handle updates should be batched; got {compounds} compounds"
    );
    fs.vclose(&mut files).unwrap();
    fs.remove_tree(&directory).unwrap();
}

#[test]
fn nfs_setattrs_size_requires_a_writable_handle() {
    use vnfs::Vfsi;
    use vnfs::directory::{Permissions, SetAttrsOp};
    use vnfs::files::{OpenFlags, Target};
    let directory = setup_dir("setattrs-readonly-handle");
    let path = format!("{directory}/file");
    let other = format!("{directory}/sibling");
    let fs = Nfs::builder(test_host())
        .version(
            vnfs::nfs::NfsVersion::try_from(
                std::env::var("VNFS_TEST_MINOR")
                    .ok()
                    .map(|minor| minor.parse().unwrap()),
            )
            .unwrap(),
        )
        .connect()
        .unwrap();
    fs.write(path.as_str(), b"original").unwrap();
    fs.write(other.as_str(), b"sibling").unwrap();
    let read_only = fs.open(path.as_str()).unwrap();
    let writable = fs
        .open_with(
            &other,
            vnfs::files::OpenOptions::from_flags(OpenFlags::WRITE),
        )
        .unwrap();

    for ownership in [false, true] {
        let change = |file, size| {
            let update = SetAttrsOp::file(file).len(size);
            if ownership {
                update.gid(unsafe { libc::getegid() })
            } else {
                update
            }
        };
        let results = fs
            .vset_attrs_ops_each(&[change(&read_only, 1), change(&writable, 2)])
            .unwrap();
        let error = results[0].as_ref().unwrap_err();
        assert_eq!(error.state(), vfsi_core::FailureState::NotAttempted);
        assert_eq!(
            vfsi_core::native_status(error.cause()),
            Some(vfsi_core::StatusCode::Errno(libc::EBADF as u32))
        );
        assert!(results[1].is_ok());
        assert_eq!(fs.attrs(Target::file(&read_only)).unwrap().len(), Some(8));
        assert_eq!(fs.attrs(Target::file(&writable)).unwrap().len(), Some(2));
    }

    fs.chmod(Target::file(&read_only), Permissions::from_mode(0o640))
        .unwrap();
    assert_eq!(
        fs.attrs(Target::file(&read_only))
            .unwrap()
            .permissions()
            .unwrap()
            .mode()
            & 0o7777,
        0o640
    );
    fs.vclose(vec![read_only, writable]).unwrap();
    fs.remove_tree(&directory).unwrap();
}

#[path = "support/links.rs"]
mod links_support;

#[test]
fn vector_links_modes_and_capabilities_work_generically_on_nfs() {
    let directory = setup_dir("vector-links-modes");
    let fs = Nfs::builder(test_host())
        .version(match std::env::var("VNFS_TEST_MINOR").as_deref() {
            Ok("1") => vnfs::nfs::NfsVersion::V4_1,
            Ok("2") => vnfs::nfs::NfsVersion::V4_2,
            _ => vnfs::nfs::NfsVersion::Auto,
        })
        .connect()
        .unwrap();
    let caps = fs.capabilities().unwrap();
    assert!(caps.contains(
        vnfs::files::Capabilities::DIRECTORY_HANDLES | vnfs::files::Capabilities::ANCHORED_REMOVAL
    ));
    assert!(!caps.intersects(
        vnfs::files::Capabilities::RENAME_NOREPLACE | vnfs::files::Capabilities::RENAME_EXCHANGE
    ));
    links_support::check_links_and_modes(&fs, &directory);
    fs.remove_tree(&directory).unwrap();
}

#[path = "support/statfs.rs"]
mod statfs_support;

#[test]
fn nfs_merged_metadata_results_preserve_successes_after_missing_paths() {
    use vfsi_nfs::client::{FileRef, NfsClient, PathGetattrOp};
    let directory = setup_dir("merged-metadata-outcomes");
    let mut fs = client();
    for (name, data) in [("one", b"a".as_slice()), ("two", b"bb"), ("three", b"ccc")] {
        write_file(&mut fs, Path::new(&format!("{directory}/{name}")), data);
    }
    let minor = std::env::var("VNFS_TEST_MINOR")
        .unwrap_or_else(|_| "1".into())
        .parse()
        .unwrap();
    let mut raw = NfsClient::connect_minor(&test_host(), minor).unwrap();
    let ops: Vec<_> = ["one", "missing-a", "two", "missing-b", "three"]
        .into_iter()
        .map(|name| PathGetattrOp {
            file: FileRef::Path(format!("{directory}/{name}").into_bytes()),
            attrs: vec![nfsv41_sys::FATTR4_SIZE],
        })
        .collect();
    let _ = vfsi_nfs::compound::thread_compound_stats();
    let results = raw.getattr_path_compound(&ops).unwrap();
    assert_eq!(results.len(), ops.len());
    assert_eq!(vfsi_nfs::compound::thread_compound_stats().0, 3);
    for (index, size) in [(0, 1u64), (2, 2), (4, 3)] {
        assert_eq!(results[index].as_ref().unwrap(), &size.to_be_bytes());
    }
    for index in [1, 3] {
        let error = results[index].as_ref().unwrap_err();
        assert_eq!(error.state(), vfsi_core::FailureState::Failed);
        assert_eq!(error.cause().kind(), std::io::ErrorKind::NotFound);
    }
    raw.set_max_compound_bytes(1);
    let _ = vfsi_nfs::compound::thread_compound_stats();
    assert!(raw.getattr_path_compound(&ops[..1]).is_err());
    assert_eq!(vfsi_nfs::compound::thread_compound_stats().0, 0);
    fs.remove_impl(Path::new(&directory), true).unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn nfs_merged_metadata_results_distinguish_submitted_from_unsent_on_reply_loss() {
    use vfsi_nfs::client::{FileRef, NfsClient, PathGetattrOp};
    let proxy = DropReplyProxy::start(reply_loss_target());
    let minor = std::env::var("VNFS_TEST_MINOR")
        .unwrap_or_else(|_| "1".into())
        .parse()
        .unwrap();
    let mut raw = NfsClient::connect_minor_with_timeouts(
        &proxy.endpoint(),
        minor,
        Duration::from_secs(2),
        Duration::from_millis(500),
    )
    .unwrap();
    raw.test_limit_compound_operations(8);
    let ops: Vec<_> = (0..16)
        .map(|_| PathGetattrOp {
            file: FileRef::Handle(raw.root().clone()),
            attrs: vec![nfsv41_sys::FATTR4_TYPE],
        })
        .collect();
    let before = proxy.replies.load(Ordering::SeqCst);
    proxy.arm();
    let results = raw.getattr_path_compound(&ops).unwrap();
    proxy.wait_for_drop();
    assert_eq!(results.len(), ops.len());
    let states: Vec<_> = results
        .iter()
        .map(|result| result.as_ref().unwrap_err().state())
        .collect();
    let sent = states
        .iter()
        .take_while(|&&state| state == vfsi_core::FailureState::Unknown)
        .count();
    assert!(sent > 0 && sent < ops.len());
    assert!(
        states[sent..]
            .iter()
            .all(|&state| state == vfsi_core::FailureState::NotAttempted)
    );
    assert_eq!(proxy.replies.load(Ordering::SeqCst) - before, 1);
}

#[cfg(feature = "test-faults")]
#[test]
fn metadata_vector_results_preserve_explicit_read_recovery_policy() {
    for reconnect in [false, true] {
        for follow in [false, true] {
            let proxy = DropReplyProxy::start(reply_loss_target());
            let mut options = NfsConnectOptions::default().with_auto_reconnect(reconnect);
            options.minorversion = Some(
                std::env::var("VNFS_TEST_MINOR")
                    .unwrap_or_else(|_| "1".into())
                    .parse()
                    .unwrap(),
            );
            options.request_timeout = Duration::from_millis(500);
            let mut fs = NfsVecFs::connect_with_options(&proxy.endpoint(), options).unwrap();
            let mut attrs = vec![
                VfAttrs {
                    file: FileOperand::from_os_path(Path::new("/")),
                    masks: AttrMask::MODE,
                    ..Default::default()
                };
                3
            ];
            proxy.arm();
            let outcomes = if follow {
                fs.vgetattrs_impl(&mut attrs)
            } else {
                fs.vgetattrs_nofollow_impl(&mut attrs)
            }
            .unwrap();
            proxy.wait_for_drop();
            assert_eq!(outcomes.len(), attrs.len());
            if reconnect {
                assert!(
                    outcomes.iter().all(Result::is_ok),
                    "recovered metadata: {outcomes:?}"
                );
                assert!(attrs.iter().all(|attr| attr.ftype == VfType::Directory));
            } else {
                assert!(
                    outcomes
                        .iter()
                        .all(|outcome| outcome.as_ref().unwrap_err().state()
                            == vfsi_core::FailureState::Unknown)
                );
            }
        }
    }
}

#[cfg(feature = "test-faults")]
#[test]
fn statfs_vector_results_preserve_explicit_read_recovery_policy() {
    for reconnect in [false, true] {
        let proxy = DropReplyProxy::start(reply_loss_target());
        let mut options = NfsConnectOptions::default().with_auto_reconnect(reconnect);
        options.minorversion = Some(
            std::env::var("VNFS_TEST_MINOR")
                .unwrap_or_else(|_| "1".into())
                .parse()
                .unwrap(),
        );
        options.request_timeout = Duration::from_millis(500);
        let mut fs = NfsVecFs::connect_with_options(&proxy.endpoint(), options).unwrap();
        let inputs = vec![FileOperand::from_os_path(Path::new("/")); 3];
        proxy.arm();
        let outcomes = HandleBackend::vstatfs_impl(&mut fs, &inputs).unwrap();
        proxy.wait_for_drop();
        assert_eq!(outcomes.len(), inputs.len());
        if reconnect {
            assert!(
                outcomes.iter().all(Result::is_ok),
                "read recovery must still work: {outcomes:?}"
            );
        } else {
            assert!(
                outcomes
                    .iter()
                    .all(|result| result.as_ref().unwrap_err().state()
                        == vfsi_core::FailureState::Unknown)
            );
        }
    }
}

#[cfg(feature = "test-faults")]
#[test]
fn nfs_metadata_results_distinguish_lost_reply_from_unsubmitted_inputs() {
    use vfsi_nfs::client::{GetattrOp, NfsClient};
    let proxy = DropReplyProxy::start(reply_loss_target());
    let minor = std::env::var("VNFS_TEST_MINOR")
        .unwrap_or_else(|_| "1".into())
        .parse()
        .unwrap();
    let mut raw = NfsClient::connect_minor_with_timeouts(
        &proxy.endpoint(),
        minor,
        Duration::from_secs(2),
        Duration::from_millis(500),
    )
    .unwrap();
    let limit = raw.test_limit_compound_operations(8);
    let submitted = (limit - 1) / 2;
    let ops: Vec<_> = (0..submitted + 4)
        .map(|_| GetattrOp {
            fh: raw.root().clone(),
            attrs: vec![nfsv41_sys::FATTR4_TYPE],
        })
        .collect();
    let before = proxy.replies.load(Ordering::SeqCst);
    proxy.arm();
    let results = raw.getattr_many_with_bitmap(&ops).unwrap();
    proxy.wait_for_drop();
    assert_eq!(results.len(), ops.len());
    for (index, result) in results.iter().enumerate() {
        let error = result.as_ref().unwrap_err();
        assert_eq!(
            error.state(),
            if index < submitted {
                vfsi_core::FailureState::Unknown
            } else {
                vfsi_core::FailureState::NotAttempted
            }
        );
        assert!(vfsi_core::transport_kind(error.cause()).is_some());
    }
    assert_eq!(
        proxy.replies.load(Ordering::SeqCst) - before,
        1,
        "lost metadata must not replay"
    );
}

#[test]
fn nfs_metadata_results_retain_successes_after_stale_handles() {
    use vfsi_nfs::client::{GetattrOp, NfsClient};
    let directory = setup_dir("metadata-results-stale");
    let mut fs = client();
    let stale_path = format!("{directory}/stale");
    write_file(&mut fs, Path::new(&stale_path), b"old");
    let minor = std::env::var("VNFS_TEST_MINOR")
        .unwrap_or_else(|_| "1".into())
        .parse()
        .unwrap();
    let mut raw = NfsClient::connect_minor(&test_host(), minor).unwrap();
    let mut stale = raw.root().clone();
    for component in stale_path.split('/').filter(|part| !part.is_empty()) {
        stale = raw.lookup(&stale, component.as_bytes()).unwrap();
    }
    fs.unlink_impl(Path::new(&stale_path)).unwrap();
    let root = raw.root().clone();
    let ops: Vec<_> = [root.clone(), stale.clone(), root.clone(), stale, root]
        .into_iter()
        .map(|fh| GetattrOp {
            fh,
            attrs: vec![nfsv41_sys::FATTR4_TYPE],
        })
        .collect();
    let _ = vfsi_nfs::compound::thread_compound_stats();
    let results = raw.getattr_many_with_bitmap(&ops).unwrap();
    let compounds = vfsi_nfs::compound::thread_compound_stats().0;
    assert_eq!(results.len(), ops.len());
    for index in [0, 2, 4] {
        assert!(
            results[index].is_ok(),
            "input {index}: {:?}",
            results[index]
        );
    }
    for index in [1, 3] {
        let error = results[index].as_ref().unwrap_err();
        assert_eq!(error.state(), vfsi_core::FailureState::Failed);
        assert_eq!(
            vfsi_core::native_status(error.cause()),
            Some(vfsi_core::StatusCode::Nfs(
                nfsv41_sys::nfsstat4_NFS4ERR_STALE
            ))
        );
    }
    assert_eq!(
        compounds, 3,
        "one batched suffix submission after each stale input"
    );
    assert!(raw.getattr_many_with_bitmap(&[]).unwrap().is_empty());
    raw.set_max_compound_bytes(1);
    let _ = vfsi_nfs::compound::thread_compound_stats();
    assert!(raw.getattr_many_with_bitmap(&ops).is_err());
    assert_eq!(
        vfsi_nfs::compound::thread_compound_stats().0,
        0,
        "outer rejection must not dispatch"
    );
    fs.remove_impl(Path::new(&directory), true).unwrap();
}

#[test]
fn filesystem_stats_nfs_vectors() {
    let directory = setup_dir("filesystem-stats");
    let version = match std::env::var("VNFS_TEST_MINOR").as_deref() {
        Ok("1") => vnfs::nfs::NfsVersion::V4_1,
        Ok("2") => vnfs::nfs::NfsVersion::V4_2,
        _ => vnfs::nfs::NfsVersion::Auto,
    };
    let fs = Nfs::builder(test_host())
        .version(version)
        .connect()
        .unwrap();
    let other = Nfs::builder(test_host())
        .version(version)
        .connect()
        .unwrap();
    statfs_support::check(&fs, &other, &directory);
    let paths: Vec<_> = (1..64).map(|i| format!("{directory}/stats-{i}")).collect();
    let mut files = fs.vopen(&paths).unwrap();
    let targets: Vec<_> = files.iter().map(vnfs::files::Target::File).collect();
    let _ = vfsi_nfs::compound::thread_compound_stats();
    let stats = fs.vfilesystem_stats(&targets).unwrap();
    let compounds = vfsi_nfs::compound::thread_compound_stats().0;
    assert!(
        compounds < 16,
        "statistics must batch 63 handles, got {compounds}"
    );
    assert!(stats[0].max_file_size().unwrap() > 0);
    assert!(stats[0].block_size().is_none());
    assert!(stats[0].read_only().is_none());
    fs.vclose(&mut files).unwrap();
    fs.remove_tree(directory).unwrap();
}

#[test]
fn copy_options_nfs_mixed_source_symlinks_and_extents() {
    let directory = setup_dir("copy-options-mixed");
    let mut fs = client();
    let source = format!("{directory}/source");
    let link = format!("{directory}/link");
    let dangling = format!("{directory}/dangling");
    write_file(&mut fs, Path::new(&source), b"0123456789");
    fs.symlink_raw_impl(Path::new("source"), Path::new(&link))
        .unwrap();
    fs.symlink_raw_impl(Path::new("missing-target"), Path::new(&dangling))
        .unwrap();
    let options = CopyOptions::new().with_follow_source_symlinks(false);
    let mut pairs: Vec<_> = (0..17)
        .map(|i| ExtentPair::new(&source, 2, &format!("{directory}/copy-{i}"), 0, Some(4)))
        .collect();
    pairs.push(ExtentPair::new(
        &link,
        0,
        &format!("{directory}/link-copy"),
        0,
        None,
    ));
    pairs.push(ExtentPair::new(
        &dangling,
        99,
        &format!("{directory}/dangling-copy"),
        100,
        Some(0),
    ));
    pairs.push(ExtentPair::new(
        &source,
        5,
        &format!("{directory}/last-copy"),
        0,
        Some(3),
    ));
    {
        let copy_pairs = &pairs;
        vfsi_core::internal::collect_vec_result(
            fs.vcopy_impl(copy_pairs, options),
            copy_pairs.len(),
        )
        .map(|_| ())
    }
    .unwrap();
    for pair in &pairs[..17] {
        assert_eq!(read_all(&mut fs, &pair.dst_path), b"2345");
    }
    assert_eq!(
        fs.readlink_raw_impl(&pairs[17].dst_path).unwrap(),
        b"source"
    );
    assert_eq!(
        fs.readlink_raw_impl(&pairs[18].dst_path).unwrap(),
        b"missing-target"
    );
    assert_eq!(read_all(&mut fs, &pairs[19].dst_path), b"567");
    let followed = format!("{directory}/followed");
    {
        let copy_pairs = &[ExtentPair::new(&link, 0, &followed, 0, None)];
        vfsi_core::internal::collect_vec_result(
            fs.vcopy_impl(copy_pairs, CopyOptions::new()),
            copy_pairs.len(),
        )
        .map(|_| ())
    }
    .unwrap();
    assert_eq!(read_all(&mut fs, Path::new(&followed)), b"0123456789");
    // A failure in a symlink run must retain its original input index.
    let error = {
        let copy_pairs = &[
            ExtentPair::new(&source, 0, &format!("{directory}/prefix"), 0, None),
            pairs[18].clone(),
        ];
        vfsi_core::internal::collect_vec_result(
            fs.vcopy_impl(copy_pairs, options),
            copy_pairs.len(),
        )
        .map(|_| ())
    }
    .unwrap_err();
    assert_eq!(error.index(), Some(1));
    assert_eq!(test_native_code(error.cause()), libc::EEXIST as u32);
    // A failure in a data run after a link must also retain its input index.
    let error = {
        let copy_pairs = &[
            ExtentPair::new(&link, 0, &format!("{directory}/second-link"), 0, None),
            ExtentPair::new(
                &source,
                0,
                &format!("{directory}/missing-parent/output"),
                0,
                None,
            ),
        ];
        vfsi_core::internal::collect_vec_result(
            fs.vcopy_impl(copy_pairs, options),
            copy_pairs.len(),
        )
        .map(|_| ())
    }
    .unwrap_err();
    assert_eq!(error.index(), Some(1));
    {
        let copy_pairs = &[];
        vfsi_core::internal::collect_vec_result(
            fs.vcopy_impl(copy_pairs, options),
            copy_pairs.len(),
        )
        .map(|_| ())
    }
    .unwrap();
    {
        let remove_roots: &[&std::path::Path] = &[Path::new(&directory)];
        vfsi_core::internal::collect_vec_result(
            fs.remove_paths_impl(remove_roots, true),
            remove_roots.len(),
        )
        .map(|_| ())
    }
    .unwrap();
}

#[path = "support/directory_handles.rs"]
mod portable_directory_handles;

#[test]
fn portable_directory_vectors_preflight_and_retain_identity() {
    let root = setup_dir("portable_directory_vectors");
    let version = match std::env::var("VNFS_TEST_MINOR").as_deref() {
        Ok("1") => vnfs::nfs::NfsVersion::V4_1,
        Ok("2") => vnfs::nfs::NfsVersion::V4_2,
        _ => vnfs::nfs::NfsVersion::Auto,
    };
    let fs = Nfs::builder(test_host())
        .version(version)
        .root(root.as_str())
        .connect()
        .unwrap();
    let other = Nfs::builder(test_host())
        .version(version)
        .root(root.as_str())
        .connect()
        .unwrap();
    portable_directory_handles::check(&fs, &other, &fs, &fs);
    drop(other);
    drop(fs);
    let mut c = client();
    c.remove_impl(Path::new(&root), true).unwrap();
}

#[cfg(all(feature = "auto", target_os = "linux"))]
#[test]
#[ignore = "requires VFSI_AUTO_TEST_MOUNT pointing to a direct NFS mount"]
fn portable_auto_directory_vectors_preflight_and_retain_identity() {
    let mount = std::env::var("VFSI_AUTO_TEST_MOUNT").expect("NFS mount fixture");
    let root = tempfile::tempdir_in(mount).unwrap();
    let fs = vnfs::mounted::Auto::new(root.path()).unwrap();
    let other = vnfs::mounted::Auto::new(root.path()).unwrap();
    require_auto_nfs_route(&fs, Path::new("/"));
    // Create and rename through the kernel namespace so Auto's host-side route
    // discovery observes its own fixture changes. Check post-removal state via
    // direct NFS to avoid assuming kernel/direct-client cache coherence.
    let namespace = vnfs::posix::Posix::new(root.path()).unwrap();
    let verify = Nfs::from_mount(root.path()).unwrap();
    portable_directory_handles::check(&fs, &other, &namespace, &verify);
}

#[test]
fn ordered_directory_walk_does_not_follow_replaced_children_or_ancestors() {
    for replacement in [ReplacedDirectory::Child, ReplacedDirectory::Ancestor] {
        directory_replacement_is_not_followed(DirectoryVisit::Ordered, replacement);
    }
}

#[test]
fn recursive_admission_batches_anchored_children_without_repeated_path_resolution() {
    use vnfs::directory::{ListDirControl, ListDirOptions, TraversalCompletion};
    let version = vnfs::nfs::NfsVersion::try_from(
        std::env::var("VNFS_TEST_MINOR")
            .ok()
            .map(|value| value.parse().unwrap()),
    )
    .unwrap();
    let telemetry = vnfs::nfs::Telemetry::default();
    let fs = Nfs::builder(test_host())
        .version(version)
        .telemetry(telemetry.clone())
        .connect()
        .unwrap();
    let root = workdir("recursive-admission");
    fs.create_dir_all(&root).unwrap();
    for i in 0..64 {
        fs.mkdir(format!("{root}/d{i:02}")).unwrap();
    }
    let excluded = format!("{root}/excluded");
    fs.mkdir(&excluded).unwrap();
    let before = telemetry.snapshot();
    let mut visited = std::collections::HashSet::new();
    let result = fs.walk_pages(
        &[&root],
        ListDirOptions::new().with_recursive(true),
        |index, page| {
            assert_eq!(index, 0);
            assert_ne!(page.path, Path::new(&excluded));
            visited.insert(page.path.clone());
            Ok(ListDirControl::Prune(
                page.entries
                    .iter()
                    .filter(|entry| entry.path() == Path::new(&excluded))
                    .map(|entry| entry.path().to_path_buf())
                    .collect(),
            ))
        },
    );
    let stats = telemetry.snapshot();
    let calls = stats.calls - before.calls;
    let operations = stats.operations - before.operations;
    fs.remove_tree(&root).unwrap();
    assert_eq!(result.unwrap(), [TraversalCompletion::Complete]);
    assert_eq!(visited.len(), 65);
    assert!(
        calls > 0 && calls < 20,
        "64 child directories should share compounds: {stats:?}"
    );
    eprintln!("recursive admission: calls={calls}, operations={operations}");
    assert_eq!(
        stats.nfs_errors - before.nfs_errors,
        0,
        "no RESOURCE probes on directory cohorts"
    );
    assert!(
        stats.max_operations <= 100,
        "bounded anchored directory cohorts: {stats:?}"
    );
    assert!(
        operations > 0 && operations < 500,
        "child descent must reuse anchored seeds: {stats:?}"
    );
}

#[cfg(all(feature = "auto", target_os = "linux"))]
#[test]
#[ignore = "requires VFSI_AUTO_TEST_MOUNT pointing to a direct NFS mount"]
fn shared_pruning_contract_on_auto_nfs() {
    let mount = std::env::var("VFSI_AUTO_TEST_MOUNT").expect("NFS mount fixture");
    let root = tempfile::tempdir_in(mount).unwrap();
    // Match the live Auto fixtures: retain a stable host root and allow the
    // kernel/server metadata view of a freshly created NFS directory to settle.
    // Retry only this read-only eligibility probe, never traversal or mutations.
    let fs = vnfs::mounted::Auto::new("/").unwrap();
    require_auto_nfs_route(&fs, root.path());
    let fixture = vnfs::posix::Posix::new("/").unwrap();
    let base = root.path().join("pruning");
    vfsi_sync::test_support::run_pruning_suite(&fs, &fixture, base.to_str().unwrap(), true);
    fs.remove_tree(&base).unwrap();
}

#[cfg(all(feature = "auto", target_os = "linux"))]
fn require_auto_nfs_route(fs: &vnfs::mounted::Auto, path: &Path) {
    let mut route = fs.route_for(path);
    for delay_ms in [5, 20, 100] {
        if matches!(route, vnfs::mounted::AutoRoute::DirectNfs { .. }) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(delay_ms));
        route = fs.route_for(path);
    }
    assert!(
        matches!(route, vnfs::mounted::AutoRoute::DirectNfs { .. }),
        "expected direct NFS for {path:?}, got {route:?}"
    );
}

#[path = "support/metadata_results.rs"]
mod metadata_results_support;

#[test]
fn public_metadata_outcomes_nfs_preserve_siblings_and_handles() {
    let directory = setup_dir("public-metadata-outcomes");
    let version = if std::env::var("VNFS_TEST_MINOR").as_deref() == Ok("2") {
        vnfs::nfs::NfsVersion::V4_2
    } else {
        vnfs::nfs::NfsVersion::V4_1
    };
    let fs = Nfs::builder(test_host())
        .version(version)
        .connect()
        .unwrap();
    let other = Nfs::builder(test_host())
        .version(version)
        .connect()
        .unwrap();
    metadata_results_support::check(&fs, &other, &directory);
    fs.remove_tree(directory).unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn nfs_descriptor_read_results_distinguish_lost_reply_from_unsent_inputs() {
    use vfsi_nfs::client::{NfsClient, ReadOp};
    // Root handles suffice: the response is deliberately lost before decoding.
    // No target mutation or descriptor lifetime is involved.
    for borrowed in [false, true] {
        let proxy = DropReplyProxy::start(reply_loss_target());
        let minor = std::env::var("VNFS_TEST_MINOR")
            .unwrap_or_else(|_| "1".into())
            .parse()
            .unwrap();
        let mut raw = NfsClient::connect_minor_with_timeouts(
            &proxy.endpoint(),
            minor,
            Duration::from_secs(2),
            Duration::from_millis(500),
        )
        .unwrap();
        let limit = raw.test_limit_compound_operations(8);
        let submitted = (limit - 1) / 2;
        let ops: Vec<_> = (0..submitted + 4)
            .map(|_| ReadOp {
                fh: raw.root().clone(),
                stateid: nfsv41_sys::stateid4 {
                    seqid: 0,
                    other: [0; 12],
                },
                offset: 0,
                count: 1,
            })
            .collect();
        let before = proxy.replies.load(Ordering::SeqCst);
        proxy.arm();
        let results = if borrowed {
            raw.readv_into(&ops, |_, _| panic!("lost data cannot reach caller storage"))
                .map(|results| {
                    results
                        .into_iter()
                        .map(|result| result.map(|_| ()))
                        .collect::<Vec<_>>()
                })
        } else {
            raw.readv(&ops).map(|results| {
                results
                    .into_iter()
                    .map(|result| result.map(|_| ()))
                    .collect::<Vec<_>>()
            })
        }
        .unwrap();
        proxy.wait_for_drop();
        assert_eq!(results.len(), ops.len());
        for (index, result) in results.iter().enumerate() {
            let error = result.as_ref().unwrap_err();
            assert_eq!(
                error.state(),
                if index < submitted {
                    vfsi_core::FailureState::Unknown
                } else {
                    vfsi_core::FailureState::NotAttempted
                }
            );
            assert!(vfsi_core::transport_kind(error.cause()).is_some());
        }
        assert_eq!(
            proxy.replies.load(Ordering::SeqCst) - before,
            1,
            "lost READ responses must not trigger automatic replay"
        );
    }
}

#[test]
fn nfs_descriptor_read_results_retain_successes_after_stale_handles() {
    use vfsi_nfs::client::{NfsClient, OpenCreate, ReadOp};
    let directory = setup_dir("read-results-stale");
    let mut fs = client();
    let live_path = format!("{directory}/live");
    let stale_path = format!("{directory}/stale");
    write_file(&mut fs, Path::new(&live_path), b"contents");
    write_file(&mut fs, Path::new(&stale_path), b"old");
    let minor = std::env::var("VNFS_TEST_MINOR")
        .unwrap_or_else(|_| "1".into())
        .parse()
        .unwrap();
    let mut raw = NfsClient::connect_minor(&test_host(), minor).unwrap();
    let mut parent = raw.root().clone();
    for component in directory.split('/').filter(|part| !part.is_empty()) {
        parent = raw.lookup(&parent, component.as_bytes()).unwrap();
    }
    let stale = raw.lookup(&parent, b"stale").unwrap();
    fs.unlink_impl(Path::new(&stale_path)).unwrap();
    let (live, stateid) = raw
        .open(
            &parent,
            b"live",
            nfsv41_sys::OPEN4_SHARE_ACCESS_READ,
            OpenCreate::NoCreate,
        )
        .unwrap();
    let ops: Vec<_> = [
        live.clone(),
        stale.clone(),
        live.clone(),
        stale,
        live.clone(),
    ]
    .into_iter()
    .map(|fh| ReadOp {
        fh,
        stateid,
        offset: 0,
        count: 8,
    })
    .collect();
    for borrowed in [false, true] {
        let mut destinations = vec![Vec::new(); ops.len()];
        let _ = vfsi_nfs::compound::thread_compound_stats();
        let outcomes = if borrowed {
            raw.readv_into(&ops, |index, data| {
                destinations[index].extend_from_slice(data);
                Ok(())
            })
            .map(|results| {
                results
                    .into_iter()
                    .map(|result| result.map(|(len, _)| len))
                    .collect::<Vec<_>>()
            })
        } else {
            raw.readv(&ops).map(|results| {
                results
                    .into_iter()
                    .map(|result| {
                        result.map(|(data, _)| {
                            assert_eq!(data, b"contents");
                            data.len()
                        })
                    })
                    .collect::<Vec<_>>()
            })
        }
        .unwrap();
        assert_eq!(outcomes.len(), ops.len());
        assert_eq!(vfsi_nfs::compound::thread_compound_stats().0, 3);
        for index in [0, 2, 4] {
            assert_eq!(*outcomes[index].as_ref().unwrap(), 8);
            if borrowed {
                assert_eq!(destinations[index], b"contents");
            }
        }
        for index in [1, 3] {
            let error = outcomes[index].as_ref().unwrap_err();
            assert_eq!(error.state(), vfsi_core::FailureState::Failed);

            assert!(destinations[index].is_empty());
        }
    }
    #[cfg(feature = "test-faults")]
    {
        raw.inject_resource_rejection_once(b"readv");
        let healthy: Vec<_> = (0..3)
            .map(|_| ReadOp {
                fh: live.clone(),
                stateid,
                offset: 0,
                count: 8,
            })
            .collect();
        let retries = raw.readv(&healthy).unwrap();
        assert!(retries.iter().all(Result::is_ok));
        assert!(!raw.resource_rejection_pending());
    }
    raw.set_max_compound_bytes(1);
    let _ = vfsi_nfs::compound::thread_compound_stats();
    assert!(raw.readv(&ops).is_err());
    assert_eq!(vfsi_nfs::compound::thread_compound_stats().0, 0);
    raw.set_max_compound_bytes(0);
    raw.close(&live, &stateid).unwrap();
    fs.remove_impl(Path::new(&directory), true).unwrap();
}

#[test]
fn nfs_merged_path_read_results_keep_successes_after_missing_inputs() {
    use vfsi_nfs::client::{CloseOp, FileRef, NfsClient, PathReadOp};
    let directory = setup_dir("merged-path-read-outcomes");
    let mut fs = client();
    for (name, data) in [("one", b"a".as_slice()), ("two", b"bb"), ("three", b"ccc")] {
        write_file(&mut fs, Path::new(&format!("{directory}/{name}")), data);
    }
    let minor = std::env::var("VNFS_TEST_MINOR")
        .unwrap_or_else(|_| "1".into())
        .parse()
        .unwrap();
    let mut raw = NfsClient::connect_minor(&test_host(), minor).unwrap();
    let ops: Vec<_> = ["one", "missing-a", "two", "missing-b", "three"]
        .into_iter()
        .map(|name| PathReadOp {
            file: FileRef::Path(format!("{directory}/{name}").into_bytes()),
            offset: 0,
            count: 4,
            stateid: None,
        })
        .collect();
    for close in [false, true] {
        let _ = vfsi_nfs::compound::thread_compound_stats();
        let outcome = raw.readv_path_compound(&ops, close).unwrap();
        assert_eq!(outcome.results.len(), ops.len());
        assert_eq!(vfsi_nfs::compound::thread_compound_stats().0, 3);
        assert!(outcome.close_failed.is_none());
        for (index, data) in [(0, b"a".as_slice()), (2, b"bb"), (4, b"ccc")] {
            assert_eq!(&outcome.results[index].as_ref().unwrap().0, data);
            assert!(outcome.results[index].as_ref().unwrap().1);
        }
        for index in [1, 3] {
            let error = outcome.results[index].as_ref().unwrap_err();
            assert_eq!(error.state(), vfsi_core::FailureState::Failed);
            assert_eq!(error.cause().kind(), std::io::ErrorKind::NotFound);
        }
        let closes: Vec<_> = outcome
            .opened
            .into_iter()
            .map(|(fh, stateid)| CloseOp { fh, stateid })
            .collect();
        raw.close_many_path(&closes).unwrap();
    }
    raw.set_max_compound_bytes(1);
    let _ = vfsi_nfs::compound::thread_compound_stats();
    assert!(raw.readv_path_compound(&ops[..1], false).is_err());
    assert_eq!(vfsi_nfs::compound::thread_compound_stats().0, 0);
    fs.remove_impl(Path::new(&directory), true).unwrap();
}

#[cfg(feature = "test-faults")]
#[test]
fn nfs_merged_path_read_results_keep_submission_boundaries_on_reply_loss() {
    use vfsi_nfs::client::{FileRef, NfsClient, PathReadOp};
    for count in [0, 1] {
        let proxy = DropReplyProxy::start(reply_loss_target());
        let minor = std::env::var("VNFS_TEST_MINOR")
            .unwrap_or_else(|_| "1".into())
            .parse()
            .unwrap();
        let mut raw = NfsClient::connect_minor_with_timeouts(
            &proxy.endpoint(),
            minor,
            Duration::from_secs(2),
            Duration::from_millis(500),
        )
        .unwrap();
        raw.test_limit_compound_operations(16);
        let ops: Vec<_> = (0..16)
            .map(|_| PathReadOp {
                file: FileRef::Handle(raw.root().clone()),
                offset: 0,
                count,
                stateid: None,
            })
            .collect();
        let before = proxy.replies.load(Ordering::SeqCst);
        proxy.arm();
        let outcome = raw.readv_path_compound(&ops, true).unwrap();
        proxy.wait_for_drop();
        assert_eq!(outcome.results.len(), ops.len());
        let states: Vec<_> = outcome
            .results
            .iter()
            .map(|result| result.as_ref().unwrap_err().state())
            .collect();
        let sent = states
            .iter()
            .take_while(|&&state| state == vfsi_core::FailureState::Unknown)
            .count();
        assert!(sent > 0 && sent < ops.len());
        assert!(
            states[sent..]
                .iter()
                .all(|&state| state == vfsi_core::FailureState::NotAttempted)
        );
        assert!(outcome.opened.is_empty());
        assert_eq!(
            proxy.replies.load(Ordering::SeqCst) - before,
            1,
            "lost reads must not replay"
        );
    }
}

#[path = "support/read_results.rs"]
mod read_results_support;

#[test]
fn public_mixed_read_outcomes_nfs_preserve_each_input() {
    let directory = setup_dir("public-read-outcomes");
    let version = if std::env::var("VNFS_TEST_MINOR").as_deref() == Ok("2") {
        vnfs::nfs::NfsVersion::V4_2
    } else {
        vnfs::nfs::NfsVersion::V4_1
    };
    let fs = Nfs::builder(test_host())
        .version(version)
        .connect()
        .unwrap();
    let other = Nfs::builder(test_host())
        .version(version)
        .connect()
        .unwrap();
    read_results_support::check(&fs, &other, &directory);
    fs.remove_tree(directory).unwrap();
}

#[test]
fn public_sync_outcomes_nfs_preserve_valid_siblings() {
    let directory = setup_dir("public-sync-outcomes");
    let version = if std::env::var("VNFS_TEST_MINOR").as_deref() == Ok("2") {
        vnfs::nfs::NfsVersion::V4_2
    } else {
        vnfs::nfs::NfsVersion::V4_1
    };
    let fs = Nfs::builder(test_host())
        .version(version)
        .connect()
        .unwrap();
    let other = Nfs::builder(test_host())
        .version(version)
        .connect()
        .unwrap();
    vfsi_sync::test_support::public_sync_outcomes(&fs, &other, &directory);
    fs.remove_tree(directory).unwrap();
}

#[test]
fn public_close_outcomes_nfs_preserve_valid_siblings() {
    let directory = setup_dir("public-close-outcomes");
    let version = if std::env::var("VNFS_TEST_MINOR").as_deref() == Ok("2") {
        vnfs::nfs::NfsVersion::V4_2
    } else {
        vnfs::nfs::NfsVersion::V4_1
    };
    let fs = Nfs::builder(test_host())
        .version(version)
        .connect()
        .unwrap();
    let other = Nfs::builder(test_host())
        .version(version)
        .connect()
        .unwrap();
    vfsi_sync::test_support::public_close_outcomes(&fs, &other, &directory);
    fs.remove_tree(directory).unwrap();
}

#[path = "support/write_results.rs"]
mod write_results_support;

#[test]
fn public_nfs_write_outcomes_preserve_each_input() {
    let directory = setup_dir("public-write-outcomes");
    let version = if std::env::var("VNFS_TEST_MINOR").as_deref() == Ok("2") {
        vnfs::nfs::NfsVersion::V4_2
    } else {
        vnfs::nfs::NfsVersion::V4_1
    };
    let fs = Nfs::builder(test_host())
        .version(version)
        .connect()
        .unwrap();
    let other = Nfs::builder(test_host())
        .version(version)
        .connect()
        .unwrap();
    write_results_support::check(&fs, &other, &directory, vfsi_core::FailureState::Failed);
    fs.remove_tree(directory).unwrap();
}

#[path = "support/removal_results.rs"]
mod removal_results;

#[test]
fn public_removal_results_preserve_independent_roots() {
    let root = setup_dir("public_removal_results");
    let version = match std::env::var("VNFS_TEST_MINOR").as_deref() {
        Ok("1") => vnfs::nfs::NfsVersion::V4_1,
        Ok("2") => vnfs::nfs::NfsVersion::V4_2,
        _ => vnfs::nfs::NfsVersion::Auto,
    };
    let fs = Nfs::builder(test_host())
        .version(version)
        .connect()
        .unwrap();
    let file = format!("{root}/single-compound");
    fs.write(&file, b"x").unwrap();
    let _ = vfsi_nfs::compound::thread_compound_stats();
    fs.remove(&file).unwrap();
    assert_eq!(
        vfsi_nfs::compound::thread_compound_stats().0,
        1,
        "remove should not issue a separate metadata request"
    );
    removal_results::check(&fs, &root);
    fs.remove_tree(&root).unwrap();
}

#[test]
fn public_nfs_directory_outcomes_preserve_siblings_and_cursors() {
    let root = setup_dir("public_directory_results");
    let version = match std::env::var("VNFS_TEST_MINOR").as_deref() {
        Ok("1") => vnfs::nfs::NfsVersion::V4_1,
        Ok("2") => vnfs::nfs::NfsVersion::V4_2,
        _ => vnfs::nfs::NfsVersion::Auto,
    };
    let fs = Nfs::builder(test_host())
        .version(version)
        .connect()
        .unwrap();
    let other = Nfs::builder(test_host())
        .version(version)
        .connect()
        .unwrap();
    vfsi_sync::test_support::public_directory_results(&fs, &other, &root, true);
    fs.remove_tree(&root).unwrap();
}

#[test]
fn public_nfs_stream_outcomes_preserve_siblings_and_delivery_progress() {
    let root = setup_dir("public_stream_results");
    let fs = Nfs::builder(test_host()).connect().unwrap();
    vfsi_sync::test_support::public_stream_results(&fs, &root);
    fs.remove_tree(&root).unwrap();
}

#[test]
fn directory_walk_follows_only_selected_links_and_prunes_loops() {
    use vnfs::directory::{WalkControl, WalkOptions};
    let root = setup_dir("walk-links");
    let fs = Nfs::builder(test_host())
        .version(
            vnfs::nfs::NfsVersion::try_from(
                std::env::var("VNFS_TEST_MINOR")
                    .ok()
                    .map(|s| s.parse().unwrap()),
            )
            .unwrap(),
        )
        .connect()
        .unwrap();
    fs.create_dir_all(format!("{root}/tree/sub")).unwrap();
    fs.write(format!("{root}/tree/sub/file"), b"ok").unwrap();
    fs.symlink("tree", format!("{root}/alias")).unwrap();
    fs.symlink("..", format!("{root}/tree/sub/up")).unwrap();
    let options = WalkOptions::tree()
        .with_same_file_system(true)
        .with_include_root(true)
        .with_follow_root_links(true)
        .with_follow_links(true);
    let alias = format!("{root}/alias");
    let mut visited = Vec::new();
    let error = fs
        .walk(&alias, options.with_sort_by_name(true), |e| {
            visited.push((
                e.entry.path().strip_prefix(&alias).unwrap().to_owned(),
                e.path_is_symlink,
            ));
            Ok(WalkControl::Continue)
        })
        .unwrap_err();
    assert_eq!(
        vfsi_core::internal::errors::to_errno(&error),
        libc::ELOOP,
        "{error:?} {visited:?}"
    );
    assert_eq!(
        visited,
        [
            (PathBuf::new(), true),
            ("sub".into(), false),
            ("sub/file".into(), false)
        ]
    );
    fs.remove_tree(root).unwrap();
}

#[path = "support/removal.rs"]
mod removal;

#[test]
fn recursive_remove_public_parity() {
    let root = setup_dir("remove-parity");
    let fs = file_helper_client();
    removal::check_empty_path(&file_helper_client_at(&root));
    removal::check(&fs, Path::new(&root));
    fs.remove_tree(&root).unwrap();
}

#[test]
fn recursive_remove_batches_sibling_listings_without_losing_nested_work() {
    use std::num::NonZeroUsize;
    use vnfs::directory::RemoveOptions;
    let root = setup_dir("remove-batch");
    let metrics = vnfs::nfs::Telemetry::default();
    let minor = std::env::var("VNFS_TEST_MINOR")
        .ok()
        .map(|s| s.parse().unwrap());
    let fs = Nfs::builder(test_host())
        .version(vnfs::nfs::NfsVersion::try_from(minor).unwrap())
        .telemetry(metrics.clone())
        .connect()
        .unwrap();
    let run = |width| {
        let tree = format!("{root}/tree");
        for i in 0..12 {
            let path = format!("{tree}/{i}/nested");
            fs.create_dir_all(&path).unwrap();
            fs.write(format!("{path}/file-{i}"), b"x").unwrap();
        }
        let before = metrics.snapshot().calls;
        fs.remove_tree_with(
            &tree,
            RemoveOptions::new().with_parallelism(NonZeroUsize::new(width).unwrap()),
        )
        .unwrap();
        let calls = metrics.snapshot().calls - before;
        assert!(fs.list(&root).unwrap().is_empty());
        calls
    };
    let serial = run(1);
    let grouped = run(4);
    assert!(grouped < serial, "grouped {grouped}, serial {serial}");
    fs.remove_tree(root).unwrap();
}
