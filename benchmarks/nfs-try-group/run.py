"""Run paired whole-file or metadata calls against a private test export, optionally delaying each RPC."""
import argparse
import math
import os
from pathlib import Path
import random
import socket
import socketserver
import struct
import subprocess
import sys
import tempfile
import threading
import time


def record(stream):
    data = bytearray()
    while True:
        marker = stream.read(4)
        if not marker and not data:
            return None
        if len(marker) != 4:
            raise EOFError("truncated RPC fragment marker")
        size, = struct.unpack("!I", marker)
        length = size & 0x7fffffff
        fragment = stream.read(length)
        if len(fragment) != length:
            raise EOFError("truncated RPC fragment body")
        data.extend(marker)
        data.extend(fragment)
        if size >> 31:
            return data


class Relay(socketserver.StreamRequestHandler):
    def handle(self):
        with socket.create_connection(self.server.target) as peer, peer.makefile("rb") as replies:
            for sock in (peer, self.request):
                sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            while request := record(self.rfile):
                # Long sleeps can overshoot by tens of milliseconds on an
                # idle VM. Wake in short intervals against one absolute deadline.
                deadline = time.monotonic() + self.server.delay
                while (remaining := deadline - time.monotonic()) > 0:
                    time.sleep(min(remaining, 0.001))
                peer.sendall(request)
                reply = record(replies)
                if reply is None:
                    raise EOFError("server closed before RPC reply")
                self.request.sendall(reply)


def run(args, misses, directory):
    mask = ["0"] * misses + ["1"] * (args.paths - misses)
    if args.pattern == "random":
        random.Random(args.seed).shuffle(mask)
    elif args.pattern == "last":
        mask.reverse()
    elif args.pattern == "alternating":
        assert misses * 2 == args.paths
        mask = list("01" * misses)
    parent = directory.joinpath(*(["d"] * (args.depth - 1)))
    parent.mkdir(parents=True, exist_ok=True)
    for i, bit in enumerate(mask):
        if bit == "1":
            (parent / f"file-{i}").write_bytes(bytes([i % 256]) * args.size)
    options = ["--try-group"]
    if args.state_dir:
        state = directory.parent / "state"
        state.mkdir(mode=0o700)
        options.extend(["--state-dir", state])
    server = subprocess.Popen([args.bin / "vnfs-test-server", *options, directory,
                               "127.0.0.1:0"], stdout=subprocess.PIPE, text=True)
    relay = None
    try:
        host = server.stdout.readline().strip().split()[1]
        if args.delay:
            relay = socketserver.ThreadingTCPServer(("127.0.0.1", 0), Relay)
            relay.target = ("127.0.0.1", int(host.split(":")[1]))
            relay.delay = args.delay / 1000
            threading.Thread(target=relay.serve_forever, daemon=True).start()
            host = "127.0.0.1:" + str(relay.server_address[1])
        print(f"{misses} misses", file=sys.stderr)
        rows = subprocess.check_output([args.bin / "examples/try_group", host, str(args.size),
                                        str(args.samples), "".join(mask), args.mode, str(args.depth), str(server.pid)], text=True,
                                       env=dict(os.environ, VNFS_STATS="1"))
        for row in rows.splitlines():
            print(args.paths, misses, args.size, args.pattern, args.seed, args.delay, int(args.state_dir), row, args.mode, args.depth, sep=",")
        sys.stdout.flush()
    finally:
        server.terminate()
        server.wait()
        if relay:
            relay.shutdown()
            relay.server_close()


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--mode", choices=["read", "type", "size", "stat", "full"], default="read")
    parser.add_argument("--depth", type=int, choices=range(1, 30), default=1)
    parser.add_argument("--paths", type=int, default=128)
    parser.add_argument("--size", type=int, default=4096)
    parser.add_argument("--seed", type=int, default=63)
    parser.add_argument("--state-dir", action="store_true",
                        help="enable a private, fresh server recovery ledger for each case")
    parser.add_argument("--delay", type=float, default=0)
    parser.add_argument("--samples", type=int, default=30)
    parser.add_argument("--percent", type=int, nargs="+", default=[0, 1, 10, 50, 90, 100])
    parser.add_argument("--pattern", choices=["random", "first", "last", "alternating"], default="random")
    parser.add_argument("--bin", type=Path, default=Path("target/release"))
    args = parser.parse_args()
    if args.paths < 1 or args.samples < 1 or args.size < 0 or not math.isfinite(args.delay) or args.delay < 0:
        parser.error("positive paths and samples, nonnegative size and finite nonnegative delay required")
    if any(p < 0 or p > 100 for p in args.percent):
        parser.error("expected percentages between 0 and 100")
    counts = dict.fromkeys(round(args.paths * p / 100) for p in args.percent)
    if args.pattern == "alternating" and any(n * 2 != args.paths for n in counts):
        parser.error("alternating requires even paths and --percent 50")
    print("paths,missing,size,pattern,seed,delay_ms,state_dir,pair,arm,ns,calls,ops,request_bytes,client_cpu_ns,server_cpu_ns,tcp_bytes,mode,depth")
    for count in counts:
        with tempfile.TemporaryDirectory(dir="/tmp", prefix="vnfs-try-") as tmp:
            export = Path(tmp) / "export"
            export.mkdir()
            run(args, count, export)
