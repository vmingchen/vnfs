"""Probe the scoped TLS fixture from the companion checkout."""

import sys
from pathlib import Path

from vseaweedfs import SeaweedFileSystem

options = {
    "host": "127.0.0.1:28897",
    "root": "/probe",
    "ca_file": "ca.crt",
    "cert_file": "reader.crt",
    "key_file": "reader.key",
    "token_file": "reader.token",
    "volume_endpoints": ["127.0.0.1:18097"],
}
with SeaweedFileSystem(**options) as fs:
    assert fs.find("/") == ["/data", "/log.txt"]
    if sys.argv[1] == "healthy":
        data = Path("expected.bin").read_bytes()
        assert fs.cat(["/data", "/log.txt"]) == {
            "/data": data,
            "/log.txt": b"record-1\n" * 32768,
        }
        assert fs.cat_ranges(["/data", "/data"], [0, 4000], [34, 5000]) == [
            data[:34],
            data[4000:5000],
        ]
    else:
        try:
            fs.cat_file("/data")
        except OSError:
            pass
        else:
            raise AssertionError("accepted incorrect volume identity")
print("Python TLS fixture passed", sys.argv[1])
