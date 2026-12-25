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
    let connect = |tls| {
        SeaweedFs::builder("127.0.0.1:28897")
            .read_only()
            .root("/probe")
            .tls(tls)
            .connect()
    };
    assert!(
        connect(Tls::new(&ca)?).is_err(),
        "missing client identity accepted"
    );
    assert!(
        connect(Tls::mutual(std::fs::read("other.crt")?, &cert, &key)?).is_err(),
        "unknown issuer accepted"
    );
    let reader = connect(Tls::mutual(&ca, &cert, &key)?)?;
    assert_eq!(reader.list("/")?.len(), 1);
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
    assert_eq!(reader.read("data")?, data);
    assert_eq!(reader.vread(&["data", "data"])?, [data.clone(), data]);
    println!("mutual TLS metadata, volume reads, missing identity and unknown CA passed");
    Ok(())
}
