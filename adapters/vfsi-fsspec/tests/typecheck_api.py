"""Static-use checks for vfsi-fsspec's installed typing surface."""

from os import PathLike
from pathlib import Path
from typing import Mapping, Optional, TextIO, Union

from vfsi_fsspec import VfsiFile, VfsiFileSystem, install_fsspec_blockcache_compat


def accepts_filesystem_type(filesystem: type[VfsiFileSystem]) -> None:
    install_fsspec_blockcache_compat(target_type=filesystem)


accepts_filesystem_type(VfsiFileSystem)
filesystem_type: type[VfsiFileSystem] = VfsiFileSystem
file_type: type[VfsiFile] = VfsiFile


def range_inputs(fs: VfsiFileSystem) -> None:
    names: list[str] = ["/a"]
    paths: list[Path] = [Path("/a")]
    mixed: list[Union[str, Path]] = ["/a", Path("/b")]
    starts: list[int] = [0]
    ends: list[int] = [2]
    optional_ends: list[Optional[int]] = [None]
    fs.cat_ranges(names, starts, ends)
    optional_starts: list[Optional[int]] = [None]
    fs.cat_ranges(names, optional_starts, ends)
    fs.cat_ranges(names, None, ends)
    fs.cat_ranges(paths, 0, optional_ends)
    fs.cat_ranges(mixed, 0, None)
    # Strict mode rejects unused ignores, pinning the runtime's list-only contract.
    fs.cat_ranges(("/a",), starts, ends)  # type: ignore[arg-type]
    fs.cat_ranges(names, (0,), ends)  # type: ignore[arg-type]
    fs.cat_ranges(names, starts, (2,))  # type: ignore[arg-type]


def pipe_inputs(fs: VfsiFileSystem) -> None:
    names: dict[str, bytes] = {"/a": b"a"}
    paths: dict[Path, bytearray] = {Path("/b"): bytearray(b"b")}
    mixed: dict[Union[str, Path], Union[bytes, bytearray, memoryview]] = {
        "/a": b"a",
        Path("/b"): memoryview(b"b"),
    }
    fs.pipe(names)
    fs.pipe(paths)
    fs.pipe(mixed)
    generic: Mapping[Union[str, PathLike[str]], Union[bytes, bytearray, memoryview]] = {
        "/a": b"a"
    }
    fs.pipe(generic)  # type: ignore[arg-type]


def buffered_file_methods(file: VfsiFile) -> bytes:
    file.flush(force=True)
    file.read(None)
    return file.readuntil(bytearray(b"END"), blocks=8)


def file_opening(fs: VfsiFileSystem) -> None:
    raw: VfsiFile = fs.open(Path("/a"))
    text: TextIO = fs.open("/a", "rt")
    raw.close()
    text.close()
    gzip_reader = fs.open("/a.gz", "rb", compression="gzip")
    read_data: bytes = gzip_reader.read()
    gzip_reader.close()
    default_mode = fs.open("/a.gz", compression="gzip")
    assert default_mode.read() == read_data
    default_mode.close()
    updater: VfsiFile = fs.open("/a", "r+b")
    assert updater.read() == read_data
    updater.close()
    text_updater: TextIO = fs.open("/a", "r+t")
    text_updater.close()
    writer = fs.open("/a", "wb")
    writer.writable()
    writer.write(b"content")
    writer.writelines([b"a", bytearray(b"b"), memoryview(b"c")])
    writer.writelines(["text"])  # type: ignore[list-item]
    writer.close()
    files = fs.open_many([])
    fs.commit_many(files)
    binary_only: list[VfsiFile] = fs.open_many([])  # type: ignore[assignment]
    fs.commit_many(binary_only)
    fs.open(123, 456)  # type: ignore[call-overload]


def scalar_context_reads(fs: VfsiFileSystem) -> tuple[bytes, list[bytes]]:
    with fs.open("/a", "rb") as stream:
        return stream.read(), stream.readlines(None)


def open_options(fs: VfsiFileSystem) -> None:
    fs._open("/a", "rb", None, True, "none", {}, False, 4)
    fs._open("/a", "rb", None, True, {})  # type: ignore[arg-type]
