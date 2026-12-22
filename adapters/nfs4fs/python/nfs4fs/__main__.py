"""Redacted, read-only by default installation and endpoint checks."""

import argparse
import errno
import json
import math
import os
import sys
import time
import uuid
from importlib.metadata import version

from vfsi_fsspec._fs import _handle_identity

from . import Nfs4FileSystem, __version__


class Parser(argparse.ArgumentParser):
    def error(self, message):
        # argparse error strings can include credentials and internal paths.
        self.exit(
            2, '{"ok":false,"stage":"configuration","error":"invalid_arguments"}\n'
        )


def path(value):
    if not value.startswith("/") or any(
        p in ("", ".", "..") for p in value.split("/")[1:]
    ):
        raise argparse.ArgumentTypeError("expected a path below the filesystem root")
    return value


def options(argv):
    parser = Parser(prog="python -m nfs4fs", allow_abbrev=False)
    parser.add_argument("command", choices=["doctor"])
    endpoint = parser.add_mutually_exclusive_group(required=True)
    endpoint.add_argument("--host")
    endpoint.add_argument("--mount")
    parser.add_argument("--auth", choices=("auth_sys", "krb5", "krb5i"))
    parser.add_argument("--minor", type=int, choices=(1, 2))
    parser.add_argument("--root")
    parser.add_argument("--service-principal")
    parser.add_argument(
        "--read",
        required=True,
        type=path,
        help="known readable regular file under the remote root",
    )
    parser.add_argument(
        "--timeout",
        type=float,
        default=5,
        help="connect and per-RPC timeout in seconds",
    )
    parser.add_argument(
        "--write", action="store_true", help="opt in to one exclusive-create probe"
    )
    parser.add_argument(
        "--scratch",
        type=path,
        help="existing private directory reserved for the write probe",
    )
    args = parser.parse_args(argv)
    if (
        not math.isfinite(args.timeout)
        or args.timeout <= 0
        or args.write != bool(args.scratch)
    ):
        parser.error("invalid timeout or incomplete write options")
    if args.mount:
        if any(
            x is not None
            for x in (
                args.host,
                args.auth,
                args.root,
                args.minor,
                args.service_principal,
            )
        ):
            parser.error("mount conflicts with connection settings")
        config = {"mount": args.mount}
    else:
        if (
            not args.host
            or not args.auth
            or (args.auth == "auth_sys" and args.service_principal is not None)
        ):
            parser.error("invalid connection settings")
        config = dict(
            host=args.host,
            auth=args.auth,
            root=args.root or "",
            minor_version=args.minor,
            service_principal=args.service_principal,
        )
    return args, config


def category(error):
    if getattr(error, "transport_kind", None) == "auth":
        return "authentication"
    if isinstance(error, PermissionError):
        return "permission"
    if isinstance(error, FileNotFoundError):
        return "missing"
    if isinstance(error, TimeoutError):
        return "timeout"
    if isinstance(error, ConnectionError):
        # Setup failures predate the structured transport_kind="auth" signal.
        if any(
            message in str(error)
            for message in (
                "RPCSEC_GSS negotiation failed",
                "failed to create AUTH_SYS credentials",
                "RPC authentication setup failed",
            )
        ):
            return "authentication"
        return "connection"
    if isinstance(error, ValueError):
        return "configuration"
    if isinstance(error, ImportError):
        return "installation"
    if isinstance(error, OSError) and error.errno == errno.EROFS:
        return "read_only"
    return "check_failed"


def run(args, config):
    report = {"ok": False, "stage": "installation"}
    started = time.monotonic()
    try:
        report["versions"] = {
            k: version(k) for k in ("nfs4fs", "vfsi-fsspec", "fsspec")
        }
        if report["versions"]["nfs4fs"] != __version__:
            raise ImportError
        report["stage"] = "connection"
        with Nfs4FileSystem(
            **config,
            metrics=True,
            skip_instance_cache=True,
            connect_timeout=args.timeout,
            request_timeout=args.timeout,
            auto_reconnect=False,
            cache_type="none",
            use_listings_cache=False,
        ) as fs:
            report["auth"] = fs.auth
            report["stage"] = "read"
            if fs.info(args.read)["type"] != "file":
                raise ValueError
            with fs.open(args.read, "rb") as source:
                source.read(4096)
            if args.write:
                report["stage"] = "scratch"
                # Require a dedicated existing directory and reject link components.
                prefix = ""
                for part in fs._native_path(args.scratch)[1:].split("/"):
                    prefix += "/" + part
                    attrs = fs._client.lstat(prefix)
                    if attrs["type"] != "directory":
                        raise ValueError
                if attrs.get("mode") is None or attrs["mode"] & 0o077:
                    raise PermissionError
                name = args.scratch + "/.nfs4fs-doctor-" + uuid.uuid4().hex
                payload = os.urandom(32)
                report["stage"] = "create"
                report["inspect_scratch"] = True
                with fs.open(name, "xb") as target:
                    target.write(payload)
                    created = _handle_identity(fs._client.fstat(target._fd))
                    if created is None:
                        raise OSError
                report["stage"] = "verify"
                with fs.open(name, "rb") as target:
                    if target.read(len(payload) + 1) != payload:
                        raise OSError
                report["stage"] = "cleanup"
                current = fs._client.lstat(fs._native_path(name))
                if current["type"] != "file" or _handle_identity(current) != created:
                    raise OSError
                fs.rm_file(name)
                report["inspect_scratch"] = False
            report["diagnostics"] = fs.diagnostics()
            report["stage"] = "shutdown"
        report.update(stage="complete", ok=True)
    except Exception as error:
        report["error"] = category(error)
    report["elapsed_ms"] = round((time.monotonic() - started) * 1000, 2)
    return report


def main(argv=None):
    report = run(*options(argv))
    print(json.dumps(report, sort_keys=True))
    return 0 if report["ok"] else 1


if __name__ == "__main__":
    sys.exit(main())
