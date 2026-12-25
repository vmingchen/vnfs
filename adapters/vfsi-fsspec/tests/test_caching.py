"""Bounded cache planning retains only missing-range endpoints."""

import pytest
from vfsi_fsspec._caching import _Nfs4MMapCache


class CountingSet(set):
    def __init__(self, values):
        super().__init__(values)
        self.lookups = 0

    def __contains__(self, value):
        self.lookups += 1
        return super().__contains__(value)


@pytest.mark.parametrize("end", [5, 8])
@pytest.mark.parametrize("multi", [False, True])
def test_mmap_fetch_checks_each_block_once_and_preserves_gaps(tmp_path, end, multi):
    payload = b"abcdefgh"
    backing = tmp_path / "blocks"
    backing.write_bytes(payload)
    blocks = CountingSet({0, 2})
    requests = []
    multi_requests = []

    def fetch(start, stop):
        requests.append((start, stop))
        return payload[start:stop]

    def fetch_many(ranges):
        multi_requests.append(list(ranges))
        return [fetch(start, stop) for start, stop in ranges]

    cache = _Nfs4MMapCache(
        2,
        fetch,
        len(payload),
        str(backing),
        blocks,
    )
    # Older supported fsspec releases lack this constructor keyword. Exercise
    # our optional multi-range path without requiring a newer base constructor.
    cache.multi_fetcher = fetch_many if multi else None
    try:
        assert cache._fetch(0, end) == payload[:end]
        requested = (end + 1) // 2
        assert blocks.lookups == requested
        assert cache.hit_count == 2
        expected_ranges = [(2, 4)] if end == 5 else [(2, 4), (6, 8)]
        assert requests == expected_ranges
        assert multi_requests == (
            [expected_ranges] if multi and len(expected_ranges) > 1 else []
        )
        assert cache.miss_count == len(expected_ranges)
        assert cache.total_requested_bytes == 2 * len(expected_ranges)
        assert blocks == set(range(requested))
        assert cache._fetch(0, end) == payload[:end]
        assert requests == expected_ranges
        assert blocks.lookups == 2 * requested
    finally:
        cache.close()


def test_mmap_missing_run_preserves_partial_final_block_and_counters(tmp_path):
    payload = b"abcdefgh"
    backing = tmp_path / "tail"
    backing.write_bytes(payload)
    requests = []

    def fetch(start, end):
        requests.append((start, end))
        return payload[start:end]

    cache = _Nfs4MMapCache(3, fetch, len(payload), str(backing), {0})
    try:
        assert cache._fetch(1, None) == payload[1:]
        assert requests == [(3, 8)]
        assert cache.blocks == {0, 1, 2}
        assert cache.hit_count == 1 and cache.miss_count == 2
        assert cache.total_requested_bytes == 5
    finally:
        cache.close()


def test_bounded_fetch_counts_clipped_misses_without_filling_blocks(tmp_path):
    payload = b"abcdefghijkl"
    backing = tmp_path / "bounded"
    backing.write_bytes(payload)
    requests = []

    def fetch(start, end):
        requests.append((start, end))
        return payload[start:end]

    cache = _Nfs4MMapCache(4, fetch, len(payload), str(backing), {1})
    try:
        assert cache._fetch(3, 9, max_bytes=6) == payload[3:9]
        assert requests == [(3, 4), (8, 9)]
        assert cache.blocks == {1}
        assert cache.hit_count == 1 and cache.miss_count == 2
        assert cache.total_requested_bytes == 2
    finally:
        cache.close()


@pytest.mark.parametrize("limit", [None, 7])
def test_sparse_partial_failure_keeps_cached_island(tmp_path, limit):
    payload = b"abcdefghijkl"
    backing = tmp_path / "sparse"
    backing.write_bytes(payload)
    blocks = {1}

    def fetch_many(ranges):
        first, second = ranges
        yield payload[slice(*first)]
        error = OSError("injected failure")
        error.read_offset = second[0]
        error.read_prefix = payload[second[0] : second[0] + 2]
        raise error

    cache = _Nfs4MMapCache(4, None, len(payload), str(backing), blocks)
    cache.multi_fetcher = fetch_many
    try:
        with pytest.raises(OSError) as caught:
            cache._fetch(3, 10, max_bytes=limit)
        assert caught.value.read_offset == 3
        assert caught.value.read_prefix == b"defghij"
        assert blocks == {1}
    finally:
        cache.close()


def test_sparse_backing_failure_preserves_remote_error_and_contiguous_prefix(tmp_path):
    class BrokenBacking:
        def __getitem__(self, key):
            assert key == slice(4, 8)
            raise OSError("damaged local block")

    def fetch_many(ranges):
        yield b"abcd"
        error = TimeoutError("remote read")
        error.failure_state = "unknown"
        error.read_offset = 8
        error.read_prefix = b"i"
        error.read_eof = True
        raise error

    cache = _Nfs4MMapCache(4, None, 12, str(tmp_path / "blocks"), {1})
    backing = cache.cache
    cache.cache = BrokenBacking()
    cache.multi_fetcher = fetch_many
    try:
        with pytest.raises(TimeoutError) as caught:
            cache._fetch(0, 12)
        assert str(caught.value.__cause__) == "damaged local block"
        assert caught.value.failure_state == "unknown"
        assert caught.value.read_prefix == b"abcd"
        assert caught.value.read_offset == 0
        assert not caught.value.read_eof
    finally:
        cache.cache = backing
        cache.close()
