#!/usr/bin/env bash
# Native runner, loopback only. A failed bind must never select another export.
set -euo pipefail
cargo build --locked -p vnfs-test-server
work=$(mktemp -d)
target=${CARGO_TARGET_DIR:-target}
"$target/debug/vnfs-test-server" --rw "$work" 127.0.0.1:0 >"$work.log" 2>&1 &
pid=$!
cleanup() {
    kill "$pid" 2>/dev/null || true
    wait "$pid" || true
    rm -rf -- "$work" "$work.log"
}
trap cleanup EXIT
for _ in {1..100}; do
    if grep -q '^LISTEN ' "$work.log"; then break; fi
    kill -0 "$pid"
    sleep .1
done
grep '^LISTEN ' "$work.log"
kill -0 "$pid"
NFS4FS_TEST_PORT=$(sed -n 's/^LISTEN 127[.]0[.]0[.]1:\([0-9]*\)$/\1/p' "$work.log")
export NFS4FS_TEST_PORT
bash ci/test-nfs4fs-dist.sh "$@"
