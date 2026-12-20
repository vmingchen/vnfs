"""Deferred cleanup must revalidate ownership after acquiring a session lock."""

import errno
import threading
from concurrent.futures import ThreadPoolExecutor
from types import SimpleNamespace

import pytest
from vfsi_fsspec import _fs
from vfsi_fsspec._fs import _ClientPool


def test_reconnect_survives_dead_session_but_explicit_shutdown_reports_errors():
    class Native:
        def shutdown(self):
            raise ConnectionError("connection lost during cleanup")

        def open(self, path, mode):
            return 17

    pool = _ClientPool(SimpleNamespace(NfsClient=Native), (), size=1)
    old = pool.open("/file", "rb")
    pool.reconnect()
    assert not pool.descriptor_valid(old)
    assert pool.open("/file", "rb") != old
    with pytest.raises(ConnectionError, match="connection lost"):
        pool.shutdown()
    pool.shutdown()


@pytest.mark.parametrize("kind", [None, "auth", "invalid_reply"])
def test_reconnect_reports_nonrecoverable_cleanup_errors(kind):
    failure = OSError(errno.ENOSPC, "delayed write failed")
    if kind is not None:
        failure = ConnectionError("protocol error")
        failure.transport_kind = kind

    class Native:
        def shutdown(self):
            raise failure

    pool = _ClientPool(SimpleNamespace(NfsClient=Native), (), size=1)
    with pytest.raises(OSError) as error:
        pool.reconnect()
    assert error.value is failure
    with pytest.raises(OSError):
        pool.shutdown()


def test_shutdown_retries_session_retirement_interrupted_by_reconnect():
    natives = []
    cancellation = KeyboardInterrupt("interrupted retiring previous session")

    class Native:
        def __init__(self):
            self.shutdowns = 0
            self.released = False
            natives.append(self)

        def open(self, path, mode):
            return 17

        def shutdown(self):
            self.shutdowns += 1
            if self is natives[0] and self.shutdowns == 1:
                raise cancellation
            self.released = True

    pool = _ClientPool(SimpleNamespace(NfsClient=Native), (), size=1)
    token = pool.open("/file", "rb")
    with pytest.raises(KeyboardInterrupt) as caught:
        pool.reconnect()
    assert caught.value is cancellation
    assert not pool.descriptor_valid(token)
    assert pool.open("/file", "rb") != token

    pool.shutdown()
    pool.shutdown()
    assert [native.shutdowns for native in natives] == [2, 1]
    assert all(native.released for native in natives)


@pytest.mark.parametrize("method", ["open", "open_many", "open_many_independent"])
def test_open_result_cannot_be_registered_on_a_reentrant_replacement(method):
    natives = []
    replacement_tokens = []

    class Native:
        def __init__(self):
            self.closes = []
            self.retired = False
            natives.append(self)

        def open(self, path, mode):
            if self is natives[0]:
                pool._reconnect_client(0)
            return 17

        def open_many(self, paths, modes):
            return [self.open(paths[0], modes[0])]

        def close_many(self, fds):
            self.closes.extend(fds)

        def shutdown(self):
            self.retired = True
            if self is natives[0]:
                replacement_tokens.append(pool.open("/replacement", "rb"))

    pool = _ClientPool(SimpleNamespace(NfsClient=Native), ())
    try:
        with pytest.raises(OSError) as caught:
            if method == "open":
                pool.open("/old", "rb")
            else:
                getattr(pool, method)(["/old"], ["rb"])
        assert caught.value.errno == errno.ESTALE
        assert natives[0].retired
        assert len(replacement_tokens) == len(pool._fds) == 1
        assert pool.descriptor_valid(replacement_tokens[0])
        assert not pool._deferred_close
        assert not natives[1].closes
        pool.close_many(replacement_tokens)
        assert natives[1].closes == [17]
    finally:
        pool.shutdown()


@pytest.mark.parametrize(
    ("method", "args"),
    [
        ("open", ("/old", "wb")),
        ("open_many", (["/old"], ["wb"])),
        ("open_many_independent", (["/old"], ["rb"])),
        ("_open_read_many_with_attrs", (["/old"],)),
        ("pread", (1, 0)),
        ("pwrite", (b"x", 0)),
        ("close", ()),
        ("preadv", ([0], [1])),
        ("pwritev", ([0], [b"x"])),
        ("close_many", ()),
        ("deferred", ()),
    ],
)
def test_reentrant_reconnect_during_method_lookup_cannot_redirect_dispatch(
    method, args
):
    natives = []
    replacements = []
    dispatch = {"deferred": "close_many", "open_many_independent": "open"}.get(
        method, method
    )

    class Native:
        def __init__(self):
            natives.append(self)
            self.calls = []

        def __getattr__(self, name):
            if name != dispatch:
                raise AttributeError(name)
            if self is natives[0] and not replacements:
                # Simulate a signal handler between resolution and dispatch.
                pool.reconnect()
                replacements.append(pool._register(0, 17, pool._clients[0]._session))

            def operation(*args, **kwargs):
                self.calls.append(name)
                if name == "_open_read_many_with_attrs":
                    return [17], [{}]
                return [17] if name == "open_many" else 17

            return operation

        def shutdown(self):
            pass

    pool = _ClientPool(SimpleNamespace(NfsClient=Native), ())
    try:
        if "open" not in method:
            token = pool._register(0, 17, pool._clients[0]._session)
            args = ([token] if method.endswith(("v", "many")) else token, *args)
        if method == "deferred":
            pool.defer_close_many([token])
            pool._retry_deferred_closes()
        else:
            with pytest.raises(_fs._RetiredDescriptorError):
                getattr(pool, method)(*args)
        assert len(natives) == 2
        assert not any(native.calls for native in natives)
        assert list(pool._fds) == replacements
        assert pool.descriptor_valid(replacements[0])
        assert not pool._deferred_close
    finally:
        pool.shutdown()


def test_reentrant_reconnect_during_path_lookup_uses_current_session():
    natives = []

    class Native:
        def __init__(self):
            natives.append(self)
            self.retired = False

        @property
        def stat(self):
            if self is natives[0]:
                pool.reconnect()

            def lookup(path):
                assert not self.retired
                return self

            return lookup

        def shutdown(self):
            self.retired = True

    pool = _ClientPool(SimpleNamespace(NfsClient=Native), ())
    try:
        assert pool.stat("/file") is natives[1]
        assert natives[0].retired
    finally:
        pool.shutdown()


def test_interrupted_reconnect_prune_cannot_reuse_old_descriptor(monkeypatch):
    natives = []
    cancellation = KeyboardInterrupt("interrupted pruning retired tokens")

    class Native:
        def __init__(self):
            self.closes = []
            natives.append(self)

        def open(self, path, mode):
            return 17

        def close_many(self, fds):
            self.closes.extend(fds)

        def shutdown(self):
            pass

    pool = _ClientPool(SimpleNamespace(NfsClient=Native), (), size=1)
    old = pool.open("/old", "rb")
    pool.defer_close_many([old])
    generation = pool.generation
    lock = pool._lock

    class InterruptedLock:
        acquisitions = 0

        def __enter__(self):
            self.acquisitions += 1
            if self.acquisitions == 2:
                raise cancellation
            return lock.__enter__()

        def __exit__(self, *args):
            return lock.__exit__(*args)

    try:
        with monkeypatch.context() as patch:
            patch.setattr(pool, "_lock", InterruptedLock())
            with pytest.raises(KeyboardInterrupt) as caught:
                pool._reconnect_client(0)
        assert caught.value is cancellation
        assert len(natives) == 2
        assert pool.generation == generation + 1

        new = pool.open("/new", "rb")
        assert not natives[1].closes
        assert not pool.descriptor_valid(old)
        assert pool.descriptor_valid(new)
        with pytest.raises(OSError) as rejected:
            pool.close_many([old])
        assert rejected.value.errno == errno.EBADF
        assert rejected.value.index == 0
        assert not natives[1].closes
        assert not pool._deferred_close
    finally:
        pool.shutdown()


def test_failed_reconnect_state_allocation_releases_the_candidate(monkeypatch):
    natives = []

    class Native:
        def __init__(self):
            self.released = False
            natives.append(self)

        def open(self, path, mode):
            return 17

        def shutdown(self):
            self.released = True

    pool = _ClientPool(SimpleNamespace(NfsClient=Native), (), size=1)
    try:
        token = pool.open("/file", "rb")

        def fail_allocation(*args):
            raise MemoryError("replacement state allocation failed")

        monkeypatch.setattr(_fs, "_NativeSession", fail_allocation)
        with pytest.raises(MemoryError, match="replacement state allocation failed"):
            pool.reconnect()
        assert [native.released for native in natives] == [False, True]
        assert pool.descriptor_valid(token)
    finally:
        pool.shutdown()


def test_failed_session_identity_probe_releases_the_partial_pool():
    natives = []
    failure = OSError(errno.EIO, "identity probe failed")

    class Native:
        def __init__(self):
            self.shutdowns = 0
            natives.append(self)

        def _nfs_server_identity(self):
            if len(natives) == 2:
                raise failure
            return (b"scope", b"owner")

        def shutdown(self):
            self.shutdowns += 1

    with pytest.raises(OSError) as caught:
        _ClientPool(SimpleNamespace(NfsClient=Native), (), size=2)
    assert caught.value is failure
    assert [native.shutdowns for native in natives] == [1, 1]


@pytest.mark.parametrize("action", ["shutdown", "retire_all", "retire_first"])
def test_deferred_cleanup_revalidates_tokens_after_waiting_for_owner(action):
    class Native:
        def __init__(self):
            self.closes = []
            self.shutdowns = 0

        def close_many(self, fds, *, _deferred=False):
            self.closes.append(list(fds))

        def shutdown(self):
            self.shutdowns += 1

    pool = _ClientPool(SimpleNamespace(NfsClient=Native), (), size=1)
    native = pool._clients[0]._native
    tokens = [pool._register(0, fd, pool._clients[0]._session) for fd in [11, 12]]
    pool.defer_close_many(tokens)
    lock = pool._client_locks[0]
    waiting = threading.Event()
    owner = threading.get_ident()

    class ObservedLock:
        def __enter__(self):
            if threading.get_ident() != owner:
                waiting.set()
            return lock.__enter__()

        def __exit__(self, *args):
            return lock.__exit__(*args)

    pool._client_locks[0] = ObservedLock()
    try:
        with ThreadPoolExecutor(max_workers=1) as executor:
            with lock:
                cleanup = executor.submit(pool._retry_deferred_closes)
                assert waiting.wait(5), "cleanup did not reach the owner lock"
                if action == "shutdown":
                    pool.shutdown()
                else:
                    pool._discard_tokens(
                        tokens if action == "retire_all" else tokens[:1]
                    )
            cleanup.result(timeout=5)
        assert native.closes == ([[12]] if action == "retire_first" else [])
        assert not pool._fds
        assert not pool._deferred_close
        if action == "shutdown":
            assert pool.closed
            assert native.shutdowns == 1
    finally:
        pool.shutdown()


@pytest.mark.parametrize(
    ("method", "args"),
    [
        ("open", ("/file", "wb")),
        ("open_many", (["/file"], ["wb"])),
        ("remove", ("/file",)),
    ],
)
def test_waiting_path_operations_reject_shutdown_before_dispatch(method, args):
    class Native:
        def __init__(self):
            self.calls = []

        def open(self, *args):
            self.calls.append("open")
            return 1

        def open_many(self, *args):
            self.calls.append("open_many")
            return [1]

        def remove(self, *args):
            self.calls.append("remove")

        def shutdown(self):
            self.calls.append("shutdown")

    pool = _ClientPool(SimpleNamespace(NfsClient=Native), (), size=1)
    native = pool._clients[0]._native
    lock = pool._client_locks[0]
    waiting = threading.Event()
    retiring = threading.Event()
    retire = threading.Event()

    class ObservedLock:
        def __enter__(self):
            if pool.closed:
                retiring.set()
                assert retire.wait(5)
            else:
                waiting.set()
            return lock.__enter__()

        def __exit__(self, *args):
            return lock.__exit__(*args)

    pool._client_locks[0] = ObservedLock()
    with ThreadPoolExecutor(max_workers=2) as executor:
        try:
            with lock:
                operation = executor.submit(getattr(pool, method), *args)
                assert waiting.wait(5)
                shutdown = executor.submit(pool.shutdown)
                assert retiring.wait(5)
            with pytest.raises(ValueError, match="filesystem is closed"):
                operation.result(timeout=5)
            assert not native.calls
        finally:
            retire.set()
        shutdown.result(timeout=5)
    assert native.calls == ["shutdown"]


def test_post_fork_recovery_cannot_discard_locks_used_by_shutdown(monkeypatch):
    from vfsi_fsspec import _fs as engine

    class Native:
        abandoned = False

        def _abandon_after_fork(self):
            self.abandoned = True

    class PausedLock:
        def __init__(self):
            self.waiting = threading.Event()
            self.proceed = threading.Event()

        def __enter__(self):
            self.waiting.set()
            assert self.proceed.wait(5)

        def __exit__(self, *args):
            pass

    pool = _ClientPool(SimpleNamespace(NfsClient=Native), (), size=1)
    native = pool._clients[0]._native
    child_pid = pool._pid + 1
    monkeypatch.setattr(engine.os, "getpid", lambda: child_pid)
    recovery = PausedLock()
    retirement = PausedLock()
    pool._reconnect_lock = recovery
    pool._client_locks[0] = retirement
    with ThreadPoolExecutor(max_workers=2) as executor:
        try:
            ready = executor.submit(pool.ensure_ready)
            assert recovery.waiting.wait(5)
            shutdown = executor.submit(pool.shutdown)
            assert retirement.waiting.wait(5)
            recovery.proceed.set()
            with pytest.raises(ValueError, match="filesystem is closed"):
                ready.result(timeout=5)
            assert pool._client_locks == [retirement]
        finally:
            recovery.proceed.set()
            retirement.proceed.set()
        shutdown.result(timeout=5)
    assert native.abandoned


@pytest.mark.parametrize(
    "boundary", ["collection", "submission", "published_submission"]
)
@pytest.mark.parametrize("close_fails", [False, True])
def test_cancelled_independent_opens_close_or_defer_all_successes(
    monkeypatch, boundary, close_fails
):
    import vfsi_fsspec._fs as module

    class Native:
        def __init__(self):
            self.opens = []
            self.closes = []

        def open(self, path, mode):
            self.opens.append(path)
            return len(self.opens)

        def close_many(self, fds):
            self.closes.extend(fds)
            if close_fails:
                raise OSError("injected close failure")

        def shutdown(self):
            pass

    pool = _ClientPool(SimpleNamespace(NfsClient=Native), (), size=2)
    natives = [client._native for client in pool._clients]
    cancelled = KeyboardInterrupt("cancel parallel opens")

    def interrupted_collection(futures):
        for future in futures:
            future.result()
        raise cancelled
        yield  # Keep cancellation at iterator advancement, not construction.

    class InterruptedExecutor(ThreadPoolExecutor):
        def submit(self, fn, index):
            if boundary == "published_submission":
                super().submit(fn, index)
                raise cancelled
            if index == 1:
                raise cancelled
            return super().submit(fn, index)

    if boundary == "collection":
        monkeypatch.setattr(module, "as_completed", interrupted_collection)
    else:
        monkeypatch.setattr(module, "ThreadPoolExecutor", InterruptedExecutor)
    try:
        with pytest.raises(KeyboardInterrupt) as caught:
            pool.open_many_independent(["a", "b"], ["rb", "rb"])
        assert caught.value is cancelled
        count = 2 if boundary == "collection" else 1
        assert sum(len(native.opens) for native in natives) == count
        assert sum(len(native.closes) for native in natives) == count
        assert len(pool._fds) == (count if close_fails else 0)
        assert len(pool._deferred_close) == (count if close_fails else 0)
    finally:
        pool.shutdown()


@pytest.mark.parametrize("close_fails", [False, True])
def test_interrupted_executor_shutdown_defers_late_open_success(
    monkeypatch, close_fails
):
    import vfsi_fsspec._fs as module

    started = threading.Event()
    release = threading.Event()
    executors = []
    cancelled = KeyboardInterrupt("interrupted worker join")

    class Native:
        def __init__(self):
            self.opens = 0
            self.closes = []
            self.close_fails = close_fails

        def open(self, path, mode):
            self.opens += 1
            started.set()
            assert release.wait(5), "test did not release the pending open"
            return 11

        def close_many(self, fds):
            self.closes.append(list(fds))
            if self.close_fails:
                raise OSError("injected close failure")

        def shutdown(self):
            pass

    class InterruptedShutdown(ThreadPoolExecutor):
        def __init__(self, *args, **kwargs):
            super().__init__(*args, **kwargs)
            self.interrupted = False
            executors.append(self)

        def submit(self, fn, index):
            if index == 1:
                raise RuntimeError("injected submission failure")
            return super().submit(fn, index)

        def shutdown(self, *args, **kwargs):
            if not self.interrupted:
                self.interrupted = True
                assert started.wait(5), "worker did not start"
                # Real ThreadPoolExecutor.join is interruptible by SIGINT.
                # Inject that boundary without signalling the pytest process.
                raise cancelled
            return super().shutdown(*args, **kwargs)

    pool = _ClientPool(SimpleNamespace(NfsClient=Native), (), size=1)
    native = pool._clients[0]._native
    monkeypatch.setattr(module, "ThreadPoolExecutor", InterruptedShutdown)
    try:
        with pytest.raises(KeyboardInterrupt) as caught:
            pool.open_many_independent(["first", "unsent"], ["rb", "rb"])
        assert caught.value is cancelled
        assert not pool._fds
        release.set()
        executors[0].shutdown(wait=True)
        assert native.opens == 1, "cancellation must not replay any open"
        assert not native.closes
        assert len(pool._fds) == len(pool._deferred_close) == 1
        pool._retry_deferred_closes()
        assert native.closes == [[11]]
        assert len(pool._fds) == len(pool._deferred_close) == int(close_fails)
        if close_fails:
            native.close_fails = False
            pool._retry_deferred_closes()
            assert native.closes == [[11], [11]]
            assert not pool._fds
            assert not pool._deferred_close
    finally:
        release.set()
        for executor in executors:
            executor.shutdown(wait=True)
        pool.shutdown()


def test_shutdown_before_parallel_open_worker_reports_closed_pool(monkeypatch):
    import vfsi_fsspec._fs as module

    class Native:
        def open(self, path, mode):
            pytest.fail("worker opened a file after shutdown")

        def shutdown(self):
            pass

    pool = _ClientPool(SimpleNamespace(NfsClient=Native), (), size=1)

    class ShutdownBeforeSubmit(ThreadPoolExecutor):
        def submit(self, fn, *args, **kwargs):
            pool.shutdown()
            return super().submit(fn, *args, **kwargs)

    monkeypatch.setattr(module, "ThreadPoolExecutor", ShutdownBeforeSubmit)
    try:
        with pytest.raises(ValueError, match="filesystem is closed"):
            pool.open_many_independent(["/file"], ["rb"])
        assert not pool._fds
        assert not pool._deferred_close
    finally:
        pool.shutdown()


@pytest.mark.parametrize("error_type", [KeyboardInterrupt, SystemExit])
@pytest.mark.parametrize("operation", ["open", "open_many", "open_many_independent"])
@pytest.mark.parametrize("boundary", ["close", "reconnect"])
def test_deferred_cleanup_cancellation_prevents_new_opens(
    monkeypatch, error_type, operation, boundary
):
    cancelled = error_type("cancel deferred cleanup")

    class Native:
        def __init__(self):
            self.opens = []
            self.closes = []
            self.fail = True

        def open(self, path, mode):
            self.opens.append((path, mode))
            return 12

        def open_many(self, paths, modes):
            self.opens.extend(zip(paths, modes))
            return [12] * len(paths)

        def close_many(self, fds):
            self.closes.append(list(fds))
            if self.fail:
                if boundary == "close":
                    raise cancelled
                raise ConnectionResetError("retry connection")

        def shutdown(self):
            pass

    pool = _ClientPool(SimpleNamespace(NfsClient=Native), (), size=1)
    native = pool._clients[0]._native
    token = pool._register(0, 11, pool._clients[0]._session)
    pool.defer_close_many([token])
    if boundary == "reconnect":

        def reconnect(owner):
            raise cancelled

        monkeypatch.setattr(pool, "_reconnect_client", reconnect)
    args = ("/victim", "wb") if operation == "open" else (["/victim"], ["wb"])
    try:
        with pytest.raises(error_type) as caught:
            getattr(pool, operation)(*args)
        assert caught.value is cancelled
        assert not native.opens
        assert native.closes == [[11]]
        assert set(pool._fds) == pool._deferred_close == {token}
        native.fail = False
        pool._retry_deferred_closes()
        assert native.closes == [[11], [11]]
        assert not pool._fds
        assert not pool._deferred_close
    finally:
        pool.shutdown()


def test_ordinary_deferred_close_failure_still_allows_new_opens():
    class Native:
        def __init__(self):
            self.opens = []

        def close_many(self, fds):
            raise PermissionError("deferred close unavailable")

        def open(self, path, mode):
            self.opens.append((path, mode))
            return 12

        def shutdown(self):
            pass

    pool = _ClientPool(SimpleNamespace(NfsClient=Native), (), size=1)
    native = pool._clients[0]._native
    token = pool._register(0, 11, pool._clients[0]._session)
    pool.defer_close_many([token])
    try:
        opened = pool.open("/allowed", "wb")
        assert native.opens == [("/allowed", "wb")]
        assert pool._deferred_close == {token}
        assert set(pool._fds) == {token, opened}
    finally:
        pool.shutdown()


def test_fork_hook_tracks_only_live_pools_and_resets_all_child_locks():
    import os
    import subprocess
    import sys

    if not hasattr(os, "fork") or not hasattr(os, "register_at_fork"):
        pytest.skip("requires POSIX fork hooks")
    code = """
import gc
import os
import weakref
from types import SimpleNamespace

callbacks = []
register = os.register_at_fork
def record_registration(**kwargs):
    hook = kwargs.get("after_in_child")
    if getattr(hook, "__module__", None) == "vfsi_fsspec._fs":
        callbacks.append(weakref.ref(hook))
    register(**kwargs)
os.register_at_fork = record_registration
from vfsi_fsspec._fs import _ClientPool

class Native:
    def shutdown(self):
        pass

def pool():
    return _ClientPool(SimpleNamespace(NfsClient=Native), (), size=2)

retired = []
for _ in range(32):
    client = pool()
    retired.append(weakref.ref(client))
    client.shutdown()
    del client
gc.collect()
assert all(ref() is None for ref in retired)
parents = [pool(), pool()]
assert len(callbacks) == 1
locks = [(pool._lock, pool._reconnect_lock, pool._client_locks) for pool in parents]
pid = os.fork()
if pid == 0:
    try:
        for pool, (lock, reconnect, clients) in zip(parents, locks):
            assert pool._lock is not lock
            assert pool._reconnect_lock is not reconnect
            assert len(pool._client_locks) == len(clients)
            assert all(a is not b for a, b in zip(pool._client_locks, clients))
    except BaseException:
        os._exit(1)
    os._exit(0)
_, status = os.waitpid(pid, 0)
assert status == 0, status
for pool, (lock, reconnect, clients) in zip(parents, locks):
    assert pool._lock is lock
    assert pool._reconnect_lock is reconnect
    assert pool._client_locks is clients
    pool.shutdown()
"""
    subprocess.run([sys.executable, "-c", code], check=True, timeout=10)


def test_setup_close_skips_retired_owner_and_closes_healthy_sibling(monkeypatch):
    class Native:
        def __init__(self):
            self.closes = []

        def close_many(self, fds):
            self.closes.append(list(fds))

        def shutdown(self):
            pass

    pool = _ClientPool(SimpleNamespace(NfsClient=Native), (), size=2)
    try:
        natives = [client._native for client in pool._clients]
        tokens = [
            pool._register(owner, 11, pool._clients[owner]._session)
            for owner in range(2)
        ]
        snapshot = pool._tokens_by_owner

        def retire_first_after_snapshot(requested):
            result = snapshot(requested)
            if len(result) == 2:
                pool._reconnect_client(0)
            return result

        monkeypatch.setattr(pool, "_tokens_by_owner", retire_first_after_snapshot)
        assert pool._close_setup_handles(tokens, 2) is None
        assert natives[0].closes == []
        assert natives[1].closes == [[11]]
        assert not pool._fds
    finally:
        pool.shutdown()


def test_vector_close_retires_tokens_before_releasing_owner_lock():
    class Native:
        def __init__(self):
            self.closes = []

        def close_many(self, fds):
            self.closes.extend(fds)

        def shutdown(self):
            pass

    pool = _ClientPool(SimpleNamespace(NfsClient=Native), (), size=1)
    native = pool._clients[0]._native
    token = pool._register(0, 11, pool._clients[0]._session)
    lock = pool._client_locks[0]

    class CheckRetirement:
        def __enter__(self):
            return lock.__enter__()

        def __exit__(self, *args):
            try:
                if native.closes:
                    assert not pool.descriptor_valid(token)
            finally:
                lock.__exit__(*args)

    pool._client_locks[0] = CheckRetirement()
    try:
        pool.close_many([token])
        assert native.closes == [11]
    finally:
        pool._client_locks[0] = lock
        pool.shutdown()


def test_vector_revalidation_reports_index_without_dispatch():
    class Native:
        def fstat_many(self, fds):
            pytest.fail("retired descriptor reached the native client")

        def shutdown(self):
            pass

    pool = _ClientPool(SimpleNamespace(NfsClient=Native), (), size=1)
    tokens = [pool._register(0, fd, pool._clients[0]._session) for fd in (11, 12)]
    lock = pool._client_locks[0]

    class RetireBeforeAcquiring:
        def __enter__(self):
            pool._discard_tokens(tokens[1:])
            return lock.__enter__()

        def __exit__(self, *args):
            return lock.__exit__(*args)

    pool._client_locks[0] = RetireBeforeAcquiring()
    try:
        with pytest.raises(OSError) as raised:
            pool.fstat_many(tokens)
        assert raised.value.errno == errno.EBADF
        assert raised.value.index == 1
        assert pool.descriptor_valid(tokens[0])
    finally:
        pool.shutdown()


def test_stale_reconnect_does_not_replace_a_recovered_session(monkeypatch):
    class Native:
        def open(self, path, mode):
            return 11

        def shutdown(self):
            pass

    pool = _ClientPool(SimpleNamespace(NfsClient=Native), (), size=1)
    stale = pool.open("/reader", "rb")
    snapshot = pool._tokens_by_owner
    live = []

    def retire_after_snapshot(tokens):
        owned = snapshot(tokens)
        if not live:
            pool._reconnect_client(0)
            live.append(pool.open("/replacement-session-reader", "rb"))
        return owned

    monkeypatch.setattr(pool, "_tokens_by_owner", retire_after_snapshot)
    try:
        pool.reconnect_descriptor(stale)
        pool.reconnect_descriptor(stale)
        assert pool.generation == 1
        assert len(live) == 1 and pool.descriptor_valid(live[0])
    finally:
        pool.shutdown()


@pytest.mark.parametrize("interrupt_after", [False, True])
@pytest.mark.parametrize("vector", [False, True])
def test_cancelled_registration_preserves_nested_open(
    monkeypatch, interrupt_after, vector
):
    class Native:
        def __init__(self):
            self.opened = {}
            self.serial = 0

        def open(self, path, mode):
            self.serial += 1
            self.opened[self.serial] = path
            return self.serial

        def open_many(self, paths, modes):
            return [self.open(path, mode) for path, mode in zip(paths, modes)]

        def close_many(self, fds):
            for fd in fds:
                del self.opened[fd]

        def pread(self, fd, length, offset):
            return self.opened[fd].encode()[offset : offset + length]

        def shutdown(self):
            self.opened.clear()

    pool = _ClientPool(SimpleNamespace(NfsClient=Native), ())
    native = pool._clients[0]._native
    nested = []
    register = pool._register

    def interrupted_register(owner, fd, session, *args):
        if native.opened[fd] != "outer":
            return register(owner, fd, session, *args)
        if interrupt_after:
            register(owner, fd, session, *args)
        # A signal handler can use the same pool under both reentrant locks.
        nested.append(pool.open("nested", "rb"))
        raise KeyboardInterrupt("outer cancelled")

    monkeypatch.setattr(pool, "_register", interrupted_register)
    try:
        with pytest.raises(KeyboardInterrupt, match="outer cancelled"):
            if vector:
                pool.open_many(["first", "outer"], ["rb", "rb"])
            else:
                pool.open("outer", "rb")
        assert list(native.opened.values()) == ["nested"]
        assert list(pool._fds) == nested
        assert not pool._deferred_close
        later = pool.open("later", "rb")
        assert later != nested[0]
        assert pool.pread(nested[0], 10, 0) == b"nested"
        pool.close_many([nested[0], later])
        assert not native.opened
    finally:
        pool.shutdown()


@pytest.mark.parametrize("vector", [False, True])
@pytest.mark.parametrize("interrupt_at", ["allocate", "before", "after", "unlock"])
@pytest.mark.parametrize("close_fails_once", [False, True])
def test_cancelled_open_registration_reclaims_native_fds(
    monkeypatch, vector, interrupt_at, close_fails_once
):
    class Native:
        def __init__(self):
            self.opened = set()
            self.close_fails = close_fails_once

        def open(self, path, mode):
            self.opened.add(11)
            return 11

        def open_many(self, paths, modes):
            self.opened.update((11, 12))
            return [11, 12]

        def close_many(self, fds, *, _deferred=False):
            if self.close_fails:
                self.close_fails = False
                raise OSError("close interrupted")
            self.opened.difference_update(fds)

        def shutdown(self):
            self.opened.clear()

    pool = _ClientPool(SimpleNamespace(NfsClient=Native), ())
    native = pool._clients[0]._native
    cancelled = KeyboardInterrupt("registration interrupted")
    register = pool._register

    def interrupted_register(owner, fd, session, *args):
        if fd != (12 if vector else 11):
            return register(owner, fd, session, *args)
        if interrupt_at == "after":
            register(owner, fd, session, *args)
        raise cancelled

    if interrupt_at == "allocate":
        tokens = pool._fd_tokens

        class InterruptedTokens:
            def __iter__(self):
                return self

            def __next__(self):
                pool._fd_tokens = tokens
                next(tokens)
                raise cancelled

        monkeypatch.setattr(pool, "_fd_tokens", InterruptedTokens())
    elif interrupt_at == "unlock":
        lock = pool._lock

        class InterruptOnBatchUnlock:
            def __enter__(self):
                lock.acquire()

            def __exit__(self, *_):
                lock.release()
                if native.opened and not lock._is_owned():
                    pool._lock = lock
                    raise cancelled

        monkeypatch.setattr(pool, "_lock", InterruptOnBatchUnlock())
    else:
        monkeypatch.setattr(pool, "_register", interrupted_register)
    try:
        with pytest.raises(KeyboardInterrupt) as caught:
            if vector:
                pool.open_many(["a", "b"], ["rb", "rb"])
            else:
                pool.open("a", "rb")
        assert caught.value is cancelled
        if close_fails_once:
            assert isinstance(caught.value.__cause__, OSError)
            assert len(pool._deferred_close) == (2 if vector else 1)
            pool._retry_deferred_closes()
        assert not pool._fds
        assert not pool._deferred_close
        assert not native.opened
    finally:
        pool.shutdown()


@pytest.mark.parametrize("inherited", [False, True])
def test_reconnect_rejects_changed_nfs_identity_without_retiring_tokens(
    monkeypatch, inherited
):
    scopes = iter(
        ((b"scope", b"original"), (b"scope", b"replacement"), (b"scope", b"original"))
    )
    sessions = []

    class Native:
        def __init__(self):
            self.scope = next(scopes)
            self.shutdowns = 0
            self.abandons = 0
            sessions.append(self)

        def _nfs_server_identity(self):
            assert self is not sessions[0] or len(sessions) == 1
            return self.scope

        def shutdown(self):
            self.shutdowns += 1

        def _abandon_after_fork(self):
            self.abandons += 1

    pool = _ClientPool(SimpleNamespace(NfsClient=Native), ())
    token = pool._register(0, 11, pool._clients[0]._session)
    if inherited:
        monkeypatch.setattr("vfsi_fsspec._fs.os.getpid", lambda: pool._pid + 1)

    generation = pool.generation
    with pytest.raises(OSError) as caught:
        pool.reconnect_descriptor(token)
    assert caught.value.errno == errno.ESTALE
    assert pool._clients[0]._native is sessions[0]
    assert pool.generation == generation
    assert pool.descriptor_valid(token)
    assert (sessions[0].shutdowns, sessions[0].abandons) == (0, 0)
    assert sessions[1].shutdowns == 1

    pool.reconnect_descriptor(token)
    assert pool._clients[0]._native is sessions[2]
    assert pool.generation == generation + 1
    assert not pool.descriptor_valid(token)
    assert (sessions[0].shutdowns, sessions[0].abandons) == (
        (0, 1) if inherited else (1, 0)
    )
    pool.shutdown()


def test_pool_rejects_concurrent_sessions_with_different_nfs_identities():
    scopes = iter(((b"original", b"owner"), (b"replacement", b"owner")))
    sessions = []

    class Native:
        def __init__(self):
            self.scope = next(scopes)
            self.shutdowns = 0
            sessions.append(self)

        def _nfs_server_identity(self):
            return self.scope

        def shutdown(self):
            self.shutdowns += 1

    with pytest.raises(OSError) as caught:
        _ClientPool(SimpleNamespace(NfsClient=Native), (), size=2)
    assert caught.value.errno == errno.ESTALE
    assert [session.shutdowns for session in sessions] == [1, 1]


@pytest.mark.parametrize("operation", ["reconnect", "shutdown"])
@pytest.mark.parametrize("phase", ["candidate", "retirement"])
def test_reentrant_pool_transition_keeps_sole_session_owner(operation, phase):
    natives = []
    callbacks = []
    replacement_tokens = []
    timeout = TimeoutError("native metadata timed out during the transition")

    class Native:
        def stat(self, path):
            raise timeout

        def __init__(self):
            self.shutdowns = 0
            self.closes = []
            natives.append(self)

        def _reenter(self):
            if callbacks:
                return
            callbacks.append(self)
            try:
                getattr(pool, operation)()
            except RuntimeError as error:
                assert str(error) == "reentrant NFS session transition"
            with pytest.raises(TimeoutError) as failure:
                pool.stat("/unavailable")
            assert failure.value is timeout
            # Ordinary I/O remains allowed while a live session is published.
            replacement_tokens.append(pool.open("/during-transition", "rb"))

        def _nfs_server_identity(self):
            if self is not natives[0] and phase == "candidate":
                self._reenter()
            return "server"

        def open(self, path, mode):
            assert self.shutdowns == 0
            return 17

        def close_many(self, descriptors):
            self.closes.extend(descriptors)

        def shutdown(self):
            self.shutdowns += 1
            if self is natives[0] and phase == "retirement":
                self._reenter()

    pool = _ClientPool(SimpleNamespace(NfsClient=Native), (), size=1)
    try:
        pool.reconnect()
        assert not pool.closed
        assert pool.generation == 1
        assert len(natives) == 2
        assert [native.shutdowns for native in natives] == [1, 0]
        assert len(replacement_tokens) == 1
        if phase == "candidate":
            assert not pool.descriptor_valid(replacement_tokens[0])
        else:
            assert pool.descriptor_valid(replacement_tokens[0])
            pool.close_many(replacement_tokens)
            assert natives[1].closes == [17]
    finally:
        pool.shutdown()
    assert [native.shutdowns for native in natives] == [1, 1]
