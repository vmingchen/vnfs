#!/usr/bin/env python3
"""Qualify public fsspec mutation failures on an isolated, writable NFS export.

Use the installed candidate pair. For v4.2 the server and extension must
support synchronous COPY. Losing a real successful COMMIT reply and changing
its verifier require a synthetic UNSTABLE response to that COPY.
"""

import argparse
import json
import uuid
from contextlib import suppress
from importlib.metadata import version
from pathlib import Path

from fsspec.core import OpenFile
from nfs4fs import Nfs4FileSystem
from nfs_outcome_fixture import COMMIT, REMOVE, RENAME, WRITE, NfsOutcomeProxy

DATA = b"abcdefghijklmnop"
CASES = {
    "disconnect": ("disconnect", WRITE),
    "flush": ("lost", WRITE),
    "close": ("lost", WRITE),
    "uncached": ("uncached", WRITE),
    "short": ("short", WRITE),
    "prefix": ("prefix", WRITE),
    "unstable": ("unstable", WRITE),
    "group": ("lost", WRITE),
    "rename": ("lost", RENAME),
    "remove": ("lost", REMOVE),
    "transaction": ("lost", RENAME),
}
COPY_CASES = {"commit": ("lost", COMMIT), "verifier": ("verifier", COMMIT)}


def connect(server, minor, **kwargs):
    return Nfs4FileSystem(
        server,
        minor_version=minor,
        auth="auth_sys",
        skip_instance_cache=True,
        cache_type="none",
        use_listings_cache=False,
        **kwargs,
    )


def exercise(fs, proxy, case, mode, target, root, expected):
    a, b = root + "/a", root + "/b"
    files = []
    if case == "group":
        files = fs.open_many([OpenFile(fs, path, "wb") for path in (a, b)])
        for writer, data in zip(files, expected.values()):
            assert writer.write(data) == len(data)
    elif target == WRITE:
        writer = fs.open(a, "wb")
        files = [writer]
        assert writer.write(DATA) == len(DATA)

    proxy.arm(mode, target)
    try:
        if case == "group":
            fs.commit_many(files)
        elif case == "transaction":
            with fs.transaction:
                for path, data in expected.items():
                    with fs.open(path, "wb") as stream:
                        assert stream.write(data) == len(data)
        elif case == "rename":
            fs.mv(a, b)
        elif case == "remove":
            fs.rm_file(a)
        elif target == COMMIT:
            fs.cp_file(a, b)
        elif case == "close":
            writer.close()
        else:
            writer.flush()
    except OSError as error:
        assert case != "short"
        assert error.failure_state == (
            "failed" if case == "prefix" else "unknown"
        ), vars(error)
        assert getattr(error, "bytes_written", 0) == (4 if case == "prefix" else 0)
        if mode in ("lost", "disconnect"):
            assert error.transport_kind in ("connection", "timeout", "other")
        elif mode in ("unstable", "verifier"):
            assert error.transport_kind == "invalid_reply"
        else:
            assert error.status_domain == "nfs"
            assert error.status_code == (28 if case == "prefix" else 10068)
        if case in ("group", "transaction"):
            assert error.index == 0
            assert not getattr(error, "bytes_written_by_index", {}), vars(error)
        for stream in files:
            try:
                stream.write(b"must not replay")
            except ValueError:
                assert stream.closed
            except OSError as rejected:
                assert rejected.failure_state == "not_attempted"
            else:
                raise AssertionError("reused a poisoned writer")
        return {"exception": type(error).__name__, **vars(error)}
    else:
        assert case == "short", f"{case} unexpectedly succeeded"
        return {"success": True}
    finally:
        if case == "group":
            # Release the poisoned session before retiring group members.
            with suppress(ConnectionError, TimeoutError):
                fs.close()
        for stream in files:
            if case == "short":
                stream.close()
            else:
                with suppress(OSError):
                    stream.close()


def run(args, case, mode, target):
    root = "/vfsi-mutation-" + uuid.uuid4().hex
    a, b = root + "/a", root + "/b"
    with connect(args.server, args.minor) as setup:
        setup.mkdir(root)
        if case in ("rename", "remove") or target == COMMIT:
            setup.pipe_file(a, DATA)

    expected = {a: DATA}
    operations = [["WRITE"]]
    if case == "disconnect":
        expected[a] = b""
    elif case in ("short", "prefix"):
        operations *= 2
        if case == "prefix":
            expected[a] = DATA[:4]
    elif case == "group":
        expected[b] = DATA[::-1]
        operations = [["WRITE", "WRITE"]]
    elif case == "transaction":
        expected[b] = DATA[::-1]
        operations = [["WRITE"], ["WRITE"], ["RENAME", "RENAME"]]
    elif case == "rename":
        expected = {b: DATA}
        operations = [["RENAME"]]
    elif case == "remove":
        expected = {}
        operations = [["REMOVE"]]
    elif target == COMMIT:
        expected[b] = DATA
        operations = [["COPY"], ["COMMIT"]]

    host, port = args.server.rsplit(":", 1)
    proxy = NfsOutcomeProxy((host.strip("[]"), int(port)))
    try:
        try:
            # Force extent COPY for the tiny test file by capping the small
            # file fast path below its length.
            fs = connect(
                proxy.endpoint,
                args.minor,
                metrics=True,
                write_buffering=True,
                read_all_max_total_bytes=8,
                request_timeout=1.0,
                connect_timeout=2.0,
            )
            try:
                outcome = exercise(fs, proxy, case, mode, target, root, expected)
            finally:
                try:
                    fs.close()
                except (ConnectionError, TimeoutError):
                    if mode not in ("lost", "disconnect"):
                        raise
        finally:
            proxy.close()
        uncertain = fs.stats()["uncertain_mutations"]
        assert uncertain == int(mode not in ("short", "prefix")), (case, uncertain)
        events = proxy.mutations
        assert [e["operations"] for e in events] == operations, events
        actions = [e["action"] for e in events if e["action"]]
        expected_actions = ["short", "failed"] if mode == "prefix" else [mode]
        if target == COMMIT:
            expected_actions.insert(0, "unstable")
        assert actions == expected_actions, events
        if mode == "disconnect":
            assert events[0]["forwarded"] is False
        else:
            assert all(e["server_success"] for e in events if e["action"]), events
        if target == WRITE:
            first = [{"offset": 0, "bytes": len(DATA)}] * (2 if case == "group" else 1)
            writes = [first]
            if mode in ("short", "prefix"):
                writes.append([{"offset": 4, "bytes": len(DATA) - 4}])
            assert proxy.writes == writes, proxy.writes
        with connect(args.server, args.minor) as fresh:
            # Inventory every entry, including stages and later siblings.
            actual = {
                root + "/" + Path(path).name: fresh.cat_file(path)
                for path in fresh.ls(root, detail=False)
            }
        assert actual == expected, actual
        if args.export:
            directory = args.export / root[1:]
            assert {
                root + "/" + p.name: p.read_bytes() for p in directory.iterdir()
            } == expected
        return dict(
            case=case,
            result=outcome,
            uncertain_mutations=uncertain,
            trace=events,
            writes=proxy.writes,
            readback={path: data.hex() for path, data in actual.items()},
        )
    finally:
        with connect(args.server, args.minor) as cleanup:
            cleanup.rm(root, recursive=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server", required=True)
    parser.add_argument("--minor", type=int, choices=(1, 2), required=True)
    parser.add_argument(
        "--export", type=Path, help="also verify local server-side contents"
    )
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    if not __debug__:
        parser.error("qualification requires assertions")
    if args.output and (args.output.exists() or not args.output.parent.is_dir()):
        parser.error("--output must be a new file in an existing directory")
    cases = CASES.copy()
    if args.minor == 2:
        cases.update(COPY_CASES)
    records = []
    for case, (mode, target) in cases.items():
        records.append(run(args, case, mode, target))
        print(f"NFSv4.{args.minor} {case}: PASS", flush=True)
    if args.output:
        evidence = dict(
            server=args.server,
            minor=args.minor,
            packages={
                name: version(name) for name in ("nfs4fs", "vfsi-fsspec", "fsspec")
            },
            export=str(args.export) if args.export else None,
            records=records,
        )
        with args.output.open("x") as stream:
            json.dump(evidence, stream, indent=2)
            stream.write("\n")


if __name__ == "__main__":
    main()
