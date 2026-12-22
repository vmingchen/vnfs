"""Instance-local counters. Never retain arguments, names, errors or credentials."""

import os
from threading import RLock

from vfsi_fsspec._fs import _is_uncertain_mutation

_MUTATIONS = frozenset(
    """write write_positioned pwrite pwritev appendv pwrite_many append_many
    write_many truncate ftruncate touch chmod mkdir ensure_dir symlink hardlink
    truncate_many mkdir_many remove_many _remove_many_typed rename_many copy_many
    cp_recursive rm""".split()
)


class Slot:
    def __init__(self):
        self.pid = os.getpid()
        self.lock = RLock()
        self.native = None
        self.features = {}
        self.replacements = 0
        self.attempts = 0
        self.uncertain = 0

    def replacing(self):
        if self.pid == os.getpid():
            with self.lock:
                self.attempts += 1

    def prepare(self, client):
        if self.pid != os.getpid():
            self.__init__()
        limit = client.max_reads_per_compound()
        features = dict(
            minor_version=client.minor_version(),
            server_copy_at_connect=client.server_copy_enabled(),
            max_reads_per_compound=None if limit >= 2**32 - 1 else limit,
        )
        return client._enable_metrics(self.native), features

    def publish(self, candidate):
        metrics, features = candidate
        with self.lock:
            self.replacements += self.native is not None
            self.native = metrics
            self.features = features

    def call(self, name, target, args, kwargs):
        if name == "open":
            mutating = args[1].startswith(("w", "a", "x"))
        elif name == "open_many":
            mutating = any(mode.startswith(("w", "a", "x")) for mode in args[1])
        else:
            mutating = name in _MUTATIONS
        if not mutating:
            return target(*args, **kwargs)
        try:
            result = target(*args, **kwargs)
        except OSError as exc:
            self._record((exc,))
            raise
        if name in ("pwritev", "appendv"):
            self._record(result)
        elif isinstance(result, tuple) and result and isinstance(result[-1], dict):
            self._record(result[-1].values())
        return result

    def _record(self, outcomes):
        if any(
            isinstance(item, OSError)
            and getattr(item, "failure_state", None) in (None, "unknown")
            and _is_uncertain_mutation(item)
            for item in outcomes
        ):
            with self.lock:
                self.uncertain += 1

    def read(self):
        with self.lock:
            counts = self.native.snapshot()
            counts.update(
                replacement_attempts=self.attempts,
                session_replacements=self.replacements,
                uncertain_mutations=self.uncertain,
            )
            return counts, self.features.copy()


class Metrics:
    def __init__(self):
        self.slots = []
        self.reset()

    def reset(self):
        self.lock = RLock()
        self.hits = self.misses = 0

    def add_slot(self):
        slot = Slot()
        self.slots.append(slot)
        return slot

    def listing(self, hit):
        with self.lock:
            if hit:
                self.hits += 1
            else:
                self.misses += 1


def snapshot(fs, *, detailed):
    pool, metrics = fs._client, fs._metrics
    with pool._lock:
        inherited = pool._pid != os.getpid()
        count = len(pool._clients)
        closing = len(pool._closing_clients)
        handles = len(pool._fds)
    # A monitoring thread must not wait behind an in-flight call.
    busy = 0
    for lock in pool._client_locks[:count]:
        if lock.acquire(False):
            lock.release()
        else:
            busy += 1
    result = dict(
        metrics_enabled=metrics is not None,
        pool_size=fs.connection_pool_size,
        sessions=count if not inherited else 0,
        busy_sessions=busy,
        open_handles=handles if not inherited else 0,
        closing_sessions=closing if not inherited else 0,
        closed=count == 0 and closing == 0,
    )
    if detailed:
        result.update(
            inherited=inherited,
            pool_saturated=bool(count and busy == count),
            listing_cache=bool(fs.dircache.use_listings_cache),
            read_only=bool(fs.read_only),
            slots=[],
        )
    if metrics is None or inherited:
        return result
    with metrics.lock:
        result.update(listing_hits=metrics.hits, listing_misses=metrics.misses)
    for slot in metrics.slots:
        counts, features = slot.read()
        for key, value in counts.items():
            if key == "max_operations":
                result[key] = max(result.get(key, 0), value)
            else:
                result[key] = result.get(key, 0) + value
        if detailed:
            result["slots"].append({**features, **counts})
    calls = result["rpc_calls"]
    result["compounds"] = calls
    result["operations_per_rpc"] = result["operations"] / calls if calls else None
    return result
