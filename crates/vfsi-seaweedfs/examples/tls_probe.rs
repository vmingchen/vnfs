//! Mutual TLS probe for the isolated SeaweedFS fixture.
#[cfg(not(target_os = "linux"))]
fn main() {
    panic!("Linux required")
}
#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use vfsi_seaweedfs::{ScalarExt, SeaweedFs, Tls, VfsiExt};
    let ca = std::fs::read("ca.crt")?;
    let cert = std::fs::read("reader.crt")?;
    let key = std::fs::read("reader.key")?;
    let token = std::fs::read_to_string("reader.token")?;
    let connect = |tls| {
        SeaweedFs::builder("127.0.0.1:28897")
            .read_only()
            .root("/probe")
            .tls(tls)
            .connect()
    };
    assert!(
        connect(Tls::new(&ca)?.with_filer_token(&token)?).is_err(),
        "missing client identity accepted"
    );
    assert!(
        connect(Tls::mutual(std::fs::read("other.crt")?, &cert, &key)?.with_filer_token(&token)?)
            .is_err(),
        "unknown issuer accepted"
    );
    let identity = || Tls::mutual(&ca, &cert, &key);
    for invalid in [identity()?, identity()?.with_filer_token("invalid")?] {
        assert_eq!(
            connect(invalid)
                .map(|_| ())
                .expect_err("missing or invalid bearer accepted")
                .kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }
    let scoped = || identity()?.with_filer_token(&token);
    let restricted = connect(scoped()?.with_volume_endpoints(["127.0.0.1:1"])?)?;
    assert_eq!(restricted.list("/")?.len(), 2);
    assert_eq!(
        restricted.read("data").unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    let reader = connect(scoped()?.with_volume_endpoints(["127.0.0.1:18097"])?)?;
    assert_eq!(reader.list("/")?.len(), 2);
    // Scoped tokens authorize ordinary listings but deny recursive RPCs.
    assert_eq!(reader.tree("/")?[0].entries.len(), 2);
    let data = std::fs::read("expected.bin")?;
    let file = reader.open("data")?;
    let small = reader.vread_ops(
        [vfsi_seaweedfs::api::ReadOp::range(&file, 31, 128)],
        Default::default(),
    );
    if std::env::args().nth(1).as_deref() == Some("wrong-volume") {
        assert!(small.is_err());
        assert!(reader.vread(&["data", "data"]).is_err());
        println!("rejected volume with incorrect SAN");
        return Ok(());
    }
    assert_eq!(small?[0].data().unwrap(), &data[31..159]);
    let watched = SeaweedFs::builder("127.0.0.1:28897")
        .read_only()
        .root("/probe")
        .tls(scoped()?.with_volume_endpoints(["127.0.0.1:18097"])?)
        .cache(1 << 20, std::time::Duration::from_secs(5))
        .watch_metadata()
        .connect()?;
    assert_eq!(watched.list("/")?.len(), 2);
    drop(watched);
    let text = b"record-1\n".repeat(32768);
    assert_eq!(reader.read("log.txt")?, text);
    let part = reader.vread_ops(
        [vfsi_seaweedfs::api::ReadOp::range(
            &reader.open("log.txt")?,
            4091,
            128,
        )],
        Default::default(),
    )?;
    assert_eq!(part[0].data().unwrap(), &text[4091..4219]);
    assert_eq!(reader.read("data")?, data);
    assert_eq!(reader.vread(&["data", "data"])?, [data.clone(), data]);
    println!("mutual TLS metadata, volume reads, identity checks and scoped tokens passed");
    Ok(())
}
