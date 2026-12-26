"""Run only in the disposable companion mTLS fixture."""

import errno
import sys
from pathlib import Path
from unittest.mock import patch

import pytest
from vseaweedfs import SeaweedFileSystem

options = dict(
    host="127.0.0.1:28897",
    root="/probe",
    ca_file="ca.crt",
    cert_file="reader.crt",
    key_file="reader.key",
    token_file="writer.token",
    volume_endpoints=["127.0.0.1:18097"],
)


def main():
    with SeaweedFileSystem(**options) as reader:
        with pytest.raises(OSError):
            reader.pipe_file("/readonly", b"bad")
        assert not reader.exists("/readonly")
    with SeaweedFileSystem(**options, writable=True) as fs:
        if sys.argv[1] == "wrong-volume":
            with pytest.raises(OSError):
                fs.pipe_file("/wrong-python", b"bad")
            return
        for denied in ("reader.token", "short-writer.token"):
            with pytest.raises(OSError):
                with SeaweedFileSystem(
                    **{**options, "token_file": denied}, writable=True
                ) as client:
                    client.pipe_file("/denied-python", b"bad")
            assert not fs.exists("/denied-python")
        fs.makedirs("/python/nested")
        data = Path("expected.bin").read_bytes()
        path = "/python/nested/a"
        fs.pipe({path: data, "/python/b": b"second"})
        assert fs.cat([path, "/python/b"]) == {path: data, "/python/b": b"second"}
        with pytest.raises(FileExistsError):
            with fs.open(path, "xb"):
                pass
        with fs.open(path, "ab") as f:
            f.write(b"tail")
        assert fs.cat_file(path) == data + b"tail"
        with fs.open(path, "wb") as f:
            f.write(b"short")
        fs.cp_file(path, "/python/c")
        fs.mv("/python/c", "/python/d")
        assert fs.cat_file("/python/d") == b"short"
        with fs.transaction:
            with fs.open("/python/transaction", "wb") as f:
                f.write(b"committed")
            assert not fs.exists("/python/transaction")
        with pytest.raises(RuntimeError, match="aborted"):
            with fs.transaction:
                with fs.open("/python/transaction", "wb") as f:
                    f.write(b"discarded")
                raise RuntimeError("aborted")
        assert fs.cat_file("/python/transaction") == b"committed"
        with fs.transaction:
            for name in (path, "/python/b"):
                with fs.open(name, "ab") as f:
                    f.write(b"+")
        assert fs.cat_file(path) == b"short+"
        assert fs.cat_file("/python/b") == b"second+"
        # Neither an existing nor an absent snapshot may be seeded by
        # reopening a path that could now name a different file.
        with fs.transaction:
            with patch.object(
                fs, "_copy_remote_to_fileobj", side_effect=AssertionError
            ):
                for name in ("/python/b", "/python/absent"):
                    with fs.open(name, "ab") as f:
                        f.write(b"!")
        assert fs.cat_file("/python/b") == b"second+!"
        assert fs.cat_file("/python/absent") == b"!"
        with patch("vseaweedfs._StagedWrite.max_bytes", 2):
            with pytest.raises(OSError) as oversized:
                with fs.transaction:
                    with fs.open(path, "ab"):
                        pass
            assert oversized.value.errno == errno.EFBIG
        with pytest.raises(ValueError, match="one writer"):
            with fs.transaction:
                for content in (b"a", b"b"):
                    with fs.open(path, "wb") as f:
                        f.write(content)
        assert fs.cat_file(path) == b"short+"
        with SeaweedFileSystem(**options, writable=True) as other:
            for mode, name in (("ab", path), ("xb", "/python/new")):
                with pytest.raises(OSError):
                    with fs.transaction:
                        with fs.open(name, mode) as f:
                            f.write(b"stale")
                        other.pipe_file(name, b"concurrent")
                assert fs.cat_file(name) == b"concurrent"
        for op in ("write", "truncate"):
            with pytest.raises(OSError) as commit:
                with fs.transaction:
                    with fs.open("/python/oversize", "wb") as f:
                        f.write(b"partial")
                        f.seek(64 << 20)
                        with pytest.raises(OSError) as oversized:
                            if op == "write":
                                f.write(b"x")
                            else:
                                f.truncate((64 << 20) + 1)
                        assert oversized.value.errno == errno.EFBIG
            assert commit.value.errno == errno.EFBIG
            assert not fs.exists("/python/oversize")
        stats = fs.write_metrics()
        assert stats["upload_bytes"] >= len(data)
        assert stats["publications"] > 0
        assert not stats["publication_unknown"]
        assert not stats["publication_refresh_errors"]
        assert not stats["upload_errors"]
        fs.rm("/python", recursive=True)
        assert not fs.exists("/python")


main()
print("Python scoped writes verified", sys.argv[1])
