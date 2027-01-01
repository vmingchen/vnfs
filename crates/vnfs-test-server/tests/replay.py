"""Exercise replay and session-slot scheduling over loopback RPC."""

from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from io import BytesIO
from itertools import count
from pathlib import Path
import select
import socket
import struct
import sys
import time

COMMIT, CREATE, LOOKUP, OPEN, PUTROOTFH = 5, 6, 15, 18, 24
GETFH, LINK, PUTFH, READ, RENAME, SAVEFH, WRITE = 10, 11, 22, 25, 29, 32, 38
EXCHANGE_ID, CREATE_SESSION, SEQUENCE = 42, 43, 53
NOENT, IO, DELAY, BADSESSION, BADSLOT = 2, 5, 10008, 10052, 10053
TAG = b"replay"
CHANGE_INFO = struct.Struct("!IQQ")


def words(*values):
    return struct.pack(f"!{len(values)}I", *values)


def opaque(data):
    return words(len(data)) + data + bytes(-len(data) % 4)


def read_words(stream, length):
    return struct.unpack(f"!{length}I", stream.read(4 * length))


def check(condition, message):
    if not condition:
        raise AssertionError(message)


CB_PATH_DOWN = 1


class Client:
    backchannel_down = True
    port = 12049

    def __init__(self, minor, slots=1, *, owner=b"vnfs-replay", verifier=bytes(8),
                 complete=True, reply_limits=(65536, 4096), max_ops=8):
        self.minor = minor
        self.xids = count(1)
        self.sequence = 0
        self.sequence_flags = 0

        exchange = words(EXCHANGE_ID) + verifier + opaque(owner) + words(0, 0, 0)
        result = self.send(self.compound(exchange), 1)
        expect_op(result, EXCHANGE_ID)
        self.client_id = result.read(8)
        (create_sequence,) = read_words(result, 1)
        channel = words(0, 65536, *reply_limits, max_ops, slots, 0)
        create = words(CREATE_SESSION) + self.client_id + words(create_sequence, 0)
        create += channel + channel + words(0, 0)
        result = self.send(self.compound(create), 1)
        expect_op(result, CREATE_SESSION)
        self.session = result.read(16)
        read_words(result, 2)  # CREATE_SESSION seqid and flags
        self.slots = read_words(result, 7)[5]
        if complete:
            expect_op(self.call(words(58, 0)), 58)

    def compound(self, *ops):
        return opaque(TAG) + words(self.minor, len(ops)) + b"".join(ops)

    def queue(self, conn, request):
        xid = next(self.xids)
        # RPC call, RPC version 2, NFSv4 COMPOUND, AUTH_NONE credential and verifier.
        frame = words(xid, 0, 2, 100003, 4, 1, 0, 0, 0, 0) + request
        conn.sendall(words(0x80000000 | len(frame)) + frame)
        return xid

    def send(self, request, expected_ops, *, drop=False, expected_status=0):
        with socket.create_connection(("127.0.0.1", self.port), timeout=5) as conn:
            xid = self.queue(conn, request)
            with conn.makefile("rb") as stream:
                if drop:
                    check(stream.read(1) == b"", "first request received an RPC reply")
                    return
                return self.receive(stream, xid, expected_ops, expected_status=expected_status)

    def receive(self, stream, xid, expected_ops, *, expected_status=0):
        payload = bytearray()
        while True:
            (marker,) = read_words(stream, 1)
            length = marker & 0x7FFFFFFF
            fragment = stream.read(length)
            check(len(fragment) == length, "truncated RPC fragment")
            payload += fragment
            if marker & 0x80000000:
                break
        reply = BytesIO(payload)
        check(read_words(reply, 6) == (xid, 1, 0, 0, 0, 0), "RPC call failed")
        (status,) = read_words(reply, 1)
        statuses = expected_status if isinstance(expected_status, tuple) else (expected_status,)
        check(status in statuses, f"expected COMPOUND status {expected_status}, got {status}")
        tag = opaque(TAG)
        check(reply.read(len(tag)) == tag, "NFS compound reply returned the wrong tag")
        check(read_words(reply, 1) == (expected_ops,), "unexpected NFS operation count")
        return reply

    def request(self, slot, sequence, *ops):
        first = words(SEQUENCE) + self.session + words(sequence, slot, max(slot, self.slots - 1), 1)
        return self.compound(first, *ops)

    def expect_sequence(self, reply, slot, sequence):
        expect_op(reply, SEQUENCE)
        check(reply.read(16) == self.session, "reply returned the wrong session ID")
        flags = self.sequence_flags | (CB_PATH_DOWN if self.backchannel_down else 0)
        check(read_words(reply, 5) == (sequence, slot, self.slots - 1, self.slots - 1, flags),
              "reply returned the wrong sequence, slot limits, or status flags")

    def call(self, *ops, before_replay=None):
        self.sequence += 1
        request = self.request(0, self.sequence, *ops)
        if before_replay is not None:
            self.send(request, len(ops) + 1, drop=True)
            before_replay()
        reply = self.send(request, len(ops) + 1)
        self.expect_sequence(reply, 0, self.sequence)
        return reply


def expect_op(reply, operation):
    opcode, status = read_words(reply, 2)
    check(opcode == operation, f"expected NFS operation {operation}, got {opcode}")
    check(status == 0, f"NFS operation {operation} failed with status {status}")


def expect_rename_changes(reply):
    for directory in ("source", "target"):
        change = reply.read(CHANGE_INFO.size)
        check(len(change) == CHANGE_INFO.size, f"missing RENAME {directory} change information")
        atomic, _, _ = CHANGE_INFO.unpack(change)
        check(atomic in (0, 1), f"invalid RENAME {directory} atomic flag")
    check(reply.read() == b"", "unexpected data after RENAME result")


def check_replay(minor, export):
    client = Client(minor)
    source = export / "replay-source"
    dest = export / "replay-destination"
    source.write_bytes(b"original")
    inode = source.stat().st_ino
    name = opaque(b"replay-source")
    root = words(PUTROOTFH)
    # Open existing by name with write access, no deny mode, and CLAIM_NULL.
    open_args = words(OPEN, 0, 2, 0) + client.client_id + opaque(b"writer") + words(0, 0)
    opened = client.call(root, open_args + name)
    expect_op(opened, PUTROOTFH)
    expect_op(opened, OPEN)
    state = opened.read(16)

    lookup = words(LOOKUP) + name
    data = b"new data"

    def check_contents():
        check(source.read_bytes() == data, "backing file has unexpected contents after WRITE")

    # Write UNSTABLE bytes and then COMMIT them in a separate cacheable compound.
    result = client.call(
        root, lookup, words(WRITE) + state + words(0, 0, 0) + opaque(data),
        before_replay=check_contents,
    )
    for op in (PUTROOTFH, LOOKUP, WRITE):
        expect_op(result, op)
    check(read_words(result, 2) == (len(data), 0), "WRITE did not replay the full UNSTABLE write")
    verifier = result.read(8)
    check(len(verifier) == 8 and result.read() == b"", "invalid WRITE verifier result")
    result = client.call(root, lookup, words(COMMIT, 0, 0, len(data)), before_replay=check_contents)
    for op in (PUTROOTFH, LOOKUP, COMMIT):
        expect_op(result, op)
    check(result.read() == verifier, "COMMIT did not replay the WRITE verifier")

    def check_rename():
        check(not source.exists(), "RENAME left the source in place")
        check(dest.stat().st_ino == inode, "RENAME changed the backing inode")
        check(dest.read_bytes() == data, "renamed file has unexpected contents")

    rename = words(RENAME) + name + opaque(b"replay-destination")
    result = client.call(root, words(SAVEFH), rename, before_replay=check_rename)
    for op in (PUTROOTFH, SAVEFH, RENAME):
        expect_op(result, op)
    expect_rename_changes(result)
    check_rename()
    linked = export / "replay-link"

    def check_link():
        check(linked.stat().st_ino == inode and dest.stat().st_nlink == 2,
              "LINK did not create one hard link to the renamed inode")

    result = client.call(root, words(LOOKUP) + opaque(b"replay-destination"), words(SAVEFH),
                         root, words(LINK) + opaque(b"replay-link"), before_replay=check_link)
    for op in (PUTROOTFH, LOOKUP, SAVEFH, PUTROOTFH, LINK):
        expect_op(result, op)
    check(len(result.read()) == CHANGE_INFO.size, "LINK did not replay its change information")
    check_link()
    linked.unlink()
    if minor == 2:
        check_rename2(client, source, dest)
    dest.unlink()
    print(f"NFSv4.{minor}: replayed WRITE, COMMIT, RENAME, and LINK")


def check_rename2(client, source, dest):
    source.write_bytes(b"other")
    original = dest.stat().st_ino
    other = source.stat().st_ino
    names = words(128) + opaque(source.name.encode()) + opaque(dest.name.encode())
    parents = words(PUTROOTFH), words(SAVEFH)

    def exchanged():
        check(source.stat().st_ino == original and dest.stat().st_ino == other,
              "RENAME2 exchange did not execute exactly once")

    result = client.call(*parents, names + words(2) + opaque(b""), before_replay=exchanged)
    for op in (PUTROOTFH, SAVEFH, 128):
        expect_op(result, op)
    expect_rename_changes(result)
    exchanged()

    for flags, handle, status in ((3, b"", 22), (5, b"", 22), (8, b"", 22),
                                  (2, b"x", 22), (4, b"x", 10001)):
        client.sequence += 1
        request = client.request(0, client.sequence, *parents, names + words(flags) + opaque(handle))
        result = client.send(request, 4, expected_status=status)
        client.expect_sequence(result, 0, client.sequence)
        for op in (PUTROOTFH, SAVEFH):
            expect_op(result, op)
        check(read_words(result, 2) == (128, status), "unexpected RENAME2 error")
        exchanged()
    source.unlink()
    print("NFSv4.2: replayed RENAME2 exchange and rejected invalid arguments")


def cached_data_handle(client):
    lookup = client.call(words(PUTROOTFH), words(LOOKUP) + opaque(b"data"), words(GETFH))
    for op in (PUTROOTFH, LOOKUP, GETFH):
        expect_op(lookup, op)
    (size,) = read_words(lookup, 1)
    return words(PUTFH) + opaque(lookup.read(size))


def read_at(offset):
    return words(READ) + bytes(16) + words(0, offset, 8)


def read_result(client, reply, slot, seqid, start):
    client.expect_sequence(reply, slot, seqid)
    expect_op(reply, PUTFH)
    expect_op(reply, READ)
    check(read_words(reply, 2) == (0, 8), "expected eight bytes and a non-EOF READ")
    check(reply.read() == bytes(range(start, start + 8)), "wrong slot READ payload")


def check_next_read_fault(client, file, sequence):
    request = client.request(0, sequence, file, read_at(0))
    fault = client.send(request, 3, expected_status=IO)
    client.expect_sequence(fault, 0, sequence)
    expect_op(fault, PUTFH)
    check(read_words(fault, 2) == (READ, IO), "replay consumed the next READ fault")


def wait_for_delays(log, operation, count=1):
    deadline = time.monotonic() + 5
    while log.read_text().splitlines().count(f"FAULT delaying operation {operation}") < count:
        check(time.monotonic() < deadline, f"only some of {count} requests reached their delay")
        time.sleep(0.01)


def check_sequence_faults(minor, log, export):
    client = Client(minor, slots=2, complete=False)
    directory = export / "sequence-fault"
    create = words(CREATE, 2) + opaque(directory.name.encode()) + words(0, 0)
    request = client.request(0, 1, words(PUTROOTFH), create)
    reply = client.send(request, 1, expected_status=BADSESSION)
    check(read_words(reply, 2) == (SEQUENCE, BADSESSION), "fault did not reject SEQUENCE")
    check(not directory.exists(), "request executed despite the rejected sequence")

    client.send(request, 3, drop=True)
    check(directory.is_dir(), "SEQUENCE reply loss prevented the accepted mutation")
    reply = client.send(request, 3)
    client.expect_sequence(reply, 0, 1)
    expect_op(reply, PUTROOTFH)
    expect_op(reply, CREATE)
    directory.rmdir()

    slow = client.request(0, 2, words(PUTROOTFH))
    fast = client.request(1, 1, words(PUTROOTFH))
    with ThreadPoolExecutor(max_workers=1) as executor:
        pending = executor.submit(client.send, slow, 2)
        wait_for_delays(log, SEQUENCE)
        duplicate = client.send(slow, 1, expected_status=DELAY)
        check(read_words(duplicate, 2) == (SEQUENCE, DELAY), "delayed request did not hold its slot")
        reply = client.send(fast, 2)
        client.expect_sequence(reply, 1, 1)
        expect_op(reply, PUTROOTFH)
        check(not pending.done(), "delayed SEQUENCE blocked progress on another slot")
        reply = pending.result(timeout=5)
        client.expect_sequence(reply, 0, 2)
        expect_op(reply, PUTROOTFH)


def check_slots(minor, server_log):
    client = Client(minor, slots=4)
    check(client.slots == 2, "CREATE_SESSION did not negotiate the configured slot cap")
    file = cached_data_handle(client)
    sequence = client.sequence + 1
    slow = client.request(0, sequence, file, read_at(0))
    fast = client.request(1, 1, file, read_at(24))

    with ThreadPoolExecutor(max_workers=1) as executor:
        pending = executor.submit(client.send, slow, 3)
        wait_for_delays(server_log, READ)

        duplicate = client.send(slow, 1, expected_status=DELAY)
        check(read_words(duplicate, 2) == (SEQUENCE, DELAY), "in-flight replay status")
        read_result(client, client.send(fast, 3), 1, 1, 24)
        check(not pending.done(), "slot 1 waited for the delayed slot 0 request")
        read_result(client, pending.result(timeout=5), 0, sequence, 0)

    # Cross-slot retries must return each original payload even after slot 1
    # completes first. Neither replay may execute the armed third READ.
    read_result(client, client.send(slow, 3), 0, sequence, 0)
    read_result(client, client.send(fast, 3), 1, 1, 24)
    check_next_read_fault(client, file, sequence + 1)
    print(f"NFSv4.{minor}: concurrent slots and independent replay")


def check_large_reply_replay(minor):
    client = Client(minor, owner=b"large-replay", reply_limits=(65536, 65536))
    file = cached_data_handle(client)
    sequence = client.sequence + 1
    # End three bytes short of an XDR boundary and follow the data with
    # another operation. Replay with a new RPC xid after the first send.
    offset = 2 * 1024 * 1024 - 24573
    expected = bytes(i % 251 for i in range(offset, 2 * 1024 * 1024))
    read = words(READ) + bytes(16) + words(0, offset, 32768)
    request = client.request(0, sequence, file, read, words(PUTROOTFH))
    for _ in range(2):
        reply = client.send(request, 4)
        client.expect_sequence(reply, 0, sequence)
        expect_op(reply, PUTFH)
        expect_op(reply, READ)
        check(read_words(reply, 2) == (1, len(expected)), "expected short READ at EOF")
        check(reply.read(len(expected) + 3) == expected + bytes(3), "wrong READ data or padding")
        expect_op(reply, PUTROOTFH)
        check(reply.read() == b"", "trailing bytes after large reply")


def check_shared_connection(minor, server_log):
    client = Client(minor, slots=2)
    check(client.slots == 2, "expected two slots for same-connection test")
    file = cached_data_handle(client)
    sequence = client.sequence + 1
    with socket.create_connection(("127.0.0.1", 12049), timeout=5) as conn, conn.makefile("rb") as stream:
        slow = client.queue(conn, client.request(0, sequence, file, read_at(0)))
        wait_for_delays(server_log, READ)
        fast = client.queue(conn, client.request(1, 1, file, read_at(24)))
        read_result(client, client.receive(stream, fast, 3), 1, 1, 24)
        read_result(client, client.receive(stream, slow, 3), 0, sequence, 0)
    print(f"NFSv4.{minor}: concurrent slots on one TCP connection")


def check_saturation(minor, server_log, capacity):
    client = Client(minor, slots=capacity + 1)
    check(client.slots == capacity, "CREATE_SESSION negotiated the wrong capacity")
    file = cached_data_handle(client)
    requests = []
    with ExitStack() as stack:
        sockets = []
        for slot in range(capacity):
            conn = stack.enter_context(socket.create_connection(("127.0.0.1", 12049), timeout=5))
            sockets.append(conn)
            stream = stack.enter_context(conn.makefile("rb"))
            sequence = client.sequence + 1 if slot == 0 else 1
            request = client.request(slot, sequence, file, read_at(slot * 8))
            requests.append((stream, client.queue(conn, request), sequence, request))

        wait_for_delays(server_log, READ, capacity)
        check(not select.select(sockets, [], [], 0)[0], "a READ completed before all slots were busy")
        for slot, (stream, xid, sequence, _) in enumerate(requests):
            read_result(client, client.receive(stream, xid, 3), slot, sequence, slot * 8)

    over_limit = client.request(capacity, 1, file, read_at(0))
    reply = client.send(over_limit, 1, expected_status=BADSLOT)
    check(read_words(reply, 2) == (SEQUENCE, BADSLOT), "accepted a slot beyond the negotiated limit")
    for slot, (_, _, sequence, request) in enumerate(requests):
        read_result(client, client.send(request, 3), slot, sequence, slot * 8)
    check_next_read_fault(client, file, client.sequence + 2)
    print(f"NFSv4.{minor}: saturated all {capacity} slots and replayed their replies")


def check_large_slot_table(minor, capacity, *, inject_fault):
    client = Client(minor, slots=capacity + 1, complete=False)
    check(client.slots == capacity, "CREATE_SESSION negotiated the wrong capacity")
    file = cached_data_handle(client)
    read = words(READ) + bytes(16) + words(0, 0, 2048)
    expected = (bytes(range(251)) * 9)[:2048]

    with socket.create_connection(("127.0.0.1", 12049), timeout=5) as conn, conn.makefile("rb") as stream:
        for slot in range(capacity):
            sequence = client.sequence + 1 if slot == 0 else 1
            request = client.request(slot, sequence, words(PUTROOTFH))
            reply = client.receive(stream, client.queue(conn, request), 2)
            client.expect_sequence(reply, slot, sequence)
            expect_op(reply, PUTROOTFH)

    last = capacity - 1
    request = client.request(last, 2, file, read)
    if inject_fault:
        client.send(request, 3, drop=True)

    def check_read(reply, slot, sequence):
        client.expect_sequence(reply, slot, sequence)
        expect_op(reply, PUTFH)
        expect_op(reply, READ)
        check(read_words(reply, 2) == (0, len(expected)) and reply.read() == expected,
              "large slot table did not retain a cacheable READ")

    check_read(client.send(request, 3), last, 2)
    neighbor = client.request(last - 1, 2, file, read)
    if inject_fault:
        reply = client.send(neighbor, 3, expected_status=IO)
        client.expect_sequence(reply, last - 1, 2)
        expect_op(reply, PUTFH)
        check(read_words(reply, 2) == (READ, IO) and reply.read() == b"",
              "expected an independent READ fault on the adjacent slot")
    else:
        check_read(client.send(neighbor, 3), last - 1, 2)
    check_read(client.send(request, 3), last, 2)
    outside = client.request(capacity, 1, words(PUTROOTFH))
    reply = client.send(outside, 1, expected_status=BADSLOT)
    check(read_words(reply, 2) == (SEQUENCE, BADSLOT), "accepted a slot outside the negotiated table")
    print(f"NFSv4.{minor} negotiated and exercised {capacity} slots")


def check_mutation_contention(minor, server_log, export):
    client = Client(minor, slots=2)
    check(client.slots == 2, "expected two slots for mutation contention")
    source = export / "contended-source"
    winner = export / "contended-winner"
    loser = export / "contended-loser"
    source.write_bytes(b"original")
    inode = source.stat().st_ino
    first_sequence = client.sequence + 1

    def rename(slot, target):
        arguments = opaque(source.name.encode()) + opaque(target.name.encode())
        sequence = first_sequence if slot == 0 else 1
        return client.request(slot, sequence, words(PUTROOTFH), words(SAVEFH), words(RENAME) + arguments)

    first, second = rename(0, winner), rename(1, loser)

    def outcomes(success, failure):
        client.expect_sequence(success, 0, first_sequence)
        client.expect_sequence(failure, 1, 1)
        for reply in (success, failure):
            expect_op(reply, PUTROOTFH)
            expect_op(reply, SAVEFH)
        expect_op(success, RENAME)
        expect_rename_changes(success)
        check(read_words(failure, 2) == (RENAME, NOENT), "competing RENAME did not see the first mutation")
        check(failure.read() == b"", "unexpected data after failed RENAME")

    with ThreadPoolExecutor(max_workers=1) as executor:
        pending = executor.submit(client.send, first, 4)
        wait_for_delays(server_log, RENAME)
        failure = client.send(second, 4, expected_status=NOENT)
        outcomes(pending.result(timeout=5), failure)
    check(not source.exists() and not loser.exists(), "competing RENAME left unexpected entries")
    check(winner.stat().st_ino == inode, "winning RENAME changed the inode")
    check(winner.read_bytes() == b"original", "winning file has unexpected contents")

    # Either RENAME would change the directory if a retry executed now.
    source.write_bytes(b"replacement")
    outcomes(client.send(first, 4), client.send(second, 4, expected_status=NOENT))
    check(source.read_bytes() == b"replacement" and not loser.exists(), "cached reply repeated RENAME")
    check(winner.stat().st_ino == inode and winner.read_bytes() == b"original", "replay replaced the winner")
    source.unlink()
    winner.unlink()
    print(f"NFSv4.{minor}: contended RENAME and cached success/failure across slots")


if __name__ == "__main__":
    mode = sys.argv[1]
    if mode == "sequence-faults":
        check_sequence_faults(int(sys.argv[2]), Path(sys.argv[3]), Path(sys.argv[4]))
    elif mode == "slots":
        check_slots(int(sys.argv[2]), Path(sys.argv[3]))
    elif mode == "shared":
        check_shared_connection(int(sys.argv[2]), Path(sys.argv[3]))
        check_large_reply_replay(int(sys.argv[2]))
    elif mode == "large-table":
        check_large_slot_table(int(sys.argv[2]), int(sys.argv[3]), inject_fault=True)
    elif mode == "saturation":
        check_saturation(int(sys.argv[2]), Path(sys.argv[3]), int(sys.argv[4]))
    elif mode == "mutation":
        check_mutation_contention(int(sys.argv[2]), Path(sys.argv[3]), Path(sys.argv[4]))
    else:
        check_replay(int(sys.argv[1]), Path(sys.argv[2]))
