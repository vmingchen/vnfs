#!/usr/bin/env python3
"""Verify one nfs4fs entry point per fresh installed-package interpreter."""

import argparse
import sys
from pathlib import Path
from tempfile import TemporaryDirectory

import fsspec


def main():
    if not __debug__:
        raise RuntimeError("run without Python optimization to enable checks")
    exports = {"nfs4": "Nfs4FileSystem", "vfsi": "VfsiFileSystem"}
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("protocol", choices=tuple(exports))
    protocol = parser.parse_args().protocol

    assert "nfs4fs" not in sys.modules, "discovery requires a fresh interpreter"
    with TemporaryDirectory() as root:
        urls = [f"{protocol}://{host}/new/{host}" for host in ("server-a", "server-b")]
        try:
            fsspec.open_files(
                urls,
                "wb",
                expand=False,
                auto_mkdir=True,
                backend="dummy",
                dummy_root=root,
            )
        except ValueError as error:
            assert "URL authority" in str(error)
        else:
            raise AssertionError("mixed authorities were accepted")
        assert not (Path(root) / "new").exists()
        assert "nfs4fs" in sys.modules, "fsspec did not discover the adapter"
        import nfs4fs

        discovered = fsspec.get_filesystem_class(protocol)
        assert discovered is getattr(nfs4fs, exports[protocol])
        assert discovered.protocol == protocol
        with fsspec.filesystem(
            protocol, backend="dummy", dummy_root=root, skip_instance_cache=True
        ) as fs:
            payloads = {"/smoke-1": b"wheel", "/smoke-2": b"ok"}
            fs.pipe(payloads)
            assert fs.cat(list(payloads)) == payloads
            assert fs.cat_file("/smoke-1") == b"wheel"
        with fsspec.open_files(
            f"{protocol}:///smoke-*",
            backend="dummy",
            dummy_root=root,
            skip_instance_cache=True,
        ) as handles:
            assert [file.read() for file in handles] == list(payloads.values())
    print(f"nfs4fs {nfs4fs.__version__}: {protocol} entry point OK")


if __name__ == "__main__":
    main()
