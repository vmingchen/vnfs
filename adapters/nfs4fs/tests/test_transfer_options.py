"""Bulk transfers preserve scalar file-open options and codec boundaries."""

import bz2
import errno
import gzip
import io
import lzma
import os
import random
import shutil
import subprocess
import sys
import textwrap
import tracemalloc

import fsspec
import pytest
from fsspec.compression import compr
from fsspec.core import OpenFile, OpenFiles


@pytest.mark.parametrize("method", ["read", "read1", "readline", "readlines"])
@pytest.mark.parametrize("limit", [16 << 20, sys.maxsize])
def test_lazy_codec_reads_small_files_with_large_budget(tmp_path, method, limit):
    data = b"tiny\n"
    (tmp_path / "tiny.gz").write_bytes(gzip.compress(data))
    opened = fsspec.open(
        "nfs4:///tiny.gz",
        "rb",
        compression="gzip",
        backend="dummy",
        dummy_root=str(tmp_path),
        read_all_max_total_bytes=limit,
        skip_instance_cache=True,
    )
    try:
        with opened as file:
            tracemalloc.start()
            try:
                got = getattr(file, method)()
                _, peak = tracemalloc.get_traced_memory()
            finally:
                tracemalloc.stop()
    finally:
        opened.fs.close()

    assert got == ([data] if method == "readlines" else data)
    assert peak < 1 << 20


@pytest.mark.parametrize("method", ["read", "readline", "readlines"])
def test_lazy_codec_rewinds_on_multi_chunk_budget_failure(tmp_path, method):
    data = b"a" * (100 << 10)
    if method == "readlines":
        data = b"first line\n" + data
    (tmp_path / "large.gz").write_bytes(gzip.compress(data))
    opened = fsspec.open(
        "nfs4:///large.gz",
        "rb",
        compression="gzip",
        backend="dummy",
        dummy_root=str(tmp_path),
        read_all_max_total_bytes=80 << 10,
        skip_instance_cache=True,
    )
    try:
        with opened as file:
            with pytest.raises(OSError) as caught:
                getattr(file, method)()
            assert caught.value.errno == errno.EFBIG
            assert file.tell() == 0
            assert file.read(4) == data[:4]

            file.seek(0)
            opened.fs.read_all_max_total_bytes = len(data)
            expected = data.splitlines(keepends=True) if method == "readlines" else data
            assert getattr(file, method)() == expected
    finally:
        opened.fs.close()


@pytest.mark.parametrize("direction", ["get", "put"])
@pytest.mark.parametrize("compression", ["gzip", "bz2", "infer"])
@pytest.mark.parametrize("oversized", [False, True])
@pytest.mark.parametrize("vector", [False, True])
def test_bulk_transfers_honor_compression(
    dummy_fs, tmp_path, direction, compression, oversized, vector
):
    fs = dummy_fs
    payloads = [b"first decoded payload" * 3, b"second decoded payload" * 3]
    codec = bz2 if compression == "bz2" else gzip
    suffix = ".bz2" if compression == "bz2" else ".gz"
    paths = [f"/file-{i}{suffix}" for i in range(2 if vector else 1)]
    locals_ = [tmp_path / f"file-{i}" for i in range(len(paths))]
    if direction == "get":
        fs.pipe({path: codec.compress(data) for path, data in zip(paths, payloads)})
    else:
        for path, data in zip(locals_, payloads):
            path.write_bytes(data)
    fs.max_batch_bytes = 8 if oversized else 1 << 20
    fs.transfer_chunk_size = 7
    remote_arg = paths if vector else paths[0]
    local_arg = [str(path) for path in locals_] if vector else str(locals_[0])
    if direction == "get":
        fs.get(remote_arg, local_arg, compression=compression)
        assert [path.read_bytes() for path in locals_] == payloads[: len(paths)]
    else:
        fs.put(local_arg, remote_arg, compression=compression)
        assert [codec.decompress(fs.cat_file(path)) for path in paths] == payloads[
            : len(paths)
        ]
    assert not fs._client._fds
    assert not fs._client._deferred_close


@pytest.mark.parametrize("direction", ["get", "put"])
@pytest.mark.parametrize(
    "defaults",
    ["empty", "compression_none", "default_nones", "literal_true", "literal_false"],
)
def test_explicit_no_compression_keeps_vector_fast_path(
    dummy_fs, tmp_path, monkeypatch, direction, defaults
):
    fs = dummy_fs
    paths = ["/a", "/b"]
    local = [tmp_path / "a", tmp_path / "b"]
    payloads = [b"aaa", b"bbb"]
    if direction == "get":
        fs.pipe(dict(zip(paths, payloads)))
    else:
        for path, data in zip(local, payloads):
            path.write_bytes(data)
    options = (
        {}
        if defaults == "empty"
        else (
            {"compression": None}
            if defaults == "compression_none"
            else dict.fromkeys(
                [
                    "compression",
                    "block_size",
                    "cache_type",
                    "cache_options",
                    "write_buffering",
                    "size",
                ]
            )
        )
    )
    if defaults.startswith("literal_"):
        options = {"assume_literal": defaults == "literal_true"}
    method = "read_all_many" if direction == "get" else "write_many"
    original = getattr(fs._client, method)
    vectors = []

    def record(*args, **kwargs):
        vectors.append(args[0])
        return original(*args, **kwargs)

    def no_scalar_open(*args, **kwargs):
        pytest.fail("default bulk transfer opened a scalar file")

    monkeypatch.setattr(fs._client, method, record)
    monkeypatch.setattr(fs._client, "open", no_scalar_open)
    if direction == "get":
        fs.get(paths, [str(path) for path in local], **options)
        assert [path.read_bytes() for path in local] == payloads
    else:
        fs.put([str(path) for path in local], paths, **options)
        assert [fs.cat_file(path) for path in paths] == payloads
    assert len(vectors) == 1
    assert len(vectors[0]) == 2


@pytest.mark.parametrize("direction", ["get", "put"])
def test_bulk_transfer_codec_errors_keep_application_provenance(
    dummy_fs, tmp_path, monkeypatch, direction
):
    fs = dummy_fs
    failure = OSError(errno.EIO, "application codec failed")
    failure.index = 0
    failure.status_domain = "application"
    locals_ = [tmp_path / "healthy", tmp_path / "bad"]
    if direction == "get":
        fs.pipe({"/healthy": b"healthy", "/bad": b"new"})
        locals_[1].write_bytes(b"old")
    else:
        locals_[0].write_bytes(b"healthy")
        locals_[1].write_bytes(b"new")
        fs.pipe_file("/bad", b"old")

    def codec(file, mode):
        if file.path.endswith("/bad"):
            raise failure
        return file

    monkeypatch.setitem(compr, "prr_application_codec", codec)
    with pytest.raises(OSError) as raised:
        if direction == "get":
            fs.get(
                ["/healthy", "/bad"],
                [str(path) for path in locals_],
                compression="prr_application_codec",
            )
        else:
            fs.put(
                [str(path) for path in locals_],
                ["/healthy", "/bad"],
                compression="prr_application_codec",
            )
    assert raised.value is failure
    assert failure.index == 0
    assert failure.status_domain == "application"
    if direction == "get":
        assert locals_[1].read_bytes() == b"old"
    else:
        # Match put_file and ordinary wb: opening precedes codec construction.
        assert fs.cat_file("/bad") == b""
    assert not fs._client._fds
    assert not fs._client._deferred_close


@pytest.mark.parametrize("compression", ["gzip", "bz2"])
def test_compressed_bulk_create_preserves_existing_destination(
    dummy_fs, tmp_path, compression
):
    local = tmp_path / "source"
    local.write_bytes(b"replacement")
    dummy_fs.pipe_file("/existing", b"retained")
    with pytest.raises(FileExistsError):
        dummy_fs.put(
            [str(local)], ["/existing"], compression=compression, mode="create"
        )
    assert dummy_fs.cat_file("/existing") == b"retained"
    assert not dummy_fs._client._fds


@pytest.mark.parametrize("direction", ["get", "put"])
def test_bulk_transfers_forward_explicit_file_cache_options(
    dummy_fs, tmp_path, monkeypatch, direction
):
    fs = dummy_fs
    local = tmp_path / "file"
    if direction == "get":
        fs.pipe_file("/file", b"payload")
    else:
        local.write_bytes(b"payload")
    original = fs._open
    options = []

    def record(*args, **kwargs):
        options.append(
            (kwargs.get("cache_type"), kwargs.get("block_size"), kwargs.get("size"))
        )
        return original(*args, **kwargs)

    monkeypatch.setattr(fs, "_open", record)
    if direction == "get":
        fs.get(["/file"], [str(local)], cache_type="none", block_size=2, size=7)
        assert local.read_bytes() == b"payload"
    else:
        fs.put([str(local)], ["/file"], cache_type="none", block_size=2, size=7)
        assert fs.cat_file("/file") == b"payload"
    assert options == [("none", 2, 7)]
    assert not fs._client._fds


def test_bulk_cache_constructor_error_keeps_application_provenance(
    dummy_fs, tmp_path, monkeypatch
):
    from fsspec.caching import BaseCache, caches

    fs = dummy_fs
    fs.pipe({"/healthy": b"healthy", "/bad": b"new"})
    paths = [tmp_path / "healthy", tmp_path / "bad"]
    paths[1].write_bytes(b"old")
    failure = OSError(errno.EIO, "application cache failed")
    failure.index = 0
    failure.status_domain = "application"
    calls = 0

    def cache(*args, **kwargs):
        nonlocal calls
        calls += 1
        if calls == 2:
            raise failure
        return BaseCache(*args, **kwargs)

    monkeypatch.setitem(caches, "prr_application_cache", cache)
    with pytest.raises(OSError) as raised:
        fs.get(
            ["/healthy", "/bad"],
            [str(path) for path in paths],
            cache_type="prr_application_cache",
        )
    assert raised.value is failure
    assert failure.index == 0
    assert failure.status_domain == "application"
    assert paths[0].read_bytes() == b"healthy"
    assert paths[1].read_bytes() == b"old"
    assert not fs._client._fds
    assert not fs._client._deferred_close


@pytest.mark.parametrize("direction", ["get", "put"])
@pytest.mark.parametrize("selection", ["paired", "recursive"])
@pytest.mark.parametrize(
    "control",
    ["on_error_omit", "on_error_raise", "on_error_callback", "refresh", "topdown"],
)
def test_traversal_controls_keep_vector_transfer_path(
    dummy_fs, tmp_path, monkeypatch, direction, selection, control
):
    from fsspec.implementations.local import LocalFileSystem

    fs = dummy_fs
    source = tmp_path / "source"
    target = tmp_path / "target"
    source.mkdir()
    payloads = [b"aaa", b"bbb"]
    names = ["a", "b"]
    for name, data in zip(names, payloads):
        (source / name).write_bytes(data)
    fs.mkdir("/source")
    if direction == "put" and selection == "paired":
        fs.mkdir("/target")
    fs.pipe({f"/source/{name}": data for name, data in zip(names, payloads)})
    if control.startswith("on_error_"):
        value = control.removeprefix("on_error_")
        if value == "callback":

            def value(error):
                pytest.fail(f"unexpected traversal failure: {error}")

        options = {"on_error": value}
    else:
        options = {control: control == "refresh"}
    walks = []
    original_walk = fs.walk if direction == "get" else LocalFileSystem.walk

    if direction == "get":

        def walk(*args, **kwargs):
            walks.append(kwargs.copy())
            return original_walk(*args, **kwargs)

        monkeypatch.setattr(fs, "walk", walk)
    else:

        def walk(local_fs, *args, **kwargs):
            walks.append(kwargs.copy())
            return original_walk(local_fs, *args, **kwargs)

        monkeypatch.setattr(LocalFileSystem, "walk", walk)
    method = "read_all_many" if direction == "get" else "write_many"
    original = getattr(fs._client, method)
    vectors = []

    def record(*args, **kwargs):
        vectors.append(args[0])
        return original(*args, **kwargs)

    def no_scalar_open(*args, **kwargs):
        pytest.fail("traversal control disabled vector transfer")

    monkeypatch.setattr(fs._client, method, record)
    monkeypatch.setattr(fs._client, "open", no_scalar_open)
    if direction == "get":
        remote = (
            "/source" if selection == "recursive" else [f"/source/{n}" for n in names]
        )
        local = (
            str(target)
            if selection == "recursive"
            else [str(target / n) for n in names]
        )
        fs.get(remote, local, recursive=selection == "recursive", **options)
        assert [(target / n).read_bytes() for n in names] == payloads
    else:
        local = (
            str(source)
            if selection == "recursive"
            else [str(source / n) for n in names]
        )
        remote = (
            "/target" if selection == "recursive" else [f"/target/{n}" for n in names]
        )
        fs.put(local, remote, recursive=selection == "recursive", **options)
        assert [fs.cat_file(f"/target/{n}") for n in names] == payloads
    if selection == "recursive":
        assert walks
        assert any(all(call.get(k) == v for k, v in options.items()) for call in walks)
    else:
        assert not walks
    assert len(vectors) == 1
    assert len(vectors[0]) == 2


@pytest.mark.parametrize("value", [3, [1, 2, 3], "text"])
@pytest.mark.parametrize("bulk", [False, True])
@pytest.mark.parametrize("mode", ["overwrite", "create"])
@pytest.mark.parametrize("transactional", [False, True])
def test_pipe_rejects_nonbuffer_payloads_before_any_mutation(
    dummy_fs, value, bulk, mode, transactional
):
    from contextlib import nullcontext

    paths = ["/invalid-payload", "/healthy-payload"]
    if mode == "overwrite":
        dummy_fs.pipe({path: b"original" for path in paths})
    context = dummy_fs.transaction if transactional else nullcontext()
    with context as transaction:
        with pytest.raises(TypeError):
            if bulk:
                dummy_fs.pipe({paths[1]: b"replacement", paths[0]: value}, mode=mode)
            else:
                dummy_fs.pipe_file(paths[0], value, mode=mode)
        if transactional:
            assert not transaction.files
    for path in paths:
        if mode == "overwrite":
            assert dummy_fs.cat_file(path) == b"original"
        else:
            assert not dummy_fs.exists(path)
    assert not dummy_fs._client._fds


@pytest.mark.parametrize("factory", [bytes, bytearray, memoryview])
def test_pipe_preserves_supported_buffer_payloads(dummy_fs, factory):
    dummy_fs.pipe({"/buffer": factory(b"payload")})
    assert dummy_fs.cat_file("/buffer") == b"payload"


def test_bulk_create_directory_reports_public_index_and_progress(dummy_fs, tmp_path):
    from fsspec.callbacks import Callback

    fs = dummy_fs
    local = tmp_path / "source"
    local.mkdir()
    child = local / "child"
    child.mkdir()
    fs.mkdir("/exists")
    callback = Callback()
    with pytest.raises(FileExistsError) as caught:
        fs.put(
            [child, local, local],
            ["/new/child", "/new", "/exists"],
            mode="create",
            callback=callback,
        )
    assert caught.value.index == 2
    assert caught.value.filename == "/exists"
    assert callback.value == 1
    assert fs.isdir("/new")
    assert not fs.exists("/new/child")


def test_bulk_create_files_report_confirmed_sibling_before_collision(
    dummy_fs, tmp_path
):
    from fsspec.callbacks import Callback

    fs = dummy_fs
    directory = tmp_path / "directory"
    directory.mkdir()
    local = tmp_path / "payload"
    local.write_bytes(b"payload")
    fs.pipe_file("/existing", b"original")
    children = {}

    class Progress(Callback):
        def branch(self, path1, path2, kwargs):
            children[path2] = kwargs["callback"] = Callback()

    callback = Progress()
    with pytest.raises(FileExistsError) as caught:
        fs.put(
            [directory, local, local, local],
            ["/directory", "/new", "/existing", "/unattempted"],
            mode="create",
            callback=callback,
        )

    assert caught.value.index == 2
    assert caught.value.filename == "/existing"
    assert callback.size == 4
    assert callback.value == 2
    assert children["/new"].value == len(b"payload")
    assert children["/existing"].value == 0
    assert "/unattempted" not in children
    assert fs.cat_file("/new") == b"payload"
    assert fs.cat_file("/existing") == b"original"
    assert not fs.exists("/unattempted")
    assert not fs._client._fds


@pytest.mark.parametrize("operation", ["put_file", "exclusive_pipe"])
def test_upload_reports_confirmed_native_error_prefix(
    dummy_fs, tmp_path, monkeypatch, operation
):
    from fsspec.callbacks import Callback

    fs = dummy_fs
    payload = b"payload"
    path = "/upload-prefix"
    local = tmp_path / "source"
    local.write_bytes(payload)
    callback = Callback()
    failure = OSError(errno.ENOSPC, "disk filled during write")
    failure.bytes_written = 2
    failure.failure_state = "failed"
    pwrite = fs._client.pwrite
    offsets = []

    def write_prefix(fd, data, offset):
        offsets.append(offset)
        assert pwrite(fd, data[:2], offset) == 2
        if len(offsets) == 1:
            return 2
        raise failure

    monkeypatch.setattr(fs._client, "pwrite", write_prefix)
    with pytest.raises(OSError) as caught:
        if operation == "put_file":
            fs.put_file(local, path, callback=callback)
        else:
            fs.pipe_file(path, payload, mode="create", callback=callback)

    assert caught.value is failure
    assert caught.value.bytes_written == 2
    assert callback.size == len(payload)
    assert callback.value == 4
    assert offsets == [0, 2]
    assert fs.cat_file(path) == payload[:4]
    assert not fs._client._fds


def test_recursive_create_refuses_existing_derived_directory(dummy_fs, tmp_path):
    fs = dummy_fs
    local = tmp_path / "local"
    local.mkdir()
    (local / "file").write_bytes(b"data")
    fs.mkdir("/destination/local")
    with pytest.raises(FileExistsError):
        fs.put(str(local), "/destination", recursive=True, mode="create")
    assert not fs.exists("/destination/local/file")
    fs.put(str(local), "/fresh", recursive=True, mode="create")
    assert fs.cat_file("/fresh/file") == b"data"


def test_create_upload_can_target_existing_contents_container(dummy_fs, tmp_path):
    fs = dummy_fs
    local = tmp_path / "local"
    local.mkdir()
    (local / "new").write_bytes(b"new")
    fs.mkdir("/container")
    fs.put(f"{local}/", "/container", recursive=True, mode="create")
    assert fs.cat_file("/container/new") == b"new"
    with pytest.raises(FileExistsError):
        fs.put(f"{local}/", "/container", recursive=True, mode="create")
    with pytest.raises(FileExistsError) as caught:
        fs.put([local, local], ["/child", "/"], mode="create")
    assert caught.value.index == 1
    assert not fs.exists("/child")


@pytest.mark.parametrize(
    "compression,encode",
    [
        ("gzip", gzip.compress),
        ("bz2", bz2.compress),
        ("xz", lzma.compress),
    ],
)
@pytest.mark.parametrize(
    "kind",
    [
        "raw",
        "buffered",
        "eager",
        "grouped",
        "grouped_eager",
        "persistent",
        "persistent_grouped",
        "persistent_partial_grouped",
    ],
)
@pytest.mark.parametrize("payload", [b"", b"abc"])
def test_compressed_input_reads_with_small_decoded_budget(
    dummy_fs, tmp_path, compression, encode, kind, payload
):
    fs = dummy_fs
    path = "/encoded"
    encoded = encode(payload)
    fs.pipe_file(path, encoded)
    if kind.startswith("persistent"):
        fs = fsspec.filesystem(
            "blockcache",
            fs=dummy_fs,
            cache_storage=str(tmp_path / "cache"),
            skip_instance_cache=True,
        )
        with fs.open(path, "rb", block_size=4) as file:
            if kind == "persistent_partial_grouped":
                assert file.read(1) == encoded[:1]
            else:
                assert file.read() == encoded

    dummy_fs.read_all_max_total_bytes = int(bool(payload))

    def verify(file):
        if payload:
            assert file.read(1) == b"a"
            with pytest.raises(OSError) as caught:
                file.read()
            assert caught.value.errno == errno.EFBIG
            assert file.tell() == 1
            assert file.read(1) == b"b"
        else:
            assert file.read() == b""

    if "grouped" in kind:
        entry = OpenFile(fs, path, mode="rb", compression=compression)
        if kind == "grouped_eager":
            with fs.open_many([entry], cache_type="all", sizes=[len(encoded)])[
                0
            ] as file:
                verify(file)
        else:
            with OpenFiles([entry], mode="rb", fs=fs) as files:
                verify(files[0])
    elif kind == "persistent":
        with fs.open(path, "rb", compression=compression) as file:
            verify(file)
    else:
        cache_type = "none" if kind == "raw" else "readahead"
        with fs.open(
            path, "rb", compression=compression, cache_type=cache_type
        ) as file:
            verify(file)
    assert not dummy_fs._client._fds


@pytest.mark.parametrize(
    "route",
    ["put_file", "put", "get_file", "get", "get_local_streamed", "get_local_buffered"],
)
def test_path_transfers_reject_fifos_without_waiting_for_a_peer(tmp_path, route):
    script = textwrap.dedent("""
        import errno
        import fsspec
        import nfs4fs
        import os
        import sys
        from pathlib import Path

        root = Path(sys.argv[1])
        route = sys.argv[2]
        local = root / "local"
        remote = root / "remote"
        remote.mkdir()
        with fsspec.filesystem(
            "nfs4", backend="dummy", dummy_root=str(remote),
            skip_instance_cache=True,
        ) as fs:
            path = "/data"
            if route.startswith("put"):
                os.mkfifo(local)
            elif route.startswith("get_local"):
                (remote / "data").write_bytes(b"regular")
                os.mkfifo(local)
            else:
                os.mkfifo(remote / "data")
            try:
                if route == "put_file":
                    fs.put_file(local, path)
                elif route == "put":
                    fs.put([local], [path])
                elif route in ("get_file", "get_local_streamed"):
                    fs.get_file(path, local)
                else:
                    fs.get([path], [local])
            except OSError as exc:
                assert exc.errno == errno.EINVAL, exc
                if route in ("put", "get", "get_local_buffered"):
                    assert exc.index == 0
            else:
                raise AssertionError("transfer accepted a FIFO")
            assert not fs._client._fds
            if route.startswith("put"):
                assert not (remote / "data").exists()
            elif not route.startswith("get_local"):
                assert not local.exists()
        """)
    result = subprocess.run(
        [sys.executable, "-c", script, str(tmp_path), route],
        capture_output=True,
        text=True,
        timeout=5,
    )
    assert result.returncode == 0, result.stdout + result.stderr


@pytest.mark.parametrize("streamed", [False, True])
def test_download_to_existing_directory_reports_eisdir(dummy_fs, tmp_path, streamed):
    dummy_fs.pipe_file("/data", b"payload")
    directory = tmp_path / "directory"
    directory.mkdir()
    with pytest.raises(IsADirectoryError) as caught:
        if streamed:
            dummy_fs.get_file("/data", directory)
        else:
            dummy_fs.get(["/data"], [directory])
    assert caught.value.filename == directory
    assert not dummy_fs._client._fds


@pytest.mark.parametrize("compression", [None, "gzip"])
@pytest.mark.parametrize("kind", ["raw", "buffered"])
def test_text_decoder_reads_small_chunks_with_low_byte_budget(
    dummy_fs, compression, kind
):
    data = "😺é\nnext".encode()
    dummy_fs.pipe_file("/text", gzip.compress(data) if compression else data)
    dummy_fs.read_all_max_total_bytes = 1
    with dummy_fs.open(
        "/text",
        "rt",
        encoding="utf-8",
        compression=compression,
        cache_type="none" if kind == "raw" else "readahead",
    ) as file:
        assert file.read(1) == "😺"
        cookie = file.tell()
        assert file.readline() == "é\n"
        assert file.seek(cookie) == cookie
        assert file.read(1) == "é"
        with pytest.raises(OSError) as caught:
            file.buffer.read()
        assert caught.value.errno == errno.EFBIG
        assert file.read(1) == "\n"


@pytest.mark.parametrize("limit", [16 << 20, sys.maxsize])
@pytest.mark.parametrize("method", ["read", "read1", "readline", "readlines"])
def test_short_codec_read_does_not_allocate_the_configured_limit(
    dummy_fs, limit, method
):
    data = b"x\ny\n"
    dummy_fs.pipe_file("/compressed", gzip.compress(data))
    dummy_fs.read_all_max_total_bytes = limit
    with dummy_fs.open("/compressed", "rb", compression="gzip") as file:
        tracemalloc.start()
        try:
            got = getattr(file, method)()
            _, peak = tracemalloc.get_traced_memory()
        finally:
            tracemalloc.stop()
    assert got == {"readline": b"x\n", "readlines": [b"x\n", b"y\n"]}.get(method, data)
    assert peak < 1 << 20


def test_codec_readinto_fills_buffer_across_short_raw_reads(dummy_fs, monkeypatch):
    class ShortReads(io.RawIOBase):
        def __init__(self, source):
            self.source = source

        def readable(self):
            return True

        def readinto(self, buffer):
            return self.source.readinto(memoryview(buffer)[:2])

    monkeypatch.setitem(
        compr, "prr_short_reads", lambda file, mode: io.BufferedReader(ShortReads(file))
    )
    dummy_fs.pipe_file("/compressed", b"abcdefghij")
    with dummy_fs.open("/compressed", "rb", compression="prr_short_reads") as file:
        output = bytearray(b"!" * 6)
        assert file.readinto1(output) == 2
        assert output == b"ab!!!!"
        assert file.readinto(output) == 6
        assert output == b"cdefgh"
        assert file.readinto(output) == 2
        assert output == b"ijefgh"
        assert file.readinto(output) == 0


@pytest.mark.parametrize("method", ["readinto", "readinto1"])
def test_codec_readinto_respects_byte_budget(dummy_fs, method):
    dummy_fs.pipe_file("/compressed", gzip.compress(b"a" * 4096))
    dummy_fs.read_all_max_total_bytes = 32
    with dummy_fs.open("/compressed", "rb", compression="gzip") as file:
        output = bytearray(b"x" * 128)
        # One byte beyond the budget distinguishes an oversized decoded
        # result from a short final read.
        with pytest.raises(OSError) as caught:
            getattr(file, method)(output)
        assert caught.value.errno == errno.EFBIG
        assert file.tell() == 0
        assert output == bytearray(b"x" * 128)
        assert getattr(file, method)(memoryview(output)[:32]) == 32
        assert output == bytearray(b"a" * 32 + b"x" * 96)


@pytest.mark.parametrize(
    ("route", "scenario"),
    [
        ("put_file", "existing"),
        ("put", "replacement"),
        ("pipe", "existing"),
        ("pipe_file", "replacement"),
        ("put_file", "reader"),
        ("put_file", "legacy"),
        ("put_file", "exclusive"),
    ],
)
def test_streamed_upload_rejects_special_destinations(tmp_path, route, scenario):
    script = textwrap.dedent("""
        import errno
        import fsspec
        import nfs4fs
        import os
        import sys
        from pathlib import Path

        root = Path(sys.argv[1])
        route, scenario = sys.argv[2:]
        local = root / "source"
        local.write_bytes(b"payload")
        remote = root / "remote"
        remote.mkdir()
        destination = remote / "destination"
        retained = remote / "retained"
        if scenario == "replacement":
            destination.write_bytes(b"original")
        else:
            os.mkfifo(destination)
        reader = None
        if scenario == "reader":
            reader = os.open(destination, os.O_RDONLY | os.O_NONBLOCK)
        try:
            with fsspec.filesystem(
                "nfs4", backend="dummy", dummy_root=str(remote),
                skip_instance_cache=True, max_batch_bytes=2,
            ) as fs:
                if scenario == "legacy":
                    fs._nonblocking_upload = False
                elif scenario != "exclusive":
                    assert fs._nonblocking_upload
                if scenario == "replacement":
                    open_destination = fs._client.open

                    def replace(path, mode, **kwargs):
                        assert mode == "wb" and kwargs["_nonblocking"]
                        destination.rename(retained)
                        os.mkfifo(destination)
                        return open_destination(path, mode, **kwargs)

                    fs._client.open = replace
                try:
                    if route == "put_file":
                        mode = "create" if scenario == "exclusive" else "overwrite"
                        fs.put_file(local, "/destination", mode=mode)
                    elif route == "put":
                        fs.put([local], ["/destination"])
                    elif route == "pipe":
                        fs.pipe({"/destination": b"payload"})
                    else:
                        fs.pipe_file("/destination", b"payload")
                except OSError as exc:
                    expected = errno.EEXIST if scenario == "exclusive" else errno.EINVAL
                    assert exc.errno == expected, exc
                    if route in ("put", "pipe"):
                        assert exc.index == 0
                else:
                    raise AssertionError("upload accepted a FIFO")
                assert destination.is_fifo()
                assert not fs._client._fds
        finally:
            if reader is not None:
                assert not os.read(reader, 32)
                os.close(reader)
        if scenario == "replacement":
            assert retained.read_bytes() == b"original"
        """)
    result = subprocess.run(
        [sys.executable, "-c", script, str(tmp_path), route, scenario],
        capture_output=True,
        text=True,
        timeout=5,
    )
    assert result.returncode == 0, result.stdout + result.stderr


def test_streamed_upload_keeps_destination_if_descriptor_validation_fails(
    dummy_fs, tmp_path, monkeypatch
):
    fs = dummy_fs
    local = tmp_path / "source"
    local.write_bytes(b"new")
    fs.pipe_file("/destination", b"retained")
    assert fs._nonblocking_upload
    failure = OSError(errno.EIO, "validation failed")

    def fail_stat(fd):
        raise failure

    with monkeypatch.context() as patch:
        patch.setattr(fs._client, "fstat", fail_stat)
        with pytest.raises(OSError) as caught:
            fs.put_file(local, "/destination")
    assert caught.value is failure
    assert fs.cat_file("/destination") == b"retained"
    assert not fs._client._fds

    # Opening a regular write-only file still requires only write access.
    destination = tmp_path / "root" / "destination"
    destination.chmod(0o200)
    fs.put_file(local, "/destination")
    destination.chmod(0o600)
    assert fs.cat_file("/destination") == b"new"


@pytest.mark.parametrize("route", ["get_file", "get", "put_file", "put"])
@pytest.mark.parametrize("hardlink", [False, True])
def test_streamed_transfer_rejects_the_same_inode(dummy_fs, tmp_path, route, hardlink):
    fs = dummy_fs
    # Force the vector routes to stream the aliased input after a small sibling.
    fs.max_batch_bytes = 2
    original = b"original data"
    remote = tmp_path / "root" / "data"
    fs.pipe_file("/data", original)
    output = tmp_path / "other"
    if hardlink:
        local = tmp_path / "hardlink"
        os.link(remote, local)
    else:
        local = remote

    with pytest.raises(shutil.SameFileError) as caught:
        if route == "get_file":
            fs.get_file("/data", local)
        elif route == "get":
            fs.pipe_file("/before", b"x")
            fs.get(["/before", "/data"], [output, local])
        elif route == "put_file":
            fs.put_file(local, "/data")
        else:
            output.write_bytes(b"x")
            fs.put([output, local], ["/before", "/data"])

    if route in ("get", "put"):
        assert caught.value.index == 1
    if route == "get":
        assert output.read_bytes() == b"x"
    elif route == "put":
        assert fs.cat_file("/before") == b"x"
    assert remote.read_bytes() == local.read_bytes() == original
    assert not fs._client._fds


def test_eager_dummy_put_skips_same_file_and_keeps_siblings_in_one_vector(
    dummy_fs, tmp_path, monkeypatch
):
    from fsspec.callbacks import Callback

    fs = dummy_fs
    fs.pipe_file("/data", b"original")
    remote = tmp_path / "root" / "data"
    alias = tmp_path / "hardlink"
    os.link(remote, alias)
    local = tmp_path / "source"
    local.write_bytes(b"sibling")
    native_write = fs._client.write_many
    batches = []

    def record_write(paths, values, **kwargs):
        batches.append(list(paths))
        return native_write(paths, values, **kwargs)

    monkeypatch.setattr(fs._client, "write_many", record_write)
    callback = Callback()
    with pytest.raises(shutil.SameFileError) as caught:
        fs.put([local, alias, local], ["/before", "/data", "/after"], callback=callback)

    assert caught.value.index == 1
    assert caught.value.filename == "/data"
    assert callback.size == 3 and callback.value == 2
    assert batches == [["/before", "/after"]]
    assert remote.read_bytes() == alias.read_bytes() == b"original"
    assert fs.cat(["/before", "/after"]) == {
        "/before": b"sibling",
        "/after": b"sibling",
    }
    assert not fs._client._fds


def test_eager_dummy_put_rejects_short_destination_metadata(
    dummy_fs, tmp_path, monkeypatch
):
    fs = dummy_fs
    fs.pipe_file("/target", b"original")
    local = tmp_path / "source"
    local.write_bytes(b"new")
    monkeypatch.setattr(fs._client, "stat_many", lambda paths: ([], {}))

    with pytest.raises(
        OSError, match="invalid upload destination metadata count"
    ) as caught:
        fs.put([local], ["/target"])

    assert caught.value.errno == errno.EIO
    assert (tmp_path / "root" / "target").read_bytes() == b"original"


@pytest.mark.parametrize("direction", ["get", "put"])
def test_streamed_transfer_checks_destination_identity_at_open(
    dummy_fs, tmp_path, monkeypatch, direction
):
    fs = dummy_fs
    root = tmp_path / "root"
    source = root / "source"
    destination = root / "destination"
    retained = root / "retained"
    source.write_bytes(b"source bytes")
    destination.write_bytes(b"destination bytes")

    def replace_destination():
        destination.rename(retained)
        os.link(source, destination)

    if direction == "get":
        open_file = os.open

        def retarget(path, flags, *args, **kwargs):
            if os.fspath(path) == str(destination) and flags & os.O_WRONLY:
                replace_destination()
            return open_file(path, flags, *args, **kwargs)

        monkeypatch.setattr(os, "open", retarget)
        with pytest.raises(shutil.SameFileError):
            fs.get_file("/source", destination)
    else:
        assert fs._nonblocking_upload
        open_file = fs._client.open

        def retarget(path, mode, **kwargs):
            if path == "/destination" and mode == "wb":
                replace_destination()
            return open_file(path, mode, **kwargs)

        monkeypatch.setattr(fs._client, "open", retarget)
        with pytest.raises(shutil.SameFileError):
            fs.put_file(source, "/destination")

    assert source.read_bytes() == destination.read_bytes() == b"source bytes"
    assert retained.read_bytes() == b"destination bytes"
    assert not fs._client._fds


@pytest.mark.parametrize("grouped", [False, True])
def test_streamed_download_keeps_local_file_if_source_becomes_fifo(tmp_path, grouped):
    script = textwrap.dedent("""
        import errno
        import fsspec
        import nfs4fs
        import os
        import sys
        from pathlib import Path

        root = Path(sys.argv[1])
        remote = root / "remote"
        remote.mkdir()
        local = root / "output"
        local.write_bytes(b"retained")
        original_path = remote / "data"
        original_path.write_bytes(b"input")
        with fsspec.filesystem(
            "nfs4", backend="dummy", dummy_root=str(remote),
            skip_instance_cache=True,
        ) as fs:
            assert fs._nonblocking_download
            original_open = fs._client.open
            def replace(path, mode, **kwargs):
                original_path.unlink()
                os.mkfifo(original_path)
                return original_open(path, mode, **kwargs)
            fs._client.open = replace
            try:
                if sys.argv[2] == "True":
                    fs.get(["/data"], [local], cache_type="none")
                else:
                    fs.get_file("/data", local)
            except OSError as exc:
                assert exc.errno == errno.EINVAL, exc
            else:
                raise AssertionError("transferred a FIFO")
            assert local.read_bytes() == b"retained"
            assert not fs._client._fds
        """)
    result = subprocess.run(
        [sys.executable, "-c", script, str(tmp_path), str(grouped)],
        capture_output=True,
        text=True,
        timeout=5,
    )
    assert result.returncode == 0, result.stdout + result.stderr


@pytest.mark.parametrize("grouped", [False, True])
def test_download_reports_confirmed_bytes_when_local_write_limit_is_hit(
    tmp_path, grouped
):
    script = textwrap.dedent("""
        import errno
        import fsspec
        import nfs4fs
        import resource
        import signal
        import sys
        from fsspec.callbacks import Callback
        from pathlib import Path

        root = Path(sys.argv[1])
        local = root / "out"
        child = Callback()

        class Parent(Callback):
            def branch(self, source, dest, kwargs):
                kwargs["callback"] = child

        with fsspec.filesystem(
            "nfs4", backend="dummy", dummy_root=str(root / "remote"),
            skip_instance_cache=True,
        ) as fs:
            fs.pipe_file("/data", b"abcde")
            signal.signal(signal.SIGXFSZ, signal.SIG_IGN)
            _, hard = resource.getrlimit(resource.RLIMIT_FSIZE)
            resource.setrlimit(resource.RLIMIT_FSIZE, (3, hard))
            try:
                if sys.argv[2] == "True":
                    fs.get(["/data"], [local], callback=Parent())
                else:
                    fs.get_file("/data", local, callback=child)
            except OSError as exc:
                assert exc.errno == errno.EFBIG, exc
            else:
                raise AssertionError("accepted an over-limit write")
            assert local.read_bytes() == b"abc"
            assert child.value == 3, child.value
            assert not fs._client._fds
        """)
    result = subprocess.run(
        [sys.executable, "-c", script, str(tmp_path), str(grouped)],
        capture_output=True,
        text=True,
        timeout=5,
    )
    assert result.returncode == 0, result.stdout + result.stderr


def test_reopened_download_rejects_replacement_fifo_as_stale(
    dummy_fs, tmp_path, monkeypatch
):
    import os

    from fsspec.callbacks import Callback

    fs = dummy_fs
    fs.pipe_file("/data", b"payload")
    fs.transfer_chunk_size = 2
    original_open = fs._client.open

    def checked_open(path, mode, **kwargs):
        assert kwargs.get("_nonblocking")
        return original_open(path, mode, **kwargs)

    class ReplaceAfterFirstWrite(Callback):
        def relative_update(self, increment=1):
            super().relative_update(increment)
            if self.value == 2:
                fs.mv("/data", "/old")
                os.mkfifo(tmp_path / "root" / "data")
                fs._client.reconnect()

    monkeypatch.setattr(fs._client, "open", checked_open)
    output = tmp_path / "output"
    with pytest.raises(OSError) as caught:
        fs.get_file("/data", output, callback=ReplaceAfterFirstWrite())
    assert caught.value.errno == errno.ESTALE
    assert output.read_bytes() == b"pa"
    assert not fs._client._fds


def test_plain_persistent_openfiles_preserve_text_wrapping(dummy_fs, tmp_path):
    fs = fsspec.filesystem(
        "blockcache",
        fs=dummy_fs,
        cache_storage=str(tmp_path / "cache"),
        skip_instance_cache=True,
    )
    dummy_fs.pipe_file("/text", "é\n".encode())
    for mode in ("r", "rt"):
        entry = OpenFile(fs, "/text", mode=mode, encoding="utf-8")
        with OpenFiles([entry], mode=mode, fs=fs) as files:
            assert files[0].read() == "é\n"
        assert files[0].closed


@pytest.mark.parametrize(
    "mode,compression", [("rb", "gzip"), ("rt", None), ("rt", "gzip")]
)
def test_wrapped_close_retries_only_backing_cache_cleanup(
    dummy_fs, monkeypatch, mode, compression
):
    from fsspec.caching import ReadAheadCache, caches

    attempts = []

    class RetryCache(ReadAheadCache):
        def close(self):
            attempts.append(None)
            if len(attempts) == 1:
                raise OSError(errno.EIO, "injected cache close")

    monkeypatch.setitem(caches, "vfsi-test-retry", RetryCache)
    data = b"line\n"
    dummy_fs.pipe_file("/data", gzip.compress(data) if compression else data)
    file = dummy_fs.open(
        "/data", mode, compression=compression, cache_type="vfsi-test-retry"
    )
    assert file.read() == ("line\n" if mode == "rt" else data)
    with pytest.raises(OSError, match="injected cache close"):
        file.close()
    assert file.closed
    assert not dummy_fs._client._fds
    file.close()
    file.close()
    assert len(attempts) == 2


@pytest.mark.parametrize("grouped", [False, True])
def test_download_preserves_callback_cancellation_on_local_close_failure(
    dummy_fs, tmp_path, monkeypatch, grouped
):
    import builtins

    from fsspec.callbacks import Callback

    dummy_fs.pipe_file("/data", b"payload")
    target = tmp_path / "received"
    cancellation = KeyboardInterrupt("callback cancelled")
    cleanup = OSError(errno.EIO, "local sink close failed")
    local_open = builtins.open

    class Sink:
        def __init__(self, file):
            self.file = file

        def write(self, value):
            return self.file.write(value)

        def close(self):
            self.file.close()
            raise cleanup

    class Cancel(Callback):
        def branch(self, source, dest, kwargs):
            kwargs["callback"] = self

        def relative_update(self, increment=1):
            raise cancellation

    def fail_close(path, mode, **kwargs):
        file = local_open(path, mode, **kwargs)
        return Sink(file) if path == target and mode == "wb" else file

    with monkeypatch.context() as patch:
        patch.setattr(builtins, "open", fail_close)
        with pytest.raises(KeyboardInterrupt, match="callback cancelled") as caught:
            if grouped:
                dummy_fs.get(["/data"], [target], callback=Cancel())
            else:
                dummy_fs.get_file("/data", target, callback=Cancel())
    assert caught.value is cancellation
    assert caught.value.__cause__ is cleanup
    assert target.read_bytes() == b"payload"
    assert not dummy_fs._client._fds


@pytest.mark.parametrize("mode", ["rb", "rt"])
def test_wrapper_releases_mmap_after_deferred_native_close(dummy_fs, monkeypatch, mode):
    data = b"line\n"
    dummy_fs.pipe_file("/data", gzip.compress(data))
    file = dummy_fs.open("/data", mode, compression="gzip", cache_type="mmap")
    codec = file.buffer if mode == "rt" else file
    mapping = codec._owner.cache.cache
    failure = OSError(errno.EIO, "injected native close")

    def fail_close(fd):
        raise failure

    with monkeypatch.context() as patch:
        patch.setattr(dummy_fs._client, "close", fail_close)
        with pytest.raises(OSError, match="injected native close") as caught:
            file.close()
        assert caught.value is failure
        file.close()
        assert not mapping.closed
    dummy_fs.info("/data")
    assert not dummy_fs._client._fds
    file.close()
    assert mapping.closed


@pytest.mark.parametrize("grouped", [False, True])
def test_alternate_binary_mode_uses_normalized_codec_operation(dummy_fs, grouped):
    fs = dummy_fs
    fs.pipe_file("/data", b"original")

    def open_compressed(mode):
        if grouped:
            return fs.open_many([OpenFile(fs, "/data", mode, compression="gzip")])[0]
        return fs.open("/data", mode, compression="gzip")

    with open_compressed("bw") as file:
        assert file.write(b"replacement") == 11
    with open_compressed("br") as file:
        assert file.read() == b"replacement"
    assert gzip.decompress(fs.cat_file("/data")) == b"replacement"


def test_transactional_mixed_open_many_preserves_codec_budget(dummy_fs):
    fs = dummy_fs
    fs.pipe_file("/compressed", gzip.compress(b"x" * 100_000))
    fs.read_all_max_total_bytes = 300
    with fs.transaction:
        reader, writer = fs.open_many(
            [
                OpenFile(fs, "/compressed", "rb", compression="gzip"),
                OpenFile(fs, "/new", "bw", compression="gzip"),
            ]
        )
        with reader, writer:
            with pytest.raises(OSError) as caught:
                reader.read()
            assert caught.value.errno == errno.EFBIG
            assert writer.write(b"new") == 3
    assert gzip.decompress(fs.cat_file("/new")) == b"new"
    assert not fs._client._fds


def test_batched_overwrite_reports_confirmed_write_before_sibling_error(
    dummy_fs, tmp_path
):
    from fsspec.callbacks import Callback

    fs = dummy_fs
    fs.mkdir("/directory")
    local = tmp_path / "local"
    local.write_bytes(b"payload")
    callback = Callback()

    with pytest.raises(IsADirectoryError) as caught:
        fs.put(
            [local, local],
            ["/completed", "/directory"],
            mode="overwrite",
            callback=callback,
        )

    assert caught.value.index == 1
    assert callback.size == 2
    assert callback.value == 1
    assert fs.cat_file("/completed") == b"payload"
    assert fs.isdir("/directory")


@pytest.mark.parametrize("bulk", [False, True])
def test_batched_named_write_reports_error_prefix_without_completing_file(
    dummy_fs, tmp_path, monkeypatch, bulk
):
    from fsspec.callbacks import Callback

    class Progress(Callback):
        def branch(self, source, destination, kwargs):
            self.child = kwargs["callback"] = Callback()

    fs = dummy_fs
    data = b"payload"
    local = tmp_path / "local"
    local.write_bytes(data)
    callback = Progress()
    actual = fs._client.write_many
    failure = OSError(errno.ENOSPC, "disk filled during write")
    failure.index = 0
    failure.bytes_written = 2
    failure.failure_state = "failed"
    attempts = []

    def short_write(paths, payloads, *, truncate):
        attempts.append(paths)
        assert actual(paths, [payloads[0][:2]], truncate=truncate) == [2]
        raise failure

    monkeypatch.setattr(fs._client, "write_many", short_write)
    with pytest.raises(OSError) as caught:
        if bulk:
            fs.put([local], ["/partial"], callback=callback)
        else:
            fs.pipe_file("/partial", data, callback=callback)

    assert caught.value is failure
    assert attempts == [["/partial"]]
    assert fs.cat_file("/partial") == b"pa"
    if bulk:
        assert callback.size == 1
        assert callback.value == 0
        assert callback.child.size == len(data)
        assert callback.child.value == 2
    else:
        assert callback.size == len(data)
        assert callback.value == 2


@pytest.mark.parametrize("operation", ["get_file", "get", "put_file"])
@pytest.mark.parametrize("hardlink", [False, True])
def test_streamed_transfer_rejects_same_inode(dummy_fs, tmp_path, operation, hardlink):
    import os
    import shutil

    dummy_fs.read_all_max_total_bytes = 3
    dummy_fs.max_batch_bytes = 8
    payload = b"long input that must stay"
    dummy_fs.pipe_file("/target", payload)
    original = tmp_path / "root" / "target"
    local = tmp_path / "alias" if hardlink else original
    if hardlink:
        os.link(original, local)
    with pytest.raises(shutil.SameFileError):
        if operation == "put_file":
            dummy_fs.put_file(str(local), "/target")
        elif operation == "get":
            dummy_fs.get(["/target"], [str(local)])
        else:
            dummy_fs.get_file("/target", str(local))
    assert local.read_bytes() == original.read_bytes() == payload
    assert not dummy_fs._client._fds


def test_dummy_download_preserves_character_device_output(dummy_fs):
    import os

    dummy_fs.pipe_file("/input", b"data")
    dummy_fs.get_file("/input", os.devnull)
    assert dummy_fs.cat_file("/input") == b"data"


@pytest.mark.parametrize("bulk", [False, True])
def test_dummy_upload_checks_the_opened_destination(
    dummy_fs, tmp_path, monkeypatch, bulk
):
    import os
    import shutil

    assert dummy_fs._nonblocking_upload
    dummy_fs.max_batch_bytes = 8
    source = tmp_path / "source"
    payload = b"the input contents must survive"
    source.write_bytes(payload)
    dummy_fs.pipe_file("/target", b"original destination")
    target = tmp_path / "root" / "target"
    native_open = dummy_fs._client.open

    def replace_at_open(path, mode, **kwargs):
        if kwargs.get("_nonblocking") and mode == "wb":
            target.unlink()
            os.link(source, target)
        return native_open(path, mode, **kwargs)

    monkeypatch.setattr(dummy_fs._client, "open", replace_at_open)
    with pytest.raises(shutil.SameFileError):
        if bulk:
            dummy_fs.put([str(source)], ["/target"])
        else:
            dummy_fs.put_file(str(source), "/target")
    assert source.read_bytes() == target.read_bytes() == payload
    assert not dummy_fs._client._fds


@pytest.mark.parametrize("method", ["read", "readline", "readlines"])
def test_codec_suffix_failure_rewinds_undelivered_data(dummy_fs, monkeypatch, method):
    data = (b"first\n" if method == "readlines" else b"") + b"x" * (100 << 10)
    dummy_fs.pipe_file("/data.gz", gzip.compress(data))
    with dummy_fs.open("/data.gz", "rb", compression="gzip") as file:
        codec = file._stream
        operation = "read" if method == "read" else "readline"
        original = getattr(codec, operation)
        failure = OSError(errno.EIO, "injected read error")

        def fail_suffix(size):
            if codec.tell():
                raise failure
            return original(size)

        with monkeypatch.context() as patch:
            patch.setattr(codec, operation, fail_suffix)
            with pytest.raises(OSError) as caught:
                getattr(file, method)()
        assert caught.value is failure
        assert file.tell() == 0
        assert file.read(4) == data[:4]


@pytest.mark.parametrize("method", ["read", "readline", "readlines"])
@pytest.mark.parametrize("length", [100, 200000])
def test_truncated_gzip_restores_original_offset(dummy_fs, method, length):
    dummy_fs.pipe_file("/truncated.gz", gzip.compress(b"x" * length)[:-5])
    with dummy_fs.open("/truncated.gz", "rb", compression="gzip") as file:
        file.seek(7)
        with pytest.raises(EOFError):
            getattr(file, method)()
        assert file.tell() == 7
        assert file.read(3) == b"xxx"


@pytest.mark.parametrize(
    "method", ["read", "readline", "readlines", "peek", "read1", "seek"]
)
@pytest.mark.parametrize("cache_type", ["none", "bytes", "blockcache", "readahead"])
@pytest.mark.parametrize("code", [errno.EIO, errno.EFBIG])
def test_gzip_retry_after_partial_header(
    dummy_fs, monkeypatch, method, cache_type, code
):
    payload = b"hello\n" * 200
    dummy_fs.pipe_file("/data.gz", gzip.compress(payload))
    pread = dummy_fs._client.pread
    failure = OSError(code, "header read failed")
    calls = 0

    def fail_second(*args):
        nonlocal calls
        calls += 1
        if calls == 2:
            raise failure
        return pread(*args)

    with dummy_fs.open(
        "/data.gz", "rb", compression="gzip", block_size=4, cache_type=cache_type
    ) as reader:
        with monkeypatch.context() as patch:
            patch.setattr(dummy_fs._client, "pread", fail_second)
            with pytest.raises(OSError) as caught:
                if method == "seek":
                    reader.seek(5)
                else:
                    getattr(reader, method)()
        assert caught.value is failure
        assert reader.tell() == 0
        assert reader.read() == payload


@pytest.mark.parametrize("method", ["read", "read1", "readline", "readlines", "peek"])
@pytest.mark.parametrize("initial", ["read", "readlines"])
def test_gzip_retry_when_rewind_also_fails(dummy_fs, monkeypatch, method, initial):
    payload = b"prefix-first line\n" + random.Random(121).randbytes(256 << 10)
    dummy_fs.pipe_file("/data.gz", gzip.compress(payload))
    with dummy_fs.open(
        "/data.gz", "rb", compression="gzip", cache_type="none"
    ) as reader:
        assert reader.read(7) == payload[:7]

        def unavailable(*args):
            raise OSError(errno.EIO, "source unavailable")

        with monkeypatch.context() as patch:
            patch.setattr(dummy_fs._client, "pread", unavailable)
            with pytest.raises(OSError, match="unavailable"):
                getattr(reader, initial)()
            assert reader.tell() == 7
            assert reader.read(0) == reader.read1(0) == reader.readline(0) == b""
            assert reader.readinto(bytearray()) == reader.readinto1(bytearray()) == 0
            with pytest.raises(TypeError):
                reader.read("invalid")
            assert reader.tell() == 7
            with pytest.raises(OSError, match="unavailable"):
                reader.read(3)
            assert reader.tell() == 7

        result = getattr(reader, method)()
        if method == "readlines":
            result = b"".join(result)
        assert result and result == payload[7 : 7 + len(result)]
        assert reader.tell() == (7 if method == "peek" else 7 + len(result))


@pytest.mark.parametrize(
    "offset, whence", [(2, os.SEEK_SET), (-1, os.SEEK_END), (-5, os.SEEK_CUR)]
)
def test_gzip_retry_rejects_short_recovery_seek(dummy_fs, monkeypatch, offset, whence):
    payload = random.Random(121).randbytes(256 << 10)
    dummy_fs.pipe_file("/data.gz", gzip.compress(payload))
    with dummy_fs.open(
        "/data.gz", "rb", compression="gzip", cache_type="none"
    ) as reader:
        assert reader.read(7) == payload[:7]

        def unavailable(*args):
            raise OSError(errno.EIO, "source unavailable")

        with monkeypatch.context() as patch:
            patch.setattr(dummy_fs._client, "pread", unavailable)
            with pytest.raises(OSError, match="unavailable"):
                reader.read()
        dummy_fs.pipe_file("/data.gz", gzip.compress(b"abc"))
        with pytest.raises(OSError, match="short gzip seek"):
            reader.read(1)
        assert reader.tell() == 7
        assert reader.seek(offset, whence) == 2
        assert reader.read() == b"c"
        reader.seek(0)
        assert reader.read() == b"abc"


def test_gzip_budget_rejection_retains_checkpoint_during_outage(dummy_fs, monkeypatch):
    payload = random.Random(122).randbytes(256 << 10)
    dummy_fs.pipe_file("/data.gz", gzip.compress(payload))
    dummy_fs.read_all_max_total_bytes = 128 << 10
    with dummy_fs.open(
        "/data.gz", "rb", compression="gzip", cache_type="none"
    ) as reader:
        assert reader.read(100) == payload[:100]
        pread = dummy_fs._client.pread

        def fail_rewind(fd, length, offset):
            if not offset:
                raise OSError(errno.EIO, "rewind unavailable")
            return pread(fd, length, offset)

        with monkeypatch.context() as patch:
            patch.setattr(dummy_fs._client, "pread", fail_rewind)
            with pytest.raises(OSError) as caught:
                reader.read()
            assert caught.value.errno == errno.EFBIG
            with pytest.raises(OSError, match="rewind unavailable"):
                reader.read(1)
            assert reader.tell() == 100
        assert reader.read(20) == payload[100:120]
        reader.rewind()
        assert reader.read(20) == payload[:20]


@pytest.mark.parametrize(
    "offset, whence, error",
    [
        ("bad", 0, TypeError),
        (1, None, TypeError),
        (0, 999, ValueError),
        (1 << 100, 0, OverflowError),
    ],
)
def test_invalid_gzip_seek_does_not_replay_buffered_input(
    dummy_fs, monkeypatch, offset, whence, error
):
    dummy_fs.pipe_file("/data.gz", gzip.compress(b"0123456789" * 200))
    with dummy_fs.open(
        "/data.gz", "rb", compression="gzip", cache_type="none"
    ) as reader:
        assert reader.read(7) == b"0123456"

        def unexpected_read(*args):
            pytest.fail("invalid seek must not cause another backing read")

        monkeypatch.setattr(dummy_fs._client, "pread", unexpected_read)
        with pytest.raises(error):
            reader.seek(offset, whence)
        assert reader.tell() == 7
        assert reader.read(1) == b"7"


def test_gzip_recovery_large_relative_seek_stops_at_eof(dummy_fs):
    dummy_fs.pipe_file("/data.gz", gzip.compress(b"abcde"))
    dummy_fs.read_all_max_total_bytes = 2
    with dummy_fs.open("/data.gz", "rb", compression="gzip") as reader:
        assert reader.read(2) == b"ab"
        with pytest.raises(OSError) as caught:
            reader.read()
        assert caught.value.errno == errno.EFBIG
        assert reader.seek((1 << 63) - 1, os.SEEK_CUR) == 5
