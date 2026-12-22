"""Compare installed wheels using the same live tests in each clean environment.

Use only an isolated, writable test export. Run once per wheel pair and server.
"""

import argparse
import hashlib
import importlib
import importlib.metadata
import json
import os
import platform
import subprocess
import sys
import tempfile
import xml.etree.ElementTree as ET
import zipfile
from pathlib import Path

REPO = Path(__file__).resolve().parents[1]
TESTS = REPO / "adapters" / "nfs4fs" / "tests"


def verify_wheel(directory, package):
    # Both the released and development builds can have the same version.
    wheels = list(directory.glob(package + "-*.whl"))
    if len(wheels) != 1:
        raise ValueError(f"expected one {package} wheel in {directory}")
    wheel = wheels[0]
    dist = importlib.metadata.distribution(package)
    with zipfile.ZipFile(wheel) as archive:
        for module in (package, package + "._fs"):
            check_module(archive, dist, module)
        if package == "nfs4fs":
            check_module(archive, dist, "nfs4fs._native")
        for name in archive.namelist():
            if name.endswith("/") or ".dist-info/" in name:
                continue
            if dist.locate_file(name).read_bytes() != archive.read(name):
                raise ValueError(f"{name} differs from {wheel.name}")
    return dict(
        filename=wheel.name,
        version=dist.version,
        sha256=hashlib.sha256(wheel.read_bytes()).hexdigest(),
    )


def check_module(archive, dist, module):
    origin = Path(importlib.import_module(module).__file__).resolve()
    name = origin.relative_to(dist.locate_file("").resolve()).as_posix()
    if name not in archive.namelist():
        raise ValueError(f"{module} loaded outside the wheel")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--wheels", type=Path, required=True)
    parser.add_argument("--server", required=True, help="isolated test host:port")
    parser.add_argument("--minor", choices=("1", "2"), required=True)
    parser.add_argument("--root", required=True, help="relative scratch directory")
    parser.add_argument(
        "--output", type=Path, required=True, help="new report directory"
    )
    args = parser.parse_args()
    if not args.server or any(part in ("", ".", "..") for part in args.root.split("/")):
        parser.error("specify a test endpoint and a relative scratch directory")
    if not sys.flags.isolated:
        parser.error("run with python -I to isolate package discovery")
    args.output.mkdir()
    os.environ.pop("PYTEST_ADDOPTS", None)
    os.environ["PYTEST_DISABLE_PLUGIN_AUTOLOAD"] = "1"
    report = {
        "python": platform.python_version(),
        "server": args.server,
        "root": args.root,
        "machine": platform.machine(),
        "fsspec": importlib.metadata.version("fsspec"),
        "minor": int(args.minor),
        "wheels": [verify_wheel(args.wheels, p) for p in ("nfs4fs", "vfsi_fsspec")],
    }
    (args.output / "environment.json").write_text(json.dumps(report, indent=2) + "\n")
    xml = args.output.resolve() / "contract.xml"
    with tempfile.TemporaryDirectory() as tmp:

        def run(*command):
            subprocess.run([sys.executable, "-I", *command], check=True, cwd=tmp)

        run("-m", "pip", "check")
        for protocol in ("nfs4", "vfsi"):
            run(REPO / "ci" / "smoke-nfs4fs.py", protocol)
        os.environ.update(
            VFSI_NFS_REQUIRED="1",
            VFSI_NFS_SERVER=args.server,
            VFSI_NFS_MINOR=args.minor,
            VFSI_NFS_TEST_ROOT=args.root,
        )
        live = TESTS / "test_nfs_integration.py"
        run(
            "-m",
            "pytest",
            "-q",
            "-rs",
            "-p",
            "no:cacheprovider",
            f"--junitxml={xml}",
            TESTS / "test_production_contract.py",
            f"{live}::test_correctness_suite_on_nfs",
            f"{live}::test_nfs_identity_and_required_server_copy",
            f"{live}::test_bulk_cat_preserves_shuffled_unaligned_file_contents",
        )
    cases = ET.parse(xml).findall(".//testcase")
    if len(cases) != 7 or any(case.find("skipped") is not None for case in cases):
        raise SystemExit("Missing required contract coverage")


if __name__ == "__main__":
    main()
