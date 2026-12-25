#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    #[cfg(target_os = "linux")]
    vfsi_seaweedfs::fuzz_metadata(data);
    #[cfg(not(target_os = "linux"))]
    let _ = data;
});
