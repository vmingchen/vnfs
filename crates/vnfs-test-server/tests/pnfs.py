"""Check file layouts and device discovery through the session wire protocol."""

from contextlib import ExitStack
from io import BytesIO
from pathlib import Path
import struct
import socket
import sys
import tempfile
import time

from locking import LOCKS_HELD, check_stateids, close_file, transact
from offload import CALLBACK_PROGRAM, CB_SEQUENCE, BackchannelClient, destroy_callback_session
from offload import read_opaque, read_record
from replay import Client, GETFH, LOOKUP, OPEN, PUTFH, PUTROOTFH, RENAME, SAVEFH, WRITE
from replay import check, expect_op, opaque, read_words, words

GETATTR, CLOSE, GETDEVICEINFO, GETDEVICELIST = 9, 4, 47, 48
LAYOUTCOMMIT, LAYOUTGET, LAYOUTRETURN, TEST_STATEID = 49, 50, 51, 55
LAYOUTERROR, LAYOUTSTATS = 64, 65
SETATTR, FREE_STATEID, CB_LAYOUTRECALL = 34, 45, 5
IO, INVAL, NOTSUPP, TOOSMALL = 5, 22, 10004, 10005
BAD_STATEID, BADLAYOUT, OPENMODE, LAYOUTUNAVAILABLE, OP_ILLEGAL = 10025, 10050, 10038, 10059, 10044
GRACE, OLD_STATEID, RECLAIM_BAD, RESTART_RECLAIM_NEEDED = 10013, 10024, 10034, 0x100
DELAY, ADMIN_REVOKED, NOMATCHING_LAYOUT, RECALLCONFLICT = 10008, 10047, 10060, 10061
LAYOUTTRYLATER = 10058
NOFILEHANDLE, BADIOMODE, UNKNOWN_LAYOUTTYPE = 10020, 10049, 10062
RECALLABLE_STATE_REVOKED = 0x40
FILES, READ_MODE, RW_MODE = 1, 1, 2


def open_file(client, access, *, name=b"data", directory=None):
    args = words(OPEN, 0, access, 0) + client.client_id + opaque(b"layout-owner") + words(0, 0) + opaque(name)
    prefix = (words(PUTROOTFH),)
    if directory is not None:
        prefix += (words(LOOKUP) + opaque(directory),)
    reply = client.call(*prefix, args, words(GETFH))
    for operation in prefix:
        expect_op(reply, int.from_bytes(operation[:4], "big"))
    expect_op(reply, OPEN)
    state = reply.read(16)
    reply.read(24)
    (attrs,) = read_words(reply, 1)
    reply.read(attrs * 4)
    check(read_words(reply, 1) == (0,), "unexpected delegation")
    expect_op(reply, GETFH)
    return state, read_opaque(reply)


def get_args(state, mode, offset=0, length=8192, limit=4096):
    return words(LAYOUTGET, 0, FILES, mode) + struct.pack("!QQQ", offset, length, length) + state + words(limit)


def error(client, put, args, status):
    reply = transact(client, put, args, status=status)
    op = OP_ILLEGAL if status == OP_ILLEGAL else int.from_bytes(args[:4], "big")
    check(read_words(reply, 2) == (op, status), f"operation {op} returned the wrong error")
    return reply


def layout(client, put, state, mode, offset=0, length=8192):
    reply = transact(client, put, get_args(state, mode, offset, length))
    expect_op(reply, LAYOUTGET)
    check(read_words(reply, 1) == (1,), "file layout must return on close")
    state = reply.read(16)
    check(read_words(reply, 1) == (1,), "expected one layout segment")
    check(struct.unpack("!QQII", reply.read(24)) == (offset, length, mode, FILES),
          "unexpected layout segment")
    body = read_opaque(reply)
    check(reply.read() == b"", "unexpected layout reply tail")
    device = body[:16]
    body = BytesIO(body[16:])
    check(struct.unpack("!IIQI", body.read(20)) == (1048576, 0, 0, 1),
          "unexpected file-layout stripe geometry")
    fh = read_opaque(body)
    check(body.read() == b"", "unexpected stripe geometry data")
    return state, device, fh


def check_device(client, put, device):
    fault = error(client, put, words(GETDEVICEINFO) + device + words(FILES, 4096, 0), TOOSMALL)
    (injected_minimum,) = read_words(fault, 1)
    check(fault.read() == b"", "injected GETDEVICEINFO returned extra fields")
    reply = error(client, put, words(GETDEVICEINFO) + device + words(FILES, 4, 0), TOOSMALL)
    (minimum,) = read_words(reply, 1)
    check(minimum == injected_minimum and minimum > 4 and reply.read() == b"",
          "GETDEVICEINFO reported a different minimum reply length for the injected fault")
    request = words(GETDEVICEINFO) + device + words(FILES, minimum, 0)
    reply = transact(client, request)
    expect_op(reply, GETDEVICEINFO)
    check(read_words(reply, 1) == (FILES,), "wrong device layout type")
    address = BytesIO(read_opaque(reply))
    check(read_words(address, 4) == (1, 0, 1, 1), "unexpected data-server stripe map")
    check(read_opaque(address) == b"tcp", "unexpected data-server transport")
    check(read_opaque(address) == b"127.0.0.1.47.17", "incorrect data-server universal address")
    check(read_words(reply, 1) == (0,), "unexpected device notification types")

    reply = transact(client, put, words(GETDEVICELIST, FILES, 1) + bytes(16))
    expect_op(reply, GETDEVICELIST)
    cookie, verifier = struct.unpack("!QQ", reply.read(16))
    check(cookie == 1 and read_words(reply, 1) == (1,) and reply.read(16) == device,
          "GETDEVICELIST omitted the configured device")
    check(read_words(reply, 1) == (1,), "GETDEVICELIST omitted EOF")
    continuation = words(GETDEVICELIST, FILES, 1) + struct.pack("!QQ", cookie, verifier)
    reply = transact(client, put, continuation)
    expect_op(reply, GETDEVICELIST)
    check(reply.read() == struct.pack("!QQII", cookie, verifier, 0, 1), "invalid device-list continuation")


def commit_unlinked(minor, export):
    client = Client(minor, owner=b"commit-unlinked")
    with tempfile.TemporaryDirectory(prefix="layout-commit-", dir=export) as directory:
        path = Path(directory)
        target = path / "data"
        target.write_bytes(b"data")
        before = target.stat()
        opened, fh = open_file(client, 3, directory=path.name.encode())
        put = words(PUTFH) + opaque(fh)
        state, _, _ = layout(client, put, opened, RW_MODE)
        bitmap = words(2, 1 << 4, 1 << (53 - 32))

        def attributes():
            reply = transact(client, put, words(GETATTR) + bitmap)
            expect_op(reply, GETATTR)
            check(reply.read(len(bitmap)) == bitmap, "GETATTR omitted size or modification time")
            attrs = struct.unpack("!QqI", read_opaque(reply))
            check(not reply.read(), "GETATTR returned extra data")
            return attrs

        old_time = divmod(before.st_mtime_ns, 1_000_000_000)
        expected = (before.st_size, *old_time)
        check(attributes() == expected, "GETATTR did not observe the original file")
        target.unlink()

        size = 4096
        new_time = old_time[0] + 1, old_time[1]
        request = words(LAYOUTCOMMIT) + struct.pack("!QQI", 0, size, 0) + state
        request += struct.pack("!IQIqIII", 1, size - 1, 1, *new_time, FILES, 0)
        check(not error(client, put, request, IO).read(), "injected LAYOUTCOMMIT returned data")
        check(attributes() == expected, "injected LAYOUTCOMMIT changed the file")

        reply = transact(client, put, request)
        expect_op(reply, LAYOUTCOMMIT)
        check(reply.read() == struct.pack("!IQ", 1, size), "LAYOUTCOMMIT omitted the new size")
        check(attributes() == (size, *new_time), "GETATTR retained the old metadata after LAYOUTCOMMIT")
        close_file(client, fh, opened)


def report_ops(device, state):
    bounds = struct.pack("!QQ", 0, 4096)
    err = words(LAYOUTERROR) + bounds + state + words(2) + (device + words(IO, WRITE)) * 2
    stats = words(LAYOUTSTATS) + bounds + state + struct.pack("!QQQQ", 1 << 35, 8192, 4, 4096)
    stats += device + words(FILES, 0)
    return err, stats


def reports(minor, client, put, device, state, status=0):
    for request in report_ops(device, state):
        if minor == 1 or status:
            error(client, put, request, OP_ILLEGAL if minor == 1 else status)
            continue
        reply = client.call(put, request, words(PUTROOTFH))
        expect_op(reply, PUTFH)
        expect_op(reply, int.from_bytes(request[:4], "big"))
        expect_op(reply, PUTROOTFH)
        check(reply.read() == b"", "report decoder did not align the next operation")


def empty_layout_returns(client, put):
    all_layouts = words(LAYOUTRETURN, 0, FILES, 3, 3)
    reply = transact(client, all_layouts, status=IO)
    check(reply.read() == words(LAYOUTRETURN, IO), "injected LAYOUTRETURN included success fields")
    for reclaim, kind, mode in ((0, FILES, 3), (1, FILES, 3), (0, 999, 3), (0, FILES, 99)):
        for scope in (2, 3):
            args = words(LAYOUTRETURN, reclaim, kind, mode, scope)
            if scope == 2:
                reply = transact(client, args, status=NOFILEHANDLE)
                check(reply.read() == words(LAYOUTRETURN, NOFILEHANDLE),
                      "LAYOUTRETURN FSID accepted a missing filehandle")
                reply = transact(client, put, args)
            else:
                reply = transact(client, args)
            expect_op(reply, LAYOUTRETURN)
            check(reply.read() == words(0), "empty bulk LAYOUTRETURN returned a stateid")

    for kind, mode in ((FILES, 3), (999, 3), (FILES, 99)):
        args = words(LAYOUTRETURN, 0, kind, mode, 1) + struct.pack("!QQ", 0, 4096)
        args += bytes(16) + words(0)
        error(client, put, args, BAD_STATEID)


def exercise(minor, enabled):
    client = Client(minor, owner=b"pnfs-control")
    state, file = open_file(client, 1)
    put = words(PUTFH) + opaque(file)
    if not enabled:
        error(client, put, get_args(state, READ_MODE), LAYOUTUNAVAILABLE)
        error(client, put, words(GETDEVICELIST, FILES, 1) + bytes(16), NOTSUPP)
        error(client, put, words(GETDEVICEINFO) + bytes(16) + words(FILES, 4096, 0), INVAL)
        empty_layout_returns(client, put)
        return

    attrs = words(3, 0, 1 << 30, 1)
    reply = transact(client, put, words(GETATTR) + attrs)
    expect_op(reply, GETATTR)
    check(reply.read() == attrs + opaque(words(1, FILES, 1, FILES)), "pNFS layout attributes were not advertised")

    error(client, put, get_args(state, READ_MODE), IO)
    retry = error(client, put, get_args(state, READ_MODE), LAYOUTTRYLATER)
    check(retry.read() == words(0), "LAYOUTGET did not say whether to wait for a notification")
    error(client, put, get_args(state, READ_MODE, limit=1), TOOSMALL)
    read_layout, device, data_fh = layout(client, put, state, READ_MODE)
    check(data_fh == file and read_layout != state, "layout did not identify the file")
    for kind, mode, status in ((999, 3, UNKNOWN_LAYOUTTYPE), (FILES, 99, BADIOMODE)):
        reply = transact(client, words(LAYOUTRETURN, 0, kind, mode, 3), status=status)
        check(reply.read() == words(LAYOUTRETURN, status), "invalid bulk return was accepted")
    check_stateids(client, (read_layout,), (0,))
    zero_open = words(0) + state[4:]
    zero_layout = words(0) + read_layout[4:]
    pre_wrap = words(0xffffffff) + read_layout[4:]
    check_stateids(client, (zero_open, read_layout, zero_layout, pre_wrap),
                   (0, 0, BAD_STATEID, OLD_STATEID))
    for candidate, status in ((zero_layout, BAD_STATEID), (pre_wrap, OLD_STATEID), (read_layout, LOCKS_HELD)):
        reply = transact(client, words(FREE_STATEID) + candidate, status=status)
        check(reply.read() == words(FREE_STATEID, status), "FREE_STATEID misclassified a layout")
    error(client, put, get_args(pre_wrap, READ_MODE), OLD_STATEID)
    error(client, put, get_args(read_layout, RW_MODE), OPENMODE)
    check_device(client, put, device)
    reports(minor, client, put, device, read_layout)
    expect_op(transact(client, put, words(CLOSE, 0) + state), CLOSE)
    reply = transact(client, words(TEST_STATEID, 1) + read_layout)
    expect_op(reply, TEST_STATEID)
    check(read_words(reply, 2) == (1, BAD_STATEID), "layout survived last CLOSE")

    state, _ = open_file(client, 3)
    write_layout, device, data_fh = layout(client, put, state, RW_MODE)
    data_put = words(PUTFH) + opaque(data_fh)
    write = words(WRITE) + state + struct.pack("!QI", 0, 2) + opaque(b"pNFS")
    reply = transact(client, data_put, write)
    expect_op(reply, WRITE)
    check(read_words(reply, 2) == (4, 2), "write using returned filehandle failed")

    segment = struct.pack("!QQ", 0, 8192)
    commit = words(LAYOUTCOMMIT) + segment + words(0) + write_layout + words(0, 0, FILES, 0)
    reply = transact(client, put, commit)
    expect_op(reply, LAYOUTCOMMIT)
    check(reply.read() == words(0), "LAYOUTCOMMIT changed the size unexpectedly")

    partial = words(LAYOUTRETURN, 0, FILES, RW_MODE, 1) + struct.pack("!QQ", 4096, 4096)
    reply = transact(client, put, partial + write_layout + words(0))
    expect_op(reply, LAYOUTRETURN)
    check(read_words(reply, 1) == (1,), "partial LAYOUTRETURN discarded the remaining segment")
    remaining = reply.read(16)
    check(remaining[4:] == write_layout[4:] and remaining[:4] == words(2),
          "partial layout return did not advance the sequence")
    check_stateids(client, (write_layout, remaining), (OLD_STATEID, 0))
    error(client, put, commit[:24] + remaining + commit[40:], BADLAYOUT)
    zero_seq = words(0) + remaining[4:]
    error(client, put, get_args(zero_seq, RW_MODE), BAD_STATEID)
    error(client, put, commit[:24] + zero_seq + commit[40:], BAD_STATEID)
    error(client, put, partial + zero_seq + words(0), BAD_STATEID)
    reports(minor, client, put, device, write_layout, OLD_STATEID)
    reports(minor, client, put, device, words(3) + remaining[4:], BAD_STATEID)
    reports(minor, client, put, device, zero_seq, BAD_STATEID)
    reports(minor, client, put, device, remaining)
    current = words(1) + bytes(12)
    reports_with_current = report_ops(device, current) if minor == 2 else ()
    args = (put, get_args(remaining, RW_MODE, length=4096), *reports_with_current,
            words(FREE_STATEID) + current)
    client.sequence += 1
    request = client.request(0, client.sequence, *args)
    reply = client.send(request, len(args) + 1, expected_status=LOCKS_HELD)
    client.expect_sequence(reply, 0, client.sequence)
    expect_op(reply, PUTFH)
    expect_op(reply, LAYOUTGET)
    check(read_words(reply, 1) == (1,), "layout missing return-on-close")
    check(reply.read(16) == words(3) + remaining[4:], "LAYOUTGET did not update the current layout")
    check(read_words(reply, 1) == (1,), "unexpected segment count")
    check(len(reply.read(24)) == 24, "truncated layout segment")
    read_opaque(reply)
    for report in reports_with_current:
        expect_op(reply, int.from_bytes(report[:4], "big"))
    check(reply.read() == words(FREE_STATEID, LOCKS_HELD),
          "FREE_STATEID did not resolve the current layout stateid")
    reply = transact(client, words(LAYOUTRETURN, 0, FILES, 3, 3))
    expect_op(reply, LAYOUTRETURN)
    check(reply.read() == words(0), "LAYOUTRETURN ALL returned a stateid")


def cross_mount_layout_return(minor):
    client = Client(minor, owner=b"cross-mount-layout")
    root_open, root_file = open_file(client, 3)
    nested_open, nested_file = open_file(client, 3, name=b"file", directory=b"mounted")
    root_put = words(PUTFH) + opaque(root_file)
    nested_put = words(PUTFH) + opaque(nested_file)
    root_layout, _, _ = layout(client, root_put, root_open, RW_MODE)
    nested_layout, _, _ = layout(client, nested_put, nested_open, RW_MODE)

    rename = words(RENAME) + opaque(b"data") + opaque(b"file")
    xdev = 18
    reply = transact(client, words(PUTROOTFH), words(SAVEFH), words(LOOKUP) + opaque(b"mounted"),
                     rename, status=xdev)
    check(reply.read() == words(RENAME, xdev), "cross-filesystem RENAME recalled the destination layout")
    check_stateids(client, (root_layout, nested_layout), (0, 0))

    scoped = words(LAYOUTRETURN, 0, FILES, RW_MODE, 2)
    reply = transact(client, words(PUTROOTFH), words(LOOKUP) + opaque(b"mounted"), scoped)
    expect_op(reply, LAYOUTRETURN)
    check(reply.read() == words(0), "LAYOUTRETURN FSID returned a stateid")
    check_stateids(client, (root_layout, nested_layout), (0, BAD_STATEID))

    reply = transact(client, words(LAYOUTRETURN, 0, FILES, 3, 3))
    expect_op(reply, LAYOUTRETURN)
    check(reply.read() == words(0), "LAYOUTRETURN ALL returned a stateid")
    check_stateids(client, (root_layout, nested_layout), (BAD_STATEID, BAD_STATEID))


def recovery(control, restart):
    client = Client(2, owner=b"pnfs-recovery", complete=not restart)
    start = 2 * 1024 * 1024
    length = 4096
    if not restart:
        state, fh = open_file(client, 3)
        write_layout, _, _ = layout(client, words(PUTFH) + opaque(fh), state, RW_MODE, start, length)
        control.write_bytes(opaque(fh) + write_layout)
        return

    saved = BytesIO(control.read_bytes())
    put = words(PUTFH) + opaque(read_opaque(saved))
    old_layout = saved.read(16)
    # A saved initial sequence of one represents the ledger immediately after wrap.
    check(old_layout[:4] == words(1), "unexpected saved layout sequence")
    before_wrap = words(0xffffffff) + old_layout[4:]
    future_layout = words(2) + old_layout[4:]
    client.sequence_flags = RESTART_RECLAIM_NEEDED
    args = words(OPEN, 0, 3, 0) + client.client_id + opaque(b"layout-owner") + words(0, 1, 0)
    reply = transact(client, put, args)
    expect_op(reply, OPEN)
    reclaimed_open = reply.read(16)
    error(client, put, get_args(reclaimed_open, RW_MODE, start, length), GRACE)
    for return_type in (2, 3):
        error(client, put, words(LAYOUTRETURN, 1, FILES, 3, return_type), INVAL)
    prefix = words(LAYOUTCOMMIT) + struct.pack("!QQI", start, length, 1)
    suffix = words(1) + struct.pack("!Q", start + 31) + words(0, FILES, 0)
    for invalid in (bytes(16), words(0) + old_layout[4:], future_layout):
        error(client, put, prefix + invalid + suffix, RECLAIM_BAD)
    returning = words(LAYOUTRETURN, 1, FILES, RW_MODE, 1) + struct.pack("!QQ", start, length)
    reply = transact(client, put, returning + future_layout + words(0))
    expect_op(reply, LAYOUTRETURN)
    check(reply.read() == words(0), "unmatched reclaim return unexpectedly minted state")
    reply = transact(client, put, prefix + old_layout + words(0, 0, FILES, 0))
    expect_op(reply, LAYOUTCOMMIT)
    check(reply.read() == words(0), "unmatched reclaim return removed the saved grant")
    reply = transact(client, put, prefix + before_wrap + suffix)
    expect_op(reply, LAYOUTCOMMIT)
    check(reply.read() == struct.pack("!IQ", 1, start + 32), "reclaimed LAYOUTCOMMIT did not extend the file")
    reply = transact(client, put, returning + before_wrap + words(0))
    expect_op(reply, LAYOUTRETURN)
    check(reply.read() == words(0), "reclaimed LAYOUTRETURN minted new state")
    error(client, put, prefix + old_layout + suffix, RECLAIM_BAD)
    expect_op(transact(client, words(58, 0)), 58)
    client.sequence_flags = 0


def layout_callback(client, callback_sequence, expected_file, state, status, *, acknowledge=True, compound_status=None):
    request = read_record(client.stream)
    (xid,) = read_words(request, 1)
    check(read_words(request, 5) == (0, 2, CALLBACK_PROGRAM, 1, 1), "invalid layout recall RPC header")
    check(read_words(request, 4) == (0, 0, 0, 0), "unexpected layout recall authentication")
    check(read_opaque(request) == b"", "unexpected callback tag")
    check(read_words(request, 4) == (client.minor, 0, 2, CB_SEQUENCE), "invalid recall compound")
    check(request.read(16) == client.session, "recall sent on the wrong session")
    check(read_words(request, 5) == (callback_sequence, 0, 0, 1, 0), "invalid recall slot sequence")
    check(read_words(request, 5) == (CB_LAYOUTRECALL, FILES, 3, 0, 1), "invalid layout recall header")
    check(read_opaque(request) == expected_file, "layout recall named the wrong file")
    check(struct.unpack("!QQ", request.read(16)) == (0, (1 << 64) - 1), "layout recall did not cover the file")
    recalled = request.read(16)
    check(recalled[:4] == words(2) and recalled[4:] == state[4:], "recall did not advance layout state")
    check(request.read() == b"", "unexpected CB_LAYOUTRECALL data")

    if compound_status is None:
        compound_status = status
    response = words(xid, 1, 0, 0, 0, 0, compound_status) + opaque(b"")
    response += words(2, CB_SEQUENCE, 0) + client.session
    response += words(callback_sequence, 0, 0, 0, CB_LAYOUTRECALL, status)
    if acknowledge:
        client.conn.sendall(words(0x80000000 | len(response)) + response)
    return recalled


def layout_recall_after_session_loss(minor, export):
    target = export / "layout-recall-after-session-loss"
    target.write_bytes(bytes(32768))
    with ExitStack() as stack:
        stack.callback(target.unlink)
        conn = stack.enter_context(socket.create_connection(("127.0.0.1", 12049), timeout=5))
        holder = BackchannelClient(conn, stack.enter_context(conn.makefile("rb")), minor)
        contender = Client(minor, owner=b"layout-recall-after-session-loss")
        open_state, fh = open_file(holder, 3, name=target.name.encode())
        put = words(PUTFH) + opaque(fh)
        state, _, _ = layout(holder, put, open_state, RW_MODE)
        resize = words(SETATTR) + bytes(16) + words(1, 1 << 4) + opaque(struct.pack("!Q", 16384))

        error(contender, put, resize, DELAY)
        previous = layout_callback(holder, 1, fh, state, 0, acknowledge=False)
        conn.shutdown(socket.SHUT_RDWR)
        alternate_conn = stack.enter_context(socket.create_connection(("127.0.0.1", 12049), timeout=5))
        alternate = BackchannelClient(alternate_conn, stack.enter_context(alternate_conn.makefile("rb")),
                                      minor, owner=holder.owner, complete=False)
        check(alternate.client_id == holder.client_id, "alternate layout session belongs to another client")
        destroy_callback_session(holder)

        recalled = layout_callback(alternate, 1, fh, state, 0)
        check(recalled == previous, "session failover advanced the layout stateid")
        returning = words(LAYOUTRETURN, 0, FILES, RW_MODE, 1) + struct.pack("!QQ", 0, (1 << 64) - 1)
        expect_op(transact(alternate, put, returning + recalled + words(0)), LAYOUTRETURN)
        expect_op(transact(contender, put, resize), SETATTR)
        check(target.stat().st_size == 16384, "truncate did not resume after failover")


def recall_lifecycle(export):
    with ExitStack() as stack:
        conn = stack.enter_context(socket.create_connection(("127.0.0.1", 12049), timeout=5))
        holder = BackchannelClient(conn, stack.enter_context(conn.makefile("rb")))
        contender = Client(2, owner=b"truncate-contender")
        open_state, fh = open_file(holder, 3)
        put = words(PUTFH) + opaque(fh)
        state, _, _ = layout(holder.forechannel(), put, open_state, RW_MODE)
        target = export / "data"
        before = target.stat().st_size
        resize = words(SETATTR) + bytes(16) + words(1, 1 << 4) + opaque(struct.pack("!Q", 16384))

        error(contender, put, resize, DELAY)
        delayed = layout_callback(holder, 1, fh, state, DELAY)
        # A contradictory compound status must not discard the layout.
        # The successful CB_SEQUENCE still advances the slot.
        recalled = layout_callback(holder, 2, fh, state, 0, compound_status=NOMATCHING_LAYOUT)
        check(recalled == delayed, "callback retry changed the layout stateid")
        check(target.stat().st_size == before, "truncate changed the file before layout return")
        segment = struct.pack("!QQ", 0, 8192)
        commit = words(LAYOUTCOMMIT) + segment + words(0) + state + words(0, 0, FILES, 0)
        expect_op(transact(holder, put, commit), LAYOUTCOMMIT)
        error(holder, put, get_args(recalled, RW_MODE), RECALLCONFLICT)
        partial = words(LAYOUTRETURN, 0, FILES, RW_MODE, 1) + struct.pack("!QQ", 4096, 4096)
        reply = transact(holder, put, partial + recalled + words(0))
        expect_op(reply, LAYOUTRETURN)
        check(read_words(reply, 1) == (1,), "partial return lost the outstanding recall")
        remaining = reply.read(16)
        error(contender, put, resize, DELAY)
        all_bytes = words(LAYOUTRETURN, 0, FILES, RW_MODE, 1) + struct.pack("!QQ", 0, (1 << 64) - 1)
        expect_op(transact(holder, put, all_bytes + remaining + words(0)), LAYOUTRETURN)
        expect_op(transact(contender, put, resize), SETATTR)
        check(target.stat().st_size == 16384, "truncate failed after complete layout return")

        state, _, _ = layout(holder, put, open_state, RW_MODE)
        error(contender, put, resize, DELAY)
        layout_callback(holder, 3, fh, state, NOMATCHING_LAYOUT)
        for _ in range(50):
            # Poll using TEST_STATEID on the holder, since it has no mutation.
            reply = transact(holder, words(TEST_STATEID, 1) + state)
            expect_op(reply, TEST_STATEID)
            if read_words(reply, 2) == (1, BAD_STATEID):
                break
            time.sleep(0.01)
        else:
            raise AssertionError("NOMATCHING_LAYOUT did not finish recall")
        expect_op(transact(contender, put, resize), SETATTR)

        state, device, _ = layout(holder, put, open_state, RW_MODE)
        error(contender, put, resize, DELAY)
        # The third callback is faulted; renew the holder's lease while the
        # recall deadline expires to distinguish revocation from expiration.
        time.sleep(1.15)
        reply = transact(holder, words(PUTROOTFH))
        expect_op(reply, PUTROOTFH)
        error(contender, put, resize, DELAY)
        time.sleep(1)
        expect_op(transact(contender, put, resize), SETATTR)
        holder.sequence_flags = RECALLABLE_STATE_REVOKED
        reply = transact(holder, words(TEST_STATEID, 1) + state)
        expect_op(reply, TEST_STATEID)
        check(read_words(reply, 2) == (1, ADMIN_REVOKED), "revoked layout state was not reported")
        reports(2, holder, put, device, state, ADMIN_REVOKED)
        expect_op(transact(holder, words(FREE_STATEID) + state), FREE_STATEID)
        holder.sequence_flags = 0
        reply = transact(holder, words(TEST_STATEID, 1) + state)
        expect_op(reply, TEST_STATEID)
        check(read_words(reply, 2) == (1, BAD_STATEID), "freed layout state remained active")


if __name__ == "__main__":
    if sys.argv[1] == "cross-mounts":
        cross_mount_layout_return(int(sys.argv[2]))
        sys.exit(0)
    if sys.argv[1] == "commit-unlinked":
        commit_unlinked(int(sys.argv[2]), Path(sys.argv[3]))
        sys.exit(0)
    if sys.argv[1] == "recall-session-loss":
        layout_recall_after_session_loss(int(sys.argv[2]), Path(sys.argv[3]))
        sys.exit(0)
    if sys.argv[1] == "recall":
        recall_lifecycle(Path(sys.argv[2]))
    elif sys.argv[1] in ("seed", "reclaim"):
        recovery(Path(sys.argv[2]), sys.argv[1] == "reclaim")
    else:
        exercise(int(sys.argv[1]), sys.argv[2] == "enabled")
