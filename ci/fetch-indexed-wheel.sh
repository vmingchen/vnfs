#!/usr/bin/env bash
# PyPI's simple index can lag its JSON endpoint after an upload. Callers
# compare the downloaded wheel with the approved artifact before installing.
set -euo pipefail
python=${1:?python executable}
dest=${2:?destination}
requirement=${3:?pinned package}
for delay in 0 10 20 40 60 90; do
    sleep "$delay"
    if "$python" -m pip download --no-cache-dir --no-deps --only-binary=:all: -d "$dest" "$requirement"; then
        exit 0
    fi
done
exit 1
