"""Independent outcomes retain healthy work and never replay failed writes."""

import errno

import pytest
from fsspec.core import OpenFile, OpenFiles


def opened(fs, paths, mode):
    return OpenFiles(
        [OpenFile(fs, path, mode=mode) for path in paths], mode=mode, fs=fs
    )


def failure(prefix=b"", *, eof=False):
    error = ConnectionError("lost read")
    error.domain = "transport"
    error.transport_kind = "connection"
    error.failure_state = "unknown"
    error.read_prefix = prefix
    error.read_offset = 0
    error.read_eof = eof
    return error


@pytest.mark.parametrize(
    "recovery_fails", [None, ConnectionError, NotImplementedError, ValueError]
)
def test_group_reads_retry_only_failed_suffixes(dummy_fs, monkeypatch, recovery_fails):
    fs = dummy_fs
    fs.pipe({"/a": b"abcd", "/b": b"efgh"})
    with opened(fs, ["/a", "/b"], "rb") as files:
        group = files[0]._buffer_group
        calls = []
        first_error = failure(b"e")

        def read(fds, offsets, lengths):
            calls.append((list(offsets), list(lengths)))
            if len(calls) == 1:
                return [b"abcd", first_error]
            return [b"fgh"]

        def recover(*args, **kwargs):
            if recovery_fails:
                raise recovery_fails("reconnect failed")

        monkeypatch.setattr(fs._client, "preadv", read)
        monkeypatch.setattr(group, "_reopen_readers", recover)
        data, errors = group._pread_many_once(files, [0, 0], [4, 4])
        assert data[0] == b"abcd"
        if recovery_fails:
            assert data[1] is None and errors[1] is first_error
            assert len(calls) == 1
        else:
            assert data == [b"abcd", b"efgh"] and not errors
            assert calls == [([0, 0], [4, 4]), ([1], [3])]


def test_group_recovery_fallback_keeps_native_prefix(dummy_fs, monkeypatch):
    fs = dummy_fs
    fs.pipe({"/a": b"abcd", "/b": b"efgh"})
    with opened(fs, ["/a", "/b"], "rb") as files:
        fs.mv("/b", "/old")
        fs.pipe_file("/b", b"replacement")
        fs._client.reconnect()
        preadv = fs._client.preadv
        calls = []

        def read(fds, offsets, lengths):
            calls.append((list(offsets), list(lengths)))
            if len(calls) == 1:
                return [failure(b"a")]
            return preadv(fds, offsets, lengths)

        monkeypatch.setattr(fs._client, "preadv", read)
        assert files[0].read() == b"abcd"
        assert calls == [([0], [4]), ([1], [3])]
        with pytest.raises(OSError) as error:
            files[1].read()
        assert error.value.errno == errno.ESTALE
    assert not fs._client._fds


def test_rejected_singleton_suffix_keeps_original_read_error(dummy_fs, monkeypatch):
    fs = dummy_fs
    fs.pipe({"/a": b"abcd", "/b": b"efgh"})
    with opened(fs, ["/a", "/b"], "rb") as files:
        first_error = failure(b"a")
        calls = []

        def read(fds, offsets, lengths):
            calls.append((list(offsets), list(lengths)))
            if len(calls) == 1:
                fs.mv("/b", "/old")
                fs.pipe_file("/b", b"replacement")
                return [first_error, failure(b"e")]
            raise PermissionError(errno.EACCES, "suffix rejected before dispatch")

        monkeypatch.setattr(fs._client, "preadv", read)
        with pytest.raises(OSError) as error:
            files[0].read()
        assert error.value is first_error
        assert error.value.read_prefix == b"a"
        assert error.value.index == 0
        assert calls == [([0, 0], [4, 4]), ([1], [3])]
    assert not fs._client._fds


@pytest.mark.parametrize("first_failed", [False, True])
@pytest.mark.parametrize("suffix_eof", [False, True])
def test_group_read_keeps_confirmed_prefix_on_suffix_error(
    dummy_fs, monkeypatch, first_failed, suffix_eof
):
    fs = dummy_fs
    fs.pipe({"/a": b"abcd", "/b": b"efgh"})
    with opened(fs, ["/a", "/b"], "rb") as files:
        first_error = failure(b"a")
        if suffix_eof:
            suffix_error = failure(b"bc", eof=True)
            suffix_error.read_offset = 1
        else:
            suffix_error = OSError(errno.EBADF, "suffix was rejected")
            suffix_error.failure_state = "not_attempted"
        calls = []

        def preadv(fds, offsets, lengths):
            calls.append((list(offsets), list(lengths)))
            if len(calls) == 1:
                return [first_error if first_failed else b"a", b"efgh"]
            return [suffix_error]

        monkeypatch.setattr(fs._client, "preadv", preadv)
        monkeypatch.setattr(
            files[0]._buffer_group, "_reopen_readers", lambda *args, **kwargs: None
        )
        with pytest.raises(OSError) as caught:
            files[0].read()
        error = caught.value
        assert error is (
            first_error if first_failed and not suffix_eof else suffix_error
        )
        assert error.failure_state == (
            "unknown" if first_failed or suffix_eof else "failed"
        )
        assert error.read_prefix == (b"abc" if suffix_eof else b"a")
        assert error.read_offset == 0
        assert error.read_eof is suffix_eof
        assert error.index == 0
        assert calls == [([0, 0], [4, 4]), ([1], [3])]


@pytest.mark.parametrize(
    ("attributed", "sibling_path"),
    [(None, "/b"), (0, "/b"), (1, "/b"), (None, "/a"), (0, "/a"), (None, "/scope/a")],
)
@pytest.mark.parametrize("failure_type", [OSError, NotImplementedError, ValueError])
def test_group_read_keeps_prefix_on_attributable_call_failure(
    dummy_fs, monkeypatch, attributed, sibling_path, failure_type
):
    fs = dummy_fs
    paths = ["/a", sibling_path]
    if sibling_path == "/scope/a":
        monkeypatch.setattr(fs, "_root", "scope")
        fs.mkdir("/scope", create_parents=True)
    fs.pipe(dict.fromkeys(paths, b"abcd"))
    with opened(fs, paths, "rb") as files:
        group = files[0]._buffer_group
        error = failure_type("continuation rejected")
        error.failure_state = "not_attempted"
        if attributed is not None:
            error.index = attributed
            error.filename = paths[attributed]
        elif sibling_path != "/b":
            error.filename = sibling_path
        calls = []

        def pread_many_once(inputs, offsets, lengths, *, required=None):
            calls.append((list(offsets), list(lengths)))
            if len(calls) == 1:
                return [b"a", b"abcd"], {}
            raise error

        monkeypatch.setattr(group, "_pread_many_once", pread_many_once)
        with pytest.raises(failure_type) as caught:
            files[0].read()
        assert caught.value is error
        assert getattr(error, "index", None) == attributed
        if attributed == 1 or (sibling_path != "/b" and attributed is None):
            assert error.failure_state == "not_attempted"
            assert not hasattr(error, "read_prefix")
        else:
            assert error.failure_state == "failed"
            assert (error.read_prefix, error.read_offset, error.read_eof) == (
                b"a",
                0,
                False,
            )
        assert calls == [([0, 0], [4, 4]), ([1], [3])]


def test_group_read_keeps_prefix_with_legacy_errno_outcome(dummy_fs, monkeypatch):
    fs = dummy_fs
    fs.pipe_file("/a", b"abcd")
    monkeypatch.setattr(fs._client, "_native_has_vector_outcomes", False)
    replies = iter([([b"a"], {}), ([None], {0: errno.EIO})])
    monkeypatch.setattr(fs._client, "pread_many", lambda *args: next(replies))
    with opened(fs, ["/a"], "rb") as files:
        with pytest.raises(OSError) as caught:
            files[0].read()
    error = caught.value
    assert error.errno == errno.EIO
    assert error.read_prefix == b"a"
    assert error.read_offset == 0
    assert error.read_eof is False
    assert error.index == 0


@pytest.mark.parametrize("eof", [False, True])
def test_complete_failed_prefix_is_not_reported_as_success(dummy_fs, monkeypatch, eof):
    fs = dummy_fs
    fs.pipe_file("/a", b"abcd")
    with opened(fs, ["/a"], "rb") as files:
        group = files[0]._buffer_group
        error = failure(b"abcd", eof=eof)
        monkeypatch.setattr(fs._client, "preadv", lambda *args: [error])
        monkeypatch.setattr(
            group,
            "_reopen_readers",
            lambda *args, **kwargs: pytest.fail("must not replay"),
        )
        data, errors = group._pread_many_once(files, [0], [4])
        assert data == [None] and errors == {0: error}


@pytest.mark.parametrize("mode", ["wb", "ab"])
def test_group_write_failure_keeps_healthy_siblings_and_later_waves(
    dummy_fs, monkeypatch, mode
):
    fs = dummy_fs
    fs.write_buffering = True
    fs.block_size = 2
    fs.batch_size = 8
    fs.max_batch_bytes = 8
    fs.pipe({"/a": b"", "/b": b""})
    method = "appendv" if mode == "ab" else "pwritev"
    original = getattr(fs._client, method)
    calls = []
    error = OSError(errno.EIO, "partial failure")
    error.failure_state = "unknown"
    error.bytes_written = 1

    def write(fds, *args):
        calls.append(len(fds))
        if len(calls) == 1:
            # Submit just the healthy input, then emulate a sibling failure.
            healthy_args = [[values[0]] for values in args]
            healthy = original([fds[0]], *healthy_args)
            return [healthy[0], error]
        return original(fds, *args)

    monkeypatch.setattr(fs._client, method, write)
    with pytest.raises(OSError) as caught:
        with opened(fs, ["/a", "/b"], mode) as files:
            files[0].write(b"abcdef")
            files[1].write(b"uvwxyz")
    assert caught.value is error
    assert fs.cat_file("/a") == b"abcdef"
    assert fs.cat_file("/b") == b""
    assert calls[0] == 2 and all(count == 1 for count in calls[1:])


@pytest.mark.parametrize("mode", ["wb", "ab"])
def test_grouped_io_preserves_old_native_fallback(dummy_fs, monkeypatch, mode):
    fs = dummy_fs
    fs.write_buffering = True
    fs.pipe({"/a": b"abcd", "/b": b"efgh"})
    monkeypatch.setattr(fs._client, "_native_has_vector_outcomes", False)
    for name in ("preadv", "pwritev", "appendv"):
        monkeypatch.setattr(
            fs._client, name, lambda *args: pytest.fail("optional API unavailable")
        )
    with opened(fs, ["/a", "/b"], "rb") as files:
        assert files[0].read(2) == b"ab"
        assert files[1].read(2) == b"ef"
    with opened(fs, ["/a", "/b"], mode) as files:
        files[0].write(b"new-a")
        files[1].write(b"new-b")
    assert fs.cat_file("/a") == (b"abcd" if mode == "ab" else b"") + b"new-a"
    assert fs.cat_file("/b") == (b"efgh" if mode == "ab" else b"") + b"new-b"


@pytest.mark.parametrize("method", ["preadv", "pread_many"])
def test_group_read_reopens_after_retirement_before_dispatch(
    dummy_fs, monkeypatch, method
):
    fs = dummy_fs
    fs.pipe({"/a": b"abcd", "/b": b"efgh"})
    with opened(fs, ["/a", "/b"], "rb") as files:
        pool = fs._client
        monkeypatch.setattr(pool, "_native_has_vector_outcomes", method == "preadv")
        original = getattr(pool, method)
        calls = []

        def retire_then_read(tokens, offsets, lengths):
            if not calls:
                pool.reconnect_descriptor(tokens[0])
            calls.append(list(tokens))
            return original(tokens, offsets, lengths)

        monkeypatch.setattr(pool, method, retire_then_read)
        generation = pool.generation
        data, errors = files[0]._buffer_group._pread_many_once(files, [0, 0], [4, 4])
        assert not errors
        assert data == [b"abcd", b"efgh"]
        assert len(calls) == 2 and calls[0] != calls[1]
        assert pool.generation == generation + 1


def test_native_append_rejects_non_append_descriptors(dummy_fs):
    fs = dummy_fs
    fs.pipe({"/regular": b"abcd", "/append": b"1234"})
    client = fs._client
    regular = client.open("/regular", "r+b")
    append = client.open("/append", "ab")
    try:
        client.fseek(regular, 1, 0)
        outcomes = client.appendv([regular, append], [b"!", b"?"])
        assert isinstance(outcomes[0], OSError)
        assert outcomes[0].errno == errno.EBADF
        assert outcomes[0].index == 0
        assert outcomes[0].failure_state == "not_attempted"
        assert outcomes[1] == (1, 5)
        with pytest.raises(OSError) as error:
            client.append_many([regular], [b"!"])
        assert error.value.errno == errno.EBADF
        assert client.fseek(regular, 0, 1) == 1
    finally:
        client.close_many([regular, append])
    assert fs.cat_file("/regular") == b"abcd"
    assert fs.cat_file("/append") == b"1234?"


@pytest.mark.parametrize(
    "outcome", ["success", "retry_failure", "not_attempted", "reopen_failure", "eof"]
)
def test_scalar_recovery_preserves_confirmed_prefix(dummy_fs, monkeypatch, outcome):
    fs = dummy_fs
    fs.pipe_file("/data", b"abcdefgh")
    with fs.open("/data", "rb", cache_type="none") as file:
        calls = []
        first = failure(b"abc", eof=outcome == "eof")
        second = failure(b"d")
        second.read_offset = 3
        if outcome == "not_attempted":
            second = ConnectionError("retry rejected")
            second.failure_state = "not_attempted"
        reconnect = fs._client.reconnect_descriptor

        def pread(fd, length, offset):
            calls.append((length, offset))
            if len(calls) == 1:
                raise first
            if outcome in ("retry_failure", "not_attempted"):
                raise second
            return b"defgh"

        def reconnect_descriptor(token):
            if outcome == "reopen_failure":
                raise ConnectionError("reconnect failed")
            return reconnect(token)

        monkeypatch.setattr(fs._client, "pread", pread)
        monkeypatch.setattr(fs._client, "reconnect_descriptor", reconnect_descriptor)
        if outcome == "success":
            assert file.read(8) == b"abcdefgh"
            assert file.tell() == 8
        else:
            with pytest.raises(ConnectionError) as caught:
                file.read(8)
            assert caught.value is (second if outcome == "retry_failure" else first)
            assert caught.value.read_prefix == (
                b"abcd" if outcome == "retry_failure" else b"abc"
            )
            assert caught.value.read_offset == 0
            assert file.tell() == 0
        expected = [(8, 0)]
        if outcome in ("success", "retry_failure", "not_attempted"):
            expected.append((5, 3))
        assert calls == expected
