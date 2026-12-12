"""Exercise the sessionless NFSv4.0 client lifecycle and duplicate cache."""

from itertools import count
from io import BytesIO
from pathlib import Path
import fcntl
import os
import select
import socket
import struct
import sys
import time

from delegation import CB_GETATTR, CHANGE_SIZE, getattr_probe, wait_getattr
from locking import (
    DENIED, LOCKT, NOENT, RECLAIM_BAD, WRITE_LOCK, check_grace_mutations, check_lock_preflight, lock_args,
)
from offload import read_opaque, read_record
from replay import Client, GETFH, LOOKUP, OPEN, PUTFH, PUTROOTFH, READ, WRITE, check, expect_op, opaque
from replay import RENAME, SAVEFH, read_words, wait_for_delays, words

CLOSE, LOCK, LOCKU, OPEN_CONFIRM = 4, 12, 14, 20
RENEW, SETCLIENTID, SETCLIENTID_CONFIRM, RELEASE_LOCKOWNER = 30, 35, 36, 39
SEQUENCE, OP_ILLEGAL = 53, 10044
IO, ISDIR, INVAL, NOFILEHANDLE = 5, 21, 22, 10020
GRACE, STALE_CLIENTID, STALE_STATEID, OLD_STATEID = 10013, 10022, 10023, 10024
BAD_STATEID, BAD_SEQID, LOCKS_HELD = 10025, 10026, 10037
DELAY, EXPIRED, CLID_INUSE, CB_PATH_DOWN = 10008, 10011, 10017, 10048
DELEGRETURN, CB_RECALL = 8, 4


class LegacyClient(Client):
    def __init__(self, *, auth_sys=False):
        self.minor = 0
        self.xids = count(1)
        self.auth_sys = auth_sys

    def queue(self, conn, request):
        if not self.auth_sys:
            return super().queue(conn, request)
        xid = next(self.xids)
        credential = words(xid) + opaque(b"legacy-test") + words(os.getuid(), os.getgid(), 0)
        frame = words(xid, 0, 2, 100003, 4, 1, 1) + opaque(credential) + words(0, 0) + request
        conn.sendall(words(0x80000000 | len(frame)) + frame)
        return xid

    def call(self, *ops, status=0):
        return self.send(self.compound(*ops), len(ops), expected_status=status)

    def setclientid(self, *, owner=b"vnfs-legacy", verifier=b"original", callback=None, status=0):
        program, addr, ident = callback or (0, b"127.0.0.1.0.0", 0)
        args = words(SETCLIENTID) + verifier + opaque(owner) + words(program)
        args += opaque(b"tcp") + opaque(addr) + words(ident)
        reply = self.call(args, status=status)
        if status:
            check(read_words(reply, 2) == (SETCLIENTID, status), "wrong SETCLIENTID error")
            return reply
        expect_op(reply, SETCLIENTID)
        result = reply.read(16)
        check(len(result) == 16 and reply.read() == b"", "invalid SETCLIENTID payload")
        return result


def check_client_collision():
    owner = LegacyClient(auth_sys=True)
    other = LegacyClient()
    name = b"legacy-collision"
    callback = (0, b"127.0.0.1.12.34", 0)
    first = owner.setclientid(owner=name, callback=callback)
    confirm = words(SETCLIENTID_CONFIRM) + first
    denied = other.call(confirm, status=CLID_INUSE)
    check(denied.read() == words(SETCLIENTID_CONFIRM, CLID_INUSE),
          "another principal confirmed the pending client ID")
    expect_op(owner.call(confirm), SETCLIENTID_CONFIRM)

    open_file = words(OPEN, 0, 1, 0) + first[:8] + opaque(b"collision-owner")
    open_file += words(0, 0) + opaque(b"data")
    reply = owner.call(words(PUTROOTFH), open_file)
    expect_op(reply, PUTROOTFH)
    expect_op(reply, OPEN)

    denied = other.setclientid(owner=name, status=CLID_INUSE)
    check(read_opaque(denied) == b"tcp" and read_opaque(denied) == callback[1]
          and denied.read() == b"", "SETCLIENTID did not report the confirmed callback address")
    expect_op(owner.call(words(RENEW) + first[:8]), RENEW)

    new_address = b"127.0.0.1.43.21"
    updated = owner.setclientid(owner=name, callback=(0, new_address, 0))
    check(updated[:8] == first[:8] and updated[8:] != first[8:],
          "callback update did not preserve the confirmed client ID")
    denied = other.setclientid(owner=name, status=CLID_INUSE)
    check(read_opaque(denied) == b"tcp" and read_opaque(denied) == callback[1]
          and denied.read() == b"", "unconfirmed callback update replaced the advertised address")
    expect_op(owner.call(words(SETCLIENTID_CONFIRM) + updated), SETCLIENTID_CONFIRM)
    denied = other.setclientid(owner=name, status=CLID_INUSE)
    check(read_opaque(denied) == b"tcp" and read_opaque(denied) == new_address
          and denied.read() == b"", "confirmed callback update was not advertised")

    idle = b"idle-legacy-collision"
    previous = owner.setclientid(owner=idle, callback=callback)
    expect_op(owner.call(words(SETCLIENTID_CONFIRM) + previous), SETCLIENTID_CONFIRM)
    replacement = other.setclientid(owner=idle, callback=callback)
    check(previous[:8] != replacement[:8], "a different principal reused an idle client ID")
    expect_op(other.call(words(SETCLIENTID_CONFIRM) + replacement), SETCLIENTID_CONFIRM)
    old_id = previous[:8]
    old_boot = bytes([old_id[0] ^ 1]) + old_id[1:]
    root = words(PUTROOTFH)
    lookup = words(LOOKUP) + opaque(b"data")
    cases = (((), 8, NOFILEHANDLE), ((root,), 8, ISDIR), ((root, lookup), 0, INVAL))
    for prefix, length, status in cases:
        probe = lock_args(LOCKT, WRITE_LOCK, 0, length) + old_boot + opaque(b"unavailable-client")
        reply = owner.call(*prefix, probe, status=status)
        for op in prefix:
            expect_op(reply, int.from_bytes(op[:4], "big"))
        check(reply.read() == words(LOCKT, status), "LOCKT validated the stale client ID too early")

    for client_id, status in ((old_id, EXPIRED), (old_boot, STALE_CLIENTID)):
        lock_owner = client_id + opaque(b"unavailable-client")
        cases = (
            ((), words(RENEW) + client_id),
            ((), words(RELEASE_LOCKOWNER) + lock_owner),
            ((words(PUTROOTFH), lookup), lock_args(LOCKT, WRITE_LOCK, 0, 8) + lock_owner),
            ((words(PUTROOTFH),), words(OPEN, 0, 1, 0) + lock_owner + words(0, 0) + opaque(b"data")),
        )
        for prefix, operation in cases:
            reply = owner.call(*prefix, operation, status=status)
            for op in prefix:
                expect_op(reply, int.from_bytes(op[:4], "big"))
            check(reply.read() == operation[:4] + words(status),
                  "client ID error did not reflect whether the server boot matched")


def check_new_lock_error(client, put, state, owner_id, status):
    request = words(LOCK, 1, 0) + struct.pack("!QQ", 0, 32)
    request += words(1, 2) + state + words(0) + owner_id + opaque(b"reader-lock")
    reply = client.call(put, request, status=status)
    expect_op(reply, PUTFH)
    check(reply.read() == words(LOCK, status), "LOCK reported the wrong owner or stateid error")


def check_uncached_rename(client, export):
    source = export / "uncached-source"
    target = export / "uncached-target"
    source.write_bytes(b"renamed once")
    request = client.compound(words(PUTROOTFH), words(SAVEFH),
                              words(RENAME) + opaque(os.fsencode(source.name)) + opaque(os.fsencode(target.name)))
    xid = next(client.xids)
    client.xids = count(xid)
    client.send(request, 3, drop=True)
    check(not source.exists() and target.read_bytes() == b"renamed once",
          "uncached RENAME did not complete before dropping the reply")
    client.xids = count(xid)
    reply = client.send(request, 3, expected_status=NOENT)
    expect_op(reply, PUTROOTFH)
    expect_op(reply, SAVEFH)
    check(reply.read() == words(RENAME, NOENT), "uncached RENAME replay returned a cached success")
    target.unlink()


def exercise(export):
    c = LegacyClient()
    check_uncached_rename(c, export)
    rejected = c.setclientid(status=CLID_INUSE)
    check(read_opaque(rejected) == b"tcp" and read_opaque(rejected) == b"127.0.0.1.0.0"
          and rejected.read() == b"", "SETCLIENTID fault omitted the callback address")
    client = c.setclientid()
    check(c.setclientid() == client, "duplicate SETCLIENTID assigned a second client")
    new_client = client[:8]
    renew = words(RENEW) + new_client
    check(read_words(c.call(renew, status=EXPIRED), 2) == (RENEW, EXPIRED),
          "unconfirmed client could renew")
    confirm = words(SETCLIENTID_CONFIRM) + client
    bad_confirm = words(SETCLIENTID_CONFIRM) + new_client + bytes(8)
    check(read_words(c.call(bad_confirm, status=STALE_CLIENTID), 2) ==
          (SETCLIENTID_CONFIRM, STALE_CLIENTID), "confirmation accepted the wrong verifier")
    expect_op(c.call(confirm), SETCLIENTID_CONFIRM)
    expect_op(c.call(confirm), SETCLIENTID_CONFIRM)
    expect_op(c.call(renew), RENEW)

    name = opaque(b"data")
    opened = words(OPEN, 0, 1, 0) + new_client + opaque(b"reader") + words(0, 0) + name
    ops = (words(PUTROOTFH), opened, words(GETFH))
    request = c.compound(*ops)
    xid = next(c.xids)
    c.xids = count(xid)
    c.send(request, len(ops), drop=True)
    c.xids = count(xid)
    replay = c.send(request, len(ops))
    observed = replay.getvalue()
    check(c.send(request, len(ops)).getvalue()[4:] == observed[4:],
          "owner replay of OPEN with a new XID changed the result")
    conflicting_open = opened[:-len(name)] + opaque(b"nested")
    different = c.call(words(PUTROOTFH), conflicting_open, status=BAD_SEQID)
    expect_op(different, PUTROOTFH)
    check(read_words(different, 2) == (OPEN, BAD_SEQID), "OPEN accepted a different request at the same seqid")
    expect_op(replay, PUTROOTFH)
    expect_op(replay, OPEN)
    state = replay.read(16)
    replay.read(20)  # Change info.
    flags, attrs = read_words(replay, 2)
    check(flags & 2 != 0 and attrs == 0, "OPEN did not request confirmation")
    check(read_words(replay, 1) == (0,), "unexpected delegation from OPEN")
    expect_op(replay, GETFH)
    (length,) = read_words(replay, 1)
    put = words(PUTFH) + opaque(replay.read(length))
    check(replay.read() == b"", "trailing data in OPEN compound")

    read_args = struct.pack("!QI", 24, 32)
    premature = c.send(c.compound(put, words(READ) + state + read_args), 2,
                       expected_status=BAD_STATEID)
    expect_op(premature, PUTFH)
    check(read_words(premature, 2) == (READ, BAD_STATEID), "unconfirmed stateid was accepted")
    confirming = words(OPEN_CONFIRM) + state + words(1)
    reply = c.call(put, confirming)
    check(c.call(put, confirming).getvalue()[4:] == reply.getvalue()[4:],
          "owner replay of OPEN_CONFIRM changed the result")
    expect_op(reply, PUTFH)
    expect_op(reply, OPEN_CONFIRM)
    confirmed = reply.read(16)
    check(confirmed[4:] == state[4:] and confirmed[:4] == words(2), "wrong confirmed stateid")

    stale = confirmed[:4] + bytes([confirmed[4] ^ 1]) + confirmed[5:]
    for prefix, status in (((), NOFILEHANDLE), ((words(PUTROOTFH),), INVAL), ((put,), STALE_STATEID)):
        request = words(DELEGRETURN) + stale
        reply = c.call(*prefix, request, status=status)
        for op in prefix:
            expect_op(reply, int.from_bytes(op[:4], "big"))
        check(reply.read() == words(DELEGRETURN, status), "wrong legacy DELEGRETURN validation order")

    for sequence, status in ((0xffffffff, OLD_STATEID), (3, BAD_STATEID)):
        candidate = words(sequence) + confirmed[4:]
        reply = c.call(put, words(READ) + candidate + read_args, status=status)
        expect_op(reply, PUTFH)
        check(reply.read() == words(READ, status), "READ misclassified the OPEN state sequence")

    reply = c.call(put, words(READ) + confirmed + read_args)
    expect_op(reply, PUTFH)
    expect_op(reply, READ)
    expected = (export / "data").read_bytes()[24:56]
    check(reply.read() == words(0) + opaque(expected), "sessionless READ did not return the file")

    lock_owner = new_client + opaque(b"reader-lock")
    probe = lock_args(LOCKT, WRITE_LOCK, 48, 16) + lock_owner
    denied = c.call(put, probe, status=DENIED)
    expect_op(denied, PUTFH)
    payload = words(LOCKT, DENIED, 0, 48, 0, 16, WRITE_LOCK, 0, 0)
    check(denied.read() == payload + opaque(b""),
          "legacy LOCKT omitted the injected denial payload")
    after = c.call(put, probe)
    expect_op(after, PUTFH)
    expect_op(after, LOCKT)
    check_lock_preflight(c, put, confirmed)
    stale_client = bytes([new_client[0] ^ 1]) + new_client[1:]
    unknown_state = confirmed[:-1] + bytes([confirmed[-1] ^ 1])
    check_new_lock_error(c, put, unknown_state, stale_client, BAD_STATEID)
    check_new_lock_error(c, put, confirmed, stale_client, STALE_CLIENTID)
    other = c.setclientid(owner=b"other-lock-client")
    expect_op(c.call(words(SETCLIENTID_CONFIRM) + other), SETCLIENTID_CONFIRM)
    check_new_lock_error(c, put, confirmed, other[:8], BAD_STATEID)

    lock = words(LOCK, 1, 0) + struct.pack("!QQ", 0, 32)
    lock += words(1, 2) + confirmed + words(0) + lock_owner
    reply = c.call(put, lock)
    check(c.call(put, lock).getvalue()[4:] == reply.getvalue()[4:], "new LOCK owner replay changed the result")
    expect_op(reply, PUTFH)
    expect_op(reply, LOCK)
    locked = reply.read(16)
    release = words(RELEASE_LOCKOWNER) + lock_owner
    check(read_words(c.call(release, status=LOCKS_HELD), 2) == (RELEASE_LOCKOWNER, LOCKS_HELD),
          "released a lock owner while its range was held")
    unlock = words(LOCKU, 1, 1) + locked + struct.pack("!QQ", 0, 32)
    invalid_unlock = words(LOCKU, 0) + unlock[8:]
    reply = c.call(put, invalid_unlock, status=INVAL)
    expect_op(reply, PUTFH)
    check(reply.read() == words(LOCKU, INVAL), "LOCKU accepted an invalid lock type")
    reply = c.call(put, unlock)
    check(c.call(put, unlock).getvalue()[4:] == reply.getvalue()[4:],
          "LOCKU replay with a new XID changed the result")
    expect_op(reply, PUTFH)
    expect_op(reply, LOCKU)
    expect_op(c.call(release), RELEASE_LOCKOWNER)
    reply = c.call(put, words(CLOSE, 3) + confirmed, status=IO)
    expect_op(reply, PUTFH)
    check(reply.read() == words(CLOSE, IO), "injected CLOSE returned an unexpected stateid")
    reply = c.call(put, words(READ) + confirmed + read_args)
    expect_op(reply, PUTFH)
    expect_op(reply, READ)
    check(reply.read() == words(0) + opaque(expected), "injected CLOSE discarded the open state")

    close = words(CLOSE, 4) + confirmed
    reply = c.call(put, close)
    check(c.call(put, close).getvalue()[4:] == reply.getvalue()[4:],
          "CLOSE replay after state removal changed the result")
    expect_op(reply, PUTFH)
    expect_op(reply, CLOSE)
    check(reply.read() == words(3) + confirmed[4:], "CLOSE did not advance its returned stateid")

    replacement = c.setclientid(verifier=b"rebooted")
    check(replacement[:8] != new_client, "client reboot reused the previous registration")
    expect_op(c.call(renew), RENEW)
    expect_op(c.call(words(SETCLIENTID_CONFIRM) + replacement), SETCLIENTID_CONFIRM)
    check(read_words(c.call(renew, status=EXPIRED), 2) == (RENEW, EXPIRED),
          "old registration survived confirmation of a replacement")

    # Session-only operation with a valid argument body.
    illegal = words(SEQUENCE) + bytes(16) + words(1, 0, 0, 1)
    check(read_words(c.call(illegal, status=OP_ILLEGAL), 2) == (OP_ILLEGAL, OP_ILLEGAL),
          "NFSv4.0 accepted SEQUENCE")


def restart_reclaim(control, *, restarting):
    c = LegacyClient()
    owner = b"vnfs-legacy/reclaim\x00client"
    client = c.setclientid(owner=owner)
    expect_op(c.call(words(SETCLIENTID_CONFIRM) + client), SETCLIENTID_CONFIRM)
    clientid = client[:8]
    open_prefix = words(OPEN, 0, 3, 0) + clientid + opaque(b"reclaim-open") + words(0)
    if restarting:
        # A session client with the same owner bytes cannot complete legacy reclaim.
        Client(1, owner=owner, verifier=b"original")
        Client(2, owner=owner, verifier=b"replaced")
        saved = control.read_bytes()
        old_id, old_state, fh = saved[:8], saved[8:24], saved[24:]
        check(old_id[:4] != clientid[:4], "restart reused the client ID boot verifier")
        old_renew = c.call(words(RENEW) + old_id, status=STALE_CLIENTID)
        check(old_renew.read() == words(RENEW, STALE_CLIENTID),
              "RENEW accepted a previous-boot client ID")
        put = words(PUTFH) + opaque(fh)
        read = words(READ) + old_state + struct.pack("!QI", 0, 1)
        reply = c.call(put, read, status=STALE_STATEID)
        expect_op(reply, PUTFH)
        check(reply.read() == words(READ, STALE_STATEID),
              "READ did not reject a previous-boot state ID")
        check_new_lock_error(c, put, old_state, old_id, STALE_STATEID)
        check_grace_mutations(c, fh)
        probe = c.call(words(PUTROOTFH), open_prefix + words(0) + opaque(b"data"), status=GRACE)
        expect_op(probe, PUTROOTFH)
        check(read_words(probe, 2) == (OPEN, GRACE), "normal OPEN accepted during restart grace")
        other = LegacyClient()
        other_client = other.setclientid(owner=b"vnfs-legacy/reclaim\x00other")
        expect_op(other.call(words(SETCLIENTID_CONFIRM) + other_client), SETCLIENTID_CONFIRM)
        claim = opaque(b"reclaim-open") + words(0, 1, 0)
        reply = other.call(put, words(OPEN, 0, 3, 0) + other_client[:8] + claim, status=RECLAIM_BAD)
        expect_op(reply, PUTFH)
        check(reply.read() == words(OPEN, RECLAIM_BAD),
              "OPEN accepted a reclaim from a different opaque client owner")
        reply = c.call(put, words(OPEN, 1, 3, 0) + clientid + claim)
        expect_op(reply, PUTFH)
        expect_op(reply, OPEN)
        state = reply.read(16)
        reply.read(20)
        (flags,) = read_words(reply, 1)
        check(flags & 2 == 0, "reclaimed OPEN required confirmation")
    else:
        reply = c.call(words(PUTROOTFH), open_prefix + words(0) + opaque(b"data"), words(GETFH))
        expect_op(reply, PUTROOTFH)
        expect_op(reply, OPEN)
        state = reply.read(16)
        reply.read(20)
        flags, attrs, delegation = read_words(reply, 3)
        check(flags & 2 and attrs == 0 and delegation == 0, "invalid OPEN result")
        expect_op(reply, GETFH)
        (length,) = read_words(reply, 1)
        fh = reply.read(length)
        put = words(PUTFH) + opaque(fh)
        reply = c.call(put, words(OPEN_CONFIRM) + state + words(1))
        expect_op(reply, PUTFH)
        expect_op(reply, OPEN_CONFIRM)
        state = reply.read(16)
        control.write_bytes(clientid + state + fh)
    lock = words(LOCK, 2, int(restarting)) + struct.pack("!QQ", 31, 47)
    lock += words(1, 2) + state + words(0) + clientid + opaque(b"reclaim-lock")
    reply = c.call(put, lock)
    expect_op(reply, PUTFH)
    expect_op(reply, LOCK)



def callback_reply(listener, *, file=None, state=None, status=0, auth_sys=False, attrs=None,
                   before_reply=None):
    with listener.accept()[0] as conn, conn.makefile("rb") as stream:
        conn.settimeout(5)
        body = read_record(stream)
        xid, *header = read_words(body, 6)
        check(tuple(header) == (0, 2, 0x40006789, 1, int(file is not None)),
              "invalid NFSv4.0 callback RPC header")
        check(read_words(body, 1) == (int(auth_sys),), "wrong callback credential flavor")
        credential = BytesIO(read_opaque(body))
        if auth_sys:
            read_words(credential, 1)  # Credential timestamp.
            check(read_opaque(credential) == b"vnfs-test-server", "wrong callback machine name")
            check(read_words(credential, 3) == (os.getuid(), os.getgid(), 0),
                  "wrong callback identity")
        check(credential.read() == b"" and read_words(body, 2) == (0, 0),
              "unexpected callback verifier or credential data")
        response = words(xid, 1, 0, 0, 0, 0)
        if file is not None:
            check(read_opaque(body) == b"", "unexpected callback tag")
            op = CB_RECALL if attrs is None else CB_GETATTR
            check(read_words(body, 4) == (0, 0x12345678, 1, op), "invalid legacy callback")
            if attrs is None:
                check(body.read(16) == state, "recall stateid mismatch")
                check(read_words(body, 1) == (0,), "recall requested truncation")
            check(read_opaque(body) == file, "callback filehandle mismatch")
            response += words(status) + opaque(b"") + words(1, op, status)
            if attrs is not None:
                check(read_words(body, 2) == (1, CHANGE_SIZE), "wrong legacy CB_GETATTR bitmap")
                response += words(1, CHANGE_SIZE) + opaque(struct.pack("!QQ", *attrs))
        check(body.read() == b"", "trailing callback data")
        if before_reply is not None:
            before_reply()
        conn.sendall(words(0x80000000 | len(response)) + response)
        return xid


def callback_registration(client, listener):
    high, low = divmod(listener.getsockname()[1], 256)
    address = f"127.0.0.1.{high}.{low}".encode()
    return client.setclientid(callback=(0x40006789, address, 0x12345678))


def register_callback(client, listener, *, respond=True):
    listener.bind(("127.0.0.1", 0))
    listener.listen()
    listener.settimeout(5)
    registration = callback_registration(client, listener)
    check(not select.select([listener], [], [], 0.05)[0], "callback probed before confirmation")
    expect_op(client.call(words(SETCLIENTID_CONFIRM) + registration), SETCLIENTID_CONFIRM)
    if respond:
        callback_reply(listener, auth_sys=client.auth_sys)
    return registration[:8]


def check_probe_faults(log):
    client = LegacyClient()
    with socket.socket() as first, socket.socket() as second:
        for listener in (first, second):
            listener.bind(("127.0.0.1", 0))
            listener.listen()
            listener.settimeout(5)
        original = callback_registration(client, first)
        expect_op(client.call(words(SETCLIENTID_CONFIRM) + original), SETCLIENTID_CONFIRM)
        wait_for_delays(log, 0x80000000)

        independent = LegacyClient()
        reply = independent.call(words(PUTROOTFH), words(GETFH))
        expect_op(reply, PUTROOTFH)
        expect_op(reply, GETFH)
        check(not select.select([first], [], [], 0)[0], "delayed probe blocked an unrelated RPC")

        updated = callback_registration(client, second)
        check(updated[:8] == original[:8], "callback change replaced the client")
        expect_op(client.call(words(SETCLIENTID_CONFIRM) + updated), SETCLIENTID_CONFIRM)
        deadline = time.monotonic() + 5
        while "FAULT skipped NFSv4.0 callback probe" not in log.read_text():
            check(time.monotonic() < deadline, "second probe did not reach its injected failure")
            time.sleep(0.01)
        check(not select.select([second], [], [], 0)[0], "failed probe reached its endpoint")

        restored = callback_registration(client, first)
        check(restored[:8] == original[:8], "callback restoration replaced the client")
        expect_op(client.call(words(SETCLIENTID_CONFIRM) + restored), SETCLIENTID_CONFIRM)
        callback_reply(first)
        check(not select.select([first, second], [], [], 2)[0],
              "delayed probe contacted an endpoint after its registration was superseded")


def delegation_open(clientid, sequence, access, *, file=None, claim=None):
    open_args = words(OPEN, sequence, access, 0) + clientid + opaque(b"delegate") + words(0)
    open_args += claim if claim is not None else words(0) + opaque(b"data")
    starting_fh = words(PUTROOTFH) if file is None else words(PUTFH) + opaque(file)
    return starting_fh, open_args


def delegation_result(reply, *, file=None):
    expect_op(reply, PUTFH if file is not None else PUTROOTFH)
    expect_op(reply, OPEN)
    state = reply.read(16)
    reply.read(20)
    flags, attrs = read_words(reply, 2)
    reply.read(attrs * 4)
    (kind,) = read_words(reply, 1)
    delegated = None
    if kind in (1, 2):
        delegated = reply.read(16)
        check(read_words(reply, 1) == (0,), "OPEN returned an immediate recall")
        if kind == 2:
            check(read_words(reply, 1) == (1,), "invalid write delegation space limit")
            check(len(reply.read(8)) == 8, "truncated write delegation space limit")
        read_words(reply, 3)
        check(read_opaque(reply) == b"OWNER@", "invalid delegation permissions")
    else:
        check(kind == 0, "unexpected delegation type")
    if file is None:
        expect_op(reply, GETFH)
        file = read_opaque(reply)
    return state, file, flags, kind, delegated


def delegation(control, *, reclaim=False, disconnect=False, fail_return=False):
    client = LegacyClient(auth_sys=disconnect)
    with socket.socket() as listener:
        clientid = register_callback(client, listener, respond=not reclaim)

        def replace_callback():
            with socket.socket() as replacement:
                replacement.bind(("127.0.0.1", 0))
                replacement.listen()
                replacement.settimeout(5)
                for endpoint in (replacement, listener):
                    updated = callback_registration(client, endpoint)
                    check(updated[:8] == clientid, "callback update replaced the delegation owner")
                    expect_op(client.call(words(SETCLIENTID_CONFIRM) + updated), SETCLIENTID_CONFIRM)
                    callback_reply(endpoint)

        read_args = struct.pack("!QI", 0, 8)
        if reclaim:
            saved = BytesIO(control.read_bytes())
            file = read_opaque(saved)
            def open_reclaim(sequence, status):
                args = delegation_open(clientid, sequence, 1, file=file, claim=words(1, 1))
                return client.call(*args, status=status)

            def pending_reclaim():
                reply = open_reclaim(0, DELAY)
                expect_op(reply, PUTFH)
                check(reply.read() == words(OPEN, DELAY), "reclaim did not wait for callback probe")

            callback_reply(listener, before_reply=pending_reclaim)
            for sequence in range(1, 51):
                reply = open_reclaim(sequence, (0, DELAY))
                start = reply.tell()
                expect_op(reply, PUTFH)
                result = read_words(reply, 2)
                if result == (OPEN, 0):
                    reply.seek(start)
                    break
                check(result == (OPEN, DELAY), "unexpected reclaim response while probing")
                time.sleep(0.01)
            else:
                raise AssertionError("callback probe did not complete")
            _, _, flags, kind, delegated = delegation_result(reply, file=file)
            check(flags & 2 == 0 and kind == 1 and delegated is not None,
                  "legacy CLAIM_PREVIOUS did not restore the delegation")
            put = words(PUTFH) + opaque(file)
            reply = client.call(put, words(READ) + delegated + read_args)
            expect_op(reply, PUTFH)
            expect_op(reply, READ)
            check(reply.read() == saved.read(), "legacy delegation reclaim changed read data")
            reply = client.call(put, words(DELEGRETURN) + delegated)
            expect_op(reply, PUTFH)
            expect_op(reply, DELEGRETURN)
            return

        args = delegation_open(clientid, 0, 1)
        state, file, flags, _, delegated = delegation_result(client.call(*args, words(GETFH)))
        check(flags & 2 and delegated is None, "unconfirmed OPEN granted a delegation")
        put = words(PUTFH) + opaque(file)
        reply = client.call(put, words(OPEN_CONFIRM) + state + words(1))
        expect_op(reply, PUTFH)
        expect_op(reply, OPEN_CONFIRM)
        for sequence in range(2, 22):
            args = delegation_open(clientid, sequence, 1)
            state, _, flags, kind, delegated = delegation_result(client.call(*args, words(GETFH)))
            if delegated is not None:
                break
            time.sleep(0.01)
        check(flags & 2 == 0 and kind == 1 and delegated is not None and state != delegated,
              "confirmed OPEN did not grant a distinct delegation")
        reply = client.call(put, words(CLOSE, sequence + 1) + state)
        expect_op(reply, PUTFH)
        expect_op(reply, CLOSE)
        reply = client.call(put, words(READ) + delegated + read_args)
        expect_op(reply, PUTFH)
        expect_op(reply, READ)
        contents = reply.read()
        check(contents == words(0) + opaque(bytes(range(8))), "legacy delegated READ returned bad data")
        if control is not None:
            control.write_bytes(opaque(file) + contents)
            return

        contender = LegacyClient()
        writer = contender.setclientid(owner=b"legacy-delegation-contender")
        expect_op(contender.call(words(SETCLIENTID_CONFIRM) + writer), SETCLIENTID_CONFIRM)
        reply = contender.call(*delegation_open(writer[:8], 0, 2), status=DELAY)
        expect_op(reply, PUTROOTFH)
        check(read_words(reply, 2) == (OPEN, DELAY), "conflicting OPEN did not trigger recall")
        if disconnect:
            with listener.accept()[0] as conn:
                conn.settimeout(5)
                with conn.makefile("rb") as stream:
                    read_record(stream)
                # Close the request stream without sending an RPC reply.
            for _ in range(100):
                with socket.create_connection(("127.0.0.1", 12049), timeout=5) as conn, \
                        conn.makefile("rb") as stream:
                    client.queue(conn, client.compound(words(RENEW) + clientid))
                    result = read_record(stream)
                read_words(result, 6)
                (status,) = read_words(result, 1)
                if status != 0:
                    check(status == CB_PATH_DOWN, "RENEW returned the wrong callback error")
                    break
                time.sleep(0.01)
            else:
                raise AssertionError("RENEW did not report a failed callback")
        else:
            first_xid = callback_reply(listener, file=file, state=delegated, status=DELAY)
            second_xid = callback_reply(listener, file=file, state=delegated)
            check(first_xid != second_xid, "recall retry reused the RPC XID")
        returning = words(DELEGRETURN) + delegated
        if fail_return:
            reply = client.call(put, returning, status=IO)
            expect_op(reply, PUTFH)
            check(reply.read() == words(DELEGRETURN, IO), "injected DELEGRETURN reply was invalid")
            reply = client.call(put, words(READ) + delegated + read_args)
            expect_op(reply, PUTFH)
            expect_op(reply, READ)
            check(reply.read() == contents, "injected failure discarded the delegation")
        reply = client.call(put, returning)
        expect_op(reply, PUTFH)
        expect_op(reply, DELEGRETURN)
        expect_op(client.call(words(RENEW) + clientid), RENEW)
        reply = contender.call(*delegation_open(writer[:8], 1, 2), words(GETFH))
        writer_state, _, _, _, _ = delegation_result(reply)
        if disconnect:
            return

        reply = contender.call(put, words(OPEN_CONFIRM) + writer_state + words(2))
        expect_op(reply, PUTFH)
        expect_op(reply, OPEN_CONFIRM)
        confirmed = reply.read(16)
        reply = contender.call(put, words(CLOSE, 3) + confirmed)
        expect_op(reply, PUTFH)
        expect_op(reply, CLOSE)
        change, size = getattr_probe(contender, put)
        reply = client.call(*delegation_open(clientid, sequence + 2, 3), words(GETFH))
        _, _, _, kind, delegated = delegation_result(reply)
        check(kind == 2 and delegated is not None, "confirmed OPEN did not grant a write delegation")
        check(getattr_probe(contender, put) is None, "legacy GETATTR did not wait for CB_GETATTR")
        callback_reply(listener, file=file, attrs=(change + 1, size + 500),
                       before_reply=replace_callback)
        deadline = time.monotonic() + 5
        while not select.select([listener], [], [], 0)[0]:
            check(getattr_probe(contender, put) is None, "GETATTR used attributes from a superseded callback")
            check(time.monotonic() < deadline, "GETATTR did not query the restored callback")
            time.sleep(0.01)
        callback_reply(listener, file=file, attrs=(change + 1, size + 40))
        actual_change, actual_size = wait_getattr(contender, put)
        check(actual_change > change and actual_size == size + 40,
              "legacy CB_GETATTR did not report delegated attributes")
        payload = b"write-delegation"
        offset = 32
        reply = client.call(put, words(WRITE) + delegated + struct.pack("!QI", offset, 2) + opaque(payload))
        expect_op(reply, PUTFH)
        expect_op(reply, WRITE)
        check(read_words(reply, 2) == (len(payload), 2), "legacy delegated WRITE sent an invalid reply")
        reply = client.call(put, words(READ) + delegated + struct.pack("!QI", offset, len(payload)))
        expect_op(reply, PUTFH)
        expect_op(reply, READ)
        check(reply.read() == words(0) + opaque(payload), "legacy delegated WRITE did not persist")
        for sequence in (4, 5):
            reply = contender.call(*delegation_open(writer[:8], sequence, 2), status=DELAY)
            expect_op(reply, PUTROOTFH)
            check(reply.read() == words(OPEN, DELAY), "conflicting OPEN bypassed the recall")
            if sequence == 4:
                callback_reply(listener, file=file, state=delegated, status=DELAY,
                               before_reply=replace_callback)
                check(not select.select([listener], [], [], 0.2)[0],
                      "superseded CB_RECALL retried on the restored endpoint")
            else:
                callback_reply(listener, file=file, state=delegated)
        reply = client.call(put, words(DELEGRETURN) + delegated)
        expect_op(reply, PUTFH)
        expect_op(reply, DELEGRETURN)


def lease_expiry():
    c = LegacyClient()
    client = c.setclientid()
    expect_op(c.call(words(SETCLIENTID_CONFIRM) + client), SETCLIENTID_CONFIRM)
    open_file = words(OPEN, 0, 1, 0) + client[:8] + opaque(b"expiry-open")
    open_file += words(0, 0) + opaque(b"data")
    reply = c.call(words(PUTROOTFH), open_file, words(GETFH))
    expect_op(reply, PUTROOTFH)
    expect_op(reply, OPEN)
    state = reply.read(16)
    reply.read(20)
    flags, attrs, delegation = read_words(reply, 3)
    check(flags & 2 and attrs == 0 and delegation == 0, "invalid OPEN result")
    expect_op(reply, GETFH)
    put = words(PUTFH) + opaque(read_opaque(reply))
    reply = c.call(put, words(OPEN_CONFIRM) + state + words(1))
    expect_op(reply, PUTFH)
    expect_op(reply, OPEN_CONFIRM)
    state = reply.read(16)
    read_args = struct.pack("!QI", 0, 1)
    wrong_state = state[:-1] + bytes([state[-1] ^ 1])
    reply = c.call(put, words(READ) + wrong_state + read_args, status=BAD_STATEID)
    expect_op(reply, PUTFH)
    check(reply.read() == words(READ, BAD_STATEID), "READ accepted an unknown state ID")

    renew = words(RENEW) + client[:8]
    time.sleep(1.25)
    expect_op(c.call(renew), RENEW)
    time.sleep(1.25)
    expect_op(c.call(renew), RENEW)
    time.sleep(2.1)
    check(read_words(c.call(renew, status=EXPIRED), 2) == (RENEW, EXPIRED),
          "expired client could renew")
    reply = c.call(put, words(READ) + state + read_args, status=EXPIRED)
    expect_op(reply, PUTFH)
    check(reply.read() == words(READ, EXPIRED), "READ accepted an expired state ID")
    other = c.setclientid(owner=b"live-lock-client")
    expect_op(c.call(words(SETCLIENTID_CONFIRM) + other), SETCLIENTID_CONFIRM)
    check_new_lock_error(c, put, state, other[:8], EXPIRED)


def hold_kernel_lock(mount, control):
    def await_marker(name):
        deadline = time.monotonic() + 30
        while not (control / name).exists():
            check(time.monotonic() < deadline, f"timed out waiting for {name}")
            time.sleep(0.05)

    with (mount / "kernel-reclaim").open("r+b", buffering=0) as file:
        fcntl.lockf(file, fcntl.LOCK_EX | fcntl.LOCK_NB, 32)
        (control / "ready").touch()
        await_marker("restart")
        file.write(b"after restart!\n")
        os.fsync(file.fileno())
        (control / "written").touch()
        await_marker("release")
        fcntl.lockf(file, fcntl.LOCK_UN, 32)


def probe_kernel_lock(*, held):
    observer = LegacyClient(auth_sys=True)
    # Each probe process begins at the same RPC XID. Use a different
    # client identity so the second LOCKT is evaluated as a new request.
    name = b"kernel-lock-held" if held else b"kernel-lock-released"
    identity = observer.setclientid(owner=name)
    expect_op(observer.call(words(SETCLIENTID_CONFIRM) + identity), SETCLIENTID_CONFIRM)
    root = words(PUTROOTFH)
    lookup = words(LOOKUP) + opaque(b"kernel-reclaim")
    lock_test = lock_args(LOCKT, WRITE_LOCK, 0, 32) + identity[:8] + opaque(b"observer")
    reply = observer.call(root, lookup, lock_test, status=DENIED if held else 0)
    expect_op(reply, PUTROOTFH)
    expect_op(reply, LOOKUP)
    if held:
        check(read_words(reply, 2) == (LOCKT, DENIED), "server lost the reclaimed kernel lock")
        start, length, kind = struct.unpack("!QQI", reply.read(20))
        check((start, length, kind) == (0, 32, WRITE_LOCK), "server reclaimed the wrong lock range")
    else:
        expect_op(reply, LOCKT)
        check(reply.read() == b"", "server kept the released kernel lock")


if __name__ == "__main__":
    if sys.argv[1] == "kernel-hold":
        hold_kernel_lock(Path(sys.argv[2]), Path(sys.argv[3]))
    elif sys.argv[1] == "kernel-probe":
        probe_kernel_lock(held=sys.argv[2] == "held")
    elif sys.argv[1] == "client-collision":
        check_client_collision()
    elif sys.argv[1] in ("delegation", "delegation-path-down"):
        delegation(None, disconnect=sys.argv[1] == "delegation-path-down",
                   fail_return=sys.argv[1] == "delegation")
    elif sys.argv[1] in ("delegation-seed", "delegation-reclaim"):
        delegation(Path(sys.argv[2]), reclaim=sys.argv[1] == "delegation-reclaim")
    elif sys.argv[1] == "probe-faults":
        check_probe_faults(Path(sys.argv[2]))
    elif sys.argv[1] == "expiry":
        lease_expiry()
    elif sys.argv[1] in ("seed", "reclaim"):
        restart_reclaim(Path(sys.argv[2]), restarting=sys.argv[1] == "reclaim")
    else:
        exercise(Path(sys.argv[1]))
