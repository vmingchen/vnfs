"""Read Parquet metadata and prefetch selected chunks on independent sessions."""

from __future__ import annotations

import io
import time
from bisect import bisect_right

import pyarrow as pa
import pyarrow.parquet as pq

MAX_COMPOUND_BYTES = 512 * 1024
MAX_READS = 8


class PrefetchedFile(io.RawIOBase):
    """Expose the original file offsets and reject unplanned reads."""

    def __init__(self, size, chunks):
        super().__init__()
        self.size = size
        self.position = 0
        self.offsets = [offset for offset, _ in chunks]
        self.chunks = [chunk for _, chunk in chunks]

    def readable(self):
        return True

    def seekable(self):
        return True

    def tell(self):
        return self.position

    def seek(self, offset, whence=io.SEEK_SET):
        if whence == io.SEEK_CUR:
            offset += self.position
        elif whence == io.SEEK_END:
            offset += self.size
        elif whence != io.SEEK_SET:
            raise ValueError(f"invalid whence {whence}")
        if offset < 0:
            raise ValueError("negative seek")
        self.position = offset
        return offset

    def read(self, size=-1):
        cursor = self.position
        available = max(self.size - cursor, 0)
        remaining = available if size < 0 else min(size, available)
        pieces = []
        while remaining:
            index = bisect_right(self.offsets, cursor) - 1
            if index < 0:
                raise ValueError(f"unplanned Parquet read at offset {cursor}")
            start = cursor - self.offsets[index]
            chunk = self.chunks[index]
            count = min(remaining, len(chunk) - start)
            if count <= 0:
                raise ValueError(f"unplanned Parquet read at offset {cursor}")
            pieces.append(chunk[start : start + count])
            cursor += count
            remaining -= count
        self.position = cursor
        return b"".join(pieces)


def _column_ranges(metadata, row_groups, columns, size):
    ranges = []
    for index in row_groups:
        group = metadata.row_group(index)
        for pos in range(group.num_columns):
            chunk = group.column(pos)
            if chunk.path_in_schema not in columns:
                continue
            if chunk.file_path:
                raise ValueError("pipeline requires inline Parquet column data")
            start = chunk.data_page_offset
            if chunk.has_dictionary_page:
                start = min(start, chunk.dictionary_page_offset)
            end = start + chunk.total_compressed_size
            if not 0 <= start < end <= size:
                raise ValueError(f"invalid Parquet column range {start}:{end}")
            for offset in range(start, end, MAX_COMPOUND_BYTES):
                ranges.append((offset, min(end - offset, MAX_COMPOUND_BYTES)))
    ranges = sorted(set(ranges))
    if any(
        left + count > right for (left, count), (right, _) in zip(ranges, ranges[1:])
    ):
        raise ValueError("overlapping Parquet column ranges")
    return ranges


def _read_chunks(client, fd, ranges):
    result = []
    start = 0
    while start < len(ranges):
        stop = start
        planned_bytes = 0
        for _, length in ranges[start : start + MAX_READS]:
            if planned_bytes + length > MAX_COMPOUND_BYTES:
                break
            planned_bytes += length
            stop += 1
        offsets, counts = zip(*ranges[start:stop])
        data = client.preadv([fd] * len(offsets), list(offsets), list(counts))
        if len(data) != len(offsets):
            raise ValueError("wrong number of vector read outcomes")
        for offset, count, chunk in zip(offsets, counts, data):
            if isinstance(chunk, Exception):
                raise chunk
            if len(chunk) != count:
                raise ValueError(f"short column read at offset {offset}")
            result.append((offset, chunk))
        start = stop
    return result


def _prepare(fs, path, row_groups, columns, counting_reader):
    with fs.open(path, "rb", cache_type="none") as stream:
        size = stream._buffer_size
        if size is None:
            raise ValueError("Parquet open returned no size")
        footer = counting_reader(stream, fixed_size=size)
        with pa.PythonFile(footer, mode="r") as source:
            metadata = pq.read_metadata(source)
        ranges = _column_ranges(metadata, row_groups, columns, size)
        chunks = _read_chunks(fs._client, stream._fd, ranges)
        fetched = footer.bytes_read + sum(len(chunk) for _, chunk in chunks)
    return (
        metadata,
        PrefetchedFile(size, chunks),
        footer.read_calls,
        footer.bytes_read,
        fetched,
    )


def scan_pipelined(
    sessions, executor, paths, row_groups, columns, batch_size, counting_reader
):
    """Bound in-flight work to one file per preconnected session."""
    batches = {}
    first_batch_ms = None
    read_calls = arrow_bytes = fetched_bytes = 0
    entries = list(paths.items())
    start_unix_ns = time.time_ns()
    start = time.perf_counter_ns()
    for begin in range(0, len(entries), len(sessions)):
        cohort = entries[begin : begin + len(sessions)]
        futures = []
        try:
            for fs, (_, path) in zip(sessions, cohort):
                futures.append(
                    executor.submit(
                        _prepare, fs, path, row_groups, columns, counting_reader
                    )
                )
            for (name, _), future in zip(cohort, futures):
                metadata, prefetched, footer_calls, footer_bytes, fetched = (
                    future.result()
                )
                read_calls += footer_calls
                arrow_bytes += footer_bytes
                fetched_bytes += fetched
                reader = counting_reader(prefetched)
                file_batches = []
                with pa.PythonFile(reader, mode="r") as source:
                    parquet = pq.ParquetFile(
                        source, metadata=metadata, pre_buffer=False, buffer_size=0
                    )
                    for batch in parquet.iter_batches(
                        batch_size=batch_size,
                        row_groups=row_groups,
                        columns=columns,
                        use_threads=False,
                    ):
                        if first_batch_ms is None:
                            first_batch_ms = (time.perf_counter_ns() - start) / 1e6
                        file_batches.append(batch)
                read_calls += reader.read_calls
                arrow_bytes += reader.bytes_read
                batches[name] = file_batches
        finally:
            # Drain ownership before the caller closes the sessions or removes fixtures.
            for future in futures:
                future.cancel()
            for future in futures:
                if not future.cancelled():
                    future.exception()
    return batches, {
        "elapsed_s": (time.perf_counter_ns() - start) / 1e9,
        "first_batch_ms": first_batch_ms,
        "arrow_read_bytes": arrow_bytes,
        "arrow_read_calls": read_calls,
        "nfs_read_bytes": fetched_bytes,
        "start_unix_ns": start_unix_ns,
        "end_unix_ns": time.time_ns(),
    }
