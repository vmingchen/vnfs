"""Exercise delegation stateids, callback recall, and revocation on loopback."""

from contextlib import ExitStack
from io import BytesIO
from pathlib import Path
import os
import select
import socket
import struct
import sys
import time

from locking import close_file, handle, transact
from offload import CALLBACK_PROGRAM, CB_SEQUENCE, BackchannelClient, destroy_callback_session
from offload import REP_TOO_BIG_TO_CACHE, read_opaque, read_record
from replay import CB_PATH_DOWN, COMMIT, Client, GETFH, OPEN, PUTFH, PUTROOTFH, READ, SEQUENCE, TAG, WRITE
from replay import check, expect_op, opaque, read_words, words

CLOSE, DELEGRETURN, FREE_STATEID, TEST_STATEID, CB_RECALL = 4, 8, 45, 55, 4
DELAY, GRACE, LOCKS_HELD, BAD_STATEID, DELEG_REVOKED = 10008, 10013, 10037, 10025, 10087
IO, BADSESSION = 5, 10052
BACKCHANNEL_CTL = 40
RECALLABLE_STATE_REVOKED, RESTART_RECLAIM_NEEDED = 0x40, 0x100
READ_DELEGATION, WRITE_DELEGATION = 1, 2
READ_TIMESTAMPS, WRITE_TIMESTAMPS = 4, 5
WANT_TIMESTAMPS = 0x100000
SETATTR, IO_ADVISE, OPENMODE, INVAL = 34, 63, 10038, 22
DELEGATED_TIMES = (1 << (84 - 64)) | (1 << (85 - 64))
NORMAL_TIMES = (1 << (47 - 32)) | (1 << (52 - 32)) | (1 << (53 - 32))
OPEN_ARGUMENTS = 1 << (86 - 64)
GETATTR, CB_GETATTR, CHANGE_SIZE = 9, 3, (1 << 3) | (1 << 4)
WANT_READ, WANT_WRITE = 0x100, 0x200
NONE_EXT, CONTENTION, RESOURCE = 3, 1, 2
NOT_SUPP_FTYPE = 3


def open_args(client, access, want=0, *, claim=None):
    args = words(OPEN, 0, access | want, 0) + client.client_id + opaque(b"owner") + words(0)
    return args + (words(0) + opaque(b"data") if claim is None else claim)


def opened(client, access, want=0, *, denial=None):
    reply = client.call(words(PUTROOTFH), open_args(client, access, want), words(GETFH))
    expect_op(reply, PUTROOTFH)
    expect_op(reply, OPEN)
    state = reply.read(16)
    reply.read(24)
    (attrs,) = read_words(reply, 1)
    reply.read(attrs * 4)
    (kind,) = read_words(reply, 1)
    delegation = None
    if kind in (READ_DELEGATION, WRITE_DELEGATION, READ_TIMESTAMPS, WRITE_TIMESTAMPS):
        delegation = reply.read(16)
        check(read_words(reply, 1) == (0,), "unexpected immediate recall")
        if kind in (WRITE_DELEGATION, WRITE_TIMESTAMPS):
            check(read_words(reply, 1) == (1,), "invalid write delegation space limit")
            reply.read(8)
        read_words(reply, 3)
        check(read_opaque(reply) == b"OWNER@", "wrong delegation permission ACE")
    if denial is not None:
        check(kind == NONE_EXT and read_words(reply, 1) == (denial,),
              "expected the requested delegation denial")
        if denial in (CONTENTION, RESOURCE):
            check(read_words(reply, 1) == (0,), "unexpected delegation notification")
    expect_op(reply, GETFH)
    return state, read_opaque(reply), kind, delegation


def expect_error(reply, op, status):
    check(read_words(reply, 2) == (op, status), f"operation {op} did not return {status}")


def test_stateid(client, state, expected):
    reply = transact(client, words(TEST_STATEID, 1) + state)
    expect_op(reply, TEST_STATEID)
    check(read_words(reply, 2) == (1, expected), "TEST_STATEID returned the wrong result")


def recall(client, expected_state, expected_fh, sequence=1, *, reply_session=None, acknowledge=True,
           program=CALLBACK_PROGRAM):
    reply = read_record(client.stream)
    (xid,) = read_words(reply, 1)
    check(read_words(reply, 5) == (0, 2, program, 1, 1), "invalid callback RPC header")
    check(read_words(reply, 4) == (0, 0, 0, 0), "unexpected callback authentication")
    check(read_opaque(reply) == b"", "unexpected recall tag")
    check(read_words(reply, 4) == (client.minor, 0, 2, CB_SEQUENCE), "invalid recall compound")
    check(reply.read(16) == client.session, "recall session mismatch")
    check(read_words(reply, 5) == (sequence, 0, 0, 1, 0), "incorrect recall sequence")
    check(read_words(reply, 1) == (CB_RECALL,), "missing CB_RECALL")
    check(reply.read(16) == expected_state, "recall stateid mismatch")
    check(read_words(reply, 1) == (0,), "recall requested truncation")
    check(read_opaque(reply) == expected_fh and reply.read() == b"", "recall filehandle mismatch")
    if acknowledge:
        response = words(xid, 1, 0, 0, 0, 0, 0) + opaque(b"")
        session = client.session if reply_session is None else reply_session
        response += words(2, CB_SEQUENCE, 0) + session + words(sequence, 0, 0, 0, CB_RECALL, 0)
        client.conn.sendall(words(0x80000000 | len(response)) + response)


def getattr_probe(client, put, *, timestamps=False):
    bitmap = words(2, CHANGE_SIZE, NORMAL_TIMES) if timestamps else words(1, CHANGE_SIZE)
    get = words(GETATTR) + bitmap
    if client.minor:
        client.sequence += 1
        request = client.request(0, client.sequence, put, get)
    else:
        request = client.compound(put, get)
    with socket.create_connection(("127.0.0.1", 12049), timeout=5) as conn, conn.makefile("rb") as stream:
        xid = client.queue(conn, request)
        reply = read_record(stream)
    check(read_words(reply, 6) == (xid, 1, 0, 0, 0, 0), "GETATTR RPC failed")
    (status,) = read_words(reply, 1)
    check(read_opaque(reply) == TAG, "GETATTR returned the wrong tag")
    check(read_words(reply, 1) == (3 if client.minor else 2,), "unexpected GETATTR operation count")
    if client.minor:
        client.expect_sequence(reply, 0, client.sequence)
    expect_op(reply, PUTFH)
    expect_error(reply, GETATTR, status)
    if status == DELAY:
        check(reply.read() == b"", "unexpected GETATTR error payload")
        return None
    check(status == 0, f"GETATTR returned {status}")
    check(reply.read(len(bitmap)) == bitmap, "wrong GETATTR bitmap")
    attrs = struct.unpack("!QQqIqIqI" if timestamps else "!QQ", read_opaque(reply))
    check(reply.read() == b"", "unexpected GETATTR payload")
    return attrs


def wait_getattr(client, put, *, timestamps=False):
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        attrs = getattr_probe(client, put, timestamps=timestamps)
        if attrs is not None:
            return attrs
        time.sleep(0.01)
    raise AssertionError("delegated GETATTR kept returning DELAY")


def getattr_reply(client, file, sequence, change, size, *, invalid=False, times=None, acknowledge=True):
    request = read_record(client.stream)
    (xid,) = read_words(request, 1)
    check(read_words(request, 5) == (0, 2, CALLBACK_PROGRAM, 1, 1), "invalid CB_GETATTR header")
    check(read_words(request, 4) == (0, 0, 0, 0), "unexpected CB_GETATTR authentication")
    check(read_opaque(request) == b"", "unexpected CB_GETATTR tag")
    check(read_words(request, 4) == (client.minor, 0, 2, CB_SEQUENCE), "invalid CB_GETATTR compound")
    check(request.read(16) == client.session, "wrong CB_GETATTR session")
    check(read_words(request, 6) == (sequence, 0, 0, 1, 0, CB_GETATTR), "wrong CB_GETATTR slot")
    check(read_opaque(request) == file, "wrong CB_GETATTR filehandle")
    bitmap = words(3, CHANGE_SIZE, 0, DELEGATED_TIMES) if times else words(1, CHANGE_SIZE)
    check(request.read() == bitmap, "wrong CB_GETATTR bitmap")
    response = words(xid, 1, 0, 0, 0, 0, 0) + opaque(b"")
    response += words(2, CB_SEQUENCE, 0) + client.session + words(sequence, 0, 0, 0, CB_GETATTR, 0)
    attributes = struct.pack("!QQ", change, size)
    if times:
        attributes += struct.pack("!qIqI", *times)
    response += bitmap + opaque(attributes[:8] if invalid else attributes)
    if acknowledge:
        client.conn.sendall(words(0x80000000 | len(response)) + response)


def delegated_getattr(minor, *, invalid=False):
    with ExitStack() as stack:
        conn = stack.enter_context(socket.create_connection(("127.0.0.1", 12049), timeout=5))
        owner = BackchannelClient(conn, stack.enter_context(conn.makefile("rb")), minor)
        reader = Client(minor, owner=b"contending-getattr")
        file = handle(reader)
        put = words(PUTFH) + opaque(file)
        change, size = getattr_probe(reader, put)
        _, opened_file, kind, delegated = opened(owner, 3, WANT_WRITE)
        check(kind == WRITE_DELEGATION and file == opened_file, "missing write delegation")

        if minor >= 2:
            advice = words(IO_ADVISE) + delegated + struct.pack("!QQ", 0, 1024) + words(1, 2)
            reply = transact(owner, put, advice)
            expect_op(reply, IO_ADVISE)
            check(reply.read() == words(1, 0), "IO_ADVISE returned unexpected accepted hints")
            expect_error(transact(reader, put, advice, status=BAD_STATEID), IO_ADVISE, BAD_STATEID)

        invalid_setattr = words(SETATTR) + bytes(16) + words(1, 1 << 1) + opaque(words(1))
        expect_error(transact(reader, put, invalid_setattr, status=INVAL), SETATTR, INVAL)
        check(not select.select([conn], [], [], 0)[0], "rejected SETATTR recalled the delegation")

        check(getattr_probe(reader, put) is None, "GETATTR did not wait for CB_GETATTR")
        check(select.select([conn], [], [], 5)[0], "server did not send CB_GETATTR")
        check(getattr_probe(reader, put) is None, "GETATTR did not coalesce with the pending callback")
        getattr_reply(owner, file, 1, change, size)
        check(wait_getattr(reader, put) == (change, size), "clean delegation changed backing attributes")
        # A client may reuse its change attribute throughout a delegation.
        previous = change
        for sequence in (2, 3):
            check(getattr_probe(reader, put) is None, "fresh GETATTR did not consult the delegation")
            getattr_reply(owner, file, sequence, change + 1, size + sequence)
            modified, delegated_size = wait_getattr(reader, put)
            check(modified > previous and delegated_size == size + sequence,
                  "dirty delegation did not report new change and delegated size")
            previous = modified

        check(getattr_probe(reader, put) is None, "failed CB_GETATTR should delay GETATTR")
        recall_sequence = 4
        if invalid:
            getattr_reply(owner, file, 4, change, size, invalid=True)
            recall_sequence += 1
        deadline = time.monotonic() + 5
        while not select.select([conn], [], [], 0.01)[0]:
            check(time.monotonic() < deadline, "CB_GETATTR failure did not trigger CB_RECALL")
            check(getattr_probe(reader, put) is None, "read attributes before failed callback recall")
        recall(owner, delegated, file, sequence=recall_sequence)
        expect_op(transact(owner, put, words(DELEGRETURN) + delegated), DELEGRETURN)
        check(getattr_probe(reader, put)[1] == size, "callback size was applied to the backing file")


def delegation_timestamps(export):
    path = export / "data"
    with ExitStack() as stack:
        conn = stack.enter_context(socket.create_connection(("127.0.0.1", 12049), timeout=5))
        owner = BackchannelClient(conn, stack.enter_context(conn.makefile("rb")), 2)
        observer = Client(2, owner=b"timestamps-observer")
        file = handle(observer)
        put = words(PUTFH) + opaque(file)
        open_args = words(3, 0, 0, OPEN_ARGUMENTS)
        reply = transact(observer, put, words(GETATTR) + open_args)
        expect_op(reply, GETATTR)
        check(reply.read() == open_args + opaque(words(1, 3, 1, 3, 1, 0x10ff00, 0, 0)),
              "OPEN_ARGUMENTS omitted timestamp delegations")

        for callback_sequence, (access, want, expected) in enumerate(
            ((1, WANT_READ, READ_TIMESTAMPS), (3, WANT_WRITE, WRITE_TIMESTAMPS)), start=1
        ):
            os.utime(path, ns=(1_700_000_000_000_000_000,) * 2)
            before = getattr_probe(observer, put, timestamps=True)
            state, actual_file, kind, delegation = opened(owner, access, want | WANT_TIMESTAMPS)
            check(actual_file == file and kind == expected and delegation != state,
                  "OPEN did not negotiate timestamp delegation")
            check(getattr_probe(observer, put, timestamps=True) is None, "GETATTR skipped callback")
            atime = (1_700_000_002, 123)
            mtime = (1_700_000_003, 456)
            getattr_reply(owner, file, callback_sequence, before[0], before[1], times=(*atime, *mtime))
            attrs = wait_getattr(observer, put, timestamps=True)
            check(attrs[2:4] == atime, "delegation access time was lost")
            check(attrs[6:8] == (mtime if access == 3 else before[6:8]),
                  "wrong delegation modification time")
            if access == 1:
                check(attrs[0] == before[0] and attrs[4:6] == before[4:6],
                      "read timestamp delegation changed the change attribute or metadata time")

            def return_times(stateid, attrs, payload, *, status=0):
                op = words(SETATTR) + stateid + attrs + opaque(payload)
                reply = transact(owner, put, op, status=status)
                expect_error(reply, SETATTR, status)
                if status == 0:
                    check(reply.read() == attrs, "SETATTR did not acknowledge timestamp attributes")
                else:
                    check(reply.read() == words(0), "failed SETATTR applied timestamp attributes")

            bitmap = words(3, 0, 0, DELEGATED_TIMES)
            access_time = words(3, 0, 0, 1 << 20)
            modify_time = words(3, 0, 0, 1 << 21)
            # 104 bytes through SETATTR status, plus room for only two bitmap words.
            small = Client(2, owner=owner.owner, complete=False, reply_limits=(512, 116))
            small.backchannel_down = False
            old_time = path.stat().st_atime_ns
            op = words(SETATTR) + delegation + access_time + opaque(struct.pack("!qI", atime[0] + 1, 0))
            reply = transact(small, put, op, status=REP_TOO_BIG_TO_CACHE)
            check(reply.read() == words(SETATTR, REP_TOO_BIG_TO_CACHE, 0), "oversized SETATTR returned attrs")
            check(path.stat().st_atime_ns == old_time, "oversized SETATTR changed the file")
            expect_error(transact(owner, put, words(GETATTR) + bitmap, status=INVAL), GETATTR, INVAL)
            return_times(state, access_time, struct.pack("!qI", *atime), status=BAD_STATEID)
            return_times(delegation, access_time, struct.pack("!qI", atime[0], 1_000_000_000), status=INVAL)
            if access == 1:
                return_times(delegation, modify_time, struct.pack("!qI", *mtime), status=OPENMODE)
                return_times(delegation, access_time, struct.pack("!qI", *atime))
            else:
                return_times(delegation, bitmap, struct.pack("!qIqI", *atime, *mtime))
            # An out-of-order client timestamp cannot move the file backwards.
            return_times(delegation, access_time, struct.pack("!qI", atime[0] - 10, 0))
            if access == 3:
                earliest = time.time_ns()
                return_times(delegation, access_time, struct.pack("!qI", 4_000_000_000, 0))
                actual = path.stat().st_atime_ns
                check(earliest <= actual <= time.time_ns(), "future timestamp was not clamped")
                atime = divmod(actual, 1_000_000_000)
            expect_op(transact(owner, put, words(DELEGRETURN) + delegation), DELEGRETURN)
            expect_op(transact(owner, put, words(CLOSE, 0) + state), CLOSE)
            attrs = getattr_probe(observer, put, timestamps=True)
            check(attrs[2:4] == atime, "DELEGRETURN lost the access time")
            check(attrs[0] == before[0] and attrs[4:6] == before[4:6],
                  "older delegated time or atime-only return advanced the metadata clock")
            check(attrs[6:8] == (mtime if access == 3 else before[6:8]),
                  "DELEGRETURN lost the modification time")


def recovery(control, *, restart, timestamps=False):
    kind_wanted = READ_TIMESTAMPS if timestamps else READ_DELEGATION
    want = WANT_READ | (WANT_TIMESTAMPS if timestamps else 0)
    with ExitStack() as stack:
        conn = stack.enter_context(socket.create_connection(("127.0.0.1", 12049), timeout=5))
        owner = BackchannelClient(conn, stack.enter_context(conn.makefile("rb")), complete=not restart)
        if not restart:
            state, file, kind, delegated = opened(owner, 1, want)
            check(kind == kind_wanted and delegated != state, "missing persisted delegation")
            put = words(PUTFH) + opaque(file)
            expect_op(transact(owner, put, words(CLOSE, 0) + state), CLOSE)
            # Leave only the delegation live and record its visible data.
            read = words(READ) + delegated + struct.pack("!QI", 0, 8)
            reply = transact(owner, put, read)
            expect_op(reply, READ)
            control.write_bytes(opaque(file) + reply.read())
            return
        owner.sequence_flags = RESTART_RECLAIM_NEEDED
        saved = BytesIO(control.read_bytes())
        put = words(PUTFH) + opaque(read_opaque(saved))
        expected = saved.read()
        expect_error(transact(owner, words(PUTROOTFH), open_args(owner, 1), status=GRACE), OPEN, GRACE)
        claim = open_args(owner, 1, claim=words(1, kind_wanted))
        # Reclaim can grant a delegation even without a WANT flag. A rejected
        # reply must leave the delegation available for another session.
        small = Client(2, owner=owner.owner, complete=False, reply_limits=(512, 160))
        small.backchannel_down = False
        small.sequence_flags = RESTART_RECLAIM_NEEDED
        expect_error(transact(small, put, claim, status=REP_TOO_BIG_TO_CACHE), OPEN, REP_TOO_BIG_TO_CACHE)
        reply = transact(owner, put, claim)
        expect_op(reply, OPEN)
        state = reply.read(16)
        reply.read(24)
        attrs, kind = read_words(reply, 2)
        check(attrs == 0 and kind == kind_wanted, "CLAIM_PREVIOUS did not restore the delegation")
        delegated = reply.read(16)
        check(delegated != state, "reclaim returned an open stateid as the delegation")
        expect_op(transact(owner, put, open_args(owner, 1, claim=words(5) + delegated)), OPEN)
        expect_op(transact(owner, words(58, 0)), 58)
        owner.sequence_flags = 0
        test_stateid(owner, delegated, 0)
        read = words(READ) + delegated + struct.pack("!QI", 0, 8)
        reply = transact(owner, put, read)
        expect_op(reply, READ)
        check(reply.read() == expected, "reclaimed delegation did not preserve the file contents")
        expect_op(transact(owner, put, words(DELEGRETURN) + delegated), DELEGRETURN)


def exercise(minor):
    with ExitStack() as stack:
        conn = stack.enter_context(socket.create_connection(("127.0.0.1", 12049), timeout=5))
        owner = BackchannelClient(conn, stack.enter_context(conn.makefile("rb")), minor)
        fore = owner.forechannel()
        # Send control over a different connection from the bound backchannel.
        # Replaying it must not move the callback to the forechannel.
        control = words(BACKCHANNEL_CTL, CALLBACK_PROGRAM + 1, 1, 0)
        expect_op(transact(owner, control), BACKCHANNEL_CTL)
        retry = owner.send(owner.request(0, owner.sequence, control), 2)
        owner.expect_sequence(retry, 0, owner.sequence)
        expect_op(retry, BACKCHANNEL_CTL)
        invalid = words(BACKCHANNEL_CTL, CALLBACK_PROGRAM, 0)
        expect_error(transact(owner, invalid, status=INVAL), BACKCHANNEL_CTL, INVAL)
        contender = Client(minor, owner=b"contending-writer")
        other_state, file, _, _ = opened(contender, 1, WANT_READ, denial=RESOURCE)
        state, _, _, _ = opened(owner, 1, WANT_READ, denial=CONTENTION)
        put = words(PUTFH) + opaque(file)
        expect_op(transact(owner, put, words(CLOSE, 0) + state), CLOSE)
        expect_op(transact(contender, put, words(CLOSE, 0) + other_state), CLOSE)
        if minor == 1:
            expect_error(transact(owner, words(PUTROOTFH),
                                  open_args(owner, 1, WANT_READ | WANT_TIMESTAMPS), status=INVAL),
                         OPEN, INVAL)
        state, file, kind, delegated = opened(fore, 1, WANT_READ)
        check(kind == READ_DELEGATION and delegated != state, "missing distinct read delegation")
        put = words(PUTFH) + opaque(file)
        test_stateid(owner, delegated, 0)
        expect_error(transact(owner, words(FREE_STATEID) + delegated, status=LOCKS_HELD),
                     FREE_STATEID, LOCKS_HELD)
        expect_op(transact(owner, put, words(CLOSE, 0) + state), CLOSE)
        read = words(READ) + delegated + struct.pack("!QI", 0, 8)
        reply = transact(owner, put, read)
        expect_op(reply, READ)
        check(reply.read() == words(0) + opaque(bytes(range(8))), "delegation did not survive CLOSE")
        claim = words(5) + delegated
        expect_op(transact(owner, put, open_args(owner, 1, claim=claim)), OPEN)

        commit = words(COMMIT, 0, 0, 0)
        injected = transact(contender, put, commit, status=IO)
        expect_error(injected, COMMIT, IO)
        check(injected.read() == b"", "faulted COMMIT returned a verifier")
        reply = transact(contender, put, commit)
        expect_op(reply, COMMIT)
        read_verifier = reply.read()
        check(len(read_verifier) == 8, "COMMIT with a read delegation omitted its verifier")
        check(not select.select([conn], [], [], 0)[0], "COMMIT recalled the read delegation")

        expect_error(transact(contender, words(PUTROOTFH), open_args(contender, 2), status=DELAY),
                     OPEN, DELAY)
        recall(owner, delegated, file, program=CALLBACK_PROGRAM + 1)
        expect_error(transact(contender, put, words(DELEGRETURN) + delegated, status=BAD_STATEID),
                     DELEGRETURN, BAD_STATEID)
        request = words(DELEGRETURN) + delegated
        expect_error(transact(owner, put, request, status=IO), DELEGRETURN, IO)
        test_stateid(owner, delegated, 0)
        expect_op(transact(owner, put, request), DELEGRETURN)
        test_stateid(owner, delegated, BAD_STATEID)
        other_state, _, _, _ = opened(contender, 2)
        expect_op(transact(contender, put, words(CLOSE, 0) + other_state), CLOSE)

        _, _, kind, delegated = opened(owner, 3, WANT_WRITE)
        check(kind == WRITE_DELEGATION, "missing write delegation")
        write = words(WRITE) + delegated + struct.pack("!QI", 0, 0) + opaque(b"delegated")
        reply = transact(owner, put, write)
        expect_op(reply, WRITE)
        check(read_words(reply, 2) == (len(b"delegated"), 0), "delegated write was not unstable")
        check(reply.read() == read_verifier, "delegated write changed the verifier")
        reply = transact(contender, put, words(COMMIT, 0, 2, 3))
        expect_op(reply, COMMIT)
        check(reply.read() == read_verifier, "ranged COMMIT changed the WRITE verifier")
        check(not select.select([conn], [], [], 0)[0], "COMMIT recalled the write delegation")

        read_any = words(READ) + bytes(16) + struct.pack("!QI", 0, 9)
        expect_error(transact(contender, put, read_any, status=DELAY), READ, DELAY)

        # The second CB_RECALL is faulted. Refresh the client's lease while
        # the recall deadline expires to distinguish revocation from expiry.
        time.sleep(1.15)
        test_stateid(owner, delegated, 0)
        expect_error(transact(contender, put, read_any, status=DELAY), READ, DELAY)
        time.sleep(1)
        reply = transact(contender, put, read_any)
        expect_op(reply, READ)
        check(reply.read() == words(0) + opaque(b"delegated"), "read after revocation returned bad data")
        owner.sequence_flags = RECALLABLE_STATE_REVOKED
        test_stateid(owner, delegated, DELEG_REVOKED)
        expect_error(transact(owner, put, write, status=DELEG_REVOKED), WRITE, DELEG_REVOKED)
        expect_op(transact(owner, words(FREE_STATEID) + delegated), FREE_STATEID)
        owner.sequence_flags = 0
        test_stateid(owner, delegated, BAD_STATEID)


def getattr_after_rebind(minor, *, expiry_lease=None):
    with ExitStack() as stack:
        conn = stack.enter_context(socket.create_connection(("127.0.0.1", 12049), timeout=5))
        owner = BackchannelClient(conn, stack.enter_context(conn.makefile("rb")), minor)
        fore = owner.forechannel()
        reader = Client(minor, owner=b"getattr-after-rebind")
        file = handle(reader)
        put = words(PUTFH) + opaque(file)
        change, size = getattr_probe(reader, put)
        _, _, kind, delegated = opened(owner, 3, WANT_WRITE)
        check(kind == WRITE_DELEGATION, "missing delegation for GETATTR callback replay")
        requested_at = time.monotonic()
        check(getattr_probe(reader, put) is None, "GETATTR did not issue a callback")
        getattr_reply(owner, file, 1, change + 1, size + 40, acknowledge=False)
        conn.shutdown(socket.SHUT_RDWR)

        deadline = time.monotonic() + 8
        while True:
            fore.sequence += 1
            reply = fore.send(fore.request(0, fore.sequence), 1)
            expect_op(reply, SEQUENCE)
            check(reply.read(16) == fore.session, "SEQUENCE returned the wrong session")
            if read_words(reply, 5)[4] & CB_PATH_DOWN:
                break
            check(time.monotonic() < deadline, "GETATTR callback loss was not detected")
            check(getattr_probe(reader, put) is None, "pending GETATTR returned stale attributes")
            time.sleep(0.05)
        check(getattr_probe(reader, put) is None, "missing callback did not delay GETATTR")
        if expiry_lease is not None:
            fore.backchannel_down = True
            deadline = requested_at + expiry_lease + 0.25
            while time.monotonic() < deadline:
                check(fore.call().read() == b"", "unexpected keepalive data")
                check(getattr_probe(reader, put) is None, "pending GETATTR returned stale attributes")
                time.sleep(0.1)
            check(getattr_probe(reader, put) is None, "GETATTR skipped recall after its retry deadline")

        replacement = stack.enter_context(socket.create_connection(("127.0.0.1", 12049), timeout=5))
        owner.rebind(replacement, stack.enter_context(replacement.makefile("rb")))
        getattr_reply(owner, file, 1, change + 1, size + 40)
        if expiry_lease is None:
            actual_change, actual_size = wait_getattr(reader, put)
            check(actual_change > change and actual_size == size + 40,
                  "GETATTR discarded the replayed callback attributes")
        else:
            check(getattr_probe(reader, put) is None, "expired query preempted recall after rebind")
            recall(owner, delegated, file, sequence=2)
        expect_op(transact(owner, put, words(DELEGRETURN) + delegated), DELEGRETURN)


def getattr_after_session_loss(minor):
    with ExitStack() as stack:
        def connection():
            conn = stack.enter_context(socket.create_connection(("127.0.0.1", 12049), timeout=5))
            return conn, stack.enter_context(conn.makefile("rb"))

        owner = BackchannelClient(*connection(), minor)
        reader = Client(minor, owner=b"getattr-after-session-loss")
        file = handle(reader)
        put = words(PUTFH) + opaque(file)
        change, size = getattr_probe(reader, put)
        _, _, kind, delegated = opened(owner, 3, WANT_WRITE)
        check(kind == WRITE_DELEGATION, "missing delegation for GETATTR failover")
        alternate = BackchannelClient(*connection(), minor, owner=owner.owner, complete=False)
        check(alternate.client_id == owner.client_id and alternate.session != owner.session,
              "replacement backchannel belongs to another client")
        check(getattr_probe(reader, put) is None, "GETATTR did not issue a callback")
        getattr_reply(owner, file, 1, change + 1, size + 40, acknowledge=False)
        owner.conn.shutdown(socket.SHUT_RDWR)

        destroy_callback_session(owner)

        check(getattr_probe(reader, put) is None, "replacement callback was not pending")
        getattr_reply(alternate, file, 1, change + 1, size + 40)
        actual_change, actual_size = wait_getattr(reader, put)
        check(actual_change > change and actual_size == size + 40,
              "alternate session did not supply the delegated attributes")
        expect_op(transact(alternate, put, words(DELEGRETURN) + delegated), DELEGRETURN)


def recall_after_rebind(minor, *, destroy=False, returned=False):
    with ExitStack() as stack:
        conn = stack.enter_context(socket.create_connection(("127.0.0.1", 12049), timeout=5))
        owner = BackchannelClient(conn, stack.enter_context(conn.makefile("rb")), minor)
        _, file, kind, delegated = opened(owner, 1, WANT_READ)
        check(kind == READ_DELEGATION, "missing delegation for callback replay")
        contender = Client(minor, owner=b"contender-after-rebind")
        expect_error(transact(contender, words(PUTROOTFH), open_args(contender, 2), status=DELAY),
                     OPEN, DELAY)
        recall(owner, delegated, file, acknowledge=False)
        conn.shutdown(socket.SHUT_RDWR)

        replacement = stack.enter_context(socket.create_connection(("127.0.0.1", 12049), timeout=5))
        stream = stack.enter_context(replacement.makefile("rb"))
        if destroy:
            alternate = BackchannelClient(replacement, stream, minor, owner=owner.owner, complete=False)
            check(alternate.client_id == owner.client_id, "alternate session belongs to another client")
            if returned:
                put = words(PUTFH) + opaque(file)
                expect_op(transact(alternate, put, words(DELEGRETURN) + delegated), DELEGRETURN)
            destroy_callback_session(owner)
            if returned:
                check(not select.select([replacement], [], [], 0.5)[0],
                      "a returned delegation was recalled on the alternate session")
                opened(contender, 2)
                return
            owner = alternate
        else:
            owner.rebind(replacement, stream)
        recall(owner, delegated, file)
        put = words(PUTFH) + opaque(file)
        expect_op(transact(owner, put, words(DELEGRETURN) + delegated), DELEGRETURN)
        opened(contender, 2)


def recall_after_session_loss(minor):
    with ExitStack() as stack:
        conn = stack.enter_context(socket.create_connection(("127.0.0.1", 12049), timeout=5))
        owner = BackchannelClient(conn, stack.enter_context(conn.makefile("rb")), minor)
        fore = owner.forechannel()
        _, file, kind, delegated = opened(owner, 1, WANT_READ)
        check(kind == READ_DELEGATION, "missing delegation to recall after session loss")

        conn.shutdown(socket.SHUT_RDWR)
        deadline = time.monotonic() + 5
        while True:
            fore.sequence += 1
            reply = fore.send(fore.request(0, fore.sequence), 1)
            expect_op(reply, SEQUENCE)
            check(reply.read(16) == fore.session, "SEQUENCE returned the wrong session")
            if read_words(reply, 5)[4] & CB_PATH_DOWN:
                break
            check(time.monotonic() < deadline, "original backchannel was still reported as available")
            time.sleep(0.01)

        with socket.create_connection(("127.0.0.1", 12049), timeout=5) as conn, conn.makefile("rb") as stream:
            alternate = BackchannelClient(conn, stream, minor, owner=owner.owner, complete=False)
            check(alternate.client_id == owner.client_id and alternate.session != owner.session,
                  "alternate backchannel must belong to another session of the same client")
            contender = Client(minor, owner=b"contender-after-session-loss")
            expect_error(transact(contender, words(PUTROOTFH), open_args(contender, 2), status=DELAY),
                         OPEN, DELAY)
            recall(alternate, delegated, file)
            put = words(PUTFH) + opaque(file)
            expect_op(transact(alternate, put, words(DELEGRETURN) + delegated), DELEGRETURN)
            opened(contender, 2)


def callback_lease(minor, *, invalid=False):
    with (socket.create_connection(("127.0.0.1", 12049), timeout=5) as conn,
          conn.makefile("rb") as stream):
        owner = BackchannelClient(conn, stream, minor)
        _, file, kind, delegated = opened(owner, 1, WANT_READ)
        check(kind == READ_DELEGATION, "missing delegation for callback lease test")
        contender = Client(minor, owner=b"callback-lease-contender")

        # The only message from the holder during this lease interval is
        # its reply to the recall. Probe after the original lease deadline.
        time.sleep(1.85)
        expect_error(transact(contender, words(PUTROOTFH), open_args(contender, 2), status=DELAY),
                     OPEN, DELAY)
        recall(owner, delegated, file, reply_session=bytes(16) if invalid else None)
        time.sleep(1.85)

        if invalid:
            request = owner.request(0, owner.sequence + 1, words(PUTROOTFH))
            reply = owner.send(request, 1, expected_status=BADSESSION)
            expect_error(reply, SEQUENCE, BADSESSION)
        else:
            test_stateid(owner, delegated, 0)
            put = words(PUTFH) + opaque(file)
            expect_op(transact(owner, put, words(DELEGRETURN) + delegated), DELEGRETURN)


def check_read_delegations(minor, *, inject_fault=False):
    with socket.create_connection(("127.0.0.1", 12049), timeout=5) as conn, conn.makefile("rb") as stream:
        client = BackchannelClient(conn, stream, minor, owner=b"read-only-delegations")
        if inject_fault:
            denied = transact(client, words(PUTROOTFH), open_args(client, 1, WANT_READ), status=DELAY)
            expect_error(denied, OPEN, DELAY)
        state, file, kind, delegation = opened(client, 3, WANT_WRITE, denial=NOT_SUPP_FTYPE)
        check(kind == NONE_EXT and delegation is None, "write delegation was granted")
        close_file(client, file, state)

        wants = WANT_READ | (WANT_TIMESTAMPS if minor >= 2 else 0)
        state, file, kind, delegation = opened(client, 1, wants)
        expected = READ_TIMESTAMPS if minor >= 2 else READ_DELEGATION
        check(kind == expected and delegation is not None, "read delegation was not granted")
        put = words(PUTFH) + opaque(file)
        expect_op(transact(client, put, words(DELEGRETURN) + delegation), DELEGRETURN)
        close_file(client, file, state)
        print(f"NFSv4.{minor}: granted and returned a read delegation on a writable export")


if __name__ == "__main__":
    if sys.argv[1] == "read-delegations":
        check_read_delegations(int(sys.argv[2]), inject_fault=True)
    elif sys.argv[1] in ("callback-lease", "callback-lease-invalid"):
        callback_lease(int(sys.argv[2]), invalid=sys.argv[1] == "callback-lease-invalid")
    elif sys.argv[1] == "rebind-getattr":
        getattr_after_rebind(int(sys.argv[2]))
    elif sys.argv[1] == "rebind-getattr-expiry":
        getattr_after_rebind(int(sys.argv[2]), expiry_lease=int(sys.argv[3]))
    elif sys.argv[1] == "session-loss-getattr":
        getattr_after_session_loss(int(sys.argv[2]))
    elif sys.argv[1] in ("rebind-recall", "destroy-recall", "destroy-returned"):
        recall_after_rebind(int(sys.argv[2]), destroy=sys.argv[1] != "rebind-recall",
                            returned=sys.argv[1] == "destroy-returned")
    elif sys.argv[1] == "session-loss":
        recall_after_session_loss(int(sys.argv[2]))
    elif sys.argv[1] in ("seed", "reclaim", "seed-timestamps", "reclaim-timestamps"):
        recovery(Path(sys.argv[2]), restart=sys.argv[1].startswith("reclaim"),
                 timestamps=sys.argv[1].endswith("-timestamps"))
    elif sys.argv[1] == "timestamps":
        delegation_timestamps(Path(sys.argv[2]))
    elif sys.argv[1] in ("getattr", "getattr-invalid"):
        delegated_getattr(int(sys.argv[2]), invalid=sys.argv[1] == "getattr-invalid")
    else:
        exercise(int(sys.argv[1]))
