//! Internal interoperability probe for test/vfsi in vfsi-infra-seaweedfs.
//! Only run inside the harness's disposable loopback cluster.
#[cfg(not(target_os = "linux"))]
fn main() {
    panic!("Linux is required");
}
#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use vfsi_seaweedfs::{ScalarExt, SeaweedFs, VfsiExt, api::ReadOp};
    let args: Vec<_> = std::env::args().collect();
    let [_, action, producer] = args.as_slice() else {
        return Err("expected seed|verify producer".into());
    };
    let mut names = std::fs::read_dir("reference")?
        .map(|e| e.map(|f| f.file_name()))
        .collect::<Result<Vec<_>, _>>()?;
    names.sort();
    if names.is_empty() {
        return Err("empty fixture".into());
    }
    let expected = names
        .iter()
        .map(|n| std::fs::read(std::path::Path::new("reference").join(n)))
        .collect::<Result<Vec<_>, _>>()?;
    let base = SeaweedFs::builder("127.0.0.1:28888");
    if action == "seed" && producer == "rust" {
        let fs = base.root("/buckets/vfsi-diff").connect()?;
        fs.mkdir("rust")?;
        let inputs = names
            .iter()
            .map(|n| std::path::Path::new("rust").join(n))
            .zip(&expected)
            .collect::<Vec<_>>();
        fs.vwrite(&inputs)?;
        return Ok(());
    }
    if action != "verify" {
        return Err("invalid fixture action".into());
    }
    if producer == "native" {
        let reader = SeaweedFs::builder("127.0.0.1:28888")
            .root("/buckets/vfsi-diff")
            .read_only()
            .connect()?;
        use vfsi_seaweedfs::api::FileType;
        let types = reader.list("types")?;
        assert_eq!(
            types.iter().map(|t| t.file_type()).collect::<Vec<_>>(),
            [FileType::Symlink, FileType::Fifo]
        );
        let links = reader.vattrs_nofollow(&["types/link", "types/pipe"])?;
        assert!(links[0].is_symlink());
        assert_eq!(links[0].len(), Some(9));
        assert_eq!(links[1].file_type(), FileType::Fifo);
        assert_eq!(
            reader.read_link("types/link")?,
            std::path::Path::new("../sparse")
        );
        assert_eq!(
            reader.read_link("types/pipe").unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        for name in ["types/link", "types/pipe"] {
            assert_eq!(
                reader.read(name).unwrap_err().kind(),
                std::io::ErrorKind::Unsupported
            );
        }
        let offset = (1u64 << 32) + 17;
        assert_eq!(reader.attrs("sparse")?.len(), Some(offset + 8));
        let file = reader.open("sparse")?;
        let parts = reader.vread_ops(
            [
                ReadOp::range(&file, offset - 4, 20),
                ReadOp::range(&file, offset + 8, 8),
            ],
            Default::default(),
        )?;
        assert_eq!(parts[0].data().unwrap(), b"\0\0\0\0mark\0\0\0\0");
        assert!(parts[0].eof() && parts[1].eof() && parts[1].data().unwrap().is_empty());
        reader.vclose([file])?;
    }
    let fs = base
        .root(format!("/buckets/vfsi-diff/{producer}"))
        .cache(8 << 20, std::time::Duration::from_secs(60))
        .read_only()
        .connect()?;
    let names = names.iter().map(std::path::Path::new).collect::<Vec<_>>();
    let listing = fs.list("/")?;
    let listed: Vec<_> = listing
        .iter()
        .map(|e| std::path::Path::new(e.path().file_name().unwrap()))
        .collect();
    assert_eq!(listed, names);
    let results = fs.vread(&names)?;
    use vfsi_seaweedfs::api::{Attributes, AttrsOptions};
    let fields =
        Attributes::MODE | Attributes::SIZE | Attributes::UID | Attributes::GID | Attributes::MTIME;
    let attrs = fs.vattrs_with(&names, AttrsOptions::follow(fields).require_all())?;
    let handles = fs.vopen(&names)?;
    let tails = fs.vread_ops(
        handles
            .iter()
            .zip(&expected)
            .map(|(file, bytes)| ReadOp::range(file, bytes.len().saturating_sub(7) as u64, 11)),
        Default::default(),
    )?;
    fs.vclose(handles)?;
    assert_eq!(
        fs.read("missing").unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    for (i, name) in names.iter().enumerate() {
        let bytes = &expected[i];
        assert!(results[i] == *bytes, "content mismatch {name:?}");
        assert!(
            tails[i].eof() && tails[i].data() == Some(&bytes[bytes.len().saturating_sub(7)..]),
            "EOF mismatch {name:?}"
        );
        let a = &attrs[i];
        let mtime = a
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)?;
        println!(
            "{} {} {} {} {} {} {}",
            name.display(),
            a.len().unwrap(),
            a.mode().unwrap() & 0o777,
            a.uid().unwrap(),
            a.gid().unwrap(),
            mtime.as_secs(),
            mtime.subsec_nanos()
        );
    }
    Ok(())
}
