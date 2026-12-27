"""Public typing surface for the VFSI fsspec adapter."""

import datetime
from os import PathLike
from typing import (
    Any,
    BinaryIO,
    Callable,
    Iterable,
    Iterator,
    Literal,
    Optional,
    Sequence,
    TextIO,
    TypeVar,
    Union,
    overload,
)

from fsspec.spec import AbstractBufferedFile, AbstractFileSystem

Path = Union[str, PathLike[str]]
BytesLike = Union[bytes, bytearray, memoryview]
_FileSystemT = TypeVar("_FileSystemT", bound="VfsiFileSystem")
_PathT = TypeVar("_PathT", bound=Path)
_StartT = TypeVar("_StartT", bound=Optional[int])
_EndT = TypeVar("_EndT", bound=Optional[int])
_BytesT = TypeVar("_BytesT", bound=BytesLike)

class VfsiFile(AbstractBufferedFile):
    fs: VfsiFileSystem
    path: str
    mode: str
    def __init__(
        self,
        fs: VfsiFileSystem,
        path: Path,
        mode: str = "rb",
        fd: Optional[int] = None,
        block_size: Optional[int] = None,
        cache_type: Optional[str] = "readahead",
        cache_options: Optional[dict[str, Any]] = None,
        write_buffering: bool = False,
        size: Optional[int] = None,
    ) -> None: ...
    @property
    def closed(self) -> bool: ...
    @property
    def size(self) -> int: ...
    def readable(self) -> bool: ...
    def writable(self) -> bool: ...
    def seekable(self) -> bool: ...
    def readinto(self, b: Any) -> int: ...
    def read(self, size: Optional[int] = -1) -> bytes: ...
    def readline(self, size: Optional[int] = -1) -> bytes: ...
    def readlines(self, hint: Optional[int] = -1) -> list[bytes]: ...
    def readuntil(
        self, char: BytesLike = b"\n", blocks: Optional[int] = None
    ) -> bytes: ...
    def write(self, data: BytesLike) -> int: ...
    def writelines(self, lines: Iterable[BytesLike], /) -> None: ...
    def seek(self, offset: int, whence: int = 0) -> int: ...
    def tell(self) -> int: ...
    def truncate(self, size: Optional[int] = None) -> int: ...
    def flush(self, force: bool = False) -> None: ...
    def close(self) -> None: ...
    def __enter__(self) -> VfsiFile: ...
    def __exit__(self, exc_type: Any, exc_value: Any, traceback: Any, /) -> None: ...

class _DeferredWriteFile:
    @property
    def closed(self) -> bool: ...
    def readable(self) -> bool: ...
    def writable(self) -> bool: ...
    def seekable(self) -> bool: ...
    def close(self) -> None: ...
    def write(self, data: BytesLike) -> int: ...
    def writelines(self, lines: Iterable[BytesLike], /) -> None: ...
    def flush(self) -> None: ...
    def tell(self) -> int: ...
    def seek(self, offset: int, whence: int = 0) -> int: ...
    def truncate(self, size: Optional[int] = None) -> int: ...
    def __enter__(self) -> _DeferredWriteFile: ...
    def __exit__(self, exc_type: Any, exc_value: Any, traceback: Any, /) -> None: ...

_OpenedFile = Union[VfsiFile, BinaryIO, TextIO, _DeferredWriteFile]

class VfsiFileSystem(AbstractFileSystem):
    protocol: str
    root_marker: str
    host: str
    backend: str
    auto_mkdir: bool
    compound_size_limit: Optional[int]
    minor_version: Optional[int]
    share: Optional[str]
    username: str
    domain: str
    auth: str
    service_principal: Optional[str]
    connection_pool_size: int
    batch_size: int
    max_batch_bytes: int
    transfer_chunk_size: int
    transaction_spool_threshold: int
    block_size: int
    cache_type: Optional[str]
    cache_engine: str
    cache_memory_bytes: int
    cache_options: dict[str, Any]
    write_buffering: bool
    vectorized_buffering: bool
    connect_timeout: float
    request_timeout: float
    auto_reconnect: bool
    read_all_max_total_bytes: int
    directory_max_entries: int
    directory_max_path_bytes: int
    walk_max_depth: int
    def __init__(
        self,
        host: str = "127.0.0.1",
        root: str = "",
        backend: str = "nfs",
        dummy_root: Optional[Path] = None,
        auto_mkdir: bool = False,
        compound_size_limit: Optional[int] = None,
        minor_version: Optional[int] = None,
        share: Optional[str] = None,
        username: str = "",
        password: str = "",
        domain: str = "",
        batch_size: int = 128,
        max_batch_bytes: int = 67_108_864,
        transfer_chunk_size: int = 8_388_608,
        transaction_spool_threshold: int = 8_388_608,
        block_size: int = 1_048_576,
        cache_type: Optional[str] = "readahead",
        cache_options: Optional[dict[str, Any]] = None,
        write_buffering: bool = False,
        vectorized_buffering: bool = True,
        connect_timeout: float = 10.0,
        request_timeout: float = 5.0,
        auto_reconnect: bool = True,
        use_listings_cache: bool = False,
        listings_expiry_time: Optional[float] = None,
        max_paths: Optional[int] = None,
        read_all_max_total_bytes: int = 16_777_216,
        directory_max_entries: int = 100_000,
        directory_max_path_bytes: int = 16_777_216,
        walk_max_depth: int = 128,
        auth: Optional[str] = None,
        service_principal: Optional[str] = None,
        connection_pool_size: int = 1,
        cache_dir: Optional[Union[str, PathLike[str]]] = None,
        cache_max_bytes: Optional[int] = None,
        cache_block_size: int = 4096,
        cache_consistency: str = "close_to_open",
        cache_engine: str = "python",
        cache_memory_bytes: int = 67_108_864,
        **kwargs: Any,
    ) -> None: ...
    @property
    def closed(self) -> bool: ...
    def close(self) -> None: ...
    def __enter__(self: _FileSystemT) -> _FileSystemT: ...
    def __exit__(self, exc_type: Any, exc_value: Any, traceback: Any) -> None: ...
    def smb_dialect(self) -> Optional[int]: ...
    def info(self, path: Path, **kwargs: Any) -> dict[str, Any]: ...
    def ls(
        self,
        path: Path,
        detail: bool = True,
        refresh: bool = False,
        **kwargs: Any,
    ) -> Union[list[str], list[dict[str, Any]]]: ...
    def buffer_stats(self) -> dict[str, int]: ...
    def data_cache_stats(self) -> dict[str, int]: ...
    def clear_data_cache(self, path: Optional[Path] = None) -> None: ...
    def invalidate_cache(self, path: Optional[Path] = None) -> None: ...
    def exists(self, path: Path, **kwargs: Any) -> bool: ...
    def isfile(self, path: Path) -> bool: ...
    def isdir(self, path: Path) -> bool: ...
    def size(self, path: Path) -> Optional[int]: ...
    def sizes(self, paths: Sequence[Path]) -> list[Optional[int]]: ...
    def created(self, path: Path) -> Optional[datetime.datetime]: ...
    def modified(self, path: Path) -> Optional[datetime.datetime]: ...
    def ukey(self, path: Path) -> str: ...
    def checksum(self, path: Path) -> int: ...
    def cat(
        self,
        path: Union[Path, Sequence[Path]],
        recursive: bool = False,
        on_error: str = "raise",
        callback: Any = ...,
        **kwargs: Any,
    ) -> Union[bytes, dict[str, Union[bytes, BaseException]]]: ...
    def cat_file(
        self,
        path: Path,
        start: Optional[int] = None,
        end: Optional[int] = None,
        callback: Any = ...,
        **kwargs: Any,
    ) -> bytes: ...
    def cat_ranges(
        self,
        paths: list[_PathT],
        starts: Union[Optional[int], list[_StartT]],
        ends: Union[Optional[int], list[_EndT]],
        max_gap: Optional[int] = None,
        on_error: str = "return",
        callback: Any = ...,
        **kwargs: Any,
    ) -> list[Union[bytes, BaseException]]: ...
    def pipe(
        self,
        path: Union[Path, dict[_PathT, _BytesT]],
        value: Optional[BytesLike] = None,
        callback: Any = ...,
        **kwargs: Any,
    ) -> None: ...
    def pipe_file(
        self,
        path: Path,
        value: BytesLike,
        mode: str = "overwrite",
        callback: Any = ...,
        **kwargs: Any,
    ) -> None: ...
    def get_file(
        self,
        rpath: Path,
        lpath: Any = ...,
        callback: Any = ...,
        outfile: Any = ...,
        **kwargs: Any,
    ) -> None: ...
    def get(
        self,
        rpath: Union[Path, Sequence[Path]],
        lpath: Union[Path, Sequence[Path]],
        recursive: bool = False,
        callback: Any = ...,
        maxdepth: Optional[int] = None,
        **kwargs: Any,
    ) -> None: ...
    def put_file(
        self,
        lpath: Path,
        rpath: Path,
        callback: Any = ...,
        mode: str = "overwrite",
        **kwargs: Any,
    ) -> None: ...
    def put(
        self,
        lpath: Union[Path, Sequence[Path]],
        rpath: Union[Path, Sequence[Path]],
        recursive: bool = False,
        callback: Any = ...,
        maxdepth: Optional[int] = None,
        **kwargs: Any,
    ) -> None: ...
    @overload
    def open(
        self,
        path: Path,
        mode: Literal["rb", "br"] = "rb",
        block_size: Optional[int] = None,
        cache_options: Optional[dict[str, Any]] = None,
        compression: None = None,
        **kwargs: Any,
    ) -> VfsiFile: ...
    @overload
    def open(
        self,
        path: Path,
        mode: Literal[
            "r",
            "rt",
            "tr",
            "r+",
            "rt+",
            "r+t",
            "tr+",
            "w",
            "wt",
            "tw",
            "w+",
            "wt+",
            "w+t",
            "tw+",
            "a",
            "at",
            "ta",
            "a+",
            "at+",
            "a+t",
            "ta+",
            "x",
            "xt",
            "tx",
            "x+",
            "xt+",
            "x+t",
            "tx+",
        ],
        block_size: Optional[int] = None,
        cache_options: Optional[dict[str, Any]] = None,
        compression: Optional[str] = None,
        **kwargs: Any,
    ) -> TextIO: ...
    @overload
    def open(
        self,
        path: Path,
        mode: Literal["rb", "br"] = "rb",
        block_size: Optional[int] = None,
        cache_options: Optional[dict[str, Any]] = None,
        compression: Optional[str] = None,
        **kwargs: Any,
    ) -> Union[VfsiFile, BinaryIO]: ...
    @overload
    def open(
        self,
        path: Path,
        mode: Literal[
            "rb+",
            "r+b",
            "br+",
            "wb+",
            "w+b",
            "bw+",
            "ab+",
            "a+b",
            "ba+",
            "xb+",
            "x+b",
            "bx+",
        ],
        block_size: Optional[int] = None,
        cache_options: Optional[dict[str, Any]] = None,
        compression: Optional[str] = None,
        **kwargs: Any,
    ) -> VfsiFile: ...
    @overload
    def open(
        self,
        path: Path,
        mode: Literal["wb", "bw", "ab", "ba", "xb", "bx"],
        block_size: Optional[int] = None,
        cache_options: Optional[dict[str, Any]] = None,
        compression: Optional[str] = None,
        **kwargs: Any,
    ) -> Union[VfsiFile, BinaryIO, _DeferredWriteFile]: ...
    @overload
    def open(
        self,
        path: Path,
        mode: str = "rb",
        block_size: Optional[int] = None,
        cache_options: Optional[dict[str, Any]] = None,
        compression: Optional[str] = None,
        **kwargs: Any,
    ) -> _OpenedFile: ...
    def _open(
        self,
        path: Path,
        mode: str = "rb",
        block_size: Optional[int] = None,
        autocommit: bool = True,
        cache_type: Optional[str] = None,
        cache_options: Optional[dict[str, Any]] = None,
        write_buffering: Optional[bool] = None,
        size: Optional[int] = None,
        **kwargs: Any,
    ) -> Union[VfsiFile, _DeferredWriteFile]: ...
    def open_many(
        self,
        open_files: Sequence[Any],
        *,
        block_size: Optional[int] = None,
        cache_type: Optional[str] = None,
        cache_options: Optional[dict[str, Any]] = None,
        write_buffering: Optional[bool] = None,
        sizes: Optional[Sequence[Optional[int]]] = None,
    ) -> list[_OpenedFile]: ...
    def commit_many(self, open_files: Sequence[_OpenedFile]) -> None: ...
    def mkdir(self, path: Path, create_parents: bool = True, **kwargs: Any) -> None: ...
    def makedirs(self, path: Path, exist_ok: bool = False) -> None: ...
    def rmdir(self, path: Path) -> None: ...
    def rm_file(self, path: Path) -> None: ...
    def rm(
        self,
        path: Union[Path, Sequence[Path]],
        recursive: bool = False,
        maxdepth: Optional[int] = None,
    ) -> None: ...
    def mv(
        self,
        path1: Path,
        path2: Path,
        recursive: bool = False,
        maxdepth: Optional[int] = None,
        **kwargs: Any,
    ) -> None: ...
    def cp_file(
        self, path1: Path, path2: Path, callback: Any = ..., **kwargs: Any
    ) -> None: ...
    def copy(
        self,
        path1: Union[Path, Sequence[Path]],
        path2: Union[Path, Sequence[Path]],
        recursive: bool = False,
        maxdepth: Optional[int] = None,
        on_error: Optional[str] = None,
        callback: Any = ...,
        **kwargs: Any,
    ) -> None: ...
    def cp(self, *args: Any, **kwargs: Any) -> None: ...
    def touch(self, path: Path, truncate: bool = True, **kwargs: Any) -> None: ...
    def symlink(self, target: Path, path: Path, **kwargs: Any) -> None: ...
    def readlink(self, path: Path) -> str: ...
    def hardlink(self, src: Path, dst: Path) -> None: ...
    def walk(
        self,
        path: Path,
        maxdepth: Optional[int] = None,
        topdown: bool = True,
        on_error: Union[str, Callable[[OSError], Any]] = "omit",
        **kwargs: Any,
    ) -> Iterator[Any]: ...
    def find(
        self,
        path: Path,
        maxdepth: Optional[int] = None,
        withdirs: bool = False,
        detail: bool = False,
        **kwargs: Any,
    ) -> Union[list[str], dict[str, dict[str, Any]]]: ...
    def du(
        self,
        path: Path,
        total: bool = True,
        maxdepth: Optional[int] = None,
        withdirs: bool = False,
        **kwargs: Any,
    ) -> Union[int, dict[str, int]]: ...
