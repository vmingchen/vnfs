"""Check session destruction, connection binding, and compound replay."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from io import BytesIO
from itertools import count
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time

from legacy import LegacyClient, SETCLIENTID_CONFIRM
from locking import open_ops
from offload import BackchannelClient, CALLBACK_PROGRAM
from replay import CB_PATH_DOWN, CREATE_SESSION, EXCHANGE_ID, Client, PUTROOTFH, SEQUENCE
from replay import check, expect_op, opaque, read_words, wait_for_delays, words

BACKCHANNEL_CTL, BIND, DESTROY_SESSION, DESTROY_CLIENTID = 40, 41, 44, 57
OP_ILLEGAL, ENCR_ALG_UNSUPP = 10044, 10079
INVAL, TOOSMALL, DELAY, BADSESSION, CONN_NOT_BOUND = 22, 10005, 10008, 10052, 10055
SEQUENCE_POS, OP_NOT_IN_SESSION, CLIENTID_BUSY, NOT_ONLY_OP = 10064, 10071, 10074, 10081
PERM, NOENT, CLID_INUSE, STALE_CLIENTID, NOT_SAME = 1, 2, 10017, 10022, 10027
RESOURCE = 10018
UPDATE_CONFIRMED, CONFIRMED = 1 << 30, 1 << 31


def result(client, conn, stream, request, ops, status=0):
    xid = client.queue(conn, request)
    return client.receive(stream, xid, ops, expected_status=status)


def bind(client, conn, stream, session):
    args = words(BIND) + session + words(1, 0)
    reply = result(client, conn, stream, client.compound(args), 1)
    expect_op(reply, BIND)
    check(reply.read(16) == session and read_words(reply, 2) == (1, 0),
          "BIND did not associate the requested forechannel")


def error(reply, operation, status):
    check(read_words(reply, 2) == (operation, status) and reply.read() == b"",
          f"unexpected error for operation {operation} (wanted {status})")


def check_busy(minor, log):
    client = Client(minor, slots=2, complete=False)
    destroy = words(DESTROY_SESSION) + client.session
    reply = client.send(client.compound(destroy), 1, expected_status=CONN_NOT_BOUND)
    error(reply, DESTROY_SESSION, CONN_NOT_BOUND)

    slow = client.request(1, 1, words(PUTROOTFH))
    with ThreadPoolExecutor(max_workers=1) as executor:
        outstanding = executor.submit(client.send, slow, 2)
        wait_for_delays(log, SEQUENCE)
        reply = client.send(client.request(0, 1, destroy), 2, expected_status=DELAY)
        client.expect_sequence(reply, 0, 1)
        error(reply, DESTROY_SESSION, DELAY)
        check(not outstanding.done(), "session destruction waited for the other slot")
        reply = outstanding.result(timeout=5)
        client.expect_sequence(reply, 1, 1)
        expect_op(reply, PUTROOTFH)

    request = client.request(0, 2, destroy, words(PUTROOTFH))
    reply = client.send(request, 2, expected_status=NOT_ONLY_OP)
    client.expect_sequence(reply, 0, 2)
    error(reply, DESTROY_SESSION, NOT_ONLY_OP)

    request = client.request(0, 3, words(PUTROOTFH), destroy)
    reply = client.send(request, 3)
    client.expect_sequence(reply, 0, 3)
    expect_op(reply, PUTROOTFH)
    expect_op(reply, DESTROY_SESSION)
    reply = client.send(request, 1, expected_status=BADSESSION)
    error(reply, SEQUENCE, BADSESSION)


def destroy_sessions_and_client(minor):
    client = Client(minor, owner=b"session-admin", complete=False)
    target = Client(minor, owner=b"remove-this-session", complete=False)
    standalone = Client(minor, owner=b"standalone-removal", complete=False)
    destroy_session = words(DESTROY_SESSION) + target.session
    destroy_client = words(DESTROY_CLIENTID) + target.client_id
    with socket.create_connection(("127.0.0.1", 12049), timeout=5) as conn, conn.makefile("rb") as stream:
        reply = result(client, conn, stream, client.request(0, 1, destroy_session), 2, CONN_NOT_BOUND)
        client.expect_sequence(reply, 0, 1)
        error(reply, DESTROY_SESSION, CONN_NOT_BOUND)
        bind(client, conn, stream, target.session)
        bind(client, conn, stream, standalone.session)

        reply = result(client, conn, stream, client.request(0, 2, destroy_client), 2, CLIENTID_BUSY)
        client.expect_sequence(reply, 0, 2)
        error(reply, DESTROY_CLIENTID, CLIENTID_BUSY)
        request = client.request(0, 3, destroy_session, words(PUTROOTFH), destroy_client)
        reply = result(client, conn, stream, request, 4)
        client.expect_sequence(reply, 0, 3)
        for op in (DESTROY_SESSION, PUTROOTFH, DESTROY_CLIENTID):
            expect_op(reply, op)
        replay = client.send(request, 4)
        check(replay.getvalue()[4:] == reply.getvalue()[4:], "destruction replayed side effects")
        reply = target.send(target.request(0, 1), 1, expected_status=BADSESSION)
        error(reply, SEQUENCE, BADSESSION)

        destroy = words(DESTROY_SESSION) + standalone.session
        reply = result(client, conn, stream, client.compound(destroy, words(PUTROOTFH)), 1, NOT_ONLY_OP)
        error(reply, DESTROY_SESSION, NOT_ONLY_OP)
        expect_op(result(client, conn, stream, client.compound(destroy), 1), DESTROY_SESSION)

    seq = client.request(0, 4, words(SEQUENCE) + client.session + words(4, 0, 0, 1))
    reply = client.send(seq, 2, expected_status=SEQUENCE_POS)
    client.expect_sequence(reply, 0, 4)
    error(reply, SEQUENCE, SEQUENCE_POS)
    for op in (words(PUTROOTFH), words(BACKCHANNEL_CTL, CALLBACK_PROGRAM, 1, 0)):
        reply = client.send(client.compound(op), 1, expected_status=OP_NOT_IN_SESSION)
        error(reply, int.from_bytes(op[:4], "big"), OP_NOT_IN_SESSION)
    if minor == 1:
        getxattr = words(72) + opaque(b"name")
        error(client.send(client.compound(getxattr), 1, expected_status=OP_ILLEGAL),
              OP_ILLEGAL, OP_ILLEGAL)


def check_setup_replay(minor):
    client = Client(minor, owner=b"session-setup", complete=False)
    exchange = words(EXCHANGE_ID) + bytes(8) + opaque(b"created-within-session") + words(0, 0, 0)
    reply = client.send(client.request(0, 1, words(PUTROOTFH), exchange), 3)
    client.expect_sequence(reply, 0, 1)
    expect_op(reply, PUTROOTFH)
    expect_op(reply, EXCHANGE_ID)
    new_client = reply.read(8)
    (sequence,) = read_words(reply, 1)
    check(sequence == 1, "EXCHANGE_ID returned an unexpected CREATE_SESSION sequence")
    channel = words(0, 65536, 65536, 4096, 8, 2, 0)
    create = words(CREATE_SESSION) + new_client + words(sequence, 0) + channel * 2 + words(0, 0)
    with socket.create_connection(("127.0.0.1", 12049), timeout=5) as conn, conn.makefile("rb") as stream:
        request = client.request(0, 2, create, words(PUTROOTFH))
        reply = result(client, conn, stream, request, 3)
        client.expect_sequence(reply, 0, 2)
        expect_op(reply, CREATE_SESSION)
        setup = reply.read(80)
        check(len(setup) == 80 and setup[:8] == new_client,
              "CREATE_SESSION returned the wrong client or session payload")
        new_session = setup[:16]
        expect_op(reply, PUTROOTFH)

        duplicate = client.send(client.compound(create), 1)
        expect_op(duplicate, CREATE_SESSION)
        check(duplicate.read() == setup, "CREATE_SESSION lost its independent replay result")
        destroy = words(DESTROY_SESSION) + new_session
        unbound = client.send(client.compound(destroy), 1, expected_status=CONN_NOT_BOUND)
        error(unbound, DESTROY_SESSION, CONN_NOT_BOUND)
        expect_op(result(client, conn, stream, client.compound(destroy), 1), DESTROY_SESSION)

    duplicate = client.send(client.compound(create), 1)
    expect_op(duplicate, CREATE_SESSION)
    check(duplicate.read() == setup, "destroying a session discarded its CREATE_SESSION reply")
    test_session = words(SEQUENCE) + new_session + words(1, 0, 1, 1)
    reply = client.send(client.compound(test_session), 1, expected_status=BADSESSION)
    error(reply, SEQUENCE, BADSESSION)

    request = client.request(0, 3, words(DESTROY_CLIENTID) + new_client)
    reply = client.send(request, 2)
    client.expect_sequence(reply, 0, 3)
    expect_op(reply, DESTROY_CLIENTID)


def check_channel_negotiation(minor):
    client = Client(minor, owner=b"channel-control", complete=False)
    prefix = words(EXCHANGE_ID) + bytes(8) + opaque(b"channel-negotiation")
    for flags in (1 << 21, 1 << 31):
        request = client.compound(prefix + words(flags, 0, 0))
        error(client.send(request, 1, expected_status=INVAL), EXCHANGE_ID, INVAL)
    reply = client.send(client.compound(prefix + words(0, 0, 0)), 1)
    expect_op(reply, EXCHANGE_ID)
    identity = reply.read(8)
    sequence, = read_words(reply, 1)
    create = words(CREATE_SESSION) + identity + words(sequence)
    valid = (0, 256, 256, 256, 2, 1, 0)

    def request(flags, fore, back):
        return client.compound(create + words(flags, *fore, *back, 0, 0))

    for flags in (8, 1 << 31):
        reply = client.send(request(flags, valid, valid), 1, expected_status=INVAL)
        error(reply, CREATE_SESSION, INVAL)
    for field, value in ((1, 255), (2, 255), (4, 1), (5, 0)):
        bad = list(valid)
        bad[field] = value
        for fore, back in ((valid, bad), (bad, valid)):
            reply = client.send(request(0, fore, back), 1, expected_status=TOOSMALL)
            error(reply, CREATE_SESSION, TOOSMALL)
    reply = client.send(request(7, valid, valid), 1)
    expect_op(reply, CREATE_SESSION)
    session = reply.read(16)
    check(read_words(reply, 2) == (sequence, 0), "CREATE_SESSION echoed unsupported capabilities")
    check(read_words(reply, 14) == valid * 2, "CREATE_SESSION changed valid channel limits")
    seq = words(SEQUENCE) + session + words(1, 0, 0, 1)
    reply = client.send(client.compound(seq, words(PUTROOTFH)), 2)
    expect_op(reply, SEQUENCE)
    check(reply.read(16) == session and read_words(reply, 5) == (1, 0, 0, 0, CB_PATH_DOWN),
          "the minimum channel could not run a compound")
    expect_op(reply, PUTROOTFH)


class ExchangeClient(Client):
    def __init__(self, minor, credential=None):
        self.minor = minor
        self.xids = count(1)
        self.credential = credential

    def queue(self, conn, request):
        if self.credential is None:
            return super().queue(conn, request)
        xid = next(self.xids)
        auth = words(xid) + opaque(b"exchange-test") + words(*self.credential, 0)
        frame = words(xid, 0, 2, 100003, 4, 1, 1) + opaque(auth) + words(0, 0) + request
        conn.sendall(words(0x80000000 | len(frame)) + frame)
        return xid


def exchange(caller, owner, verifier, *, flags=0, status=0, protection=words(0)):
    request = words(EXCHANGE_ID) + verifier + opaque(owner) + words(flags) + protection + words(0)
    reply = caller.send(caller.compound(request), 1, expected_status=status)
    if status:
        error(reply, EXCHANGE_ID, status)
        return None
    expect_op(reply, EXCHANGE_ID)
    identity = reply.read(8)
    sequence, response_flags, selected = read_words(reply, 3)
    check(selected == 0, "EXCHANGE_ID did not select SP4_NONE")
    return identity, sequence, bool(response_flags & CONFIRMED)


def creation(caller, identity, sequence):
    channel = words(0, 65536, 65536, 4096, 8, 1, 0)
    return caller.compound(words(CREATE_SESSION) + identity + words(sequence, 0)
                           + channel * 2 + words(0, 0))


def check_state_protection(minor):
    client = ExchangeClient(minor, (1001, 1001))
    sha256 = bytes.fromhex("608648016503040201")
    aes256_cbc = bytes.fromhex("60864801650304012a")
    mach_cred = words(1, 0, 0)
    ssv = words(2, 0, 0, 1) + opaque(sha256) + words(1) + opaque(aes256_cbc) + words(1, 0)
    # The server cannot enforce either mechanism. Do not silently downgrade
    # an existing client or allocate a new unprotected client.
    for name, offer, status in ((b"mach-cred", mach_cred, INVAL), (b"ssv", ssv, ENCR_ALG_UNSUPP)):
        exchange(client, name, bytes(8), protection=offer, status=status)
        identity, sequence, confirmed = exchange(client, name, bytes(8))
        check(not confirmed, "rejected protection offer confirmed a new client")
        expect_op(client.send(creation(client, identity, sequence), 1), CREATE_SESSION)
        exchange(client, name, bytes(8), flags=UPDATE_CONFIRMED, protection=offer, status=status)
        existing, _, confirmed = exchange(client, name, bytes(8))
        check(confirmed and identity == existing, "failed protection update changed client identity")


def check_session_restart(minor, control, *, restarted):
    caller = ExchangeClient(minor)
    owner, verifier = f"session-across-restart-{minor}".encode(), bytes(8)
    if not restarted:
        identity, sequence, _ = exchange(caller, owner, verifier)
        reply = caller.send(creation(caller, identity, sequence), 1)
        expect_op(reply, CREATE_SESSION)
        session = reply.read(16)
        pending_owner = f"pending-across-restart-{minor}".encode()
        pending, pending_sequence, confirmed = exchange(caller, pending_owner, verifier)
        check(not confirmed, "the pending client was unexpectedly confirmed")
        control.write_bytes(identity + session + pending + words(sequence, pending_sequence))
        return

    saved = control.read_bytes()
    identity, session, pending = saved[:8], saved[8:24], saved[24:32]
    sequences = read_words(BytesIO(saved[32:]), 2)
    for stale, sequence in zip((identity, pending), sequences, strict=True):
        retry = creation(caller, stale, sequence)
        error(caller.send(retry, 1, expected_status=STALE_CLIENTID), CREATE_SESSION, STALE_CLIENTID)
        destroy = caller.compound(words(DESTROY_CLIENTID) + stale)
        error(caller.send(destroy, 1, expected_status=STALE_CLIENTID), DESTROY_CLIENTID, STALE_CLIENTID)
    seq = caller.compound(words(SEQUENCE) + session + words(1, 0, 0, 1))
    error(caller.send(seq, 1, expected_status=BADSESSION), SEQUENCE, BADSESSION)
    reconnect = caller.compound(words(BIND) + session + words(1, 0))
    error(caller.send(reconnect, 1, expected_status=BADSESSION), BIND, BADSESSION)

    fresh = Client(minor, owner=owner)
    check(fresh.client_id != identity and fresh.session != session, "the server reused previous-boot IDs")
    expect_op(fresh.call(words(PUTROOTFH)), PUTROOTFH)


def check_confirmed_update(minor):
    client = ExchangeClient(minor, (1001, 1001))
    anonymous = ExchangeClient(minor)
    other_uid = ExchangeClient(minor, (1002, 1001))
    other_gid = ExchangeClient(minor, (1001, 1002))
    owner, verifier = f"confirmed-update-{minor}".encode(), b"original"

    exchange(client, owner, verifier, flags=UPDATE_CONFIRMED, status=NOENT)
    identity, sequence, confirmed = exchange(client, owner, verifier)
    check(not confirmed, "new client ID was already confirmed")
    exchange(client, owner, verifier, flags=UPDATE_CONFIRMED, status=NOENT)

    create = creation(client, identity, sequence)
    reply = client.send(create, 1)
    expect_op(reply, CREATE_SESSION)
    session_reply = reply.read()

    exchange(client, owner, b"rebooted", flags=UPDATE_CONFIRMED, status=NOT_SAME)
    for caller in (anonymous, other_uid, other_gid):
        exchange(caller, owner, verifier, flags=UPDATE_CONFIRMED, status=PERM)
    check(exchange(client, owner, verifier, flags=UPDATE_CONFIRMED) ==
          (identity, sequence + 1, True),
          "update changed the confirmed client ID or next CREATE_SESSION sequence")
    replay = client.send(create, 1)
    expect_op(replay, CREATE_SESSION)
    check(replay.read() == session_reply, "update discarded the CREATE_SESSION replay")


def check_exchange_replacement(minor):
    client = ExchangeClient(minor, (1001, 1001))
    other = ExchangeClient(minor, (1002, 1001))
    owner, verifier = f"exchange-replacement-{minor}".encode(), b"original"
    old_id, old_sequence, _ = exchange(client, owner, verifier)
    identity, sequence, confirmed = exchange(client, owner, verifier)
    check(identity != old_id and not confirmed, "retried EXCHANGE_ID reused a pending client ID")
    stale = creation(client, old_id, old_sequence)
    error(client.send(stale, 1, expected_status=STALE_CLIENTID), CREATE_SESSION, STALE_CLIENTID)
    create = creation(client, identity, sequence)
    error(other.send(create, 1, expected_status=CLID_INUSE), CREATE_SESSION, CLID_INUSE)

    with (socket.create_connection(("127.0.0.1", 12049), timeout=5) as conn,
          conn.makefile("rb") as stream):
        reply = result(client, conn, stream, create, 1)
        expect_op(reply, CREATE_SESSION)
        session = reply.read(16)
        client.client_id = identity
        opened = words(SEQUENCE) + session + words(1, 0, 0, 1)
        put, op = open_ops(client, 1, 0)
        reply = result(client, conn, stream, client.compound(opened, words(58, 0)), 2)
        expect_op(reply, SEQUENCE)
        reply.read(36)
        expect_op(reply, 58)
        opened = words(SEQUENCE) + session + words(2, 0, 0, 1)
        reply = result(client, conn, stream, client.compound(opened, put, op), 3)
        expect_op(reply, SEQUENCE)
        reply.read(36)
        expect_op(reply, PUTROOTFH)
        expect_op(reply, int.from_bytes(op[:4], "big"))

        exchange(other, owner, verifier, status=CLID_INUSE)
        pending, pending_sequence, _ = exchange(client, owner, b"rebooted")
        check(exchange(client, owner, verifier) == (identity, sequence + 1, True),
              "confirmed client was lost while the replacement was pending")
        restarted, restarted_sequence, _ = exchange(client, owner, b"rebooted")
        check(restarted != pending and restarted != identity, "pending restart was reused")
        stale = creation(client, pending, pending_sequence)
        error(client.send(stale, 1, expected_status=STALE_CLIENTID),
              CREATE_SESSION, STALE_CLIENTID)
        create_restarted = creation(client, restarted, restarted_sequence)
        expect_op(client.send(create_restarted, 1), CREATE_SESSION)
        replacement, new_sequence, confirmed = exchange(other, owner, b"rebooted")
        check(replacement != restarted and not confirmed, "idle client ID was reused by another principal")
        error(client.send(create_restarted, 1, expected_status=STALE_CLIENTID),
              CREATE_SESSION, STALE_CLIENTID)
        expect_op(other.send(creation(other, replacement, new_sequence), 1), CREATE_SESSION)


def check_control_faults(minor, binary):
    with tempfile.TemporaryDirectory() as export:
        args = [binary, "--minor-versions", "1,2", "--fail-on", "BACKCHANNEL_CTL:1:DELAY",
                "--drop-reply-on", "BACKCHANNEL_CTL:1", "--fail-on", "WANT_DELEGATION:1:DELAY",
                export, "127.0.0.1:0"]
        with subprocess.Popen(args, stdout=subprocess.PIPE, text=True) as server:
            try:
                address = server.stdout.readline().strip()
                check(address.startswith("LISTEN 127.0.0.1:"), "server failed to start")

                class LocalClient(Client):
                    port = int(address.rsplit(":", 1)[1])

                client = LocalClient(minor, complete=False)
                control = words(BACKCHANNEL_CTL, CALLBACK_PROGRAM, 1, 0)
                failed = client.request(0, 1, control)
                for _ in range(2):
                    reply = client.send(failed, 2, expected_status=DELAY)
                    client.expect_sequence(reply, 0, 1)
                    error(reply, BACKCHANNEL_CTL, DELAY)

                # The first successful execution loses its reply. Replaying
                # the cached result recovers it without executing another update.
                request = client.request(0, 2, control)
                client.send(request, 2, drop=True)
                reply = client.send(request, 2)
                client.expect_sequence(reply, 0, 2)
                expect_op(reply, BACKCHANNEL_CTL)

                want = words(56, 0x100, 4)
                for seq, status in ((3, DELAY), (4, 10004)):  # NOTSUPP after the fault
                    reply = client.send(client.request(0, seq, want), 2, expected_status=status)
                    client.expect_sequence(reply, 0, seq)
                    error(reply, 56, status)
            finally:
                server.terminate()


def check_backchannel_control(minor):
    client = Client(minor, owner=b"backchannel-control", complete=False)
    # CREATE_SESSION supplied no credentials. Install AUTH_SYS and bind later.
    auth = words(1, 0) + opaque(b"fixture") + words(1001, 1001, 0)
    expect_op(client.call(words(BACKCHANNEL_CTL, CALLBACK_PROGRAM, 1) + auth), BACKCHANNEL_CTL)
    with socket.create_connection(("127.0.0.1", 12049), timeout=5) as conn, conn.makefile("rb") as stream:
        args = words(BIND) + client.session + words(2, 0)
        reply = result(client, conn, stream, client.compound(args), 1)
        expect_op(reply, BIND)
        check(reply.read() == client.session + words(2, 0), "could not bind after BACKCHANNEL_CTL")
        client.backchannel_down = False
        expect_op(client.call(words(PUTROOTFH)), PUTROOTFH)


def check_backchannel_status(minor):
    owner = b"backchannel-status"
    verifier = bytes(8)

    with ExitStack() as stack:
        back = stack.enter_context(socket.create_connection(("127.0.0.1", 12049), timeout=5))
        callback = BackchannelClient(back, stack.enter_context(back.makefile("rb")), minor,
                                     complete=False, owner=owner, deferred=True)
        identity, sequence, confirmed = exchange(callback, owner, verifier)
        check(identity == callback.client_id and confirmed, "client record was lost")
        fore = stack.enter_context(socket.create_connection(("127.0.0.1", 12049), timeout=5))
        stream = stack.enter_context(fore.makefile("rb"))
        reply = result(callback, fore, stream, creation(callback, identity, sequence), 1)
        expect_op(reply, CREATE_SESSION)
        session = reply.read(16)

        def ping(sequence):
            seq = words(SEQUENCE) + session + words(sequence, 0, 0, 1)
            reply = result(callback, fore, stream, callback.compound(seq), 1)
            expect_op(reply, SEQUENCE)
            check(reply.read(16) == session, "SEQUENCE used the wrong session")
            return read_words(reply, 5)[4]

        check(ping(1) == CB_PATH_DOWN, "the deferred backchannel appeared active before BIND")
        back = stack.enter_context(socket.create_connection(("127.0.0.1", 12049), timeout=5))
        callback.rebind(back, stack.enter_context(back.makefile("rb")))
        check(ping(2) == 0, "a second session's working backchannel was ignored")
        back.shutdown(socket.SHUT_RDWR)
        check(ping(2) == 0, "cached SEQUENCE did not preserve its status flags")
        deadline = time.monotonic() + 5
        sequence = 3
        while not (ping(sequence) & CB_PATH_DOWN):
            check(time.monotonic() < deadline, "lost backchannel was still reported as usable")
            sequence += 1
            time.sleep(0.01)

        replacement = stack.enter_context(socket.create_connection(("127.0.0.1", 12049), timeout=5))
        rebound = stack.enter_context(replacement.makefile("rb"))
        callback.rebind(replacement, rebound)
        check(ping(sequence + 1) == 0, "rebound backchannel did not clear the status flag")
        destroy = callback.compound(words(DESTROY_SESSION) + callback.session)
        expect_op(result(callback, replacement, rebound, destroy, 1), DESTROY_SESSION)
        check(ping(sequence + 2) == CB_PATH_DOWN, "destroyed backchannel remained available")


def faulted_lifecycle(minor):
    client = Client(minor, owner=b"fault-control-client", complete=False)
    exchange = words(EXCHANGE_ID) + bytes(8) + opaque(b"faulted-session") + words(0, 0, 0)
    request = client.compound(exchange)
    error(client.send(request, 1, expected_status=DELAY), EXCHANGE_ID, DELAY)
    reply = client.send(request, 1)
    expect_op(reply, EXCHANGE_ID)
    client_id = reply.read(8)
    (sequence,) = read_words(reply, 1)
    channel = words(0, 65536, 65536, 4096, 8, 1, 0)
    create = words(CREATE_SESSION) + client_id + words(sequence, 0) + channel * 2 + words(0, 0)
    request = client.compound(create)
    client.send(request, 1, drop=True)
    reply = client.send(request, 1)
    expect_op(reply, CREATE_SESSION)
    session = reply.read(16)
    check(session[:8] == client_id, "replayed CREATE_SESSION returned a different client")

    # The request asks for a cached reply but destroys the cache itself.
    sequence_op = words(SEQUENCE) + session + words(1, 0, 0, 1)
    destroy_op = words(DESTROY_SESSION) + session
    request = client.compound(sequence_op, destroy_op)
    client.send(request, 2, drop=True)
    error(client.send(request, 1, expected_status=BADSESSION), SEQUENCE, BADSESSION)

    request = client.compound(words(DESTROY_CLIENTID) + client_id)
    reply = client.send(request, 1, expected_status=CLIENTID_BUSY)
    error(reply, DESTROY_CLIENTID, CLIENTID_BUSY)
    expect_op(client.send(request, 1), DESTROY_CLIENTID)


def check_client_id_limit(*, inject_fault):
    legacy = LegacyClient(auth_sys=True)
    fore = ExchangeClient(1)
    next_minor = ExchangeClient(2)
    verifier = bytes(8)

    def register(caller, owner):
        identity, sequence, confirmed = exchange(caller, owner, verifier)
        check(not confirmed, "new EXCHANGE_ID was already confirmed")
        return identity, creation(caller, identity, sequence)

    def confirm(caller, request):
        reply = caller.send(request, 1)
        expect_op(reply, CREATE_SESSION)
        return reply.read(16)

    # Pending IDs do not count, even when confirmation would exceed the threshold.
    pending_legacy = legacy.setclientid(owner=b"pending-legacy")
    normal_legacy = legacy.setclientid(owner=b"confirmed-legacy")
    expect_op(legacy.call(words(SETCLIENTID_CONFIRM) + normal_legacy), SETCLIENTID_CONFIRM)
    first_id, first_request = register(fore, b"first-session")
    if inject_fault:
        error(fore.send(first_request, 1, expected_status=RESOURCE), CREATE_SESSION, RESOURCE)
    second_id, second_request = register(next_minor, b"second-session")
    first_session = confirm(fore, first_request)

    def check_rejected():
        exchange(next_minor, b"extra-session", verifier, status=RESOURCE)
        legacy.setclientid(owner=b"extra-legacy", status=RESOURCE)

    check_rejected()
    existing, _, confirmed = exchange(fore, b"first-session", verifier)
    check(confirmed and existing == first_id, "known client could not renew at capacity")
    second_session = confirm(next_minor, second_request)

    def destroy(caller, identity, session):
        with socket.create_connection(("127.0.0.1", 12049), timeout=5) as conn, conn.makefile("rb") as stream:
            bind(caller, conn, stream, session)
            request = caller.compound(words(DESTROY_SESSION) + session)
            expect_op(result(caller, conn, stream, request, 1), DESTROY_SESSION)
        request = caller.compound(words(DESTROY_CLIENTID) + identity)
        expect_op(caller.send(request, 1), DESTROY_CLIENTID)

    destroy(fore, first_id, first_session)
    check_rejected()
    destroy(next_minor, second_id, second_session)
    exchange(next_minor, b"extra-session", verifier)
    legacy.setclientid(owner=b"extra-legacy")
    expect_op(legacy.call(words(SETCLIENTID_CONFIRM) + pending_legacy), SETCLIENTID_CONFIRM)
    check_rejected()


if __name__ == "__main__":
    minor = int(sys.argv[1])
    if sys.argv[2] == "control-faults":
        check_control_faults(minor, sys.argv[3])
    elif sys.argv[2] == "faults":
        faulted_lifecycle(minor)
    elif sys.argv[2] == "client-id-limit":
        check_client_id_limit(inject_fault=True)
    elif sys.argv[2] in ("restart-seed", "restart-verify"):
        check_session_restart(minor, Path(sys.argv[3]), restarted=sys.argv[2] == "restart-verify")
    else:
        check_busy(minor, Path(sys.argv[2]))
        destroy_sessions_and_client(minor)
        check_setup_replay(minor)
        check_channel_negotiation(minor)
        check_state_protection(minor)
        check_confirmed_update(minor)
        check_exchange_replacement(minor)
        check_backchannel_control(minor)
        check_backchannel_status(minor)
