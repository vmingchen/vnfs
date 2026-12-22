"""Check the installed distribution from a clean interpreter on a private export."""

import argparse
import json
import platform
import sys
import sysconfig
import uuid
from importlib.metadata import version
from pathlib import Path

import fsspec
import nfs4fs
import vfsi_fsspec


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--port", type=int, required=True)
    parser.add_argument("--metrics", action="store_true")
    args = parser.parse_args()
    if not __debug__:
        parser.error("checks require assertions")
    roots = {Path(sysconfig.get_path(k)).resolve() for k in ("purelib", "platlib")}
    for module in (fsspec, nfs4fs, vfsi_fsspec):
        assert roots.intersection(Path(module.__file__).resolve().parents)
    if sysconfig.get_config_var("Py_GIL_DISABLED"):
        assert not sys._is_gil_enabled()
    print(
        json.dumps(
            {
                "python": sys.version,
                "machine": platform.machine(),
                "libc": platform.libc_ver(),
                "packages": {
                    p: version(p) for p in ("nfs4fs", "vfsi-fsspec", "fsspec")
                },
            }
        )
    )
    for minor in (1, 2):
        with nfs4fs.Nfs4FileSystem(
            host=f"127.0.0.1:{args.port}",
            auth="auth_sys",
            minor_version=minor,
            root="release-" + uuid.uuid4().hex,
            skip_instance_cache=True,
            metrics=args.metrics,
        ) as fs:
            fs.mkdir("/", create_parents=False)
            try:
                files = {f"/{i}": bytes([i]) * 4096 for i in range(8)}
                fs.pipe(files)
                assert fs.cat(list(files)) == files
                if args.metrics:
                    assert fs.stats()["rpc_calls"] > 0
                    assert fs.diagnostics()["slots"][0]["minor_version"] == minor
            finally:
                fs.rm("/", recursive=True)
        print(f"NFSv4.{minor} installed read/write passed")


if __name__ == "__main__":
    main()
