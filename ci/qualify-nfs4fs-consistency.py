#!/usr/bin/env python3
"""Exercise two direct clients and a Linux NFS mount on one disposable AUTH_SYS export.

--mount must map to --root. Use --root '' for the namespace root. This creates
and removes a unique subdirectory. Run both minors separately to exercise
client-side copy on 4.1 and the server's actual COPY policy on 4.2.
"""

import argparse
import errno
import json
import os
import platform
import shutil
import time
import traceback
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from importlib.metadata import version
from pathlib import Path
from tempfile import TemporaryDirectory, mkdtemp
from threading import Barrier

import fsspec
from nfs4fs import _native


def require(condition, message):
    if not condition:
        raise AssertionError(message)


DELAY_RESPONSES = Counter()


def read_after_kernel_write(label, read):
    """Allow a recalled delegation to drain. Never retry a mutation."""
    for attempt in range(6):
        try:
            return read()
        except BlockingIOError as error:
            if error.errno != errno.EAGAIN or error.strerror != "Nfs(10008)":
                raise
            DELAY_RESPONSES[label] += 1
            if attempt == 5:
                raise
            time.sleep(0.05)


def read_file(fs, path):
    return read_after_kernel_write(path, lambda: fs.cat_file(path))


def close_to_open(a, b, mount):
    with a.open("/visible", "wb") as writer:
        writer.write(b"direct")
    path = mount / "visible"
    require(read_file(b, "/visible") == path.read_bytes() == b"direct", "direct close")
    path.write_bytes(b"mounted")
    require(
        read_file(a, "/visible") == read_file(b, "/visible") == b"mounted",
        "kernel close",
    )


def rename_and_reconnect(a, b, mount):
    a.pipe({"/original": b"original", "/stable": b"unchanged"})
    with a.open("/original", "rb", cache_type="none") as reader, a.open(
        "/stable", "rb", cache_type="none"
    ) as stable:
        require(reader.read(2) == b"or" and stable.read(2) == b"un", "prefix")
        b.mv("/original", "/saved")
        (mount / "original").write_bytes(b"replaced")
        require(reader.read(2) == b"ig", "renamed descriptor switched identities")
        require(read_file(a, "/original") == b"replaced", "path did not re-resolve")
        # Retire the session deterministically. This does not simulate a reboot.
        a._client.reconnect()
        require(stable.read() == b"changed", "stable descriptor lost its offset")
        try:
            tail = reader.read()
        except OSError as error:
            if error.errno != errno.ESTALE:
                raise
            require(reader.tell() == 4, "failed read advanced cursor")
            outcome = "ESTALE"
        else:
            require(tail == b"inal", "recovered stream spliced replacement bytes")
            outcome = "original"
    require((mount / "saved").read_bytes() == b"original", "renamed content")
    return {"after_reconnect": outcome}


def atomic_replacement(a, b, mount):
    a.pipe({"/existing": b"prior", "/stage": b"later"})
    with a.open("/existing", "rb", cache_type="none") as reader:
        require(reader.read(1) == b"p", "prefix")
        (mount / "stage").replace(mount / "existing")
        require(read_file(b, "/existing") == b"later", "replacement not published")
        try:
            tail = reader.read()
        except OSError as error:
            if error.errno != errno.ESTALE:
                raise
            return {"unlinked_handle": "ESTALE"}
        require(tail == b"rior", "unlinked handle switched identities")
        return {"unlinked_handle": "original"}


def truncate_and_buffering(a, b, mount):
    a.pipe_file("/truncate", b"abcdefgh")
    with a.open("/truncate", "rb", cache_type="none") as live, a.open(
        "/truncate", "rb", block_size=4, cache_type="blockcache"
    ) as cached:
        require(live.read(1) == cached.read(1) == b"a", "prefix")
        with b.open("/truncate", "r+b") as writer:
            writer.truncate(2)
        require(live.read(7) == b"b", "uncached read ignored truncation")
        require(cached.read(3) == b"bcd", "cached block was not retained")
    require(
        a.cat_file("/truncate") == (mount / "truncate").read_bytes() == b"ab", "EOF"
    )


def listing_cache(a, b, mount):
    b.mkdir("/listing")
    require(a.ls("/listing") == [], "initial listing")
    (mount / "listing" / "one").touch()
    require(a.ls("/listing") == [], "expected cached listing")
    require(len(b.ls("/listing")) == 1, "uncached listing")
    require(len(a.ls("/listing", refresh=True)) == 1, "explicit refresh")
    b.touch("/listing/two")
    a.invalidate_cache("/listing")
    require(len(a.ls("/listing")) == 2, "explicit invalidation")


def persistent_cache(a, b, mount):
    with TemporaryDirectory() as storage:

        def read_cached():
            cached = fsspec.filesystem(
                "blockcache",
                fs=a,
                cache_storage=storage,
                check_files=True,
                skip_instance_cache=True,
            )
            with cached.open("/blocks", "rb", block_size=4) as reader:
                return reader.read()

        b.pipe_file("/blocks", b"original")
        require(read_cached() == b"original", "initial persistent read")
        require((Path(storage) / "cache").is_file(), "no on-disk metadata")
        b.pipe_file("/blocks", b"modified")
        require(read_cached() == b"modified", "stale after in-place update")
        (mount / "new").write_bytes(b"replaced")
        (mount / "new").replace(mount / "blocks")
        require(
            read_after_kernel_write("/blocks", read_cached) == b"replaced",
            "stale after replacement",
        )


def concurrent_append_negative_control(a, b, mount):
    a.pipe_file("/append", b"seed")
    start = Barrier(2, timeout=30)

    def append(fs, value):
        with fs.open("/append", "ab") as writer:
            start.wait()
            require(writer.write(value) == 1, "short append")

    with ThreadPoolExecutor(2) as pool:
        left = pool.submit(append, a, b"A")
        right = pool.submit(append, b, b"B")
        left.result()
        right.result()
    result = (mount / "append").read_bytes()
    require(result in (b"seedA", b"seedB", b"seedAB", b"seedBA"), "unexpected append")
    require(a.cat_file("/append") == b.cat_file("/append") == result, "append readback")
    return {"overlap_observed": len(result) == 5, "shared_append_supported": False}


def links(a, b, mount):
    a.pipe_file("/target", b"first")
    b.hardlink("/target", "/alias")
    a.symlink("target", "/relative")
    require((mount / "target").samefile(mount / "alias"), "different inodes")
    require(
        os.readlink(mount / "relative") == b.readlink("/relative") == "target", "link"
    )
    (mount / "alias").write_bytes(b"second")
    require(
        read_file(a, "/relative") == read_file(b, "/target") == b"second", "linked data"
    )
    b.rm("/target")
    require(a.cat_file("/alias") == b"second", "hardlink lost after unlink")
    require((mount / "relative").is_symlink(), "symlink lost after unlink")
    try:
        a.cat_file("/relative")
    except FileNotFoundError:
        return {"dangling_link_exists": a.exists("/relative")}
    raise AssertionError("dangling symlink still readable")


def large_directory(a, b, mount):
    a.mkdir("/many")
    names = [f"entry-{index:04d}" for index in range(1025)]
    a.pipe({f"/many/{name}": b"" for name in names})
    require(sorted(os.listdir(mount / "many")) == names, "mounted directory")
    require(
        sorted(Path(x).name for x in b.ls("/many", detail=False)) == names, "READDIR"
    )
    return {"entries": len(names)}


def negotiated_limits(a, b, mount):
    limit = a._client.max_reads_per_compound()
    require(limit > 0, "invalid READ limit")
    # The Linux compatibility cap is 1. Other backends can return usize::MAX
    # to indicate that only ordinary compound and batch limits apply.
    count = min(limit, 128) + 1
    data = {f"/limit-{i}": str(i).encode() for i in range(count)}
    b.pipe(data)
    a._client.compound_stats()
    results = a.cat_ranges(list(data), 0, 16, on_error="raise")
    compounds = a._client.compound_stats()[0]
    require(results == list(data.values()), "misordered or short range reads")
    require(compounds >= 2, "unverified compound split")
    return {"files": count, "compounds": compounds}


def copy(a, b, mount):
    payload = bytes(range(251)) * 9000 + b"tail"
    b.pipe_file("/src", payload)
    before = a._client.server_copy_enabled()
    a.cp_file("/src", "/dst")
    after = a._client.server_copy_enabled()
    require(
        b.cat_file("/dst") == (mount / "dst").read_bytes() == payload, "copy mismatch"
    )
    destination = mount / "dst"
    require(destination.stat().st_mode & 0o600 == 0o600, "unusable new destination")
    destination.chmod(0o600)
    b.pipe_file("/src", payload[::-1])
    a.cp_file("/src", "/dst")
    require(b.cat_file("/dst") == payload[::-1], "overwrite mismatch")
    require(b.info("/dst")["mode"] & 0o777 == 0o600, "copy changed existing mode")
    if a._client.minor_version() == 1:
        require(not before and not after, "v4.1 unexpectedly advertised COPY")
    return {
        "copy_enabled_before": before,
        "copy_enabled_after": after,
        "bytes": len(payload),
    }


CASES = (
    close_to_open,
    rename_and_reconnect,
    atomic_replacement,
    truncate_and_buffering,
    listing_cache,
    persistent_cache,
    concurrent_append_negative_control,
    links,
    large_directory,
    negotiated_limits,
    copy,
)


def run(args, cases):
    config = _native.discover_mount(str(args.mount))
    require(
        config.minor_version == args.minor and not config.read_only, "mount mismatch"
    )
    mount = Path(mkdtemp(dir=args.mount, prefix="nfs4fs-"))
    verified = False
    try:
        marker = os.urandom(32)
        (mount / "marker").write_bytes(marker)
        options = dict(
            host=args.server,
            root=str(Path(args.root) / mount.name),
            auth="auth_sys",
            minor_version=args.minor,
            skip_instance_cache=True,
        )
        with fsspec.filesystem(
            "nfs4",
            **options,
            use_listings_cache=True,
            listings_expiry_time=60,
            # Keep the copy case above the whole-file fast path budget.
            read_all_max_total_bytes=1 << 20,
        ) as a, fsspec.filesystem("nfs4", **options) as b:
            require(a._client is not b._client, "clients share a pool")
            for fs in (a, b):
                require(
                    fs._client.minor_version() == args.minor, "direct minor mismatch"
                )
                require(
                    read_file(fs, "/marker") == marker, "mount maps to a different root"
                )
            verified = True
            for case in CASES:
                try:
                    details = case(a, b, mount) or {}
                    cases[case.__name__] = {"passed": True, **details}
                except Exception as error:
                    traceback.print_exc()
                    cases[case.__name__] = {"passed": False, "error": repr(error)}
    finally:
        if verified:
            # Remove the thousand-entry fixture through a fresh direct client.
            # Linux lstat during rmtree can return EREMOTEIO on Ganesha.
            # Check identity again before deleting and verify via the mount.
            with fsspec.filesystem("nfs4", **options) as cleanup:
                require(read_file(cleanup, "/marker") == marker, "fixture changed")
                cleanup.rm("/", recursive=True)
            require(mount.name not in os.listdir(args.mount), "fixture still visible")
        else:
            # Never direct a recursive removal at an unverified remote root.
            shutil.rmtree(mount)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server", required=True, metavar="HOST:PORT")
    parser.add_argument("--minor", type=int, choices=(1, 2), required=True)
    parser.add_argument("--root", required=True)
    parser.add_argument("--mount", type=Path, required=True)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    if (
        not args.mount.is_absolute()
        or args.root.startswith("/")
        or ".." in Path(args.root).parts
    ):
        parser.error("use an absolute mount and relative root without '..'")
    report = {
        "minor": args.minor,
        "kernel": platform.release(),
        "python": platform.python_version(),
        "packages": {p: version(p) for p in ("nfs4fs", "vfsi-fsspec", "fsspec")},
        "cases": {},
        "nfs4err_delay_responses": DELAY_RESPONSES,
    }
    try:
        run(args, report["cases"])
    except Exception as error:
        traceback.print_exc()
        report["fixture_error"] = repr(error)
    report["passed"] = (
        "fixture_error" not in report
        and len(report["cases"]) == len(CASES)
        and all(case["passed"] for case in report["cases"].values())
    )
    encoded = json.dumps(report, indent=2)
    if args.output:
        with args.output.open("x", encoding="utf-8") as report_file:
            report_file.write(encoded + "\n")
    print(encoded)
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
