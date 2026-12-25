//! Accept only host:port authorities understood consistently by both transports.
use std::net::{Ipv4Addr, Ipv6Addr};

pub(crate) fn valid_endpoint(addr: &str) -> bool {
    if addr.len() > 260 {
        return false;
    }
    let Some((host, port)) = addr.rsplit_once(':') else {
        return false;
    };
    if port.starts_with('0')
        || !port.bytes().all(|b| b.is_ascii_digit())
        || port.parse::<u16>().is_err()
    {
        return false;
    }
    if let Some(ip) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return ip.parse::<Ipv6Addr>().is_ok();
    }
    if host.bytes().all(|c| c == b'.' || c.is_ascii_digit()) {
        return host.parse::<Ipv4Addr>().is_ok();
    }
    // Numeric final labels can be interpreted as non-canonical IPv4 by URL parsers.
    let Some(last) = host.rsplit('.').next() else {
        return false;
    };
    if last.bytes().all(|c| c.is_ascii_digit())
        || last
            .strip_prefix("0x")
            .or_else(|| last.strip_prefix("0X"))
            .is_some_and(|s| s.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return false;
    }
    host.len() <= 253
        && host.split('.').all(|label| {
            (1..=63).contains(&label.len())
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
}

#[test]
fn endpoint_grammar() {
    for address in [
        "server:18888",
        "node-1.example.org:443",
        "127.0.0.1:8080",
        "[::1]:82",
    ] {
        assert!(valid_endpoint(address), "{address}");
    }
    for address in [
        "host",
        "user@host:88",
        "https://host:88",
        "host:10/path:88",
        "host:88?x:89",
        "host:0",
        "host:0001",
        "host:65536",
        "host:+1",
        "a..b:2",
        "::1:2049",
        "[bad]:88",
        "host%40x:88",
        "127.1:8",
        "0x7f000001:22",
        "[::1]@other:22",
        "host:22#x:23",
    ] {
        assert!(!valid_endpoint(address), "{address}");
    }
}
