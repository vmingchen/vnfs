"""Offline checks for the Python upload gate."""

import os
import runpy
import tempfile
import unittest
import urllib.error
import zipfile
from contextlib import chdir
from pathlib import Path
from unittest.mock import patch

gate = runpy.run_path(str(Path(__file__).with_name("python-release-set.py")))


def wheel(name, tag):
    path = Path("dist") / f"{name}-{tag}.whl"
    with zipfile.ZipFile(path, "w") as archive:
        archive.writestr(f"{name}.dist-info/WHEEL", f"Tag: {tag}\n")
        if name.startswith("nfs4fs"):
            archive.writestr("nfs4fs/_native.abi3.so", b"fixture")
            archive.writestr("nfs4fs.libs/libexample.so.1", b"library")
    return path


class Release(unittest.TestCase):
    def setUp(self):
        self.enterContext(chdir(self.enterContext(tempfile.TemporaryDirectory())))
        Path("dist").mkdir()

    def test_three_builds(self):
        Path("dist/nfs4fs-1.2.3.tar.gz").touch()
        for tag in (
            "cp39-abi3-manylinux_2_28_aarch64",
            "cp39-abi3-manylinux_2_28_x86_64",
            "cp314-cp314t-manylinux_2_28_x86_64",
        ):
            path = wheel("nfs4fs-1.2.3", tag)
        result = gate["inventory"](Path("dist"), "nfs4fs", "test")
        self.assertEqual(len(result["native"]), 3)
        self.assertEqual(len(result["native"][path.name]), 2)
        path.unlink()
        with self.assertRaises(ValueError):
            gate["inventory"](Path("dist"), "nfs4fs", "test")
        wheel("nfs4fs-1.2.3", tag + ".any")
        with self.assertRaises(ValueError):
            gate["inventory"](Path("dist"), "nfs4fs", "test")

    def test_duplicate_wheel_members_are_rejected(self):
        Path("dist/vfsi_fsspec-1.2.3.tar.gz").touch()
        path = wheel("vfsi_fsspec-1.2.3", "py3-none-any")
        with zipfile.ZipFile(path, "a") as archive:
            archive.writestr("vfsi_fsspec/__init__.py", "first")
            with self.assertWarns(UserWarning):
                archive.writestr("vfsi_fsspec/__init__.py", "second")
        with self.assertRaisesRegex(ValueError, "duplicate"):
            gate["inventory"](Path("dist"), "vfsi-fsspec", "test")

    def test_index_sleeps_only_between_attempts(self):
        with (
            patch(
                "urllib.request.urlopen", side_effect=urllib.error.URLError("offline")
            ) as fetch,
            patch("time.sleep") as sleep,
            self.assertRaisesRegex(SystemExit, "incomplete"),
        ):
            gate["verify_index"]({}, "https://example.invalid/")
        self.assertEqual(fetch.call_count, 6)
        self.assertEqual(sleep.call_count, 5)

    def test_approval(self):
        revision = "1" * 40
        wheel("vfsi_fsspec-1.2.3", "py3-none-any")
        source = Path("dist/vfsi_fsspec-1.2.3.tar.gz")
        source.write_bytes(b"frozen")
        self.enterContext(patch("subprocess.check_output", return_value=revision))
        self.enterContext(
            patch.dict(
                os.environ,
                {
                    "GITHUB_SHA": revision,
                    "GITHUB_REF": "refs/tags/vfsi-fsspec-v1.2.3",
                    "APPROVED_SHA256": "",
                },
            )
        )

        def invoke(mode):
            with patch("sys.argv", ["gate", "vfsi-fsspec", mode]):
                gate["main"]()

        invoke("freeze")
        frozen = Path("release-set.json")
        Path("approved").mkdir()
        frozen.rename("approved/release-set.json")
        self.assertRaises(SystemExit, invoke, "authorize")
        os.environ["APPROVED_SHA256"] = gate["digest"](
            Path("approved/release-set.json").read_bytes()
        )
        invoke("authorize")
        for key in ("GITHUB_SHA", "GITHUB_REF"):
            with patch.dict(os.environ, {key: "wrong"}):
                self.assertRaises(SystemExit, invoke, "authorize")
        source.write_bytes(b"rebuild")
        self.assertRaises(SystemExit, invoke, "authorize")

    def test_index(self):
        item = {"filename": "wheel", "digests": {"sha256": "correct"}, "yanked": False}

        def check(urls):
            gate["reconcile"]({"files": {"wheel": "correct"}}, urls)

        check([item])
        self.assertRaises(LookupError, check, [])
        for bad in (
            [item, item],
            [item, dict(item, filename="extra")],
            [dict(item, yanked=True)],
            [dict(item, digests={"sha256": "changed"})],
        ):
            self.assertRaises(ValueError, check, bad)


if __name__ == "__main__":
    unittest.main()
