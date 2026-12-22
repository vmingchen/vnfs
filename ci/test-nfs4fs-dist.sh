#!/usr/bin/env bash
# Use only with a disposable writable AUTH_SYS server on loopback.
set -euo pipefail
repo=$(cd "$(dirname "$0")/.." && pwd)
(( $# >= 2 )) || exit 2
dist=$(realpath "$1")
python=$(command -v "${PYTHON:-python3}")
: "${NFS4FS_TEST_PORT:?set the port of the private test server}"
[[ $NFS4FS_TEST_PORT =~ ^[0-9]+$ ]]
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
cd "$scratch"
unset PYTHONPATH
for profile in "${@:2}"; do
    options=()
    extra=()
    case "$profile" in
        floor) options=("${PUBLISHED_ENGINE:-vfsi-fsspec==0.1.24}" fsspec==2024.12.0) ;;
        latest) ;;
        candidate) options=("${ENGINE_WHEEL:?set the matching engine wheel}"); extra=(--metrics) ;;
        published) options=("${PUBLISHED_ENGINE:?set the verified published engine wheel}"); extra=(--metrics) ;;
        *) exit 2 ;;
    esac
    "$python" -m venv "$profile"
    py="$scratch/$profile/bin/python"
    "$py" -m pip install "$dist" "${options[@]}"
    "$py" -m pip check
    "$py" -m pip freeze
    for protocol in nfs4 vfsi; do
        "$py" -I "$repo/ci/smoke-nfs4fs.py" "$protocol"
    done
    "$py" -I "$repo/ci/nfs4fs-installed.py" --port "$NFS4FS_TEST_PORT" "${extra[@]}"
done
