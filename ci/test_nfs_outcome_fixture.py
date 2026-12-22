"""Server-independent checks of the shared fault fixture's wire transformations."""

import socket
import subprocess
import sys
from pathlib import Path
import unittest

from nfs_outcome_fixture import (
    COMMIT,
    COPY,
    GETFH,
    LOOKUP,
    PUTROOTFH,
    REMOVE,
    RENAME,
    RESTOREFH,
    SAVEFH,
    NOSPC,
    PUTFH,
    SEQUENCE,
    UNCACHED,
    WRITE,
    alter_result,
    fault_action,
    failure_reply,
    operation_offset,
    operations,
    receive,
    shorten,
    word,
    words,
)


class ConsumerStartupTests(unittest.TestCase):
    def test_missing_consumer_exits_without_leaking_proxy_thread(self):
        child = subprocess.Popen(
            [
                sys.executable,
                str(Path(__file__).with_name("test-io-outcomes.py")),
                "--adapter",
                "rust",
                "--consumer",
                "/definitely-missing-vfsi-consumer",
                "--minor",
                "1",
            ],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            _, errors = child.communicate(timeout=3)
        except subprocess.TimeoutExpired:
            child.kill()
            child.communicate()
            self.fail("missing consumer left the proxy thread running")
        self.assertNotEqual(child.returncode, 0)
        self.assertIn("FileNotFoundError", errors)


def request():
    def write(offset, data):
        return words(WRITE) + bytes(16) + words(0, offset, 2, len(data)) + data

    # Nonempty COMPOUND tag and credentials test alignment at both envelopes.
    header = words(42, 0, 2, 100003, 4, 1, 1, 4) + b"auth" + words(0, 0)
    sequence = words(SEQUENCE) + bytes(range(16)) + words(7, 0, 0, 1)
    putfh = words(PUTFH, 4) + b"file"
    return (
        header
        + words(1)
        + b"t\0\0\0"
        + words(1, 5)
        + sequence
        + putfh
        + write(0, b"abcdefgh")
        + putfh
        + write(8, b"ijklmnop")
    )


def compound(ops, results):
    original = request()
    start = operation_offset(original)
    sequence = original[start : start + 36]
    call = original[: start - 4] + words(1 + len(ops)) + sequence + b"".join(ops)
    reply = (
        words(42, 1, 0, 0, 0, 0, 0, 1)
        + b"t\0\0\0"
        + words(1 + len(results))
        + words(SEQUENCE, 0)
        + sequence[4:28]
        + bytes(12)
        + b"".join(results)
    )
    return call, reply


class WireFixtureTests(unittest.TestCase):
    def test_transport_stops_and_uncached_continuation_use_distinct_actions(self):
        for mode, expected in {
            "lost": ["lost", None, None],
            "later": ["lost", None, None],
            "uncached": ["uncached", None, None],
            "uncached-later": ["uncached", None, None],
            "short": ["short", None, None],
            "prefix": ["short", "failed", None],
        }.items():
            with self.subTest(mode=mode):
                self.assertEqual([fault_action(mode, n) for n in (1, 2, 3)], expected)

    def test_shortening_preserves_auth_sequence_and_other_writes(self):
        original = request()
        for limit, expected in [(0, 0), (3, 3), (100, 8)]:
            with self.subTest(limit=limit):
                changed = shorten(original, limit)
                before, after = operations(original), operations(changed)
                self.assertEqual(
                    [op[0] for op in after], [SEQUENCE, PUTFH, WRITE, PUTFH, WRITE]
                )
                self.assertEqual(original[: before[2][1]], changed[: after[2][1]])
                self.assertEqual(word(changed, after[2][1] + 32), expected)
                self.assertEqual(
                    changed[after[2][1] + 36 : after[2][1] + 36 + expected],
                    b"abcdefgh"[:expected],
                )
                self.assertEqual(original[before[3][1] :], changed[after[3][1] :])
                self.assertEqual(word(changed, operation_offset(changed) - 4), 5)

    def test_failure_replies_keep_xid_and_sequence_identity(self):
        original = request()
        for status, count, opcode in [(UNCACHED, 2, PUTFH), (NOSPC, 3, WRITE)]:
            with self.subTest(status=status):
                reply = failure_reply(original, status)
                self.assertEqual(word(reply, 0), 42)
                self.assertEqual(reply[4:24], words(1, 0, 0, 0, 0))
                self.assertEqual(reply[24:36], words(status, 0, count))
                start = operations(original)[0][1]
                self.assertEqual(reply[44:68], original[start + 4 : start + 28])
                self.assertEqual(reply[-8:], words(opcode, status))

    def test_success_requires_every_mutation_in_the_reply(self):
        ops = [
            words(PUTROOTFH),
            words(LOOKUP, 3) + b"dir\0",
            words(SAVEFH),
            words(RENAME, 1) + b"a\0\0\0" + words(2) + b"bb\0\0",
            words(RESTOREFH),
            words(REMOVE, 2) + b"bb\0\0",
        ]
        results = [words(code, 0) for code in (PUTROOTFH, LOOKUP, SAVEFH)]
        results += [
            words(RENAME, 0) + bytes(40),
            words(RESTOREFH, 0),
            words(REMOVE, 0) + bytes(20),
        ]
        call, reply = compound(ops, results)
        self.assertEqual(alter_result(call, reply, "lost"), reply)
        for invalid in (
            words(0) + reply[4:],
            reply[:24] + words(NOSPC) + reply[28:],
            compound(ops, results[:-1])[1],
            reply[:-28] + words(REMOVE, NOSPC),
            reply[:-1],
        ):
            with self.assertRaises(ValueError):
                alter_result(call, invalid, "lost")

    def test_lost_write_allows_a_real_server_prefix(self):
        original = request()
        _, start, end = operations(original)[2]
        for count in (0, 4, 8, 9):
            result = words(WRITE, 0, count, 2) + b"verifier"
            call, reply = compound([original[start:end]], [result])
            if count in (4, 8):
                self.assertEqual(alter_result(call, reply, "lost"), reply)
            else:
                with self.assertRaises(ValueError):
                    alter_result(call, reply, "lost")

    def test_stability_faults_require_valid_server_results(self):
        original = request()
        _, start, end = operations(original)[2]
        for stability in (0, 1, 3):
            result = words(WRITE, 0, 8, stability) + b"verifier"
            call, reply = compound([original[start:end]], [result])
            with self.assertRaisesRegex(ValueError, "WRITE stability"):
                alter_result(call, reply, "unstable")

        copy = words(COPY) + bytes(48) + words(0, 16, 1, 1, 0)
        for stability in (0, 1, 3):
            result = words(COPY, 0, 0, 0, 16, stability) + b"verifier" + words(1, 1)
            call, reply = compound([copy], [result])
            if stability == 3:
                with self.assertRaisesRegex(ValueError, "COPY stability"):
                    alter_result(call, reply, "unstable")
            else:
                self.assertEqual(word(alter_result(call, reply, "unstable"), -20), 0)

    def test_durability_faults_change_only_the_target_field(self):
        verifier = b"verifier"
        copy = words(COPY) + bytes(48) + words(0, 16, 1, 1, 0)
        result = words(COPY, 0, 0, 0, 16, 2) + verifier + words(1, 1)
        call, reply = compound([copy], [result])
        self.assertEqual(
            alter_result(call, reply, "unstable"),
            reply[:-20] + words(0) + verifier + words(1, 1),
        )
        call, reply = compound([words(COMMIT, 0, 0, 16)], [words(COMMIT, 0) + verifier])
        self.assertEqual(
            alter_result(call, reply, "verifier"), reply[:-8] + b"werifier"
        )

    def test_fragmented_records_are_reassembled(self):
        sender, receiver = socket.socketpair()
        with sender, receiver:
            sender.sendall(words(2) + b"ab" + words(0x80000001) + b"c")
            self.assertEqual(receive(receiver), b"abc")

    def test_oversized_and_truncated_records_fail_closed(self):
        sender, receiver = socket.socketpair()
        with sender, receiver:
            sender.sendall(words(0xFFFFFFFF))
            with self.assertRaises(ValueError):
                receive(receiver)
        sender, receiver = socket.socketpair()
        with sender, receiver:
            sender.sendall(words(0x80000004) + b"ab")
            sender.shutdown(socket.SHUT_WR)
            with self.assertRaises(EOFError):
                receive(receiver)

    def test_unsupported_operations_are_not_rewritten(self):
        original = request()
        at = operations(original)[2][1]
        changed = original[:at] + words(GETFH, 999) + original[at:]
        with self.assertRaises(AssertionError):
            shorten(changed, 4)


if __name__ == "__main__":
    unittest.main()
