"""Exercise NFS share reservations, advisory locks, and restart recovery on loopback."""

from pathlib import Path
import fcntl
import subprocess
import sys
import time

from replay import Client, GETFH, LOOKUP, OPEN, PUTFH, PUTROOTFH, SEQUENCE
from replay import check, expect_op, opaque, read_words, words

CLOSE, LOCK, LOCKT, LOCKU, OPEN_DOWNGRADE, READ, WRITE, COMPLETE = 4, 12, 13, 14, 21, 25, 38, 58
INVAL = 22
DENIED, LOCKED, GRACE, SHARE_DENIED = 10010, 10012, 10013, 10015
NO_GRACE, RECLAIM_BAD, BADSESSION = 10033, 10034, 10052
READ_LOCK, WRITE_LOCK = 1, 2
ORIGINAL = b"persistent-lock-client"
PUT_ROOT = words(PUTROOTFH)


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
    stateid(reply, CLOSE)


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


def unlock(client, fh, locked, offset=0, length=32):
    args = words(LOCKU, WRITE_LOCK, 0) + locked + offset.to_bytes(8, "big") + length.to_bytes(8, "big")
    return stateid(transact(client, words(PUTFH) + opaque(fh), args), LOCKU)


def complete(client):
    expect_op(transact(client, words(COMPLETE, 0)), COMPLETE)
    client.sequence_flags = 0


def contention(minor):
    first = Client(minor, owner=b"first")
    second = Client(minor, owner=b"second")
    fh = handle(first)
    opened = open_file(first, access=1, deny=2)
    open_file(second, access=2, status=SHARE_DENIED)
    opened = open_file(first, access=1)
    args = words(OPEN_DOWNGRADE) + opened + words(0, 1, 0)
    opened = stateid(transact(first, words(PUTFH) + opaque(fh), args), OPEN_DOWNGRADE)
    contender = open_file(second)
    close_file(first, fh, opened)
    opened = open_file(first)
    lock(first, fh, opened, length=0, status=INVAL)
    probe(second, fh, offset=(1 << 64) - 1, length=1, status=INVAL)
    locked = lock(first, fh, opened)
    probe(second, fh, status=DENIED, owner=first)
    lock(second, fh, contender, status=DENIED)
    adjacent = lock(second, fh, contender, offset=32, length=8)
    unlock(second, fh, adjacent, offset=32, length=8)
    locked = unlock(first, fh, locked, offset=8, length=8)
    probe(second, fh, offset=8, length=8)
    probe(second, fh, offset=0, length=8, kind=READ_LOCK, status=DENIED)
    unlock(first, fh, locked)
    read_locked = lock(first, fh, opened, kind=READ_LOCK)
    reader = lock(second, fh, contender, kind=READ_LOCK)
    close_file(second, fh, contender)
    close_file(first, fh, opened)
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


def lease_expiry(minor, lease):
    first = Client(minor, owner=b"lease-owner")
    second = Client(minor, owner=b"lease-observer")
    fh = handle(first)
    opened = open_file(first, access=3, deny=2)
    lock(first, fh, opened)
    open_file(second, access=2, status=SHARE_DENIED)
    probe(second, fh, status=DENIED)
    deadline = time.monotonic() + lease + 0.2
    while time.monotonic() < deadline:
        second.call(words(PUTFH) + opaque(fh))
        time.sleep(0.1)
    old = first.request(0, first.sequence + 1, PUT_ROOT)
    reply = first.send(old, 1, expected_status=BADSESSION)
    check(read_words(reply, 2) == (SEQUENCE, BADSESSION), "expired session is still usable")
    new = open_file(second)
    lock(second, fh, new)
    close_file(second, fh, new)
    print(f"NFSv4.{minor}: lease expiry released both the share and lock")


def seed(minor, control):
    client = Client(minor, owner=ORIGINAL)
    fh = handle(client)
    open_file(client, access=3, deny=2)
    opened = open_file(client, access=1)
    lock(client, fh, opened)
    control.write_bytes(fh)


def reclaim(minor, control, grace):
    fh = control.read_bytes()
    intruder = Client(minor, owner=b"new-client")
    open_file(intruder, status=GRACE)
    unknown = Client(minor, owner=b"unknown-reclaim", complete=False)
    open_file(unknown, access=3, deny=2, previous=fh, status=RECLAIM_BAD)
    client = Client(minor, owner=ORIGINAL, complete=False)
    client.sequence_flags = 256
    expect_op(transact(client, words(PUTFH) + opaque(fh), words(COMPLETE, 1)), COMPLETE)
    opened = open_file(client, access=3, deny=2, previous=fh)
    lock(client, fh, opened, offset=32, length=4, reclaim=True, status=RECLAIM_BAD)
    locked = lock(client, fh, opened, reclaim=True)
    complete(client)
    open_file(client, access=3, deny=2, previous=fh, status=NO_GRACE)
    started = time.monotonic()
    checked_old_lease = False
    while time.monotonic() < started + grace + 0.2:
        client.call(words(PUTFH) + opaque(fh))
        intruder.call(words(PUTFH) + opaque(fh))
        if not checked_old_lease and time.monotonic() >= started + grace / 2:
            open_file(intruder, status=GRACE)
            checked_old_lease = True
        time.sleep(0.1)
    check(checked_old_lease, "did not exercise the former lease window")
    open_file(intruder, access=3, deny=2, previous=fh, status=NO_GRACE)
    open_file(intruder, status=SHARE_DENIED)
    probe(intruder, fh, status=DENIED, owner=client)
    unlock(client, fh, locked)
    args = words(OPEN_DOWNGRADE) + opened + words(0, 1, 0)
    opened = stateid(transact(client, words(PUTFH) + opaque(fh), args), OPEN_DOWNGRADE)
    other = open_file(intruder)
    close_file(client, fh, opened)
    lock(intruder, fh, other)
    close_file(intruder, fh, other)
    print(f"NFSv4.{minor}: reclaimed a persisted share and lock after restart")


def wait_and_write(minor, control, grace):
    fh = control.read_bytes()
    client = Client(minor, owner=b"post-grace-writer")
    write = words(WRITE) + bytes(16) + words(0, 0, 2) + opaque(b"after grace")
    start = time.monotonic()
    while time.monotonic() < start + grace + 0.2:
        client.call(words(PUTFH) + opaque(fh))
        time.sleep(0.1)
    expect_op(transact(client, words(PUTFH) + opaque(fh), write), WRITE)
    returning = Client(minor, owner=ORIGINAL, complete=False)
    returning.sequence_flags = 256
    open_file(returning, access=3, deny=2, previous=fh, status=NO_GRACE)


def reject_missed_grace(minor, control):
    fh = control.read_bytes()
    client = Client(minor, owner=ORIGINAL, complete=False)
    open_file(client, access=3, deny=2, previous=fh, status=NO_GRACE)
    print(f"NFSv4.{minor}: second restart did not revive unclaimed grants after I/O")


if __name__ == "__main__":
    mode, minor = sys.argv[1], int(sys.argv[2])
    if mode == "contention":
        contention(minor)
    elif mode == "kernel":
        kernel_contention(Path(sys.argv[3]))
    elif mode == "persistence-failure":
        persistence_failure(minor, Path(sys.argv[3]))
    elif mode == "expiry":
        lease_expiry(minor, int(sys.argv[3]))
    elif mode == "seed":
        seed(minor, Path(sys.argv[3]))
    elif mode == "reclaim":
        reclaim(minor, Path(sys.argv[3]), int(sys.argv[4]))
    elif mode == "wait-and-write":
        wait_and_write(minor, Path(sys.argv[3]), int(sys.argv[4]))
    elif mode == "reject-missed-grace":
        reject_missed_grace(minor, Path(sys.argv[3]))
    else:
        raise ValueError(f"unknown locking scenario {mode}")
