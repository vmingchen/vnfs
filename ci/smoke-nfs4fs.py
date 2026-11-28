#!/usr/bin/env python3
"""Verify one nfs4fs entry point per fresh installed-package interpreter."""

import argparse
import sys
from tempfile import TemporaryDirectory

import fsspec


def main():
    exports = {"nfs4": "Nfs4FileSystem", "vfsi": "VfsiFileSystem"}
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("protocol", choices=tuple(exports))
    protocol = parser.parse_args().protocol

    assert "nfs4fs" not in sys.modules, "discovery requires a fresh interpreter"
    discovered = fsspec.get_filesystem_class(protocol)
    import nfs4fs

    assert discovered is getattr(nfs4fs, exports[protocol])
    assert discovered.protocol == protocol
    with TemporaryDirectory() as root:
        with fsspec.filesystem(
            protocol, backend="dummy", dummy_root=root, skip_instance_cache=True
        ) as fs:
            fs.pipe_file("/smoke", b"wheel-ok")
            assert fs.cat_file("/smoke") == b"wheel-ok"
    print(f"nfs4fs {nfs4fs.__version__}: {protocol} entry point OK")


if __name__ == "__main__":
    main()
