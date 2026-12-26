//! Read-only worker driven by test/vfsi/endurance.py on a designated fixture.
#[cfg(not(target_os = "linux"))]
fn main() {
    panic!("The SeaweedFS endurance worker requires Linux")
}

#[cfg(target_os = "linux")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use serde_json::{Value, json};
    use std::{
        io::{BufRead, ErrorKind},
        time::Duration,
    };
    use vfsi_seaweedfs::{Metrics, ReadPolicy, SeaweedFs, Tls, VfsiExt, api::ReadOp};

    // Keep the chosen transfer window fixed through every reconnect.
    let mut policy = ReadPolicy::default();
    match std::env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [] => {}
        [flag, value] if flag == "--concurrency" => policy.concurrency = value.parse()?,
        _ => return Err("usage: seaweed_endurance [--concurrency N]".into()),
    }
    let mut lines = std::io::stdin().lock().lines();
    let settings: Value = serde_json::from_str(&lines.next().ok_or("missing settings")??)?;
    let metrics = Metrics::default();
    let connect = || -> std::io::Result<vfsi_seaweedfs::Client> {
        let mut builder =
            SeaweedFs::builder(settings["host"].as_str().ok_or(ErrorKind::InvalidInput)?)
                .root("/bench128")
                .read_only()
                .read_policy(policy)
                .metrics(metrics.clone());
        if let Some(fallbacks) = settings["fallback_filers"].as_array() {
            for addr in fallbacks {
                builder = builder.fallback_filer(addr.as_str().ok_or(ErrorKind::InvalidInput)?);
            }
        }
        if let Some(ca) = settings["ca_file"].as_str() {
            let file =
                |k: &str| std::fs::read(settings[k].as_str().ok_or(ErrorKind::InvalidInput)?);
            let token =
                String::from_utf8(file("token_file")?).map_err(|_| ErrorKind::InvalidData)?;
            let tls = Tls::mutual(std::fs::read(ca)?, file("cert_file")?, file("key_file")?)?
                .with_filer_token(token.trim_end_matches(['\r', '\n']))?
                .with_volume_endpoints(
                    settings["volume_endpoints"]
                        .as_array()
                        .ok_or(ErrorKind::InvalidInput)?
                        .iter()
                        .map(|a| a.as_str().ok_or(ErrorKind::InvalidInput))
                        .collect::<Result<Vec<_>, _>>()?,
                )?;
            builder = builder.tls(tls);
        } else if settings["plaintext"] != true {
            return Err(ErrorKind::InvalidInput.into());
        }
        if let Some(limit) = settings["cache_bytes"].as_u64() {
            builder = builder.cache(
                limit as usize,
                Duration::from_secs(
                    settings["cache_ttl"]
                        .as_u64()
                        .ok_or(ErrorKind::InvalidInput)?,
                ),
            );
        }
        if settings["watch_metadata"] == true {
            builder = builder.watch_metadata();
        }
        builder.connect()
    };
    let names: Vec<_> = (0..128).map(|i| format!("f{i:05}")).collect();
    let mut expected: Vec<Vec<u8>> = (0..128)
        .map(|i| (0..4096).map(|j| (i * 17 + j * 31) as u8).collect())
        .collect();
    let mut client = None;
    std::thread::spawn(|| {
        loop {
            std::thread::sleep(Duration::from_secs(2));
            println!("{}", json!({"heartbeat":true}));
        }
    });
    println!("{}", json!({"ready":true}));
    for line in lines {
        let cmd: Value = serde_json::from_str(&line?)?;
        match cmd["action"].as_str() {
            Some("open") => client = Some(connect()?),
            Some("close") => client = None,
            Some("deny") => {
                if !matches!(connect(),Err(e) if e.kind()==ErrorKind::PermissionDenied) {
                    return Err("expected expired filer credentials to be rejected".into());
                }
            }
            Some("cycle") => {
                let fs = client.as_ref().ok_or("client not open")?;
                let i = (cmd["index"].as_u64().ok_or("missing index")? as usize) % names.len();
                let marker = u8::try_from(cmd["marker"].as_u64().ok_or("missing marker")?)?;
                expected[0][0] = marker;
                let data = fs.vread(&names)?;
                if data != expected {
                    return Err("content mismatch".into());
                }
                let attrs = fs.vattrs(&names)?;
                if attrs.len() != names.len() || attrs.iter().any(|a| a.len() != Some(4096)) {
                    return Err("metadata mismatch".into());
                }
                let list = fs.vlist(&["/"])?;
                if list.len() != 1
                    || list[0].entries.len() != names.len()
                    || list[0]
                        .entries
                        .iter()
                        .zip(&names)
                        .any(|(e, name)| e.path().file_name() != Some(std::ffi::OsStr::new(name)))
                {
                    return Err("listing mismatch".into());
                }
                let mixed = fs.vread_each(&[names[i].as_str(), "missing"])?;
                if mixed.len() != 2
                    || mixed[0].as_ref().ok() != Some(&expected[i])
                    || !matches!(&mixed[1],Err(e) if e.cause().kind()==ErrorKind::NotFound)
                {
                    return Err("per-item result mismatch".into());
                }
                let files = fs.vopen(&[&names[i]])?;
                let offset = i * 29;
                let reads = fs.vread_ops(
                    [
                        ReadOp::range(&files[0], offset as u64, 128),
                        ReadOp::range(&files[0], 4090, 32),
                        ReadOp::range(&files[0], 4096, 10),
                    ],
                    Default::default(),
                )?;
                fs.vclose(files)?;
                if reads.len() != 3
                    || reads[0].eof()
                    || !reads[1].eof()
                    || !reads[2].eof()
                    || reads[0].data() != Some(&expected[i][offset..offset + 128])
                    || reads[1].data() != Some(&expected[i][4090..])
                    || reads[2].data() != Some(&[][..])
                {
                    return Err("range or EOF mismatch".into());
                }
            }
            _ => return Err("invalid command".into()),
        }
        let m = metrics.snapshot();
        println!(
            "{}",
            json!({"done":true,"concurrency":policy.concurrency,"cache_bytes":m.cache_bytes,"hits":m.path_hits,"gaps":m.watch_gaps,
            "invalidations":m.invalidations,"retries":m.volume_retries,"failovers":m.filer_failovers,
            "volume":m.volume,"filer":m.filer,"refreshes":m.route_refreshes})
        );
    }
    Ok(())
}
