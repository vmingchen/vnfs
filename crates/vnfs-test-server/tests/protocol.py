"""Check special-file CREATE and optional operation responses over NFS RPC."""

import os
from itertools import count
from io import BytesIO
from pathlib import Path
import socket
import stat
import struct
import sys
import tempfile
import time

from legacy import CLOSE, DELEGRETURN, OPEN_CONFIRM, LegacyClient, SETCLIENTID_CONFIRM
from locking import DENIED, LOCK, LOCKT, LOCKU, OPEN_DOWNGRADE, READ_LOCK, WRITE_LOCK, lock_args
from offload import read_opaque, read_record
from replay import COMMIT, EXCHANGE_ID, WRITE, Client, LOOKUP, OPEN, PUTFH, PUTROOTFH, READ, RENAME, SAVEFH, SEQUENCE, TAG
from replay import check, expect_op, opaque, read_words, words
from session_lifecycle import ExchangeClient

ACCESS, CREATE, DELEGPURGE, GETATTR, OPENATTR, REMOVE, RESTOREFH = 3, 6, 7, 9, 19, 28, 31
GETFH, LOOKUPP, PUTPUBFH, SECINFO_NO_NAME = 10, 16, 23, 52
BACKCHANNEL_CTL, GET_DIR_DELEGATION, SET_SSV, WANT_DELEGATION = 40, 46, 54, 56
COPY_NOTIFY, WRITE_SAME, CLONE = 61, 70, 71
ALLOCATE, COPY, DEALLOCATE, READ_PLUS, SEEK = 59, 60, 62, 68, 69
LINK, READDIR, READLINK, SECINFO, SETATTR, VERIFY, NVERIFY = 11, 26, 27, 33, 34, 37, 17
SUPPORTED_ATTRS, ACLSUPPORT, CANSETTIME, CHOWN_RESTRICTED = 0, 13, 15, 18
TIME_ACCESS_SET, TIME_DELTA, TIME_MODIFY_SET = 48, 51, 54
FS_LAYOUT_TYPES, LAYOUT_BLKSIZE, SUPPATTR_EXCLCREAT, XATTR_SUPPORT = 62, 65, 75, 82
LAYOUT_HINT, RETENTION_SET, RETENTEVT_SET, MODE_SET_MASKED = 63, 70, 72, 74
OPEN_ARGUMENTS = 86
PERM, EXIST, INVAL, NOTSUPP, BADTYPE, BAD_STATEID, OP_ILLEGAL = 1, 17, 22, 10004, 10007, 10025, 10044
BADXDR, RETRY_UNCACHED_REP = 10036, 10068
SAME, NOT_SAME, ATTRNOTSUPP = 10009, 10027, 10032
TYPE, RDATTR_ERROR, ARCHIVE = 1, 11, 14
LINK_SUPPORT, SYMLINK_SUPPORT, MAXFILESIZE, MAXLINK, MAXNAME = 5, 6, 27, 28, 29
NOENT, IO, WRONGSEC = 2, 5, 10016
ACCESS_DENIED, XDEV, NOTDIR, ISDIR, ROFS, NAMETOOLONG = 13, 18, 20, 21, 30, 63
NOTEMPTY, STALE = 66, 70
SYMLINK, BADCHAR, BADNAME, WRONG_TYPE = 10029, 10040, 10041, 10083
BAD_COOKIE, TOOSMALL, GRACE, NOFILEHANDLE, NO_GRACE = 10003, 10005, 10013, 10020, 10033
NF4REG, NF4DIR, NF4BLK, NF4CHR, NF4LNK, NF4SOCK, NF4FIFO = 1, 2, 3, 4, 5, 6, 7
MODE = (2, 0, 1 << (33 - 32))
TYPE_AND_MODE = (2, 1 << 1, MODE[-1])


def compound(client, *args, status=0):
    if client.minor == 0:
        return client.call(*args, status=status)
    client.sequence += 1
    sequence = client.sequence
    request = client.request(0, sequence, *args)
    reply = client.send(request, len(args) + 1, expected_status=status)
    client.expect_sequence(reply, 0, sequence)
    return reply


def rejected(client, op, expected_status, *, result_op=None):
    reply = compound(client, words(PUTROOTFH), op, status=expected_status)
    expect_op(reply, PUTROOTFH)
    if result_op is None:
        result_op = int.from_bytes(op[:4], "big")
    error_payload = words(0) if result_op == SETATTR else b""
    check(read_words(reply, 2) == (result_op, expected_status) and reply.read() == error_payload,
          f"unexpected response for operation {result_op} (expected {expected_status})")


def check_file_io(client, export, writable):
    root = words(PUTROOTFH)

    def result(prefix, op, status=0):
        reply = compound(client, *prefix, op, status=status)
        for arg in prefix:
            expect_op(reply, int.from_bytes(arg[:4], "big"))
        check(read_words(reply, 2) == (int.from_bytes(op[:4], "big"), status),
              f"unexpected file operation status, expected {status}")
        return reply.read()

    full = words(COMMIT, 0, 0, 0)
    check(result((), full, NOFILEHANDLE) == b"", "COMMIT error carried a verifier")
    write = words(WRITE) + bytes(16) + words(0, 0, 2) + opaque(b"x")
    result((), write, NOFILEHANDLE)
    result((root,), full, ISDIR if writable else ROFS)
    with (tempfile.TemporaryDirectory(prefix="file-io-", dir=export) as directory,
          socket.socket(socket.AF_UNIX) as local_socket):
        path = Path(directory)
        prefix = (root, words(LOOKUP) + opaque(path.name.encode()))
        (path / "data").write_bytes(b"commit payload")
        (path / "link").symlink_to("data")
        os.mkfifo(path / "fifo")
        local_socket.bind(str(path / "socket"))
        file = (*prefix, words(LOOKUP) + opaque(b"data"))
        for name, error in ((b"link", INVAL), (b"fifo", INVAL), (b"socket", INVAL), (None, ISDIR)):
            target = prefix if name is None else (*prefix, words(LOOKUP) + opaque(name))
            target_path = path if name is None else path / name.decode()
            before = target_path.lstat()
            result(target, full, error if writable else ROFS)
            for state in (bytes(16), words(1, 7, 8, 9)):
                read = words(READ) + state + words(0, 0, 1)
                write_invalid = words(WRITE) + state + words(0, 0, 2) + opaque(b"x")
                result(target, read, error)
                result(target, write_invalid, error if writable else ROFS)
                setattr = words(SETATTR) + state + bitmap(4, 33) + opaque(struct.pack("!QI", 1, 0o640))
                check(result(target, setattr, error if writable else ROFS) == words(0),
                      "failed SETATTR reported applying attributes")
            after = target_path.lstat()
            check((after.st_mode, after.st_size) == (before.st_mode, before.st_size),
                  "failed SETATTR changed the object")
        check((path / "data").read_bytes() == b"commit payload", "rejected I/O changed the symlink target")
        overflow = words(COMMIT, 0xFFFFFFFF, 0xFFFFFFFF, 1)
        if not writable:
            result(file, full, ROFS)
            result(file, overflow, ROFS)
            result(file, write, ROFS)
            return
        result(file, overflow, INVAL)
        (path / "data").chmod(0o400)
        verifier = result(file, full)
        check(len(verifier) == 8, "missing COMMIT verifier")
        check(result(file, words(COMMIT, 0, 2, 1)) == verifier, "range COMMIT changed the verifier")
        (path / "data").chmod(0o200)
        check(result(file, full) == verifier, "COMMIT failed to use writable-only file")
        stale_state = words(1, 7, 8, 9)
        chmod = words(SETATTR) + stale_state + bitmap(33) + opaque(words(0o640))
        check(result(file, chmod) == bitmap(33), "metadata-only SETATTR did not report MODE")
        check(stat.S_IMODE((path / "data").stat().st_mode) == 0o640,
              "metadata-only SETATTR did not apply MODE")
        check((path / "data").read_bytes() == b"commit payload", "COMMIT modified file content")


def check_access_modes(client, export, writable):
    supported = 0x1f  # READ, LOOKUP, MODIFY, EXTEND, DELETE.
    with tempfile.TemporaryDirectory(dir=export) as temp:
        path = Path(temp)
        prefix = words(PUTROOTFH), words(LOOKUP) + opaque(path.name.encode())
        for mode, granted in ((0o400, 0x01), (0o200, 0x1c), (0o600, 0x1d),
                              (0o100, 0x02), (0o700, 0x1f)):
            path.chmod(mode)
            try:
                reply = compound(client, *prefix, words(ACCESS, 0x3f))
                expect_op(reply, PUTROOTFH)
                expect_op(reply, LOOKUP)
                expect_op(reply, ACCESS)
                check(reply.read() == words(supported, granted if writable else granted & 0x03),
                      f"wrong advisory access for directory mode {mode:o}")
            finally:
                path.chmod(0o700)

        if writable:
            path.chmod(0o600)
            try:
                create = words(CREATE, NF4DIR) + opaque(b"denied") + words(0, 0)
                reply = compound(client, *prefix, create, status=ACCESS_DENIED)
                expect_op(reply, PUTROOTFH)
                expect_op(reply, LOOKUP)
                check(reply.read() == words(CREATE, ACCESS_DENIED),
                      "CREATE accepted write permission without directory search permission")
            finally:
                path.chmod(0o700)
            check(not (path / "denied").exists(), "failed CREATE left a directory entry")


def check_namespace(client, export, writable):
    rejected_link = words(LINK) + opaque(b"new")
    reply = compound(client, rejected_link, status=NOFILEHANDLE)
    check(reply.read() == words(LINK, NOFILEHANDLE), "LINK skipped the current filehandle check")
    root = words(PUTROOTFH)
    if not writable:
        rename = words(RENAME) + opaque(b"data") + opaque(b"new")
        rejected(client, rename, ROFS)
        return

    if client.minor == 0:
        registration = client.setclientid(owner=b"namespace-test")
        expect_op(client.call(words(SETCLIENTID_CONFIRM) + registration), SETCLIENTID_CONFIRM)
        client_id = registration[:8]
    else:
        client_id = client.client_id

    with tempfile.TemporaryDirectory(prefix="namespace-", dir=export) as directory:
        path = Path(directory)
        (path / "data").write_bytes(b"data")
        (path / "link").symlink_to("data")
        os.link(path / "data", path / "alias")
        parent = (root, words(LOOKUP) + opaque(path.name.encode()))
        source = (*parent, words(LOOKUP) + opaque(b"data"), words(SAVEFH), *parent)
        rename_prefix = (*parent, words(SAVEFH))

        def run(prefix, op, expected=0):
            reply = compound(client, *prefix, op, status=expected)
            for arg in prefix:
                expect_op(reply, int.from_bytes(arg[:4], "big"))
            code = int.from_bytes(op[:4], "big")
            check(read_words(reply, 2) == (code, expected), f"wrong namespace response for {code}")
            if expected:
                check(reply.read() == b"", "unexpected namespace error payload")

        invalid_names = ((b"", INVAL), (b".", BADNAME), (b"..", BADNAME),
                         (b"sub/name", BADCHAR), (b"nul\x00suffix", INVAL),
                         (b"x" * 256, NAMETOOLONG))
        for index, (name, error) in enumerate(invalid_names):
            encoded = opaque(name)
            for op in (words(LOOKUP), words(SECINFO), words(REMOVE)):
                run(parent, op + encoded, error)
            run(parent, words(CREATE, NF4DIR) + encoded + words(0, 0), error)
            owner = opaque(f"namespace-owner-{index}".encode())
            open_file = words(OPEN, 0, 1, 0) + client_id + owner + words(0, 0) + encoded
            run(parent, open_file, error)
            run(source, words(LINK) + encoded, error)
            run(rename_prefix, words(RENAME) + opaque(b"data") + encoded, error)
            run(rename_prefix, words(RENAME) + encoded + opaque(b"data"), error)

        saved_link = (*parent, words(LOOKUP) + opaque(b"link"), words(SAVEFH), *parent)
        run(saved_link, words(RENAME) + opaque(b"data") + opaque(b"new"), NOTDIR)
        run(saved_link, words(LINK) + opaque(b"linkalias"))
        check((path / "linkalias").is_symlink(), "LINK followed the symbolic link")
        run(rename_prefix, words(RENAME) + opaque(b"data") + opaque(b"alias"))
        check((path / "data").stat().st_ino == (path / "alias").stat().st_ino,
              "same-inode RENAME changed the directory entries")
        check(sorted(entry.name for entry in path.iterdir()) == ["alias", "data", "link", "linkalias"],
              "a rejected operation changed the directory")


def check_unlinked_handle(client, export):
    with tempfile.TemporaryDirectory(dir=export) as temp:
        path = Path(temp)
        file = path / "file"
        file.write_bytes(b"original")
        alias = path / "alias"
        os.link(file, alias)
        parent = (words(PUTROOTFH), words(LOOKUP) + opaque(path.name.encode()))
        lookup = words(LOOKUP) + opaque(b"file")

        def handle():
            reply = compound(client, *parent, lookup, words(GETFH))
            for opcode in (PUTROOTFH, LOOKUP, LOOKUP, GETFH):
                expect_op(reply, opcode)
            return read_opaque(reply)

        original = handle()
        put = words(22) + opaque(original)
        read = words(READ) + bytes(16) + words(0, 0, 32)
        file.unlink()
        reply = compound(client, put, read)
        expect_op(reply, 22)
        expect_op(reply, READ)
        check(read_words(reply, 1) == (1,) and read_opaque(reply) == b"original",
              "removing one hard link invalidated the surviving handle")

        link_prefix = (put, words(SAVEFH), *parent)
        link = words(LINK) + opaque(b"linked")
        linked = path / "linked"
        reply = compound(client, *link_prefix, link)
        for opcode in (22, SAVEFH, PUTROOTFH, LOOKUP, LINK):
            expect_op(reply, opcode)
        check(linked.stat().st_ino == alias.stat().st_ino,
              "LINK did not use the surviving inode after the original name was removed")
        linked.unlink()
        alias.unlink()
        file.write_bytes(b"replacement")
        reply = compound(client, *link_prefix, link, status=NOENT)
        for opcode in (22, SAVEFH, PUTROOTFH, LOOKUP):
            expect_op(reply, opcode)
        check(reply.read() == words(LINK, NOENT) and not linked.exists(),
              "LINK revived an unlinked inode from the data cache")
        replacement = handle()
        check(replacement != original, "the replacement reused the deleted filehandle")
        write = words(WRITE) + bytes(16) + words(0, 0, 2) + opaque(b"changed!")
        reply = compound(client, put, write)
        expect_op(reply, 22)
        expect_op(reply, WRITE)
        check(read_words(reply, 2) == (8, 2), "WRITE did not use the cached inode")
        reply = compound(client, put, read)
        expect_op(reply, 22)
        expect_op(reply, READ)
        check(read_words(reply, 1) == (1,) and read_opaque(reply) == b"changed!",
              "cached I/O did not use the original inode")
        check(file.read_bytes() == b"replacement", "cached I/O changed the replacement")

        file.unlink()
        cold = words(22) + opaque(replacement)
        reply = compound(client, cold, write, status=STALE)
        expect_op(reply, 22)
        check(reply.read() == words(WRITE, STALE), "a cold inode accepted a write after unlink")


def check_stale_io_eviction(client, export):
    with tempfile.TemporaryDirectory(dir=export) as temp:
        directory = Path(temp)
        parent = (words(PUTROOTFH), words(LOOKUP) + opaque(directory.name.encode()))
        read = words(READ) + bytes(16) + words(0, 0, 4)
        operations = [read]
        if client.minor:
            operations.append(words(OPEN, 0, 1, 0) + client.client_id + opaque(b"reopen") + words(0, 4))
        if client.minor == 2:
            for opcode in (59, 62):  # ALLOCATE and DEALLOCATE
                operations.append(words(opcode) + bytes(16) + struct.pack("!QQ", 0, 4096))
            operations.append(words(68) + bytes(16) + words(0, 0, 4))  # READ_PLUS
        for operation in operations:
            opcode = int.from_bytes(operation[:4], "big")
            file = directory / f"cold-{opcode}"
            file.write_bytes(b"original")
            reply = compound(client, *parent, words(LOOKUP) + opaque(file.name.encode()), words(GETFH))
            for previous in (PUTROOTFH, LOOKUP, LOOKUP, GETFH):
                expect_op(reply, previous)
            put = words(22) + opaque(read_opaque(reply))
            file.unlink()
            file.write_bytes(b"replacement")

            if opcode == READ:
                reply = compound(client, put, read, status=IO)
                expect_op(reply, 22)
                check(reply.read() == words(READ, IO), "wrong injected READ result")
                expect_op(compound(client, put), 22)
            reply = compound(client, put, operation, status=STALE)
            expect_op(reply, 22)
            check(reply.read() == words(opcode, STALE), "the first stale error ended at the wrong operation")
            reply = compound(client, put, status=STALE)
            check(reply.read() == words(22, STALE), "PUTFH accepted a retired filehandle")
            check(file.read_bytes() == b"replacement", "stale I/O changed the replacement")


def check_unlinked_attributes(client, export):
    requested = bitmap(4, 35)  # SIZE and NUMLINKS
    with tempfile.TemporaryDirectory(dir=export) as temp:
        path = Path(temp)
        prefix = (words(PUTROOTFH), words(LOOKUP) + opaque(path.name.encode()))
        lookup = words(LOOKUP) + opaque(b"file")
        file = path / "file"

        def handle():
            reply = compound(client, *prefix, lookup, words(GETFH))
            for op in (PUTROOTFH, LOOKUP, LOOKUP, GETFH):
                expect_op(reply, op)
            return read_opaque(reply)

        def getattr_(fh, status=0):
            reply = compound(client, words(22) + opaque(fh), words(GETATTR) + requested, status=status)
            expect_op(reply, 22)
            if status:
                check(reply.read() == words(GETATTR, status), "faulted GETATTR returned attributes")
                return None
            expect_op(reply, GETATTR)
            check(reply.read(len(requested)) == requested, "GETATTR returned the wrong attribute mask")
            values = read_opaque(reply)
            check(not reply.read(), "unexpected data after GETATTR attributes")
            return values

        file.write_bytes(b"original")
        original = handle()
        file.unlink()
        file.write_bytes(b"new")
        getattr_(original, IO)
        old_values = struct.pack("!QI", 8, 1)
        check(getattr_(original) == old_values, "GETATTR lost the unlinked file's cached attributes")
        for op, status in ((VERIFY, 0), (NVERIFY, SAME)):
            reply = compound(client, words(22) + opaque(original),
                             words(op) + requested + opaque(old_values), status=status)
            expect_op(reply, 22)
            check(reply.read() == words(op, status), "attribute comparison ignored the cached values")
        reply = compound(client, words(22) + opaque(original), words(ACCESS, 1))
        expect_op(reply, 22)
        expect_op(reply, ACCESS)
        check(reply.read() == words(1, 1), "ACCESS lost read permission on the cached object")
        replacement = handle()
        check(replacement != original, "replacement reused the old filehandle")
        check(getattr_(replacement) == struct.pack("!QI", 3, 1),
              "replacement inherited the deleted file's attributes")


def check_unlinked_open(client, export):
    if client.minor == 0:
        identity = client.setclientid(owner=b"unlinked-open")
        expect_op(client.call(words(SETCLIENTID_CONFIRM) + identity), SETCLIENTID_CONFIRM)
        client_id = identity[:8]
        remover = LegacyClient()
    else:
        client_id = client.client_id
        remover = Client(client.minor, owner=b"open-file-remover")

    requested = bitmap(4, 33, 35)  # SIZE, MODE, and NUMLINKS
    size_mask, mode_mask = bitmap(4), bitmap(33)

    def commit(put, offset=0, count=0, status=0):
        op = words(COMMIT) + struct.pack("!QI", offset, count)
        reply = compound(client, put, op, status=status)
        expect_op(reply, 22)
        check(read_words(reply, 2) == (COMMIT, status), "wrong COMMIT status")
        verifier = reply.read()
        check(len(verifier) == (0 if status else 8), "wrong COMMIT verifier length")
        return verifier

    def setattr_(put, state, mask, values, status=0):
        op = words(SETATTR) + state + mask + opaque(values)
        reply = compound(client, put, op, status=status)
        expect_op(reply, 22)
        check(reply.read() == words(SETATTR, status) + (words(0) if status else mask),
              "SETATTR returned an unexpected attribute mask")

    with tempfile.TemporaryDirectory(dir=export) as temp:
        path = Path(temp)
        parent = (words(PUTROOTFH), words(LOOKUP) + opaque(path.name.encode()))
        for method in ("local", "local-warm", "remove", "rename"):
            entry = path / method
            entry.write_bytes(b"original")
            entry.chmod(0o640)
            name = opaque(method.encode())
            opening = words(OPEN, 0, 3, 0) + client_id + name + words(0, 0) + name
            reply = compound(client, *parent, opening, words(GETFH))
            for code in (PUTROOTFH, LOOKUP, OPEN):
                expect_op(reply, code)
            state = reply.read(16)
            reply.read(20)  # change_info
            flags, attr_words = read_words(reply, 2)
            reply.read(attr_words * 4)
            check(read_words(reply, 1) == (0,), "unexpected delegation on unlinked open")
            expect_op(reply, GETFH)
            put = words(22) + opaque(read_opaque(reply))
            close_seq = 1
            if flags & 2:  # OPEN4_RESULT_CONFIRM
                reply = compound(client, put, words(OPEN_CONFIRM) + state + words(1))
                expect_op(reply, 22)
                expect_op(reply, OPEN_CONFIRM)
                state = reply.read(16)
                close_seq = 2

            def attributes(size, links, mode=0o640):
                reply = compound(client, put, words(GETATTR) + requested)
                expect_op(reply, 22)
                expect_op(reply, GETATTR)
                check(reply.read() == requested + opaque(struct.pack("!QII", size, mode, links)),
                      f"wrong attributes after {method}")

            if method == "local":
                entry.unlink()
                attributes(8, 1)
                setattr_(put, state, size_mask, struct.pack("!Q", 4), IO)
                attributes(8, 1)
                commit(put, status=IO)
                attributes(8, 1)
                commit(put)
                attributes(8, 0)
            elif method == "local-warm":
                commit(put)
                entry.unlink()
                attributes(8, 0)
            else:
                if method == "remove":
                    prefix, operation = parent, words(REMOVE) + name
                else:
                    (path / "replacement").write_bytes(b"new")
                    prefix = (*parent, words(SAVEFH))
                    operation = words(RENAME) + opaque(b"replacement") + name
                reply = compound(remover, *prefix, operation, status=IO)
                for op in prefix:
                    expect_op(reply, int.from_bytes(op[:4], "big"))
                check(reply.read() == operation[:4] + words(IO), "wrong injected unlink error")
                check(entry.read_bytes() == b"original", "injected namespace failure changed the file")
                attributes(8, 1)
                reply = compound(remover, *prefix, operation)
                for op in (*prefix, operation):
                    expect_op(reply, int.from_bytes(op[:4], "big"))
                attributes(8, 0)

            reply = compound(client, put, words(READ) + state + words(0, 0, 16))
            expect_op(reply, 22)
            expect_op(reply, READ)
            check(reply.read() == words(1) + opaque(b"original"), "open state lost the unlinked data")
            reply = compound(client, put, words(WRITE) + state + words(0, 8, 0) + opaque(b"!"))
            expect_op(reply, 22)
            expect_op(reply, WRITE)
            check(read_words(reply, 2) == (1, 0), "unstable write through open state failed")
            verifier = reply.read()
            commit(put, (1 << 64) - 1, 1, status=INVAL)
            check(commit(put, 8, 1) == verifier, "COMMIT changed the WRITE verifier")
            attributes(9, 0)
            setattr_(put, state, size_mask, struct.pack("!Q", 4))
            attributes(4, 0)
            setattr_(put, bytes(16), mode_mask, words(0o600))
            attributes(4, 0, 0o600)
            truncate_id = state if method == "local-warm" else bytes(16)
            setattr_(put, truncate_id, size_mask, struct.pack("!Q", 2))
            attributes(2, 0, 0o600)
            reply = compound(client, put, words(READ) + state + words(0, 0, 16))
            expect_op(reply, 22)
            expect_op(reply, READ)
            check(reply.read() == words(1) + opaque(b"or"), "SETATTR failed to truncate the open inode")
            if method == "rename":
                check(entry.read_bytes() == b"new", "stateful WRITE changed the replacement")
            elif method == "remove":
                check(not entry.exists(), "stateful WRITE restored the removed name")

            reply = compound(client, put, words(CLOSE, close_seq) + state)
            expect_op(reply, 22)
            expect_op(reply, CLOSE)
            if method in ("local", "local-warm"):
                attributes(2, 0, 0o600)
                if method == "local":
                    check(commit(put) == verifier, "anonymous truncate did not retain cached data")
                    continue
                commit(put, status=STALE)
            reply = compound(client, put, status=STALE)
            check(reply.read() == words(22, STALE), "closed handle stayed valid")

        for name, mask, value in ((b"cold-mode", mode_mask, words(0o700)),
                                  (b"cold-size", size_mask, struct.pack("!Q", 1)),
                                  (b"cold-commit", None, None)):
            entry = path / name.decode()
            entry.write_bytes(b"old")
            reply = compound(client, *parent, words(LOOKUP) + opaque(name), words(GETFH))
            for op in (PUTROOTFH, LOOKUP, LOOKUP, GETFH):
                expect_op(reply, op)
            put = words(22) + opaque(read_opaque(reply))
            entry.unlink()
            entry.write_bytes(b"replacement")
            if mask is None:
                commit(put, status=STALE)
            else:
                setattr_(put, bytes(16), mask, value, STALE)
            reply = compound(client, put, status=STALE)
            check(reply.read() == words(22, STALE), "failed operation left the stale handle cached")
            check(entry.read_bytes() == b"replacement", "operation changed the replacement inode")


def check_unlinked_locks(client, export):
    observer = LegacyClient() if client.minor == 0 else Client(client.minor, owner=b"lock-observer")
    if client.minor == 0:
        identity = client.setclientid(owner=b"unlinked-lock-holder")
        observer_identity = observer.setclientid(owner=b"unlinked-lock-observer")
        expect_op(client.call(words(SETCLIENTID_CONFIRM) + identity), SETCLIENTID_CONFIRM)
        expect_op(observer.call(words(SETCLIENTID_CONFIRM) + observer_identity), SETCLIENTID_CONFIRM)
        client_id, observer_id = identity[:8], observer_identity[:8]
    else:
        client_id, observer_id = client.client_id, observer.client_id

    with tempfile.TemporaryDirectory(dir=export) as temp:
        directory = Path(temp)
        parent = (words(PUTROOTFH), words(LOOKUP) + opaque(directory.name.encode()))
        for mode in ("cold", "cached", "open", "removed"):
            file = directory / mode
            file.write_bytes(b"original")
            name = opaque(mode.encode())
            live = mode in ("open", "removed")
            operation = (words(OPEN, 0, 3, 0) + client_id + name + words(0, 0) + name
                         if live else words(LOOKUP) + name)
            reply = compound(client, *parent, operation, words(GETFH))
            for op in (PUTROOTFH, LOOKUP, OPEN if live else LOOKUP):
                expect_op(reply, op)
            confirm = False
            if live:
                state = reply.read(16)
                reply.read(20)
                flags, attr_words = read_words(reply, 2)
                reply.read(4 * attr_words)
                check(read_words(reply, 1) == (0,), "unexpected delegation for lock test")
                confirm = bool(flags & 2)
            expect_op(reply, GETFH)
            put = words(22) + opaque(read_opaque(reply))
            if confirm:
                reply = compound(client, put, words(OPEN_CONFIRM) + state + words(1))
                expect_op(reply, 22)
                expect_op(reply, OPEN_CONFIRM)
                state = reply.read(16)
            if mode == "cached":
                reply = compound(client, put, words(READ) + bytes(16) + words(0, 0, 4))
                expect_op(reply, 22)
                expect_op(reply, READ)
            if mode == "removed":
                reply = compound(observer, *parent, words(REMOVE) + name)
                for op in (PUTROOTFH, LOOKUP, REMOVE):
                    expect_op(reply, op)
            else:
                file.unlink()
            file.write_bytes(b"replacement")

            test = lock_args(LOCKT, WRITE_LOCK, 0, 8) + observer_id + opaque(b"probe")

            def lock_test(expected=0):
                reply = compound(observer, put, test, status=expected)
                expect_op(reply, 22)
                check(read_words(reply, 2) == (LOCKT, expected), f"wrong LOCKT status for {mode}")
                return reply.read()

            if mode == "cold":
                check(not lock_test(ACCESS_DENIED), "injected LOCKT returned a payload")
                check(not lock_test(STALE), "stale LOCKT returned a denial")
                expect_op(compound(observer, put), 22)
                continue
            check(not lock_test(), "uncontended LOCKT returned a denial")
            if live:
                lock = words(LOCK, WRITE_LOCK, 0) + struct.pack("!QQ", 0, 8)
                lock += words(1, 2 if confirm else 0) + state + words(0) + client_id + name
                reply = compound(client, put, lock)
                expect_op(reply, 22)
                expect_op(reply, LOCK)
                locked = reply.read(16)

                denial = struct.pack("!QQI", 0, 8, WRITE_LOCK) + client_id + name
                check(lock_test(DENIED) == denial, "LOCKT lost the unlinked file's lock owner")

                # A fresh lookup of the same name must test the different inode.
                reply = compound(observer, *parent, words(LOOKUP) + name, test)
                for op in (PUTROOTFH, LOOKUP, LOOKUP, LOCKT):
                    expect_op(reply, op)

                unlock = words(LOCKU, WRITE_LOCK, 1) + locked + struct.pack("!QQ", 0, 8)
                reply = compound(client, put, unlock)
                expect_op(reply, 22)
                expect_op(reply, LOCKU)
                check(not lock_test(), "LOCKU left a lock on the unlinked inode")


def check_removed_directory(client, export):
    if client.minor == 0:
        identity = client.setclientid(owner=b"removed-directory")
        expect_op(client.call(words(SETCLIENTID_CONFIRM) + identity), SETCLIENTID_CONFIRM)
        client_id = identity[:8]
    else:
        client_id = client.client_id

    with tempfile.TemporaryDirectory(dir=export) as temp:
        path = Path(temp)
        (path / "source").write_bytes(b"source")
        parent = (words(PUTROOTFH), words(LOOKUP) + opaque(path.name.encode()))
        name = opaque(b"child")
        cases = (
            ("link", STALE, False),
            ("mkdir", STALE, True),
            ("symlink", STALE, True),
            ("fifo", STALE, True),
            ("remove", NOENT, False),
            ("rename-to", STALE, False),
            ("rename-from", NOENT, False),
            ("open-existing", NOENT, False),
            ("open-unchecked", STALE, True),
            ("open-guarded", STALE, True),
            ("open-exclusive", STALE, True),
        )
        if client.minor:
            cases += (("open-exclusive-attrs", STALE, True),)
        for case, status, evicts in cases:
            directory = path / case
            directory.mkdir()
            lookup = words(LOOKUP) + opaque(case.encode())
            reply = compound(client, *parent, lookup, words(GETFH))
            for op in (PUTROOTFH, LOOKUP, LOOKUP, GETFH):
                expect_op(reply, op)
            put = words(22) + opaque(read_opaque(reply))
            directory.rmdir()
            directory.mkdir()
            (directory / "child").write_bytes(b"replacement")

            def rejected_at(prefix, op, expected):
                result = compound(client, *prefix, op, status=expected)
                for previous in prefix:
                    expect_op(result, int.from_bytes(previous[:4], "big"))
                check(result.read() == op[:4] + words(expected), f"wrong {case} response")

            for opcode in (LOOKUP, SECINFO):
                rejected_at((put,), words(opcode) + name, NOENT)

            prefix = (put,)
            if case == "link":
                prefix = (*parent, words(LOOKUP) + opaque(b"source"), words(SAVEFH), put)
                operation = words(LINK) + name
            elif case in ("mkdir", "symlink", "fifo"):
                kind = {"mkdir": NF4DIR, "symlink": NF4LNK, "fifo": NF4FIFO}[case]
                target = opaque(b"target") if case == "symlink" else b""
                operation = words(CREATE, kind) + target + name + words(0, 0)
            elif case == "rename-to":
                prefix = (*parent, words(SAVEFH), put)
                operation = words(RENAME) + opaque(b"source") + name
            elif case == "rename-from":
                prefix = (put, words(SAVEFH), *parent)
                operation = words(RENAME) + name + opaque(b"moved")
            elif case == "remove":
                operation = words(REMOVE) + name
            else:
                how = {
                    "open-existing": words(0),
                    "open-unchecked": words(1, 0, 0, 0),
                    "open-guarded": words(1, 1, 0, 0),
                    "open-exclusive": words(1, 2) + b"verifier",
                    "open-exclusive-attrs": words(1, 3) + b"verifier" + words(0, 0),
                }[case]
                operation = (words(OPEN, 0, 3, 0) + client_id + opaque(case.encode())
                             + how + words(0) + name)
            if case == "mkdir":
                rejected_at(prefix, operation, IO)
                expect_op(compound(client, put), 22)
            rejected_at(prefix, operation, status)
            if evicts:
                rejected_at((), put, STALE)
            else:
                expect_op(compound(client, put), 22)
            check((directory / "child").read_bytes() == b"replacement",
                  f"{case} changed the replacement directory")
            check((path / "source").read_bytes() == b"source", f"{case} changed the source")
            check(not (path / "moved").exists(), "RENAME moved a replacement entry")


def check_readlink_cache(client, export):
    readlink = 27
    with tempfile.TemporaryDirectory(dir=export) as temp:
        path = Path(temp)
        parent = (words(PUTROOTFH), words(LOOKUP) + opaque(path.name.encode()))
        lookup = words(LOOKUP) + opaque(b"link")
        link = path / "link"

        def handle():
            reply = compound(client, *parent, lookup, words(GETFH))
            for opcode in (PUTROOTFH, LOOKUP, LOOKUP, GETFH):
                expect_op(reply, opcode)
            return read_opaque(reply)

        def target(fh, status=0):
            reply = compound(client, words(22) + opaque(fh), words(readlink), status=status)
            expect_op(reply, 22)
            check(read_words(reply, 2) == (readlink, status), "unexpected READLINK status")
            value = read_opaque(reply) if not status else None
            check(not reply.read(), "unexpected trailing READLINK data")
            return value

        link.symlink_to("original")
        cold = handle()
        target(cold, IO)
        link.unlink()
        link.symlink_to("replacement")
        target(cold, STALE)

        warm = handle()
        check(target(warm) == b"replacement", "READLINK returned the wrong target")
        link.unlink()
        link.symlink_to("latest")
        check(target(warm) == b"replacement", "cached READLINK lost its original target")
        check(target(handle()) == b"latest", "new symlink inherited the old READLINK target")


def special_files(client, export):
    for kind, name, predicate, kind_mode in (
        (NF4FIFO, b"wire-fifo", stat.S_ISFIFO, stat.S_IFIFO),
        (NF4SOCK, b"wire-socket", stat.S_ISSOCK, stat.S_IFSOCK),
        (NF4CHR, b"wire-character", stat.S_ISCHR, stat.S_IFCHR),
        (NF4BLK, b"wire-block", stat.S_ISBLK, stat.S_IFBLK),
    ):
        device = (1, 3) if kind == NF4CHR else (7, 0)
        path = export / name.decode()
        create = words(CREATE, kind)
        if kind in (NF4CHR, NF4BLK):
            create += words(*device)
            probe = export / "local-device"
            try:
                os.mknod(probe, kind_mode | 0o666, os.makedev(*device))
            except PermissionError:
                rejected(client, create + opaque(name) + words(*MODE) + opaque(words(0o666)), PERM)
                check(not path.exists(), "permission failure left a device node")
                continue
            else:
                probe.unlink()
        create += opaque(name) + words(*MODE) + opaque(words(0o666))
        getattr_op = words(GETATTR, *TYPE_AND_MODE)
        reply = compound(client, words(PUTROOTFH), create, getattr_op)
        expect_op(reply, PUTROOTFH)
        expect_op(reply, CREATE)
        check(len(reply.read(20)) == 20, "truncated CREATE change info")
        check(read_words(reply, 3) == MODE, "CREATE did not report setting the requested mode")
        expect_op(reply, GETATTR)
        check(read_words(reply, 3) == TYPE_AND_MODE, "GETATTR did not return type and mode")
        check(read_words(reply, 3) == (8, kind, 0o666) and reply.read() == b"",
              "GETATTR returned the wrong special file type or mode")
        attrs = path.lstat()
        check(predicate(attrs.st_mode) and stat.S_IMODE(attrs.st_mode) == 0o666,
              "backing special file has the wrong type or mode")
        if kind in (NF4CHR, NF4BLK):
            check((os.major(attrs.st_rdev), os.minor(attrs.st_rdev)) == device,
                  "backing device has the wrong major and minor")
        rejected(client, create, EXIST, result_op=CREATE)
        reply = compound(client, words(PUTROOTFH), words(REMOVE) + opaque(name))
        expect_op(reply, PUTROOTFH)
        expect_op(reply, REMOVE)
        check(not path.exists(), "REMOVE did not remove the special file")
    rejected(client, words(CREATE, NF4REG) + opaque(b"regular") + words(0, 0), BADTYPE)


def creation_attrs(client, export):
    atime, mtime, ns = 1_700_000_000, 1_700_000_071, 123_456_789
    will_check_owner = os.getuid()
    mode_bits = (1 << 1) | (1 << 4) | (1 << 5)
    time_bits = (1 << 16) | (1 << 22)
    root = words(PUTROOTFH)

    def pack_attrs(*, mode, owner=None, size=None, times=True):
        bitmap = (2, int(size is not None) << 4, mode_bits | (time_bits if times else 0))
        uid = will_check_owner if owner is None else owner
        body = words(mode) + opaque(str(uid).encode()) + opaque(str(os.getgid()).encode())
        if size is not None:
            body = struct.pack("!Q", size) + body
        if times:
            body += struct.pack("!IqIIqI", 1, atime, ns, 1, mtime, ns)
        return bitmap, words(*bitmap) + opaque(body)

    def verify(path, mode, *, times=True, size=None):
        attrs = path.lstat()
        check((attrs.st_uid, attrs.st_gid) == (will_check_owner, os.getgid()),
              f"wrong ownership on {path.name}")
        check(stat.S_IMODE(attrs.st_mode) == mode, f"wrong mode on {path.name}")
        if times:
            check((attrs.st_atime_ns, attrs.st_mtime_ns) ==
                  (atime * 10**9 + ns, mtime * 10**9 + ns), f"wrong times on {path.name}")
        if size is not None:
            check(attrs.st_size == size, f"wrong size on {path.name}")

    for kind, name, mode in ((NF4DIR, "attrs-directory", 0o750),
                             (NF4LNK, "attrs-link", 0o777),
                             (NF4FIFO, "attrs-fifo", 0o640)):
        payload = opaque(b"data") if kind == NF4LNK else b""
        bitmap, attr = pack_attrs(mode=mode)
        reply = compound(client, root, words(CREATE, kind) + payload + opaque(name.encode()) + attr)
        expect_op(reply, PUTROOTFH)
        expect_op(reply, CREATE)
        check(len(reply.read(20)) == 20 and read_words(reply, 3) == bitmap and reply.read() == b"",
              "CREATE returned the wrong attribute mask")
        verify(export / name, mode)
        remove = compound(client, root, words(REMOVE) + opaque(name.encode()))
        expect_op(remove, PUTROOTFH)
        expect_op(remove, REMOVE)

    if will_check_owner != 0:
        _, attr = pack_attrs(mode=0o700, owner=0)
        rejected(client, words(CREATE, NF4DIR) + opaque(b"rejected-directory") + attr, PERM)
        check(not (export / "rejected-directory").exists(), "failed CREATE left a directory")
    if client.minor == 0:
        identity = client.setclientid(owner=b"creation-attrs")
        expect_op(client.call(words(SETCLIENTID_CONFIRM) + identity), SETCLIENTID_CONFIRM)
        client_id = identity[:8]
    else:
        client_id = client.client_id
    owners = count()

    def open_create(name, method, attrs, *, access=3, verifier=b"wirev001"):
        verifier = verifier if method in (2, 3) else b""
        owner = opaque(f"creation-attrs-{next(owners)}".encode())
        return (words(OPEN, 0, access, 0) + client_id + owner
                + words(1, method) + verifier + attrs + words(0) + opaque(name.encode()))

    def expect_open_attrs(reply, bitmap):
        expect_op(reply, PUTROOTFH)
        expect_op(reply, OPEN)
        check(len(reply.read(40)) == 40, "truncated OPEN state or change info")
        check(read_words(reply, len(bitmap)) == bitmap and reply.read() == words(0),
              "OPEN returned the wrong attribute mask")

    for method, name in ((0, "invalid-unchecked"), (1, "invalid-guarded")):
        rejected(client, open_create(name, method, words(1, 1 << TYPE) + opaque(words(NF4REG))), INVAL)
        check(not (export / name).exists(), "failed OPEN created a file")

    rejected(client, open_create("invalid-share-access", 1, words(0, 0), access=3 | (1 << 31)), INVAL)
    check(not (export / "invalid-share-access").exists(), "invalid share bits created a file")
    if client.minor == 0:
        rejected(client, open_create("invalid-delegation-hints", 1, words(0, 0), access=3 | 0x30000),
                 INVAL)
        check(not (export / "invalid-delegation-hints").exists(), "NFSv4.0 honored delegation hints")

    modes = [(0, "attrs-unchecked", True), (1, "attrs-guarded", True)]
    if client.minor != 0:
        modes.append((3, "attrs-exclusive", False))
    for method, name, times in modes:
        bitmap, attr = pack_attrs(mode=0o640, size=5, times=times)
        access = 3 | 0x30000 if method == 1 and client.minor >= 1 else 3
        reply = compound(client, root, open_create(name, method, attr, access=access))
        expect_open_attrs(reply, bitmap)
        verify(export / name, 0o640, times=times, size=5)
        if method == 0:
            _, attr = pack_attrs(mode=0o600, size=0)
            reply = compound(client, root, open_create(name, method, attr))
            expect_open_attrs(reply, (1, 1 << 4))
            check(stat.S_IMODE((export / name).stat().st_mode) == 0o640,
                  "UNCHECKED changed an existing file's mode")
            check((export / name).stat().st_size == 0, "UNCHECKED did not honor size zero")
        (export / name).unlink()

    if will_check_owner != 0:
        _, attr = pack_attrs(mode=0o600, size=0, owner=0)
        rejected(client, open_create("rejected-file", 1, attr), PERM)
        check(not (export / "rejected-file").exists(), "failed OPEN left a file")
    if client.minor != 0:
        _, attr = pack_attrs(mode=0o600, size=0)
        rejected(client, open_create("rejected-exclusive", 3, attr), INVAL)
        check(not (export / "rejected-exclusive").exists(), "invalid EXCLUSIVE4_1 left a file")
    check_exclusive_open(client, export, open_create, expect_open_attrs)


def check_exclusive_open(client, export, open_create, expect_open_attrs):
    mode_bit = (2, 0, 2)
    root = words(PUTROOTFH)
    with tempfile.TemporaryDirectory(prefix="exclusive-open-", dir=export) as directory:
        path = Path(directory)
        (path / "regular").write_bytes(b"existing")
        (path / "directory").mkdir()
        (path / "symlink").symlink_to("regular")
        os.mkfifo(path / "fifo")
        for method in ((2,) if client.minor == 0 else (2, 3)):
            initial = words(*mode_bit) + opaque(words(0o640)) if method == 3 else b""
            retry = words(*mode_bit) + opaque(words(0o600)) if method == 3 else b""
            expected_attrs = mode_bit if method == 3 else (0,)
            for name, error in (("regular", EXIST), ("directory", ISDIR),
                                ("symlink", SYMLINK), ("fifo", SYMLINK)):
                relative = f"{path.name}/{name}"
                parent = words(LOOKUP) + opaque(path.name.encode())
                request = open_create(name, method, initial)
                reply = compound(client, root, parent, request, status=error)
                expect_op(reply, PUTROOTFH)
                expect_op(reply, LOOKUP)
                check(reply.read() == words(OPEN, error), f"exclusive OPEN returned wrong error for {relative}")

            # Use a fresh OPEN owner so an owner or session replay cannot hide
            # whether the server matched the verifier stored on the inode.
            name = f"exclusive-repeat-{method}-{path.name}"
            created = export / name
            try:
                expect_open_attrs(compound(client, root, open_create(name, method, initial)), expected_attrs)
                ino = created.stat().st_ino
                created.write_bytes(b"preserved")
                expect_open_attrs(compound(client, root, open_create(name, method, retry)), expected_attrs)
                check(created.stat().st_ino == ino and created.read_bytes() == b"preserved",
                      "repeated exclusive OPEN replaced or truncated the file")
                check(stat.S_IMODE(created.stat().st_mode) == (0o640 if method == 3 else 0o600),
                      "repeated exclusive OPEN reapplied creation attributes")
                rejected(client, open_create(name, method, initial, verifier=b"wirev002"), EXIST)
            finally:
                created.unlink(missing_ok=True)


def check_open_replies(client, export):
    if client.minor == 0:
        identity = client.setclientid(owner=b"open-replies")
        expect_op(client.call(words(SETCLIENTID_CONFIRM) + identity), SETCLIENTID_CONFIRM)
        client_id = identity[:8]
    else:
        client_id = client.client_id
    owners = count()
    root = words(PUTROOTFH)

    def request(access, how, claim):
        owner = opaque(f"open-reply-{next(owners)}".encode())
        return words(OPEN, 0, access, 0) + client_id + owner + how + claim

    with tempfile.TemporaryDirectory(prefix="open-", dir=export) as directory:
        path = Path(directory)
        (path / "file").write_bytes(b"contents")
        os.mkfifo(path / "fifo")
        parent = words(LOOKUP) + opaque(path.name.encode())
        for how, error in ((words(0), SYMLINK), (words(1, 0, 0, 0), SYMLINK),
                           (words(1, 1, 0, 0), EXIST)):
            reply = compound(client, root, parent, request(1, how, words(0) + opaque(b"fifo")),
                             status=error)
            expect_op(reply, PUTROOTFH)
            expect_op(reply, LOOKUP)
            check(reply.read() == words(OPEN, error), "unexpected OPEN result on FIFO")
        if client.minor == 0:
            lookup = words(LOOKUP) + opaque(b"file")
            reply = compound(client, root, parent, lookup, request(1, words(0), words(4)),
                             status=NOTSUPP)
            for op in (PUTROOTFH, LOOKUP, LOOKUP):
                expect_op(reply, op)
            check(reply.read() == words(OPEN, NOTSUPP), "NFSv4.0 accepted CLAIM_FH")
            return
        for want, delegation in ((0, words(0)), (0x100, words(3, 3)), (0x200, words(3, 3)),
                                 (0x300, words(3, 3)), (0x400, words(3, 0)), (0x500, words(3, 0))):
            reply = compound(client, root, parent,
                             request(1 | want, words(0), words(0) + opaque(b"file")))
            for op in (PUTROOTFH, LOOKUP, OPEN):
                expect_op(reply, op)
            check(len(reply.read(40)) == 40, "truncated OPEN result")
            check(reply.read() == words(0) + delegation, "incorrect OPEN delegation response")


def check_open_claims(client):
    root = words(PUTROOTFH)
    lookup = words(LOOKUP) + opaque(b"data")
    no_create, create = words(0), words(1, 0, 0, 0)
    named = words(0) + opaque(b"data")
    own_file = words(4)
    open_owner = count()

    def verify(prefix, how, claim, status=0):
        owner = opaque(f"claim-owner-{next(open_owner)}".encode())
        op = words(OPEN, 0, 1, 0) + client.client_id + owner + how + claim
        reply = compound(client, *prefix, op, status=status)
        for op in prefix:
            expect_op(reply, int.from_bytes(op[:4], "big"))
        if status:
            check(reply.read() == words(OPEN, status), f"OPEN claim should return {status}")
        else:
            expect_op(reply, OPEN)

    verify((root,), no_create, named, GRACE)
    verify((root, lookup), no_create, own_file)
    expect_op(compound(client, words(58, 0)), 58)
    verify((root,), no_create, named)
    verify((root, lookup), create, own_file, INVAL)
    verify((root,), create, words(2) + bytes(16) + opaque(b"data"), INVAL)
    verify((root, lookup), create, words(5) + bytes(16), INVAL)
    verify((root, lookup), create, words(1, 0), NO_GRACE)
    verify((root,), no_create, words(3) + opaque(b"data"), NOTSUPP)
    verify((root, lookup), no_create, words(6), NOTSUPP)


def current_stateid(client, export):
    if client.minor == 0:
        return
    other = export / "stateid-other"
    other.write_bytes(b"unrelated")
    root = words(PUTROOTFH)

    def open_named(name):
        return words(OPEN, 0, 1, 0) + client.client_id + opaque(b"current-owner") + words(0, 0) + opaque(name)

    def expect_open(reply):
        expect_op(reply, OPEN)
        reply.read(40)  # Stateid, change info and flags.
        (attributes,) = read_words(reply, 1)
        reply.read(attributes * 4)
        check(read_words(reply, 1) == (0,), "unexpected OPEN delegation")

    read = words(READ, 1) + bytes(12) + words(0, 0, 8)
    first = open_named(b"data")
    second = open_named(other.name.encode())
    reply = compound(client, root, first, words(SAVEFH), root, second, words(RESTOREFH), read)
    for op in (PUTROOTFH, OPEN, SAVEFH, PUTROOTFH, OPEN, RESTOREFH, READ):
        if op == OPEN:
            expect_open(reply)
        else:
            expect_op(reply, op)
    check(reply.read() == words(0) + opaque((export / "data").read_bytes()[:8]),
          "RESTOREFH did not make the saved OPEN stateid current again")

    rejected_reply = compound(client, root, first, root, words(LOOKUP) + opaque(b"data"), read,
                              status=BAD_STATEID)
    expect_op(rejected_reply, PUTROOTFH)
    expect_open(rejected_reply)
    expect_op(rejected_reply, PUTROOTFH)
    expect_op(rejected_reply, LOOKUP)
    check(read_words(rejected_reply, 2) == (READ, BAD_STATEID),
          "LOOKUP reused a current stateid from before a filehandle change")
    other.unlink()


def bitmap(*attributes):
    highest = max(attributes)
    masks = [0] * (highest // 32 + 1)
    for attribute in attributes:
        masks[attribute // 32] |= 1 << (attribute % 32)
    return words(len(masks), *masks)


def check_attribute_capabilities(client):
    root = words(PUTROOTFH)

    def get(*attributes):
        reply = compound(client, root, words(GETATTR) + bitmap(*attributes))
        expect_op(reply, PUTROOTFH)
        expect_op(reply, GETATTR)
        return reply

    reply = get(SUPPORTED_ATTRS)
    expected = bitmap(SUPPORTED_ATTRS)
    check(reply.read(len(expected)) == expected, "GETATTR omitted SUPPORTED_ATTRS")
    supported = BytesIO(read_opaque(reply))
    (count,) = read_words(supported, 1)
    masks = read_words(supported, count)
    capabilities = {i * 32 + bit for i, mask in enumerate(masks) for bit in range(32) if mask & (1 << bit)}
    check({ACLSUPPORT, CANSETTIME, CHOWN_RESTRICTED, TIME_ACCESS_SET, TIME_MODIFY_SET} <= capabilities,
          "incomplete supported attributes")
    session_attrs = {SUPPATTR_EXCLCREAT, FS_LAYOUT_TYPES, LAYOUT_BLKSIZE}
    check(capabilities & session_attrs == (session_attrs if client.minor >= 1 else set()),
          "session-only attributes were advertised for the wrong minor version")
    check((XATTR_SUPPORT in capabilities) == (client.minor >= 2),
          "xattr support was advertised for the wrong minor version")

    flags = bitmap(ACLSUPPORT, CANSETTIME, CHOWN_RESTRICTED)
    check(get(ACLSUPPORT, CANSETTIME, CHOWN_RESTRICTED).read() == flags + opaque(words(1, 1, 1)),
          "wrong ACL, timestamp, or ownership capability")
    delta = bitmap(TIME_DELTA)
    check(get(TIME_DELTA).read() == delta + opaque(words(0, 0, 100)),
          "GETATTR did not report Ganesha VFS timestamp granularity")
    for operation, nanos, status in ((VERIFY, 100, 0), (NVERIFY, 100, SAME),
                                     (VERIFY, 1, NOT_SAME), (NVERIFY, 1, 0)):
        args = words(operation) + delta + opaque(words(0, 0, nanos))
        reply = compound(client, root, args, status=status)
        expect_op(reply, PUTROOTFH)
        check(reply.read() == words(operation, status), "unexpected TIME_DELTA comparison result")
    layout = (FS_LAYOUT_TYPES, LAYOUT_BLKSIZE)
    expected = bitmap(*layout) + opaque(words(0, 0)) if client.minor else words(0, 0)
    check(get(*layout).read() == expected, "disabled layouts reported the wrong metadata")
    if client.minor >= 2:
        check(get(OPEN_ARGUMENTS).read() == bitmap(OPEN_ARGUMENTS) +
              opaque(words(1, 3, 1, 3, 1, 0xff00, 0, 0)),
              "disabled timestamp delegations were advertised")
    else:
        check(get(OPEN_ARGUMENTS).read() == words(0, 0), "early minor version returned OPEN_ARGUMENTS")
    if client.minor == 0:
        check(get(SUPPATTR_EXCLCREAT).read() == words(0, 0),
              "NFSv4.0 returned exclusive-create attributes")
    write_only = (TIME_ACCESS_SET, TIME_MODIFY_SET)
    if client.minor >= 1:
        write_only += (LAYOUT_HINT, RETENTION_SET, RETENTEVT_SET, MODE_SET_MASKED)
    for attribute in write_only:
        mask = bitmap(attribute)
        rejected(client, words(GETATTR) + mask, INVAL)
        directory = struct.pack("!Q8sII", 0, bytes(8), 4096, 4096)
        rejected(client, words(READDIR) + directory + mask, INVAL)
        for op in (VERIFY, NVERIFY):
            rejected(client, words(op) + mask + opaque(words(0)), INVAL)


def check_extended_attribute_bitmaps(client):
    root = words(PUTROOTFH)
    wide = words(5, 1 << TYPE, 0, 0, 1, 0)
    truncated = words(GETATTR, 5, 1 << TYPE)
    request = (client.request(0, client.sequence + 1, root, truncated)
               if client.minor else client.compound(root, truncated))
    with socket.create_connection(("127.0.0.1", 12049), timeout=5) as conn, conn.makefile("rb") as stream:
        xid = client.queue(conn, request)
        reply = read_record(stream)
    check(read_words(reply, 6) == (xid, 1, 0, 0, 0, 4) and reply.read() == b"",
          "truncated attribute bitmap did not return RPC GARBAGE_ARGS")

    reply = compound(client, root, words(GETATTR) + wide, words(GETFH))
    expect_op(reply, PUTROOTFH)
    expect_op(reply, GETATTR)
    check(read_words(reply, 2) == (1, 1 << TYPE) and read_opaque(reply) == words(NF4DIR),
          "wide attribute bitmap changed the supported GETATTR result")
    expect_op(reply, GETFH)
    check(read_opaque(reply) and reply.read() == b"", "wide bitmap corrupted the following operation")


def check_attribute_validation(client, export):
    root = words(PUTROOTFH)
    verify_dir = bitmap(TYPE) + opaque(words(NF4DIR))
    verify_file = bitmap(TYPE) + opaque(words(NF4REG))
    for op, comparison in ((VERIFY, verify_dir), (NVERIFY, verify_file)):
        reply = compound(client, root, words(op) + comparison)
        expect_op(reply, PUTROOTFH)
        expect_op(reply, op)
        check(reply.read() == b"", "attribute comparison had unexpected result fields")
    rejected(client, words(VERIFY) + verify_file, NOT_SAME)
    rejected(client, words(NVERIFY) + verify_dir, SAME)

    rejected(client, words(SETATTR) + bytes(16) + verify_dir, INVAL)
    rejected(client, words(SETATTR) + bytes(16) + bitmap(ARCHIVE) + opaque(words(1)), ATTRNOTSUPP)
    directory = export / "invalid-attributes"
    create = words(CREATE, NF4DIR) + opaque(directory.name.encode())
    rejected(client, create + verify_dir, INVAL)
    rejected(client, create + bitmap(ARCHIVE) + opaque(words(1)), ATTRNOTSUPP)
    wide_mode = words(5, 0, 1 << (33 - 32), 0, 0, 0)
    rejected(client, words(SETATTR) + bytes(16) + wide_mode + opaque(b""), BADXDR)
    rejected(client, create + bitmap(33) + opaque(words(0o700, 1)), BADXDR)
    check(not directory.exists(), "CREATE with rejected attributes left a directory")

    directory = export / "verified-directory"
    create = words(CREATE, NF4DIR) + opaque(directory.name.encode()) + words(0, 0)
    if client.minor:
        client.sequence += 1
        request = client.request(0, client.sequence, root, words(VERIFY) + verify_file, create)
        reply = client.send(request, 3, expected_status=NOT_SAME)
        client.expect_sequence(reply, 0, client.sequence)
    else:
        request = client.compound(root, words(VERIFY) + verify_file, create)
        reply = client.send(request, 2, expected_status=NOT_SAME)
    expect_op(reply, PUTROOTFH)
    check(read_words(reply, 2) == (VERIFY, NOT_SAME) and reply.read() == b"",
          "a guard failure did not terminate the compound")
    check(not directory.exists(), "failed VERIFY allowed CREATE")
    reply = compound(client, root, words(VERIFY) + verify_dir, create)
    expect_op(reply, PUTROOTFH)
    expect_op(reply, VERIFY)
    expect_op(reply, CREATE)
    check(directory.is_dir(), "successful VERIFY blocked CREATE")
    directory.rmdir()


def check_metadata_guards(client, export):
    with tempfile.TemporaryDirectory(dir=export) as temp:
        directory = Path(temp)
        file = directory / "guarded-file"
        file.write_bytes(b"baseline")
        prefix = (words(PUTROOTFH), words(LOOKUP) + opaque(directory.name.encode()),
                  words(LOOKUP) + opaque(b"guarded-file"))

        def call(*ops, status=0):
            if status:
                # The first guard failure stops the compound before the mutation.
                if client.minor:
                    client.sequence += 1
                    wire = client.request(0, client.sequence, *prefix, *ops)
                    reply = client.send(wire, len(prefix) + 2, expected_status=status)
                    client.expect_sequence(reply, 0, client.sequence)
                else:
                    reply = client.send(client.compound(*prefix, *ops), len(prefix) + 1,
                                        expected_status=status)
            else:
                reply = compound(client, *prefix, *ops)
            for arg in prefix:
                expect_op(reply, int.from_bytes(arg[:4], "big"))
            return reply

        def snapshot():
            reply = call(words(GETATTR) + bitmap(TYPE, 4, 33))
            expect_op(reply, GETATTR)
            return reply.read()

        def truncate(size):
            return words(SETATTR) + bytes(16) + bitmap(4) + opaque(struct.pack("!Q", size))

        def changed(guard, attributes, size):
            reply = call(words(guard) + attributes, truncate(size))
            expect_op(reply, guard)
            expect_op(reply, SETATTR)
            check(reply.read() == bitmap(4), "guarded SETATTR did not report changing SIZE")

        def blocked(guard, attributes, status):
            reply = call(words(guard) + attributes, truncate(1), status=status)
            check(reply.read() == words(guard, status), "a failed guard executed the trailing SETATTR")

        original = snapshot()
        changed(VERIFY, original, 4)
        check(file.read_bytes() == b"base", "matching VERIFY did not allow the truncate")
        blocked(VERIFY, original, NOT_SAME)
        check(file.read_bytes() == b"base", "stale VERIFY allowed a truncate")
        changed(NVERIFY, original, 2)
        check(file.read_bytes() == b"ba", "NVERIFY did not allow a truncate after the metadata changed")
        blocked(NVERIFY, snapshot(), SAME)
        check(file.read_bytes() == b"ba", "matching NVERIFY allowed a truncate")


def check_directory_pages(client, export):
    root = words(PUTROOTFH)

    def page(prefix, *, cookie=0, verifier=bytes(8), dircount=0, maxcount=4096,
             requested=words(0), status=0):
        args = struct.pack("!Q8sII", cookie, verifier, dircount, maxcount)
        reply = compound(client, *prefix, words(READDIR) + args + requested, status=status)
        for op in prefix:
            expect_op(reply, int.from_bytes(op[:4], "big"))
        if status:
            check(reply.read() == words(READDIR, status), "unexpected READDIR error")
            return
        expect_op(reply, READDIR)
        check(len(reply.getbuffer()) - reply.tell() <= maxcount, "READDIR exceeded maxcount")
        verifier = reply.read(8)
        entries = []
        while read_words(reply, 1) == (1,):
            (cookie,) = struct.unpack("!Q", reply.read(8))
            check(cookie > 2, "READDIR returned a reserved cookie")
            name = read_opaque(reply)
            (count,) = read_words(reply, 1)
            mask = read_words(reply, count)
            entries.append((cookie, name, mask, read_opaque(reply)))
        (eof,) = read_words(reply, 1)
        check(reply.read() == b"", "unexpected READDIR result fields")
        return verifier, entries, bool(eof)

    with tempfile.TemporaryDirectory(dir=export) as temp:
        directory = Path(temp)
        prefix = (root, words(LOOKUP) + opaque(directory.name.encode()))
        child = directory / "child"
        for warm in (True, False):
            child.mkdir()
            lookup = words(LOOKUP) + opaque(b"child")
            reply = compound(client, *prefix, lookup, words(GETFH))
            for opcode in (PUTROOTFH, LOOKUP, LOOKUP, GETFH):
                expect_op(reply, opcode)
            put = (words(22) + opaque(read_opaque(reply)),)
            if warm:
                page(put, status=IO)
                _, entries, eof = page(put)
                check(not entries and eof, "READDIR retry did not see the live empty directory")
            child.rmdir()
            child.mkdir()
            (child / "replacement").touch()
            limits = {"cookie": 1} if warm else {"maxcount": 8}
            page(put, status=STALE, **limits)
            reply = compound(client, *put, status=STALE)
            check(reply.read() == words(22, STALE), "READDIR left the removed directory cached")
            _, entries, eof = page((*prefix, lookup))
            check(eof and [entry[1] for entry in entries] == [b"replacement"],
                  "READDIR did not see the replacement through a fresh lookup")
            (child / "replacement").unlink()
            child.rmdir()

        for name in "abcd":
            (directory / name).touch()
        # A single-byte filename costs 8 cookie bytes and 8 padded XDR name bytes.
        page(prefix, dircount=15, status=TOOSMALL)
        page(prefix, maxcount=43, status=TOOSMALL)
        verifier, entries, eof = page(prefix, maxcount=44)
        check(len(entries) == 1 and not eof, "READDIR did not fit one complete result entry")
        verifier, entries, eof = page(prefix, dircount=32)
        check(len(entries) == 2 and not eof, "READDIR counted list markers against dircount")
        for reserved in (1, 2):
            page(prefix, cookie=reserved, verifier=verifier, status=BAD_COOKIE)
        wrong_verifier = bytes([verifier[0] ^ 1]) + verifier[1:]
        page(prefix, cookie=entries[-1][0], verifier=wrong_verifier, status=BAD_COOKIE)
        seen = {entry[1] for entry in entries}
        for _ in range(2):
            check(not eof, "READDIR reached EOF too early")
            verifier, entries, eof = page(prefix, cookie=entries[-1][0], verifier=verifier, dircount=16)
            check(len(entries) == 1 and entries[0][1] not in seen, "READDIR did not advance one entry")
            seen.add(entries[0][1])
        # The filesystem may require one more empty page to report EOF.
        if not eof:
            _, entries, eof = page(prefix, cookie=entries[-1][0], verifier=verifier, dircount=16)
            check(not entries, "READDIR returned unexpected extra entries")
        check(eof and seen == {b"a", b"b", b"c", b"d"}, "READDIR omitted directory entries")

        (directory / "subdir").mkdir()
        (directory / "symlink").symlink_to("a")
        expected_types = {**dict.fromkeys(seen, NF4REG), b"subdir": NF4DIR, b"symlink": NF4LNK}
        with os.scandir(directory) as listed:
            inodes = {os.fsencode(entry.name): entry.inode() for entry in listed}
        directory.chmod(0o400)
        try:
            _, entries, eof = page(prefix)
            check(eof and {entry[1] for entry in entries} == expected_types.keys(),
                  "names-only READDIR required directory search permission")
            check(all(not entry[2] and not entry[3] for entry in entries),
                  "names-only READDIR returned attributes")

            fileid, mounted_on_fileid = 20, 55
            requested = bitmap(TYPE, RDATTR_ERROR, fileid, mounted_on_fileid)
            _, entries, eof = page(prefix, requested=requested)
            types = {name: (words(len(attrs), *attrs), values) for _, name, attrs, values in entries}
            check(eof and types == {
                name: (requested, struct.pack("!IIQQ", kind, 0, inodes[name], inodes[name]))
                for name, kind in expected_types.items()
            }, "READDIR did not return the type and inode available from the directory entry")

            page(prefix, requested=bitmap(TYPE, 33), status=ACCESS_DENIED)  # MODE.
            _, entries, eof = page(prefix, requested=bitmap(TYPE, RDATTR_ERROR, 33))
            check(eof and len(entries) == len(expected_types)
                  and all(entry[2:] == ((1 << RDATTR_ERROR,), words(ACCESS_DENIED)) for entry in entries),
                  "READDIR did not report each inaccessible entry's attributes error")
        finally:
            directory.chmod(0o700)

    # The protocol runner mounts a second filesystem at nested. Its name is
    # visible, but this single-export fixture cannot serve its attributes.
    page((root,), requested=bitmap(TYPE), status=XDEV)
    _, entries, eof = page((root,), requested=bitmap(TYPE, RDATTR_ERROR))
    entries = {name: (mask, values) for _, name, mask, values in entries}
    check(eof and entries[b"nested"] == ((1 << RDATTR_ERROR,), words(XDEV)),
          "READDIR did not return the cross-filesystem entry error")
    check(entries[b"data"] == (((1 << TYPE) | (1 << RDATTR_ERROR),), words(NF4REG, 0)),
          "READDIR lost a healthy sibling's attributes")

    if client.minor:
        client = Client(client.minor, owner=b"large-readdir-page", reply_limits=(65536, 65536))
    with tempfile.TemporaryDirectory(dir=export) as temp:
        directory = Path(temp)
        prefix = (root, words(LOOKUP) + opaque(directory.name.encode()))
        names = {f"entry-{index:03}-".encode() + b"x" * 220 for index in range(160)}
        for name in names:
            (directory / name.decode()).touch()
        verifier, entries, eof = page(prefix, maxcount=65536)
        check(entries and not eof and len(entries) < len(names), "READDIR exceeded the server page limit")
        size = 16 + sum(24 + ((len(entry[1]) + 3) // 4) * 4 for entry in entries)
        check(size <= 32768, "READDIR exceeded the server's 32 KiB reply limit")
        _, tail, eof = page(prefix, cookie=entries[-1][0], verifier=verifier, maxcount=65536)
        returned = [entry[1] for entry in (*entries, *tail)]
        check(eof and len(returned) == len(names) and set(returned) == names,
              "READDIR server limit truncated or repeated entries")


def check_parent_and_security(client, export):
    with tempfile.TemporaryDirectory(dir=export) as temp:
        path = Path(temp)
        (path / "file").touch()
        (path / "link").symlink_to("file")
        root = (words(PUTROOTFH),)
        directory = (*root, words(LOOKUP) + opaque(path.name.encode()))
        file = (*directory, words(LOOKUP) + opaque(b"file"))
        link = (*directory, words(LOOKUP) + opaque(b"link"))
        lookupp = words(LOOKUPP)
        getfh = words(GETFH)
        named = words(SECINFO) + opaque(b"file")
        flavors = words(2, 1, 0)  # AUTH_SYS, AUTH_NONE

        def request(prefix, op, *, tail=(), status=0):
            reply = compound(client, *prefix, op, *tail, status=status)
            for arg in prefix:
                expect_op(reply, int.from_bytes(arg[:4], "big"))
            expected = (int.from_bytes(op[:4], "big"), 0 if tail else status)
            check(read_words(reply, 2) == expected, f"unexpected operation result, expected {expected}")
            return reply

        root_reply = request(root, getfh)
        parent_reply = request(directory, lookupp, tail=(getfh,))
        expect_op(parent_reply, GETFH)
        check(read_opaque(parent_reply) == read_opaque(root_reply), "LOOKUPP did not return the root")
        for prefix, status in ((root, NOENT), (file, NOTDIR), (link, SYMLINK)):
            check(request(prefix, lookupp, status=status).read() == b"", "unexpected LOOKUPP payload")

        path.chmod(0o600)
        try:
            check(request(directory, named, status=ACCESS_DENIED).read() == b"",
                  "SECINFO bypassed the directory's search permission")
        finally:
            path.chmod(0o700)

        if client.minor == 0:
            reply = request(directory, named, tail=(getfh,))
            check(reply.read(len(flavors)) == flavors, "wrong named security flavors")
            expect_op(reply, GETFH)
            check(read_opaque(reply) == read_opaque(request(directory, getfh)),
                  "NFSv4.0 SECINFO changed the current filehandle")
            return

        current, parent = words(SECINFO_NO_NAME, 0), words(SECINFO_NO_NAME, 1)
        for prefix, op in ((directory, named), (directory, parent), (file, current), (link, current)):
            reply = request(prefix, op, tail=(getfh,), status=NOFILEHANDLE)
            check(reply.read() == flavors + words(GETFH, NOFILEHANDLE),
                  "wrong security flavors or SECINFO retained the current filehandle")
        for prefix, status in ((root, NOENT), (file, NOTDIR), (link, SYMLINK)):
            check(request(prefix, parent, status=status).read() == b"", "unexpected SECINFO payload")


def check_directory_verifier(client, export, policy):
    with tempfile.TemporaryDirectory(dir=export) as temp:
        directory = Path(temp)
        prefix = words(PUTROOTFH), words(LOOKUP) + opaque(directory.name.encode())
        for name in ("a", "b", "c"):
            (directory / name).touch()

        def page(cookie=0, verifier=bytes(8), status=0):
            args = struct.pack("!Q8sII", cookie, verifier, 16, 4096)
            reply = compound(client, *prefix, words(READDIR) + args + words(0), status=status)
            expect_op(reply, PUTROOTFH)
            expect_op(reply, LOOKUP)
            check(read_words(reply, 2) == (READDIR, status), "unexpected READDIR status")
            if status:
                check(reply.read() == b"", "unexpected READDIR error payload")
            return reply

        first = page()
        verifier = first.read(8)
        check((verifier == bytes(8)) == (policy == "none"), "wrong READDIR verifier policy")
        check(read_words(first, 1) == (1,), "missing first directory entry")
        (cookie,) = struct.unpack("!Q", first.read(8))
        check(page(cookie, verifier).read(8) == verifier, "read-only paging changed the verifier")

        wrong = bytes([verifier[0] ^ 1]) + verifier[1:]
        page(cookie, wrong, status=0 if policy == "none" else BAD_COOKIE)
        page(1, verifier, status=BAD_COOKIE)
        (directory / "new").touch()
        page(cookie, verifier, status=BAD_COOKIE if policy == "change" else 0)
        current = page().read(8)
        check((current != verifier) == (policy == "change"), "directory change was not reflected as configured")


def check_uncached_rejected_operations(minor):
    client = Client(minor, owner=b"uncached-rejection", complete=False, reply_limits=(65536, 0))
    cases = (
        (words(OP_ILLEGAL), OP_ILLEGAL, OP_ILLEGAL),
        (words(WANT_DELEGATION, 0x100, 4), WANT_DELEGATION, NOTSUPP),
        (words(20) + bytes(16) + words(0), 20, NOTSUPP),  # OPEN_CONFIRM
        (words(PUTROOTFH), PUTROOTFH, 0),
    )
    for sequence, (operation, opcode, status) in enumerate(cases, 1):
        seq = words(SEQUENCE) + client.session + words(sequence, 0, 0, 0)
        request = client.compound(seq, operation)
        first = client.send(request, 2, expected_status=status)
        client.expect_sequence(first, 0, sequence)
        check(first.read() == words(opcode, status), "unexpected original operation result")
        replay_status = status or RETRY_UNCACHED_REP
        retry = client.send(request, 2, expected_status=replay_status)
        client.expect_sequence(retry, 0, sequence)
        check(retry.read() == words(opcode, replay_status), "unexpected uncached retry result")


def check_state_operation_filehandles(client, export):
    root = (words(PUTROOTFH),)
    regular = (*root, words(LOOKUP) + opaque(b"data"))
    with tempfile.TemporaryDirectory(prefix="state-filehandle-", dir=export) as directory:
        path = Path(directory)
        (path / "link").symlink_to("data")
        link = (*root, words(LOOKUP) + opaque(os.fsencode(path.name)), words(LOOKUP) + opaque(b"link"))
        invalid = bytes(16)
        if client.minor:
            os.mkfifo(path / "pipe")
            fifo = (*link[:-1], words(LOOKUP) + opaque(b"pipe"))
            byte_range = struct.pack("!QQ", 0, 1)
            for request in (words(LOCK, WRITE_LOCK, 0) + byte_range + words(0) + invalid + words(1),
                            words(LOCKT, WRITE_LOCK) + byte_range + bytes(8) + opaque(b"probe"),
                            words(LOCKU, WRITE_LOCK, 1) + invalid + byte_range):
                for prefix, status in ((link, SYMLINK), (fifo, WRONG_TYPE)):
                    reply = compound(client, *prefix, request, status=status)
                    for op in prefix:
                        expect_op(reply, int.from_bytes(op[:4], "big"))
                    check(reply.read() == request[:4] + words(status), "wrong lock file type error")
        requests = [
            (words(DELEGRETURN) + invalid, INVAL),
            (words(DELEGRETURN, 1) + bytes(12), INVAL),
            (words(CLOSE, 0) + invalid, ISDIR),
            (words(OPEN_DOWNGRADE) + invalid + words(0, 1, 0), INVAL),
        ]
        if client.minor == 0:
            requests.append((words(OPEN_CONFIRM) + invalid + words(0), ISDIR))
        for request, directory_status in requests:
            opcode = int.from_bytes(request[:4], "big")
            cases = (((), NOFILEHANDLE), (root, directory_status), (link, INVAL), (regular, BAD_STATEID))
            for prefix, status in cases:
                reply = compound(client, *prefix, request, status=status)
                for op in prefix:
                    expect_op(reply, int.from_bytes(op[:4], "big"))
                check(reply.read() == words(opcode, status), f"wrong filehandle or state error for {opcode}")


def optional_operations(client):
    rejected(client, words(OPENATTR, 0), NOTSUPP)
    if client.minor == 0:
        rejected(client, words(ACCESS, 0x40), INVAL)
        rejected(client, words(DELEGPURGE, 0, 0), NOTSUPP)
    else:
        rejected(client, words(BACKCHANNEL_CTL, 0, 0), INVAL)
        rejected(client, words(GET_DIR_DELEGATION, *([0] * 10)), NOTSUPP)
        rejected(client, words(WANT_DELEGATION, 0x100, 4), NOTSUPP)
        rejected(client, words(SET_SSV) + opaque(b"secret") + opaque(b"digest"), INVAL)

    write_same = (words(WRITE_SAME) + bytes(16) + words(0)
                  + struct.pack("!QQQQIQ", 0, 16, 1, 0, 0, 0) + opaque(b"pattern"))
    clone = words(CLONE) + bytes(32) + struct.pack("!QQQ", 0, 0, 16)
    copy_notify = words(COPY_NOTIFY) + bytes(16)
    for operation in (write_same, clone,
                      copy_notify + words(1) + opaque(b"hostname"),
                      copy_notify + words(2) + opaque(b"nfs://localhost"),
                      copy_notify + words(3) + opaque(b"tcp") + opaque(b"127.0.0.1.8.1")):
        if client.minor < 2:
            rejected(client, operation, OP_ILLEGAL, result_op=OP_ILLEGAL)
        else:
            rejected(client, operation, NOTSUPP)

    if client.minor >= 2:
        # A supported decode must consume all of the first operation's arguments.
        # The failed operation terminates COMPOUND before the trailing GETATTR.
        client.sequence += 1
        request = client.request(0, client.sequence, words(PUTROOTFH), write_same,
                                 words(GETATTR, 1, 1))
        reply = client.send(request, 3, expected_status=NOTSUPP)
        client.expect_sequence(reply, 0, client.sequence)
        expect_op(reply, PUTROOTFH)
        check(reply.read() == words(WRITE_SAME, NOTSUPP), "WRITE_SAME ran the trailing operation")


def check_filesystem_id(client, configured, saved_handle):
    major, minor = map(int, configured.split("."))
    expected = struct.pack("!QQ", major, minor)
    fsid = bitmap(8)
    root = (words(PUTROOTFH),)
    child = (*root, words(LOOKUP) + opaque(b"data"))
    mounted = (*root, words(LOOKUP) + opaque(b"mounted"))

    def run(prefix, op, status=0):
        reply = compound(client, *prefix, op, status=status)
        for arg in prefix:
            expect_op(reply, int.from_bytes(arg[:4], "big"))
        check(read_words(reply, 2) == (int.from_bytes(op[:4], "big"), status),
              "unexpected filesystem ID operation status")
        return reply

    def filesystem(prefix):
        reply = run(prefix, get)
        check(reply.read(len(fsid)) == fsid, "GETATTR omitted the filesystem ID")
        value = read_opaque(reply)
        check(len(value) == 16 and not reply.read(), "invalid filesystem ID")
        return value

    get = words(GETATTR) + fsid
    check(run(root, get, IO).read() == b"", "faulted GETATTR returned a filesystem ID")
    check(filesystem(root) == expected, "export root did not report the configured filesystem ID")
    check(filesystem(child) == expected, "file did not report the configured filesystem ID")
    saved = BytesIO(saved_handle.read_bytes())
    read_opaque(saved)  # Nested mount.
    read_opaque(saved)  # File inside the nested mount.
    for name in ("root", "data"):
        handle = read_opaque(saved)
        check(filesystem((words(PUTFH) + opaque(handle),)) == expected,
              f"an existing filehandle failed to find {name} with the new filesystem ID")
    nested = filesystem(mounted)
    check(nested != expected, "the override changed the nested filesystem ID")

    for opcode, value, status in ((VERIFY, expected, 0), (VERIFY, nested, NOT_SAME),
                                  (NVERIFY, expected, SAME), (NVERIFY, nested, 0)):
        check(run(child, words(opcode) + fsid + opaque(value), status).read() == b"",
              "VERIFY or NVERIFY returned a payload")

    entry_attrs = bitmap(8, RDATTR_ERROR)
    readdir = words(READDIR) + struct.pack("!Q8sII", 0, bytes(8), 4096, 4096) + entry_attrs
    check(run(root, readdir, IO).read() == b"", "faulted READDIR returned filesystem IDs")
    reply = run(root, readdir)
    check(len(reply.read(8)) == 8, "READDIR omitted its cookie verifier")
    ids = {}
    while read_words(reply, 1) == (1,):
        reply.read(8)
        name = read_opaque(reply)
        returned = reply.read(len(entry_attrs))
        value = read_opaque(reply)
        if name == b"virtual":
            check(returned == bitmap(RDATTR_ERROR) and value == words(XDEV),
                  "READDIR resolved an unsupported mount")
        else:
            check(returned == entry_attrs and len(value) == 20 and value[-4:] == words(0),
                  "READDIR entry omitted the filesystem ID")
            ids[name] = value[:16]
    check(reply.read() == words(1), "READDIR returned an incomplete listing")
    check(ids[b"data"] == expected and ids[b"mounted"] == nested,
          "READDIR and GETATTR reported different filesystem IDs")


def check_cross_mounts(client, export, saved_handle, phase):
    putfh, fsid, space_total = 22, 8, 44
    root = (words(PUTROOTFH),)
    mounted = (*root, words(LOOKUP) + opaque(b"mounted"))
    child = (*mounted, words(LOOKUP) + opaque(b"file"))

    def call(prefix, op, status=0):
        reply = compound(client, *prefix, op, status=status)
        for arg in prefix:
            expect_op(reply, int.from_bytes(arg[:4], "big"))
        code = int.from_bytes(op[:4], "big")
        check(read_words(reply, 2) == (code, status), f"unexpected result for operation {code}")
        return reply

    def getfh(prefix):
        return read_opaque(call(prefix, words(GETFH)))

    fileid, mounted_on_fileid = 20, 55
    identity_attrs = bitmap(fileid, mounted_on_fileid)
    get_identity = words(GETATTR) + identity_attrs

    def identifiers(prefix):
        reply = call(prefix, get_identity)
        check(reply.read(len(identity_attrs)) == identity_attrs, "wrong mount identity bitmap")
        values = read_opaque(reply)
        check(len(values) == 16 and not reply.read(), "wrong mount identity payload")
        return values

    with os.scandir(export) as entries:
        base_inode = next(entry.inode() for entry in entries if entry.name == "mounted")
    mount_identity = struct.pack("!QQ", (export / "mounted").stat().st_ino, base_inode)

    if phase == "recover":
        saved = BytesIO(saved_handle.read_bytes())
        mount_handle, child_handle = read_opaque(saved), read_opaque(saved)
        mount = (words(putfh) + opaque(mount_handle),)
        check(identifiers(mount) == mount_identity, "cold mount handle lost its mount-point inode")
        check(getfh((*mount, words(LOOKUPP))) == getfh(root),
              "cold mount handle could not traverse back to the parent filesystem")
        read = words(READ) + bytes(16) + words(0, 0, 128)
        reply = call((words(putfh) + opaque(child_handle),), read)
        check(read_words(reply, 1) == (1,) and read_opaque(reply) == b"nested filesystem\n",
              "cold filehandle failed to resolve the file inside the nested mount")
        return

    check(call(mounted, get_identity, IO).read() == b"", "faulted GETATTR returned attributes")
    check(identifiers(mounted) == mount_identity, "GETATTR lost the underlying mount-point inode")
    child_inode = (export / "mounted/file").stat().st_ino
    check(identifiers(child) == struct.pack("!QQ", child_inode, child_inode),
          "ordinary child returned a different mounted_on_fileid")
    verify = words(VERIFY) + identity_attrs + opaque(mount_identity)
    check(call(mounted, verify).read() == b"", "VERIFY did not compare both inode values")

    attrs = bitmap(fsid, space_total)
    getattrs = words(GETATTR) + attrs

    def filesystem(prefix):
        reply = call(prefix, getattrs)
        check(read_words(reply, 3) == (2, 1 << fsid, 1 << (space_total - 32)),
              "filesystem attribute bitmap is wrong")
        return read_opaque(reply)

    fs_root, fs_mounted = filesystem(root), filesystem(mounted)
    check(fs_root[:16] != fs_mounted[:16], "nested filesystem shares the export root's FSID")
    stats = os.statvfs(export / "mounted")
    check(fs_mounted[-8:] == struct.pack("!Q", stats.f_blocks * stats.f_frsize),
          "GETATTR reported the wrong filesystem size")
    data = (*root, words(LOOKUP) + opaque(b"data"))
    saved_handle.write_bytes(b"".join(opaque(getfh(prefix)) for prefix in (mounted, child, root, data)))

    prefix = (*mounted, words(LOOKUPP))
    check(getfh(prefix) == getfh(root), "LOOKUPP did not cross back into the parent filesystem")
    check(call(root, words(LOOKUP) + opaque(b"virtual"), XDEV).read() == b"",
          "LOOKUP crossed into tmpfs")

    readdir = (words(READDIR) + bytes(16) + words(4096, 4096)
               + bitmap(fsid, RDATTR_ERROR, fileid, space_total, mounted_on_fileid))
    check(call(root, readdir, IO).read() == b"", "faulted READDIR returned entries")
    reply = call(root, readdir)
    reply.read(8)
    entries = {}
    while read_words(reply, 1) == (1,):
        reply.read(8)
        name = read_opaque(reply)
        mask = read_words(reply, read_words(reply, 1)[0])
        entries[name] = mask, read_opaque(reply)
    check(read_words(reply, 1) == (1,), "missing end of nested mount listing")
    check(entries[b"mounted"] == ((1 << fsid | 1 << RDATTR_ERROR | 1 << fileid,
                                  1 << (space_total - 32) | 1 << (mounted_on_fileid - 32)),
                                 fs_mounted[:16] + words(0) + mount_identity[:8] + fs_mounted[16:]
                                 + mount_identity[8:]),
          "READDIR reported the wrong filesystem attributes for the mount")
    check(entries[b"virtual"] == ((1 << RDATTR_ERROR,), words(XDEV)), "READDIR crossed into tmpfs")

    junction = opaque(b"mounted")
    remove_mount = words(REMOVE) + junction
    same_parent = (*root, words(SAVEFH))
    rename_mount = words(RENAME) + junction + opaque(b"moved-junction")
    replace_mount = words(RENAME) + opaque(b"data") + junction
    for prefix, operation, error in ((root, remove_mount, NOTEMPTY),
                                     (same_parent, rename_mount, NOTEMPTY),
                                     (same_parent, replace_mount, XDEV)):
        if operation != replace_mount:
            check(call(prefix, operation, IO).read() == b"", "injected mount mutation returned data")
        check(call(prefix, operation, error).read() == b"", "rejected mount mutation returned data")
    check(not (export / "moved-junction").exists() and (export / "data").is_file()
          and (export / "mounted/file").read_bytes() == b"nested filesystem\n",
          "rejected junction mutation changed the namespace")

    rename = words(RENAME) + opaque(b"file") + opaque(b"should-not-move")
    check(call((*mounted, words(SAVEFH), *root), rename, XDEV).read() == b"",
          "RENAME crossed devices")
    link = words(LINK) + opaque(b"should-not-link")
    check(call((*child, words(SAVEFH), *root), link, XDEV).read() == b"", "LINK crossed devices")
    forward = (*root, words(SAVEFH), *mounted)
    check(call(forward, rename_mount, XDEV).read() == b"",
          "cross-filesystem RENAME checked the mount point before the filesystem boundary")
    missing = words(RENAME) + opaque(b"missing") + opaque(b"should-not-move")
    check(call(forward, missing, XDEV).read() == b"", "cross-filesystem RENAME resolved a missing source")
    invalid_link = words(LINK) + opaque(b"invalid/name")
    check(call((*child, words(SAVEFH), *root), invalid_link, XDEV).read() == b"",
          "cross-filesystem LINK validated the name before the filesystem boundary")
    check(not (export / "mounted/moved-junction").exists()
          and (export / "mounted/file").read_bytes() == b"nested filesystem\n",
          "cross-filesystem mutations changed the nested filesystem")


def print_server_identity(minor, host, port):
    client = ExchangeClient(minor)
    exchange = words(EXCHANGE_ID) + bytes(8) + opaque(b"server-identity") + words(0, 0, 0)
    with socket.create_connection((host, port), timeout=5) as conn, conn.makefile("rb") as stream:
        xid = client.queue(conn, client.compound(exchange))
        reply = client.receive(stream, xid, 1)
    expect_op(reply, EXCHANGE_ID)
    reply.read(8)
    _, _, state_protect, minor_hi, minor_lo = read_words(reply, 5)
    check(state_protect == 0, "EXCHANGE_ID selected unexpected state protection")
    owner, scope = read_opaque(reply), read_opaque(reply)
    check(owner and scope, "EXCHANGE_ID did not identify the server")
    print(owner.hex(), scope.hex(), minor_hi, minor_lo)


def check_referral_advertisement(client, *, enabled):
    supports_referrals, update_confirmed, supports_migration = 1, 1 << 30, 1 << 1
    cases = ((b"referral-capability", 0), (b"vnfs-replay", update_confirmed))
    for owner, flags in cases:
        exchange = words(EXCHANGE_ID) + bytes(8) + opaque(owner) + words(flags, 0, 0)
        reply = client.send(client.compound(exchange), 1)
        expect_op(reply, EXCHANGE_ID)
        reply.read(8)
        _, response_flags = read_words(reply, 2)
        check(bool(response_flags & supports_referrals) == enabled,
              "EXCHANGE_ID returned the wrong referral capability")
        check(response_flags & supports_migration == 0, "EXCHANGE_ID advertised transparent migration")


def check_referrals(client, export):
    fsid, locations, moved = 8, 24, 10019
    with tempfile.TemporaryDirectory(dir=export) as temp:
        path = Path(temp)
        for name in ("ordinary", "marker", "referral"):
            (path / name).mkdir()
        (path / "ordinary").chmod(0o1700)
        for name in ("marker", "referral"):
            (path / name).chmod(0o1600)
        os.setxattr(path / "ordinary", "user.fs_location", b"nfs.example:/ignored")
        os.setxattr(path / "referral", "user.fs_location", b"nfs.example:/remote/sub")

        prefix = (words(PUTROOTFH), words(LOOKUP) + opaque(path.name.encode()))

        def call(operation, *, target=None, status=0):
            args = prefix if target is None else (*prefix, words(LOOKUP) + opaque(target))
            reply = compound(client, *args, operation, status=status)
            for op in args:
                expect_op(reply, int.from_bytes(op[:4], "big"))
            check(read_words(reply, 2) == (int.from_bytes(operation[:4], "big"), status),
                  "unexpected referral response")
            return reply

        location = (words(2) + opaque(path.name.encode()) + opaque(b"referral")
                    + words(1, 1) + opaque(b"nfs.example")
                    + words(2) + opaque(b"remote") + opaque(b"sub"))
        payload = words(moved) + location
        for name in (b"referral", b"marker"):
            check(call(words(GETFH), target=name, status=moved).read() == b"", "GETFH returned a referral handle")
            check(call(words(GETATTR) + bitmap(TYPE), target=name, status=moved).read() == b"",
                  "GETATTR returned local attributes for a referral")
        check(read_opaque(call(words(GETFH), target=b"ordinary")), "sticky executable directory lost its handle")
        harmless = call(words(GETATTR) + bitmap(locations), target=b"ordinary")
        check(harmless.read() == words(0, 0), "ordinary directory returned a referral")
        reply = call(words(GETATTR) + bitmap(TYPE, RDATTR_ERROR, locations), target=b"referral")
        check(reply.read() == bitmap(RDATTR_ERROR, locations) + opaque(payload), "wrong referral attributes")
        empty = call(words(GETATTR) + bitmap(locations), target=b"marker")
        check(empty.read() == words(0, 0), "marker without a target returned a location")
        os.setxattr(path / "marker", "user.fs_location", b"nfs.example:relative/path")
        invalid = call(words(GETATTR) + bitmap(RDATTR_ERROR, locations), target=b"marker")
        check(invalid.read() == bitmap(RDATTR_ERROR) + opaque(words(moved)),
              "invalid destination hid MOVED or returned a location")
        fsid_op = words(GETATTR) + bitmap(fsid, RDATTR_ERROR)
        ordinary = call(fsid_op, target=b"ordinary")
        referral = call(fsid_op, target=b"referral")
        check(read_words(ordinary, 2) == read_words(referral, 2), "different file system ID bitmaps")
        ordinary_id = read_opaque(ordinary)[:16]
        referral_id = read_opaque(referral)[:16]
        check(ordinary_id != referral_id, "referral uses the local filesystem ID")

        for attribute, expected, changed in (
            (locations, location, location.replace(b"sub", b"alt")),
            (locations, location, location.replace(b"nfs.example", b"alt.example")),
            (fsid, referral_id, ordinary_id),
        ):
            for code, supplied, status in (
                (VERIFY, expected, 0), (VERIFY, changed, NOT_SAME),
                (NVERIFY, expected, SAME), (NVERIFY, changed, 0),
            ):
                args = words(code) + bitmap(attribute) + opaque(supplied)
                check(call(args, target=b"referral", status=status).read() == b"",
                      "unexpected referral comparison payload")

        args = words(VERIFY) + bitmap(TYPE, fsid, locations) + opaque(words(NF4DIR) + referral_id + location)
        check(call(args, target=b"referral").read() == b"", "combined referral comparison returned a payload")
        args = words(VERIFY) + bitmap(locations) + opaque(location)
        for name in (b"marker", b"ordinary"):
            call(args, target=name, status=ATTRNOTSUPP)

        readdir = words(READDIR) + bytes(16) + words(4096, 4096)
        check(call(readdir + words(0), status=moved).read() == b"", "names-only READDIR hid a referral")
        reply = call(readdir + bitmap(RDATTR_ERROR, locations))
        reply.read(8)
        entries = {}
        while read_words(reply, 1) == (1,):
            reply.read(8)
            name = read_opaque(reply)
            mask = read_words(reply, read_words(reply, 1)[0])
            entries[name] = (mask, read_opaque(reply))
        check(read_words(reply, 1) == (1,) and reply.read() == b"", "incomplete referral listing")
        check(entries == {
            b"ordinary": ((1 << RDATTR_ERROR,), words(0)),
            b"marker": ((1 << RDATTR_ERROR,), words(moved)),
            b"referral": ((1 << RDATTR_ERROR | 1 << locations,), payload),
        }, "READDIR returned the wrong referral attributes")


def check_compound_operation_limit(client, export):
    too_many_ops = 10070
    with tempfile.TemporaryDirectory(dir=export) as directory:
        path = Path(directory)
        before, after = path / "before", path / "after"
        before.touch()
        parent = (words(PUTROOTFH), words(LOOKUP) + opaque(path.name.encode()))
        rename = words(RENAME) + opaque(b"before") + opaque(b"after")
        ops = (*parent, *([words(SAVEFH)] * 4), rename, words(GETFH))
        client.sequence += 1
        seq = client.sequence
        request = client.request(0, seq, *ops)

        reply = client.send(request, 9, expected_status=too_many_ops)
        client.expect_sequence(reply, 0, seq)
        expect_op(reply, PUTROOTFH)
        expect_op(reply, LOOKUP)
        for _ in range(4):
            expect_op(reply, SAVEFH)
        expect_op(reply, RENAME)
        check(len(reply.read(40)) == 40, "missing RENAME change info")
        check(reply.read() == words(GETFH, too_many_ops), "excess operation did not fail")
        check(after.is_file() and not before.exists(), "RENAME within the operation limit did not execute")

        after.rename(before)
        replay = client.send(request, 9, expected_status=too_many_ops)
        check(replay.getvalue()[4:] == reply.getvalue()[4:] and before.is_file() and not after.exists(),
              "retry did not replay the compound without repeating RENAME")

        client.sequence += 1
        seq = client.sequence
        ops = (*parent, *([words(SAVEFH)] * 5), rename)
        reply = client.send(client.request(0, seq, *ops), 9, expected_status=too_many_ops)
        client.expect_sequence(reply, 0, seq)
        expect_op(reply, PUTROOTFH)
        expect_op(reply, LOOKUP)
        for _ in range(5):
            expect_op(reply, SAVEFH)
        check(reply.read() == words(RENAME, too_many_ops) and before.is_file() and not after.exists(),
              "RENAME beyond the operation limit executed")


def check_read_boundaries(client, export, *, unlimited):
    signed_limit = (1 << 63) - 1
    with tempfile.NamedTemporaryFile(prefix="read-boundary-", dir=export) as source:
        source.write(b"original")
        source.flush()
        prefix = words(PUTROOTFH), words(LOOKUP) + opaque(Path(source.name).name.encode())

        def read(op, offset, count, *, eof=0, status=0):
            args = bytes(16) + struct.pack("!QI", offset, count)
            tail = () if status else (words(PUTROOTFH),)
            reply = compound(client, *prefix, words(op) + args, *tail, status=status)
            for code in (PUTROOTFH, LOOKUP):
                expect_op(reply, code)
            check(read_words(reply, 2) == (op, status), "wrong read-boundary status")
            if op == READ:
                body = words(eof, 0)
            elif eof or offset >= 8:
                body = words(1, 0)
            else:
                body = words(0, 1, 0) + struct.pack("!QI", offset, 0)
            expected = b"" if status else body + words(PUTROOTFH, 0)
            check(reply.read() == expected, "wrong empty read reply or compound framing")

        for op in ((READ, READ_PLUS) if client.minor == 2 else (READ,)):
            read(op, signed_limit + 1, 4, status=IO)
            for offset in (0, 3, 8, 9):
                read(op, offset, 0)
            read(op, 8, 1, eof=1)
            read(op, 9, 1, eof=1)
            if op == READ:
                # A short read and a following unaligned read share the reply buffer.
                first = words(READ) + bytes(16) + struct.pack("!QI", 5, 64)
                second = words(READ) + bytes(16) + struct.pack("!QI", 0, 1)
                reply = compound(client, *prefix, first, second, words(PUTROOTFH))
                for code in (PUTROOTFH, LOOKUP, READ):
                    expect_op(reply, code)
                expected = words(1) + opaque(b"nal") + words(READ, 0, 0) + opaque(b"o")
                check(reply.read() == expected + words(PUTROOTFH, 0), "wrong short READ padding or framing")
            if unlimited:
                read(op, signed_limit - 1, 4, status=INVAL)
                read(op, signed_limit + 1, 4, status=INVAL)
                read(op, (1 << 64) - 1, 0)
            else:
                read(op, signed_limit - 1, 4, eof=1)
                read(op, signed_limit, 4)
                read(op, signed_limit + 1, 4, eof=1)
                read(op, signed_limit + 1, 0, eof=1)


def check_offset_limits(client, export):
    read_plus, allocate, deallocate, copy = 68, 59, 62, 60
    fbig = 27
    anon = bytes(16)
    max_read, max_write = 1024, 1536
    with tempfile.TemporaryDirectory(prefix="offset-limits-", dir=export) as directory:
        path = Path(directory)
        source, destination = path / "source", path / "destination"
        data = (bytes(range(251)) * 17)[:4096]
        untouched = b"x" * len(data)
        source.write_bytes(data)
        destination.write_bytes(untouched)
        prefix = words(PUTROOTFH), words(LOOKUP) + opaque(path.name.encode())

        def handle(name):
            reply = compound(client, *prefix, words(LOOKUP) + opaque(name), words(GETFH))
            for opcode in (PUTROOTFH, LOOKUP, LOOKUP, GETFH):
                expect_op(reply, opcode)
            return words(22) + opaque(read_opaque(reply))

        source_fh, target_fh = handle(b"source"), handle(b"destination")

        def run(prefix, opcode, args, status=0):
            reply = compound(client, *prefix, words(opcode) + args, status=status)
            for op in prefix:
                expect_op(reply, int.from_bytes(op[:4], "big"))
            check(read_words(reply, 2) == (opcode, status), f"wrong status from {opcode}")
            return reply.read()

        crossing_read = anon + struct.pack("!QI", max_read - 4, 12)
        check(run((source_fh,), READ, crossing_read, IO) == b"", "faulted READ included data")
        for op in ((READ, read_plus) if client.minor == 2 else (READ,)):
            for offset, count, eof, expected in (
                (max_read - 4, 12, 0, data[max_read - 4:max_read]),
                (max_read, 12, 0, b""),
                (max_read + 1, 12, 1, b""),
                (max_read, 0, 0, b""),
                (max_read + 1, 0, 1, b""),
                ((1 << 64) - 1, 2, 1, b""),
            ):
                body = words(eof)
                if op == read_plus and eof:
                    body += words(0)
                else:
                    if op == read_plus:
                        body += words(1, 0) + struct.pack("!Q", offset)
                    body += opaque(expected)
                request = anon + struct.pack("!QI", offset, count)
                check(run((source_fh,), op, request) == body, f"wrong read limit result at {offset}")

        def write(offset, payload, status=0):
            result = run((target_fh,), WRITE, anon + struct.pack("!QI", offset, 2) + opaque(payload), status)
            if status:
                check(result == b"", "failed WRITE returned progress")
            else:
                check(len(result) == 16 and result[:8] == words(len(payload), 2),
                      "wrong WRITE count or stability")

        write(max_write - 2, b"AB", IO)
        write(max_write - 2, b"ABC", fbig)
        write(max_write + 1, b"", fbig)
        write((1 << 64) - 1, b"AB", INVAL)
        write(max_write, b"")
        check(destination.read_bytes() == untouched, "failed or empty WRITE changed the destination")
        write(max_write - 2, b"AB")
        current = untouched[:max_write - 2] + b"AB" + untouched[max_write:]

        if client.minor == 2:
            for op in (allocate, deallocate):
                for offset, count, status in (
                    (max_write - 2, 3, fbig),
                    (max_write + 1, 0, fbig),
                    ((1 << 64) - 1, 2, INVAL),
                    (max_write, 0, 0),
                ):
                    check(run((target_fh,), op, anon + struct.pack("!QQ", offset, count), status) == b"",
                          "allocation limit returned a payload")
            copy_prefix = source_fh, words(SAVEFH), target_fh

            def transfer(start, offset, count, sync, status=0, copied=0):
                args = anon * 2 + struct.pack("!QQQIII", start, offset, count, 1, sync, 0)
                reply = run(copy_prefix, copy, args, status)
                if status:
                    check(reply == b"", "rejected COPY returned data")
                else:
                    check(len(reply) == 32 and reply[:16] == struct.pack("!IQI", 0, copied, 2)
                          and reply[24:] == words(1, 1), "wrong limited COPY result")

            transfer(0, max_write - 2, 3, 1, fbig)
            transfer(0, max_write - 2, 3, 0, fbig)
            transfer(0, (1 << 64) - 1, 2, 1, INVAL)
            transfer(len(data), max_write + 1, 0, 0)
            check(destination.read_bytes() == current, "rejected COPY or allocation changed the destination")
            transfer(max_read + 1, max_write - 2, 2, 1, copied=2)
            current = current[:max_write - 2] + data[max_read + 1:max_read + 3] + current[max_write:]
        check(destination.read_bytes() == current, "operation within the limit wrote the wrong bytes")

        resize = anon + bitmap(4) + opaque(struct.pack("!Q", len(data) + 1))
        check(run((target_fh,), SETATTR, resize) == bitmap(4), "write limit affected SETATTR size")
        check(destination.stat().st_size == len(data) + 1, "SETATTR did not resize the file")


def raw_compound_reply(client, request):
    with socket.create_connection(("127.0.0.1", 12049), timeout=5) as conn, conn.makefile("rb") as stream:
        xid = client.queue(conn, request)
        reply = read_record(stream)
    check(read_words(reply, 6) == (xid, 1, 0, 0, 0, 0), "unexpected RPC response")
    status, = read_words(reply, 1)
    echoed = read_opaque(reply)
    count, = read_words(reply, 1)
    return status, echoed, count, reply


def check_minor_versions(enabled, *, inject_fault=False):
    mismatch = 10021
    root = words(PUTROOTFH)
    tag = b"minor-version-probe"

    for minor in (0, 1, 2, 3, 0xffffffff):
        client = ExchangeClient(minor)
        for ops in ((), (root,)) if minor not in enabled else ((),):
            request = opaque(tag) + words(minor, len(ops)) + b"".join(ops)
            status, echoed, count, reply = raw_compound_reply(client, request)
            expected = (0, tag) if minor in enabled else (mismatch, b"")
            check((status, echoed) == expected and count == 0 and reply.read() == b"",
                  f"wrong version probe result for minor version {minor}")

    def put_root(client, sequence, expected):
        if client.minor == 0:
            expected_tag = tag + str(sequence).encode()
            request = opaque(expected_tag) + words(0, 1) + root
        else:
            request = client.request(0, sequence, root)
            expected_tag = TAG
        status, echoed, count, reply = raw_compound_reply(client, request)
        check((status, echoed) == (expected, expected_tag), "wrong result for enabled minor version")
        check(count == (1 if client.minor == 0 else 2), "wrong operation count for enabled minor version")
        if client.minor:
            client.expect_sequence(reply, 0, sequence)
        check(reply.read() == words(PUTROOTFH, expected), "wrong PUTROOTFH result")

    first = True
    for minor in sorted(enabled):
        client = (LegacyClient() if minor == 0
                  else Client(minor, owner=f"minor-version-{minor}".encode(), complete=False))
        if minor:
            for disabled in {0, 1, 2} - enabled:
                request = client.request(0, 1, root)
                version_offset = len(opaque(TAG))
                request = request[:version_offset] + words(disabled) + request[version_offset + 4:]
                status, echoed, count, reply = raw_compound_reply(client, request)
                check((status, echoed, count) == (mismatch, b"", 0) and reply.read() == b"",
                      "disabled minor version accepted a session")
        put_root(client, 1, IO if inject_fault and first else 0)
        put_root(client, 2, 0)
        first = False


def check_write_stability(minor, export, *, force_sync, inject_fault=False):
    client = (LegacyClient(auth_sys=True) if minor == 0
              else Client(minor, owner=f"write-stability-{minor}".encode()))
    unstable, data_sync, file_sync = 0, 1, 2

    with tempfile.TemporaryDirectory(prefix="write-stability-", dir=export) as directory:
        path = Path(directory)
        file = path / "data"
        file.write_bytes(b"original")
        prefix = (words(PUTROOTFH), words(LOOKUP) + opaque(path.name.encode()),
                  words(LOOKUP) + opaque(b"data"))

        def run(op, status=0):
            reply = compound(client, *prefix, op, status=status)
            for opcode in (PUTROOTFH, LOOKUP, LOOKUP):
                expect_op(reply, opcode)
            code = int.from_bytes(op[:4], "big")
            check(read_words(reply, 2) == (code, status), "wrong WRITE or COMMIT status")
            return reply.read()

        def request(offset, stable, payload):
            return words(WRITE) + bytes(16) + struct.pack("!QI", offset, stable) + opaque(payload)

        if inject_fault:
            check(run(request(0, unstable, b"first"), IO) == b"", "faulted WRITE returned a verifier")
            check(file.read_bytes() == b"original", "faulted WRITE changed the file")

        verifier = run(words(COMMIT, 0, 0, 0))
        check(len(verifier) == 8, "COMMIT omitted its verifier")
        for offset, stable in enumerate((unstable, data_sync, file_sync)):
            payload = bytes([ord("a") + offset])
            expected = file_sync if force_sync or stable != unstable else unstable
            check(run(request(offset, stable, payload)) == words(1, expected) + verifier,
                  f"WRITE returned wrong stability for {stable}")
        for stable in (unstable, data_sync, file_sync):
            check(run(request(64, stable, b"")) == words(0, file_sync) + verifier,
                  "zero-byte WRITE did not return FILE_SYNC")
        check(file.read_bytes() == b"abcginal", "WRITE returned the wrong file contents")
        for offset, count in ((0, 3), (64, 0), ((1 << 64) - 1, 0)):
            commit = words(COMMIT) + struct.pack("!QI", offset, count)
            check(run(commit) == verifier, "COMMIT changed the WRITE verifier")


def check_name_limits(minor, export, *, inject_fault=False):
    client = (LegacyClient(auth_sys=True) if minor == 0
              else Client(minor, owner=f"name-limits-{minor}".encode()))
    root = words(PUTROOTFH)
    mask = bitmap(MAXFILESIZE, MAXLINK, MAXNAME)
    maxname = os.statvfs(export).f_namemax
    limits = opaque(struct.pack("!QII", (1 << 63) - 1, 8, maxname))

    with tempfile.TemporaryDirectory(prefix="name-limits-", dir=export) as directory:
        path = Path(directory)
        parent = (root, words(LOOKUP) + opaque(path.name.encode()))

        def run(prefix, operation, status=0):
            reply = compound(client, *prefix, operation, status=status)
            for op in prefix:
                expect_op(reply, int.from_bytes(op[:4], "big"))
            opcode = int.from_bytes(operation[:4], "big")
            check(read_words(reply, 2) == (opcode, status), "wrong filename limit response")
            return reply.read()

        # The limit is measured in bytes, including multi-byte characters.
        name = "é".encode() * 127 + b"x"
        longer = name + b"x"
        create = words(CREATE, NF4DIR) + opaque(name) + words(0, 0)
        if inject_fault:
            check(run(parent, create, IO) == b"" and not os.listdir(path),
                  "injected CREATE left an entry at the filename boundary")
        run(parent, create)
        lookup = words(LOOKUP) + opaque(name)
        check(run(parent, lookup) == b"", "could not look up a 255-byte name")
        for op in (words(LOOKUP), words(CREATE, NF4DIR)):
            argument = opaque(longer) + (words(0, 0) if op[:4] == words(CREATE) else b"")
            check(run(parent, op + argument, NAMETOOLONG) == b"", "accepted a 256-byte name")
        check(os.listdir(os.fsencode(path)) == [name], "namespace changed after rejecting a name")

        for prefix in (parent, (*parent, lookup)):
            check(run(prefix, words(GETATTR) + mask) == mask + limits, "GETATTR advertised wrong limits")
            check(run(prefix, words(VERIFY) + mask + limits) == b"", "VERIFY disagreed with GETATTR")
            check(run(prefix, words(NVERIFY) + mask + limits, SAME) == b"", "NVERIFY disagreed with GETATTR")
        listing = words(READDIR) + struct.pack("!Q8sII", 0, bytes(8), 1024, 1024) + bitmap(MAXNAME)
        reply = BytesIO(run(parent, listing))
        reply.read(8)
        check(read_words(reply, 1) == (1,), "READDIR omitted the boundary name")
        reply.read(8)
        check(read_opaque(reply) == name, "READDIR changed the boundary name")
        check(reply.read() == bitmap(MAXNAME) + opaque(words(maxname)) + words(0, 1),
              "READDIR did not report the entry's advertised name limit")


def check_readdir_limits(minor, export, *, inject_fault=False):
    client = (LegacyClient(auth_sys=True) if minor == 0
              else Client(minor, owner=f"readdir-limits-{minor}".encode(), reply_limits=(65536, 16384)))

    def page(prefix, cookie=0, verifier=bytes(8), maxcount=16384, status=0):
        args = struct.pack("!Q8sII", cookie, verifier, 0, maxcount)
        reply = compound(client, *prefix, words(READDIR) + args + words(0), status=status)
        expect_op(reply, PUTROOTFH)
        expect_op(reply, LOOKUP)
        check(read_words(reply, 2) == (READDIR, status), "wrong READDIR result")
        if status:
            check(reply.read() == b"", "failed READDIR contained entries")
            return
        check(len(reply.getbuffer()) - reply.tell() <= min(4096, maxcount),
              "READDIR exceeded the requested or configured byte limit")
        verifier = reply.read(8)
        entries = []
        while read_words(reply, 1) == (1,):
            cookie, = struct.unpack("!Q", reply.read(8))
            name = read_opaque(reply)
            count, = read_words(reply, 1)
            read_words(reply, count)
            check(read_opaque(reply) == b"", "names-only READDIR returned attributes")
            entries.append((cookie, name))
        eof, = read_words(reply, 1)
        check(reply.read() == b"", "unexpected READDIR result fields")
        return verifier, entries, bool(eof)

    for length in (8, 160):
        with tempfile.TemporaryDirectory(prefix="readdir-limits-", dir=export) as directory:
            path = Path(directory)
            prefix = (words(PUTROOTFH), words(LOOKUP) + opaque(path.name.encode()))
            names = {f"{index:04d}".ljust(length, "x") for index in range(97)}
            for name in names:
                (path / name).touch()
            if inject_fault and length == 8:
                page(prefix, status=IO)
            if length == 160:
                _, entries, eof = page(prefix, maxcount=1024)
                check(0 < len(entries) < 10 and not eof, "client maxcount did not reduce READDIR page size")
            expected = {name.encode() for name in names}
            seen = set()
            cookie = 0
            verifier = bytes(8)
            for attempt in range(len(names) + 1):
                verifier, entries, eof = page(prefix, cookie, verifier)
                check(len(entries) <= 32, "READDIR exceeded the configured entry limit")
                if attempt == 0:
                    check(not eof and (len(entries) == 32 if length == 8 else 0 < len(entries) < 32),
                          "configured READDIR limit did not split the page as expected")
                for next_cookie, name in entries:
                    check(next_cookie > 2 and name not in seen and name in expected,
                          "READDIR did not advance through the fixture")
                    seen.add(name)
                if eof:
                    break
                check(bool(entries) and entries[-1][0] != cookie, "READDIR continuation stalled")
                cookie = entries[-1][0]
            check(eof and seen == expected, "READDIR omitted entries or failed to finish")


def check_compound_tags(minor, *, strict, inject_fault=False):
    client = (LegacyClient() if minor == 0
              else Client(minor, owner=f"compound-tags-{minor}".encode(), complete=False))
    root = words(PUTROOTFH)
    malformed = (b"bad-\xff", b"\xc0\xaf", b"\xed\xa0\x80", b"\xef\xbf\xbe", b"\xef\xbf\xbf")
    valid = (b"", b"..", b"./nested/tag", "café-𐐷".encode(), b"x" * 255)
    allowed = valid if strict else (*valid, *malformed)
    invalid = (*malformed, b"x" * 256) if strict else (b"x" * 256,)

    for tag in allowed:
        status, echoed, count, reply = raw_compound_reply(client, opaque(tag) + words(minor, 0))
        check((status, echoed, count, reply.read()) == (0, tag, 0, b""), "valid COMPOUND tag was rejected")

    def request(tag, sequence):
        if minor == 0:
            return opaque(tag) + words(0, 1) + root
        return (opaque(tag) + words(minor, 2, SEQUENCE) + client.session
                + words(sequence, 0, client.slots - 1, 1) + root)

    for tag in invalid:
        status, echoed, count, reply = raw_compound_reply(client, request(tag, 1))
        check((status, echoed, count, reply.read()) == (INVAL, tag, 0, b""),
              "invalid tag was accepted or operation results were returned")
    for sequence, tag in enumerate((b"first-after-invalid", b"second-after-invalid"), start=1):
        expected = IO if inject_fault and sequence == 1 else 0
        status, echoed, count, reply = raw_compound_reply(client, request(tag, sequence))
        check((status, echoed, count) == (expected, tag, 2 if minor else 1),
              "invalid tag consumed a sequence number or fault")
        if minor:
            client.expect_sequence(reply, 0, sequence)
        check(reply.read() == words(PUTROOTFH, expected), "unexpected result after invalid tag")


def check_metadata_only(minor, export, *, writable, inject_fault=False, fixture_checks=False):
    client = (LegacyClient(auth_sys=True) if minor == 0
              else Client(minor, owner=f"metadata-only-{minor}".encode()))
    if minor == 0:
        identity = client.setclientid(owner=b"metadata-only")
        expect_op(client.call(words(SETCLIENTID_CONFIRM) + identity), SETCLIENTID_CONFIRM)
        client_id = identity[:8]
    else:
        client_id = client.client_id
    read_only = 0 if writable else ROFS

    with tempfile.TemporaryDirectory(prefix="metadata-only-", dir=export) as directory:
        path = Path(directory)
        source = path / "data"
        source.write_bytes(b"original")
        source.chmod(0o600)
        parent = (words(PUTROOTFH), words(LOOKUP) + opaque(path.name.encode()))
        target = (*parent, words(LOOKUP) + opaque(b"data"))

        def run(prefix, operation, status=0):
            reply = compound(client, *prefix, operation, status=status)
            for op in prefix:
                expect_op(reply, int.from_bytes(op[:4], "big"))
            opcode = int.from_bytes(operation[:4], "big")
            check(read_words(reply, 2) == (opcode, status), "wrong metadata-only operation status")
            result = reply.read()
            if status:
                check(result == (words(0) if opcode == SETATTR else b""),
                      "metadata-only error returned unexpected data")
            return result

        getattr_mode = words(GETATTR) + words(*MODE)
        if inject_fault:
            run(target, getattr_mode, IO)
        check(run(target, getattr_mode) == words(*MODE) + opaque(words(0o600)), "metadata was not readable")
        check(run(target, words(ACCESS, 0x2D)) == words(0x2D, 1), "wrong ACCESS bits for a metadata-only file")
        listing = words(READDIR) + struct.pack("!Q8sII", 0, bytes(8), 1024, 1024) + bitmap(TYPE)
        check(b"data" in run(parent, listing), "metadata-only directory listing omitted its file")

        anonymous = bytes(16)
        read = anonymous + words(0, 0, 1)
        write = anonymous + words(0, 0, 2) + opaque(b"x")
        run(target, words(READ) + read, ACCESS_DENIED)
        run(target, words(WRITE) + write, ROFS)
        run(target, words(COMMIT, 0, 0, 0), read_only)

        def open_file(name, access, owner, *, create=False, expected=0):
            how = words(1, 1, 0, 0) if create else words(0)
            args = (words(OPEN, 0, access, 0) + client_id + opaque(owner)
                    + how + words(0) + opaque(name))
            return run(parent, args, expected)

        open_state = open_file(b"data", 1, b"read-open")[:16]
        if minor == 0:
            open_state = run(target, words(OPEN_CONFIRM) + open_state + words(1))

        byte_range = struct.pack("!QQ", 0, 1)
        lock_owner = client_id + opaque(b"metadata-lock")
        probe = lock_args(LOCKT, READ_LOCK, 0, 1) + lock_owner
        if inject_fault:
            run(target, probe, IO)
        check(run(target, probe) == b"", "metadata-only LOCKT returned extra data")

        acquire = words(LOCK, READ_LOCK, 0) + byte_range
        acquire += words(1, 2 if minor == 0 else 0) + open_state + words(0) + lock_owner
        lock_state = run(target, acquire)
        check(len(lock_state) == 16, "metadata-only LOCK returned an invalid stateid")
        release = words(LOCKU, READ_LOCK, 1 if minor == 0 else 0) + lock_state + byte_range
        check(len(run(target, release)) == 16, "metadata-only LOCKU returned an invalid stateid")
        open_file(b"data", 2, b"write-open", expected=ROFS)
        open_file(b"created", 1, b"read-create", create=True, expected=read_only)
        open_file(b"blocked", 3, b"write-create", create=True, expected=ROFS)
        check((path / "created").exists() == writable and not (path / "blocked").exists(),
              "metadata-only OPEN created the wrong files")
        run(parent, words(CREATE, NF4DIR) + opaque(b"child") + words(0, 0), read_only)
        check((path / "child").is_dir() == writable, "metadata-only CREATE changed the wrong directory")
        chmod = words(SETATTR) + anonymous + words(*MODE) + opaque(words(0o640))
        run(target, chmod, read_only)
        check(stat.S_IMODE(source.stat().st_mode) == (0o640 if writable else 0o600),
              "metadata-only SETATTR changed the wrong mode")

        if fixture_checks:
            size = words(SETATTR) + anonymous + bitmap(4) + opaque(struct.pack("!Q", 1))
            run(target, size, ROFS)
            resize_on_open = (words(OPEN, 0, 1, 0) + client_id + opaque(b"resize-on-open")
                              + words(1, 0) + bitmap(4) + opaque(bytes(8)) + words(0) + opaque(b"data"))
            run(parent, resize_on_open, ROFS)
            if minor >= 2:
                run(target, words(READ_PLUS) + read, ACCESS_DENIED)
                run(target, words(SEEK) + anonymous + words(0, 0, 0), ACCESS_DENIED)
                for operation in (ALLOCATE, DEALLOCATE):
                    run(target, words(operation) + anonymous + struct.pack("!QQ", 0, 1), ROFS)
                dest = path / "destination"
                dest.write_bytes(b"unchanged")
                source_fh = run(target, words(GETFH))
                destination_fh = run((*parent, words(LOOKUP) + opaque(b"destination")), words(GETFH))
                prefix = (words(PUTFH) + source_fh, words(SAVEFH), words(PUTFH) + destination_fh)
                copy = words(COPY) + anonymous * 2 + struct.pack("!QQQIII", 0, 0, 1, 1, 1, 0)
                run(prefix, copy, ROFS)
                check(dest.read_bytes() == b"unchanged", "metadata-only COPY changed its destination")

        check(source.read_bytes() == b"original", "metadata-only operation changed file data")
        run(parent, words(REMOVE) + opaque(b"data"), read_only)
        check(source.exists() != writable, "metadata-only REMOVE changed the wrong directory")


def check_umask(minor, export, umask, *, inject_fault=False, client=None):
    if client is None:
        client = (LegacyClient(auth_sys=True) if minor == 0
                  else Client(minor, owner=f"umask-{minor}".encode()))
    if minor == 0:
        identity = client.setclientid(owner=b"umask-check")
        expect_op(client.call(words(SETCLIENTID_CONFIRM) + identity), SETCLIENTID_CONFIRM)
        client_id = identity[:8]
    else:
        client_id = client.client_id

    with tempfile.TemporaryDirectory(prefix="umask-", dir=export) as directory:
        path = Path(directory)
        parent = (words(PUTROOTFH), words(LOOKUP) + opaque(path.name.encode()))

        def last_result(operation, *prefix, status=0):
            reply = compound(client, *prefix, operation, status=status)
            for op in prefix:
                expect_op(reply, int.from_bytes(op[:4], "big"))
            code = int.from_bytes(operation[:4], "big")
            check(read_words(reply, 2) == (code, status), f"unexpected umask result for operation {code}")
            return reply

        def check_mode(name, expected):
            inode = (path / name).lstat()
            check(stat.S_IMODE(inode.st_mode) == expected, f"wrong mode for {name}")

        def attrs(mode):
            return words(0, 0) if mode is None else words(*MODE) + opaque(words(mode))

        def create(name, kind, mode, status=0):
            target = opaque(b"directory") if kind == NF4LNK else b""
            operation = words(CREATE, kind) + target + opaque(name.encode()) + attrs(mode)
            reply = last_result(operation, *parent, status=status)
            if status:
                check(reply.read() == b"" and not (path / name).exists(),
                      "injected CREATE changed the directory")
            else:
                reply.read(20)  # change_info
                check(reply.read() == words(*(MODE if mode is not None and kind != NF4LNK else (0,))),
                      "CREATE returned an unexpected attribute mask")

        if inject_fault:
            create("failed", NF4DIR, 0o777, IO)
        create("directory", NF4DIR, 0o777)
        check_mode("directory", 0o777 & ~umask)
        create("fifo", NF4FIFO, 0o666)
        check_mode("fifo", 0o666 & ~umask)
        create("default-mode", NF4DIR, None)
        check_mode("default-mode", 0o700 & ~umask)
        create("link", NF4LNK, None)
        check_mode("link", 0o777)

        def open_create(name, method, mode, owner):
            how = words(1, method)
            if method in (2, 3):
                how += b"umask-v1"
            if method != 2:
                how += attrs(mode)
            request = (words(OPEN, 0, 3, 0) + client_id + opaque(owner) + how
                       + words(0) + opaque(name.encode()))
            last_result(request, *parent)

        for method in range(4 if minor else 3):
            name = f"open-{method}"
            open_create(name, method, 0o666, name.encode())
            check_mode(name, (0o600 if method == 2 else 0o666) & ~umask)

        # UNCHECKED OPEN does not chmod a file that already exists.
        os.chmod(path / "open-0", 0o600)
        open_create("open-0", 0, 0o777, b"same-path-different-owner")
        check_mode("open-0", 0o600)
        target = (*parent, words(LOOKUP) + opaque(b"open-0"))
        operation = words(SETATTR) + bytes(16) + attrs(0o777)
        check(last_result(operation, *target).read() == words(*MODE), "SETATTR omitted MODE")
        check_mode("open-0", 0o777 & ~umask)
        get = words(GETATTR) + words(*MODE)
        check(last_result(get, *target).read() == attrs(0o777 & ~umask),
              "GETATTR did not return the masked mode")


def check_set_time_policy(minor, export, *, enabled, inject_fault=False, client=None):
    if client is None:
        client = (LegacyClient(auth_sys=True) if minor == 0
                  else Client(minor, owner=f"set-time-policy-{minor}".encode()))
    root = words(PUTROOTFH)
    capability = bitmap(CANSETTIME)
    value = opaque(words(int(enabled)))
    reply = compound(client, root, words(GETATTR) + capability)
    expect_op(reply, PUTROOTFH)
    expect_op(reply, GETATTR)
    check(reply.read() == capability + value, "wrong CANSETTIME value")
    reply = compound(client, root, words(VERIFY) + capability + value)
    expect_op(reply, PUTROOTFH)
    expect_op(reply, VERIFY)

    initial = 1_600_000_000_000_000_000
    explicit = 1_700_010_000_000_012_500
    specified = words(1) + struct.pack("!QI", *divmod(explicit, 1_000_000_000))
    server_time = words(0)
    times = bitmap(TIME_ACCESS_SET, TIME_MODIFY_SET)
    mixed = bitmap(4, 33, TIME_ACCESS_SET, TIME_MODIFY_SET)

    with tempfile.TemporaryDirectory(prefix="set-time-policy-", dir=export) as directory:
        path = Path(directory)
        file = path / "file"
        parent = (root, words(LOOKUP) + opaque(path.name.encode()))
        target = (*parent, words(LOOKUP) + opaque(b"file"))

        def setattr_(mask, attrs, status=0):
            file.write_bytes(b"original")
            file.chmod(0o600)
            os.utime(file, ns=(initial, initial))
            start = time.time_ns()
            request = words(SETATTR) + bytes(16) + mask + opaque(attrs)
            reply = compound(client, *target, request, status=status)
            for op in (PUTROOTFH, LOOKUP, LOOKUP):
                expect_op(reply, op)
            check(reply.read() == words(SETATTR, status) + (words(0) if status else mask),
                  "SETATTR returned the wrong timestamp attributes")
            metadata = file.stat()
            if status:
                check((metadata.st_atime_ns, metadata.st_mtime_ns, metadata.st_size, stat.S_IMODE(metadata.st_mode))
                      == (initial, initial, 8, 0o600), "rejected SETATTR changed the file")
            return metadata, start

        if inject_fault:
            setattr_(times, server_time * 2, IO)
        metadata, start = setattr_(times, server_time * 2)
        check(start - 1_000_000_000 <= metadata.st_atime_ns <= time.time_ns()
              and metadata.st_atime_ns == metadata.st_mtime_ns,
              "SETATTR did not apply server-selected timestamps")
        expected_status = 0 if enabled else INVAL
        metadata, _ = setattr_(times, specified * 2, expected_status)
        if enabled:
            check((metadata.st_atime_ns, metadata.st_mtime_ns) == (explicit, explicit),
                  "SETATTR did not apply client-selected timestamps")

        metadata, start = setattr_(mixed, struct.pack("!QI", 3, 0o640) + server_time + specified,
                                  expected_status)
        if enabled:
            check(metadata.st_size == 3 and stat.S_IMODE(metadata.st_mode) == 0o640,
                  "mixed SETATTR did not apply mode and size")
            check(start - 1_000_000_000 <= metadata.st_atime_ns <= time.time_ns()
                  and metadata.st_mtime_ns == explicit, "mixed SETATTR lost timestamps")

        created = b"created"
        operation = words(CREATE, NF4DIR) + opaque(created) + times + opaque(specified * 2)
        reply = compound(client, *parent, operation)
        for op in (PUTROOTFH, LOOKUP, CREATE):
            expect_op(reply, op)
        reply.read(20)  # change_info
        check(reply.read() == times, "CREATE omitted its timestamps")
        metadata = (path / created.decode()).stat()
        check((metadata.st_atime_ns, metadata.st_mtime_ns) == (explicit, explicit),
              "CREATE did not apply its initial timestamps")


def check_link_capabilities(minor, export, *, link_support=True, symlink_support=True,
                            inject_fault=False, client=None):
    if client is None:
        client = (LegacyClient(auth_sys=True) if minor == 0
                  else Client(minor, owner=f"link-capability-{minor}".encode()))
    root = words(PUTROOTFH)
    attrs = bitmap(LINK_SUPPORT, SYMLINK_SUPPORT, MAXLINK)
    values = opaque(words(int(link_support), int(symlink_support), 8))
    opposite = opaque(words(int(not link_support), int(not symlink_support), 8))
    get = words(GETATTR) + attrs

    if inject_fault:
        rejected(client, get, IO)
    reply = compound(client, root, get)
    expect_op(reply, PUTROOTFH)
    expect_op(reply, GETATTR)
    check(reply.read() == attrs + values, "wrong advertised link capabilities")
    for op, expected, status in ((VERIFY, values, 0), (NVERIFY, values, SAME),
                                 (VERIFY, opposite, NOT_SAME), (NVERIFY, opposite, 0)):
        reply = compound(client, root, words(op) + attrs + expected, status=status)
        expect_op(reply, PUTROOTFH)
        check(reply.read() == words(op, status), "link capability comparison did not match GETATTR")

    with tempfile.TemporaryDirectory(prefix="link-capability-", dir=export) as directory:
        path = Path(directory)
        source = path / "source"
        hardlink = path / "hardlink"
        source.write_bytes(b"original")
        parent = (root, words(LOOKUP) + opaque(path.name.encode()))
        prefix = (*parent, words(LOOKUP) + opaque(b"source"), words(SAVEFH), *parent)
        operation = words(LINK) + opaque(b"hardlink")

        def link(status):
            reply = compound(client, *prefix, operation, status=status)
            for op in prefix:
                expect_op(reply, int.from_bytes(op[:4], "big"))
            check(read_words(reply, 2) == (LINK, status), "wrong LINK result")
            if status:
                check(reply.read() == b"" and not hardlink.exists(), "failed LINK created an entry")
            else:
                check(len(reply.read()) == 20 and hardlink.samefile(source), "hard link points to a different inode")

        if inject_fault:
            link(IO)
        link(0 if link_support else NOTSUPP)
        name = opaque(b"symlink")
        payload = words(CREATE, NF4LNK) + opaque(b"source") + name + words(0, 0)
        reply = compound(client, *parent, payload, words(READLINK))
        for op in (PUTROOTFH, LOOKUP, CREATE):
            expect_op(reply, op)
        reply.read(20)  # change_info
        count, = read_words(reply, 1)
        read_words(reply, count)
        expect_op(reply, READLINK)
        check(reply.read() == opaque(b"source"), "could not read the created symlink")


def check_utf8_validation(minor, export, *, strict, inject_fault=False):
    client = LegacyClient(auth_sys=True) if minor == 0 else Client(minor, owner=f"utf8-{minor}".encode())
    if minor == 0:
        identity = client.setclientid(owner=b"utf8-validation")
        expect_op(client.call(words(SETCLIENTID_CONFIRM) + identity), SETCLIENTID_CONFIRM)
        client_id = identity[:8]
    else:
        client_id = client.client_id

    def run(prefix, operation, status=0):
        reply = compound(client, *prefix, operation, status=status)
        for op in prefix:
            expect_op(reply, int.from_bytes(op[:4], "big"))
        code = int.from_bytes(operation[:4], "big")
        check(read_words(reply, 2) == (code, status), f"wrong UTF-8 validation status for {code}")
        payload = reply.read()
        if status:
            check(payload == b"", f"failed operation {code} returned a payload")
        return payload

    with tempfile.TemporaryDirectory(prefix="utf8-", dir=export) as directory:
        path = Path(directory)
        local = os.fsencode(path)
        parent = (words(PUTROOTFH), words(LOOKUP) + opaque(path.name.encode()))
        source_name = opaque(b"source")
        (path / "source").write_bytes(b"keep")
        saved_source = (*parent, words(LOOKUP) + source_name, words(SAVEFH), *parent)
        saved_parent = (*parent, words(SAVEFH))

        def mkdir(name, status=0):
            return run(parent, words(CREATE, NF4DIR) + opaque(name) + words(0, 0), status)

        # Valid non-ASCII and supplementary-plane scalars still work in strict mode.
        unicode_name = "café-𐐷".encode()
        if inject_fault:
            mkdir(unicode_name, IO)
            check(not os.path.exists(local + b"/" + unicode_name), "injected CREATE changed the namespace")
        if strict:
            run(parent, words(LOOKUP) + opaque(b"\xff/slash"), INVAL)
            run(parent, words(LOOKUP) + opaque(b"slash/\xff"), BADCHAR)
            for index, name in enumerate((b"bad-\xff", b"\xc0\xaf", b"\xed\xa0\x80",
                                          b"\xf4\x90\x80\x80", b"\xef\xbf\xbe", b"\xef\xbf\xbf")):
                # A local file gives LOOKUP, OPEN, REMOVE and RENAME something to find.
                invalid = local + b"/" + name
                with open(invalid, "wb") as file:
                    file.write(b"keep")
                encoded = opaque(name)
                for op in (LOOKUP, SECINFO, REMOVE):
                    run(parent, words(op) + encoded, INVAL)
                for how in (words(0, 0), words(1, 1, 0, 0, 0)):
                    owner = opaque(f"utf8-owner-{index}".encode() + how)
                    run(parent, words(OPEN, 0, 1, 0) + client_id + owner + how + encoded, INVAL)
                run(saved_parent, words(RENAME) + encoded + opaque(b"renamed"), INVAL)
                with open(invalid, "rb") as file:
                    check(file.read() == b"keep", "rejection changed an existing byte name")
                os.unlink(invalid)
                mkdir(name, INVAL)
                run(saved_source, words(LINK) + encoded, INVAL)
                run(saved_parent, words(RENAME) + source_name + encoded, INVAL)
                check(not os.path.lexists(invalid), "an invalid name was created")
        else:
            name = b"valid-byte-name-\xff"
            mkdir(name)
            run(parent, words(LOOKUP) + opaque(name))
            run(parent, words(REMOVE) + opaque(name))

        mkdir(unicode_name)
        run(parent, words(LOOKUP) + opaque(unicode_name))
        target = b"sub/\xff"
        link = opaque(b"link")
        run(parent, words(CREATE, NF4LNK) + opaque(target) + link + words(0, 0))
        check(run((*parent, words(LOOKUP) + link), words(READLINK)) == opaque(target),
              "symlink target did not preserve raw bytes")
        check(sorted(entry.name for entry in path.iterdir()) == ["café-𐐷", "link", "source"],
              "rejected names changed the directory")


def check_open_state_limit(minor, export, *, inject_fault):
    def new_client(owner):
        if minor:
            client = Client(minor, owner=owner)
            return client, client.client_id
        client = LegacyClient(auth_sys=True)
        identity = client.setclientid(owner=owner)
        expect_op(client.call(words(SETCLIENTID_CONFIRM) + identity), SETCLIENTID_CONFIRM)
        return client, identity[:8]

    primary = new_client(f"open-state-limit-{minor}".encode())
    observer = new_client(f"open-state-observer-{minor}".encode())
    putfh = 22

    with tempfile.TemporaryDirectory(prefix="open-state-limit-", dir=export) as directory:
        path = Path(directory)
        (path / "first").write_bytes(b"one")
        (path / "second").write_bytes(b"two")
        parent = (words(PUTROOTFH), words(LOOKUP) + opaque(path.name.encode()))

        def open_file(identity, name, owner, *, seq=0, status=0, create=False):
            client, client_id = identity
            how = words(1, 1, 0, 0) if create else words(0)
            request = words(OPEN, seq, 3, 0) + client_id + opaque(owner) + how + words(0) + opaque(name)
            suffix = () if status else (words(GETFH),)
            reply = compound(client, *parent, request, *suffix, status=status)
            expect_op(reply, PUTROOTFH)
            expect_op(reply, LOOKUP)
            check(read_words(reply, 2) == (OPEN, status), "wrong OPEN status")
            if status:
                check(reply.read() == b"", "failed OPEN returned state")
                return
            state = reply.read(16)
            reply.read(20)  # change_info
            flags, attr_words = read_words(reply, 2)
            reply.read(attr_words * 4)
            check(read_words(reply, 1) == (0,), "unexpected delegation")
            expect_op(reply, GETFH)
            put = words(putfh) + opaque(read_opaque(reply))
            check(reply.read() == b"", "unexpected trailing OPEN results")
            next_seq = seq + 1
            if flags & 2:  # OPEN4_RESULT_CONFIRM
                reply = compound(client, put, words(OPEN_CONFIRM) + state + words(next_seq))
                expect_op(reply, putfh)
                expect_op(reply, OPEN_CONFIRM)
                state = reply.read(16)
                next_seq += 1
            return put, state, next_seq

        def close_file(identity, opened):
            put, state, seq = opened
            reply = compound(identity[0], put, words(CLOSE, seq) + state)
            expect_op(reply, putfh)
            expect_op(reply, CLOSE)
            check(len(reply.read()) == 16, "wrong CLOSE reply length")

        if inject_fault:
            open_file(primary, b"first", b"fault-owner", status=IO)
        first = open_file(primary, b"first", b"first-owner")
        reopened = open_file(primary, b"first", b"first-owner", seq=first[2])
        check(reopened[1][4:] == first[1][4:], "OPEN did not reuse existing state")
        open_file(primary, b"first", b"other-owner", status=IO)
        open_file(primary, b"second", b"second-owner", status=IO)
        open_file(primary, b"missing", b"missing-owner", status=NOENT)
        open_file(primary, b"created", b"create-owner", status=IO, create=True)
        check((path / "created").is_file(), "OPEN reached the state limit before creating the file")
        independent = open_file(observer, b"second", b"second-owner")
        close_file(primary, reopened)
        recovered = open_file(primary, b"second", b"recovered-owner")
        close_file(primary, recovered)
        close_file(observer, independent)


def check_io_sizes(client, export):
    max_read, max_write, max_offset = 768, 1152, 3500
    limits = bitmap(30, 31) + opaque(struct.pack("!QQ", max_read, max_write))
    anon = bytes(16)
    with tempfile.TemporaryDirectory(prefix="io-sizes-", dir=export) as directory:
        path = Path(directory)
        source = path / "source"
        data = (bytes(range(251)) * 17)[:4096]
        source.write_bytes(data)
        target = path / "target"
        target.touch()
        parent = words(PUTROOTFH), words(LOOKUP) + opaque(path.name.encode())
        read_from = *parent, words(LOOKUP) + opaque(b"source")
        write_to = *parent, words(LOOKUP) + opaque(b"target")

        def run(prefix, op, args, status=0):
            reply = compound(client, *prefix, words(op) + args, status=status)
            for arg in prefix:
                expect_op(reply, int.from_bytes(arg[:4], "big"))
            check(read_words(reply, 2) == (op, status), f"wrong status from {op}")
            return reply

        check(run(read_from, GETATTR, bitmap(30, 31)).read() == limits, "wrong advertised I/O sizes")
        check(run(read_from, VERIFY, limits).read() == b"", "VERIFY rejected the advertised I/O sizes")
        check(run(read_from, NVERIFY, limits, SAME).read() == b"", "NVERIFY accepted equal I/O sizes")

        readdir = bytes(16) + words(4096, 4096) + bitmap(30, 31)
        reply = run(parent, READDIR, readdir)
        reply.read(8)
        names = set()
        while read_words(reply, 1) == (1,):
            reply.read(8)
            names.add(read_opaque(reply))
            check(reply.read(len(limits)) == limits, "READDIR returned different I/O sizes")
        check(names == {b"source", b"target"} and reply.read() == words(1), "wrong READDIR listing")

        for offset, count in ((0, 512), (0, max_read + 1), (max_offset - 200, 2048)):
            expected_count = min(max_read, count, max_offset - offset)
            expected = data[offset:offset + expected_count]
            args = anon + struct.pack("!QI", offset, count)
            check(run(read_from, READ, args).read() == words(0) + opaque(expected),
                  "READ reported the wrong payload length")
            if client.minor == 2:
                expected_plus = words(0, 1, 0) + struct.pack("!Q", offset) + opaque(expected)
                check(run(read_from, 68, args).read() == expected_plus, "READ_PLUS exceeded its limit")

        payload = b"w" * (max_write + 1)
        reply = run(write_to, WRITE, anon + struct.pack("!QI", 0, 2) + opaque(payload))
        check(reply.read(8) == words(len(payload), 2) and len(reply.read()) == 8,
              "raw WRITE applied the advertised WRITE size as a hard limit")
        check(run(write_to, WRITE, anon + struct.pack("!QI", max_offset - 512, 2) + opaque(payload),
                  status=27).read() == b"", "WRITE offset rejection returned data")
        check(target.read_bytes() == payload, "WRITE wrote the wrong bytes")


def check_sec_type(minor, export, *, sys_only, inject_fault=False):
    class CredentialClient(ExchangeClient):
        def __init__(self, auth_sys):
            self.credential = (os.getuid(), os.getgid()) if auth_sys else None
            Client.__init__(self, minor, owner=f"sec-type-{minor}-{auth_sys}".encode(), complete=False)

    def connect(auth_sys):
        return LegacyClient(auth_sys=auth_sys) if minor == 0 else CredentialClient(auth_sys)

    allowed = connect(sys_only)
    other = connect(not sys_only)
    root = words(PUTROOTFH)
    flavors = words(1, 1 if sys_only else 0)

    with tempfile.TemporaryDirectory(prefix="sec-type-", dir=export) as directory:
        name = opaque(Path(directory).name.encode())
        look = words(LOOKUP) + name

        def rooted(client, operation, status=0):
            reply = compound(client, root, operation, status=status)
            expect_op(reply, PUTROOTFH)
            code = int.from_bytes(operation[:4], "big")
            check(read_words(reply, 2) == (code, status), f"unexpected security status for operation {code}")
            return reply.read()

        named = words(SECINFO) + name
        check(rooted(allowed, named) == flavors, "SECINFO advertised the wrong flavor")
        if minor:
            current = words(SECINFO_NO_NAME, 0)
            check(rooted(allowed, current) == flavors, "SECINFO_NO_NAME advertised the wrong flavor")

        request = other.compound(root, look) if minor == 0 else other.request(0, 1, root, look)
        status, _, count, reply = raw_compound_reply(other, request)
        check(status == WRONGSEC and count == (2 if minor else 1), "wrong flavor reached the export")
        if minor:
            other.expect_sequence(reply, 0, 1)
        check(reply.read() == words(PUTROOTFH, WRONGSEC), "wrong flavor received an export root")
        if inject_fault:
            check(rooted(allowed, look, IO) == b"", "wrong-flavor request consumed the first LOOKUP fault")
        check(rooted(allowed, look) == b"", "allowed export flavor failed to look up a directory")
        if minor:
            reply = compound(allowed, root, look, words(SECINFO_NO_NAME, 1))
            for opcode in (PUTROOTFH, LOOKUP, SECINFO_NO_NAME):
                expect_op(reply, opcode)
            check(reply.read() == flavors, "SECINFO_NO_NAME parent advertised the wrong flavor")


def check_kerberos_discovery(port, export, protection, unix_security):
    expected_services = {"": [3, 2, 1], "krb5": [1], "krb5i": [2], "krb5p": [3]}[protection]
    unix_flavors = {"": (), "sys": (1,), "none": (0,), "sys,none": (1, 0)}[unix_security]

    def call(client, *args, status=0):
        with socket.create_connection(("127.0.0.1", port), timeout=5) as conn:
            xid = client.queue(conn, client.compound(*args))
            with conn.makefile("rb") as stream:
                return client.receive(stream, xid, len(args), expected_status=status)

    def expect_flavors(reply):
        check(read_words(reply, 1) == (len(expected_services) + len(unix_flavors),),
              "wrong number of security flavors")
        for service in expected_services:
            check(read_words(reply, 1) == (6,), "expected RPCSEC_GSS")
            check(read_opaque(reply) == bytes.fromhex("2a864886f712010202"), "wrong Kerberos OID")
            check(read_words(reply, 2) == (0, service), "wrong Kerberos protection or QOP")
        check(reply.read() == words(*unix_flavors), "wrong UNIX security flavors")

    with tempfile.NamedTemporaryFile(dir=export) as file:
        name = Path(file.name).name.encode()
        for flavor in (1, 0):
            client = LegacyClient(auth_sys=flavor == 1)
            for root in (PUTROOTFH, PUTPUBFH):
                reply = call(client, words(root), words(SECINFO) + opaque(name))
                expect_op(reply, root)
                expect_op(reply, SECINFO)
                expect_flavors(reply)

                status = 0 if flavor in unix_flavors else WRONGSEC
                reply = call(client, words(root), words(LOOKUP) + opaque(name), status=status)
                expect_op(reply, root)
                check(reply.read() == words(LOOKUP, status), "export accepted the wrong UNIX flavor")

    class DiscoveryClient(Client):
        def __init__(self, minor, flavor):
            self.port = port
            self.transport = LegacyClient(auth_sys=flavor == 1)
            super().__init__(minor, owner=f"secinfo-{minor}-{flavor}".encode(), complete=False)

        def queue(self, conn, request):
            return self.transport.queue(conn, request)

    for flavor in unix_flavors:
        for minor in (1, 2):
            client = DiscoveryClient(minor, flavor)
            reply = compound(client, words(PUTROOTFH), words(SECINFO_NO_NAME, 0))
            expect_op(reply, PUTROOTFH)
            expect_op(reply, SECINFO_NO_NAME)
            expect_flavors(reply)


if __name__ == "__main__":
    if sys.argv[1] == "minor-versions":
        check_minor_versions({int(version) for version in sys.argv[2].split(",")}, inject_fault=True)
        sys.exit(0)
    if sys.argv[1] == "server-identity":
        print_server_identity(int(sys.argv[2]), sys.argv[3], int(sys.argv[4]))
        sys.exit(0)
    if sys.argv[1] == "kerberos-discovery":
        protection, unix_security = (sys.argv[4:] + ["", ""])[:2]
        check_kerberos_discovery(int(sys.argv[2]), Path(sys.argv[3]), protection, unix_security)
        sys.exit(0)
    minor, export = int(sys.argv[1]), Path(sys.argv[2])
    if len(sys.argv) >= 4 and sys.argv[3] in ("metadata-only", "metadata-only-ro"):
        writable = sys.argv[3] == "metadata-only"
        check_metadata_only(minor, export, writable=writable, inject_fault=writable, fixture_checks=True)
        sys.exit(0)
    if len(sys.argv) >= 4 and sys.argv[3] == "umask":
        check_umask(minor, export, 0o027, inject_fault=True)
        sys.exit(0)
    if len(sys.argv) >= 4 and sys.argv[3] == "set-client-time-disabled":
        check_set_time_policy(minor, export, enabled=False, inject_fault=True)
        sys.exit(0)
    if len(sys.argv) >= 4 and sys.argv[3] in ("link-support-disabled", "symlink-support-disabled"):
        disable_link = sys.argv[3] == "link-support-disabled"
        check_link_capabilities(minor, export, link_support=not disable_link,
                                symlink_support=disable_link, inject_fault=disable_link)
        sys.exit(0)
    if len(sys.argv) >= 4 and sys.argv[3] in ("utf8-strict", "utf8-default"):
        strict = sys.argv[3] == "utf8-strict"
        check_compound_tags(minor, strict=strict, inject_fault=strict)
        check_utf8_validation(minor, export, strict=strict, inject_fault=strict)
        sys.exit(0)
    if len(sys.argv) >= 4 and sys.argv[3] == "open-state-limit":
        check_open_state_limit(minor, export, inject_fault=True)
        sys.exit(0)
    if len(sys.argv) >= 4 and sys.argv[3] in ("sec-type-sys", "sec-type-none"):
        check_sec_type(minor, export, sys_only=sys.argv[3] == "sec-type-sys", inject_fault=True)
        sys.exit(0)
    if len(sys.argv) >= 4 and sys.argv[3] in ("write-stability", "write-force-sync"):
        force_sync = sys.argv[3] == "write-force-sync"
        check_write_stability(minor, export, force_sync=force_sync, inject_fault=force_sync)
        sys.exit(0)
    if len(sys.argv) >= 4 and sys.argv[3] == "name-limits":
        check_name_limits(minor, export, inject_fault=True)
        sys.exit(0)
    if len(sys.argv) >= 4 and sys.argv[3] == "readdir-limits":
        check_readdir_limits(minor, export, inject_fault=True)
        sys.exit(0)
    client = LegacyClient() if minor == 0 else Client(minor)
    if len(sys.argv) >= 4 and sys.argv[3] in ("boot", "change", "none"):
        check_directory_verifier(client, export, sys.argv[3])
        sys.exit(0)
    if len(sys.argv) >= 4 and sys.argv[3] == "filesystem-id":
        check_filesystem_id(client, sys.argv[4], Path(sys.argv[5]))
        sys.exit(0)
    if len(sys.argv) >= 4 and sys.argv[3] == "cross-mounts":
        check_cross_mounts(client, export, Path(sys.argv[4]), sys.argv[5])
        sys.exit(0)
    if len(sys.argv) >= 4 and sys.argv[3] == "referrals":
        if minor != 0:
            check_referral_advertisement(client, enabled=True)
        check_referrals(client, export)
        sys.exit(0)
    if len(sys.argv) >= 4 and sys.argv[3] in ("read-boundaries", "read-unlimited"):
        check_read_boundaries(client, export, unlimited=sys.argv[3] == "read-unlimited")
        sys.exit(0)
    if len(sys.argv) >= 4 and sys.argv[3] == "offset-limits":
        check_offset_limits(client, export)
        sys.exit(0)
    if len(sys.argv) >= 4 and sys.argv[3] == "io-sizes":
        check_io_sizes(client, export)
        sys.exit(0)
    writable = len(sys.argv) < 4
    if writable:
        check_stale_io_eviction(client, export)
        check_unlinked_attributes(client, export)
        check_unlinked_open(client, export)
        check_removed_directory(client, export)
        check_unlinked_locks(client, export)
    if minor != 0:
        check_referral_advertisement(client, enabled=False)
    check_parent_and_security(client, export)
    check_extended_attribute_bitmaps(client)
    check_file_io(client, export, writable)
    check_access_modes(client, export, writable)
    check_namespace(client, export, writable)
    if not writable:
        sys.exit(0)
    check_unlinked_handle(client, export)
    check_readlink_cache(client, export)
    special_files(client, export)
    creation_attrs(client, export)
    check_open_replies(client, export)
    if minor:
        check_compound_operation_limit(client, export)
        check_open_claims(Client(minor, owner=f"open-claims-{minor}".encode(), complete=False))
    current_stateid(client, export)
    check_directory_pages(client, export)
    check_attribute_capabilities(client)
    check_link_capabilities(minor, export, client=client)
    check_set_time_policy(minor, export, enabled=True, client=client)
    check_attribute_validation(client, export)
    check_metadata_guards(client, export)
    optional_operations(client)
    check_state_operation_filehandles(client, export)
    if minor != 0:
        check_uncached_rejected_operations(minor)
