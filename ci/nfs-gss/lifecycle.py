"""Installed-wheel Kerberos tests. Run only via --wheel-lifecycle."""

from contextlib import ExitStack, contextmanager
import errno
from importlib.metadata import version
import os
from pathlib import Path
import socket
import subprocess
import sys
import sysconfig
import time

import fsspec
import nfs4fs
import vfsi_fsspec

sys.path.append(str(Path(__file__).resolve().parents[1]))
from nfs_outcome_fixture import NfsOutcomeProxy, padded, receive, send, word

DATA = b"authenticated payload"
PATH = "/private/data"
SERVICE = {"krb5": 1, "krb5i": 2}


class SecurityProxy(NfsOutcomeProxy):
    """Check the minor and GSS service, retaining only connection identities."""

    def __init__(self, upstream, minor, auth):
        self.expected = (SERVICE[auth], minor)
        self.calls = []
        super().__init__(upstream)

    def disconnect(self):
        with self.lock:
            for stream in self.sockets:
                if stream.fileno() >= 0:
                    try:
                        stream.shutdown(socket.SHUT_RDWR)
                    except OSError as exc:
                        if exc.errno not in (errno.ENOTCONN, errno.EBADF):
                            raise

    def _serve(self, client):
        try:
            with client, socket.create_connection(self.upstream, timeout=10) as server:
                with self.lock:
                    self.sockets.extend((client, server))
                while not self.stop.is_set():
                    request = receive(client)
                    if word(request, 20) == 1:  # NFSPROC4_COMPOUND
                        # RFC 2203: RPCSEC_GSS credential, DATA, service.
                        assert word(request, 24) == 6 and word(request, 36) == 0
                        service = word(request, 44)
                        at = 24
                        for _ in range(2):  # credential, verifier
                            at += 8 + padded(word(request, at + 4))
                        if service == 2:
                            at += 8  # wrapped data length, sequence number
                        minor = word(request, at + 4 + padded(word(request, at)))
                        assert (service, minor) == self.expected, (service, minor)
                        self.calls.append(client)
                    send(server, request)
                    send(client, receive(server))
        except (EOFError, ConnectionResetError, BrokenPipeError):
            pass
        except Exception as exc:
            self.errors.append(repr(exc))


def connect(endpoint, minor, auth, service="nfs@localhost."):
    return fsspec.filesystem(
        "nfs4",
        host=endpoint,
        auth=auth,
        minor_version=minor,
        request_timeout=1,
        service_principal=None if auth == "auth_sys" else service,
        skip_instance_cache=True,
        use_listings_cache=False,
        cache_type="none",
    )


@contextmanager
def denied(error, code=None, message=None):
    try:
        yield
    except error as exc:
        if code is not None:
            assert exc.errno == code, exc
        if message is not None:
            assert message in str(exc), exc
    else:
        raise AssertionError(f"expected {error.__name__}")


def check_access(fs, root):
    assert fs.cat_file(PATH) == DATA
    assert fs.exists(PATH)
    for path in (PATH, "/new"):
        with denied(OSError, errno.EROFS):
            fs.pipe_file(path, b"blocked")
    with denied(OSError, errno.EROFS):
        fs.rm_file(PATH)
    assert not (root / "new").exists()
    assert (root / "private/data").read_bytes() == DATA
    private = root / "private"
    try:
        private.chmod(0)
        for method in (fs.cat_file, fs.info, fs.exists):
            with denied(PermissionError, errno.EACCES):
                method(PATH)
    finally:
        private.chmod(0o700)
    assert fs.cat_file(PATH) == DATA


def ticket_valid():
    return subprocess.run(["klist", "-s"]).returncode == 0


def run(port, root):
    if os.environ.get("KRB5CCNAME") != f"FILE:{Path.cwd()}/client.ccache":
        raise SystemExit("run via ci/run-nfs-gss-integration.sh --wheel-lifecycle")
    for module in (nfs4fs, vfsi_fsspec, fsspec):
        assert any(
            Path(sysconfig.get_path(key)).resolve()
            in Path(module.__file__).resolve().parents
            for key in ("purelib", "platlib")
        ), module
        print(module.__name__, version(module.__name__))
    (root / "private").mkdir(mode=0o700)
    (root / "private/data").write_bytes(DATA)
    for minor in (1, 2):
        endpoint = f"127.0.0.1:{port}"
        with denied(PermissionError, errno.EACCES):
            with connect(endpoint, minor, "auth_sys") as fs:
                fs.cat_file(PATH)
                raise AssertionError("unauthorized read succeeded")
        with denied(ValueError, message="auth must be"):
            connect(endpoint, minor, "krb5p")
        print(f"NFSv4.{minor} AUTH_SYS denied, unsupported krb5p rejected")

    with ExitStack() as stack:
        clients = {}
        subprocess.run(
            ["kinit", "-l", "30s", "-r", "1h", "vnfs-client@VFSI.TEST"],
            input=b"vnfs-client\n",
            check=True,
        )
        for minor in (1, 2):
            for auth in SERVICE:
                proxy = SecurityProxy(("127.0.0.1", port), minor, auth)
                stack.callback(proxy.close)
                with denied(ConnectionError, message="RPCSEC_GSS negotiation failed"):
                    with connect(
                        proxy.endpoint, minor, auth, "unlisted@localhost."
                    ) as wrong:
                        wrong.cat_file(PATH)
                        raise AssertionError("unauthorized read succeeded")
                fs = stack.enter_context(connect(proxy.endpoint, minor, auth))
                check_access(fs, root)
                clients[minor, auth] = fs, proxy
                print(
                    f"NFSv4.{minor} {auth} wrong service rejected, EROFS and EACCES verified"
                )

        assert ticket_valid()
        deadline = time.monotonic() + 35
        while ticket_valid():
            assert time.monotonic() < deadline, "short ticket did not expire"
            time.sleep(0.25)
        time.sleep(2)  # also exceed the fixture's 1s GSS clock skew
        for (minor, auth), (fs, proxy) in clients.items():
            with denied(ConnectionError, message="RPCSEC_GSS negotiation failed"):
                with connect(proxy.endpoint, minor, auth) as fresh:
                    fresh.cat_file(PATH)
                    raise AssertionError("unauthorized read succeeded")
            with denied(PermissionError, errno.EACCES):
                fs.exists(PATH)
            proxy.disconnect()
            print(
                f"NFSv4.{minor} {auth} expired connection denied, exists raised EACCES"
            )

        subprocess.run(["kinit", "-R"], check=True)
        assert ticket_valid()
        for (minor, auth), (fs, proxy) in clients.items():
            previous = set(proxy.calls)
            assert previous
            assert fs.cat_file(PATH) == DATA
            assert proxy.calls[-1] not in previous, "no new TCP connection"
            print(
                f"NFSv4.{minor} {auth} renewed and reconnected, {len(proxy.calls)} protected compounds"
            )

    assert ticket_valid(), "renewed ticket expired before client shutdown"
    print("All four clients closed with a valid renewed ticket")


if __name__ == "__main__":
    run(int(sys.argv[1]), Path(sys.argv[2]))
