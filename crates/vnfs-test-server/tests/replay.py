"""Replay valid, cacheable NFS compounds over a new loopback connection."""

from io import BytesIO
from itertools import count
from pathlib import Path
import socket
import struct
import sys

COMMIT, LOOKUP, OPEN, PUTROOTFH = 5, 15, 18, 24
RENAME, SAVEFH, WRITE = 29, 32, 38
EXCHANGE_ID, CREATE_SESSION, SEQUENCE = 42, 43, 53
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


class Client:
    def __init__(self, minor):
        self.minor = minor
        self.xids = count(1)
        self.sequence = 0

        exchange = words(EXCHANGE_ID) + bytes(8) + opaque(b"vnfs-replay") + words(0, 0, 0)
        result = self.send(self.compound(exchange), 1)
        expect_op(result, EXCHANGE_ID)
        self.client_id = result.read(8)
        (create_sequence,) = read_words(result, 1)
        channel = words(0, 65536, 65536, 4096, 8, 1, 0)
        create = words(CREATE_SESSION) + self.client_id + words(create_sequence, 0)
        create += channel + channel + words(0, 0)
        result = self.send(self.compound(create), 1)
        expect_op(result, CREATE_SESSION)
        self.session = result.read(16)

    def compound(self, *ops):
        return opaque(TAG) + words(self.minor, len(ops)) + b"".join(ops)

    def send(self, request, expected_ops, *, drop=False):
        xid = next(self.xids)
        # RPC call, RPC version 2, NFSv4 COMPOUND, AUTH_NONE credential and verifier.
        frame = words(xid, 0, 2, 100003, 4, 1, 0, 0, 0, 0) + request
        with socket.create_connection(("127.0.0.1", 12049), timeout=5) as conn:
            conn.sendall(words(0x80000000 | len(frame)) + frame)
            with conn.makefile("rb") as stream:
                if drop:
                    check(stream.read(1) == b"", "first request received an RPC reply")
                    return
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
        check(status == 0, f"NFS compound failed with status {status}")
        tag = opaque(TAG)
        check(reply.read(len(tag)) == tag, "NFS compound reply returned the wrong tag")
        check(read_words(reply, 1) == (expected_ops,), "unexpected NFS operation count")
        return reply

    def call(self, *ops, before_replay=None):
        self.sequence += 1
        sequence = words(SEQUENCE) + self.session + words(self.sequence, 0, 0, 1)
        request = self.compound(sequence, *ops)
        if before_replay is not None:
            self.send(request, len(ops) + 1, drop=True)
            before_replay()
        reply = self.send(request, len(ops) + 1)
        expect_op(reply, SEQUENCE)
        check(reply.read(16) == self.session, "reply returned the wrong session ID")
        check(read_words(reply, 5)[:2] == (self.sequence, 0), "reply returned the wrong slot sequence")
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
    dest.unlink()
    print(f"NFSv4.{minor}: replayed WRITE, COMMIT, and RENAME")


if __name__ == "__main__":
    check_replay(int(sys.argv[1]), Path(sys.argv[2]))
