"""Run fsspec's upstream abstract test suite against Nfs4FileSystem.

These are the same generic contract tests fsspec uses for its own
implementations (open/pipe/copy/get/put), run against both the local-directory
(dummy) backend and, when configured, live NFS.
"""

import os
import posixpath
import tempfile
import uuid

import fsspec
import pytest
from fsspec.tests.abstract import AbstractFixtures
from fsspec.tests.abstract.copy import AbstractCopyTests
from fsspec.tests.abstract.get import AbstractGetTests
from fsspec.tests.abstract.open import AbstractOpenTests
from fsspec.tests.abstract.pipe import AbstractPipeTests
from fsspec.tests.abstract.put import AbstractPutTests


class Nfs4AbstractFixtures(AbstractFixtures):
    @pytest.fixture(params=["dummy", "nfs"])
    def fs(self, request):
        if request.param == "dummy":
            with tempfile.TemporaryDirectory(prefix="nfs4fs_abstract_") as root:
                with fsspec.filesystem(
                    "nfs4",
                    backend="dummy",
                    dummy_root=root,
                    auto_mkdir=True,
                    skip_instance_cache=True,
                ) as fs:
                    yield fs
            return
        host, minor_version = request.getfixturevalue("nfs_parameters")
        nfs_root = f"git/nfs4fs_abstract_{os.getpid()}_{uuid.uuid4().hex[:8]}"
        with fsspec.filesystem(
            "nfs4",
            host=host,
            root=nfs_root,
            auto_mkdir=True,
            minor_version=minor_version,
            auth="auth_sys",
            skip_instance_cache=True,
        ) as fs:
            fs.mkdir("nfs4:///", create_parents=True)
            try:
                yield fs
            finally:
                try:
                    fs.rm("nfs4:///", recursive=True)
                except Exception:
                    pass

    @pytest.fixture
    def fs_join(self):
        return posixpath.join

    @pytest.fixture
    def fs_path(self):
        return "/"


class TestAbstractOpen(AbstractOpenTests, Nfs4AbstractFixtures):
    pass


class TestAbstractPipe(AbstractPipeTests, Nfs4AbstractFixtures):
    pass


class TestAbstractCopy(AbstractCopyTests, Nfs4AbstractFixtures):
    pass


class TestAbstractGet(AbstractGetTests, Nfs4AbstractFixtures):
    pass


class TestAbstractPut(AbstractPutTests, Nfs4AbstractFixtures):
    pass
