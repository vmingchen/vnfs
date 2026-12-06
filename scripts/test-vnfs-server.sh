#!/usr/bin/env bash
# Verify the standalone server through a kernel mount and the native vNFS client.
set -euo pipefail

cd "$(dirname "$0")/.."
repo=$PWD
mode=${1:-ro}
case "$mode" in
    ro|rw|fault|replay) ;;
    *) echo "usage: $0 [ro|rw|fault|replay]" >&2; exit 2 ;;
esac
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$repo/target}"
test_binary=$(cargo test -p vnfs-test-server --test live --no-run --message-format=json |
    python3 -c 'import json,sys
for line in sys.stdin:
    item=json.loads(line)
    if item["reason"]=="compiler-artifact" and item["target"]["kind"]==["test"] and item.get("executable"):
        print(item["executable"])')
test -x "$test_binary"
work=$(mktemp -d /tmp/vnfs-test-server.XXXXXX)
trap 'rm -rf -- "$work"' EXIT
mkdir -p "$work/export/nested" "$work/mount"
python3 - "$work/export/data" <<'PY'
from pathlib import Path
import sys

data = bytes(range(251))
Path(sys.argv[1]).write_bytes((data * 8356)[: 2 * 1024 * 1024])
PY

sudo -n unshare --net --mount --propagation private \
    bash -s -- "$repo" "$work" "$(id -u)" "$(id -g)" "$PATH" "$CARGO_TARGET_DIR" "$test_binary" "$mode" <<'FIXTURE'
set -euo pipefail
repo=$1 work=$2 uid=$3 gid=$4
export PATH=$5 CARGO_TARGET_DIR=$6
test_binary=$7 mode=$8
options=()
mount_mode=$mode
if [[ $mode == rw || $mode == replay ]]; then options+=(--rw); mount_mode=rw; fi
if [[ $mode == replay ]]; then options+=(--drop-reply-on CREATE:1 --drop-reply-on CREATE:2); fi
if [[ $mode == fault ]]; then options+=(--fail-on READ:1:IO --fail-on READ:3:IO); fi
ip link set lo up
setpriv --reuid "$uid" --regid "$gid" --init-groups \
    "$CARGO_TARGET_DIR/debug/vnfs-test-server" "${options[@]}" "$work/export" 127.0.0.1:12049 > "$work/server.log" 2>&1 &
server=$!
cleanup() {
    local status=$?
    if (( status != 0 )); then cat "$work/server.log" >&2; fi
    umount -l "$work/mount" 2>/dev/null || true
    kill "$server" 2>/dev/null || true
    wait "$server" 2>/dev/null || true
}
trap cleanup EXIT
for _ in {1..50}; do
    if grep -q '^LISTEN ' "$work/server.log"; then break; fi
    if ! kill -0 "$server"; then cat "$work/server.log"; exit 1; fi
    sleep .1
done
grep '^LISTEN ' "$work/server.log"
cd "$repo"
for minor in 1 2; do
    if [[ $mode == fault ]]; then
        setpriv --reuid "$uid" --regid "$gid" --init-groups \
            env VFSI_TEST_SERVER_ENDPOINT=127.0.0.1:12049 VFSI_TEST_SERVER_MINOR="$minor" \
            "$test_binary" --ignored --exact injected_read_failure
        continue
    fi
    timeout -k 3 15 mount -t nfs \
        -o "vers=4.$minor,port=12049,proto=tcp,sec=sys,$mount_mode,soft,timeo=5,retrans=2,retry=0,nosharecache" \
        127.0.0.1:/ "$work/mount"
    findmnt -n --mountpoint "$work/mount"
    if [[ $mode == replay ]]; then
        timeout 10 mkdir "$work/mount/replayed"
        test -d "$work/export/replayed"
        timeout 10 rmdir "$work/mount/replayed"
        count=$(awk '/FAULT dropped reply/{n++} END {print n+0}' "$work/server.log")
        if [[ $count != "$minor" ]]; then echo "expected $minor dropped replies, got $count" >&2; exit 1; fi
        umount -l "$work/mount"
        continue
    fi
    timeout 10 cmp "$work/export/data" "$work/mount/data"
    test "$(timeout 10 ls -1 "$work/mount")" = "$(printf 'data\nnested')"
    if [[ $mode == rw ]]; then
        printf '%s' "kernel minor $minor" > "$work/write-data"
        timeout 10 dd if="$work/write-data" of="$work/mount/data" bs=16 count=1 seek=4 conv=nocreat,notrunc,fsync status=none
        head -c "$(wc -c < "$work/write-data")" < <(tail -c +65 "$work/export/data") | cmp "$work/write-data" -
        timeout 10 bash -e -c '
            cd "$1"
            mkdir kernel-scratch
            printf desktop > kernel-scratch/file
            mv kernel-scratch/file kernel-scratch/renamed
            ln kernel-scratch/renamed kernel-scratch/linked
            truncate -s 4 kernel-scratch/renamed
            test "$(cat kernel-scratch/linked)" = desk
            ln -s linked kernel-scratch/symlink
            test "$(cat kernel-scratch/symlink)" = desk
            rm kernel-scratch/renamed kernel-scratch/linked kernel-scratch/symlink
            rmdir kernel-scratch
        ' _ "$work/mount"
        timeout 10 python3 - "$work/mount" <<'PYEXCL'
import errno
import os
import pathlib
import sys

path = pathlib.Path(sys.argv[1]) / "kernel-exclusive"
flags = os.O_CREAT | os.O_EXCL | os.O_WRONLY
with os.fdopen(os.open(path, flags, 0o600), "wb") as file:
    file.write(b"exclusive")
try:
    os.close(os.open(path, flags, 0o600))
except OSError as error:
    if error.errno != errno.EEXIST:
        raise
else:
    raise AssertionError("a second exclusive create succeeded")
assert path.read_bytes() == b"exclusive"
path.unlink()
PYEXCL
        if [[ $minor == 2 ]]; then
            timeout 10 fallocate -l 65536 "$work/mount/allocated"
            test "$(stat -c %s "$work/export/allocated")" -eq 65536
            test "$(stat -c %b "$work/export/allocated")" -ge 128
            timeout 10 rm "$work/mount/allocated"
        fi
    fi
    umount -l "$work/mount"
    setpriv --reuid "$uid" --regid "$gid" --init-groups \
        env VFSI_TEST_SERVER_ENDPOINT=127.0.0.1:12049 VFSI_TEST_SERVER_MINOR="$minor" \
        VFSI_TEST_SERVER_FILE="$work/export/data" VFSI_TEST_SERVER_MODE="$mode" \
        "$test_binary" --ignored --exact exercise_export
done
FIXTURE
