"""Operational checks for installed nfs4fs and its matching shared engine."""

import json

import pytest
from nfs4fs import Nfs4FileSystem
from nfs4fs import __main__ as doctor
from nfs4fs._metrics import Slot

from ._servers import nfs_fixture_root


@pytest.mark.parametrize(
    "extra",
    [
        ["--write"],
        ["--scratch", "/private"],
        ["--write", "--scratch", "/../private"],
        ["--password", "secret"],
        ["--timeout", "nan"],
    ],
)
def test_invalid_config_redacted(extra, capsys):
    with pytest.raises(SystemExit) as caught:
        doctor.main(
            [
                "doctor",
                "--host",
                "secret",
                "--auth",
                "auth_sys",
                "--read",
                "/private",
                *extra,
            ]
        )
    assert caught.value.code == 2
    assert json.loads(capsys.readouterr().err) == dict(
        ok=False, stage="configuration", error="invalid_arguments"
    )


def test_doctor_redacts_exception(monkeypatch, capsys):
    def fail(**kwargs):
        raise PermissionError("secret endpoint /private principal")

    monkeypatch.setattr(doctor, "Nfs4FileSystem", fail)
    assert (
        doctor.main(
            [
                "doctor",
                "--host",
                "secret",
                "--auth",
                "krb5i",
                "--service-principal",
                "principal",
                "--read",
                "/private",
            ]
        )
        == 1
    )
    output = capsys.readouterr()
    assert not output.err
    assert json.loads(output.out)["error"] == "permission"
    assert all(token not in output.out for token in ("secret", "private", "principal"))


def test_unknown_mutation_counts_once_per_dispatch():
    slot = Slot()
    error = TimeoutError()
    error.failure_state = "not_attempted"

    def fail(*args):
        raise error

    for state, name, count in [
        ("not_attempted", "write", 0),
        ("unknown", "read", 0),
        ("unknown", "open", 1),
    ]:
        error.failure_state = state
        with pytest.raises(TimeoutError):
            slot.call(name, fail, ("/path", "wb"), {})
        assert slot.uncertain == count
    slot.call("pwritev", lambda: [error, error], (), {})
    assert slot.uncertain == 2


def test_counters_and_doctor(nfs_parameters, capsys, monkeypatch):
    host, minor = nfs_parameters
    root = nfs_fixture_root("diagnostic")
    options = dict(
        host=host,
        minor_version=minor,
        auth="auth_sys",
        root=root,
        skip_instance_cache=True,
    )
    with Nfs4FileSystem(
        **options, metrics=True, connection_pool_size=2, use_listings_cache=True
    ) as fs:
        fs.mkdir("/", create_parents=True)
        try:
            fs.mkdir("/scratch", mode=0o700)
            fs.pipe_file("/private", b"data")
            with fs.open("/private", "rb") as source:
                assert source.read(1) == b"d"
                assert fs.stats()["open_handles"] == 1
            fs.invalidate_cache()
            fs.ls("/")
            fs.ls("/")
            before = fs.stats()
            assert before["listing_hits"] and before["listing_misses"]
            assert before["rpc_calls"] > 0
            assert before == fs.stats()
            with Nfs4FileSystem(**options) as other:
                assert other.cat("/private") == b"data"
                assert "rpc_calls" not in other.stats()
                assert fs.stats() == before
            fs._client.reconnect()
            assert fs.cat("/private") == b"data"
            info = fs.diagnostics()
            assert info["sessions"] == len(info["slots"]) == 2
            assert info["session_replacements"] == info["replacement_attempts"] == 2
            assert info["rpc_calls"] > before["rpc_calls"]
            assert info["rpc_calls"] == sum(s["rpc_calls"] for s in info["slots"])
            assert root not in json.dumps(info)
            args = [
                "doctor",
                "--host",
                host,
                "--auth",
                "auth_sys",
                "--root",
                root,
                "--read",
                "/private",
            ]
            if minor:
                args.extend(["--minor", str(minor)])
            for extra in ([], ["--write", "--scratch", "/scratch"]):
                assert doctor.main(args + extra) == 0
                raw = capsys.readouterr().out
                assert root not in raw and "/private" not in raw and host not in raw
                report = json.loads(raw)
                assert report["ok"] and ("inspect_scratch" in report) == bool(extra)
                fs.invalidate_cache()
                assert not fs.ls("/scratch")
            fs.mkdir("/public", mode=0o755)
            fs.symlink("scratch", "/link")
            for path in ("/private", "/public", "/link"):
                assert doctor.main(args + ["--write", "--scratch", path]) == 1
                assert json.loads(capsys.readouterr().out)["stage"] == "scratch"
            # Simulate replacement immediately before cleanup. Never remove
            # an entry whose identity differs from the original descriptor.
            identity = doctor._handle_identity
            calls = 0

            def changed(attrs):
                nonlocal calls
                calls += 1
                return identity(attrs) if calls == 1 else (None, None)

            monkeypatch.setattr(doctor, "_handle_identity", changed)
            assert doctor.main(args + ["--write", "--scratch", "/scratch"]) == 1
            report = json.loads(capsys.readouterr().out)
            assert report["stage"] == "cleanup" and report["inspect_scratch"]
            fs.invalidate_cache()
            assert len(fs.ls("/scratch")) == 1
        finally:
            fs.rm("/", recursive=True)
    assert fs.stats()["closed"] and fs.stats()["sessions"] == 0
    assert fs.stats()["rpc_calls"] >= info["rpc_calls"]


def test_authentication_classification():
    assert (
        doctor.category(ConnectionError("RPCSEC_GSS negotiation failed"))
        == "authentication"
    )
    assert doctor.category(ConnectionError("unreachable")) == "connection"


def test_interrupted_replacement_and_draining(tmp_path, monkeypatch):
    from concurrent.futures import ThreadPoolExecutor
    from threading import Event

    from vfsi_fsspec import _fs

    def interrupt(*args):
        raise KeyboardInterrupt

    with Nfs4FileSystem(
        backend="dummy",
        dummy_root=str(tmp_path),
        skip_instance_cache=True,
        metrics=True,
    ) as fs:
        with monkeypatch.context() as patch:
            patch.setattr(_fs, "_NativeSession", interrupt)
            with pytest.raises(KeyboardInterrupt):
                fs._client.reconnect()
        assert fs.stats()["session_replacements"] == 0
        assert fs.stats()["replacement_attempts"] == 1
        started, release = Event(), Event()
        client = fs._client._clients[0]
        original = client.shutdown

        def wait():
            started.set()
            assert release.wait(5)
            original()

        monkeypatch.setattr(client, "shutdown", wait)
        with ThreadPoolExecutor(1) as executor:
            pending = executor.submit(fs.close)
            try:
                assert started.wait(5)
                info = fs.diagnostics()
                assert info["closing_sessions"] == 1 and not info["closed"]
            finally:
                release.set()
            pending.result(timeout=5)
        assert fs.stats()["closed"]


def test_child_does_not_report_parent_sessions(tmp_path):
    import os

    if not hasattr(os, "fork"):
        pytest.skip("requires fork")
    # Fork a single-threaded process, away from pytest's live RPC workers.
    import subprocess
    import sys
    import textwrap

    script = """
    import os
    import signal
    import sys
    from nfs4fs import Nfs4FileSystem

    with Nfs4FileSystem(
        backend="dummy",
        dummy_root=sys.argv[1],
        skip_instance_cache=True,
        use_listings_cache=True,
        metrics=True,
    ) as fs:
        fs.pipe_file("/f", b"original")
        fs.ls("/")
        fs.ls("/")
        before = fs.stats()
        assert before["listing_hits"]
        with fs.open("/f", "rb") as handle:
            pid = os.fork()
            if pid == 0:
                signal.alarm(5)
                try:
                    inherited = fs.diagnostics()
                    assert inherited["inherited"] and not inherited["sessions"]
                    assert not inherited["slots"] and not inherited["open_handles"]
                    assert fs.cat_file("/f") == b"original"
                    assert not fs.diagnostics()["inherited"]
                    assert fs.stats()["listing_hits"] == 0
                    fs.close()
                except BaseException:
                    os._exit(1)
                os._exit(0)
            assert os.waitpid(pid, 0) == (pid, 0)
            assert handle.read() == b"original"
        assert fs.stats()["listing_hits"] == before["listing_hits"]
    """
    subprocess.run(
        [sys.executable, "-c", textwrap.dedent(script), str(tmp_path)],
        timeout=15,
        check=True,
    )
