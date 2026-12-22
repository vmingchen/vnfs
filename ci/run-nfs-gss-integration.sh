#!/usr/bin/env bash
set -euo pipefail

repo_root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
cd "$repo_root"
fault_args=()
gss_args=()
protection=""
privacy=0
mixed=0
lifecycle_python=
case "${1:-}" in
    "") native=0 ;;
    --wheel-lifecycle)
        # Keep rpcbind, Ganesha recovery state, and the test KDC private.
        [[ $# == 2 && $2 == /* && -f $2 && -x $2 ]] || {
            echo "expected an absolute path to the installed wheel interpreter" >&2
            exit 2
        }
        exec sudo -n unshare --net --mount --pid --fork --kill-child --mount-proc \
            bash -c '
                set -euo pipefail
                ip link set lo up
                mount -t tmpfs tmpfs /run
                mount -t tmpfs tmpfs /var/lib/nfs
                mkdir /var/lib/nfs/ganesha
                rpcbind -w
                exec setpriv --reuid "$1" --regid "$2" --init-groups \
                    env "HOME=$3" bash "$4" --wheel-lifecycle-in-namespace "$5"
            ' _ "$(id -u)" "$(id -g)" "$HOME" "$repo_root/ci/run-nfs-gss-integration.sh" "$2"
        ;;
    --wheel-lifecycle-in-namespace)
        [[ $$ == 1 && $EUID != 0 ]] || {
            echo "use --wheel-lifecycle as a non-root user" >&2
            exit 2
        }
        native=0
        lifecycle_python=$2
        ;;
    --test-server) native=1 ;;
    --test-server-protection)
        native=1
        protection=${2:-krb5i}
        case "$protection" in
            krb5|krb5i) ;;
            *) echo "expected krb5 or krb5i" >&2; exit 2 ;;
        esac
        ;;
    --test-server-mixed)
        native=1
        mixed=1
        protection=krb5i
        fault_args=(--fail-on READ:1:IO --fail-on READ:3:IO
                    --fail-on READ:5:IO --fail-on READ:7:IO)
        ;;
    --test-server-faults)
        native=1
        fault_args=(--fail-on READ:1:IO --fail-on READ:3:IO)
        ;;
    --test-server-privacy)
        # Keep the kernel's rpc_pipefs, GSS daemon, and NFS mounts private.
        exec sudo -n unshare --net --mount --pid --fork --kill-child --mount-proc \
            bash -c '
                set -euo pipefail
                ip link set lo up
                mount -t tmpfs tmpfs /run
                rpcbind -w
                exec setpriv --reuid "$1" --regid "$2" --init-groups \
                    env "HOME=$3" "PATH=$4" "CARGO_TARGET_DIR=$5" "CARGO_NET_OFFLINE=$6" \
                    bash "$7" --test-server-privacy-in-namespace
            ' _ "$(id -u)" "$(id -g)" "$HOME" "$PATH" "${CARGO_TARGET_DIR:-target}" \
            "${CARGO_NET_OFFLINE:-false}" "$repo_root/ci/run-nfs-gss-integration.sh"
        ;;
    --test-server-privacy-in-namespace)
        native=1
        privacy=1
        protection=krb5p
        # Each minor version deliberately fails one REMOVE, then loses the
        # reply to the successful retry. Session replay must finish the retry.
        fault_args=(--fail-on REMOVE:1:IO --fail-on REMOVE:3:IO
                    --drop-reply-on REMOVE:1 --drop-reply-on REMOVE:2)
        ;;
    *) echo "usage: $0 [--wheel-lifecycle /path/to/python | --test-server | --test-server-faults | --test-server-protection [krb5|krb5i] | --test-server-privacy | --test-server-mixed]" >&2; exit 2 ;;
esac
if [[ -n $protection ]]; then gss_args+=(--gss-protection "$protection"); fi
if ((mixed)); then gss_args+=(--sec-type sys); fi
if ((native)); then
    cargo build --locked -p vnfs-test-server --features rpcsec-gss
fi
state_dir=$(mktemp -d "${TMPDIR:-/tmp}/vnfs-gss.XXXXXX")
if ((native)); then
    export_dir="$state_dir/export"
    mkdir "$export_dir"
elif [[ -n $lifecycle_python ]]; then
    # VFS needs a backing filesystem with persistent file handles (e.g. ext4).
    export_dir=$(mktemp -d /var/tmp/vnfs-gss.XXXXXX)
else
    sudo install -d -m 755 /export
    export_dir=$(sudo mktemp -d /export/vnfs-gss.XXXXXX)
fi
server_log="$state_dir/nfs.log"
kdc_pid=
server_pid=
gssd_launcher=

free_tcp_port() {
    python3 - <<'PY'
import socket
sock = socket.socket()
sock.bind(("127.0.0.1", 0))
print(sock.getsockname()[1])
sock.close()
PY
}

nfs_port=$(free_tcp_port)
kdc_port=$(free_tcp_port)
while [[ "$kdc_port" == "$nfs_port" ]]; do
    kdc_port=$(free_tcp_port)
done
gss_host="127.0.0.1:$nfs_port"

cleanup() {
    status=$?
    if ((privacy)); then
        if ((status)) && [[ -f "$state_dir/gssd.log" ]]; then
            tail -n 80 "$state_dir/gssd.log"
        fi
        if mountpoint -q "$state_dir/mount"; then
            sudo -n umount -l "$state_dir/mount"
        fi
        if [[ -f "$state_dir/gssd.pid" ]]; then
            sudo -n kill "$(cat "$state_dir/gssd.pid")" 2>/dev/null || true
        fi
        if [[ -n "$gssd_launcher" ]]; then
            wait "$gssd_launcher" 2>/dev/null || true
        fi
        if mountpoint -q "$state_dir/pipefs"; then
            sudo -n umount "$state_dir/pipefs"
        fi
        sudo -n rm -f -- "$state_dir/krb5cc_0"
    fi
    if [[ -n "$server_pid" ]]; then
        if ((native)); then
            kill "$server_pid" 2>/dev/null || true
        else
            sudo kill "$server_pid" 2>/dev/null || true
        fi
        wait "$server_pid" 2>/dev/null || true
    fi
    if [[ -n "$kdc_pid" ]]; then
        kill "$kdc_pid" 2>/dev/null || true
        wait "$kdc_pid" 2>/dev/null || true
    fi
    if [[ $status -ne 0 ]]; then
        test ! -e "$state_dir/kdc.log" || tail -n 200 "$state_dir/kdc.log"
        if [[ -e "$server_log" ]]; then
            if ((native)); then tail -n 200 "$server_log"; else sudo tail -n 200 "$server_log"; fi
        fi
        test ! -e "$state_dir/client-krb5.trace" || tail -n 200 "$state_dir/client-krb5.trace"
    fi
    if ((!native)); then sudo rm -rf -- "$export_dir"; fi
    rm -rf -- "$state_dir"
    exit "$status"
}
trap cleanup EXIT

install -m 600 "$repo_root/ci/nfs-gss/krb5.conf" "$state_dir/krb5.conf"
install -m 600 "$repo_root/ci/nfs-gss/kdc.conf" "$state_dir/kdc.conf"
sed -i \
    -e "s|/tmp/vnfs-gss|$state_dir|g" \
    -e "s|61088|$kdc_port|g" \
    "$state_dir/krb5.conf" "$state_dir/kdc.conf"
if ((!native)); then
    if [[ -z $lifecycle_python ]]; then sudo chmod 777 "$export_dir"; fi
    install -m 600 "$repo_root/ci/nfs-gss/ganesha.conf" "$state_dir/ganesha.conf"
    sed -i \
        -e "s|/tmp/vnfs-gss|$state_dir|g" \
        -e "s|/export/vnfs-gss-test|$export_dir|g" \
        -e "s|NFS_Port = 2049;|NFS_Port = $nfs_port;|" \
        "$state_dir/ganesha.conf"
    if [[ -n $lifecycle_python ]]; then
        sed -i \
            -e 's/Minor_Versions = 1;/Minor_Versions = 1, 2;/' \
            -e 's/Access_Type = RW;/Access_Type = RO;/' \
            -e "s/Anonymous_Uid = 1000;/Anonymous_Uid = $(id -u);/" \
            -e "s/Anonymous_Gid = 1000;/Anonymous_Gid = $(id -g);/" \
            -e '/Access_Type = RO;/a\    Attr_Expiration_Time = 0;' \
            "$state_dir/ganesha.conf"
    fi
fi

export KRB5_CONFIG="$state_dir/krb5.conf"
export KRB5_KDC_PROFILE="$state_dir/kdc.conf"
export KRB5CCNAME="FILE:$state_dir/client.ccache"

kdb5_util create -s -P vnfs-master -r VFSI.TEST
kadmin.local -r VFSI.TEST -q "addprinc -pw vnfs-client vnfs-client@VFSI.TEST"
kadmin.local -r VFSI.TEST -q "addprinc -randkey nfs/localhost@VFSI.TEST"
kadmin.local -r VFSI.TEST -q "addprinc -randkey nfs/localhost.@VFSI.TEST"
kadmin.local -r VFSI.TEST -q "ktadd -k $state_dir/server.keytab nfs/localhost@VFSI.TEST"
kadmin.local -r VFSI.TEST -q "ktadd -k $state_dir/server.keytab nfs/localhost.@VFSI.TEST"

krb5kdc -n -P "$state_dir/kdc.pid" >"$state_dir/kdc.log" 2>&1 &
kdc_pid=$!
for _ in {1..50}; do
    kill -0 "$kdc_pid" 2>/dev/null || break
    printf 'vnfs-client\n' | kinit vnfs-client@VFSI.TEST 2>/dev/null && break
    sleep 0.1
done
klist -s || {
    echo "failed to obtain the integration-test Kerberos ticket" >&2
    exit 1
}

if [[ -n $lifecycle_python ]]; then
    # Tighten the skew for both GSS peers. Keep KDC renewal grace unchanged.
    sed '/^\[libdefaults\]/a\    clockskew = 1' "$KRB5_CONFIG" >"$state_dir/peers.conf"
    export KRB5_CONFIG="$state_dir/peers.conf"
    export KRB5_CLIENT_KTNAME="FILE:$state_dir/no-client.keytab"
fi

if ((native)); then
    KRB5_KTNAME="FILE:$state_dir/server.keytab" \
        "${CARGO_TARGET_DIR:-target}/debug/vnfs-test-server" --rw --gss nfs@localhost. \
        "${gss_args[@]}" "${fault_args[@]}" "$export_dir" "$gss_host" >"$server_log" 2>&1 &
else
    ganesha_env=()
    if [[ -n $lifecycle_python ]]; then ganesha_env+=("KRB5RCACHEDIR=$state_dir"); fi
    sudo install -d -m 755 /run/ganesha
    sudo env \
        KRB5_CONFIG="$KRB5_CONFIG" \
        "${ganesha_env[@]}" \
        KRB5_KTNAME="FILE:$state_dir/server.keytab" \
        LD_LIBRARY_PATH="${GANESHA_LIBRARY_PATH:-}" \
        "${GANESHA_BIN:-ganesha.nfsd}" -F -p "$state_dir/ganesha.pid" \
        -L "$server_log" -f "$state_dir/ganesha.conf" &
fi
server_pid=$!
for _ in {1..100}; do
    if { ((native)) && ! kill -0 "$server_pid"; } 2>/dev/null ||
        { ((!native)) && ! sudo kill -0 "$server_pid"; } 2>/dev/null; then
        echo "NFS server exited during RPCSEC_GSS startup" >&2
        exit 1
    fi
    if timeout 1 bash -c ": </dev/tcp/127.0.0.1/$nfs_port" 2>/dev/null; then
        break
    fi
    sleep 0.1
done
timeout 1 bash -c ": </dev/tcp/127.0.0.1/$nfs_port"
if ((!native)) && sudo grep -Eq "No export entries found|Failed to load FSAL|Errors processing block" \
    "$server_log"; then
    echo "Ganesha did not load the RPCSEC_GSS test export" >&2
    exit 1
fi

if [[ -n $lifecycle_python ]]; then
    cd "$state_dir"
    ganesha.nfsd -v
    timeout -k 5 90 "$lifecycle_python" -IBu "$repo_root/ci/nfs-gss/lifecycle.py" "$nfs_port" "$export_dir"
    exit 0
fi

if ((native)); then
    unix_security=
    if ((mixed)); then unix_security=sys; fi
    python3 -B crates/vnfs-test-server/tests/protocol.py kerberos-discovery \
        "$nfs_port" "$export_dir" "$protection" "$unix_security"
fi

if ((privacy)); then
    printf 'authenticated mount data\n' >"$export_dir/kernel-payload"
    mkdir "$state_dir/pipefs" "$state_dir/mount"
    # rpc.gssd discovers credentials by UID. The mount upcall uses the root
    # cache and file operations below use the runner's own cache.
    cp "$state_dir/client.ccache" "$state_dir/krb5cc_$(id -u)"
    sudo -n install -o root -m 600 "$state_dir/client.ccache" "$state_dir/krb5cc_0"
    sudo -n mount -t rpc_pipefs rpc_pipefs "$state_dir/pipefs"
    sudo -n env KRB5_CONFIG="$KRB5_CONFIG" bash -c '
        printf "%s\n" "$$" >"$1/gssd.pid"
        exec rpc.gssd -f -n -vvv -p "$1/pipefs" -d "$1" -k "$1/server.keytab" -t 10
    ' _ "$state_dir" >"$state_dir/gssd.log" 2>&1 &
    gssd_launcher=$!
    for minor in 1 2; do
        timeout -k 2 15 sudo -n mount -t nfs -o \
            "vers=4.$minor,sec=krb5p,proto=tcp,port=$nfs_port,addr=127.0.0.1,nosharecache,soft,timeo=5,retrans=2" \
            localhost:/ "$state_dir/mount"
        test "$(timeout 6 cat "$state_dir/mount/kernel-payload")" = 'authenticated mount data'
        timeout 6 sh -c 'printf privacy >"$1/private-write"' _ "$state_dir/mount"
        test "$(cat "$export_dir/private-write")" = privacy
        timeout 6 python3 - "$state_dir/mount/private-write" <<'PYREMOVE'
import errno
import os
import sys

try:
    os.unlink(sys.argv[1])
except OSError as error:
    if error.errno != errno.EIO:
        raise
else:
    raise AssertionError("REMOVE succeeded despite the injected NFS error")
PYREMOVE
        test "$(cat "$export_dir/private-write")" = privacy
        timeout 10 rm "$state_dir/mount/private-write"
        test ! -e "$export_dir/private-write"
        sudo -n umount "$state_dir/mount"
        echo "Linux NFSv4.$minor recovered from an encrypted REMOVE failure and reply loss"
    done
    test "$(grep -c '^FAULT dropped reply after operation 28$' "$server_log")" -eq 2
    exit 0
fi

if ((${#fault_args[@]})); then
    python3 - "$export_dir/data" <<'PYTHON'
from pathlib import Path
import sys

Path(sys.argv[1]).write_bytes(bytes(range(17)))
PYTHON
    read_test=(cargo test -p vnfs-test-server --locked --features rpcsec-gss --test live
               injected_read_failure -- --ignored --exact)
    export VFSI_TEST_SERVER_ENDPOINT="$gss_host" KRB5_TRACE="$state_dir/client-krb5.trace"
    for minor in 1 2; do
        export VFSI_TEST_SERVER_MINOR="$minor"
        if ((mixed)); then
            env -u VFSI_TEST_SERVER_GSS_SERVICE "${read_test[@]}"
        fi
        VFSI_TEST_SERVER_GSS_SERVICE=nfs@localhost. "${read_test[@]}"
    done
    if ((mixed)); then
        VNFS_GSS_INTEGRATION=1 VNFS_GSS_PROTECTION="$protection" VNFS_GSS_HOST="$gss_host" \
        VNFS_GSS_SERVICE=nfs@localhost. \
            cargo test -p vnfs --test nfs_gss --features rpcsec-gss \
                supported_rpcsec_gss_protection_levels_access_the_export -- --ignored --exact
    fi
    exit 0
fi

if [[ -z "${NFS4FS_WHEEL:-}" ]]; then
# The trailing dot makes the host name absolute. Without it, some CI runners
# append their cloud search domain before requesting the service ticket.
VNFS_GSS_INTEGRATION=1 \
VNFS_GSS_PROTECTION="$protection" \
VNFS_GSS_HOST="$gss_host" \
VNFS_GSS_SERVICE=nfs@localhost. \
KRB5_TRACE="$state_dir/client-krb5.trace" \
MALLOC_PERTURB_=165 \
cargo test -p vnfs --test nfs_gss --features rpcsec-gss -- --ignored --skip renewable_ticket_allows_reconnect_after_ticket_expiry --test-threads=1

if [[ -n $protection ]]; then exit 0; fi

# Verify renewal and reconnect when the original TGT is expired but renewable.
expiry_ccache="FILE:$state_dir/expiry.ccache"
printf 'vnfs-client\n' | \
    KRB5CCNAME="$expiry_ccache" kinit -l 1m -r 2h vnfs-client@VFSI.TEST
VNFS_GSS_HOST="$gss_host" \
VNFS_GSS_SERVICE=nfs@localhost. \
VNFS_GSS_EXPIRY_INTEGRATION=1 \
KRB5CCNAME="$expiry_ccache" \
KRB5_TRACE="$state_dir/expiry-krb5.trace" \
cargo test -p vnfs --test nfs_gss --features rpcsec-gss \
    renewable_ticket_allows_reconnect_after_ticket_expiry -- --ignored --exact --test-threads=1
fi

# The Python/maturin coverage is skipped by the scheduled libntirpc-abi job,
# which only needs the Rust client to negotiate RPCSEC_GSS at runtime.
if [[ -z "${VNFS_GSS_SKIP_PYTHON:-}" ]]; then
    python3 -m venv "$state_dir/python"
    if [[ -n "${NFS4FS_WHEEL:-}" ]]; then
        test -f "$NFS4FS_WHEEL"
        if [[ -n "${VFSI_FSSPEC_WHEEL:-}" ]]; then
            test -f "$VFSI_FSSPEC_WHEEL"
            "$state_dir/python/bin/pip" install -q "$VFSI_FSSPEC_WHEEL" "$NFS4FS_WHEEL"
        else
            "$state_dir/python/bin/pip" install -q "$NFS4FS_WHEEL"
        fi
        "$state_dir/python/bin/pip" check
    else
        "$state_dir/python/bin/pip" install -q 'maturin==1.14.1' \
            'fsspec>=2024.12.0,<2027.0.0'
        "$state_dir/python/bin/pip" install -q -e adapters/vfsi-fsspec
        (
            cd adapters/nfs4fs
            VIRTUAL_ENV="$state_dir/python" "$state_dir/python/bin/maturin" develop -q
        )
    fi
    (
    cd "$state_dir"
    VNFS_GSS_HOST="$gss_host" python/bin/python - <<'PY'
import os
import fsspec

for authentication in ("krb5", "krb5i"):
    fs = fsspec.filesystem(
        "nfs4",
        host=os.environ["VNFS_GSS_HOST"],
        auth=authentication,
        service_principal="nfs@localhost.",
        skip_instance_cache=True,
    )
    path = f"/python-{authentication}"
    fs.pipe_file(path, authentication.encode())
    assert fs.cat_file(path) == authentication.encode()
    fs.close()
PY
    )
fi
