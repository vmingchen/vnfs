#!/usr/bin/env bash
# Use a disposable Linux VM. The runner manages its own loopback-only
# kernel server inside private network, PID and mount namespaces.
set -euo pipefail
cd "$(dirname "$0")/.."
python=${1:?pass the absolute path to a Python interpreter with nfs4fs and pytest}
[[ $python = /* && -x $python && $EUID != 0 ]] || exit 2
# Refuse to operate on a host that already serves NFS, even though the
# fixture mounts its own nfsd control filesystem after changing namespaces.
if [[ -e /proc/fs/nfsd/threads ]] && [[ $(sudo -n cat /proc/fs/nfsd/threads) != 0 ]]; then
    echo "Use a disposable VM with no running NFS server" >&2
    exit 2
fi
# Filehandle-based exports require a suitable backing filesystem.
work=$(mktemp -d /var/tmp/nfs4fs-nfsd.XXXXXXXX)
trap 'rm -rf -- "$work"' EXIT
mkdir "$work/export" "$work/mount"
chmod 755 "$work/export"
sudo -n unshare --net --mount --propagation private --pid --fork --kill-child --mount-proc \
    bash -s -- "$work" "$python" "$(id -u)" "$(id -g)" "$HOME" <<'FIXTURE'
set -euo pipefail
work=$1 python=$2 uid=$3 gid=$4
user=(setpriv --reuid "$uid" --regid "$gid" --init-groups env HOME="$5")
ip link set lo up
mount -t tmpfs tmpfs /run
mount -t tmpfs tmpfs /var/lib/nfs
mkdir /var/lib/nfs/{v4recovery,nfsdcld}
touch /var/lib/nfs/{etab,rmtab}
mount -t nfsd nfsd /proc/fs/nfsd
test "$(cat /proc/fs/nfsd/threads)" = 0
rpcbind -w
rpc.mountd -N 3
exportfs -i -o rw,sync,insecure,root_squash,no_subtree_check,fsid=0,sec=sys 127.0.0.1:"$work/export"
cleanup() {
    if mountpoint -q "$work/mount"; then umount -l "$work/mount"; fi
    echo 0 >/proc/fs/nfsd/threads
}
trap cleanup EXIT
start() {
    rpc.nfsd -N 3 -G 10 -L 10 4
    for _ in {1..60}; do
        if grep -q '^Y' /proc/fs/nfsd/v4_end_grace; then return; fi
        sleep .5
    done
    echo "nfsd did not leave grace" >&2
    exit 1
}
start
for minor in 1 2; do
    export VFSI_NFS_REQUIRED=1 VFSI_NFS_MINOR=$minor VFSI_NFS_SERVER=127.0.0.1:2049
    export VFSI_NFS_TEST_ROOT=qualification
    "${user[@]}" "$python" -m pytest -p no:cacheprovider -q \
        adapters/nfs4fs/tests/test_production_contract.py
    mount -t nfs4 -o vers=4.$minor,nosharecache,nosuid,nodev,proto=tcp,sec=sys \
        127.0.0.1:/ "$work/mount"
    "${user[@]}" "$python" ci/qualify-nfs4fs-consistency.py \
        --server "$VFSI_NFS_SERVER" --minor "$minor" --root '' --mount "$work/mount"
    umount "$work/mount"

    control="$work/restart-$minor"
    "${user[@]}" mkdir "$control"
    "${user[@]}" NFS4FS_RECOVERY_CONTROL_DIR="$control" timeout 120 "$python" -m pytest \
        -p no:cacheprovider -q adapters/nfs4fs/tests/test_nfs_integration.py::test_python_reader_recovers_across_server_restart &
    reader=$!
    for _ in {1..120}; do
        if test -e "$control/ready" || ! kill -0 "$reader"; then break; fi
        sleep .25
    done
    test -e "$control/ready"
    echo 0 >/proc/fs/nfsd/threads
    start
    "${user[@]}" touch "$control/continue"
    wait "$reader"
done
FIXTURE
