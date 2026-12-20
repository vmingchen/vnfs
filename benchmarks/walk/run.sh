#!/usr/bin/env bash
set -eu
unset CDPATH
here=$(cd "$(dirname "$0")" && pwd)
walkdir=${WALKDIR_SRC:-$HOME/gh/walkdir}
walkdir=$(cd -- "$walkdir" && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cat >"$tmp/Cargo.toml" <<TOML
[package]
name = "walk-comparison"
version = "0.1.0"
edition = "2024"

[dependencies]
vnfs = { path = "$here/../../crates/vnfs" }
walkdir = { path = "$walkdir" }

[[bin]]
name = "walk-comparison"
path = "$here/main.rs"
TOML
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$here/../../target}
if [[ ${1:-} == --build-only ]]; then
    cargo build --release --manifest-path "$tmp/Cargo.toml"
else
    cargo run --release --manifest-path "$tmp/Cargo.toml" -- "$@"
fi
