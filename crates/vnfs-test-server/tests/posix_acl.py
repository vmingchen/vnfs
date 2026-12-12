"""Exercise ACL attributes over NFSv4 RPC against a Linux export."""

from io import BytesIO
from itertools import count
import os
from pathlib import Path
import struct
import sys

from legacy import LegacyClient, SETCLIENTID_CONFIRM
from offload import read_opaque
from protocol import ACLSUPPORT, ATTRNOTSUPP, BADXDR, CREATE, EXIST, GETATTR, INVAL, IO
from protocol import NF4DIR, NF4FIFO, NF4LNK, NVERIFY, READDIR, ROFS, SAME, SETATTR
from protocol import SUPPATTR_EXCLCREAT, SUPPORTED_ATTRS, VERIFY, bitmap, compound, rejected
from replay import Client, LOOKUP, OPEN, PUTROOTFH, check, expect_op, opaque, read_words, words

ACL = 12
UNDEFINED_ID = 0xffffffff
READ_ACL = 0x20000
SYNCHRONIZE = 0x100000
READ_DATA, EXECUTE, DELETE_CHILD = 1, 0x20, 0x40
INHERIT, IDENTIFIER_GROUP = 0xb, 0x40
ALLOWED = 0


def store_acl(path, suffix, entries):
    payload = struct.pack("<I", 2)
    payload += b"".join(struct.pack("<HHI", *entry) for entry in entries)
    os.setxattr(path, "system.posix_acl_" + suffix, payload)


def setup(export):
    plain = export / "acl-plain"
    plain.touch()
    plain.chmod(0o754)
    directory = export / "acl-directory"
    directory.mkdir(exist_ok=True)
    entries = [(1, 7, UNDEFINED_ID), (2, 5, 12345), (4, 6, UNDEFINED_ID),
               (8, 7, 23456), (16, 4, UNDEFINED_ID), (32, 1, UNDEFINED_ID)]
    store_acl(directory, "access", entries)
    store_acl(directory, "default", entries)
    link = export / "acl-link"
    link.unlink(missing_ok=True)
    link.symlink_to(plain.name)


def get(client, name, attributes, status=0):
    reply = compound(client, words(PUTROOTFH), words(LOOKUP) + opaque(name),
                     words(GETATTR) + bitmap(*attributes), status=status)
    expect_op(reply, PUTROOTFH)
    expect_op(reply, LOOKUP)
    if status:
        check(reply.read() == words(GETATTR, status), "incorrect failed ACL GETATTR result")
        return None
    expect_op(reply, GETATTR)
    mask = bitmap(*attributes)
    check(reply.read(len(mask)) == mask, "ACL reply omitted requested attributes")
    payload = read_opaque(reply)
    check(reply.read() == b"", "unexpected GETATTR fields")
    return payload


def entries(stream):
    count, = read_words(stream, 1)
    return [(*read_words(stream, 3), read_opaque(stream)) for _ in range(count)]


def directory_acl(client, expected):
    args = struct.pack("!Q8sII", 0, bytes(8), 4096, 8192) + bitmap(ACL, ACLSUPPORT)
    reply = compound(client, words(PUTROOTFH), words(READDIR) + args)
    expect_op(reply, PUTROOTFH)
    expect_op(reply, READDIR)
    check(len(reply.read(8)) == 8, "missing cookie verifier")
    mask = bitmap(ACL, ACLSUPPORT)
    found = {}
    while read_words(reply, 1) == (1,):
        reply.read(8)
        name = read_opaque(reply)
        check(reply.read(len(mask)) == mask, "READDIR entry omitted ACL attributes")
        found[name] = read_opaque(reply)
    check(reply.read() == words(1), "ACL listing should fit in one reply")
    check(found.get(b"acl-directory") == expected, "READDIR and GETATTR encoded different ACLs")


def exercise(client, mapped):
    if mapped:
        get(client, b"acl-directory", (ACL, ACLSUPPORT), status=IO)
    payload = get(client, b"acl-directory", (SUPPORTED_ATTRS, ACL, ACLSUPPORT))
    stream = BytesIO(payload)
    count, = read_words(stream, 1)
    masks = read_words(stream, count)
    check(bool(masks[0] & (1 << ACL)) == mapped, "wrong advertised ACL capability")
    start = stream.tell()
    aces = entries(stream)
    acl = payload[start:stream.tell()]
    support = words(3 if mapped else 1)
    check(stream.read() == support, "incorrect ACLSUPPORT")
    if mapped:
        allows = {(flags, who): mask for kind, flags, mask, who in aces if kind == ALLOWED}
        for flags in (0, INHERIT):
            check(any(kind == 1 and ace_flags == flags and who == b"12345" and mask & EXECUTE
                      for kind, ace_flags, mask, who in aces),
                  "masked execute permission leaked through EVERYONE@")
            group_allow = next(i for i, (kind, bits, _, who) in enumerate(aces)
                               if kind == ALLOWED and bits == (flags | IDENTIFIER_GROUP) and who == b"23456")
            group_deny = next(i for i, (kind, bits, _, who) in enumerate(aces)
                              if kind == 1 and bits == flags and who == b"GROUP@")
            check(group_allow < group_deny, "group deny preceded a matching group allow")
            user = allows[flags, b"12345"]
            group = allows[flags | IDENTIFIER_GROUP, b"23456"]
            check(user & (READ_DATA | EXECUTE | SYNCHRONIZE) == READ_DATA | SYNCHRONIZE,
                  "numeric user did not honor the POSIX mask")
            check(group & (READ_DATA | EXECUTE | DELETE_CHILD) == READ_DATA,
                  "numeric group did not honor the POSIX directory mapping")
    else:
        expected = [(1, 0, 0, b"OWNER@"), (0, 0, 0xe01a7, b"OWNER@"),
                    (1, 0, 6, b"GROUP@"), (0, 0, 0x200a1, b"GROUP@"),
                    (1, 0, 0x26, b"EVERYONE@"), (0, 0, 0x20081, b"EVERYONE@")]
        plain = BytesIO(get(client, b"acl-plain", (ACL,)))
        check(entries(plain) == expected and plain.read() == b"", "incorrect mode-derived ACL")
        check(len(aces) == 6 and all(flags == 0 for _, flags, _, _ in aces),
              "mode-derived ACL unexpectedly represented a POSIX default ACL")
        check(all(mask & READ_ACL for kind, _, mask, _ in aces if kind == ALLOWED),
              "mode-derived ACL omitted READ_ACL")
    directory_acl(client, acl + support)
    for operation, mapped_status in ((VERIFY, 0), (NVERIFY, SAME)):
        request = words(operation) + bitmap(ACL) + opaque(acl)
        status = mapped_status if mapped else ATTRNOTSUPP
        reply = compound(client, words(PUTROOTFH), words(LOOKUP) + opaque(b"acl-directory"),
                         request, status=status)
        expect_op(reply, PUTROOTFH)
        expect_op(reply, LOOKUP)
        check(reply.read() == words(operation, status), "unexpected ACL comparison result")


BASE_ACES = [(0, 0, 3, b"OWNER@"), (0, 0, 1, b"GROUP@"), (0, 0, 0, b"EVERYONE@")]
NAMED_ACES = [(0, 0, 3, b"12345"), (0, IDENTIFIER_GROUP, 1, b"23456")]
NAMED_XATTR = [
    (1, 6, UNDEFINED_ID), (2, 6, 12345), (4, 4, UNDEFINED_ID),
    (8, 4, 23456), (16, 6, UNDEFINED_ID), (32, 0, UNDEFINED_ID),
]


def acl_payload(aces):
    return words(len(aces)) + b"".join(words(kind, flags, mask) + opaque(who)
                                      for kind, flags, mask, who in aces)


def set_args(aces, mode=None, size=None):
    attributes = [ACL]
    payload = acl_payload(aces)
    if mode is not None:
        attributes.append(33)
        payload += words(mode)
    if size is not None:
        attributes.append(4)
        payload = struct.pack("!Q", size) + payload
    return words(SETATTR) + bytes(16) + bitmap(*attributes) + opaque(payload)


def set_acl(client, path, request, wanted, status=0):
    reply = compound(client, words(PUTROOTFH), words(LOOKUP) + opaque(os.fsencode(path.name)),
                     request, status=status)
    expect_op(reply, PUTROOTFH)
    expect_op(reply, LOOKUP)
    check(reply.read() == words(SETATTR, status) + wanted, "unexpected SETATTR ACL result")


def disk_acl(path, suffix):
    raw = os.getxattr(path, "system.posix_acl_" + suffix)
    check(raw[:4] == struct.pack("<I", 2), "invalid Linux ACL version")
    return list(struct.iter_unpack("<HHI", raw[4:]))


def write_acl(client, export):
    file = export / "acl-change-file"
    file.unlink(missing_ok=True)
    file.write_bytes(b"payload")
    file.chmod(0o755)
    before = file.stat()
    acl = BASE_ACES + NAMED_ACES
    request = set_args(acl, mode=0o751, size=11)
    set_acl(client, file, request, words(0), status=IO)
    after = file.stat()
    check(after.st_mode == before.st_mode and after.st_size == before.st_size
          and after.st_ctime_ns == before.st_ctime_ns, "faulted ACL write changed the backing file")
    set_acl(client, file, request, bitmap(4, ACL, 33))
    check(file.stat().st_size == 11 and file.stat().st_mode & 0o777 == 0o660,
          "ACL and mode did not apply in Ganesha order")
    check(disk_acl(file, "access") == NAMED_XATTR, "incorrect backing access ACL")
    set_acl(client, file, set_args([]), bitmap(ACL))
    check(disk_acl(file, "access") == NAMED_XATTR, "empty ACL changed the backing ACL")

    directory = export / "acl-change-directory"
    directory.mkdir(exist_ok=True)
    directory.chmod(0o755)
    effective = [(0, 0, 0x23, b"OWNER@"), *acl[1:]]
    inherited = [(kind, flags | INHERIT, mask, who) for kind, flags, mask, who in acl]
    set_acl(client, directory, set_args(effective + inherited), bitmap(ACL))
    check(disk_acl(directory, "default") == NAMED_XATTR, "incorrect backing default ACL")
    set_acl(client, directory, set_args(effective), bitmap(ACL))
    check(disk_acl(directory, "default") == NAMED_XATTR, "access-only SETATTR changed the default ACL")
    child = directory / "inherited"
    child.unlink(missing_ok=True)
    child.touch()
    check(disk_acl(child, "access") == NAMED_XATTR, "new file did not inherit the directory ACL")

    everyone = (0, 0, READ_DATA, b"EVERYONE@")
    set_acl(client, file, set_args([everyone]), bitmap(ACL))
    check(file.stat().st_mode & 0o777 == 0o444, "EVERYONE@ omitted the owner or owning group")
    deny = (1, 0, READ_DATA, b"12345")
    allow = (0, 0, 3, b"12345")
    for aces, expected in [
        ([deny, everyone, allow], 2),
        ([everyone, deny, allow], 6),
        ([allow, deny, everyone], 6),
        ([(0, 0, 2, b"12345"), deny, everyone], 2),
    ]:
        set_acl(client, file, set_args(aces), bitmap(ACL))
        check((2, expected, 12345) in disk_acl(file, "access"), "SETATTR lost the ACE ordering")

    original = disk_acl(file, "access")
    for request, status in [
        (set_args([(0, 0, 1, b"not-numeric")], size=21), BADXDR),
        (set_args([(2, 0, 1, b"12345")], size=22), ATTRNOTSUPP),
        (set_args([(3, 0, 1, b"12345")], size=22), ATTRNOTSUPP),
        (set_args([(4, 0, 1, b"12345")], size=22), ATTRNOTSUPP),
        (words(SETATTR) + bytes(16) + bitmap(ACL) + opaque(words(1)), BADXDR),
    ]:
        set_acl(client, file, request, words(0), status=status)
        check(disk_acl(file, "access") == original and file.stat().st_size == 11,
              "invalid ACL changed the backing file")

    link = export / "acl-change-link"
    link.unlink(missing_ok=True)
    link.symlink_to(file.name)
    set_acl(client, link, set_args(acl), words(0), status=INVAL)
    check(disk_acl(file, "access") == original, "symlink ACL write changed its target")


def create_acl(client, export):
    minor = client.minor
    root = words(PUTROOTFH)
    acl = BASE_ACES + NAMED_ACES
    effective = [(0, 0, 0x23, b"OWNER@"), *acl[1:]]
    inherited = [(kind, flags | INHERIT, mask, who) for kind, flags, mask, who in acl]
    access = bitmap(ACL) + opaque(acl_payload(acl))
    inherited_attrs = bitmap(ACL) + opaque(acl_payload(effective + inherited))
    directory_name = f"acl-created-directory-{minor}".encode()
    directory = export / os.fsdecode(directory_name)
    request = words(CREATE, NF4DIR) + opaque(directory_name) + inherited_attrs
    rejected(client, request, IO)
    check(not directory.exists(), "failed CREATE left a directory")
    reply = compound(client, root, request)
    expect_op(reply, PUTROOTFH)
    expect_op(reply, CREATE)
    check(len(reply.read(20)) == 20 and reply.read() == bitmap(ACL), "CREATE omitted its ACL attrset")
    check(disk_acl(directory, "default") == NAMED_XATTR, "CREATE lost the default ACL")
    access_entries = [(1, 7, UNDEFINED_ID), *NAMED_XATTR[1:]]
    check(disk_acl(directory, "access") == access_entries, "CREATE lost the directory access ACL")

    fifo = f"acl-created-fifo-{minor}".encode()
    reply = compound(client, root, words(CREATE, NF4FIFO) + opaque(fifo) + access)
    expect_op(reply, PUTROOTFH)
    expect_op(reply, CREATE)
    check(len(reply.read(20)) == 20 and reply.read() == bitmap(ACL), "FIFO CREATE omitted its ACL attrset")
    check(disk_acl(export / os.fsdecode(fifo), "access") == NAMED_XATTR, "CREATE lost the FIFO ACL")

    link = f"acl-created-link-{minor}".encode()
    rejected(client, words(CREATE, NF4LNK) + opaque(b"data") + opaque(link) + access, INVAL)
    check(not (export / os.fsdecode(link)).is_symlink(), "failed ACL CREATE left a symlink")
    if minor == 0:
        identity = client.setclientid(owner=b"acl-create-open")
        expect_op(client.call(words(SETCLIENTID_CONFIRM) + identity), SETCLIENTID_CONFIRM)
        client_id = identity[:8]
    else:
        client_id = client.client_id
        caps = BytesIO(get(client, b"data", (SUPPATTR_EXCLCREAT,)))
        length, = read_words(caps, 1)
        check(read_words(caps, length)[0] & (1 << ACL), "exclusive create did not advertise ACLs")

    owners = count()

    def open_create(name, method, attributes=access, verifier=b"aclwire0"):
        owner = f"acl-creation-{next(owners)}".encode()
        extra = verifier if method == 3 else b""
        return (words(OPEN, 0, 3, 0) + client_id + opaque(owner)
                + words(1, method) + extra + attributes + words(0) + opaque(name.encode()))

    def open_result(reply, attrs):
        expect_op(reply, PUTROOTFH)
        expect_op(reply, OPEN)
        check(len(reply.read(40)) == 40, "truncated OPEN result")
        check(reply.read() == attrs + words(0), "OPEN returned the wrong ACL attrset")

    for method in ((0, 1, 3) if minor else (0, 1)):
        name = f"acl-created-open-{minor}-{method}"
        path = export / name
        if method == 0:
            rejected(client, open_create(name, method), IO)
            check(not path.exists(), "failed ACL OPEN left a file")
            if minor:
                def change_after_open():
                    check(disk_acl(path, "access") == NAMED_XATTR, "OPEN did not apply its ACL")
                    path.chmod(0o640)
                reply = client.call(root, open_create(name, method), before_replay=change_after_open)
                open_result(reply, bitmap(ACL))
                check(path.stat().st_mode & 0o777 == 0o640, "replayed OPEN restored the original ACL")
                path.chmod(0o660)
            else:
                open_result(compound(client, root, open_create(name, method)), bitmap(ACL))
        else:
            open_result(compound(client, root, open_create(name, method)), bitmap(ACL))
        check(disk_acl(path, "access") == NAMED_XATTR, "OPEN did not apply its ACL")

        if method in (0, 3):
            different = bitmap(ACL) + opaque(acl_payload([(0, 0, 1, b"OWNER@")]))
            open_result(compound(client, root, open_create(name, method, different)),
                        bitmap(ACL) if method == 3 else words(0))
            check(disk_acl(path, "access") == NAMED_XATTR, "OPEN reapplied ACL to an existing file")
        if method == 3:
            rejected(client, open_create(name, method, verifier=b"aclwire1"), EXIST)

    name = f"acl-created-invalid-{minor}"
    malformed = bitmap(ACL) + opaque(words(1))
    rejected(client, open_create(name, 1, malformed), BADXDR)
    check(not (export / name).exists(), "malformed ACL OPEN left a file")


if __name__ == "__main__":
    minor = int(sys.argv[1])
    export = Path(sys.argv[2])
    phase = sys.argv[3]
    client = Client(minor, owner=("posix-acl-" + phase).encode()) if minor else LegacyClient(auth_sys=True)
    if phase == "create":
        create_acl(client, export)
    elif phase == "write":
        write_acl(client, export)
    elif phase == "unsupported":
        set_acl(client, export / "data", set_args(BASE_ACES), words(0), status=ATTRNOTSUPP)
    else:
        setup(export)
        exercise(client, phase == "mapped")
        if phase == "mapped":
            set_acl(client, export / "data", set_args(BASE_ACES), words(0), status=ROFS)
