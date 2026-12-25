"""Read caches with bounded fills and explicit prefetch ownership."""

import errno
import weakref
from collections import namedtuple
from contextvars import ContextVar

from fsspec.caching import BackgroundBlockCache, MMapCache

_BACKGROUND_PREFETCH = ContextVar("vfsi_background_prefetch", default=False)


def _clip_read_prefix(error, skip, stop):
    """EOF belongs to the end of the fetched prefix, not a shorter slice."""
    data = getattr(error, "read_prefix", b"")
    if len(data) > stop:
        error.read_eof = False
    return data[skip:stop]


def _prepend_read_prefix(error, prefix, offset, partial=None):
    if partial is None:
        partial = getattr(error, "read_prefix", b"")
    error.read_prefix = bytes(prefix) + partial
    error.read_offset = offset
    if not hasattr(error, "read_eof"):
        error.read_eof = False
    if error.read_prefix and getattr(error, "failure_state", None) == "not_attempted":
        error.failure_state = "failed"


class _DiscardedPrefetch(Exception):
    pass


class _NativeBackgroundBlocks:
    """Retain completed blocks in the same pool as foreground reads."""

    CacheInfo = namedtuple("CacheInfo", "hits misses maxsize currsize")

    def __init__(self, cache, pool):
        self.owner = weakref.ref(cache)
        self.capacity = cache.maxblocks
        self.blocks = pool.blocks(self.capacity)
        self.hits = self.misses = 0

    def __call__(self, block):
        data = self.blocks.get(block)
        if data is not None:
            self.hits += 1
            return data
        self.misses += 1
        data = self.owner()._fetch_block(block)
        self.add_key(data, block)
        return data

    def add_key(self, data, block):
        self.blocks.fill(block, data)

    def is_key_cached(self, block):
        return self.blocks.covers(block, block + 1)

    def cache_info(self):
        return self.CacheInfo(
            self.hits, self.misses, self.capacity, self.blocks.live_count()
        )


class _Nfs4BackgroundCache(BackgroundBlockCache):
    """Allow independent prefetch without taking the reader group's lock."""

    def _fetch_block(self, block_number, log_info="sync"):
        if log_info != "async":
            return super()._fetch_block(block_number, log_info)
        token = _BACKGROUND_PREFETCH.set(True)
        try:
            return super()._fetch_block(block_number, log_info)
        except (OSError, NotImplementedError) as error:
            # Speculation does not own recovery. Let a later demand read
            # restore its descriptor rather than caching a failed future.
            raise _DiscardedPrefetch from error
        finally:
            _BACKGROUND_PREFETCH.reset(token)

    def _fetch(self, start, end):
        if start is None:
            start = 0
        if end is None or end > self.size:
            end = self.size
        if start >= self.size or start >= end:
            return b""

        first = start // self.blocksize
        last = (end - 1) // self.blocksize
        future = None
        with self._fetch_future_lock:
            pending = self._fetch_future
            ahead = self._fetch_future_block_number
            if pending is not None and (pending.done() or first <= ahead <= last):
                future = pending
                self._fetch_future = None
                self._fetch_future_block_number = None
        if future is not None and not future.cancelled():
            try:
                data = future.result()
            except _DiscardedPrefetch:
                # A demand read will retry this block if it actually needs it.
                pass
            else:
                self._fetch_block_cached.add_key(data, ahead)

        data = _read_blocks(self, start, end)

        ahead = last + 1
        with self._fetch_future_lock:
            if (
                self._fetch_future is None
                and ahead < self.nblocks
                and not self._fetch_block_cached.is_key_cached(ahead)
            ):
                self._fetch_future = self._thread_executor.submit(
                    self._fetch_block, ahead, "async"
                )
                self._fetch_future_block_number = ahead

        return data


def _read_blocks(cache, start, end):
    """Assemble once, even if the demand exceeds the LRU capacity."""
    pieces = []
    unit = cache.blocksize
    for block in range(start // unit, (end - 1) // unit + 1):
        offset = block * unit
        skip = max(0, start - offset)
        try:
            data = cache._fetch_block_cached(block)
        except (OSError, NotImplementedError) as error:
            if getattr(error, "read_offset", offset) == offset:
                partial = _clip_read_prefix(error, skip, end - offset)
                _prepend_read_prefix(error, b"".join(pieces), start, partial)
            raise
        pieces.append(data[skip : end - offset])
    cache.hit_count += 1
    return b"".join(pieces)


class _Nfs4MMapCache(MMapCache):
    """MMapCache with correct exclusive-end block accounting."""

    def close(self):
        close = getattr(self.cache, "close", None)
        if close is not None:
            close()

    def _fetch(self, start, end, *, max_bytes=None, planner=None):
        if start is None:
            start = 0
        if end is None or end > self.size:
            end = self.size
        if start >= self.size or start >= end:
            return b""

        if planner is not None and isinstance(self.blocks, set):
            ranges, hits, fill_blocks = planner.sparse_plan(
                start, end, self.size, self.blocksize, max_bytes, self.blocks
            )
            self.hit_count += hits
            if not ranges:
                return self.cache[start:end]
        else:
            start_block = start // self.blocksize
            end_block = (end - 1) // self.blocksize
            requested = range(start_block, end_block + 1)
            ranges = []
            run_start = None
            missing = 0
            for block in requested:
                if block in self.blocks:
                    if run_start is not None:
                        ranges.append((run_start, block * self.blocksize))
                        run_start = None
                else:
                    missing += 1
                    if run_start is None:
                        run_start = block * self.blocksize
            if run_start is not None:
                ranges.append(
                    (run_start, min((end_block + 1) * self.blocksize, self.size))
                )
            self.hit_count += len(requested) - missing

            fill_blocks = (
                max_bytes is None
                or sum(stop - begin for begin, stop in ranges) <= max_bytes
            )
            if not fill_blocks:
                # Keep established block geometry and warm data. Read only the
                # slices the caller asked for and leave these blocks unfilled.
                ranges = [(max(start, begin), min(end, stop)) for begin, stop in ranges]

        multi_fetcher = getattr(self, "multi_fetcher", None)
        fetched = []
        try:
            source = (
                multi_fetcher(ranges)
                if multi_fetcher is not None and len(ranges) > 1
                else (self.fetcher(lo, hi) for lo, hi in ranges)
            )
            for data in source:
                if len(fetched) >= len(ranges):
                    raise OSError(
                        errno.EIO, "block cache returned the wrong range count"
                    )
                lo, hi = ranges[len(fetched)]
                if len(data) != hi - lo:
                    error = OSError(errno.EIO, "short read while filling block cache")
                    if len(data) < hi - lo:
                        error.read_prefix = data
                        error.read_eof = True
                    raise error
                fetched.append(data)
            if len(fetched) != len(ranges):
                raise OSError(errno.EIO, "block cache returned the wrong range count")
        except (OSError, NotImplementedError) as error:
            # Include only the contiguous demand prefix before the failed gap.
            if len(fetched) < len(ranges):
                lo, hi = ranges[len(fetched)]
                if getattr(error, "read_offset", lo) == lo:
                    parts = []
                    cursor = start
                    try:
                        for (begin, stop), data in zip(ranges, fetched):
                            if cursor < begin:
                                parts.append(self.cache[cursor:begin])
                            parts.append(data[max(0, start - begin) :])
                            cursor = stop
                        if cursor < lo:
                            parts.append(self.cache[cursor:lo])
                    except OSError as local_error:
                        # The remote error still owns the failure state. Stop
                        # before the unreadable island, even on a remote EOF.
                        _prepend_read_prefix(error, b"".join(parts), start, b"")
                        error.read_eof = False
                        raise error from local_error
                    partial = _clip_read_prefix(
                        error, max(0, start - lo), min(end, hi) - lo
                    )
                    _prepend_read_prefix(error, b"".join(parts), start, partial)
            raise

        pieces = []
        cursor = start
        for (range_start, range_end), data in zip(ranges, fetched):
            first = range_start // self.blocksize
            stop = (range_end - 1) // self.blocksize + 1
            self.miss_count += stop - first
            self.total_requested_bytes += range_end - range_start
            if not fill_blocks:
                pieces.extend((self.cache[cursor:range_start], data))
                cursor = range_end
                continue
            self.cache[range_start:range_end] = data
            self.blocks.update(range(first, stop))
        if fill_blocks:
            return self.cache[start:end]
        pieces.append(self.cache[cursor:end])
        return b"".join(pieces)
