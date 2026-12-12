"""Check NFSv4.2 extended attributes through raw RPC and the Linux client."""

from pathlib import Path
import os
import socket
import struct
import sys
import tempfile
import time

from delegation import DELEGRETURN, DELAY, READ_DELEGATION, WANT_READ, WANT_WRITE, WRITE_DELEGATION
from delegation import expect_error, opened, recall
from locking import close_file, handle, transact
from offload import BackchannelClient, read_opaque
from replay import CHANGE_INFO, GETFH, LOOKUP, OPEN, READ, PUTROOTFH, SEQUENCE, Client, PUTFH
from replay import check, expect_op, opaque, read_words, words

ACCESS, GETATTR, READDIR, VERIFY, GETXATTR, SETXATTR, LISTXATTR, REMOVEXATTR = 3, 9, 26, 37, 72, 73, 74, 75
XAREAD, XAWRITE, XALIST = 0x40, 0x80, 0x100
XATTR_ACCESS = XAREAD | XAWRITE | XALIST
PERM, IO, EXIST, INVAL, ROFS = 1, 5, 17, 22, 30
STALE = 70
BAD_COOKIE, TOOSMALL, OP_ILLEGAL, NOXATTR = 10003, 10005, 10044, 10095
REP_TOO_BIG, REP_TOO_BIG_TO_CACHE = 10066, 10067
CREATE, REPLACE = 1, 2
SUPPORT = words(3, 0, 0, 1 << (82 - 64))
NAMED_ATTR = words(1, 1 << 7)
PRIVATE_KEY = b"vnfs_test_server.exclusive_create"


def check_named_attrs(minor, export):
    client = Client(minor, owner=b"named-attr-metadata")
    root = words(PUTROOTFH)
    populated = export / "named-populated"
    hidden = export / "named-hidden-only"
    link = export / "named-symlink"
    populated.touch()
    hidden.touch()
    link.symlink_to(populated.name)
    os.setxattr(hidden, b"user." + PRIVATE_KEY, b"server metadata")
    names = [f"user.{i}-" + "x" * 230 for i in range(5)]
    for name in names:
        os.setxattr(populated, name, b"")

    expected = {populated.name: 1, hidden.name: 0, link.name: 0}

    def metadata(name):
        return words(LOOKUP) + opaque(name.encode())

    def verify_attribute(name, value):
        reply = transact(client, root, metadata(name), words(GETATTR) + NAMED_ATTR)
        expect_op(reply, GETATTR)
        check(reply.read() == NAMED_ATTR + opaque(words(value)),
              f"GETATTR returned the wrong named-attribute value for {name}")

    for name, value in expected.items():
        verify_attribute(name, value)
    reply = transact(client, root, metadata(populated.name), words(VERIFY) + NAMED_ATTR + opaque(words(1)))
    expect_op(reply, VERIFY)

    dir_args = struct.pack("!Q8sII", 0, bytes(8), 8192, 8192)
    reply = transact(client, root, words(READDIR) + dir_args + NAMED_ATTR)
    expect_op(reply, READDIR)
    check(len(reply.read(8)) == 8, "missing READDIR verifier")
    seen = {}
    while read_words(reply, 1) == (1,):
        reply.read(8)
        name = read_opaque(reply).decode()
        check(reply.read(len(NAMED_ATTR)) == NAMED_ATTR, "READDIR omitted requested attributes")
        attributes = read_opaque(reply)
        check(len(attributes) == 4, "unexpected data in READDIR attributes")
        (value,) = struct.unpack("!I", attributes)
        if name in expected:
            seen[name] = value
    check(read_words(reply, 1) == (1,) and reply.read() == b"", "READDIR did not reach EOF")
    check(seen == expected, "READDIR returned the wrong per-object named-attribute values")

    for name in names:
        os.removexattr(populated, name)
    verify_attribute(populated.name, 0)
    for path in (link, populated, hidden):
        path.unlink()


def check_getxattr_value_sizes(export, *, inject_fault=False):
    client = Client(2, owner=b"getxattr-value-sizes")
    name = b"user.sized-value"
    operation = words(GETXATTR) + opaque(b"sized-value")
    pattern = bytes(range(256)) * 12

    with tempfile.TemporaryDirectory(prefix="getxattr-value-sizes-", dir=export) as directory:
        path = Path(directory)
        parent = (words(PUTROOTFH), words(LOOKUP) + opaque(path.name.encode()))
        child = path / "file"
        child.touch()

        def get(prefix, status=0):
            reply = transact(client, *prefix, operation, status=status)
            check(read_words(reply, 2) == (GETXATTR, status), "wrong GETXATTR status")
            return reply.read()

        for entry, prefix in ((child, (*parent, words(LOOKUP) + opaque(b"file"))), (path, parent)):
            for size in (2048, 1025, 1024, 1023, 0, 3072):
                value = pattern[:size]
                os.setxattr(entry, name, value)
                if inject_fault and entry == child and size == 2048:
                    check(get(prefix, IO) == b"", "injected GETXATTR failure returned a value")
                check(get(prefix) == opaque(value), f"GETXATTR changed the {size}-byte value")
            os.removexattr(entry, name)
            check(get(prefix, NOXATTR) == b"", "GETXATTR returned a removed value")


def check_xattr_reply_limits(export):
    client = Client(2, owner=b"xattr-reply-limits", reply_limits=(512, 256))
    generous = Client(2, owner=b"xattr-large-value")
    root = words(PUTROOTFH)
    names = {str(i).encode() + b"x" * 99 for i in range(5)}
    value = bytes(range(256)) * 4
    value_key = sorted(names)[0]

    with tempfile.NamedTemporaryFile(prefix="xattr-reply-size-", dir=export) as file:
        path = Path(file.name)
        for name in names:
            os.setxattr(path, b"user." + name, value if name == value_key else b"")
        look = words(LOOKUP) + opaque(path.name.encode())

        def call(target, op, *, cache=True, status=0):
            target.sequence += 1
            seq = target.sequence
            seqop = words(SEQUENCE) + target.session + words(seq, 0, 0, int(cache))
            reply = target.send(target.compound(seqop, root, look, op), 4, expected_status=status)
            target.expect_sequence(reply, 0, seq)
            expect_op(reply, PUTROOTFH)
            expect_op(reply, LOOKUP)
            code = int.from_bytes(op[:4], "big")
            if status:
                check(reply.read() == words(code, status), f"wrong size error from operation {code}")
            else:
                expect_op(reply, code)
            return reply

        def listing(limit, *, cookie=0, cache=True, status=0):
            return call(client, words(LISTXATTR, 0, cookie, limit), cache=cache, status=status)

        listing(15, cookie=99, status=TOOSMALL)
        listing(119, status=TOOSMALL)
        first = listing(120)
        check(struct.unpack("!QI", first.read(12)) == (1, 1), "one key must fit in 120 bytes")
        check(read_opaque(first) in names and first.read() == words(0), "wrong first listing page")
        listing(224, status=REP_TOO_BIG_TO_CACHE)
        two = listing(224, cache=False)
        check(struct.unpack("!QI", two.read(12)) == (2, 2), "two keys must fit in 224 bytes")
        returned = {read_opaque(two), read_opaque(two)}
        check(len(returned) == 2 and returned <= names and two.read() == words(0),
              "uncached LISTXATTR returned the wrong keys")
        listing(1024, cache=False, status=REP_TOO_BIG)

        get = words(GETXATTR) + opaque(value_key)
        call(client, get, cache=False, status=REP_TOO_BIG)
        check(call(generous, get).read() == opaque(value), "GETXATTR truncated a large value")


def check_special_xattrs(client, export, *, read_only=False):
    with (tempfile.TemporaryDirectory(dir=export) as temp,
          socket.socket(socket.AF_UNIX) as local_socket):
        path = Path(temp)
        local_socket.bind(str(path / "socket"))
        os.mkfifo(path / "pipe", 0o600)
        (path / "target").touch()
        (path / "link").symlink_to("target")
        os.setxattr(path / "target", "user.existing", b"payload")

        def call(name, op, args, status=0):
            reply = transact(client, words(PUTROOTFH), words(LOOKUP) + opaque(path.name.encode()),
                             words(LOOKUP) + opaque(name), words(op) + args, status=status)
            check(read_words(reply, 2) == (op, status), f"wrong xattr status for {name!r}")
            return reply.read()

        get = opaque(b"existing")
        set_value = words(REPLACE) + get + opaque(b"changed")
        listing = words(0, 0, 4096)

        granted = XAREAD | XALIST if read_only else XATTR_ACCESS
        for name in (b"pipe", b"socket", b"link"):
            check(call(name, ACCESS, words(XATTR_ACCESS)) == words(XATTR_ACCESS, granted),
                  f"xattr advisory access did not reflect permissions on {name!r}")
        sock = path / "socket"
        for mode, access in ((0o400, XAREAD | XALIST), (0o200, XAWRITE), (0, 0)):
            sock.chmod(mode)
            if read_only:
                access &= ~XAWRITE
            check(call(b"socket", ACCESS, words(XATTR_ACCESS)) == words(XATTR_ACCESS, access),
                  f"ACCESS did not honor socket permissions {mode:o}")
        for name in (b"pipe", b"link", b"socket"):
            check(call(name, GETXATTR, get, NOXATTR) == b"", "special file returned an xattr value")
            check(call(name, LISTXATTR, listing) == words(0, 0, 0, 1), "expected an empty xattr list")
            for op, args in ((SETXATTR, set_value), (REMOVEXATTR, get)):
                check(call(name, op, args, ROFS if read_only else PERM) == b"",
                      "special file returned mutation data")
        check(os.getxattr(path / "target", "user.existing") == b"payload",
              "symlink xattr operation modified its target")


def check_raw(minor, export, *, read_only=False):
    if not read_only:
        check_named_attrs(minor, export)
    client = Client(minor)
    put = words(PUTFH) + opaque(handle(client))

    def call(op, args=b"", *, status=0):
        reply = transact(client, put, words(op) + args, status=status)
        if status:
            expected_opcode = OP_ILLEGAL if status == OP_ILLEGAL else op
            check(read_words(reply, 2) == (expected_opcode, status), f"wrong status from {op}")
            check(reply.read() == b"", f"unexpected failure payload from {op}")
        else:
            expect_op(reply, op)
        return reply

    first_access = XATTR_ACCESS if minor == 2 else 1
    call(ACCESS, words(first_access), status=IO)
    call(ACCESS, words(0x200), status=INVAL)
    reply = call(GETATTR, SUPPORT)
    if minor == 1:
        check(reply.read() == words(0, 0), "NFSv4.1 advertised the v4.2 xattr attribute")
        call(GETXATTR, opaque(b"alpha"), status=OP_ILLEGAL)
        call(ACCESS, words(XATTR_ACCESS), status=INVAL)
        check(call(ACCESS, words(first_access)).read() == words(first_access, first_access),
              "ACCESS retry did not report the file's read permission")
        return

    check(reply.read() == SUPPORT + opaque(words(1)), "NFSv4.2 did not advertise xattr support")

    expected = XAREAD | XALIST if read_only else XATTR_ACCESS
    check(call(ACCESS, words(XATTR_ACCESS)).read() == words(XATTR_ACCESS, expected),
          "ACCESS returned the wrong xattr rights for a file")
    reply = transact(client, words(PUTROOTFH), words(ACCESS, XATTR_ACCESS))
    expect_op(reply, ACCESS)
    check(reply.read() == words(XATTR_ACCESS, expected),
          "ACCESS returned the wrong xattr rights for a directory")

    if not read_only:
        source = export / "data"
        original_mode = source.stat().st_mode & 0o777
        try:
            for mode, granted in ((0o400, XAREAD | XALIST), (0o200, XAWRITE), (0, 0)):
                source.chmod(mode)
                check(call(ACCESS, words(XATTR_ACCESS)).read() == words(XATTR_ACCESS, granted),
                      f"ACCESS did not honor file permissions {mode:o}")
        finally:
            source.chmod(original_mode)

    def change_info(reply):
        atomic, before, after = CHANGE_INFO.unpack(reply.read(CHANGE_INFO.size))
        check(atomic == 0 and before != 0 and after != 0,
              "xattr mutation omitted its before or after change ID")
        check(reply.read() == b"", "unexpected payload after xattr change info")

    def listing(cookie, limit):
        reply = call(LISTXATTR, struct.pack("!QI", cookie, limit))
        cookie, count = struct.unpack("!QI", reply.read(12))
        names = []
        for _ in range(count):
            (length,) = read_words(reply, 1)
            names.append(reply.read(length))
            reply.read(-length % 4)
        (eof,) = read_words(reply, 1)
        check(reply.read() == b"", "unexpected payload after LISTXATTR")
        return cookie, names, eof

    value = b"\x00\xff\x07"
    source = export / "data"
    create = words(CREATE) + opaque(b"alpha") + opaque(value)
    if read_only:
        check(call(GETXATTR, opaque(b"alpha")).read() == opaque(value), "read-only GETXATTR failed")
        call(SETXATTR, create, status=ROFS)
        call(REMOVEXATTR, opaque(b"alpha"), status=ROFS)
        check_special_xattrs(client, export, read_only=True)
        return

    os.setxattr(source, b"user." + PRIVATE_KEY, b"server metadata")
    call(GETXATTR, opaque(b"alpha"), status=NOXATTR)
    call(SETXATTR, create, status=IO)
    check(b"user.alpha" not in [os.fsencode(key) for key in os.listxattr(source)],
          "failed SETXATTR changed the file")

    # The first successful cacheable SETXATTR loses its reply. Re-executing
    # CREATE on the retry would fail with EXIST.
    reply = client.call(
        put, words(SETXATTR) + create,
        before_replay=lambda: check(os.getxattr(source, "user.alpha") == value,
                                    "SETXATTR was lost with the reply"),
    )
    expect_op(reply, PUTFH)
    expect_op(reply, SETXATTR)
    change_info(reply)
    check(call(GETXATTR, opaque(b"alpha")).read() == opaque(value), "binary GETXATTR value changed")
    call(SETXATTR, create, status=EXIST)
    call(SETXATTR, words(REPLACE) + opaque(b"missing") + opaque(b"v"), status=NOXATTR)
    call(SETXATTR, words(REPLACE) + opaque(b"bad\x00key") + opaque(b"v"), status=INVAL)
    call(GETXATTR, opaque(PRIVATE_KEY), status=NOXATTR)
    call(REMOVEXATTR, opaque(PRIVATE_KEY), status=NOXATTR)
    call(SETXATTR, words(REPLACE) + opaque(PRIVATE_KEY) + opaque(b"overwrite"), status=NOXATTR)
    check(os.getxattr(source, b"user." + PRIVATE_KEY) == b"server metadata",
          "the server's internal attribute was modified")

    change_info(call(SETXATTR, words(REPLACE) + opaque(b"alpha") + opaque(b"")))
    check(call(GETXATTR, opaque(b"alpha")).read() == opaque(b""), "empty GETXATTR value was lost")
    change_info(call(SETXATTR, words(0) + opaque(b"beta") + opaque(b"another")))
    call(LISTXATTR, struct.pack("!QI", 0, 16), status=TOOSMALL)
    call(LISTXATTR, struct.pack("!QI", 99, 256), status=BAD_COOKIE)
    cookie, names, eof = listing(0, 28)
    check(cookie != 0 and names == [b"alpha"] and eof == 0, "wrong first LISTXATTR page")
    _, names, eof = listing(cookie, 256)
    check(names == [b"beta"] and eof == 1, "wrong second LISTXATTR page")

    change_info(call(REMOVEXATTR, opaque(b"alpha")))
    call(GETXATTR, opaque(b"alpha"), status=NOXATTR)
    call(REMOVEXATTR, opaque(b"alpha"), status=NOXATTR)
    change_info(call(SETXATTR, create))
    check_xattr_reply_limits(export)
    check_special_xattrs(client, export)


def check_delegated_mutation(export):
    source = export / "data"
    name = b"delegated-attribute"
    local_name = b"user." + name
    old = b"delegation holder's value"
    new = b"other client's value"
    set_old = words(SETXATTR, 0) + opaque(name) + opaque(old)
    set_new = words(SETXATTR, 0) + opaque(name) + opaque(new)
    remove = words(REMOVEXATTR) + opaque(name)

    with (socket.create_connection(("127.0.0.1", 12049), timeout=5) as conn,
          conn.makefile("rb") as stream):
        holder = BackchannelClient(conn, stream)
        contender = Client(2, owner=b"xattr-delegation-contender")

        for index, (access, want, delegation, mutation) in enumerate((
            (1, WANT_READ, READ_DELEGATION, set_new),
            (3, WANT_WRITE, WRITE_DELEGATION, remove),
        ), 1):
            state, fh, kind, delegated = opened(holder, access, want)
            check(kind == delegation, "xattr test did not acquire the requested delegation")
            put = words(PUTFH) + opaque(fh)
            expect_op(transact(holder, put, set_old), SETXATTR)
            check(os.getxattr(source, local_name) == old, "holder could not set an xattr")

            get = transact(contender, put, words(GETXATTR) + opaque(name))
            expect_op(get, GETXATTR)
            check(get.read() == opaque(old), "GETXATTR returned the wrong delegated value")
            list_op = words(LISTXATTR, 0, 0, 256)
            if index == 1:
                reply = transact(contender, put, list_op, status=BAD_COOKIE)
                expect_error(reply, LISTXATTR, BAD_COOKIE)
            listing = transact(contender, put, list_op)
            expect_op(listing, LISTXATTR)
            _, count = struct.unpack("!QI", listing.read(12))
            names = {read_opaque(listing) for _ in range(count)}
            check(name in names and listing.read() == words(1), "LISTXATTR omitted the delegated key")

            invalid = words(SETXATTR, 0) + opaque(b"invalid\x00key") + opaque(new)
            expect_error(transact(contender, put, invalid, status=INVAL), SETXATTR, INVAL)
            sequence = contender.sequence + 1
            opcode = int.from_bytes(mutation[:4], "big")
            request = contender.request(0, sequence, put, mutation)
            expect_error(transact(contender, put, mutation, status=DELAY), opcode, DELAY)
            recall(holder, delegated, fh, sequence=index)
            check(os.getxattr(source, local_name) == old, "xattr changed before the delegation returned")
            expect_op(transact(holder, put, words(DELEGRETURN) + delegated), DELEGRETURN)

            replay = contender.send(request, 3, expected_status=DELAY)
            contender.expect_sequence(replay, 0, sequence)
            expect_op(replay, PUTFH)
            expect_error(replay, opcode, DELAY)
            check(os.getxattr(source, local_name) == old, "cached DELAY replay changed the xattr")
            expect_op(transact(contender, put, mutation), opcode)
            if opcode == SETXATTR:
                check(os.getxattr(source, local_name) == new, "SETXATTR did not apply after recall")
            else:
                check(local_name not in map(os.fsencode, os.listxattr(source)),
                      "REMOVEXATTR did not apply after recall")
            close_file(holder, fh, state)


def check_unlinked_xattrs(export):
    client = Client(2, owner=b"unlinked-xattrs")
    name = b"user.probe"
    key = opaque(b"probe")
    get = words(GETXATTR) + key
    set_ = words(SETXATTR, REPLACE) + key + opaque(b"changed")
    listing = words(LISTXATTR, 0, 0, 1024)
    remove = words(REMOVEXATTR) + key

    with tempfile.TemporaryDirectory(dir=export) as temp:
        directory = Path(temp)
        parent = (words(PUTROOTFH), words(LOOKUP) + opaque(directory.name.encode()))
        for mode in ("cold", "xattr-warm", "read-warm", "open", "nfs-remove", "dir", "fifo", "symlink"):
            entry = directory / mode
            filename = opaque(mode.encode())
            if mode == "dir":
                entry.mkdir()
            elif mode == "fifo":
                os.mkfifo(entry)
            elif mode == "symlink":
                entry.symlink_to("unused-target")
            else:
                entry.write_bytes(b"data")
                os.setxattr(entry, name, b"original")

            state = None
            if mode in ("open", "nfs-remove"):
                opening = words(OPEN, 0, 3, 0) + client.client_id + filename + words(0, 0) + filename
                reply = client.call(*parent, opening, words(GETFH))
                for op in (PUTROOTFH, LOOKUP, OPEN):
                    expect_op(reply, op)
                state = reply.read(16)
                reply.read(24)  # OPEN change info and flags
                (mask_words,) = read_words(reply, 1)
                reply.read(4 * mask_words)
                check(read_words(reply, 1) == (0,), "unexpected delegation")
            else:
                reply = transact(client, *parent, words(LOOKUP) + filename, words(GETFH))
            expect_op(reply, GETFH)
            fh = read_opaque(reply)
            put = words(PUTFH) + opaque(fh)

            def call(op, status=0):
                reply = transact(client, put, op, status=status)
                check(reply.read(8) == op[:4] + words(status), f"wrong xattr result in {mode}")
                if status:
                    check(not reply.read(), "xattr error returned a payload")
                return reply

            if mode == "xattr-warm":
                check(read_opaque(call(get)) == b"original", "could not warm the xattr")
            if mode == "read-warm":
                expect_op(transact(client, put, words(READ) + bytes(16) + words(0, 0, 4)), READ)
            if mode == "nfs-remove":
                expect_op(transact(client, *parent, words(28) + filename), 28)
            elif mode == "dir":
                entry.rmdir()
            else:
                entry.unlink()
            entry.write_bytes(b"replacement")
            os.setxattr(entry, name, b"replacement")

            if mode == "cold":
                call(get, IO)
                expect_op(transact(client, put), PUTFH)
            if mode in ("read-warm", "open", "nfs-remove"):
                check(call(get).read() == opaque(b"original"), "GETXATTR used the replacement inode")
                check(len(call(set_).read()) == CHANGE_INFO.size, "SETXATTR omitted change information")
                check(call(get).read() == opaque(b"changed"), "SETXATTR did not update the old inode")
                result = call(listing)
                check(result.read() == struct.pack("!QI", 1, 1) + key + words(1),
                      "LISTXATTR lost the cached inode's key")
                check(len(call(remove).read()) == CHANGE_INFO.size, "REMOVEXATTR omitted change information")
                call(get, NOXATTR)
                if state is not None:
                    close_file(client, fh, state)
                    if mode == "open":
                        call(get, STALE)
                    else:
                        check(transact(client, put, status=STALE).read() == words(PUTFH, STALE),
                              "NFS REMOVE followed by CLOSE retained the old handle")
            else:
                for op in (get, set_, listing, remove):
                    call(op, STALE)
                    expect_op(transact(client, put), PUTFH)
            check(os.getxattr(entry, name) == b"replacement", "xattr operation changed the replacement")


def check_xattr_change_ids(export, cache_seconds):
    client = Client(2, owner=b"xattr-change-info")
    mask = words(2, 1 << 3, 1 << (52 - 32))  # CHANGE and TIME_METADATA
    with tempfile.NamedTemporaryFile(prefix="xattr-change-", dir=export) as file:
        reply = transact(client, words(PUTROOTFH), words(LOOKUP) + opaque(Path(file.name).name.encode()),
                         words(GETFH))
        expect_op(reply, GETFH)
        put = words(PUTFH) + opaque(read_opaque(reply))
        name = opaque(b"change-info")

        def metadata():
            reply = transact(client, put, words(GETATTR) + mask)
            expect_op(reply, GETATTR)
            check(reply.read(len(mask)) == mask, "GETATTR omitted the requested change attributes")
            return struct.unpack("!QqI", read_opaque(reply))

        before = metadata()
        for op in (words(SETXATTR, 0) + name + opaque(b"value"), words(REMOVEXATTR) + name):
            # Linux can give consecutive metadata updates the same timestamp.
            time.sleep(0.01)
            reply = transact(client, put, op)
            expect_op(reply, int.from_bytes(op[:4], "big"))
            current = metadata()
            atomic, old_change, new_change = CHANGE_INFO.unpack(reply.read())
            check((atomic, old_change, new_change) == (0, before[0], current[0]),
                  "xattr mutation change info disagreed with GETATTR")
            check(current != before, "xattr mutation hid fresh attributes")
            before = current

        if cache_seconds:
            time.sleep(cache_seconds + 0.1)
            check(metadata() == before, "cache expiry changed metadata without a mutation")


def check_kernel(mount, export):
    mounted = mount / "nested"
    backing = export / "nested"
    value = b"kernel\x00xattr"
    os.setxattr(mounted, "user.kernel-test", value, os.XATTR_CREATE)
    check(os.getxattr(mounted, "user.kernel-test") == value, "kernel GETXATTR returned bad data")
    check(os.getxattr(backing, "user.kernel-test") == value, "kernel SETXATTR did not reach the export")
    check(os.listxattr(mounted) == ["user.kernel-test"], "kernel LISTXATTR returned unexpected keys")
    os.removexattr(mounted, "user.kernel-test")
    check(os.listxattr(backing) == [], "kernel REMOVEXATTR did not reach the export")


if __name__ == "__main__":
    if sys.argv[1] == "delegation":
        check_delegated_mutation(Path(sys.argv[2]))
    elif sys.argv[1] == "value-sizes":
        check_getxattr_value_sizes(Path(sys.argv[2]), inject_fault=True)
    elif sys.argv[1] == "change-info":
        check_xattr_change_ids(Path(sys.argv[2]), int(sys.argv[3]))
    elif sys.argv[1] == "unlinked":
        check_unlinked_xattrs(Path(sys.argv[2]))
    elif sys.argv[1] == "kernel":
        check_kernel(Path(sys.argv[2]), Path(sys.argv[3]))
    else:
        check_raw(int(sys.argv[1]), Path(sys.argv[2]), read_only="--read-only" in sys.argv)
