"""Inventory immutable distributions, check approval and reconcile the PyPI file set."""

import argparse
import hashlib
import json
import os
import re
import subprocess
import time
import urllib.error
import urllib.request
import zipfile
from pathlib import Path

import tomllib


def digest(data):
    return hashlib.sha256(data).hexdigest()


def inventory(folder, package, revision):
    files = {}
    libraries = {}
    variants = set()
    versions = set()
    prefix = package.replace("-", "_")
    for path in sorted(folder.iterdir()):
        name = path.name
        match = re.fullmatch(
            prefix + r"-([0-9]+(?:\.[0-9]+){2})(\.tar\.gz|-.+\.whl)", name
        )
        if not match or path.is_symlink() or not path.is_file():
            raise ValueError("unexpected distribution: " + name)
        versions.add(match[1])
        files[name] = digest(path.read_bytes())
        if name.endswith(".tar.gz"):
            variants.add("source")
            continue
        with zipfile.ZipFile(path) as wheel:
            names = wheel.namelist()
            if len(names) != len(set(names)):
                raise ValueError("duplicate wheel member in " + name)
            metadata = wheel.read(f"{prefix}-{match[1]}.dist-info/WHEEL").decode()
            if re.findall(r"^Tag: (.+)$", metadata, re.MULTILINE) != [match[2][1:-4]]:
                raise ValueError("wheel metadata tag does not match filename")
            native = {
                item: digest(wheel.read(item))
                for item in names
                if re.search(r"\.so(?:\.|$)", item)
            }
        if package == "vfsi-fsspec":
            if native or match[2] != "-py3-none-any.whl":
                raise ValueError("expected a pure engine wheel")
            variants.add("pure")
        else:
            if not any(item.startswith("nfs4fs/_native.") for item in native):
                raise ValueError("missing native extension")
            libraries[name] = native
            tags = re.fullmatch(r"-(cp39-abi3|cp314-cp314t)-(.+)\.whl", match[2])
            if not tags:
                raise ValueError("unexpected wheel ABI")
            arch = tags[2].removeprefix("manylinux_2_28_")
            if tags[2] not in {"manylinux_2_28_aarch64", "manylinux_2_28_x86_64"}:
                raise ValueError("unsupported wheel platform")
            variants.add(f"{tags[1]}-{arch}")
    expected = (
        {"source", "pure"}
        if package == "vfsi-fsspec"
        else {"source", "cp39-abi3-x86_64", "cp39-abi3-aarch64", "cp314-cp314t-x86_64"}
    )
    if variants != expected or len(files) != len(expected) or len(versions) != 1:
        raise ValueError("incomplete or inconsistent distribution set")
    return {
        "package": package,
        "version": versions.pop(),
        "revision": revision,
        "files": files,
        "native": libraries,
    }


def reconcile(record, urls):
    received = {entry["filename"]: entry["digests"]["sha256"] for entry in urls}
    if (
        len(received) != len(urls)
        or not received.items() <= record["files"].items()
        or any(entry["yanked"] for entry in urls)
    ):
        raise ValueError("published files differ from the approved set or are yanked")

    if received != record["files"]:
        raise LookupError("index is incomplete")


def verify_index(record, url):
    for attempt in range(6):
        if attempt:
            time.sleep(5)
        try:
            with urllib.request.urlopen(url, timeout=30) as response:
                reconcile(record, json.load(response)["urls"])
            return
        except urllib.error.HTTPError as error:
            if error.code not in (404, 429, 500, 502, 503, 504):
                raise
        except (LookupError, urllib.error.URLError, TimeoutError):
            pass
    raise SystemExit("index verification incomplete")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("package", choices=["nfs4fs", "vfsi-fsspec"])
    parser.add_argument(
        "mode", choices=["freeze", "authorize", "verify-index", "floor"]
    )
    args = parser.parse_args()
    if args.mode == "floor":
        project = tomllib.loads(Path("adapters/nfs4fs/pyproject.toml").read_text())[
            "project"
        ]
        (engine,) = [
            d for d in project["dependencies"] if d.startswith("vfsi-fsspec>=")
        ]
        print(engine.split(",")[0].replace(">=", "=="))
        return
    revision = subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip()
    record = inventory(Path("dist"), args.package, revision)
    if args.package == "nfs4fs":
        directory = Path("engine" if args.mode == "freeze" else "approved/engine")
        (wheel,) = directory.glob("vfsi_fsspec-*.whl")
        record["engine"] = {wheel.name: digest(wheel.read_bytes())}
        record["lock"] = digest(Path("adapters/nfs4fs/Cargo.lock").read_bytes())
    data = (json.dumps(record, indent=2, sort_keys=True) + "\n").encode()
    print("Distribution manifest SHA-256", digest(data))
    if args.mode == "freeze":
        Path("release-set.json").write_bytes(data)
        return
    if Path("approved/release-set.json").read_bytes() != data:
        raise SystemExit("distribution differs from frozen files")
    tag = args.package + "-v" + record["version"]
    if (
        os.environ.get("GITHUB_REF") != "refs/tags/" + tag
        or os.environ.get("GITHUB_SHA") != revision
    ):
        raise SystemExit("tag or source revision mismatch")
    if digest(data) != os.environ.get("APPROVED_SHA256"):
        raise SystemExit("missing or stale pypi environment approval digest")
    if args.mode == "verify-index":
        url = f'https://pypi.org/pypi/{args.package}/{record["version"]}/json'
        verify_index(record, url)


if __name__ == "__main__":
    main()
