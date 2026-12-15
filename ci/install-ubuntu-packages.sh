#!/usr/bin/env bash
# All CI dependencies come from Ubuntu. Unrelated third-party feeds on hosted
# runners can fail an otherwise valid update, even when we use none of their packages.
set -euo pipefail

sources=/etc/apt/sources.list.d/ubuntu.sources
if [[ ! -s "$sources" ]]; then
    sources=/etc/apt/sources.list
fi
[[ -s "$sources" ]] || { echo "Missing Ubuntu package sources" >&2; exit 1; }
apt=(sudo apt-get -o "Dir::Etc::sourcelist=$sources" -o Dir::Etc::sourceparts=-)
"${apt[@]}" update
"${apt[@]}" install -y "$@"
