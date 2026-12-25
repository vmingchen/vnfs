"""Run only in test-vnfs-server.sh's disposable network and mount namespace."""

import errno
import os
import resource
import sys
import time
import uuid
from concurrent.futures import ThreadPoolExecutor
from concurrent.futures import TimeoutError as FutureTimeout
from pathlib import Path

import pytest
from nfs4fs import Nfs4FileSystem


def pressure(fs):
    # The harness selects one glibc arena before starting Python. A new
    # per-thread arena alone can consume the entire 64 MiB address budget.
    if os.environ.get("MALLOC_ARENA_MAX") != "1":
        raise RuntimeError("start the fixture with MALLOC_ARENA_MAX=1")
    # Bound virtual address growth, including native allocations. Enforce a
    # smaller result budget so a large cat fails before exhausting the process.
    soft, hard = resource.getrlimit(resource.RLIMIT_AS)
    size = int(Path("/proc/self/statm").read_text().split()[0]) * os.sysconf(
        "SC_PAGE_SIZE"
    )
    limit = size + (64 << 20)
    resource.setrlimit(
        resource.RLIMIT_AS, (min(soft, limit) if soft >= 0 else limit, hard)
    )
    try:
        with pytest.raises(OSError) as error:
            fs.cat_file("/data")
        assert error.value.errno == errno.EFBIG
    finally:
        resource.setrlimit(resource.RLIMIT_AS, (soft, hard))

    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    files = []
    try:
        resource.setrlimit(
            resource.RLIMIT_NOFILE, (min(soft, 64) if soft >= 0 else 64, hard)
        )
        with pytest.raises(OSError) as error:
            while True:
                files.append(os.open("/dev/null", os.O_RDONLY))
        assert error.value.errno == errno.EMFILE
        with pytest.raises(OSError) as exhausted:
            fs.get_file("/data", "/dev/null")
        assert exhausted.value.errno == errno.EMFILE
        assert fs.stats()["open_handles"] == 0
    finally:
        resource.setrlimit(resource.RLIMIT_NOFILE, (soft, hard))
        for fd in files:
            os.close(fd)
    assert fs.cat_file("/data", end=8) == bytes(range(8))


def saturated(fs):
    with ThreadPoolExecutor(max_workers=1) as executor:
        path = "/slow-" + uuid.uuid4().hex
        pending = executor.submit(fs.pipe_file, path, b"confirmed")
        deadline = time.monotonic() + 2
        while not fs.diagnostics()["pool_saturated"]:
            assert time.monotonic() < deadline
            time.sleep(0.01)
        assert not pending.cancel()
        with pytest.raises(FutureTimeout):
            pending.result(timeout=0.05)
        assert fs.stats()["busy_sessions"] == 1
        pending.result(timeout=5)
    assert not fs.diagnostics()["pool_saturated"]
    assert fs.cat_file(path) == b"confirmed"
    assert fs.stats()["uncertain_mutations"] == 0


def rollback(mount):
    expected = (bytes(range(251)) * 8356)[: 2 * 1024 * 1024]
    with Nfs4FileSystem(mount=mount, metrics=True, skip_instance_cache=True) as fs:
        assert fs.diagnostics()["read_only"]
        assert fs.cat_file("/data") == expected
        with pytest.raises(OSError) as error:
            fs.pipe_file("/denied", b"x")
        assert error.value.errno == errno.EROFS
        start = time.monotonic()
    assert fs.stats()["closed"]
    assert (mount / "data").read_bytes() == expected
    with pytest.raises(OSError) as error:
        (mount / "denied").touch()
    assert error.value.errno == errno.EROFS
    print("Mounted read restored in %.3f s" % (time.monotonic() - start))


def check(minor, case):
    with Nfs4FileSystem(
        host="127.0.0.1:12049",
        minor_version=minor,
        auth="auth_sys",
        auto_reconnect=False,
        metrics=True,
        skip_instance_cache=True,
        read_all_max_total_bytes=65536 if case == "pressure" else 4 << 20,
        request_timeout=0.25 if case == "timeout" else 5,
    ) as fs:
        if case == "saturated":
            saturated(fs)
        elif case == "pressure":
            pressure(fs)
        elif case == "permission":
            with pytest.raises(PermissionError):
                fs.cat_file("/data")
            assert fs.stats()["permission_errors"]
        elif case == "timeout":
            with pytest.raises(OSError) as error:
                fs.cat_file("/data")
            assert error.value.transport_kind == "timeout"
            assert fs.stats()["transport_errors"]
            # Shutdown must report the unusable session as well.
            with pytest.raises(TimeoutError) as shutdown:
                fs.close()
            assert shutdown.value.transport_kind == error.value.transport_kind
        else:
            raise ValueError(case)
        print(minor, case, fs.stats())


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("qualification requires assertions")
    if sys.argv[2] == "rollback":
        rollback(Path(sys.argv[3]))
    else:
        check(int(sys.argv[1]), sys.argv[2])
