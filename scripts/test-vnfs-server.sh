#!/usr/bin/env bash
# Verify the standalone server through kernel mounts, Rust clients, and nfs4fs.
set -euo pipefail

cd "$(dirname "$0")/.."
repo=$PWD
mode=${1:-ro}
case "$mode" in
    ro|rw|fault|replay|uncached|slots|large|locking|restart|python-restart) ;;
    *) echo "usage: $0 [ro|rw|fault|replay|uncached|slots|large|locking|restart|python-restart]" >&2; exit 2 ;;
esac
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$repo/target}"
test_args=(-p vnfs-test-server --test live)
python_test=''
case "$mode" in
    restart) test_args=(-p vnfs --test nfs_recovery) ;;
    uncached) test_args=(-p vfsi-nfs --features server-copy --lib) ;;
    python-restart)
        python_test=${VFSI_NFS_TEST_PYTHON:-.venv/bin/python}
        [[ $python_test == /* ]] || python_test="$repo/$python_test"
        if [[ ! -x $python_test ]]; then
            echo 'Set VFSI_NFS_TEST_PYTHON to a Python environment with nfs4fs and pytest installed' >&2
            exit 2
        fi
        ;;
esac
cargo build -p vnfs-test-server --locked
test_binary=''
if [[ -z $python_test ]]; then
    test_binary=$(cargo test "${test_args[@]}" --locked --no-run --message-format=json |
        python3 -c 'import json,sys
for line in sys.stdin:
    item=json.loads(line)
    if item["reason"]=="compiler-artifact" and item["profile"]["test"] and item.get("executable"):
        print(item["executable"])')
    test -x "$test_binary"
fi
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
    bash -s -- "$repo" "$work" "$(id -u)" "$(id -g)" "$PATH" "$CARGO_TARGET_DIR" "$test_binary" "$mode" "$python_test" <<'FIXTURE'
set -euo pipefail
repo=$1 work=$2 uid=$3 gid=$4
export PATH=$5 CARGO_TARGET_DIR=$6
test_binary=$7 mode=$8 python_test=$9
options=()
mount_mode=$mode
if [[ $mode == rw || $mode == replay || $mode == uncached || $mode == *restart ]]; then
    options+=(--rw)
    mount_mode=rw
fi
if [[ $mode == replay ]]; then
    for operation in CREATE WRITE COMMIT RENAME; do
        # A second execution of any replayed mutation would drop its reply again.
        options+=(--drop-reply-on "$operation:1" --drop-reply-on "$operation:2")
    done
fi
if [[ $mode == fault ]]; then options+=(--fail-on READ:1:IO); fi
ip link set lo up
server=''
tester=''
stop_server() {
    if [[ -n $server ]]; then
        kill "$server" 2>/dev/null || true
        wait "$server" 2>/dev/null || true
        server=''
    fi
}
cleanup() {
    local status=$?
    if (( status != 0 )); then cat "$work"/server-*.log >&2; fi
    umount -l "$work/mount" 2>/dev/null || true
    if [[ -n $tester ]]; then
        kill "$tester" 2>/dev/null || true
        wait "$tester" 2>/dev/null || true
    fi
    stop_server
}
trap cleanup EXIT

as_user() {
    setpriv --reuid "$uid" --regid "$gid" --init-groups "$@"
}

start_server() {
    local phase=$1
    shift
    server_log="$work/server-$minor-$phase.log"
    # The unprivileged slots test waits for the server's fault marker.
    as_user touch "$server_log"
    setpriv --reuid "$uid" --regid "$gid" --init-groups \
        "$CARGO_TARGET_DIR/debug/vnfs-test-server" "${options[@]}" "$@" \
        "$work/export" 127.0.0.1:12049 > "$server_log" 2>&1 &
    server=$!
    for _ in {1..50}; do
        if grep -q '^LISTEN ' "$server_log"; then break; fi
        if ! kill -0 "$server"; then break; fi
        sleep .1
    done
    grep '^LISTEN ' "$server_log"
}

cd "$repo"
for minor in 1 2; do
    if [[ $mode == uncached ]]; then
        start_server close --drop-uncached-reply-on CLOSE:1
        as_user env VFSI_TEST_SERVER_ENDPOINT=127.0.0.1:12049 VFSI_TEST_SERVER_MINOR="$minor" \
            timeout -k 5 60 "$test_binary" --ignored --exact \
            nfs::tests::test_server_uncached_close_reply_loss_recovers_cleanup
        diff -u <(printf '%s\n' 4) <(awk '/FAULT dropped uncached reply/{print $NF}' "$server_log")
        stop_server
        if [[ $minor == 2 ]]; then
            start_server copy --drop-uncached-reply-on COPY:1 --drop-uncached-reply-on COPY:2
            as_user env VFSI_TEST_SERVER_ENDPOINT=127.0.0.1:12049 \
                timeout -k 5 60 "$test_binary" --ignored --exact \
                nfs::tests::test_server_uncached_copy_reply_loss_preserves_unknown_outcome
            diff -u <(printf '%s\n' 60) <(awk '/FAULT dropped uncached reply/{print $NF}' "$server_log")
            stop_server
        fi
        continue
    fi
    if [[ $mode == locking ]]; then
        locking_tests=crates/vnfs-test-server/tests/locking.py
        start_server contention --rw
        as_user python3 -B "$locking_tests" contention "$minor"
        timeout -k 3 15 mount -t nfs \
            -o "vers=4.$minor,port=12049,proto=tcp,sec=sys,rw,soft,timeo=5,retrans=2,retry=0,nosharecache" \
            127.0.0.1:/ "$work/mount"
        as_user timeout -k 5 45 python3 -B "$locking_tests" kernel "$minor" "$work/mount/data"
        umount "$work/mount"
        stop_server
        start_server expiry --rw --lease-seconds 2
        as_user python3 -B "$locking_tests" expiry "$minor" 2
        stop_server
        state_dir="$work/state-$minor"
        as_user mkdir -m 0700 "$state_dir"
        start_server seed --rw --state-dir "$state_dir" --lease-seconds 5
        as_user python3 -B "$locking_tests" seed "$minor" "$work/reclaim-$minor"
        stop_server
        start_server reclaim --rw --state-dir "$state_dir" --lease-seconds 2
        as_user python3 -B "$locking_tests" reclaim "$minor" "$work/reclaim-$minor" 5
        stop_server
        repeat_state="$work/repeat-state-$minor"
        as_user mkdir -m 0700 "$repeat_state"
        start_server repeat-seed --rw --state-dir "$repeat_state" --lease-seconds 2
        as_user python3 -B "$locking_tests" seed "$minor" "$work/repeat-reclaim-$minor"
        stop_server
        start_server repeat-grace --rw --state-dir "$repeat_state" --lease-seconds 2
        as_user python3 -B "$locking_tests" wait-and-write "$minor" "$work/repeat-reclaim-$minor" 2
        stop_server
        start_server repeat-restart --rw --state-dir "$repeat_state" --lease-seconds 2
        as_user python3 -B "$locking_tests" reject-missed-grace "$minor" "$work/repeat-reclaim-$minor"
        stop_server
        failed_state="$work/failed-state-$minor"
        as_user mkdir -m 0700 "$failed_state"
        start_server persistence-error --rw --state-dir "$failed_state"
        as_user python3 -B "$locking_tests" persistence-failure "$minor" "$failed_state"
        server_status=0
        wait "$server" || server_status=$?
        server=''
        test "$server_status" -eq 1
        grep -q '^could not persist NFS state:' "$server_log"
        continue
    fi
    if [[ $mode == slots ]]; then
        start_server slots --slots 2 --delay-on READ:1:3000 --fail-on READ:3:IO
        replay_tests=crates/vnfs-test-server/tests/replay.py
        as_user python3 "$replay_tests" slots "$minor" "$server_log"
        stop_server
        start_server shared --slots 2 --delay-on READ:1:3000
        as_user python3 "$replay_tests" shared "$minor" "$server_log"
        stop_server
        for capacity in 8 16; do
            delays=()
            for ((occurrence = 1; occurrence <= capacity; occurrence++)); do
                delays+=(--delay-on "READ:$occurrence:3000")
            done
            start_server "slots-$capacity" --slots "$capacity" "${delays[@]}" \
                --fail-on "READ:$((capacity + 1)):IO"
            as_user python3 "$replay_tests" saturation "$minor" "$server_log" "$capacity"
            stop_server
        done
        start_server mutation --rw --slots 2 --delay-on RENAME:1:3000
        as_user python3 "$replay_tests" mutation "$minor" "$server_log" "$work/export"
        stop_server
        continue
    fi
    if [[ $mode == large ]]; then
        start_server large --rw
        as_user env VFSI_TEST_SERVER_ENDPOINT=127.0.0.1:12049 VFSI_TEST_SERVER_MINOR="$minor" \
            VFSI_TEST_SERVER_EXPORT="$work/export" timeout -k 5 120 \
            "$test_binary" --ignored --exact traverses_more_objects_than_the_handle_cache
        stop_server
        continue
    fi
    start_server initial
    if [[ $mode == *restart ]]; then
        control="$work/control-$minor"
        as_user mkdir "$control"
        if [[ $mode == python-restart ]]; then
            restart_test=(env VFSI_NFS_SERVER=127.0.0.1:12049 VFSI_NFS_MINOR="$minor"
                VFSI_NFS_REQUIRED=1 VFSI_NFS_TEST_ROOT=nested NFS4FS_RECOVERY_CONTROL_DIR="$control"
                timeout -k 5 120 "$python_test" -m pytest -q -p no:cacheprovider
                adapters/nfs4fs/tests/test_nfs_integration.py::test_python_reader_recovers_across_server_restart)
        else
            restart_test=(env VNFS_TEST_HOST=127.0.0.1:12049 VNFS_TEST_MINOR="$minor"
                VNFS_RECOVERY_CONTROL_DIR="$control" timeout -k 5 120
                "$test_binary" --ignored --exact read_recovers_after_server_restart_and_reopens_live_descriptor)
        fi
        setpriv --reuid "$uid" --regid "$gid" --init-groups "${restart_test[@]}" &
        tester=$!
        for _ in {1..200}; do
            if [[ -f $control/ready ]] || ! kill -0 "$tester" 2>/dev/null; then break; fi
            sleep .1
        done
        test -f "$control/ready"
        stop_server
        start_server restarted
        touch "$control/continue"
        wait "$tester"
        tester=''
        stop_server
        continue
    fi
    if [[ $mode == fault ]]; then
        as_user env VFSI_TEST_SERVER_ENDPOINT=127.0.0.1:12049 VFSI_TEST_SERVER_MINOR="$minor" \
            "$test_binary" --ignored --exact injected_read_failure
        stop_server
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
        umount "$work/mount"
        as_user python3 crates/vnfs-test-server/tests/replay.py "$minor" "$work/export"
        # CREATE, WRITE, COMMIT, RENAME must each drop exactly one reply.
        diff -u <(printf '%s\n' 6 38 5 29) \
            <(awk '/FAULT dropped reply/{print $NF}' "$server_log")
        stop_server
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
    as_user env VFSI_TEST_SERVER_ENDPOINT=127.0.0.1:12049 VFSI_TEST_SERVER_MINOR="$minor" \
        VFSI_TEST_SERVER_FILE="$work/export/data" VFSI_TEST_SERVER_MODE="$mode" \
        "$test_binary" --ignored --exact exercise_export
    stop_server
done
FIXTURE
