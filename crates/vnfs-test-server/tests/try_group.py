"""Exercise TRY_GROUP replay, exact reply budgets and recovery ledger updates."""
import json
import os
from pathlib import Path
import sys

import locking
from replay import TAG, Client, GETFH, PUTFH, PUTROOTFH, READ, check, expect_op, opaque, read_words, words

GROUP, VERSION, CLOSE = 129, 0x564E0101, 4
Client.port = int(sys.argv[1])
export = Path(sys.argv[2])
case = sys.argv[3]
if case == "reclaim-mixed":
    # The private reader never reconnects. A different client must wait for
    # the wire owner, but must be admitted as soon as that owner completes.
    other = Client(2, owner=b"fresh-reader")
    locking.open_file(other, status=locking.GRACE)
    wire = Client(2, owner=locking.ORIGINAL, complete=False)
    wire.sequence_flags = 256  # SEQ4_STATUS_RESTART_RECLAIM_NEEDED
    fh = (export.parent / "handle").read_bytes()
    opened = locking.open_file(wire, access=3, deny=2, previous=fh)
    locked = locking.lock(wire, fh, opened, reclaim=True)
    locking.complete(wire)
    locking.open_file(other, status=locking.SHARE_DENIED)
    locking.probe(other, fh, status=locking.DENIED, owner=wire)
    locking.unlock(wire, fh, locked)
    locking.close_file(wire, fh, opened)
    locking.close_file(other, fh, locking.open_file(other))
    sys.exit(0)

client = Client(2, reply_limits=(65536, 32768), max_ops=16) if case == "metadata" else Client(2)
result = client.call(words(PUTROOTFH), words(GETFH))
expect_op(result, PUTROOTFH)
expect_op(result, GETFH)
root = result.read(read_words(result, 1)[0])


def group(name, count=3, version=VERSION):
    return words(GROUP, version) + opaque(root) + opaque(name) + words(count)


def retained(reply, count):
    expect_op(reply, GROUP)
    check(read_words(reply, 4) == (VERSION, 4, 0, 0), "bad group status")
    fh = reply.read(read_words(reply, 1)[0])
    state = reply.read(16)
    check(len(fh) == 56 and reply.read(4) == words(0), "expected retained OPEN")
    check(reply.read(4 + count) == opaque(b"x" * count), "wrong READ payload")
    return words(PUTFH) + opaque(fh), words(CLOSE, 1) + state


if case == "metadata":
    version = 0x564E0102
    get, link = 9, 27

    def meta(name, recipe=get, mask=16):
        return group(name, recipe, version) + (words(1, mask) if recipe == get else b"")

    file = export / "a"
    file.write_bytes(b"old")
    (export / "link").symlink_to("a")
    ledger = export.parent / "state" / "state.json"
    with ledger.open() as original:
        reply = client.call(words(PUTROOTFH), words(32), meta(b"a"), meta(b"none"),
                            meta(b"a", mask=2), meta(b"link", link), group(b"a", 8),
                            words(GETFH), words(31), words(GETFH),
                            before_replay=lambda: file.write_bytes(b"replacement"))
        expect_op(reply, PUTROOTFH)
        expect_op(reply, 32)
        for expected in [(version, 3, 0, get, 1, 16, 8, 0, 3),
                         (version, 2, 2, get),
                         (version, 3, 0, get, 1, 2, 4, 1),
                         (version, 3, 0, link, 1, 0x61000000)]:
            expect_op(reply, GROUP)
            check(read_words(reply, len(expected)) == expected, "bad metadata replay")
        expect_op(reply, GROUP)
        check(read_words(reply, 10) == (VERSION, 4, 0, 0, 0, 0, 0, 0, 0, 1),
              "mixed read group state")
        check(reply.read(8) == opaque(b"old"), "read group lost cached payload")
        for op in (GETFH, 31, GETFH):
            expect_op(reply, op)
            if op == GETFH:
                check(reply.read(len(opaque(root))) == opaque(root), "outer handle changed")
        check(not reply.read(), "unexpected suffix")
        check(os.path.samefile(ledger, original.fileno()), "metadata rewrote ledger")
    for groups, status in [([meta(b"a", 38)], 22), ([meta(b"a")] * 8, 10067)]:
        client.sequence += 1
        reply = client.send(client.request(0, client.sequence, *groups), 2, expected_status=status)
        client.expect_sequence(reply, 0, client.sequence)
        check(reply.read() == words(GROUP, status), "bad metadata run accepted")
    sys.exit(0)


if case in ("seed-groups", "seed-mixed"):
    (export / "file").write_bytes(b"x" * 16)
    reply = client.call(group(b"file", 4), group(b"file", 4))
    retained(reply, 4)
    retained(reply, 4)
    if case == "seed-mixed":
        (export / "data").write_bytes(bytes(64))
        locking.seed(2, export.parent / "handle")
    grants = json.loads((export.parent / "state" / "state.json").read_text())["grants"]
    check(sum(isinstance(g["owner"], dict) for g in grants) == 2, "missing private grants")
    # Leave both grouped reads unfinished across the restart.
    sys.exit(0)


if case == "limits":
    (export / "big").write_bytes(b"x" * 4096)
    # RPC header, COMPOUND header with padded tag, SEQUENCE, then each
    # group uses 8 bytes of status/opcode, 44 fixed bytes and a 56-byte FH.
    available = 4096 - 24 - 8 - len(opaque(TAG)) - 44
    for n, tail in [(1, []), (2, []), (2, [words(PUTROOTFH)])]:
        count = (available - 8 * len(tail)) // n - 108
        groups = [group(b"big", count)] * n
        reply = client.call(*groups, *tail)
        closes = [retained(reply, count) for _ in groups]
        if tail:
            expect_op(reply, PUTROOTFH)
        for close in closes:
            client.call(*close)
        client.sequence += 1
        request = client.request(0, client.sequence, group(b"big", count + 1), *groups[1:], *tail)
        reply = client.send(request, 2, expected_status=10067)
        client.expect_sequence(reply, 0, client.sequence)
        check(reply.read() == words(GROUP, 10067), "oversized run executed a prefix")
    sys.exit(0)


if case == "recovery":
    ledger = export.parent / "state" / "state.json"
    (export / "file").write_bytes(b"x" * 16)
    # Keep the previous inode live so replacement cannot reuse its number.
    with ledger.open() as original:
        client.call(words(GROUP, VERSION, 0, 0, 0))
        client.call(group(b"missing"), group(b"file", 16))
        check(os.path.samefile(ledger, original.fileno()), "stateless groups rewrote the ledger")
    reply = client.call(group(b"file", 4), group(b"file", 4))
    first, second = retained(reply, 4), retained(reply, 4)
    grants = json.loads(ledger.read_text())["grants"]
    check(len(grants) == 2, "both retained OPENs must be saved")
    owners = [g["owner"] for g in grants]
    check(owners[0] != owners[1], "aliases share a private owner")
    check(all(len(json.dumps(owner)) < 64 for owner in owners), "oversized private owner")
    with ledger.open() as original:
        client.call(group(b"missing"), group(b"file", 16))
        check(os.path.samefile(ledger, original.fileno()), "unchanged grant was rewritten")
    # A rejected suffix must not discard earlier CLOSEs or OPENs.
    for prefix, expected in [(first, 1), ([group(b"file", 4)], 2)]:
        client.sequence += 1
        request = client.request(0, client.sequence, *prefix, group(b"../invalid"))
        reply = client.send(request, len(prefix) + 2, expected_status=22)
        client.expect_sequence(reply, 0, client.sequence)
        if expected == 2:
            third = retained(reply, 4)
        check(len(json.loads(ledger.read_text())["grants"]) == expected, "lost prefix")
    client.call(*second, *third)
    check(not json.loads(ledger.read_text())["grants"], "CLOSE left a grant")
    sys.exit(0)


check(case == "replay", "unknown wire test")


def replace():
    (export / "a").rename(export / "old")
    (export / "a").write_bytes(b"replacement")


(export / "a").write_bytes(b"original")
reply = client.call(words(PUTROOTFH), group(b"a"), words(GETFH), before_replay=replace)
expect_op(reply, PUTROOTFH)
expect_op(reply, GROUP)
check(read_words(reply, 4) == (VERSION, 4, 0, 0), "bad completion")
fh = reply.read(read_words(reply, 1)[0])
state = reply.read(16)
check(reply.read(12) == words(0) + opaque(b"ori"), "replay reopened the name")
expect_op(reply, GETFH)
check(reply.read() == opaque(root), "group overwrote outer current handle")
request = client.request(0, client.sequence, words(PUTROOTFH), group(b"a"), words(GETFH))
duplicate = client.send(request, 4)
check(duplicate.getvalue()[4:] == reply.getvalue()[4:], "cached state or payload changed")

reply = client.call(words(PUTFH) + opaque(fh), words(READ) + state + words(0, 3, 64),
                    words(CLOSE, 1) + state)
expect_op(reply, PUTFH)
expect_op(reply, READ)
check(reply.read(16) == words(1) + opaque(b"ginal"), "continuation changed objects")
expect_op(reply, CLOSE)

for bad, status in [(group(b"a", version=1), 10004), (group(b"a", 0), 22),
                    (group(b"../a"), 22), (group(b"a//b"), 22),
                    (group(b"a", 8192), 10067), (group(b"a/" * 29 + b"a"), 22)]:
    client.sequence += 1
    request = client.request(0, client.sequence, bad, words(PUTROOTFH))
    reply = client.send(request, 2, expected_status=status)
    client.expect_sequence(reply, 0, client.sequence)
    check(reply.read() == words(GROUP, status), "unexpected outer failure")

# Individually legal counts exceed the 4096-byte slot together. The first
# group must fail before executing either OPEN, even on this short file.
client.sequence += 1
request = client.request(0, client.sequence, group(b"a", 2048), group(b"a", 2048))
reply = client.send(request, 2, expected_status=10067)
client.expect_sequence(reply, 0, client.sequence)
check(reply.read() == words(GROUP, 10067), "accepted an oversized group run")

# An uncached group may not allocate state.
client.sequence += 1
sequence = words(53) + client.session + words(client.sequence, 0, 0, 0)
reply = client.send(client.compound(sequence, group(b"a")), 2, expected_status=22)
client.expect_sequence(reply, 0, client.sequence)
check(reply.read() == words(GROUP, 22), "uncached group accepted")
