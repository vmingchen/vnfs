"""Check the Linux reader launcher and endurance worker."""

import json
import os
import subprocess
import sys
from pathlib import Path


def thp_enabled():
    return int(
        next(
            line.split()[1]
            for line in Path("/proc/self/status").read_text().splitlines()
            if line.startswith("THP_enabled:")
        )
    )


def check(launcher, reader):
    original = thp_enabled()
    args = [sys.executable, "-I", "-B", __file__, "--child", "a b", "", "--option"]
    with subprocess.Popen(
        [launcher, *args], stdout=subprocess.PIPE, text=True
    ) as child:
        try:
            result, _ = child.communicate(timeout=15)
        except subprocess.TimeoutExpired:
            child.kill()
            raise
    if child.returncode != 42 or result.strip() != str(child.pid):
        raise RuntimeError(
            "launcher did not preserve PID, arguments, child policy or exit code"
        )
    if thp_enabled() != original:
        raise RuntimeError("parent policy changed")
    for flags, expected in (([], 16), (["--concurrency", "64"], 64)):
        result = subprocess.run(
            [launcher, reader, *flags],
            input='{}\n{"action":"close"}\n',
            text=True,
            capture_output=True,
            check=True,
            timeout=15,
        )
        messages = map(json.loads, result.stdout.splitlines())
        if [m["concurrency"] for m in messages if m.get("done")] != [expected]:
            raise RuntimeError("unexpected transfer window")
    for invalid in ([], ["/dev/null/no-such-reader"], [reader, "--unknown"]):
        if (
            subprocess.run(
                [launcher, *invalid],
                input=b"{}\n",
                capture_output=True,
                check=False,
                timeout=15,
            ).returncode
            == 0
        ):
            raise RuntimeError("invalid program unexpectedly succeeded")


if __name__ == "__main__":
    if sys.argv[1:] == ["--child", "a b", "", "--option"]:
        if thp_enabled() != 0:
            raise RuntimeError("transparent huge pages enabled after exec")
        subprocess.run(
            [sys.executable, "-I", "-B", __file__, "--descendant"], check=True
        )
        print(os.getpid())
        sys.exit(42)
    elif sys.argv[1:] == ["--descendant"]:
        if thp_enabled() != 0:
            raise RuntimeError("child did not inherit the reader policy")
    elif len(sys.argv) == 3:
        check(*sys.argv[1:])
    else:
        raise SystemExit("expected paths to launcher and reader")
