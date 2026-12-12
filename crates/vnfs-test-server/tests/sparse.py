"""Exercise RFC 7862 sparse-file operations over loopback RPC."""

from pathlib import Path
import struct
import sys
import tempfile

from locking import close_file, handle, lock, open_file, transact, unlock
from replay import (COMMIT, Client, GETFH, LOOKUP, OPEN, PUTFH, PUTROOTFH, READ, WRITE,
                    check, expect_op, opaque, read_words, words)

ALLOCATE, DEALLOCATE, IO_ADVISE, READ_PLUS, SEEK = 59, 62, 63, 68, 69
DATA, HOLE = 0, 1
IO, NXIO, ACCESS, ISDIR, INVAL, FBIG, ROFS, STALE = 5, 6, 13, 21, 22, 27, 30, 70
LOCKED, SHARE_DENIED, BAD_STATEID, OPENMODE, OP_ILLEGAL = 10012, 10015, 10025, 10038, 10044
ANONYMOUS = bytes(16)


def check_sparse(minor, export):
    client = Client(minor)
    file_handle = handle(client)
    put = words(PUTFH) + opaque(file_handle)

    def seek(offset, kind, *, state=ANONYMOUS, status=0):
        op = words(SEEK) + state + struct.pack("!QI", offset, kind)
        reply = transact(client, put, op, status=status)
        if status:
            opcode = OP_ILLEGAL if status == OP_ILLEGAL else SEEK
            check(read_words(reply, 2) == (opcode, status), "unexpected SEEK failure")
            check(reply.read() == b"", "unexpected SEEK error payload")
            return
        expect_op(reply, SEEK)
        result = struct.unpack("!IQ", reply.read(12))
        check(reply.read() == b"", "unexpected SEEK payload")
        return result

    if minor == 1:
        seek(0, DATA, status=OP_ILLEGAL)
        return

    source = export / "data"
    original = source.read_bytes()
    size = len(original)
    start, end = 65537, size - 65537
    opened = open_file(client)
    # Contradictory and unrecognized advice are ignored by the VFS backend.
    hints = struct.pack("!QQIII", 0, 0, 2, (1 << 1) | (1 << 3), 1)
    for state, expected in ((ANONYMOUS, words(0)), (opened, words(1, 0))):
        advice = transact(client, put, words(IO_ADVISE) + state + hints)
        expect_op(advice, IO_ADVISE)
        check(advice.read() == expected, "IO_ADVISE returned incorrect accepted hints")
    invalid = words(IO_ADVISE) + words(1) + b"invalidstate" + hints
    advice = transact(client, put, invalid, status=BAD_STATEID)
    check(read_words(advice, 2) == (IO_ADVISE, BAD_STATEID), "IO_ADVISE accepted an unknown stateid")

    punch = words(DEALLOCATE) + opened + struct.pack("!QQ", start, end - start)

    refused = transact(client, put, punch, status=IO)
    check(read_words(refused, 2) == (DEALLOCATE, IO), "DEALLOCATE fault was not returned")
    check(source.read_bytes() == original, "failed DEALLOCATE changed the file")

    reply = transact(client, put, punch)
    expect_op(reply, DEALLOCATE)
    check(reply.read() == b"", "unexpected DEALLOCATE payload")
    expected = original[:start] + bytes(end - start) + original[end:]
    check(source.read_bytes() == expected, "DEALLOCATE changed size or bytes outside the range")
    empty_punch = words(DEALLOCATE) + opened + struct.pack("!QQ", size, 0)
    expect_op(transact(client, put, empty_punch), DEALLOCATE)

    check(seek(0, DATA) == (0, 0), "SEEK_DATA missed the leading data extent")
    eof, first_hole = seek(0, HOLE)
    check(eof == 0 and start <= first_hole < size // 2, "SEEK_HOLE missed the punched extent")
    eof, next_data = seek(size // 2, DATA)
    check(eof == 0 and size // 2 < next_data <= end, "SEEK_DATA missed the trailing data")
    check(seek(size - 1, HOLE, state=opened) == (1, size), "SEEK_HOLE missed the virtual EOF hole")
    for state in (ANONYMOUS, opened):
        for kind in (DATA, HOLE):
            seek(size, kind, state=state, status=NXIO)
            seek(size + 1, kind, state=state, status=NXIO)
    seek(0, 2, status=10090)  # NFS4ERR_UNION_NOTSUPP

    def read_plus(offset, count):
        op = words(READ_PLUS) + opened + struct.pack("!QI", offset, count)
        # A later operation checks that the server decoded exactly the
        # RFC-defined READ_PLUS argument bytes.
        reply = client.call(put, op, words(PUTROOTFH))
        expect_op(reply, PUTFH)
        expect_op(reply, READ_PLUS)
        eof, segments = read_words(reply, 2)
        check(segments <= 1, "expected at most one segment in this reply")
        result = None
        if segments:
            kind, segment_offset = struct.unpack("!IQ", reply.read(12))
            if kind == DATA:
                (length,) = read_words(reply, 1)
                check(segment_offset == offset, "READ_PLUS returned the wrong data offset")
                data = reply.read(length)
                reply.read(-length % 4)
                result = (kind, data)
            else:
                check(kind == HOLE and segment_offset == offset, "invalid READ_PLUS hole")
                result = (kind, struct.unpack("!Q", reply.read(8))[0])
        expect_op(reply, PUTROOTFH)
        check(reply.read() == b"", "unexpected payload after trailing PUTROOTFH")
        return eof, result

    check(read_plus(0, 17) == (0, (DATA, original[:17])), "READ_PLUS data reply was incorrect")
    check(read_plus(first_hole, 33) == (0, (HOLE, 33)), "READ_PLUS hole reply was incorrect")
    check(read_plus(size - 5, 15) == (1, (DATA, original[-5:])), "READ_PLUS missed EOF")
    check(read_plus(size, 15) == (1, None), "READ_PLUS returned data at EOF")
    check(read_plus(size + 1, 15) == (1, None), "READ_PLUS returned data beyond EOF")
    check(read_plus(1, 0) == (0, (DATA, b"")), "zero-count READ_PLUS returned data")
    eof, segment = read_plus(0, size)
    check(eof == 0 and segment[0] == DATA and 0 < len(segment[1]) < 4096,
          "READ_PLUS exceeded the cached-response limit")
    check(segment[1] == original[:len(segment[1])], "short READ_PLUS returned wrong data")

    # Keep the last data extent intact and extend the file with a hole.
    with source.open("r+b") as file:
        file.truncate(size + 8192)
    tail = size + 4096
    check(seek(tail, DATA, state=opened) == (1, tail), "SEEK_DATA changed the offset when no data followed")
    check(seek(tail, HOLE, state=opened) == (0, tail), "SEEK_HOLE missed the trailing hole")
    check(read_plus(tail, 8192) == (1, (HOLE, 4096)), "READ_PLUS lost the trailing hole at EOF")
    with source.open("r+b") as file:
        file.truncate(size)
    close_file(client, file_handle, opened)


def check_seek_write_state(export):
    size = 4096
    (export / "data").write_bytes(b"x" * size)
    client = Client(2, owner=b"seek-write-state")
    file_handle = handle(client)
    put = words(PUTFH) + opaque(file_handle)
    opened = open_file(client, access=2, deny=1)

    def seek(state, kind, offset=0, *, status=0):
        request = words(SEEK) + state + struct.pack("!QI", offset, kind)
        reply = transact(client, put, request, status=status)
        check(read_words(reply, 2) == (SEEK, status), "unexpected SEEK status for write-only state")
        if status:
            check(reply.read() == b"", "failed SEEK returned an extent")
            return None
        return struct.unpack("!IQ", reply.read())

    with (export / "data").open("r+b") as file:
        file.truncate(size * 2)
        seek(opened, DATA, size, status=IO)
        check(seek(opened, DATA, size) == (1, size), "SEEK_DATA retry changed the requested offset")
        file.truncate(size)
    check(seek(opened, DATA) == (0, 0), "SEEK_DATA failed on a write-only open")
    check(seek(opened, HOLE) == (1, size), "write-only open missed the virtual EOF hole")
    for opcode in (READ, READ_PLUS):
        request = words(opcode) + opened + struct.pack("!QI", 0, 1)
        reply = transact(client, put, request, status=OPENMODE)
        check(reply.read() == words(opcode, OPENMODE), "a state that denies reads permitted data reads")

    locked = lock(client, file_handle, opened)
    check(seek(locked, DATA) == (0, 0), "SEEK_DATA rejected a write-lock stateid")
    check(seek(locked, HOLE) == (1, size), "write-lock state missed the virtual EOF hole")
    seek(locked, DATA, size, status=NXIO)
    unlock(client, file_handle, locked)
    close_file(client, file_handle, opened)


def check_read_shares(export):
    source = export / "data"
    initial = source.read_bytes()[:1]
    holder = Client(2, owner=b"read-deny-holder")
    observer = Client(2, owner=b"write-only-reader")
    file_handle = handle(holder)
    put = words(PUTFH) + opaque(file_handle)
    writer = open_file(observer, access=2)
    reservation = open_file(holder, access=2, deny=1)

    def read(client, opcode, state, count, *, offset=0, data=b"", status=0):
        args = state + struct.pack("!QI", offset, count)
        reply = transact(client, put, words(opcode) + args, status=status)
        check(read_words(reply, 2) == (opcode, status), "unexpected read share status")
        expected = b""
        if not status:
            if opcode == READ_PLUS and offset >= source.stat().st_size:
                expected = words(1, 0)
            else:
                expected = words(0) if opcode == READ else words(0, 1, DATA, 0, 0)
                expected += opaque(data)
        check(reply.read() == expected, "unexpected data from read share check")

    for opcode in (READ, READ_PLUS):
        read(observer, opcode, ANONYMOUS, 0, status=IO)
        for state in (ANONYMOUS, writer):
            read(observer, opcode, state, 0)
            read(observer, opcode, state, 1, offset=(1 << 63) - 1)
            read(observer, opcode, state, 1, status=LOCKED)
        read(holder, opcode, reservation, 0, status=OPENMODE)
        read(holder, opcode, reservation, 1, status=OPENMODE)
    close_file(holder, file_handle, reservation)

    locked = lock(observer, file_handle, writer)
    for opcode in (READ, READ_PLUS):
        for state in (writer, locked):
            read(observer, opcode, state, 1, data=initial)

    mode = source.stat().st_mode & 0o777
    source.chmod(0o200)
    try:
        for opcode in (READ, READ_PLUS):
            read(observer, opcode, writer, 1, status=ACCESS)
    finally:
        source.chmod(mode)
    unlock(observer, file_handle, locked)
    close_file(observer, file_handle, writer)


def check_allocation(export, *, read_only):
    source = export / "data"
    original = source.read_bytes()
    size = len(original)
    client = Client(2, owner=b"sparse-allocator")
    file_handle = handle(client)
    put = words(PUTFH) + opaque(file_handle)

    def apply(operation, state, offset, length, *, target=put, status=0):
        args = words(operation) + state + struct.pack("!QQ", offset, length)
        reply = transact(client, target, args, status=status)
        check(read_words(reply, 2) == (operation, status), f"unexpected result for {operation}")
        check(reply.read() == b"", f"unexpected payload after {operation}")

    if read_only:
        for op in (ALLOCATE, DEALLOCATE):
            for count in (0, 4096):
                apply(op, ANONYMOUS, 0, count, status=ROFS)
        check(source.read_bytes() == original, "allocation operation wrote through a read-only export")
        return

    reader = open_file(client, access=1, deny=2)
    for op in (ALLOCATE, DEALLOCATE):
        apply(op, ANONYMOUS, 0, 4096, status=SHARE_DENIED)
        apply(op, reader, 0, 4096, status=OPENMODE)
        apply(op, ANONYMOUS, 0, 4096, target=words(PUTROOTFH), status=ISDIR)
    close_file(client, file_handle, reader)
    check(source.read_bytes() == original, "rejected allocation modified the file")

    writer = open_file(client)
    for state in (writer, ANONYMOUS):
        for op in (ALLOCATE, DEALLOCATE):
            apply(op, state, size + 8192, 0)
    check(source.read_bytes() == original, "zero-length allocation changed the file")
    apply(ALLOCATE, ANONYMOUS, size, 4096)
    check(source.read_bytes() == original + bytes(4096), "anonymous ALLOCATE did not extend the file")

    def verify_allocation():
        check(source.read_bytes() == original + bytes(8192),
              "the dropped ALLOCATE reply did not preserve the mutation")

    args = words(ALLOCATE) + writer + struct.pack("!QQ", size + 4096, 4096)
    reply = client.call(put, args, before_replay=verify_allocation)
    expect_op(reply, PUTFH)
    expect_op(reply, ALLOCATE)
    check(reply.read() == b"", "unexpected payload after replayed ALLOCATE")
    verify_allocation()
    close_file(client, file_handle, writer)


def check_empty_writes(export, limit):
    source = export / "data"
    original = source.read_bytes()
    holder = Client(2, owner=b"empty-writes-holder")
    observer = Client(2, owner=b"empty-writes-observer")
    file_handle = handle(holder)
    put = words(PUTFH) + opaque(file_handle)
    reader = open_file(holder, access=1, deny=2)
    committed = transact(observer, put, words(COMMIT, 0, 0, 0))
    expect_op(committed, COMMIT)
    verifier = committed.read()
    check(len(verifier) == 8, "COMMIT omitted its write verifier")
    modified_at = source.stat().st_mtime_ns

    def issue(client, opcode, state, length, *, offset=0, status=0):
        if opcode == WRITE:
            payload = struct.pack("!QI", offset, 0) + opaque(b"x" * length)
        else:
            payload = struct.pack("!QQ", offset, length)
        reply = transact(client, put, words(opcode) + state + payload, status=status)
        check(read_words(reply, 2) == (opcode, status), "unexpected zero-length operation status")
        expected = words(0, 2) + verifier if opcode == WRITE and not status else b""
        check(reply.read() == expected, "unexpected zero-length operation payload")

    for opcode in (WRITE, ALLOCATE, DEALLOCATE):
        issue(observer, opcode, ANONYMOUS, 0, offset=limit, status=IO)
        issue(observer, opcode, ANONYMOUS, 0, offset=limit)
        issue(holder, opcode, reader, 0, status=OPENMODE)
        denied = LOCKED if opcode == WRITE else SHARE_DENIED
        issue(observer, opcode, ANONYMOUS, 1, status=denied)
        check(source.read_bytes() == original and source.stat().st_mtime_ns == modified_at,
              "empty or rejected operation modified the file")
    close_file(holder, file_handle, reader)

    if limit < (1 << 64) - 1:
        for opcode in (WRITE, ALLOCATE, DEALLOCATE):
            issue(observer, opcode, ANONYMOUS, 0, offset=limit + 1, status=FBIG)
            issue(observer, opcode, ANONYMOUS, 1, offset=limit, status=FBIG)
    check(source.read_bytes() == original and source.stat().st_mtime_ns == modified_at,
          "an operation at the offset boundary modified the file")

    mode = source.stat().st_mode & 0o777
    source.chmod(0o400)
    try:
        for opcode in (WRITE, ALLOCATE, DEALLOCATE):
            issue(observer, opcode, ANONYMOUS, 0, status=ACCESS)
    finally:
        source.chmod(mode)
    check(source.read_bytes() == original, "empty operation changed a non-writable file")


def check_unlinked_sparse(export):
    client = Client(2, owner=b"unlinked-sparse")
    block = 4096
    with tempfile.TemporaryDirectory(dir=export) as temp:
        directory = Path(temp)
        parent = (words(PUTROOTFH), words(LOOKUP) + opaque(directory.name.encode()))
        for deny in (0, 3):
            source = directory / f"source-{deny}"
            source.write_bytes(b"x" * block)
            name = opaque(source.name.encode())
            opening = words(OPEN, 0, 3, deny) + client.client_id + name + words(0, 0) + name
            reply = client.call(*parent, opening, words(GETFH))
            for opcode in (PUTROOTFH, LOOKUP, OPEN):
                expect_op(reply, opcode)
            opened = reply.read(16)
            reply.read(24)  # OPEN change info and flags
            (attr_words,) = read_words(reply, 1)
            reply.read(4 * attr_words)
            check(read_words(reply, 1) == (0,), "unexpected OPEN delegation")
            expect_op(reply, GETFH)
            (length,) = read_words(reply, 1)
            file_handle = reply.read(length)
            put = words(PUTFH) + opaque(file_handle)
            source.unlink()
            source.write_bytes(b"replacement")

            def op(operation, args=b"", *, state=ANONYMOUS, status=0):
                reply = transact(client, put, words(operation) + state + args, status=status)
                check(read_words(reply, 2) == (operation, status), f"wrong status for {operation}")
                if status:
                    check(not reply.read(), f"error returned a payload for {operation}")
                return reply

            def attributes(size, links):
                requested = words(2, 1 << 4, 1 << 3)  # SIZE and NUMLINKS
                reply = transact(client, put, words(9) + requested)
                expect_op(reply, 9)
                check(reply.read() == requested + opaque(struct.pack("!QI", size, links)),
                      "sparse I/O left stale size or link count")

            if deny:
                for operation, args in ((READ, struct.pack("!QI", 0, 4)),
                                        (SEEK, struct.pack("!QI", 0, HOLE)),
                                        (ALLOCATE, struct.pack("!QQ", block, block)),
                                        (DEALLOCATE, struct.pack("!QQ", 0, block))):
                    denied = SHARE_DENIED if operation in (ALLOCATE, DEALLOCATE) else LOCKED
                    op(operation, args, status=denied)
                attributes(block, 1)
            else:
                # The failed write must leave both data and cached attributes alone.
                write = struct.pack("!QII", 0, 2, 4) + b"test"
                op(WRITE, write, status=IO)
                attributes(block, 1)
                read = struct.pack("!QI", 0, 4)
                check(op(READ, read).read() == words(0) + opaque(b"xxxx"),
                      "failed anonymous write changed the unlinked file")
                result = op(WRITE, write)
                check(read_words(result, 2) == (4, 2), "anonymous WRITE failed on open inode")
                attributes(block, 0)
                check(op(READ_PLUS, read).read() == words(0, 1, DATA, 0, 0) + opaque(b"test"),
                      "anonymous READ_PLUS returned the wrong data")
                op(ALLOCATE, struct.pack("!QQ", block, block), state=opened)
                attributes(2 * block, 0)
                op(ALLOCATE, struct.pack("!QQ", 2 * block, block))
                attributes(3 * block, 0)
                op(DEALLOCATE, struct.pack("!QQ", 0, block))
                check(op(SEEK, struct.pack("!QI", 0, HOLE)).read() == words(0, 0, 0),
                      "anonymous SEEK missed the punched hole")
                check(op(READ, read).read() == words(0) + opaque(bytes(4)),
                      "anonymous DEALLOCATE left data in the punched range")
                attributes(3 * block, 0)
            check(source.read_bytes() == b"replacement", "sparse I/O changed a replacement inode")
            close_file(client, file_handle, opened)
            if deny:
                check(op(SEEK, struct.pack("!QI", 0, DATA)).read() == words(0, 0, 0),
                      "SEEK could not check extents of a pinned inode")
                op(ALLOCATE, struct.pack("!QQ", 0, block), status=STALE)
            else:
                op(ALLOCATE, struct.pack("!QQ", 3 * block, block))
                attributes(4 * block, 0)


if __name__ == "__main__":
    minor, export = int(sys.argv[1]), Path(sys.argv[2])
    if sys.argv[3:] == ["--read-only"]:
        check_allocation(export, read_only=True)
    elif sys.argv[3:] == ["--seek-write-state"]:
        check_seek_write_state(export)
    elif sys.argv[3:] == ["--read-shares"]:
        check_read_shares(export)
    elif sys.argv[3:4] == ["--empty-writes"]:
        limit = int(sys.argv[4]) if len(sys.argv) == 5 else (1 << 63) - 1
        check_empty_writes(export, limit)
    elif sys.argv[3:] == ["--unlinked"]:
        check_unlinked_sparse(export)
    else:
        check_sparse(minor, export)
        if minor == 2:
            check_allocation(export, read_only=False)
