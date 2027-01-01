#!/usr/bin/env bash
# Verify the standalone server through kernel mounts, native clients, nfs4fs, and the vfsi ports.
set -euo pipefail

cd "$(dirname "$0")/.."
repo=$PWD
mode=${1:-ro}
case "$mode" in
    ro|rw|native-mount|cross-mounts|ports|client-suites|copy-clients|fault|replay|uncached|slots|large|sparse|xattr|posix-acl|offload|delegation|pnfs|legacy|protocol|locking|restart|python-restart|python-pressure|python-operations|python-frameworks) ;;
    *) echo "usage: $0 [ro|rw|native-mount|cross-mounts|ports|client-suites|copy-clients|fault|replay|uncached|slots|large|sparse|xattr|posix-acl|offload|delegation|pnfs|legacy|protocol|locking|restart|python-restart|python-pressure|python-operations|python-frameworks] [ports fault options]" >&2; exit 2 ;;
esac
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$repo/target}"
if [[ $mode == offload ]]; then
    cargo test -p vnfs-test-server --locked --test inter_copy
fi
test_args=(-p vnfs-test-server --test live)
python_test=''
ports_root=''
ports_library=''
mode_args=()
case "$mode" in
    native-mount) test_args=(-p vfsi-nfs --lib) ;;
    restart) test_args=(-p vnfs --test nfs_recovery) ;;
    uncached) test_args=(-p vfsi-nfs --features server-copy --lib) ;;
    ports)
        shift
        while (($#)); do
            case "$1" in
                --fail-on|--delay-on|--drop-reply-on|--drop-uncached-reply-on)
                    if [[ $# -lt 2 || -z $2 || $2 == -* ]]; then
                        echo "$1 requires a fault rule" >&2
                        exit 2
                    fi
                    mode_args+=("$1" "$2")
                    shift 2
                    ;;
                *) echo "Unknown ports fault option: $1" >&2; exit 2 ;;
            esac
        done
        ports_root=$(realpath -e -- "${VFSI_PORTS_ROOT:?set VFSI_PORTS_ROOT to the directory containing the built port repos}")
        if [[ -v VFSI_LIBRARY ]]; then
            ports_library=$(realpath -e -- "$VFSI_LIBRARY")
        else
            cargo build -p vfsi-c --locked
            ports_library="$CARGO_TARGET_DIR/debug/libvfsi_c.so"
        fi
        ;;
    copy-clients|python-restart|python-pressure|python-operations|python-frameworks)
        python_test=${VFSI_NFS_TEST_PYTHON:-.venv/bin/python}
        [[ $python_test == /* ]] || python_test="$repo/$python_test"
        if [[ ! -x $python_test ]]; then
            echo 'Set VFSI_NFS_TEST_PYTHON to a Python environment with nfs4fs and pytest installed' >&2
            exit 2
        fi
        ;;
esac
cargo build -p vnfs-test-server --locked
build_test_binary() {
    cargo test "$@" --locked --no-run --message-format=json |
        python3 -c 'import json,sys
for line in sys.stdin:
    item=json.loads(line)
    if item["reason"]=="compiler-artifact" and item["profile"]["test"] and item.get("executable"):
        print(item["executable"])'
}

test_binary=''
vnfs_mount_test_binary=''
transfer_test_binary=''
if [[ $mode == client-suites ]]; then
    # These client/server tests start private loopback exports on ephemeral ports.
    cargo test -p vnfs-test-server --locked --test rename2 --test try_group
    test_binary=$(build_test_binary -p vfsi-nfs --features cache --test cache)
    test -x "$test_binary"
    nfs_binaries=$(build_test_binary -p vfsi-nfs --features "server-copy test-faults" \
        --test nfs --test prr_exclusive_symlinks --test prr_session_identity \
        --test prr_rust20_round11 --test prr_rust20_round12)
    vnfs_binaries=$(build_test_binary -p vnfs --features test-faults \
        --test object_handles --test ordered_directory_nfs --test tree_builder_nfs --test transfer_helpers_nfs)
    mapfile -t mode_args <<<"$nfs_binaries"$'
'"$vnfs_binaries"
    for binary in "${mode_args[@]}"; do
        test -x "$binary"
    done
elif [[ -z $python_test && $mode != ports ]]; then
    test_binary=$(build_test_binary "${test_args[@]}")
    test -x "$test_binary"
fi
if [[ $mode == native-mount ]]; then
    vnfs_mount_test_binary=$(build_test_binary -p vnfs --lib)
    transfer_test_binary=$(build_test_binary -p vnfs --test transfer_helpers_nfs)
    test -x "$vnfs_mount_test_binary"
    test -x "$transfer_test_binary"
fi
work=$(mktemp -d /tmp/vnfs-test-server.XXXXXX)
trap 'rm -rf -- "$work"' EXIT
mkdir -p "$work/export/nested" "$work/mount"
if [[ $mode == cross-mounts ]]; then
    truncate -s 32M "$work/nested.ext4"
    mkfs.ext4 -q "$work/nested.ext4"
    mkdir "$work/export/mounted" "$work/export/virtual"
fi
if [[ $mode == copy-clients ]]; then
    cargo build -p vfsi-c --locked
    cc -Wall -Wextra -Werror -I bindings/c/include bindings/c/tests/smoke.c \
        -L "$CARGO_TARGET_DIR/debug" -lvfsi_c -ldl -o "$work/vfsi-smoke"
    cc -Wall -Wextra -Werror -I bindings/c/include bindings/c/tests/read-cache.c \
        -L "$CARGO_TARGET_DIR/debug" -lvfsi_c -o "$work/read-cache"
    python3 -c 'import sys; open(sys.argv[1], "wb").write(b"a" * 4096)' "$work/export/cfixture"
    mkdir "$work/export/git"
fi
python3 - "$work/export/data" <<'PY'
from pathlib import Path
import sys

data = bytes(range(251))
Path(sys.argv[1]).write_bytes((data * 8356)[: 2 * 1024 * 1024])
PY

sudo -n unshare --net --mount --propagation private \
    bash -s -- "$repo" "$work" "$(id -u)" "$(id -g)" "$PATH" "$CARGO_TARGET_DIR" \
    "$test_binary" "$mode" "$python_test" "$vnfs_mount_test_binary" "$transfer_test_binary" \
    "$ports_root" "$ports_library" "${mode_args[@]}" <<'FIXTURE'
set -euo pipefail
repo=$1 work=$2 uid=$3 gid=$4
export PATH=$5 CARGO_TARGET_DIR=$6
test_binary=$7 mode=$8 python_test=$9 vnfs_mount_test_binary=${10} transfer_test_binary=${11}
ports_root=${12} ports_library=${13}
options=()
mount_mode=$mode
if [[ $mode == rw || $mode == native-mount || $mode == replay || $mode == uncached || $mode == *restart ]]; then
    options+=(--rw)
    mount_mode=rw
fi
if [[ $mode == replay ]]; then
    options+=(--rename2)
    for operation in CREATE WRITE COMMIT RENAME LINK RENAME2; do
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
    for point in bound separate whole; do
        umount -l "$work/transfers/$point" 2>/dev/null || true
    done
    umount -l "$work/mount-ro" 2>/dev/null || true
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
    # Clear a repeated phase's LISTEN marker before the background launch.
    as_user truncate -s 0 "$server_log"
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
if [[ $mode == ports ]]; then
    minor=ports
    start_server initial --rw "${@:14}"
    sudo -n -H -u "#$uid" env VFSI_PORTS_ROOT="$ports_root" VFSI_LIBRARY="$ports_library" \
        VFSI_NFS_SERVER=127.0.0.1 VFSI_NFS_PORT=12049 VFSI_NFS_EXPORT_PATH=/ \
        VFSI_NFS_EXPORT_DIR="$work/export" LD_LIBRARY_PATH="$(dirname -- "$ports_library")" \
        bash scripts/test-ports-nfs.sh
    sed -n '/^FAULT /p' "$server_log"
    exit
fi
if [[ $mode == client-suites ]]; then
    for minor in 1 2; do
        start_server client-suites --rw --sec-type sys
        # The cache suite exercises both minor versions on the same export.
        if [[ $minor == 1 ]]; then
            as_user env VFSI_NFS_SERVER=127.0.0.1:12049 VFSI_CACHE_EXPORT="$work/export" \
                timeout -k 5 120 "$test_binary" --ignored --test-threads=1
        fi
        for binary in "${@:14}"; do
            # This COPY suite always negotiates v4.2, regardless of VFSI_NFS_MINOR.
            if [[ $minor == 1 && ${binary##*/} == prr_rust20_round12-* ]]; then
                continue
            fi
            as_user env VFSI_NFS_SERVER=127.0.0.1:12049 VFSI_NFS_EXPORT=/ \
                VFSI_NFS_REQUIRED=1 VFSI_NFS_MINOR="$minor" \
                timeout -k 5 120 "$binary" --test-threads=1
        done
        stop_server
    done
    exit
fi
if [[ $mode == python-frameworks ]]; then
    for minor in 1 2; do
        start_server apps --rw
        as_user timeout -k 5 180 "$python_test" -Bu ci/nfs4fs-frameworks.py "$minor"
        timeout -k 3 15 mount -t nfs -o "vers=4.$minor,port=12049,proto=tcp,sec=sys,soft,timeo=5,retrans=2,retry=0,nosharecache,ro" 127.0.0.1:/ "$work/mount"
        as_user timeout -k 5 45 "$python_test" -Bu ci/nfs4fs-pilots.py "$minor" "$work/mount"
        umount "$work/mount"
        stop_server
    done
    exit
fi
if [[ $mode == python-operations ]]; then
    operational_check() {
        as_user env MALLOC_ARENA_MAX=1 timeout -k 5 45 "$python_test" ci/nfs4fs-operations.py "$minor" "$@"
    }
    for minor in 1 2; do
        start_server denied --fail-on READ:1:ACCESS
        operational_check permission
        stop_server
        start_server outage --delay-on READ:1:2500
        operational_check timeout
        grep -qx "FAULT delaying operation 25" "$server_log"
        stop_server
        start_server busy --rw --delay-on WRITE:1:1500
        operational_check saturated
        grep -qx "FAULT delaying operation 38" "$server_log"
        stop_server
        start_server rollback
        operational_check pressure
        timeout -k 3 15 mount -t nfs -o "vers=4.$minor,port=12049,proto=tcp,sec=sys,soft,timeo=5,retrans=2,retry=0,nosharecache,ro" 127.0.0.1:/ "$work/mount"
        operational_check rollback "$work/mount"
        umount "$work/mount"
        stop_server
    done
    exit
fi
if [[ $mode == python-pressure ]]; then
    # Real tmpfs limits in this private namespace. Never fill the host filesystem.
    for limit in space quota; do
        opts=size=128k
        if [[ $limit == quota ]]; then
            opts=size=4m,usrquota,usrquota_block_hardlimit=128k
        fi
        mount -t tmpfs -o "$opts,uid=$uid,gid=$gid,mode=0700,nodev,nosuid" tmpfs "$work/export"
        for minor in 1 2; do
            start_server "$limit" --rw
            as_user timeout -k 5 60 "$python_test" ci/nfs4fs-pressure.py "$minor" "$limit"
            stop_server
        done
        umount "$work/export"
    done
    exit
fi
if [[ $mode == copy-clients ]]; then
    minor=2
    endpoint=127.0.0.1:12049
    start_server initial --rw
    store=$(as_user mktemp -d "$CARGO_TARGET_DIR/cache-test.XXXXXXXX")
    as_user env LD_LIBRARY_PATH="$CARGO_TARGET_DIR/debug" "$work/read-cache" "$endpoint" "$store"
    as_user rmdir "$store"
    as_user env VFSI_NFS_SERVER="$endpoint" VFSI_NFS_MINOR="$minor" \
        VFSI_NFS_REQUIRED=1 VFSI_CACHE_TEST_DISK="$CARGO_TARGET_DIR" "$python_test" -m pytest -q \
        adapters/nfs4fs/tests/test_sparse_cache.py
    as_user env LD_LIBRARY_PATH="$CARGO_TARGET_DIR/debug" VFSI_REQUIRE_SERVER_COPY=1 \
        "$work/vfsi-smoke" --nfs "$endpoint" "$minor"
    as_user env VFSI_NFS_SERVER="$endpoint" VFSI_NFS_MINOR="$minor" \
        VFSI_NFS_REQUIRED=1 VFSI_NFS_REQUIRE_SERVER_COPY=1 "$python_test" -m pytest -q \
        adapters/nfs4fs/tests/test_nfs_integration.py::test_nfs_identity_and_required_server_copy \
        adapters/nfs4fs/tests/test_nfs_integration.py::test_pipelined_stream_reads_live_nfs_in_order
    exit
fi
if [[ $mode == cross-mounts ]]; then
    mount -o loop "$work/nested.ext4" "$work/export/mounted"
    mount -t tmpfs -o size=2m,nodev,nosuid tmpfs "$work/export/virtual"
    chown "$uid:$gid" "$work/export/mounted"
    as_user bash -c 'printf "nested filesystem\n" >"$1/file"' _ "$work/export/mounted"
    for minor in 0 1 2; do
        start_server cross-mounts --rw --cross-mounts --fail-on GETATTR:1:IO --fail-on READDIR:1:IO \
            --fail-on REMOVE:1:IO --fail-on RENAME:1:IO
        as_user python3 -B crates/vnfs-test-server/tests/protocol.py "$minor" "$work/export" \
            cross-mounts "$work/mounted.handle" seed
        stop_server
        start_server cross-mounts-restart --rw --cross-mounts
        as_user python3 -B crates/vnfs-test-server/tests/protocol.py "$minor" "$work/export" \
            cross-mounts "$work/mounted.handle" recover
        stop_server
        filesystem_id=1234567890123.9876543210987
        start_server cross-mounts-fsid --cross-mounts --filesystem-id "$filesystem_id" \
            --fail-on GETATTR:1:IO --fail-on READDIR:1:IO
        as_user python3 -B crates/vnfs-test-server/tests/protocol.py "$minor" "$work/export" \
            filesystem-id "$filesystem_id" "$work/mounted.handle"
        stop_server
        if [[ $minor != 0 ]]; then
            start_server cross-mounts-pnfs --rw --cross-mounts --pnfs
            as_user python3 -B crates/vnfs-test-server/tests/pnfs.py cross-mounts "$minor"
            stop_server
        fi
    done
    exit
fi
minors=(1 2)
if [[ $mode == legacy ]]; then minors=(0); fi
if [[ $mode == protocol || $mode == posix-acl ]]; then minors=(0 1 2); fi
for minor in "${minors[@]}"; do
    if [[ $mode == protocol ]]; then
        mount -t tmpfs -o size=64k,nodev,nosuid tmpfs "$work/export/nested"
        start_server protocol --rw --fail-on GETATTR:1:IO \
            --fail-on READLINK:1:IO --fail-on READDIR:1:IO \
            --fail-on REMOVE:1:IO --fail-on RENAME:1:IO --fail-on CREATE:1:IO --fail-on SETATTR:1:IO \
            --fail-on COMMIT:1:IO --fail-on READ:1:IO --fail-on LOCKT:1:ACCESS
        as_user python3 -B crates/vnfs-test-server/tests/protocol.py "$minor" "$work/export"
        if [[ $minor != 0 ]]; then
            protocol_tests=crates/vnfs-test-server/tests/protocol.py
            source_identity=$(as_user python3 -B "$protocol_tests" server-identity "$minor" 127.0.0.1 12049)
            session_tests=crates/vnfs-test-server/tests/session_lifecycle.py
            session_control="$work/session-$minor"
            as_user python3 -B "$session_tests" "$minor" restart-seed "$session_control"
        fi
        stop_server
        umount "$work/export/nested"
        start_server protocol-readonly
        as_user python3 -B crates/vnfs-test-server/tests/protocol.py "$minor" "$work/export" ro
        stop_server
        start_server protocol-read-boundaries --fail-on READ:1:IO --fail-on READ_PLUS:1:IO
        as_user python3 -B crates/vnfs-test-server/tests/protocol.py "$minor" "$work/export" read-boundaries
        stop_server
        start_server protocol-read-unlimited --max-read-offset 18446744073709551615 \
            --fail-on READ:1:IO --fail-on READ_PLUS:1:IO
        as_user python3 -B crates/vnfs-test-server/tests/protocol.py "$minor" "$work/export" read-unlimited
        stop_server
        start_server protocol-offset-limits --rw --max-read-offset 1024 --max-write-offset 1536 \
            --fail-on READ:1:IO --fail-on WRITE:1:IO
        as_user python3 -B crates/vnfs-test-server/tests/protocol.py "$minor" "$work/export" offset-limits
        stop_server
        start_server protocol-io-sizes --rw --max-read 768 --max-write 1152 \
            --max-read-offset 3500 --max-write-offset 3500
        as_user python3 -B crates/vnfs-test-server/tests/protocol.py "$minor" "$work/export" io-sizes
        stop_server
        if [[ $minor == 2 ]]; then
            for versions in 0 1 2 0,1 0,2 1,2 0,1,2; do
                start_server protocol-minor-versions --minor-versions "$versions" --fail-on PUTROOTFH:1:IO
                as_user python3 -B crates/vnfs-test-server/tests/protocol.py minor-versions "$versions"
                stop_server
            done
        fi
        start_server protocol-metadata-only --rw --metadata-only --fail-on GETATTR:1:IO --fail-on LOCKT:1:IO
        as_user python3 -B crates/vnfs-test-server/tests/protocol.py "$minor" "$work/export" metadata-only
        stop_server
        start_server protocol-metadata-only-ro --metadata-only
        as_user python3 -B crates/vnfs-test-server/tests/protocol.py "$minor" "$work/export" metadata-only-ro
        stop_server
        start_server protocol-umask --rw --umask 027 --fail-on CREATE:1:IO
        as_user python3 -B crates/vnfs-test-server/tests/protocol.py "$minor" "$work/export" umask
        stop_server
        start_server protocol-set-client-time --rw --no-set-client-time --fail-on SETATTR:1:IO
        as_user python3 -B crates/vnfs-test-server/tests/protocol.py "$minor" "$work/export" set-client-time-disabled
        stop_server
        start_server protocol-link-support --rw --no-link-support \
            --fail-on GETATTR:1:IO --fail-on LINK:1:IO
        as_user python3 -B crates/vnfs-test-server/tests/protocol.py "$minor" "$work/export" link-support-disabled
        stop_server
        start_server protocol-symlink-support --rw --no-symlink-support
        as_user python3 -B crates/vnfs-test-server/tests/protocol.py "$minor" "$work/export" symlink-support-disabled
        stop_server
        start_server protocol-utf8-default --rw
        as_user python3 -B crates/vnfs-test-server/tests/protocol.py "$minor" "$work/export" utf8-default
        stop_server
        start_server protocol-utf8-strict --rw --enforce-utf8-validation \
            --fail-on PUTROOTFH:1:IO --fail-on CREATE:1:IO
        as_user python3 -B crates/vnfs-test-server/tests/protocol.py "$minor" "$work/export" utf8-strict
        stop_server
        start_server protocol-open-state-limit --rw --max-open-states-per-client 1 --fail-on OPEN:1:IO
        as_user python3 -B crates/vnfs-test-server/tests/protocol.py "$minor" "$work/export" open-state-limit
        stop_server
        if [[ $minor == 2 ]]; then
            start_server protocol-client-id-limit --max-client-ids 1 --fail-on CREATE_SESSION:1:RESOURCE
            as_user python3 -B "$session_tests" "$minor" client-id-limit
            stop_server
        fi
        for sec_type in sys none; do
            start_server "protocol-sec-type-$sec_type" --sec-type "$sec_type" --fail-on LOOKUP:1:IO
            as_user python3 -B crates/vnfs-test-server/tests/protocol.py "$minor" "$work/export" "sec-type-$sec_type"
            stop_server
        done
        start_server protocol-write-stability --rw
        as_user python3 -B crates/vnfs-test-server/tests/protocol.py "$minor" "$work/export" write-stability
        stop_server
        start_server protocol-write-force-sync --rw --force-sync-writes --fail-on WRITE:1:IO
        as_user python3 -B crates/vnfs-test-server/tests/protocol.py "$minor" "$work/export" write-force-sync
        stop_server
        start_server protocol-name-limits --rw --fail-on CREATE:1:IO
        as_user python3 -B crates/vnfs-test-server/tests/protocol.py "$minor" "$work/export" name-limits
        stop_server
        start_server protocol-readdir-limits --readdir-reply-bytes 4096 --readdir-max-entries 32 \
            --fail-on READDIR:1:IO
        as_user python3 -B crates/vnfs-test-server/tests/protocol.py "$minor" "$work/export" readdir-limits
        stop_server
        for verifier in boot change none; do
            start_server "protocol-verifier-$verifier" --readdir-verifier "$verifier"
            as_user python3 -B crates/vnfs-test-server/tests/protocol.py "$minor" "$work/export" "$verifier"
            stop_server
        done
        start_server protocol-referrals --referrals
        if [[ $minor != 0 ]]; then
            as_user python3 -B "$session_tests" "$minor" restart-verify "$session_control"
        fi
        as_user python3 -B crates/vnfs-test-server/tests/protocol.py "$minor" "$work/export" referrals
        as_user mkdir -p "$work/export/referral" "$work/referral-target/destination"
        as_user python3 - "$work/export/referral" "$work/referral-target/destination/remote" <<'PYREFERRAL'
import os
from pathlib import Path
import sys

marker = Path(sys.argv[1])
marker.chmod(0o1600)
os.setxattr(marker, "user.fs_location", b"127.0.0.2:/destination")
Path(sys.argv[2]).write_text("referral target\n")
PYREFERRAL
        target_log="$work/server-$minor-referral-target.log"
        # Linux connects to the referred server on the standard NFS port.
        setpriv --reuid "$uid" --regid "$gid" --init-groups \
            "$CARGO_TARGET_DIR/debug/vnfs-test-server" "$work/referral-target" \
            127.0.0.2:2049 >"$target_log" 2>&1 &
        tester=$!
        for _ in {1..50}; do
            if grep -q '^LISTEN ' "$target_log" || ! kill -0 "$tester"; then break; fi
            sleep .1
        done
        grep '^LISTEN ' "$target_log"
        if [[ $minor != 0 ]]; then
            restarted_identity=$(as_user python3 -B "$protocol_tests" server-identity "$minor" 127.0.0.1 12049)
            target_identity=$(as_user python3 -B "$protocol_tests" server-identity "$minor" 127.0.0.2 2049)
            if [[ $source_identity != "$restarted_identity" ]]; then
                echo "NFSv4.$minor server identity changed after restart" >&2
                exit 1
            fi
            if [[ $source_identity == "$target_identity" ]]; then
                echo "NFSv4.$minor independent servers returned the same identity" >&2
                exit 1
            fi
        fi
        timeout -k 3 15 mount -t nfs \
            -o "vers=4.$minor,port=12049,proto=tcp,sec=sys,ro,soft,timeo=5,retrans=2,retry=0,nosharecache" \
            127.0.0.1:/ "$work/mount"
        test "$(as_user timeout -k 3 15 cat "$work/mount/referral/remote")" = 'referral target'
        test "$(findmnt -rn -o SOURCE --mountpoint "$work/mount/referral")" = '127.0.0.2:/destination'
        umount -R "$work/mount"
        as_user rmdir "$work/export/referral"
        kill "$tester"
        wait "$tester" || true
        tester=''
        stop_server
        if [[ $minor != 0 ]]; then
            start_server session-lifecycle --rw --delay-on SEQUENCE:1:2000
            as_user python3 -B crates/vnfs-test-server/tests/session_lifecycle.py "$minor" "$server_log"
            stop_server
            start_server session-faults --rw --fail-on EXCHANGE_ID:2:DELAY \
                --fail-on DESTROY_CLIENTID:1:NFS4ERR_CLIENTID_BUSY \
                --drop-reply-on CREATE_SESSION:2 --drop-reply-on CREATE_SESSION:3 \
                --drop-uncached-reply-on DESTROY_SESSION:1
            as_user python3 -B crates/vnfs-test-server/tests/session_lifecycle.py "$minor" faults
            diff -u <(printf '%s\n' 43 44) <(awk '/FAULT dropped.*reply/{print $NF}' "$server_log")
            stop_server
        fi
        continue
    fi
    if [[ $mode == pnfs ]]; then
        pnfs_tests=crates/vnfs-test-server/tests/pnfs.py
        start_server pnfs-disabled --rw --fail-on LAYOUTRETURN:1:IO
        as_user python3 -B "$pnfs_tests" "$minor" disabled
        stop_server
        start_server pnfs-enabled --rw --pnfs --fail-on LAYOUTGET:1:IO \
            --fail-on LAYOUTGET:2:LAYOUTTRYLATER --fail-on GETDEVICEINFO:1:TOOSMALL
        as_user python3 -B "$pnfs_tests" "$minor" enabled
        timeout -k 3 15 mount -t nfs \
            -o "vers=4.$minor,port=12049,proto=tcp,sec=sys,rw,soft,timeo=5,retrans=2,retry=0,nosharecache" \
            127.0.0.1:/ "$work/mount"
        as_user timeout 10 cmp "$work/export/data" "$work/mount/data"
        as_user timeout 10 dd if=/dev/zero of="$work/mount/data" bs=1M count=1 conv=notrunc,fsync status=none
        cmp -n 1048576 "$work/export/data" /dev/zero
        awk -v path="$work/mount" '
            $1 == "device" { mounted = ($5 == path) }
            mounted && $1 == "events:" { reads = $27; writes = $28 }
            mounted && $1 == "GETDEVICEINFO:" { devices = $2 }
            END {
                print "pNFS reads", reads, "writes", writes, "device queries", devices
                exit !(reads > 0 && writes > 0 && devices > 0)
            }
        ' /proc/self/mountstats
        umount "$work/mount"
        stop_server
        start_server pnfs-commit-unlinked --rw --pnfs --fail-on LAYOUTCOMMIT:1:IO
        as_user python3 -B "$pnfs_tests" commit-unlinked "$minor" "$work/export"
        stop_server
        start_server pnfs-recall-session-loss --rw --pnfs
        as_user python3 -B "$pnfs_tests" recall-session-loss "$minor" "$work/export"
        stop_server
        if [[ $minor == 2 ]]; then
            as_user mkdir -m 0700 "$work/pnfs-state"
            start_server pnfs-seed --rw --pnfs --state-dir "$work/pnfs-state"
            as_user python3 -B "$pnfs_tests" seed "$work/pnfs-handle"
            stop_server
            start_server pnfs-reclaim --rw --pnfs --state-dir "$work/pnfs-state"
            as_user python3 -B "$pnfs_tests" reclaim "$work/pnfs-handle"
            test "$(stat -c %s "$work/export/data")" -eq $((2 * 1024 * 1024 + 32))
            stop_server
            start_server pnfs-recall --rw --pnfs --lease-seconds 2 --fail-on CB_LAYOUTRECALL:3:IO
            as_user python3 -B "$pnfs_tests" recall "$work/export"
            stop_server
        fi
        continue
    fi
    if [[ $mode == delegation ]]; then
        # Both iterations share the fixture directory.
        as_user python3 -c 'import sys; from pathlib import Path; Path(sys.argv[1]).write_bytes(bytes(range(251)) * 100)' "$work/export/data"
        start_server delegation --rw --delegations --lease-seconds 2 \
            --fail-on COMMIT:1:IO --fail-on CB_RECALL:2:IO --fail-on DELEGRETURN:2:IO
        delegation_tests=crates/vnfs-test-server/tests/delegation.py
        as_user python3 -B "$delegation_tests" "$minor"
        stop_server
        start_server delegation-read-only --rw --read-delegations --fail-on OPEN:1:DELAY
        as_user python3 -B "$delegation_tests" read-delegations "$minor"
        stop_server
        start_server delegation-getattr --rw --delegations --fail-on CB_GETATTR:4:IO
        as_user python3 -B "$delegation_tests" getattr "$minor"
        stop_server
        start_server delegation-getattr-invalid --rw --delegations
        as_user python3 -B "$delegation_tests" getattr-invalid "$minor"
        stop_server
        start_server delegation-getattr-rebind --rw --delegations
        as_user python3 -B "$delegation_tests" rebind-getattr "$minor"
        stop_server
        start_server delegation-getattr-session-loss --rw --delegations
        as_user python3 -B "$delegation_tests" session-loss-getattr "$minor"
        stop_server
        start_server delegation-getattr-expiry --rw --delegations --lease-seconds 5
        as_user python3 -B "$delegation_tests" rebind-getattr-expiry "$minor" 5
        stop_server
        start_server delegation-rebind --rw --delegations
        as_user python3 -B "$delegation_tests" rebind-recall "$minor"
        stop_server
        start_server delegation-destroy-recall --rw --delegations
        as_user python3 -B "$delegation_tests" destroy-recall "$minor"
        stop_server
        start_server delegation-destroy-returned --rw --delegations
        as_user python3 -B "$delegation_tests" destroy-returned "$minor"
        stop_server
        start_server delegation-session-loss --rw --delegations
        as_user python3 -B "$delegation_tests" session-loss "$minor"
        stop_server
        for callback_case in callback-lease callback-lease-invalid; do
            start_server "$callback_case" --rw --delegations --lease-seconds 3
            as_user python3 -B "$delegation_tests" "$callback_case" "$minor"
            stop_server
        done
        if [[ $minor == 2 ]]; then
            start_server delegation-timestamps --rw --delegations
            as_user python3 -B "$delegation_tests" timestamps "$work/export"
            stop_server
            for recovery_case in "" "-timestamps"; do
                state_dir="$work/delegation-state$recovery_case"
                as_user mkdir -m 0700 "$state_dir"
                start_server "delegation-seed$recovery_case" --rw --delegations --state-dir "$state_dir"
                as_user python3 -B "$delegation_tests" "seed$recovery_case" "$work/delegation-handle"
                stop_server
                start_server "delegation-reclaim$recovery_case" --rw --read-delegations --state-dir "$state_dir"
                as_user python3 -B "$delegation_tests" "reclaim$recovery_case" "$work/delegation-handle"
                stop_server
            done
        fi
        continue
    fi
    if [[ $mode == offload ]]; then
        if [[ $minor == 1 ]]; then continue; fi
        start_server copy-notify --rw --copy-peer 127.0.0.1:12050
        as_user python3 -B crates/vnfs-test-server/tests/offload.py "$work/export" notify \
            "$CARGO_TARGET_DIR/debug/vnfs-test-server"
        stop_server
        start_server offload --rw --fail-on COPY:1:OFFLOAD_NO_REQS \
            --fail-on COPY_WORKER:2:IO --delay-on COPY_WORKER:3:1000 \
            --fail-on CB_OFFLOAD:3:IO
        as_user python3 -B crates/vnfs-test-server/tests/offload.py "$work/export"
        stop_server
        start_server copy-stateids --rw --delegations
        as_user python3 -B crates/vnfs-test-server/tests/offload.py "$work/export" stateids
        stop_server
        start_server copy-unlinked --rw --fail-on COPY:1:OFFLOAD_NO_REQS --fail-on COPY_WORKER:1:IO
        as_user python3 -B crates/vnfs-test-server/tests/offload.py "$work/export" unlinked
        stop_server
        start_server offload-callback-retry --rw
        as_user python3 -B crates/vnfs-test-server/tests/offload.py "$work/export" callback-retry
        stop_server
        start_server offload-forechannel --rw --delay-on COPY_WORKER:2:1200
        as_user python3 -B crates/vnfs-test-server/tests/offload.py "$work/export" forechannel
        stop_server
        start_server sync-copy --rw --max-copy-workers 1             --delay-on COPY_SYNC_WORKER:1:1500 --fail-on COPY_SYNC_WORKER:2:IO             --drop-reply-on COPY:1
        as_user python3 -B crates/vnfs-test-server/tests/offload.py "$work/export" sync-copy "$server_log"
        stop_server
        start_server short-copy --rw --short-copy 1048576 --fail-on COPY_WORKER:2:IO
        as_user python3 -B crates/vnfs-test-server/tests/offload.py "$work/export" short-copy
        stop_server
        start_server copy-workers --rw --max-copy-workers 1 --fail-on COPY_WORKER:1:IO
        as_user python3 -B crates/vnfs-test-server/tests/offload.py "$work/export" workers
        stop_server
        start_server copy-disabled --rw --no-copy-offload
        as_user python3 -B crates/vnfs-test-server/tests/offload.py "$work/export" disabled
        stop_server
        continue
    fi
    if [[ $mode == legacy ]]; then
        legacy_tests=crates/vnfs-test-server/tests/legacy.py
        start_server legacy --rw --drop-reply-on OPEN:1 --drop-uncached-reply-on RENAME:1 \
            --fail-on LOCKT:1:DENIED --fail-on CLOSE:1:IO \
            --fail-on SETCLIENTID:1:CLID_INUSE
        as_user python3 -B "$legacy_tests" "$work/export"
        as_user python3 -B "$legacy_tests" client-collision
        legacy_mount="vers=4.0,port=12049,proto=tcp,sec=sys,rw,soft,timeo=5,retrans=2,retry=0,nosharecache"
        timeout -k 3 15 mount -t nfs -o "$legacy_mount" 127.0.0.1:/ "$work/mount"
        findmnt -n --mountpoint "$work/mount"
        as_user timeout 10 cmp "$work/export/data" "$work/mount/data"
        as_user timeout 10 python3 - "$work/mount" <<'PYLOCK'
import fcntl
from pathlib import Path
import sys

path = Path(sys.argv[1]) / "legacy-lock"
with path.open("x+b") as file:
    fcntl.lockf(file, fcntl.LOCK_EX | fcntl.LOCK_NB)
    file.write(b"sessionless NFS")
    file.flush()
    fcntl.lockf(file, fcntl.LOCK_UN)
assert path.read_bytes() == b"sessionless NFS"
path.unlink()
PYLOCK
        umount "$work/mount"
        stop_server
        start_server lease --lease-seconds 2
        as_user python3 -B "$legacy_tests" expiry
        stop_server
        as_user mkdir -m 0700 "$work/legacy-state"
        start_server seed --rw --state-dir "$work/legacy-state"
        as_user python3 -B "$legacy_tests" seed "$work/legacy-handle"
        stop_server
        start_server reclaim --rw --state-dir "$work/legacy-state"
        as_user python3 -B "$legacy_tests" reclaim "$work/legacy-handle"
        stop_server
        control="$work/legacy-kernel-control"
        state_dir="$work/legacy-kernel-state"
        as_user mkdir -m 0700 "$control" "$state_dir"
        as_user bash -c 'printf "before restart\n" >"$1/kernel-reclaim"' _ "$work/export"
        start_server legacy-kernel-seed --rw --state-dir "$state_dir" --lease-seconds 10
        timeout -k 3 15 mount -t nfs -o "$legacy_mount" 127.0.0.1:/ "$work/mount"
        setpriv --reuid "$uid" --regid "$gid" --init-groups timeout -k 3 55 \
            python3 -B "$legacy_tests" kernel-hold "$work/mount" "$control" &
        tester=$!
        wait_for_legacy_holder() {
            local marker=$1
            for _ in {1..250}; do
                [[ ! -e "$control/$marker" ]] || return 0
                kill -0 "$tester" || return 1
                sleep 0.1
            done
            echo "NFSv4.0 kernel reclaim test did not reach $marker" >&2
            return 1
        }
        wait_for_legacy_holder ready
        stop_server
        start_server legacy-kernel-reclaim --rw --state-dir "$state_dir" --lease-seconds 10
        touch "$control/restart"
        wait_for_legacy_holder written
        test "$(cat "$work/export/kernel-reclaim")" = 'after restart!'
        as_user python3 -B "$legacy_tests" kernel-probe held
        touch "$control/release"
        wait "$tester"
        tester=''
        as_user python3 -B "$legacy_tests" kernel-probe released
        umount "$work/mount"
        stop_server
        echo "Linux NFSv4.0 recovered an open file and retained its byte-range lock"
        start_server legacy-delegation --rw --delegations --fail-on DELEGRETURN:1:IO
        as_user python3 -B "$legacy_tests" delegation
        stop_server
        start_server legacy-probe-faults --rw --delegations \
            --delay-on CB_NULL:1:1500 --fail-on CB_NULL:2:IO
        as_user python3 -B "$legacy_tests" probe-faults "$server_log"
        stop_server
        start_server legacy-delegation-path-down --rw --delegations
        as_user python3 -B "$legacy_tests" delegation-path-down
        stop_server
        as_user mkdir -m 0700 "$work/legacy-delegation-state"
        start_server legacy-delegation-seed --rw --delegations --state-dir "$work/legacy-delegation-state"
        as_user python3 -B "$legacy_tests" delegation-seed "$work/legacy-delegation-handle"
        stop_server
        start_server legacy-delegation-reclaim --rw --delegations --state-dir "$work/legacy-delegation-state"
        as_user python3 -B "$legacy_tests" delegation-reclaim "$work/legacy-delegation-handle"
        stop_server
        continue
    fi
    if [[ $mode == posix-acl ]]; then
        acl_tests=crates/vnfs-test-server/tests/posix_acl.py
        start_server acl-mode --rw
        as_user python3 -B "$acl_tests" "$minor" "$work/export" mode
        as_user python3 -B "$acl_tests" "$minor" "$work/export" unsupported
        stop_server
        start_server acl-mapped --posix-acl --fail-on GETATTR:1:IO
        as_user python3 -B "$acl_tests" "$minor" "$work/export" mapped
        stop_server
        start_server acl-write --rw --posix-acl --fail-on SETATTR:1:IO
        as_user python3 -B "$acl_tests" "$minor" "$work/export" write
        stop_server
        open_faults=()
        if [[ $minor != 0 ]]; then open_faults+=(--drop-reply-on OPEN:1); fi
        start_server acl-create --rw --posix-acl --fail-on CREATE:1:IO             --fail-on OPEN:1:IO "${open_faults[@]}"
        as_user python3 -B "$acl_tests" "$minor" "$work/export" create
        stop_server
        continue
    fi
    if [[ $mode == xattr ]]; then
        xattr_tests=crates/vnfs-test-server/tests/xattrs.py
        start_server xattr --rw --fail-on SETXATTR:1:IO --fail-on ACCESS:1:IO             --drop-reply-on SETXATTR:1
        as_user python3 -B "$xattr_tests" "$minor" "$work/export"
        if [[ $minor == 2 ]]; then
            timeout -k 3 15 mount -t nfs \
                -o "vers=4.2,port=12049,proto=tcp,sec=sys,rw,soft,timeo=5,retrans=2,retry=0,nosharecache" \
                127.0.0.1:/ "$work/mount"
            as_user timeout 10 python3 -B "$xattr_tests" kernel "$work/mount" "$work/export"
            umount "$work/mount"
            stop_server
            start_server xattr-ro --fail-on ACCESS:1:IO
            as_user python3 -B "$xattr_tests" "$minor" "$work/export" --read-only
            stop_server
            start_server xattr-value-sizes --fail-on GETXATTR:1:IO
            as_user python3 -B "$xattr_tests" value-sizes "$work/export"
            stop_server
            start_server xattr-unlinked --rw --fail-on GETXATTR:1:IO
            as_user python3 -B "$xattr_tests" unlinked "$work/export"
            stop_server
            for cache_seconds in 0 1; do
                start_server xattr-change --rw --attribute-cache-seconds "$cache_seconds"
                as_user python3 -B "$xattr_tests" change-info "$work/export" "$cache_seconds"
                stop_server
            done
            start_server xattr-delegation --rw --delegations \
                --fail-on LISTXATTRS:1:NFS4ERR_BAD_COOKIE
            as_user python3 -B "$xattr_tests" delegation "$work/export"
        fi
        stop_server
        continue
    fi
    if [[ $mode == sparse ]]; then
        start_server sparse --rw --fail-on DEALLOCATE:1:IO \
            --drop-reply-on ALLOCATE:4 --drop-reply-on ALLOCATE:5
        as_user python3 -B crates/vnfs-test-server/tests/sparse.py "$minor" "$work/export"
        stop_server
        if [[ $minor == 2 ]]; then
            start_server sparse-unlinked --rw --fail-on WRITE:1:IO
            as_user python3 -B crates/vnfs-test-server/tests/sparse.py "$minor" "$work/export" --unlinked
            stop_server
            start_server sparse-seek-write-state --rw --fail-on SEEK:1:IO
            as_user python3 -B crates/vnfs-test-server/tests/sparse.py "$minor" "$work/export" --seek-write-state
            stop_server
            start_server sparse-read-shares --rw --fail-on READ:1:IO --fail-on READ_PLUS:1:IO
            as_user python3 -B crates/vnfs-test-server/tests/sparse.py "$minor" "$work/export" --read-shares
            stop_server
            start_server sparse-empty-writes --rw \
                --fail-on WRITE:1:IO --fail-on ALLOCATE:1:IO --fail-on DEALLOCATE:1:IO
            as_user python3 -B crates/vnfs-test-server/tests/sparse.py "$minor" "$work/export" --empty-writes
            stop_server
            for limit in 9223372036854776831 18446744073709551615; do
                start_server sparse-configured-write-offset --rw --max-write-offset "$limit" \
                    --fail-on WRITE:1:IO --fail-on ALLOCATE:1:IO --fail-on DEALLOCATE:1:IO
                as_user python3 -B crates/vnfs-test-server/tests/sparse.py "$minor" "$work/export" --empty-writes "$limit"
                stop_server
            done
            start_server sparse-ro
            as_user python3 -B crates/vnfs-test-server/tests/sparse.py "$minor" "$work/export" --read-only
            stop_server
        fi
        continue
    fi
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
        start_server lock-replay --rw --fail-on LOCKT:1:ACCESS \
            --fail-on LOCKT:2:DENIED --fail-on LOCK:1:DENIED \
            --drop-reply-on LOCK:1 --drop-reply-on LOCK:2 \
            --drop-reply-on LOCKU:1 --drop-reply-on LOCKU:2
        as_user python3 -B "$locking_tests" lost-replies "$minor"
        diff -u <(printf '%s\n' 12 14) <(awk '/FAULT dropped reply/{print $NF}' "$server_log")
        stop_server
        start_server contention --rw --fail-on OPEN_DOWNGRADE:2:SERVERFAULT
        as_user python3 -B "$locking_tests" contention "$minor"
        timeout -k 3 15 mount -t nfs \
            -o "vers=4.$minor,port=12049,proto=tcp,sec=sys,rw,soft,timeo=5,retrans=2,retry=0,nosharecache" \
            127.0.0.1:/ "$work/mount"
        as_user timeout -k 5 45 python3 -B "$locking_tests" kernel "$minor" "$work/mount/data"
        umount "$work/mount"
        stop_server
        start_server backing-lock --rw --fail-on LOCK:1:ACCESS
        as_user python3 -B "$locking_tests" backing "$minor" "$work/export/data"
        stop_server
        start_server lock-notify --rw --fail-on CB_NOTIFY_LOCK:2:IO
        as_user python3 -B "$locking_tests" notify "$minor" "$work/export/data"
        stop_server
        start_server lock-no-notify --rw --no-blocking-locks
        as_user python3 -B "$locking_tests" no-notify "$minor" "$work/export/data"
        stop_server
        start_server expiry --rw --lease-seconds 2
        as_user python3 -B "$locking_tests" expiry "$minor" 2 "$work/export/data"
        stop_server
        state_dir="$work/state-$minor"
        as_user mkdir -m 0700 "$state_dir"
        start_server seed --rw --state-dir "$state_dir" --lease-seconds 5
        as_user python3 -B "$locking_tests" seed-two "$minor" "$work/reclaim-$minor"
        stop_server
        as_user python3 -B "$locking_tests" legacy-end-range "$minor" "$state_dir/state.json"
        start_server reclaim --rw --state-dir "$state_dir" --lease-seconds 2 --grace-seconds 1
        as_user python3 -B "$locking_tests" reclaim "$minor" "$work/reclaim-$minor" 5
        stop_server
        repeat_state="$work/repeat-state-$minor"
        as_user mkdir -m 0700 "$repeat_state"
        start_server repeat-seed --rw --state-dir "$repeat_state" --lease-seconds 2
        as_user python3 -B "$locking_tests" seed "$minor" "$work/repeat-reclaim-$minor"
        stop_server
        start_server repeat-grace --rw --state-dir "$repeat_state" --lease-seconds 2 \
            --grace-seconds 5 --fail-on WRITE:2:IO
        as_user python3 -B "$locking_tests" wait-and-write "$minor" "$work/repeat-reclaim-$minor" \
            2 5 "$repeat_state/state.json"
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
        replay_tests=crates/vnfs-test-server/tests/replay.py
        start_server sequence-faults --rw --slots 2 --fail-on SEQUENCE:1:NFS4ERR_BADSESSION \
            --drop-reply-on SEQUENCE:1 --delay-on SEQUENCE:3:3000
        as_user python3 -B "$replay_tests" sequence-faults "$minor" "$server_log" "$work/export"
        stop_server
        start_server slots --slots 2 --delay-on READ:1:3000 --fail-on READ:3:IO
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
        start_server slots-default --drop-reply-on READ:1 --fail-on READ:2:IO
        as_user python3 -B "$replay_tests" large-table "$minor" 64
        stop_server
        start_server slots-1024 --slots 1024 --drop-reply-on READ:1 --fail-on READ:2:IO
        as_user python3 -B "$replay_tests" large-table "$minor" 1024
        stop_server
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
    if [[ $mode == python-restart ]]; then
        start_server lease --lease-seconds 2
        as_user timeout -k 5 60 "$python_test" ci/nfs4fs-lease.py "$minor"
        stop_server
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
    mount_options="vers=4.$minor,port=12049,proto=tcp,sec=sys,soft,timeo=5,retrans=2,retry=0,nosharecache"
    timeout -k 3 15 mount -t nfs -o "$mount_options,$mount_mode" 127.0.0.1:/ "$work/mount"
    findmnt -n --mountpoint "$work/mount"
    if [[ $mode == native-mount ]]; then
        mkdir -p "$work/mount-ro"
        timeout -k 3 15 mount -t nfs -o "$mount_options,ro" 127.0.0.1:/ "$work/mount-ro"
        mount_env=(env VFSI_NFS_TEST_MOUNT="$work/mount" VFSI_NFS_TEST_MOUNT_RO="$work/mount-ro")
        as_user "${mount_env[@]}" timeout -k 5 60 "$vnfs_mount_test_binary" \
            native_nfs::mount_tests --ignored --nocapture --test-threads=1
        as_user "${mount_env[@]}" timeout -k 5 60 "$test_binary" \
            --exact --ignored --nocapture --test-threads=1 \
            nfs::tests::live_read_only_mount_retains_restriction_after_native_reconnect \
            nfs::tests::live_reconnect_uses_resolved_mount_after_discovery_path_disappears \
            nfs::tests::live_nofollow_setattr_respects_symlink_semantics \
            nfs::tests::live_guarded_setattr_handles_symlink_cohorts_on_a_bounded_stack \
            nfs::recovery::vector_recovery_tests::live_mount_reconnect_keeps_compound_limit_during_verification \
            nfs::tests::patched_nfs_nofollow_setattr_sets_symlink_timestamps

        fixture="$work/transfers"
        export_dir="$work/export/transfers-$minor"
        as_user mkdir -p "$fixture"/{whole,separate,bound}
        as_user mkdir -p "$export_dir"/{tree/nested,disjoint-posix,disjoint-auto}
        as_user bash -es -- "$export_dir" <<'TRANSFER'
printf 'top source' > "$1/tree/file"
printf 'nested source' > "$1/tree/nested/file"
printf disjoint > "$1/disjoint-posix/file"
printf disjoint > "$1/disjoint-auto/file"
TRANSFER
        timeout -k 3 15 mount -t nfs -o "$mount_options" "127.0.0.1:/transfers-$minor" "$fixture/whole"
        timeout -k 3 15 mount -t nfs -o "$mount_options" "127.0.0.1:/transfers-$minor/tree/nested" "$fixture/separate"
        mount --bind "$fixture/whole/tree/nested" "$fixture/bound"
        as_user env VFSI_TRANSFER_NFS_ROOT="$fixture" timeout -k 5 60 "$transfer_test_binary" \
            mounted_nfs_transfer_recognizes_the_same_server_subtrees --exact --ignored --nocapture
        umount "$fixture/bound" "$fixture/separate" "$fixture/whole"
        umount "$work/mount-ro"
        umount "$work/mount"
        stop_server
        continue
    fi
    if [[ $mode == replay ]]; then
        timeout 10 mkdir "$work/mount/replayed"
        test -d "$work/export/replayed"
        timeout 10 rmdir "$work/mount/replayed"
        umount "$work/mount"
        as_user python3 crates/vnfs-test-server/tests/replay.py "$minor" "$work/export"
        expected_drops=(6 38 5 29 11)
        if [[ $minor == 2 ]]; then expected_drops+=(128); fi
        diff -u <(printf '%s\n' "${expected_drops[@]}") \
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
