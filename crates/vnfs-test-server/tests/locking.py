"""Exercise NFS share reservations, advisory locks, and restart recovery on loopback."""

from contextlib import ExitStack
from pathlib import Path
import fcntl
import json
import select
import socket
import struct
import subprocess
import sys
import time

from replay import Client, GETFH, LOOKUP, OPEN, PUTFH, PUTROOTFH, RENAME, SAVEFH, SEQUENCE
from replay import check, expect_op, opaque, read_words, words

CLOSE, LOCK, LOCKT, LOCKU, OPEN_DOWNGRADE, READ, WRITE, COMPLETE = 4, 12, 13, 14, 21, 25, 38, 58
GETATTR, REMOVE, SECINFO, SETATTR, COPY = 9, 28, 33, 34, 60
BIND_CONN_TO_SESSION, FREE_STATEID, SECINFO_NO_NAME, TEST_STATEID = 41, 45, 52, 55
NOENT, IO, ACCESS, ISDIR, INVAL, NOFILEHANDLE = 2, 5, 13, 21, 22, 10020
OLD_STATEID, BAD_STATEID, LOCKS_HELD = 10024, 10025, 10037
SERVERFAULT, DENIED, LOCKED, GRACE, SHARE_DENIED = 10006, 10010, 10012, 10013, 10015
NO_GRACE, RECLAIM_BAD, BADSESSION = 10033, 10034, 10052
READ_LOCK, WRITE_LOCK = 1, 2
MAX_LOCK_OFFSET = (1 << 63) - 1
END_LOCK_START = MAX_LOCK_OFFSET - 8
END_LOCK_LENGTH = 16
ORIGINAL = b"persistent-lock-client"
SECONDARY = b"second-persistent-lock-client"
PUT_ROOT = words(PUTROOTFH)
CURRENT_STATEID = words(1) + bytes(12)
INVALID_STATEID = words(0xFFFFFFFF) + bytes(12)


def transact(client, *ops, status=0):
    client.sequence += 1
    request = client.request(0, client.sequence, *ops)
    reply = client.send(request, len(ops) + 1, expected_status=status)
    client.expect_sequence(reply, 0, client.sequence)
    for op in ops[:-1]:
        expect_op(reply, int.from_bytes(op[:4], "big"))
    return reply


def handle(client):
    reply = transact(client, PUT_ROOT, words(LOOKUP) + opaque(b"data"), words(GETFH))
    expect_op(reply, GETFH)
    (length,) = read_words(reply, 1)
    return reply.read(length)


def stateid(reply, operation):
    expect_op(reply, operation)
    state = reply.read(16)
    check(len(state) == 16, f"truncated stateid for {operation}")
    return state


def open_file(client, *, access=3, deny=0, previous=None, status=0):
    directory, args = open_ops(client, access, deny, previous)
    reply = transact(client, directory, args, status=status)
    if status:
        check(read_words(reply, 2) == (OPEN, status), f"unexpected OPEN error, expected {status}")
        return
    return stateid(reply, OPEN)


def open_ops(client, access, deny, previous=None):
    claim = words(0) + opaque(b"data") if previous is None else words(1, 0)
    directory = PUT_ROOT if previous is None else words(PUTFH) + opaque(previous)
    args = words(OPEN, 0, access, deny) + client.client_id + opaque(b"open-owner") + words(0) + claim
    return directory, args


def close_file(client, fh, opened):
    reply = transact(client, words(PUTFH) + opaque(fh), words(CLOSE, 0) + opened)
    check(stateid(reply, CLOSE) == INVALID_STATEID, "CLOSE returned the wrong invalid stateid")


def lock_args(operation, kind, offset, length):
    return words(operation, kind) + offset.to_bytes(8, "big") + length.to_bytes(8, "big")


def lock(client, fh, opened, *, offset=0, length=32, kind=WRITE_LOCK, status=0, reclaim=False):
    args = words(LOCK, kind, int(reclaim)) + offset.to_bytes(8, "big") + length.to_bytes(8, "big")
    args += words(1, 0) + opened + words(0) + bytes(8) + opaque(b"lock-owner")
    reply = transact(client, words(PUTFH) + opaque(fh), args, status=status)
    if status:
        check(read_words(reply, 2) == (LOCK, status), f"unexpected LOCK error, expected {status}")
        return
    return stateid(reply, LOCK)


def probe(client, fh, *, offset=0, length=32, kind=WRITE_LOCK, status=0, owner=None):
    args = lock_args(LOCKT, kind, offset, length) + bytes(8) + opaque(b"lock-owner")
    reply = transact(client, words(PUTFH) + opaque(fh), args, status=status)
    check(read_words(reply, 2) == (LOCKT, status), "unexpected LOCKT result")
    if owner is not None:
        first, count = int.from_bytes(reply.read(8), "big"), int.from_bytes(reply.read(8), "big")
        check(first == 0 and count == 32, "denial returned the wrong range")
        check(read_words(reply, 1) == (WRITE_LOCK,), "denial returned the wrong lock type")
        check(reply.read(8) == owner.client_id, "denial returned the wrong client")
        check(reply.read() == opaque(b"lock-owner"), "denial returned the wrong owner")
    return reply


def unlock(client, fh, locked, offset=0, length=32, *, status=0, kind=WRITE_LOCK):
    args = words(LOCKU, kind, 0) + locked + offset.to_bytes(8, "big") + length.to_bytes(8, "big")
    reply = transact(client, words(PUTFH) + opaque(fh), args, status=status)
    if status:
        check(reply.read() == words(LOCKU, status), f"unexpected LOCKU error, expected {status}")
        return
    return stateid(reply, LOCKU)


def complete(client):
    expect_op(transact(client, words(COMPLETE, 0)), COMPLETE)
    client.sequence_flags = 0


def check_stateids(client, states, expected):
    args = words(TEST_STATEID, len(states)) + b"".join(states)
    reply = transact(client, args)
    expect_op(reply, TEST_STATEID)
    check(read_words(reply, len(expected) + 1) == (len(expected), *expected),
          "incorrect TEST_STATEID status array")
    check(reply.read() == b"", "unexpected TEST_STATEID payload")


def free_state(client, state, status=0):
    reply = transact(client, words(FREE_STATEID) + state, status=status)
    check(reply.read() == words(FREE_STATEID, status), "incorrect FREE_STATEID response")


def check_secinfo(client, fh):
    def check_flavors(put, args):
        reply = transact(client, put, args)
        expect_op(reply, int.from_bytes(args[:4], "big"))
        check(read_words(reply, 3) == (2, 1, 0), "expected AUTH_SYS and AUTH_NONE")
        check(reply.read() == b"", "unexpected SECINFO payload")

    named = words(SECINFO) + opaque(b"data")
    check_flavors(PUT_ROOT, named)
    check_flavors(words(PUTFH) + opaque(fh), words(SECINFO_NO_NAME, 0))
    reply = transact(client, PUT_ROOT, words(SECINFO_NO_NAME, 1), status=NOENT)
    check(read_words(reply, 2) == (SECINFO_NO_NAME, NOENT), "root has no parent")
    reply = transact(client, PUT_ROOT, words(SECINFO) + opaque(b"no-such-file"), status=NOENT)
    check(read_words(reply, 2) == (SECINFO, NOENT), "SECINFO accepted a nonexistent name")
    reply = transact(client, PUT_ROOT, named, words(GETFH), status=NOFILEHANDLE)
    check(read_words(reply, 5) == (2, 1, 0, GETFH, NOFILEHANDLE), "SECINFO retained the filehandle")


def lost_replies(minor):
    client = Client(minor, owner=b"lock-replay-owner")
    observer = Client(minor, owner=b"lock-replay-observer")
    fh = handle(client)
    opened = open_file(client)
    put = words(PUTFH) + opaque(fh)
    probe(observer, fh, status=ACCESS)
    unknown_owner = opaque(b"")
    denied = probe(observer, fh, offset=40, length=(1 << 64) - 1, status=DENIED)
    check(denied.read() == words(0, 40, 0xffffffff, 0xffffffff, WRITE_LOCK, 0, 0) + unknown_owner,
          "injected LOCKT denial did not describe the external lock through EOF")
    probe(observer, fh)

    request = words(LOCK, WRITE_LOCK, 0, 0, 0, 0, 32)
    request += words(1, 0) + opened + words(0) + bytes(8) + opaque(b"lock-owner")
    denied = transact(client, put, request, status=DENIED)
    check(denied.read() == words(LOCK, DENIED, 0, 0, 0, 32, WRITE_LOCK, 0, 0) + unknown_owner,
          "injected LOCK denial did not describe the external lock")
    probe(observer, fh)
    reply = client.call(put, request, before_replay=lambda: probe(observer, fh, status=DENIED, owner=client))
    expect_op(reply, PUTFH)
    locked = stateid(reply, LOCK)
    check_stateids(client, (locked,), (0,))

    request = words(LOCKU, WRITE_LOCK, 0) + locked + words(0, 8, 0, 8)
    reply = client.call(put, request, before_replay=lambda: probe(observer, fh, offset=8, length=8))
    expect_op(reply, PUTFH)
    updated = stateid(reply, LOCKU)
    check(updated[4:] == locked[4:] and updated[:4] == words(2),
          "replaying LOCKU advanced the stateid again")
    probe(observer, fh, offset=0, length=8, status=DENIED)
    probe(observer, fh, offset=8, length=8)
    probe(observer, fh, offset=16, length=16, status=DENIED)
    check_stateids(client, (locked, updated), (OLD_STATEID, 0))
    close_file(client, fh, opened)
    probe(observer, fh)
    print(f"NFSv4.{minor}: preserved partial unlock and ownership across cached reply loss")


def share_downgrade(client, observer, fh):
    put = words(PUTFH) + opaque(fh)
    opened = open_file(client, access=3)
    downgrade = words(OPEN_DOWNGRADE) + opened + words(0, 1, 0)
    reply = transact(client, put, downgrade, status=INVAL)
    check(reply.read() == words(OPEN_DOWNGRADE, INVAL), "downgrade split a BOTH access mode")
    close_file(client, fh, opened)

    open_file(client, access=1)
    opened = open_file(client, access=2, deny=2)
    open_file(observer, access=2, status=SHARE_DENIED)
    downgrade = words(OPEN_DOWNGRADE) + opened + words(0, 2, 0)
    client.sequence += 1
    request = client.request(0, client.sequence, put, downgrade, words(GETFH))
    for _ in range(2):
        reply = client.send(request, 3, expected_status=SERVERFAULT)
        client.expect_sequence(reply, 0, client.sequence)
        expect_op(reply, PUTFH)
        check(reply.read() == words(OPEN_DOWNGRADE, SERVERFAULT), "downgrade fault executed its suffix")
    check_stateids(client, (opened,), (0,))
    open_file(observer, access=2, status=SHARE_DENIED)
    updated = stateid(transact(client, put, downgrade), OPEN_DOWNGRADE)
    check(updated[4:] == opened[4:], "downgrade changed the open state identity")
    check_stateids(client, (opened, updated), (OLD_STATEID, 0))
    contender = open_file(observer, access=2)
    upgrade = words(OPEN_DOWNGRADE) + updated + words(0, 3, 0)
    reply = transact(client, put, upgrade, status=INVAL)
    check(reply.read() == words(OPEN_DOWNGRADE, INVAL), "downgrade restored dropped access")
    close_file(observer, fh, contender)
    close_file(client, fh, updated)


def check_lock_preflight(client, put, state):
    stale = state[:4] + bytes([state[4] ^ 1]) + state[5:]
    byte_range = struct.pack("!QQ", 0, 1)
    for prefix, kind, status in (
        ((), WRITE_LOCK, NOFILEHANDLE),
        ((PUT_ROOT,), WRITE_LOCK, ISDIR),
        ((put,), 0, INVAL),
    ):
        lock = words(LOCK, kind, 0) + byte_range + words(0) + stale + words(1)
        unlock = words(LOCKU, kind, 1) + stale + byte_range
        for opcode, request in ((LOCK, lock), (LOCKU, unlock)):
            if client.minor:
                reply = transact(client, *prefix, request, status=status)
            else:
                reply = client.call(*prefix, request, status=status)
                for op in prefix:
                    expect_op(reply, int.from_bytes(op[:4], "big"))
            check(reply.read() == words(opcode, status),
                  "lock operation validated state before the filehandle or lock type")


def check_lock_bounds(client, observer, fh, opened, contender):
    check_lock_preflight(client, words(PUTFH) + opaque(fh), opened)
    maximum = MAX_LOCK_OFFSET
    invalid_offsets = (maximum + 1, (1 << 64) - 1)
    for offset in invalid_offsets:
        lock(client, fh, opened, offset=offset, length=1, status=INVAL)
        probe(observer, fh, offset=offset, length=1, status=INVAL)
    locked = lock(client, fh, opened, offset=maximum, length=1)
    probe(observer, fh, offset=maximum, length=1, status=DENIED)
    for offset in invalid_offsets:
        unlock(client, fh, locked, offset, 1, status=INVAL)
    check_stateids(client, (locked,), (0,))
    probe(observer, fh, offset=maximum, length=1, status=DENIED)
    emptied = unlock(client, fh, locked, maximum, 1, kind=READ_LOCK)
    probe(observer, fh, offset=maximum, length=1)
    free_state(client, emptied)

    put = words(PUTFH) + opaque(fh)
    request = words(LOCK, WRITE_LOCK, 0) + struct.pack("!QQ", END_LOCK_START, END_LOCK_LENGTH)
    request += words(1, 0) + opened + words(0) + bytes(8) + opaque(b"")
    locked = stateid(transact(client, put, request), LOCK)
    probe(observer, fh, offset=END_LOCK_START - 1, length=1)
    body = struct.pack("!QQI", END_LOCK_START, (1 << 64) - 1, WRITE_LOCK)
    body += client.client_id + opaque(b"")
    denied = probe(observer, fh, offset=maximum, length=1, status=DENIED)
    check(denied.read() == body, "LOCKT reported the wrong conflicting range or owner")
    request = words(LOCK, WRITE_LOCK, 0) + struct.pack("!QQ", maximum, 1)
    request += words(1, 0) + contender + words(0) + bytes(8) + opaque(b"contender")
    denied = transact(observer, put, request, status=DENIED)
    check(denied.read() == words(LOCK, DENIED) + body,
          "LOCK reported a different conflict from LOCKT")

    locked = unlock(client, fh, locked, maximum, 1)
    probe(observer, fh, offset=maximum, length=1)
    denied = probe(observer, fh, offset=END_LOCK_START, length=1, status=DENIED)
    check(struct.unpack("!QQ", denied.read(16)) == (END_LOCK_START, 8),
          "unlock through EOF did not preserve the finite prefix")
    emptied = unlock(client, fh, locked, END_LOCK_START, 8)
    free_state(client, emptied)


def contention(minor):
    first = Client(minor, owner=b"first")
    second = Client(minor, owner=b"second")
    fh = handle(first)
    share_downgrade(first, second, fh)
    check_secinfo(first, fh)
    check_stateids(first, (), ())
    first_open = open_file(first, access=1, deny=2)
    open_file(second, access=2, status=SHARE_DENIED)
    opened = open_file(first, access=1)
    args = words(OPEN_DOWNGRADE) + opened + words(0, 1, 0)
    opened = stateid(transact(first, words(PUTFH) + opaque(fh), args), OPEN_DOWNGRADE)
    check_stateids(first, (first_open, opened, bytes(16)), (OLD_STATEID, 0, BAD_STATEID))
    check_stateids(second, (opened,), (BAD_STATEID,))
    free_state(first, first_open, OLD_STATEID)
    free_state(first, opened, LOCKS_HELD)
    free_state(first, words(0) + opened[4:], LOCKS_HELD)
    free_state(second, opened, BAD_STATEID)
    contender = open_file(second)
    close_file(first, fh, opened)
    check_stateids(first, (opened,), (BAD_STATEID,))
    opened = open_file(first)
    lock(first, fh, opened, length=0, status=INVAL)
    check_lock_bounds(first, second, fh, opened, contender)
    locked = lock(first, fh, opened)
    check_stateids(first, (locked,), (0,))
    free_state(first, locked, LOCKS_HELD)
    probe(second, fh, status=DENIED, owner=first)
    lock(second, fh, contender, status=DENIED)
    adjacent = lock(second, fh, contender, offset=32, length=8)
    unlock(second, fh, adjacent, offset=32, length=8)
    put = words(PUTFH) + opaque(fh)
    read = words(READ) + CURRENT_STATEID + words(0, 0, 0)
    unlock_range = words(LOCKU, WRITE_LOCK, 0) + locked + words(0, 8, 0, 8)
    reply = first.call(put, unlock_range, read)
    expect_op(reply, PUTFH)
    locked = stateid(reply, LOCKU)
    expect_op(reply, READ)
    check(reply.read() == words(0, 0), "READ with the current lock state returned unexpected data")
    probe(second, fh, offset=8, length=8)
    probe(second, fh, offset=0, length=8, kind=READ_LOCK, status=DENIED)
    released = unlock(first, fh, locked)
    free_state(first, locked, OLD_STATEID)
    free_state(first, released)
    check_stateids(first, (released,), (BAD_STATEID,))
    free_state(first, released, BAD_STATEID)
    read_locked = lock(first, fh, opened, kind=READ_LOCK)
    reader = lock(second, fh, contender, kind=READ_LOCK)
    close_file(second, fh, contender)
    downgrade = words(OPEN_DOWNGRADE) + opened + words(0, 3, 0)
    close = words(CLOSE, 0) + CURRENT_STATEID
    first.sequence += 1
    request = first.request(0, first.sequence, put, downgrade, close, read)
    reply = first.send(request, 5, expected_status=BAD_STATEID)
    first.expect_sequence(reply, 0, first.sequence)
    expect_op(reply, PUTFH)
    downgraded = stateid(reply, OPEN_DOWNGRADE)
    check(stateid(reply, CLOSE) == INVALID_STATEID, "CLOSE returned the wrong invalid stateid")
    check(read_words(reply, 2) == (READ, BAD_STATEID), "CLOSE left the current stateid usable")
    check_stateids(first, (downgraded, INVALID_STATEID), (BAD_STATEID, BAD_STATEID))
    check(read_locked != reader, "distinct lock owners share a stateid")
    probe(Client(minor, owner=b"observer"), fh)
    rebooted = open_file(first, access=3, deny=2)
    lock(first, fh, rebooted)
    replacement = Client(minor, owner=b"first", verifier=b"rebooted")
    old = first.request(0, first.sequence + 1, PUT_ROOT)
    reply = first.send(old, 1, expected_status=BADSESSION)
    check(read_words(reply, 2) == (SEQUENCE, BADSESSION), "old incarnation remains active")
    reopened = open_file(replacement)
    lock(replacement, fh, reopened)
    close_file(replacement, fh, reopened)
    first = replacement

    opened = open_file(first, access=2, deny=1)
    anonymous_read = words(READ) + bytes(16) + words(0, 0, 8)
    reply = transact(second, words(PUTFH) + opaque(fh), anonymous_read, status=LOCKED)
    check(read_words(reply, 2) == (READ, LOCKED), "anonymous READ bypassed share deny")
    close_file(first, fh, opened)
    print(f"NFSv4.{minor}: share deny, downgrade, advisory conflicts and partial unlock")


def kernel_contention(path):
    probe_code = """
import errno, fcntl, sys
with open(sys.argv[1], 'r+b') as file:
    try:
        fcntl.lockf(file, fcntl.LOCK_EX | fcntl.LOCK_NB, 16, int(sys.argv[2]))
    except OSError as error:
        if error.errno in (errno.EACCES, errno.EAGAIN):
            sys.exit(2)
        raise
"""

    def try_lock(offset, expected):
        result = subprocess.run(
            [sys.executable, "-c", probe_code, str(path), str(offset)],
            timeout=10, check=False,
        )
        check(result.returncode == expected, f"kernel LOCK at {offset} returned {result.returncode}")

    with path.open("r+b") as file:
        fcntl.lockf(file, fcntl.LOCK_EX | fcntl.LOCK_NB, 16, 0)
        try_lock(0, 2)
        try_lock(16, 0)
        fcntl.lockf(file, fcntl.LOCK_UN, 16, 0)
        try_lock(0, 0)
    print("Linux kernel: overlapping fcntl lock denied, adjacent and released ranges available")


def persistence_failure(minor, state_dir):
    client = Client(minor, owner=b"persistence-failure")
    (state_dir / "state.next").mkdir()
    request = client.request(0, client.sequence + 1, *open_ops(client, 3, 2))
    client.send(request, 3, drop=True)
    print(f"NFSv4.{minor}: ledger write failure dropped the unconfirmed OPEN reply")


def local_lock_available(file, offset, length):
    try:
        fcntl.lockf(file, fcntl.LOCK_EX | fcntl.LOCK_NB, length, offset)
    except BlockingIOError:
        return False
    fcntl.lockf(file, fcntl.LOCK_UN, length, offset)
    return True


def backing_contention(minor, path):
    client = Client(minor, owner=b"backing-lock-client")
    fh = handle(client)
    put = words(PUTFH) + opaque(fh)
    first = open_file(client)
    opening = (words(OPEN, 0, 3, 0) + client.client_id + opaque(b"second-open")
               + words(0, 0) + opaque(b"data"))
    second = stateid(transact(client, PUT_ROOT, opening), OPEN)

    with path.open("r+b") as local:
        fcntl.lockf(local, fcntl.LOCK_EX, 16, 4)
        denied = probe(client, fh, status=DENIED)
        check(denied.read() == words(0, 4, 0, 16, WRITE_LOCK, 0, 0, 0),
              "LOCKT missed the local POSIX lock or invented an NFS owner")
        lock(client, fh, first, status=ACCESS)
        attempt = words(LOCK, WRITE_LOCK, 0) + (0).to_bytes(8, "big") + (32).to_bytes(8, "big")
        attempt += words(1, 0) + first + words(0) + bytes(8) + opaque(b"lock-owner")
        reply = transact(client, put, attempt, status=DENIED)
        check(read_words(reply, 2) == (LOCK, DENIED), "LOCK ignored the local POSIX owner")
        check(read_words(reply, 5) == (0, 4, 0, 16, WRITE_LOCK), "wrong local lock range")
        check(reply.read() == bytes(8) + opaque(b""), "wrong local lock owner")
        fcntl.lockf(local, fcntl.LOCK_UN, 16, 4)

        held = lock(client, fh, first, offset=0, length=16)
        probe(client, fh)  # The same NFS lock owner cannot conflict with itself.
        check(not local_lock_available(local, 4, 4), "local process bypassed the NFS lock")
        check(local_lock_available(local, 16, 8), "NFS locked bytes outside its range")
        lock(client, fh, second, offset=16, length=16)
        check(not local_lock_available(local, 24, 4), "second open did not acquire its backing lock")
        unlock(client, fh, held, offset=4, length=4)
        check(local_lock_available(local, 4, 4), "LOCKU did not release its backing range")
        check(not local_lock_available(local, 0, 4), "partial LOCKU released a neighboring range")
        close_file(client, fh, first)
        check(local_lock_available(local, 0, 16), "CLOSE retained its backing ranges")
        check(not local_lock_available(local, 16, 16), "CLOSE released the second open's ranges")
        close_file(client, fh, second)
        check(local_lock_available(local, 0, 32), "final CLOSE retained a backing lock")


def receive_lock_notification(waiter, fh):
    from offload import CALLBACK_PROGRAM, read_opaque, read_record

    notify_lock, cb_sequence = 13, 11
    reply = read_record(waiter.stream)
    (xid,) = read_words(reply, 1)
    check(read_words(reply, 9) == (0, 2, CALLBACK_PROGRAM, 1, 1, 0, 0, 0, 0),
          "wrong lock callback RPC header")
    check(read_opaque(reply) == b"", "wrong callback tag")
    check(read_words(reply, 4) == (waiter.minor, 0, 2, cb_sequence), "missing CB_SEQUENCE")
    check(reply.read(16) == waiter.session, "CB_NOTIFY_LOCK used the wrong session")
    waiter.callback_sequence += 1
    sequence = waiter.callback_sequence
    check(read_words(reply, 5) == (sequence, 0, 0, 1, 0), "wrong lock callback slot")
    check(read_words(reply, 1) == (notify_lock,), "missing CB_NOTIFY_LOCK")
    check(read_opaque(reply) == fh, "CB_NOTIFY_LOCK returned the wrong filehandle")
    check(reply.read(8) == waiter.client_id and read_opaque(reply) == b"lock-owner",
          "CB_NOTIFY_LOCK returned the wrong lock owner")
    check(not reply.read(), "unexpected CB_NOTIFY_LOCK payload")
    result = words(xid, 1, 0, 0, 0, 0, 0) + opaque(b"") + words(2, cb_sequence, 0)
    result += waiter.session + words(sequence, 0, 0, 0, notify_lock, 0)
    waiter.conn.sendall(words(0x80000000 | len(result)) + result)


def check_lock_notifications(minor, path, *, enabled=True):
    from offload import BackchannelClient

    write_wait = 4
    holder = Client(minor, owner=b"lock-notify-holder")
    fh = handle(holder)
    opened = open_file(holder)
    with ExitStack() as stack:
        conn = stack.enter_context(socket.create_connection(("127.0.0.1", 12049), timeout=5))
        stream = stack.enter_context(conn.makefile("rb"))
        waiter = BackchannelClient(conn, stream, minor, owner=b"lock-notify-waiter")
        waiting_open = open_file(waiter)
        held = lock(holder, fh, opened)
        for _ in range(2):
            lock(waiter, fh, waiting_open, kind=write_wait, status=DENIED)
        check(not select.select([conn], [], [], 0.2)[0], "notified while NFS lock was still held")
        unlock(holder, fh, held)
        if not enabled:
            check(not select.select([conn], [], [], 0.3)[0], "disabled blocking lock sent a callback")
            lock(waiter, fh, waiting_open)
            close_file(waiter, fh, waiting_open)
            close_file(holder, fh, opened)
            return
        receive_lock_notification(waiter, fh)
        check(not select.select([conn], [], [], 0.2)[0], "duplicate waiter sent a second callback")
        acquired = lock(waiter, fh, waiting_open, kind=write_wait)
        unlock(waiter, fh, acquired)

        with path.open("r+b") as local:
            for faulted in (True, False):
                fcntl.lockf(local, fcntl.LOCK_EX, 32, 0)
                lock(waiter, fh, waiting_open, kind=write_wait, status=DENIED)
                check(not select.select([conn], [], [], 0.2)[0], "notified while POSIX lock was still held")
                fcntl.lockf(local, fcntl.LOCK_UN, 32, 0)
                if faulted:
                    check(not select.select([conn], [], [], 0.5)[0], "faulted callback reached the client")
                else:
                    receive_lock_notification(waiter, fh)
                acquired = lock(waiter, fh, waiting_open, kind=write_wait)
                unlock(waiter, fh, acquired)

        held = lock(holder, fh, opened)
        lock(waiter, fh, waiting_open, kind=write_wait, status=DENIED)
        close_file(waiter, fh, waiting_open)
        unlock(holder, fh, held)
        check(not select.select([conn], [], [], 0.3)[0], "CLOSE did not cancel the blocked request")
        close_file(holder, fh, opened)


def check_lock_notification_order(minor):
    from offload import BackchannelClient

    holder = Client(minor, owner=b"lock-order-holder")
    newcomer = Client(minor, owner=b"lock-order-newcomer")
    fh = handle(holder)
    primary = open_file(holder)
    unqueued = open_file(newcomer)
    with ExitStack() as stack:
        def make_waiter(owner):
            conn = stack.enter_context(socket.create_connection(("127.0.0.1", 12049), timeout=5))
            stream = stack.enter_context(conn.makefile("rb"))
            client = BackchannelClient(conn, stream, minor, owner=owner)
            return client, open_file(client)

        first, first_open = make_waiter(b"lock-order-first")
        second, second_open = make_waiter(b"lock-order-second")
        held = lock(holder, fh, primary)
        lock(first, fh, first_open, kind=4, status=DENIED)
        lock(second, fh, second_open, kind=4, status=DENIED)
        unlock(holder, fh, held)
        receive_lock_notification(first, fh)
        check(not select.select([second.conn], [], [], 0.25)[0],
              "overlapping waiter was notified before the first retry")
        probe(newcomer, fh, status=DENIED, owner=first)
        lock(newcomer, fh, unqueued, status=DENIED)

        granted = lock(first, fh, first_open)
        unlock(first, fh, granted)
        receive_lock_notification(second, fh)
        granted = lock(second, fh, second_open, kind=4)
        unlock(second, fh, granted)

        held = lock(holder, fh, primary)
        lock(first, fh, first_open, kind=4, status=DENIED)
        lock(first, fh, first_open, status=DENIED)
        unlock(holder, fh, held)
        check(not select.select([first.conn], [], [], 0.3)[0],
              "a nonblocking retry did not cancel the queued request")

        close_file(first, fh, first_open)
        close_file(second, fh, second_open)
        close_file(newcomer, fh, unqueued)
        close_file(holder, fh, primary)


def lease_expiry(minor, lease, path):
    first = Client(minor, owner=b"lease-owner")
    second = Client(minor, owner=b"lease-observer")
    fh = handle(first)
    opened = open_file(first, access=3, deny=2)
    lock(first, fh, opened)
    with path.open("r+b") as local:
        check(not local_lock_available(local, 0, 32), "the active lease did not hold the backing lock")
    open_file(second, access=2, status=SHARE_DENIED)
    probe(second, fh, status=DENIED)
    deadline = time.monotonic() + lease + 0.2
    bind = second.compound(words(BIND_CONN_TO_SESSION) + second.session + words(1, 0))
    while time.monotonic() < deadline:
        reply = second.send(bind, 1)
        expect_op(reply, BIND_CONN_TO_SESSION)
        check(reply.read() == second.session + words(1, 0), "unexpected forechannel BIND reply")
        time.sleep(0.1)
    old = first.request(0, first.sequence + 1, PUT_ROOT)
    reply = first.send(old, 1, expected_status=BADSESSION)
    check(read_words(reply, 2) == (SEQUENCE, BADSESSION), "expired session is still usable")
    with path.open("r+b") as local:
        check(local_lock_available(local, 0, 32), "the expired lease retained its backing lock")
    new = open_file(second)
    lock(second, fh, new)
    close_file(second, fh, new)
    print(f"NFSv4.{minor}: BIND renewed one lease while the idle client's share and lock expired")


def seed(minor, control, *, two_clients=False):
    client = Client(minor, owner=ORIGINAL)
    fh = handle(client)
    open_file(client, access=3, deny=2)
    opened = open_file(client, access=1)
    lock(client, fh, opened)
    if two_clients:
        lock(client, fh, opened, offset=END_LOCK_START, length=END_LOCK_LENGTH)
        if minor == 2:
            create = words(OPEN, 0, 3, 0) + client.client_id + opaque(b"copy-target")
            create += words(1, 0, 0, 0, 0) + opaque(b"grace-target")
            reply = transact(client, PUT_ROOT, create)
            target_state = stateid(reply, OPEN)
            target = transact(client, PUT_ROOT, words(LOOKUP) + opaque(b"grace-target"), words(GETFH))
            expect_op(target, GETFH)
            close_file(client, target.read(read_words(target, 1)[0]), target_state)
        second = Client(minor, owner=SECONDARY)
        open_file(second, access=1)
    control.write_bytes(fh)


def restore_legacy_end_range(ledger):
    state = json.loads(ledger.read_text())
    ranges = [item for grant in state["grants"] for _, item in grant["locks"]
              if item["first"] == END_LOCK_START]
    check(len(ranges) == 1, "restart fixture did not record the lock at the signed offset limit")
    ranges[0]["last"] = END_LOCK_START + END_LOCK_LENGTH - 1
    ledger.write_text(json.dumps(state))


def check_grace_mutations(client, fh):
    def call(prefix, op, status=0):
        if client.minor != 0:
            return transact(client, *prefix, op, status=status)
        reply = client.call(*prefix, op, status=status)
        for arg in prefix:
            expect_op(reply, int.from_bytes(arg[:4], "big"))
        return reply

    getattr_op = words(GETATTR, 1, 1 << 4)
    name = opaque(b"data")
    lookup = (PUT_ROOT, words(LOOKUP) + name)
    before = call(lookup, getattr_op).read()
    operations = (
        ((PUT_ROOT, words(SAVEFH)), words(RENAME) + name + opaque(b"renamed"), b""),
        ((words(PUTFH) + opaque(fh),),
         words(SETATTR) + bytes(16) + words(1, 1 << 4) + opaque(bytes(8)), words(0)),
        ((PUT_ROOT,), words(REMOVE) + name, b""),
    )
    if client.minor == 2:
        for synchronous in (0, 1):
            copy = words(COPY) + bytes(32) + struct.pack("!QQQIII", 0, 0, 1, 1, synchronous, 0)
            prefix = (words(PUTFH) + opaque(fh), words(SAVEFH), PUT_ROOT, words(LOOKUP) + opaque(b"grace-target"))
            operations += ((prefix, copy, b""),)
    for prefix, op, error_body in operations:
        opcode = int.from_bytes(op[:4], "big")
        check(call(prefix, op, GRACE).read() == words(opcode, GRACE) + error_body,
              f"incorrect response for mutation {opcode} during grace")
    check(call(lookup, getattr_op).read() == before, "a mutation during grace changed the file")

    lock_owner = bytes(8) + opaque(b"grace-probe")
    for length, status in ((0, INVAL), (1, GRACE)):
        request = lock_args(LOCKT, WRITE_LOCK, 0, length) + lock_owner
        check(call(lookup, request, status).read() == words(LOCKT, status),
              "LOCKT returned the wrong status for its range during grace")


def reclaim(minor, control, grace):
    fh = control.read_bytes()
    intruder = Client(minor, owner=b"new-client")
    open_file(intruder, status=GRACE)
    by_handle = words(OPEN, 0, 1, 0) + intruder.client_id + opaque(b"by-handle") + words(0, 4)
    reply = transact(intruder, words(PUTFH) + opaque(fh), by_handle, status=GRACE)
    check(reply.read() == words(OPEN, GRACE), "CLAIM_FH OPEN accepted during grace")
    check_grace_mutations(intruder, fh)
    unknown = Client(minor, owner=b"unknown-reclaim", complete=False)
    open_file(unknown, access=3, deny=2, previous=fh, status=RECLAIM_BAD)
    client = Client(minor, owner=ORIGINAL, complete=False)
    client.sequence_flags = 256
    expect_op(transact(client, words(PUTFH) + opaque(fh), words(COMPLETE, 1)), COMPLETE)
    opened = open_file(client, access=3, deny=2, previous=fh)
    lock(client, fh, opened, offset=32, length=4, reclaim=True, status=RECLAIM_BAD)
    locked = lock(client, fh, opened, reclaim=True)
    locked = lock(client, fh, opened, offset=END_LOCK_START, length=END_LOCK_LENGTH, reclaim=True)
    complete(client)
    open_file(client, access=3, deny=2, previous=fh, status=NO_GRACE)
    started = time.monotonic()
    while time.monotonic() < started + grace / 2:
        client.call(words(PUTFH) + opaque(fh))
        intruder.call(words(PUTFH) + opaque(fh))
        time.sleep(0.1)
    open_file(intruder, status=GRACE)
    second = Client(minor, owner=SECONDARY, complete=False)
    second.sequence_flags = 256
    second_open = open_file(second, access=1, previous=fh)
    complete(second)
    close_file(second, fh, second_open)
    open_file(intruder, access=3, deny=2, previous=fh, status=NO_GRACE)
    open_file(intruder, status=SHARE_DENIED)
    probe(intruder, fh, status=DENIED, owner=client)
    probe(intruder, fh, offset=MAX_LOCK_OFFSET, length=1, status=DENIED)
    locked = unlock(client, fh, locked)
    unlock(client, fh, locked, END_LOCK_START, END_LOCK_LENGTH)
    probe(intruder, fh, offset=MAX_LOCK_OFFSET, length=1)
    args = words(OPEN_DOWNGRADE) + opened + words(0, 1, 0)
    opened = stateid(transact(client, words(PUTFH) + opaque(fh), args), OPEN_DOWNGRADE)
    other = open_file(intruder)
    close_file(client, fh, opened)
    lock(intruder, fh, other)
    close_file(intruder, fh, other)
    print(f"NFSv4.{minor}: reclaimed shares and locks and ended grace after the last prior client completed")


def wait_and_write(minor, control, lease, grace, ledger):
    fh = control.read_bytes()
    client = Client(minor, owner=b"post-grace-writer")
    put = words(PUTFH) + opaque(fh)
    write = words(WRITE) + bytes(16) + words(0, 0, 2) + opaque(b"after grace")
    started = time.monotonic()
    lease_attr = words(GETATTR, 1, 1 << 10)
    reply = transact(client, put, lease_attr)
    expect_op(reply, GETATTR)
    check(reply.read() == words(1, 1 << 10, 4, lease), "long grace changed the advertised lease")

    def keep_alive_until(seconds):
        while time.monotonic() < started + seconds:
            client.call(put)
            time.sleep(0.1)

    keep_alive_until(lease + 0.3)
    failed = transact(client, put, write, status=GRACE)
    check(failed.read() == words(WRITE, GRACE), "write succeeded after the lease but before grace ended")
    keep_alive_until(grace + 0.2)
    failed = transact(client, put, write, status=IO)
    check(failed.read() == words(WRITE, IO), "injected write failure was missing after grace")
    expect_op(transact(client, put, write), WRITE)
    returning = Client(minor, owner=ORIGINAL, complete=False)
    returning.sequence_flags = 256
    open_file(returning, access=3, deny=2, previous=fh, status=NO_GRACE)
    check(json.loads(ledger.read_text())["lease_seconds"] == lease,
          "recovery ledger stored the grace period as the lease")
    print(f"NFSv4.{minor}: grace lasted {grace}s with a {lease}s lease")


def reject_missed_grace(minor, control):
    fh = control.read_bytes()
    client = Client(minor, owner=ORIGINAL, complete=False)
    open_file(client, access=3, deny=2, previous=fh, status=NO_GRACE)
    print(f"NFSv4.{minor}: second restart did not revive unclaimed grants after I/O")


if __name__ == "__main__":
    mode, minor = sys.argv[1], int(sys.argv[2])
    if mode == "contention":
        contention(minor)
    elif mode == "lost-replies":
        lost_replies(minor)
    elif mode == "kernel":
        kernel_contention(Path(sys.argv[3]))
    elif mode == "persistence-failure":
        persistence_failure(minor, Path(sys.argv[3]))
    elif mode == "backing":
        backing_contention(minor, Path(sys.argv[3]))
    elif mode == "notify":
        check_lock_notifications(minor, Path(sys.argv[3]))
        check_lock_notification_order(minor)
    elif mode == "no-notify":
        check_lock_notifications(minor, Path(sys.argv[3]), enabled=False)
    elif mode == "expiry":
        lease_expiry(minor, int(sys.argv[3]), Path(sys.argv[4]))
    elif mode == "seed":
        seed(minor, Path(sys.argv[3]))
    elif mode == "seed-two":
        seed(minor, Path(sys.argv[3]), two_clients=True)
    elif mode == "legacy-end-range":
        restore_legacy_end_range(Path(sys.argv[3]))
    elif mode == "reclaim":
        reclaim(minor, Path(sys.argv[3]), int(sys.argv[4]))
    elif mode == "wait-and-write":
        wait_and_write(minor, Path(sys.argv[3]), int(sys.argv[4]), int(sys.argv[5]), Path(sys.argv[6]))
    elif mode == "reject-missed-grace":
        reject_missed_grace(minor, Path(sys.argv[3]))
    else:
        raise ValueError(f"unknown locking scenario {mode}")
