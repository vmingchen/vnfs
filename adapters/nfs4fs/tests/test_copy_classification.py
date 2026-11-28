"""Copy policy applies to special sources as well as backend errors."""

import os

import pytest
from fsspec.callbacks import Callback


@pytest.mark.parametrize("on_error", ["raise", "ignore"])
@pytest.mark.parametrize("symlinks", [False, True])
def test_fifo_copy_policy_preserves_healthy_siblings(
    dummy_fs, tmp_path, monkeypatch, on_error, symlinks
):
    os.mkfifo(tmp_path / "root" / "fifo", 0o600)
    dummy_fs.pipe_file("/alpha", b"payload")
    dummy_fs.mkdir("/out")
    original = dummy_fs._client.copy_many
    calls = []

    def record(pairs):
        calls.append(list(pairs))
        return original(pairs)

    monkeypatch.setattr(dummy_fs._client, "copy_many", record)
    callback = Callback()

    def copy():
        dummy_fs.copy(
            ["/fifo", "/alpha"],
            "/out/",
            on_error=on_error,
            symlinks=symlinks,
            callback=callback,
        )

    if on_error == "raise":
        with pytest.raises(FileNotFoundError, match="/fifo"):
            copy()
    else:
        copy()
    assert calls == [[("/alpha", "/out/alpha")]]
    assert dummy_fs.cat_file("/out/alpha") == b"payload"
    assert not dummy_fs.exists("/out/fifo")
    assert callback.size == callback.value == 2
    assert not dummy_fs._client._fds


@pytest.mark.parametrize("existing_container", [False, True])
@pytest.mark.parametrize("preserve_links", [False, True])
@pytest.mark.parametrize("opaque_ancestor", [False, True])
def test_recursive_copy_orders_case_equivalent_destinations(
    tmp_path, monkeypatch, existing_container, preserve_links, opaque_ancestor
):
    from nfs4fs import Nfs4FileSystem

    root = tmp_path / "root"
    with Nfs4FileSystem(
        backend="dummy",
        dummy_root=str(root),
        read_all_max_total_bytes=8,
        skip_instance_cache=True,
    ) as fs:
        out = os.fsdecode(b"/out\xff") if opaque_ancestor else "/out"
        target = f"{out}/tree"
        fs.mkdir("/source")
        fs.mkdir(out)
        fs.pipe_file("/source/NAME", b"small")
        payload = b"last" * 10
        fs.pipe_file("/source/name", payload)
        if preserve_links:
            fs.symlink("NAME", "/source/link")
        if existing_container:
            fs.mkdir(target)
        output = f"{target}/source" if existing_container else target

        native = fs._client.copy_many
        copies = []

        def copy_casefolded(pairs):
            copies.append(list(pairs))
            return native(
                [
                    (
                        src,
                        os.path.join(
                            os.path.dirname(dst), os.path.basename(dst).lower()
                        ),
                    )
                    for src, dst in pairs
                ]
            )

        def casefold_directory(path):
            if not fs.exists(path):
                raise FileNotFoundError(path)
            return path == out or path.startswith(f"{out}/")

        monkeypatch.setattr(fs, "_native_has_casefold_probe", True)
        monkeypatch.setattr(fs._client, "copy_many", copy_casefolded)
        monkeypatch.setattr(fs._client, "_directory_ignores_case", casefold_directory)
        callback = Callback()
        fs.copy(
            "/source",
            target,
            recursive=True,
            symlinks=preserve_links,
            on_error="raise",
            callback=callback,
        )
        assert copies == [
            [("/source/NAME", f"{output}/NAME")],
            [("/source/name", f"{output}/name")],
        ]
        assert (root / output.lstrip("/") / "name").read_bytes() == payload
        if preserve_links:
            assert fs.readlink(f"{output}/link") == "NAME"
        assert (
            callback.size == callback.value == 2 + existing_container + preserve_links
        )
