"""Real-server RPC proxy for deterministic I/O outcome conformance.

Only armed mutations are altered. Session negotiation, OPEN, real effects
and cleanup use the actual server. The proxy never retries an operation.
"""

import socket
import struct
import threading

if not __debug__:
    raise RuntimeError("run without Python optimization to enable checks")

SEQUENCE, PUTFH, GETATTR, GETFH, READ, WRITE = 53, 22, 9, 10, 25, 38
COMMIT, LOOKUP, LOOKUPP, PUTROOTFH, REMOVE, RENAME, RESTOREFH, SAVEFH, COPY = (
    5,
    15,
    16,
    24,
    28,
    29,
    31,
    32,
    60,
)
MUTATIONS = {
    WRITE: "WRITE",
    COMMIT: "COMMIT",
    REMOVE: "REMOVE",
    RENAME: "RENAME",
    COPY: "COPY",
}
UNCACHED, NOSPC = 10068, 28


def word(data, offset):
    return struct.unpack_from(">I", data, offset)[0]


def words(*values):
    return struct.pack(">" + "I" * len(values), *values)


def padded(size):
    return (size + 3) & ~3


def receive(stream):
    def exact(size):
        data = bytearray()
        while len(data) < size:
            part = stream.recv(size - len(data))
            if not part:
                raise EOFError
            data.extend(part)
        return bytes(data)

    data = bytearray()
    while True:
        marker = word(exact(4), 0)
        size = marker & 0x7FFFFFFF
        if size > 32 * 1024 * 1024 or len(data) + size > 32 * 1024 * 1024:
            raise ValueError("RPC record exceeds fixture budget")
        data.extend(exact(size))
        if marker >> 31:
            return bytes(data)


def send(stream, data):
    stream.sendall(words(0x80000000 | len(data)) + data)


def operation_offset(request):
    at = 24
    for _ in range(2):
        at += 8 + padded(word(request, at + 4))
    return at + 4 + padded(word(request, at)) + 8


def operations(request):
    at = operation_offset(request)
    result = []
    while at < len(request):
        start = at
        code = word(request, at)
        if code == SEQUENCE:
            at += 36
        elif code in (PUTFH, LOOKUP, REMOVE):
            at += 8 + padded(word(request, at + 4))
        elif code == GETATTR:
            at += 8 + 4 * word(request, at + 4)
        elif code == RENAME:
            at += 8 + padded(word(request, at + 4))
            at += 4 + padded(word(request, at))
        elif code == COMMIT:
            at += 16
        elif code == COPY and word(request, at + 68) == 0:
            # Two stateids, three u64s, two booleans and no source servers.
            at += 72
        elif code in (GETFH, LOOKUPP, PUTROOTFH, RESTOREFH, SAVEFH):
            at += 4
        elif code == READ:
            at += 32
        elif code == WRITE:
            at += 36 + padded(word(request, at + 32))
        else:
            # Setup/cleanup compounds contain other operations; never modify
            # those. Armed test I/O must contain only the supported operations.
            break
        if at > len(request):
            raise ValueError("truncated operation")
        result.append((code, start, at))
    return result


def successful_results(request, reply):
    """Validate the complete AUTH_SYS reply before claiming a mutation ran."""
    ops = operations(request)
    if reply[:28] != request[:4] + words(1, 0, 0, 0, 0, 0):
        raise ValueError("RPC or NFS error or mismatched XID")
    at = 32 + padded(word(reply, 28))
    if not (
        len(ops) == word(request, operation_offset(request) - 4) == word(reply, at)
    ):
        raise ValueError("incomplete compound")
    at += 4
    results = []
    for code, start, _ in ops:
        if reply[at : at + 8] != words(code, 0):
            raise ValueError("missing or failed operation")
        at += 8
        if code == SEQUENCE and reply[at : at + 24] != request[start + 4 : start + 28]:
            raise ValueError("wrong sequence")
        if code == COPY and (word(reply, at) != 0 or word(reply, at + 28) != 1):
            raise ValueError("expected synchronous COPY")
        # COPY can already be UNSTABLE or DATA_SYNC. A FILE_SYNC WRITE must
        # be stable before the fixture intentionally weakens its reply.
        if code == COPY and word(reply, at + 12) > 2:
            raise ValueError("invalid COPY stability")
        if code == WRITE:
            if word(reply, at + 4) != 2:
                raise ValueError("expected FILE_SYNC WRITE stability")
            # A real server may accept only a prefix of a large request.
            requested = word(request, start + 32)
            count = word(reply, at)
            if word(request, start + 28) != 2 or not (
                min(requested, 1) <= count <= requested
            ):
                raise ValueError(
                    f"unexpected FILE_SYNC WRITE result {count}/{requested}"
                )
        if code in MUTATIONS:
            results.append((code, at))
        at += {
            SEQUENCE: 36,
            WRITE: 16,
            COMMIT: 8,
            REMOVE: 20,
            RENAME: 40,
            COPY: 32,
        }.get(code, 0)
    if at != len(reply):
        raise ValueError("invalid mutation result length")
    return results


def alter_result(request, reply, action):
    results = successful_results(request, reply)
    if action not in ("unstable", "verifier"):
        return reply
    [(code, at)] = results
    modified = bytearray(reply)
    if action == "verifier":
        assert code == COMMIT
        modified[at] ^= 1
    else:
        # Only COPY can trigger a subsequent COMMIT. A weaker-than-requested
        # WRITE completion must instead make the client reject the result.
        assert code in (COPY, WRITE)
        stable = at + (12 if code == COPY else 4)
        modified[stable : stable + 4] = words(0)
    return bytes(modified)


def shorten(request, limit):
    result = bytearray()
    prior = 0
    shortened = False
    for code, start, end in operations(request):
        if code == WRITE and not shortened:
            size = min(limit, word(request, start + 32))
            result.extend(request[prior : start + 32])
            result.extend(words(size))
            result.extend(request[start + 36 : start + 36 + size])
            result.extend(bytes(padded(size) - size))
            prior = end
            shortened = True
    result.extend(request[prior:])
    assert shortened
    return bytes(result)


def failure_reply(request, status):
    ops = operations(request)
    assert ops[0][0] == SEQUENCE
    sequence = request[ops[0][1] + 4 : ops[0][1] + 28]
    # Stop at the first PUTFH for uncached replies, at WRITE for a definite
    # no-space result. All preceding SEQUENCE/PUTFH results are successful.
    result = words(SEQUENCE, 0) + sequence + words(0, 0, 0)
    count = 1
    for code, _, _ in ops[1:]:
        count += 1
        if (status == UNCACHED and code == PUTFH) or code == WRITE:
            result += words(code, status)
            break
        assert code == PUTFH, code
        result += words(code, 0)
    else:
        raise AssertionError("no failure target")
    return request[:4] + words(1, 0, 0, 0, 0, status, 0, count) + result


SCENARIO_OUTCOMES = {
    "uncached": [("unknown", 0), ("not_attempted", 0)],
    "lost": [("unknown", 0), ("not_attempted", 0)],
    "short": [("success", 16), ("not_attempted", 0)],
    "prefix": [("failed", 4), ("not_attempted", 0)],
    "later": [("unknown", 0), ("not_attempted", 0), ("not_attempted", 0)],
    "uncached-later": [("unknown", 0), ("success", 1), ("not_attempted", 0)],
}


def fault_action(mode, wave):
    if wave == 1:
        return {
            "disconnect": "disconnect",
            "lost": "lost",
            "unstable": "unstable",
            "verifier": "verifier",
            "later": "lost",
            "uncached": "uncached",
            "uncached-later": "uncached",
            "short": "short",
            "prefix": "short",
        }[mode]
    return "failed" if mode == "prefix" and wave == 2 else None


class NfsOutcomeProxy:
    def __init__(self, upstream):
        self.upstream = upstream
        self.listener = socket.create_server(("127.0.0.1", 0))
        self.listener.settimeout(0.2)
        self.endpoint = "%s:%s" % self.listener.getsockname()
        self.lock = threading.Lock()
        self.stop = threading.Event()
        self.sockets = []
        self.workers = []
        self.mode = None
        self.writes = []
        self.mutations = []
        self.target = WRITE
        self.waves = 0
        self.errors = []
        self.thread = threading.Thread(target=self._accept)
        self.thread.start()

    def arm(self, mode, target=WRITE):
        assert target in (WRITE, COMMIT, REMOVE, RENAME)
        if target == COMMIT:
            assert mode in ("lost", "verifier")
        elif target == WRITE:
            assert mode in SCENARIO_OUTCOMES or mode in ("disconnect", "unstable")
        else:
            assert mode == "lost"
        with self.lock:
            assert self.mode is None
            self.target = target
            self.mode = mode

    def _record(self, request):
        ops = [
            (code, start) for code, start, _ in operations(request) if code in MUTATIONS
        ]
        if not self.mode or not ops:
            return None
        codes = [code for code, _ in ops]
        if WRITE in codes:
            self.writes.append(
                [
                    {
                        "offset": struct.unpack_from(">Q", request, start + 20)[0],
                        "bytes": word(request, start + 32),
                    }
                    for code, start in ops
                    if code == WRITE
                ]
            )
        action = None
        if self.target in codes:
            self.waves += 1
            action = fault_action(self.mode, self.waves)
        elif self.target == COMMIT and COPY in codes:
            action = "unstable"
        event = dict(operations=[MUTATIONS[code] for code in codes], action=action)
        self.mutations.append(event)
        return event

    def _accept(self):
        while not self.stop.is_set():
            try:
                client, _ = self.listener.accept()
            except socket.timeout:
                continue
            except OSError:
                break
            worker = threading.Thread(target=self._serve, args=(client,))
            self.workers.append(worker)
            worker.start()

    def observe_reply(self, request, reply):
        """Optional evidence hook for unmodified server replies."""

    def _serve(self, client):
        try:
            with client, socket.create_connection(self.upstream, timeout=10) as server:
                client.settimeout(20)
                server.settimeout(20)
                with self.lock:
                    self.sockets.extend((client, server))
                while not self.stop.is_set():
                    request = receive(client)
                    with self.lock:
                        event = self._record(request)
                    action = event and event["action"]
                    if action == "disconnect":
                        # Received from the client, never sent upstream. The
                        # client cannot tell this apart from a lost reply.
                        event["forwarded"] = False
                        return
                    forwarded = (
                        shorten(request, 4 if action == "short" else 0)
                        if action in ("short", "failed")
                        else request
                    )
                    send(server, forwarded)
                    reply = receive(server)
                    self.observe_reply(forwarded, reply)
                    if action:
                        reply = alter_result(forwarded, reply, action)
                        event["server_success"] = True
                    if action == "lost":
                        # The server executed it; the caller cannot know that.
                        return
                    if action in ("uncached", "failed"):
                        reply = failure_reply(
                            request, UNCACHED if action == "uncached" else NOSPC
                        )
                    send(client, reply)
        except (EOFError, ConnectionResetError, BrokenPipeError):
            pass
        except Exception as error:
            if not self.stop.is_set():
                self.errors.append(repr(error))

    def close(self):
        self.stop.set()
        self.listener.close()
        with self.lock:
            for stream in self.sockets:
                try:
                    stream.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass
        self.thread.join(5)
        for worker in self.workers:
            worker.join(5)
            assert not worker.is_alive(), "proxy worker did not exit"
        assert not self.thread.is_alive()
        assert not self.errors, self.errors
