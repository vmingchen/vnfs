//! Paired steady-state measurement. See benchmarks/nfs-try-group/run.py.
use std::{env, io::ErrorKind, time::Instant};
use vfsi_nfs::{FsClient, NfsVecFs, VfsiExt, compound::thread_compound_stats};

use vfsi_core::{
    Vfsi,
    api::{Attributes, AttrsOptions},
};

fn cpu_ns(clock: libc::clockid_t) -> u128 {
    // SAFETY: clock_gettime writes a single timespec into this stack slot.
    unsafe {
        let mut ts = std::mem::zeroed();
        assert_eq!(libc::clock_gettime(clock, &mut ts), 0);
        ts.tv_sec as u128 * 1_000_000_000 + ts.tv_nsec as u128
    }
}

// Linux tcp_info has stable offsets for tcpi_bytes_acked and
// tcpi_bytes_received. Sample outside the timed region. The synchronous
// driver has only its own client sockets and no concurrent calls.
fn tcp_bytes() -> u64 {
    let mut total = 0;
    for entry in std::fs::read_dir("/proc/self/fd").unwrap() {
        let fd: i32 = entry
            .unwrap()
            .file_name()
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        let mut info = [0u64; 17];
        let mut len = size_of_val(&info) as libc::socklen_t;
        // SAFETY: len describes the writable, aligned tcp_info prefix.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::IPPROTO_TCP,
                libc::TCP_INFO,
                info.as_mut_ptr().cast(),
                &mut len,
            )
        };
        if rc == 0 {
            assert_eq!(len as usize, size_of_val(&info));
            total += info[15] + info[16];
        }
    }
    total
}

fn main() {
    let mut args = env::args().skip(1);
    let host = args.next().unwrap();
    let size: usize = args.next().unwrap().parse().unwrap();
    let samples: usize = args.next().unwrap().parse().unwrap();
    let mask = args.next().unwrap();
    let mode = args.next().unwrap_or_else(|| "read".into());
    let depth: usize = args.next().unwrap_or_else(|| "1".into()).parse().unwrap();
    let mut server_clock = 0;
    if let Some(pid) = args.next() {
        assert_eq!(
            // SAFETY: the out parameter points to an initialized clock id.
            unsafe { libc::clock_getcpuclockid(pid.parse().unwrap(), &mut server_clock) },
            0
        );
    }
    let fields = match mode.as_str() {
        "type" => Attributes::empty(),
        "size" => Attributes::SIZE,
        "stat" => Attributes::stat(),
        "full" => Attributes::all(),
        "read" => Attributes::empty(),
        _ => panic!("unknown mode"),
    };
    let prefix = "d/".repeat(depth - 1);
    let names: Vec<_> = (0..mask.len())
        .map(|i| format!("{prefix}file-{i}"))
        .collect();
    let clients: Vec<_> = ["standard", "group", "phased"]
        .into_iter()
        .take(if mode == "read" { 3 } else { 2 })
        .map(|arm| {
            let start = Instant::now();
            let mut fs = NfsVecFs::builder(&host)
                .experimental_try_group(arm == "group")
                .connect()
                .unwrap();
            if arm == "phased" {
                fs.set_merged_mode("off");
            }
            eprintln!("{arm} connect_us={}", start.elapsed().as_micros());
            (arm, FsClient::new(fs))
        })
        .collect();
    for iteration in 0..samples + 2 {
        for offset in 0..clients.len() {
            let (arm, client) = &clients[(iteration + offset) % clients.len()];
            thread_compound_stats();
            let tcp = tcp_bytes();
            let server = cpu_ns(server_clock);
            let cpu = cpu_ns(libc::CLOCK_PROCESS_CPUTIME_ID);
            let start = Instant::now();
            let reads = (mode == "read").then(|| client.vread_each(&names).unwrap());
            let attrs = (mode != "read").then(|| {
                client
                    .vattrs_each(&names, AttrsOptions::follow(fields))
                    .unwrap()
            });
            let ns = start.elapsed().as_nanos();
            let cpu = cpu_ns(libc::CLOCK_PROCESS_CPUTIME_ID) - cpu;
            let server = if server_clock == 0 {
                0
            } else {
                cpu_ns(server_clock) - server
            };
            let tcp = tcp_bytes()
                .checked_sub(tcp)
                .expect("connection changed during sample");
            let (calls, ops, bytes, _) = thread_compound_stats();
            if let Some(rows) = attrs {
                assert_eq!(rows.len(), names.len());
                for (present, row) in mask.bytes().zip(rows) {
                    if present == b'1' {
                        let attr = row.unwrap();
                        assert!(attr.is_file());
                        if fields.contains(Attributes::SIZE) {
                            assert_eq!(attr.len(), Some(size as u64));
                        }
                    } else {
                        assert_eq!(row.unwrap_err().cause().kind(), ErrorKind::NotFound);
                    }
                }
            }
            if let Some(rows) = reads {
                assert_eq!(rows.len(), names.len());
                for (i, (present, row)) in mask.bytes().zip(rows).enumerate() {
                    if present == b'1' {
                        let data = row.unwrap();
                        assert_eq!(data.len(), size);
                        assert!(data.iter().all(|&v| v == i as u8));
                    } else {
                        assert_eq!(row.unwrap_err().cause().kind(), ErrorKind::NotFound);
                    }
                }
            }
            if iteration >= 2 {
                println!(
                    "{},{arm},{ns},{calls},{ops},{bytes},{cpu},{server},{tcp}",
                    iteration - 2
                );
            }
        }
    }
}
