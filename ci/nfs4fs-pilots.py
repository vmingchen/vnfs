"""Disposable read and write rehearsals, only in the private server fixture."""

import hashlib
import json
import multiprocessing
import os
import sys
import time
import uuid
from pathlib import Path

from nfs4fs import Nfs4FileSystem
from nfs_outcome_fixture import RENAME, NfsOutcomeProxy

SERVER = "127.0.0.1:12049"


def connect(minor, host=SERVER):
    return Nfs4FileSystem(
        host,
        minor_version=minor,
        auth="auth_sys",
        metrics=True,
        skip_instance_cache=True,
        auto_reconnect=False,
        request_timeout=2,
    )


def digest(data):
    return hashlib.sha256(data).hexdigest()


def shadow(minor, mount):
    # Serve from the mount. Duplicate just one bounded file and one negative lookup.
    expected = digest((bytes(range(251)) * 8356)[: 2 * 1024 * 1024])
    with connect(minor) as fs:
        served = (mount / "data").read_bytes()
        assert digest(served) == expected == digest(fs.cat_file("/data"))
        assert fs.info("/data")["size"] == (mount / "data").stat().st_size
        for read in ((mount / "missing").read_bytes, lambda: fs.cat_file("/missing")):
            try:
                read()
            except FileNotFoundError:
                continue
            raise AssertionError("negative lookup mismatch")
        start = time.monotonic()
    assert fs.stats()["closed"]
    assert digest((mount / "data").read_bytes()) == expected
    print(json.dumps(dict(minor=minor, restore_ms=(time.monotonic() - start) * 1000)))


def publish(minor, endpoint, entry):
    client = connect(minor, endpoint)
    try:
        client.mv(entry["stage"], entry["dest"])
    except OSError as error:
        if (
            error.failure_state == "unknown"
            and client.stats()["uncertain_mutations"] == 1
        ):
            os._exit(47)
        raise
    raise AssertionError("fault missing")


def reconcile(minor):
    root = "/pilot-" + uuid.uuid4().hex
    # Independent coordinator retains both prior states and the complete input.
    manifest = [
        dict(
            id=uuid.uuid4().hex,
            stage=root + "/stage" + i,
            dest=root + "/published" + i,
            prior=None,
            output=digest(i.encode()),
        )
        for i in ("1", "2")
    ]
    with connect(minor) as fs:
        fs.mkdir(root, create_parents=False)
        fs.pipe({r["stage"]: str(i).encode() for i, r in enumerate(manifest, 1)})
        assert all(not fs.exists(r["dest"]) for r in manifest)
    proxy = NfsOutcomeProxy(("127.0.0.1", 12049))
    try:
        proxy.arm("lost", RENAME)
        first = manifest[0]
        child = multiprocessing.get_context("spawn").Process(
            target=publish, args=(minor, proxy.endpoint, first)
        )
        child.start()
        child.join(15)
        if child.is_alive():
            child.kill()
            child.join()
        assert child.exitcode == 47
    finally:
        proxy.close()
    # One publisher, now gone. A completed server reply precedes the disconnect.
    (event,) = proxy.mutations
    assert event["operations"] == ["RENAME"]
    assert event["action"] == "lost" and event["server_success"]
    with connect(minor) as fresh:
        names = {Path(p).name for p in fresh.ls(root, detail=False)}
        actual = {
            root + "/" + name: digest(fresh.cat_file(root + "/" + name))
            for name in names
        }
        assert actual == {
            first["dest"]: first["output"],
            manifest[1]["stage"]: manifest[1]["output"],
        }
        print(
            json.dumps(
                dict(minor=minor, unknown_reply=1, matched_outputs=1, pending_stages=1)
            )
        )
        # Only the isolated fixture disposes of the whole export.


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("enable assertions")
    shadow(int(sys.argv[1]), Path(sys.argv[2]))
    reconcile(int(sys.argv[1]))
