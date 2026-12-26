"""Verify session rotation with live mTLS and expiring scoped credentials."""

import time

from vseaweedfs import SeaweedFileSystem


def client(name):
    return SeaweedFileSystem(
        host="127.0.0.1:28897",
        root="/probe",
        ca_file="ca.crt",
        cert_file="reader.crt",
        key_file="reader.key",
        token_file=name + ".token",
        volume_endpoints=["127.0.0.1:18097"],
        cache_bytes=2 << 20,
        cache_ttl=60,
    )


def denied(name):
    try:
        with client(name) as fs:
            fs.cat_file("/log.txt")
    except PermissionError:
        return
    raise AssertionError("unauthorized identity read protected bytes")


expected = b"record-1\n" * 32768
before = time.monotonic()
with client("short") as reader:
    if (
        reader.cat_file("/log.txt") != expected
        or reader.cat_file("/log.txt") != expected
    ):
        raise AssertionError("warm read mismatch")
    with reader.open("/log.txt", "rb") as handle:
        if handle.read(32) != expected[:32]:
            raise AssertionError("handle mismatch")
        # Stop admissions and discard the old session before accepting new work.
        signal = time.monotonic()
for operation in (lambda: handle.read(1), lambda: reader.cat_file("/log.txt")):
    try:
        operation()
    except ValueError:
        continue
    raise AssertionError("closed session returned protected bytes")
elapsed = time.monotonic() - signal
if elapsed > 30:
    raise TimeoutError("session retirement exceeded the credential budget")
# A failed renewal cannot authorize reuse of the retired session.
denied("other")
with client("fresh") as renewed:
    if renewed.cat_file("/log.txt") != expected:
        raise AssertionError("early renewal mismatch")
# Prove the short credential was still usable at handoff, without reusing a cache.
with client("short") as control:
    if control.cat_file("/log.txt") != expected:
        raise AssertionError("handoff missed the renewal window")
time.sleep(max(0, 5 - (time.monotonic() - before)))
denied("short")
denied("other")
with client("fresh") as replacement:
    if replacement.cat_file("/log.txt") != expected:
        raise AssertionError("renewal read mismatch")
print(f"verified expiry, isolation and replacement. Session retirement {elapsed:.6f}s")
