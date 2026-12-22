"""Observe successful AUTH_SYS session setup and teardown in a short scaling drill.

Use a dedicated writable test export. The local proxy counts successful replies
and adds latency, so run the direct soak separately for performance evidence.
"""

import argparse
import json
import subprocess
import sys
from pathlib import Path

from nfs_outcome_fixture import NfsOutcomeProxy, operation_offset, padded, word, words

CREATE_SESSION, DESTROY_SESSION = 43, 44


class Sessions(NfsOutcomeProxy):
    def __init__(self, upstream):
        self.active = set()
        self.created = self.peak = 0
        super().__init__(upstream)

    def observe_reply(self, request, reply):
        # This client sends each of these operations in its own COMPOUND.
        if word(request, 20) != 1:
            return
        start = operation_offset(request)
        operation = word(request, start)
        if operation not in (CREATE_SESSION, DESTROY_SESSION):
            return
        if reply[:28] != request[:4] + words(1, 0, 0, 0, 0, 0):
            raise ValueError("session RPC failed")
        at = 32 + padded(word(reply, 28))
        if reply[at : at + 12] != words(1, operation, 0):
            raise ValueError("unexpected session reply")
        with self.lock:
            if operation == CREATE_SESSION:
                session = reply[at + 12 : at + 28]
                if len(session) != 16 or session in self.active:
                    raise ValueError("invalid or duplicate session")
                self.active.add(session)
                self.created += 1
                self.peak = max(self.peak, len(self.active))
            else:
                self.active.remove(request[start + 4 : start + 20])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server", required=True, help="test host:port")
    parser.add_argument(
        "--limit", type=int, required=True, help="reserved session budget"
    )
    parser.add_argument("--workers", type=int, required=True)
    parser.add_argument("--pool", type=int, required=True)
    parser.add_argument("--minor", type=int, choices=(1, 2), required=True)
    for budget in ("rss-mib", "growth-mib", "p99-ms"):
        parser.add_argument("--" + budget, type=int, required=True)
    parser.add_argument("--retained-threads", type=int, default=0)
    args = parser.parse_args()
    if (
        not __debug__
        or min(args.workers, args.pool) < 1
        or args.workers * (args.pool + 1) > args.limit
    ):
        parser.error(
            "enable assertions and reserve one extra reconnect session per worker"
        )
    host, port = args.server.rsplit(":", 1)
    proxy = Sessions((host.strip("[]"), int(port)))
    try:
        subprocess.run(
            [
                sys.executable,
                str(Path(__file__).with_name("nfs4fs-soak.py")),
                "--server",
                proxy.endpoint,
                "--workers",
                str(args.workers),
                "--pool",
                str(args.pool),
                "--seconds",
                "10",
                "--interval",
                "5",
                "--minor",
                str(args.minor),
                "--rss-mib",
                str(args.rss_mib),
                "--growth-mib",
                str(args.growth_mib),
                "--p99-ms",
                str(args.p99_ms),
                "--retained-threads",
                str(args.retained_threads),
            ],
            check=True,
        )
    finally:
        proxy.close()
    print(
        json.dumps(
            dict(
                phase="sessions",
                created=proxy.created,
                peak=proxy.peak,
                remaining=len(proxy.active),
                limit=args.limit,
            )
        )
    )
    # Each worker warms one connection, opens the pool, then replaces
    # every slot in each of two measured intervals.
    if proxy.created != args.workers * (1 + 3 * args.pool):
        raise SystemExit("incomplete session creation or unexpected reconnects")
    if proxy.active or not (args.workers * args.pool < proxy.peak <= args.limit):
        raise SystemExit("unexpected session peak or outstanding session")


if __name__ == "__main__":
    main()
