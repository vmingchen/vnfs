//! Exercise scoped writes only on the disposable companion TLS fixture.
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
    let token = std::fs::read_to_string("writer.token")?;
    let endpoints = ["127.0.0.1:18097"];
    let identity = || Tls::mutual(&ca, &cert, &key);
    let grant = |token: &str| identity()?.with_filer_token(token);
    let client = |tls| {
        SeaweedFs::builder("127.0.0.1:28897")
            .root("/probe")
            .tls(tls)
    };
    assert!(
        Tls::new(&ca)?
            .with_filer_token(&token)?
            .with_volume_endpoints(endpoints)?
            .with_write_access()
            .is_err()
    );
    assert!(
        identity()?
            .with_volume_endpoints(endpoints)?
            .with_write_access()
            .is_err()
    );
    assert!(grant(&token)?.with_write_access().is_err());
    assert!(
        client(grant(&token)?.with_volume_endpoints(endpoints)?)
            .connect()
            .is_err()
    );
    let scoped = |token: &str| {
        grant(token)?
            .with_volume_endpoints(endpoints)?
            .with_write_access()
    };
    let data = std::fs::read("expected.bin")?;
    let fs = client(scoped(&token)?).connect()?;
    if std::env::args().nth(1).as_deref() == Some("wrong-volume") {
        assert!(fs.replace("wrong", &data).is_err());
        assert_eq!(
            fs.attrs("wrong").unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
        println!("rejected wrong upload certificate");
        return Ok(());
    }
    let expiring = client(scoped(&std::fs::read_to_string("short-writer.token")?)?).connect()?;
    expiring.replace("rotation", b"first")?;
    std::thread::sleep(std::time::Duration::from_secs(7));
    assert!(expiring.replace("rotation", b"expired").is_err());
    assert_eq!(fs.read("rotation")?, b"first");
    fs.replace("rotation", b"renewed")?;
    assert_eq!(fs.read("rotation")?, b"renewed");
    for denied in [
        client(scoped(&token)?).read_only().connect()?,
        client(scoped(&std::fs::read_to_string("reader.token")?)?).connect()?,
        client(
            grant(&token)?
                .with_volume_endpoints(["127.0.0.1:1"])?
                .with_write_access()?,
        )
        .connect()?,
    ] {
        assert!(denied.replace("denied", &data).is_err());
    }
    assert_eq!(
        fs.attrs("denied").unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    fs.replace("resized", &data)?;
    fs.truncate("resized", 7)?;
    fs.truncate("resized", 12)?;
    let mut expected = data[..7].to_vec();
    expected.resize(12, 0);
    assert_eq!(fs.read("resized")?, expected);
    fs.replace("source", &data)?;
    fs.tree_builder("report")
        .add_file("docs/title", b"Summary")
        .add_copy("docs/copy", "source")
        .build()?;
    assert_eq!(fs.read("report/docs/copy")?, data);
    assert_eq!(fs.read("report/docs/title")?, b"Summary");
    println!("verified scoped uploads and tree copies");
    Ok(())
}
