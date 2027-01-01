//! Paired steady-state measurement. See benchmarks/nfs-try-group/run.py.
use std::{env, io::ErrorKind, time::Instant};
use vfsi_nfs::{FsClient, NfsVecFs, VfsiExt, compound::thread_compound_stats};

fn cpu_ns() -> u128 {
    // SAFETY: clock_gettime writes a single timespec into this stack slot.
    unsafe {
        let mut ts = std::mem::zeroed();
        assert_eq!(
            libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts),
            0
        );
        ts.tv_sec as u128 * 1_000_000_000 + ts.tv_nsec as u128
    }
}

fn main() {
    let mut args = env::args().skip(1);
    let host = args.next().unwrap();
    let size: usize = args.next().unwrap().parse().unwrap();
    let samples: usize = args.next().unwrap().parse().unwrap();
    let mask = args.next().unwrap();
    let names: Vec<_> = (0..mask.len()).map(|i| format!("file-{i}")).collect();
    let clients = ["standard", "group", "phased"].map(|arm| {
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
    });
    for iteration in 0..samples + 2 {
        for offset in 0..clients.len() {
            let (arm, client) = &clients[(iteration + offset) % clients.len()];
            thread_compound_stats();
            let cpu = cpu_ns();
            let start = Instant::now();
            let rows = client.vread_each(&names).unwrap();
            let ns = start.elapsed().as_nanos();
            let cpu = cpu_ns() - cpu;
            let (calls, ops, bytes, _) = thread_compound_stats();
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
            if iteration >= 2 {
                println!("{},{arm},{ns},{calls},{ops},{bytes},{cpu}", iteration - 2);
            }
        }
    }
}
