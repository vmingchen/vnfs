"""Exercise COPY grants, synchronous transfers and async callbacks."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from io import BytesIO
from itertools import count
from pathlib import Path
import select
import socket
import struct
import subprocess
import tempfile
import sys
import time

from locking import LOCKED, READ_LOCK, WRITE_LOCK, close_file, lock, transact
from replay import CREATE_SESSION, EXCHANGE_ID, GETFH, LOOKUP, OPEN, PUTFH, PUTROOTFH, SAVEFH
from replay import Client, check, expect_op, opaque, read_words, words

BIND, DESTROY_SESSION, COPY, OFFLOAD_CANCEL, OFFLOAD_STATUS = 41, 44, 60, 66, 67
CB_SEQUENCE, CB_OFFLOAD = 11, 15
CALLBACK_PROGRAM = 0x40000001
IO, ISDIR, INVAL, BAD_STATEID, OPENMODE, BACK_CHAN_BUSY = 5, 21, 22, 10025, 10038, 10057
STALE, NOTSUPP, DELAY, RESOURCE, OFFLOAD_NO_REQS = 70, 10004, 10008, 10018, 10094
REP_TOO_BIG_TO_CACHE, OFFLOAD_DENIED = 10067, 10091
CURRENT_STATEID = words(1) + bytes(12)


def read_opaque(stream):
    (size,) = read_words(stream, 1)
    value = stream.read(size)
    check(len(value) == size, "truncated opaque value")
    stream.read(-size % 4)
    return value


def read_record(stream):
    payload = bytearray()
    while True:
        (marker,) = read_words(stream, 1)
        length = marker & 0x7FFFFFFF
        fragment = stream.read(length)
        check(len(fragment) == length, "truncated callback fragment")
        payload += fragment
        if marker & 0x80000000:
            return BytesIO(payload)


class BackchannelClient(Client):
    backchannel_down = False

    def __init__(self, conn, stream, minor=2, *, complete=True, owner=b"vnfs-copy-backchannel",
                 deferred=False):
        self.backchannel_down = deferred
        self.owner = owner
        self.conn = conn
        self.stream = stream
        self.minor = minor
        self.xids = count(1)
        self.sequence = 0
        self.sequence_flags = 0
        self.callback_sequence = 0

        exchange = words(EXCHANGE_ID) + bytes(8) + opaque(owner) + words(0, 0, 0)
        reply = self.send(self.compound(exchange), 1)
        expect_op(reply, EXCHANGE_ID)
        self.client_id = reply.read(8)
        (create_sequence,) = read_words(reply, 1)
        channel = words(0, 65536, 65536, 4096, 12, 1, 0)
        flags = 0 if deferred else 2
        create = words(CREATE_SESSION) + self.client_id + words(create_sequence, flags)
        create += channel + channel + words(CALLBACK_PROGRAM, 1, 0)
        xid = self.queue(conn, self.compound(create))
        reply = self.receive(stream, xid, 1)
        expect_op(reply, CREATE_SESSION)
        self.session = reply.read(16)
        check(read_words(reply, 2) == (create_sequence, flags),
              "CREATE_SESSION negotiated the wrong backchannel flags")
        self.slots = read_words(reply, 7)[5]
        check(read_words(reply, 7)[5] == 1, "unexpected callback slot count")
        if complete:
            expect_op(self.call(words(58, 0)), 58)

    def forechannel(self):
        client = Client(self.minor, owner=self.owner, complete=False)
        check(client.client_id == self.client_id and client.session != self.session,
              "expected another session for the same client ID")
        client.backchannel_down = False
        return client

    def rebind(self, conn, stream):
        request = self.compound(words(BIND) + self.session + words(2, 0))
        for _ in range(600):
            xid = self.queue(conn, request)
            response = read_record(stream)
            check(read_words(response, 6) == (xid, 1, 0, 0, 0, 0), "BIND RPC failed")
            (status,) = read_words(response, 1)
            read_opaque(response)
            check(read_words(response, 3) == (1, BIND, status), "wrong BIND reply")
            if status == BACK_CHAN_BUSY:
                time.sleep(0.01)
                continue
            check(status == 0, f"backchannel rebind failed with {status}")
            check(response.read(16) == self.session, "BIND returned the wrong session")
            check(read_words(response, 2) == (2, 0), "BIND did not establish a new backchannel")
            self.stream.close()
            self.conn.close()
            self.conn, self.stream = conn, stream
            self.backchannel_down = False
            return
        raise AssertionError("previous callback did not release its slot")

    def read_callback(self, expected_stateid, expected_fh, copy_sequence, status, count, *,
                      referring_session=None, replay=False, reply_status=0):
        if not replay:
            self.callback_sequence += 1
        reply = read_record(self.stream)
        (xid,) = read_words(reply, 1)
        check(read_words(reply, 5) == (0, 2, CALLBACK_PROGRAM, 1, 1), "invalid callback RPC header")
        check(read_words(reply, 4) == (0, 0, 0, 0), "unexpected callback authentication")
        check(read_opaque(reply) == b"", "unexpected callback tag")
        check(read_words(reply, 4) == (2, 0, 2, CB_SEQUENCE), "invalid callback compound")
        check(reply.read(16) == self.session, "wrong callback session")
        seq = self.callback_sequence
        check(read_words(reply, 5) == (seq, 0, 0, 1, 1), "wrong callback sequence or slot limits")
        expected_session = self.session if referring_session is None else referring_session
        check(reply.read(16) == expected_session, "wrong referring call session")
        check(read_words(reply, 3) == (1, copy_sequence, 0), "callback did not reference the original COPY")
        check(read_words(reply, 1) == (CB_OFFLOAD,), "missing CB_OFFLOAD")
        check(read_opaque(reply) == expected_fh, "callback returned the wrong destination handle")
        check(reply.read(16) == expected_stateid, "callback returned the wrong offload stateid")
        check(read_words(reply, 1) == (status,), "callback returned the wrong completion status")
        if status == 0:
            check(read_words(reply, 1) == (0,), "completion returned a second callback stateid")
        check(struct.unpack("!Q", reply.read(8))[0] == count, "callback returned the wrong byte count")
        if status == 0:
            check(read_words(reply, 1) == (2,), "completion was not committed")
            check(len(reply.read(8)) == 8, "missing callback write verifier")
        check(reply.read() == b"", "unexpected callback payload")

        response = words(xid, 1, 0, 0, 0, 0, reply_status) + opaque(b"")
        response += words(2, CB_SEQUENCE, 0) + self.session
        response += words(seq, 0, 0, 0, CB_OFFLOAD, reply_status)
        return words(0x80000000 | len(response)) + response


def destroy_callback_session(owner):
    with socket.create_connection(("127.0.0.1", 12049), timeout=5) as conn, conn.makefile("rb") as stream:
        bind = owner.compound(words(BIND) + owner.session + words(1, 0))
        expect_op(owner.receive(stream, owner.queue(conn, bind), 1), BIND)
        destroy = owner.compound(words(DESTROY_SESSION) + owner.session)
        deadline = time.monotonic() + 8
        while True:
            reply = owner.receive(stream, owner.queue(conn, destroy), 1,
                                   expected_status=(0, BACK_CHAN_BUSY))
            outcome = read_words(reply, 2)
            if outcome == (DESTROY_SESSION, 0):
                break
            check(outcome == (DESTROY_SESSION, BACK_CHAN_BUSY) and time.monotonic() < deadline,
                  "original COPY callback session could not be destroyed")
            time.sleep(0.05)

def opened(client, name, *, access=3, deny=0, want=0):
    args = words(OPEN, 0, access | want, deny) + client.client_id + opaque(b"copy-open") + words(0, 0) + opaque(name)
    reply = client.call(words(PUTROOTFH), args, words(GETFH))
    expect_op(reply, PUTROOTFH)
    expect_op(reply, OPEN)
    state = reply.read(16)
    reply.read(24)
    (attrs,) = read_words(reply, 1)
    reply.read(attrs * 4)
    (kind,) = read_words(reply, 1)
    check(kind == want >> 8, "OPEN returned the wrong delegation type")
    if kind:
        state = reply.read(16)
        check(read_words(reply, 1) == (0,), "delegation returned an immediate recall")
        if kind == 2:
            check(read_words(reply, 1) == (1,), "expected write delegation size limit")
            reply.read(8)
        read_words(reply, 3)
        check(read_opaque(reply) == b"OWNER@", "unexpected delegation ACE")
    expect_op(reply, GETFH)
    return state, read_opaque(reply)


def check_copy_ranges(client, export):
    contents = b"thirteen bytes"
    src = export / "copy-range-source"
    dst = export / "copy-range-target"
    symlink = export / "copy-range-symlink"
    src.write_bytes(contents)
    dst.write_bytes(b"keep")
    symlink.symlink_to(src.name)

    source_state, source_fh = opened(client, src.name.encode(), access=1)
    dest_state, dest_fh = opened(client, dst.name.encode())
    source = (words(PUTFH) + opaque(source_fh),)
    target = (words(PUTFH) + opaque(dest_fh),)
    root = (words(PUTROOTFH),)
    link = (*root, words(LOOKUP) + opaque(symlink.name.encode()))

    def copy(source_offset, dest_offset, count, *, origin=source, destination=target,
             status=0, copied=0, sync=1):
        args = words(COPY) + source_state + dest_state
        args += struct.pack("!QQQIII", source_offset, dest_offset, count, 1, sync, 0)
        reply = transact(client, *origin, words(SAVEFH), *destination, args, status=status)
        check(read_words(reply, 2) == (COPY, status), "COPY returned the wrong range or file type status")
        if status == 0:
            check(struct.unpack("!IQI", reply.read(16)) == (0, copied, 2),
                  "COPY returned an incorrect synchronous count")
            check(len(reply.read(8)) == 8 and read_words(reply, 2) == (1, 1),
                  "COPY returned an invalid verifier or requirements")
        check(reply.read() == b"", "unexpected COPY range reply fields")

    size = len(contents)
    for origin, destination, status in ((root, target, ISDIR), (source, root, ISDIR),
                                        (link, target, INVAL), (source, link, INVAL)):
        copy(0, 0, 1, origin=origin, destination=destination, status=status)
    copy(size - 1, 10, 2, status=INVAL)
    copy(size + 1, 10, 1, status=INVAL)
    copy(size, 10, 0)
    copy(size + 1, 10, 0, sync=0)
    check(dst.read_bytes() == b"keep", "invalid or zero-byte COPY changed the destination")
    check(not select.select([client.conn], [], [], 0)[0], "zero-byte COPY sent a callback")
    copy(size - 2, 10, 0, copied=2)
    check(dst.read_bytes() == b"keep" + bytes(6) + contents[-2:], "COPY did not extend the destination")
    close_file(client, source_fh, source_state)
    close_file(client, dest_fh, dest_state)
    for path in (src, dst, symlink):
        path.unlink()


def check_copy_stateids(client, export):
    source_name = b"data"
    source_data = (export / source_name.decode()).read_bytes()
    dest_name = b"copy-stateids"
    destination = export / dest_name.decode()
    destination.write_bytes(bytes(64))

    source_open, source_fh = opened(client, source_name)
    dest_open, dest_fh = opened(client, dest_name)
    source_lock = lock(client, source_fh, source_open, kind=READ_LOCK)
    dest_lock = lock(client, dest_fh, dest_open, kind=WRITE_LOCK)
    source = words(PUTFH) + opaque(source_fh)
    target = words(PUTFH) + opaque(dest_fh)

    def copy(src, dst, offset, *, status=0, caller=client):
        args = words(COPY) + src + dst + struct.pack("!QQQIII", offset, offset, 8, 1, 1, 0)
        reply = transact(caller, source, words(SAVEFH), target, args, status=status)
        if status:
            check(read_words(reply, 2) == (COPY, status), "COPY returned the wrong stateid error")
            return
        expect_op(reply, COPY)
        check(read_words(reply, 4) == (0, 0, 8, 2), "COPY returned incorrect synchronous progress")
        check(len(reply.read(8)) == 8, "missing COPY write verifier")
        check(read_words(reply, 2) == (1, 1) and reply.read() == b"", "invalid COPY requirements")
        check(destination.read_bytes()[offset:offset + 8] == source_data[offset:offset + 8],
              "COPY returned correct progress but wrote incorrect contents")

    anon = bytes(16)
    copy(source_lock, dest_lock, 0)
    copy(anon, dest_lock, 8)
    copy(source_lock, anon, 16)
    outsider = Client(2, owner=b"other-copy-client")
    copy(source_lock, anon, 24, status=BAD_STATEID, caller=outsider)
    write_only, _ = opened(outsider, source_name, access=2)
    read_only, _ = opened(outsider, dest_name, access=1)
    copy(write_only, anon, 24, status=OPENMODE, caller=outsider)
    copy(anon, read_only, 24, status=OPENMODE, caller=outsider)
    close_file(outsider, source_fh, write_only)
    close_file(outsider, dest_fh, read_only)
    close_file(client, source_fh, source_open)
    close_file(client, dest_fh, dest_open)

    denied, _ = opened(outsider, dest_name, access=1, deny=2)
    copy(anon, anon, 24, status=LOCKED)
    check(destination.read_bytes()[24:32] == bytes(8), "failed COPY modified the destination")
    close_file(outsider, dest_fh, denied)

    source_deleg, _ = opened(client, source_name, access=1, want=0x100)
    dest_deleg, _ = opened(client, dest_name, want=0x200)
    copy(source_deleg, dest_deleg, 24)
    copy(source_deleg, dest_deleg, 32)
    destination.unlink()


def check_unlinked_copy(client, export):
    source = export / "unlinked-copy-source"
    destination = export / "unlinked-copy-destination"
    source.write_bytes(b"0123456789")
    destination.write_bytes(b"old")
    source_state, source_fh = opened(client, source.name.encode())
    dest_state, dest_fh = opened(client, destination.name.encode())
    origin = words(PUTFH) + opaque(source_fh)
    target = words(PUTFH) + opaque(dest_fh)
    for path in (source, destination):
        path.unlink()
        path.write_bytes(b"replacement")
    anon = bytes(16)

    def attributes(size, links):
        mask = words(2, 1 << 4, 1 << 3)  # SIZE and NUMLINKS
        reply = transact(client, target, words(9) + mask)
        expect_op(reply, 9)
        check(reply.read() == mask + opaque(struct.pack("!QI", size, links)),
              "COPY left stale destination attributes")

    def copy(offset, *, src=anon, dst=anon, to=target, synchronous=True, status=0):
        request = words(COPY) + src + dst
        request += struct.pack("!QQQIII", 0, offset, 3, 1, int(synchronous), 0)
        reply = transact(client, origin, words(SAVEFH), to, request, status=status)
        check(read_words(reply, 2) == (COPY, status), "unexpected COPY status")
        return reply

    attributes(3, 1)
    check(copy(3, status=OFFLOAD_NO_REQS).read() == words(0, 0), "wrong injected COPY reply")
    attributes(3, 1)

    def async_copy(offset, expected, count):
        reply = copy(offset, synchronous=False)
        check(read_words(reply, 1) == (1,), "expected an asynchronous COPY")
        state = reply.read(16)
        check(reply.read(12) == bytes(12) and len(reply.read(8)) == 8
              and reply.read() == words(1, 0), "unexpected async COPY admission")
        callback = client.read_callback(state, dest_fh, client.sequence, expected, count)
        completion = transact(client, target, words(OFFLOAD_STATUS) + state)
        expect_op(completion, OFFLOAD_STATUS)
        check(completion.read() == struct.pack("!QII", count, 1, expected),
              "COPY callback and status disagreed")
        client.conn.sendall(callback)

    async_copy(3, IO, 0)
    attributes(3, 1)
    async_copy(3, 0, 3)
    attributes(6, 0)
    size = 6
    for src, dst in ((source_state, dest_state), (anon, dest_state), (source_state, anon), (anon, anon)):
        reply = copy(size, src=src, dst=dst)
        check(reply.read(16) == struct.pack("!IQI", 0, 3, 2)
              and len(reply.read(8)) == 8 and reply.read() == words(1, 1),
              "unexpected synchronous COPY reply")
        size += 3
        attributes(size, 0)

    reply = transact(client, target, words(25) + dest_state + struct.pack("!QI", 0, size))
    expect_op(reply, 25)
    check(read_words(reply, 1) == (1,) and read_opaque(reply) == b"old" + b"012" * 5,
          "COPY wrote incorrect data to the unlinked destination")
    cold = export / "unlinked-copy-cold"
    cold.write_bytes(b"unopened")
    reply = transact(client, words(PUTROOTFH), words(LOOKUP) + opaque(cold.name.encode()), words(GETFH))
    expect_op(reply, GETFH)
    cold_fh = read_opaque(reply)
    cold.unlink()
    cold_put = words(PUTFH) + opaque(cold_fh)
    check(not copy(0, to=cold_put, status=STALE).read(), "COPY returned data for a stale destination")
    reply = transact(client, cold_put, status=STALE)
    check(reply.read() == words(PUTFH, STALE), "COPY left a stale destination handle cached")
    close_file(client, dest_fh, dest_state)
    close_file(client, source_fh, source_state)
    reply = copy(size)
    check(reply.read(16) == struct.pack("!IQI", 0, 3, 2), "COPY lost cached endpoints after CLOSE")
    attributes(size + 3, 0)
    for path in (source, destination):
        check(path.read_bytes() == b"replacement", "COPY used a replacement inode")
        path.unlink()


def exercise(client, export, stack):
    data = (export / "data").read_bytes()
    destination = export / "offload-target"
    destination.write_bytes(b"")
    source_state, source_fh = opened(client, b"data")
    dest_state, dest_fh = opened(client, b"offload-target")
    source = words(PUTFH) + opaque(source_fh)
    target = words(PUTFH) + opaque(dest_fh)
    copy = words(COPY) + source_state + dest_state + struct.pack("!QQQIII", 0, 0, len(data), 1, 0, 0)

    def start_copy(*, cancel=False, caller=client):
        caller.sequence += 1
        seq = caller.sequence
        status = words(OFFLOAD_STATUS) + CURRENT_STATEID
        follow_up = (status, words(OFFLOAD_CANCEL) + CURRENT_STATEID) if cancel else (status,)
        request = caller.request(0, seq, source, words(SAVEFH), target, copy, *follow_up)
        reply = caller.send(request, 5 + len(follow_up))
        replayed = caller.send(request, 5 + len(follow_up))
        check(reply.getvalue()[4:] == replayed.getvalue()[4:], "COPY replay returned a second job")
        caller.expect_sequence(reply, 0, seq)
        expect_op(reply, PUTFH)
        expect_op(reply, SAVEFH)
        expect_op(reply, PUTFH)
        expect_op(reply, COPY)
        check(read_words(reply, 1) == (1,), "COPY did not return an offload stateid")
        state = reply.read(16)
        check(len(state) == 16 and state != bytes(16), "invalid offload stateid")
        check(struct.unpack("!QI", reply.read(12)) == (0, 0), "unexpected COPY admission progress")
        check(reply.read(8) == bytes(8), "COPY admission returned a nonzero write verifier")
        check(read_words(reply, 2) == (1, 0), "COPY was not consecutive and asynchronous")
        expect_op(reply, OFFLOAD_STATUS)
        check(struct.unpack("!QI", reply.read(12)) == (0, 0),
              "OFFLOAD_STATUS on the current stateid reported premature progress")
        if cancel:
            expect_op(reply, OFFLOAD_CANCEL)
        check(reply.read() == b"", "unexpected COPY reply tail")
        return state, seq

    def poll(state, count, completion):
        reply = transact(client, target, words(OFFLOAD_STATUS) + state)
        expect_op(reply, OFFLOAD_STATUS)
        check(struct.unpack("!QI", reply.read(12)) == (count, int(completion is not None)),
              "OFFLOAD_STATUS returned the wrong progress or completion flag")
        if completion is not None:
            check(read_words(reply, 1) == (completion,), "OFFLOAD_STATUS returned a different status")
        check(reply.read() == b"", "unexpected OFFLOAD_STATUS reply tail")

    fore = client.forechannel()
    rejected = transact(fore, source, words(SAVEFH), target, copy, status=OFFLOAD_NO_REQS)
    check(rejected.read() == words(COPY, OFFLOAD_NO_REQS, 0, 0),
          "COPY rejection omitted its consecutive and synchronous requirements")
    check(destination.read_bytes() == b"", "COPY rejection wrote to the destination")
    state, seq = start_copy(caller=fore)
    client.read_callback(state, dest_fh, seq, 0, len(data), referring_session=fore.session)
    destroy = transact(client, words(DESTROY_SESSION) + client.session, status=BACK_CHAN_BUSY)
    check(read_words(destroy, 2) == (DESTROY_SESSION, BACK_CHAN_BUSY),
          "DESTROY_SESSION discarded an in-flight callback slot")
    poll(state, len(data), 0)
    bad = transact(client, source, words(OFFLOAD_STATUS) + state, status=BAD_STATEID)
    check(read_words(bad, 2) == (OFFLOAD_STATUS, BAD_STATEID), "OFFLOAD_STATUS accepted a wrong handle")
    check(destination.read_bytes() == data, "completed COPY produced incorrect file contents")
    # Lose the outgoing callback reply and reconnect. The pending notification
    # must be retried at the original callback slot sequence.
    client.conn.shutdown(socket.SHUT_RDWR)
    old_state, old_seq = state, seq
    replacement = stack.enter_context(socket.create_connection(("127.0.0.1", 12049), timeout=5))
    client.rebind(replacement, stack.enter_context(replacement.makefile("rb")))

    replay_reply = client.read_callback(old_state, dest_fh, old_seq, 0, len(data),
                                        referring_session=fore.session, replay=True)
    client.conn.sendall(replay_reply)

    state, seq = start_copy()
    callback_reply = client.read_callback(state, dest_fh, seq, IO, 0)
    poll(state, 0, IO)
    client.conn.sendall(callback_reply)
    check(destination.read_bytes() == data, "faulted COPY changed the destination")
    destination.write_bytes(b"unchanged by cancellation")

    state, _ = start_copy(cancel=True)
    bad = transact(client, target, words(OFFLOAD_STATUS) + state, status=BAD_STATEID)
    check(read_words(bad, 2) == (OFFLOAD_STATUS, BAD_STATEID), "canceled offload remained active")
    check(not select.select([client.conn], [], [], 1.5)[0], "canceled offload sent a callback")
    check(destination.read_bytes() == b"unchanged by cancellation", "canceled COPY changed the destination")

    state, _ = start_copy()
    deadline = time.monotonic() + 5
    while True:
        reply = transact(client, target, words(OFFLOAD_STATUS) + state)
        expect_op(reply, OFFLOAD_STATUS)
        count, completed = struct.unpack("!QI", reply.read(12))
        if completed:
            check(count == len(data) and read_words(reply, 1) == (0,),
                  "suppressed callback changed COPY completion")
            break
        check(time.monotonic() < deadline, "COPY never completed with CB_OFFLOAD suppressed")
        time.sleep(0.01)
    check(destination.read_bytes() == data, "suppressed callback changed copied data")
    check(not select.select([client.conn], [], [], 0.1)[0], "faulted CB_OFFLOAD reached the client")

    state, seq = start_copy(caller=fore)
    client.read_callback(state, dest_fh, seq, 0, len(data), referring_session=fore.session)
    poll(state, len(data), 0)
    alternate_conn = stack.enter_context(socket.create_connection(("127.0.0.1", 12049), timeout=5))
    alternate = BackchannelClient(alternate_conn, stack.enter_context(alternate_conn.makefile("rb")),
                                  owner=client.owner, complete=False)
    check(alternate.client_id == client.client_id, "alternate backchannel belongs to another client")
    client.conn.shutdown(socket.SHUT_RDWR)

    destroy_callback_session(client)

    callback = alternate.read_callback(state, dest_fh, seq, 0, len(data), referring_session=fore.session)
    reply = transact(alternate, target, words(OFFLOAD_STATUS) + state)
    expect_op(reply, OFFLOAD_STATUS)
    check(reply.read() == struct.pack("!QII", len(data), 1, 0), "redirected completion lost COPY status")
    alternate.conn.sendall(callback)
    deadline = time.monotonic() + 5
    while True:
        # Poll with a fresh sequence number until the callback acknowledgement is processed.
        alternate.sequence += 1
        request = alternate.request(0, alternate.sequence, target, words(OFFLOAD_STATUS) + state)
        reply = alternate.send(request, 3, expected_status=(0, BAD_STATEID))
        alternate.expect_sequence(reply, 0, alternate.sequence)
        expect_op(reply, PUTFH)
        result = read_words(reply, 2)
        if result == (OFFLOAD_STATUS, BAD_STATEID):
            break
        check(result == (OFFLOAD_STATUS, 0) and time.monotonic() < deadline,
              "alternate callback acknowledgement did not release COPY state")
        time.sleep(0.01)


def check_callback_retries(client, export, stack):
    destination = export / "offload-retry-target"
    destination.write_bytes(b"")
    source_state, source_fh = opened(client, b"data", access=1)
    dest_state, dest_fh = opened(client, destination.name.encode())
    source = words(PUTFH) + opaque(source_fh)
    target = words(PUTFH) + opaque(dest_fh)
    copy = words(COPY) + source_state + dest_state + struct.pack("!QQQIII", 0, 0, 16, 1, 0, 0)

    def submit():
        reply = transact(client, source, words(SAVEFH), target, copy)
        expect_op(reply, COPY)
        check(read_words(reply, 1) == (1,), "COPY did not admit a background job")
        state = reply.read(16)
        check(reply.read() == words(0, 0, 0, 0, 0, 1, 0), "wrong asynchronous COPY result")
        return state, client.sequence

    def callback(state, seq, reply_status, *, replay=False):
        return client.read_callback(state, dest_fh, seq, 0, 16, replay=replay, reply_status=reply_status)

    def check_retired(state):
        deadline = time.monotonic() + 5
        while True:
            client.sequence += 1
            request = client.request(0, client.sequence, target, words(OFFLOAD_STATUS) + state)
            reply = client.send(request, 3, expected_status=(0, BAD_STATEID))
            client.expect_sequence(reply, 0, client.sequence)
            expect_op(reply, PUTFH)
            code, status = read_words(reply, 2)
            check(code == OFFLOAD_STATUS, "expected OFFLOAD_STATUS")
            if status == BAD_STATEID:
                check(reply.read() == b"", "retired offload returned a status payload")
                return
            check(reply.read() == struct.pack("!QII", 16, 1, 0),
                  "completed COPY changed while the callback was pending")
            check(time.monotonic() < deadline, "COPY state survived callback retirement")
            time.sleep(0.01)

    # DELAY consumes the slot sequence. Losing the next reply calls for
    # replay at that new sequence, without consuming another retry.
    state, seq = submit()
    client.conn.sendall(callback(state, seq, DELAY))
    callback(state, seq, RESOURCE)
    client.conn.shutdown(socket.SHUT_RDWR)
    replacement = stack.enter_context(socket.create_connection(("127.0.0.1", 12049), timeout=5))
    client.rebind(replacement, stack.enter_context(replacement.makefile("rb")))
    client.conn.sendall(callback(state, seq, RESOURCE, replay=True))
    client.conn.sendall(callback(state, seq, DELAY))
    check_retired(state)
    check(not select.select([client.conn], [], [], 0.1)[0], "CB_OFFLOAD reset its retry budget on rebind")

    state, seq = submit()
    first = callback(state, seq, DELAY)
    check(destination.stat().st_size == 16, "COPY completed without writing data")
    destination.write_bytes(b"changed while the notification was pending")
    client.conn.sendall(first)
    client.conn.sendall(callback(state, seq, RESOURCE))
    client.conn.sendall(callback(state, seq, 0))
    check_retired(state)
    check(destination.read_bytes() == b"changed while the notification was pending",
          "retrying CB_OFFLOAD ran the COPY again")

    close_file(client, source_fh, source_state)
    close_file(client, dest_fh, dest_state)
    destination.unlink()


def check_forechannel_copy(export, stack):
    client = Client(2, owner=b"copy-forechannel-only")
    destination = export / "copy-forechannel-target"
    destination.write_bytes(b"")
    expected = (export / "data").read_bytes()[:16]
    source_state, source_fh = opened(client, b"data", access=1)
    dest_state, dest_fh = opened(client, destination.name.encode())
    source = words(PUTFH) + opaque(source_fh)
    target = words(PUTFH) + opaque(dest_fh)
    copy = words(COPY) + source_state + dest_state + struct.pack("!QQQIII", 0, 0, 16, 1, 0, 0)

    # This cache can hold the synchronous reply, but not the offload stateid.
    small = Client(2, owner=b"copy-forechannel-only", complete=False, reply_limits=(512, 160))
    rejected = export / "copy-forechannel-no-room"
    rejected.write_bytes(b"unchanged")
    rejected_state, rejected_fh = opened(client, rejected.name.encode())
    rejected_args = words(COPY) + source_state + rejected_state + struct.pack("!QQQIII", 0, 0, 16, 1, 0, 0)
    reply = transact(small, source, words(SAVEFH), words(PUTFH) + opaque(rejected_fh),
                     rejected_args, status=REP_TOO_BIG_TO_CACHE)
    check(reply.read() == words(COPY, REP_TOO_BIG_TO_CACHE), "COPY admitted an unreportable offload")

    def submit(*, cancel=False):
        tail = [words(OFFLOAD_STATUS) + CURRENT_STATEID]
        if cancel:
            tail.append(words(OFFLOAD_CANCEL) + CURRENT_STATEID)
        reply = client.call(source, words(SAVEFH), target, copy, *tail)
        for operation in (PUTFH, SAVEFH, PUTFH, COPY):
            expect_op(reply, operation)
        check(read_words(reply, 1) == (1,), "forechannel-only COPY completed synchronously")
        state = reply.read(16)
        check(read_words(reply, 7) == (0, 0, 0, 0, 0, 1, 0), "wrong asynchronous COPY admission")
        expect_op(reply, OFFLOAD_STATUS)
        check(read_words(reply, 3) == (0, 0, 0), "forechannel-only COPY started before its compound finished")
        if cancel:
            expect_op(reply, OFFLOAD_CANCEL)
        check(reply.read() == b"", "unexpected COPY compound fields")
        return state, client.sequence

    state, _ = submit()
    deadline = time.monotonic() + 5
    while True:
        client.sequence += 1
        request = client.request(0, client.sequence, target, words(OFFLOAD_STATUS) + state)
        reply = client.send(request, 3, expected_status=(0, BAD_STATEID))
        client.expect_sequence(reply, 0, client.sequence)
        expect_op(reply, PUTFH)
        code, status = read_words(reply, 2)
        check(code == OFFLOAD_STATUS, "expected OFFLOAD_STATUS")
        if status == BAD_STATEID:
            check(reply.read() == b"", "retired offload returned status data")
            break
        check(time.monotonic() < deadline, "forechannel-only COPY state survived completion")
        time.sleep(0.01)
    check(destination.read_bytes() == expected, "forechannel-only COPY did not write the expected bytes")

    destination.write_bytes(b"")
    state, seq = submit()
    sock = stack.enter_context(socket.create_connection(("127.0.0.1", 12049), timeout=5))
    callback_client = BackchannelClient(sock, stack.enter_context(sock.makefile("rb")),
                                      complete=False, owner=b"copy-forechannel-only")
    check(callback_client.client_id == client.client_id, "backchannel belongs to another client")
    response = callback_client.read_callback(state, dest_fh, seq, 0, 16, referring_session=client.session)
    callback_client.conn.sendall(response)
    check(destination.read_bytes() == expected, "COPY changed after the late backchannel")

    client.backchannel_down = False
    canceled_contents = b"preserve canceled target"
    destination.write_bytes(canceled_contents)
    state, _ = submit(cancel=True)
    reply = transact(client, target, words(OFFLOAD_STATUS) + state, status=BAD_STATEID)
    check(reply.read() == words(OFFLOAD_STATUS, BAD_STATEID), "canceled COPY state survived")
    check(not select.select([callback_client.conn], [], [], 0.1)[0], "canceled COPY sent a callback")
    check(destination.read_bytes() == canceled_contents, "canceled COPY wrote to the destination")

    check(rejected.read_bytes() == b"unchanged", "reply-size rejection dispatched an offload")
    close_file(callback_client, rejected_fh, rejected_state)
    rejected.unlink()
    close_file(callback_client, source_fh, source_state)
    close_file(callback_client, dest_fh, dest_state)
    destination.unlink()


def check_copy_workers(client, export):
    source_data = (export / "data").read_bytes()
    destination = export / "copy-worker-target"
    initial = b"destination intact"
    destination.write_bytes(initial)
    source_state, source_fh = opened(client, b"data", access=1)
    dest_state, dest_fh = opened(client, destination.name.encode())
    source = words(PUTFH) + opaque(source_fh)
    target = words(PUTFH) + opaque(dest_fh)

    def copy(offset, count, *, synchronous):
        return words(COPY) + source_state + dest_state + struct.pack(
            "!QQQIII", offset, 0, count, 1, synchronous, 0)

    async_copy = copy(0, 16, synchronous=0)
    empty_copy = copy(len(source_data), 0, synchronous=0)
    sync_copy = copy(0, 16, synchronous=1)
    client.sequence += 1
    seq = client.sequence
    request = client.request(0, seq, source, words(SAVEFH), target, async_copy, empty_copy, sync_copy)
    reply = client.send(request, 7, expected_status=OFFLOAD_DENIED)
    replay = client.send(request, 7, expected_status=OFFLOAD_DENIED)
    check(reply.getvalue()[4:] == replay.getvalue()[4:], "saturated COPY compound replay differed")
    client.expect_sequence(reply, 0, seq)
    for op in (PUTFH, SAVEFH, PUTFH, COPY):
        expect_op(reply, op)
    check(read_words(reply, 1) == (1,), "first COPY was not admitted")
    admitted = reply.read(16)
    check(read_words(reply, 7) == (0, 0, 0, 0, 0, 1, 0), "wrong asynchronous admission")
    expect_op(reply, COPY)
    check(read_words(reply, 4) == (0, 0, 0, 2), "zero-byte COPY waited for a worker")
    check(len(reply.read(8)) == 8 and read_words(reply, 2) == (1, 1), "wrong empty COPY result")
    check(reply.read() == words(COPY, OFFLOAD_DENIED), "saturated COPY did not return OFFLOAD_DENIED")

    # The injected worker error must free its slot before the callback is acknowledged.
    callback = client.read_callback(admitted, dest_fh, seq, IO, 0)
    check(destination.read_bytes() == initial, "failed or rejected COPY wrote to the target")
    reply = transact(client, target, words(OFFLOAD_STATUS) + admitted)
    expect_op(reply, OFFLOAD_STATUS)
    check(reply.read() == struct.pack("!QII", 0, 1, IO), "failed COPY state was lost before acknowledgment")

    reply = transact(client, source, words(SAVEFH), target, sync_copy)
    expect_op(reply, COPY)
    check(read_words(reply, 4) == (0, 0, 16, 2), "finished worker still occupied COPY capacity")
    check(len(reply.read(8)) == 8 and reply.read() == words(1, 1), "wrong retried COPY result")
    check(destination.read_bytes() == source_data[:16] + initial[16:], "retried COPY wrote incorrect data")
    client.conn.sendall(callback)
    close_file(client, source_fh, source_state)
    close_file(client, dest_fh, dest_state)
    destination.unlink()


def check_short_copy(client, export):
    data = (export / "data").read_bytes()
    limit = 1024 * 1024
    offset = 37
    target_file = export / "copy-short-target"
    original = b"X" * (len(data) + offset + 1)
    target_file.write_bytes(original)
    src_state, src_fh = opened(client, b"data", access=1)
    dst_state, dst_fh = opened(client, target_file.name.encode())
    source = words(PUTFH) + opaque(src_fh)
    target = words(PUTFH) + opaque(dst_fh)

    def args(start, dest, count, synchronous):
        return words(COPY) + src_state + dst_state + struct.pack(
            "!QQQIII", start, dest, count, 1, synchronous, 0)

    def synchronous(start, dest, count, expected):
        reply = transact(client, source, words(SAVEFH), target, args(start, dest, count, 1))
        expect_op(reply, COPY)
        check(struct.unpack("!IQI", reply.read(16)) == (0, expected, 2), "wrong short COPY byte count")
        check(len(reply.read(8)) == 8 and reply.read() == words(1, 1), "wrong synchronous COPY fields")

    def expected_target(payload):
        return original[:offset] + payload + original[offset + len(payload):]

    for sync in (0, 1):
        reply = transact(client, source, words(SAVEFH), target,
                         args(0, offset, len(data) + 1, sync), status=INVAL)
        check(reply.read() == words(COPY, INVAL), "short COPY accepted a request that extended past EOF")
    check(target_file.read_bytes() == original, "invalid COPY wrote to the destination")

    synchronous(0, offset, len(data), limit)
    check(target_file.read_bytes() == expected_target(data[:limit]), "short COPY changed bytes beyond its prefix")
    synchronous(limit, offset + limit, 0, len(data) - limit)
    check(target_file.read_bytes() == expected_target(data), "resuming short COPY left a gap or changed the suffix")
    synchronous(len(data), offset, 0, 0)
    check(target_file.read_bytes() == expected_target(data), "empty COPY changed the destination")

    start = 128
    for status, copied in ((0, limit), (IO, 0)):
        target_file.write_bytes(original)
        reply = client.call(source, words(SAVEFH), target, args(start, offset, 0, 0),
                            words(OFFLOAD_STATUS) + CURRENT_STATEID)
        for op in (PUTFH, SAVEFH, PUTFH, COPY):
            expect_op(reply, op)
        check(read_words(reply, 1) == (1,), "short COPY did not return an offload stateid")
        state = reply.read(16)
        check(read_words(reply, 7) == (0, 0, 0, 0, 0, 1, 0), "wrong short COPY admission fields")
        expect_op(reply, OFFLOAD_STATUS)
        check(reply.read() == words(0, 0, 0), "short COPY started before its compound finished")
        ack = client.read_callback(state, dst_fh, client.sequence, status, copied)
        reply = transact(client, target, words(OFFLOAD_STATUS) + state)
        expect_op(reply, OFFLOAD_STATUS)
        check(reply.read() == struct.pack("!QII", copied, 1, status), "wrong short offload completion")
        check(target_file.read_bytes() == expected_target(data[start:start + copied]),
              "short offload changed the wrong bytes")
        client.conn.sendall(ack)

    close_file(client, src_fh, src_state)
    close_file(client, dst_fh, dst_state)
    target_file.unlink()


def check_synchronous_copy(export, server_log):
    owner = Client(2, owner=b"large-synchronous-copy")
    contender = Client(2, owner=b"second-synchronous-copy")
    size = 65 * 1024 * 1024 + 1
    source = export / "copy-large-source"
    with source.open("wb") as file:
        file.seek(size - 1)
        file.write(b"Z")
    large = export / "copy-large-target"
    large.write_bytes(b"")
    small = export / "copy-small-target"
    small.write_bytes(b"unchanged")

    def prepare(client, destination):
        src_id, src_fh = opened(client, source.name.encode(), access=1)
        dst_id, dst_fh = opened(client, destination.name.encode())
        prefix = (words(PUTFH) + opaque(src_fh), words(SAVEFH), words(PUTFH) + opaque(dst_fh))

        def request(length, sync=1):
            return words(COPY) + src_id + dst_id + struct.pack("!QQQIII", 0, 0, length, 1, sync, 0)

        return prefix, request

    first, large_copy = prepare(owner, large)
    second, small_copy = prepare(contender, small)
    size_request = words(9, 1, 1 << 4)

    def copy_large():
        def after_lost_reply():
            check(large.stat().st_size == size, "large COPY did not finish before losing its reply")
            with large.open("r+b") as file:
                file.write(b"R")

        reply = owner.call(*first, large_copy(size), size_request, before_replay=after_lost_reply)
        for op in (PUTFH, SAVEFH, PUTFH, COPY):
            expect_op(reply, op)
        check(struct.unpack("!IQI", reply.read(16)) == (0, size, 2), "large COPY returned a short count")
        check(len(reply.read(8)) == 8 and read_words(reply, 2) == (1, 1), "incorrect COPY verifier or flags")
        expect_op(reply, 9)
        check(reply.read() == words(1, 1 << 4) + opaque(struct.pack("!Q", size)),
              "following GETATTR did not observe the COPY")

    def expect_copy_error(request, status):
        reply = transact(contender, *second, request, status=status)
        check(reply.read() == words(COPY, status), "wrong COPY error during worker contention")

    with ThreadPoolExecutor(max_workers=1) as executor:
        pending = executor.submit(copy_large)
        deadline = time.monotonic() + 3
        while "FAULT delaying COPY worker" not in server_log.read_text():
            if pending.done():
                pending.result()
                raise AssertionError("COPY completed before its worker delay")
            check(time.monotonic() < deadline, "COPY never started")
            time.sleep(0.01)
        expect_op(transact(contender, second[-1], size_request), 9)
        expect_copy_error(small_copy(1), OFFLOAD_DENIED)
        expect_copy_error(small_copy(1, sync=0), OFFLOAD_DENIED)
        check(not pending.done(), "the large COPY finished before the concurrent requests")
        pending.result(timeout=5)

    with large.open("rb") as file:
        check(file.read(1) == b"R", "replaying the lost reply recopied the range")
        file.seek(size - 2)
        check(file.read() == b"\x00Z", "large COPY omitted its last bytes")
    expect_copy_error(small_copy(1), IO)
    check(small.read_bytes() == b"unchanged", "failed or rejected COPY wrote to its destination")
    reply = transact(contender, *second, small_copy(1))
    expect_op(reply, COPY)
    check(struct.unpack("!IQI", reply.read(16)) == (0, 1, 2), "failed worker kept the COPY slot")
    check(small.read_bytes() == b"\x00nchanged", "retried COPY wrote incorrect data")


def check_copy_disabled(export):
    client = Client(2, owner=b"copy-disabled")
    destination = export / "copy-disabled-target"
    destination.write_bytes(b"preserve")
    source_state, source_fh = opened(client, b"data", access=1)
    dest_state, dest_fh = opened(client, destination.name.encode())
    source = words(PUTFH) + opaque(source_fh)
    target = words(PUTFH) + opaque(dest_fh)
    for synchronous, byte_count in ((1, 3), (0, 3), (1, 0)):
        request = words(COPY) + source_state + dest_state
        request += struct.pack("!QQQIII", 0, 0, byte_count, 1, synchronous, 0)
        reply = transact(client, source, words(SAVEFH), target, request, status=NOTSUPP)
        check(reply.read() == words(COPY, NOTSUPP), "disabled COPY returned an offload result")
        check(destination.read_bytes() == b"preserve", "disabled COPY wrote to its destination")
    # The feature gate applies even before COPY validates its filehandles.
    reply = transact(client, request, status=NOTSUPP)
    check(reply.read() == words(COPY, NOTSUPP), "disabled COPY attempted filehandle validation")
    close_file(client, source_fh, source_state)
    close_file(client, dest_fh, dest_state)
    destination.unlink()


def check_remote_ranges(binary, source, grant):
    class Destination(Client):
        port = 12050

    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory) / "target"
        path.write_bytes(b"keep")
        with subprocess.Popen([binary, "--rw", "--copy-peer", "127.0.0.1:12049",
                               directory, "127.0.0.1:12050"], stdout=subprocess.PIPE) as server:
            try:
                check(server.stdout.readline().startswith(b"LISTEN "), "destination failed")
                dst = Destination(2, owner=b"copy-destination")
                state, fh = opened(dst, b"target")
                target = words(PUTFH) + opaque(fh)
                location = words(3) + opaque(b"tcp") + opaque(b"127.0.0.1.47.17")

                def copy(offset, count, status):
                    args = words(COPY) + grant + state
                    args += struct.pack("!QQQIII", offset, 0, count, 1, 1, 1) + location
                    reply = transact(dst, source, words(SAVEFH), target, args, status=status)
                    check(read_words(reply, 2) == (COPY, status), "wrong remote COPY result")

                copy(6, 2, INVAL)
                copy(8, 0, INVAL)
                check(path.read_bytes() == b"keep", "invalid remote COPY changed target")
                copy(3, 0, 0)
                check(path.read_bytes() == b"load", "COPY through EOF used the wrong range")
                close_file(dst, fh, state)
            finally:
                server.terminate()


def check_copy_notify(export, binary):
    from replay import READ

    notify = 61
    owner = Client(2, owner=b"notify-owner")
    partner = Client(2, owner=b"notify-reader")
    path = export / "grant"
    path.write_bytes(b"payload")
    state, fh = opened(owner, b"grant", access=1)
    put = words(PUTFH) + opaque(fh)
    request = words(notify) + state + words(3) + opaque(b"tcp")
    denied = transact(owner, put, request + opaque(b"127.0.0.1.47.20"), status=10089)
    check(read_words(denied, 2) == (notify, 10089), "unauthorized partner accepted")
    reply = transact(owner, put, request + opaque(b"127.0.0.1.47.18"))
    expect_op(reply, notify)
    check(read_words(reply, 3) == (0, 60, 0), "unexpected copy lease")
    grant = reply.read(16)
    check(grant != state and read_words(reply, 2) == (1, 3), "invalid grant or location")
    check(read_opaque(reply) == b"tcp" and read_opaque(reply) == b"127.0.0.1.47.17",
          "wrong source address")
    check_remote_ranges(binary, put, grant)
    read = words(READ) + grant + words(0, 0, 7)
    reply = transact(partner, put, read)
    expect_op(reply, READ)
    check(read_words(reply, 1) == (1,) and read_opaque(reply) == b"payload", "grant read failed")
    cancel = words(OFFLOAD_CANCEL) + grant
    transact(partner, put, cancel, status=BAD_STATEID)
    expect_op(transact(owner, put, cancel), OFFLOAD_CANCEL)
    transact(partner, put, read, status=BAD_STATEID)
    # The authorization must also disappear when its underlying OPEN closes.
    reply = transact(owner, put, request + opaque(b"127.0.0.1.47.18"))
    expect_op(reply, notify)
    read_words(reply, 3)
    grant = reply.read(16)
    close_file(owner, fh, state)
    transact(partner, put, words(READ) + grant + words(0, 0, 7), status=BAD_STATEID)
    path.unlink()


if __name__ == "__main__":
    if sys.argv[2:3] == ["notify"]:
        check_copy_notify(Path(sys.argv[1]), sys.argv[3])
        sys.exit(0)
    if sys.argv[2:3] == ["sync-copy"]:
        check_synchronous_copy(Path(sys.argv[1]), Path(sys.argv[3]))
        sys.exit(0)
    if sys.argv[2:] == ["forechannel"]:
        with ExitStack() as stack:
            check_forechannel_copy(Path(sys.argv[1]), stack)
        sys.exit(0)
    if sys.argv[2:] == ["disabled"]:
        check_copy_disabled(Path(sys.argv[1]))
        sys.exit(0)
    with ExitStack() as stack:
        sock = stack.enter_context(socket.create_connection(("127.0.0.1", 12049), timeout=5))
        stream = stack.enter_context(sock.makefile("rb"))
        export = Path(sys.argv[1])
        if sys.argv[2:] == ["short-copy"]:
            check_short_copy(BackchannelClient(sock, stream), export)
        elif sys.argv[2:] == ["workers"]:
            check_copy_workers(BackchannelClient(sock, stream), export)
        elif sys.argv[2:] == ["callback-retry"]:
            check_callback_retries(BackchannelClient(sock, stream), export, stack)
        elif sys.argv[2:] == ["stateids"]:
            client = BackchannelClient(sock, stream)
            check_copy_ranges(client, export)
            check_copy_stateids(client, export)
        elif sys.argv[2:] == ["unlinked"]:
            check_unlinked_copy(BackchannelClient(sock, stream), export)
        else:
            client = BackchannelClient(sock, stream, deferred=True)
            bound = stack.enter_context(socket.create_connection(("127.0.0.1", 12049), timeout=5))
            client.rebind(bound, stack.enter_context(bound.makefile("rb")))
            exercise(client, export, stack)
