#!/bin/sh
# Native C/C++ header, optional-loader, and stat-projection checks; no Rust SDK build.
set -eu
root=$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)
work=$(mktemp -d "${TMPDIR:-/tmp}/vfsi-c-headers.XXXXXXXX")
trap 'rm -rf "$work"' EXIT HUP INT TERM
cat >"$work/headers.c" <<'C'
#define _DEFAULT_SOURCE 1
#define _XOPEN_SOURCE 700
#define _POSIX_C_SOURCE 200809L
#include <vfsi.h>
#include <vfsi_dynamic.h>
#include <vfsi_mount.h>
#include <vfsi_posix.h>
#include <vfsi_snapshot.h>
#if !defined(VFSI_ABI_VERSION) || VFSI_ABI_VERSION != 4
#error "Expected VFSI ABI version 4"
#endif
C
# Catch missing declarations before the live backend jobs build the smoke test.
"${CC:-cc}" -Wall -Wextra -Werror -I "$root/bindings/c/include" \
    -fsyntax-only "$root/bindings/c/tests/smoke.c"
for standard in c99 c11; do
    "${CC:-cc}" -std="$standard" -Wall -Wextra -Werror \
        -I "$root/bindings/c/include" -fsyntax-only "$work/headers.c"
done
"${CXX:-c++}" -std=c++11 -Wall -Wextra -Werror -x c++ \
    -I "$root/bindings/c/include" -fsyntax-only "$work/headers.c"
for test in posix-fields dynamic-loader snapshot mount-options; do
    "${CC:-cc}" -std=c11 -Wall -Wextra -Werror \
        -I "$root/bindings/c/include" "$root/bindings/c/tests/$test.c" -o "$work/$test"
    "$work/$test"
done
# glibc hides the file type constants in a strict POSIX.1-2008 translation unit.
"${CC:-cc}" -std=c11 -DVFSI_TEST_STRICT_POSIX -Wall -Wextra -Werror \
    -I "$root/bindings/c/include" "$root/bindings/c/tests/posix-fields.c" -o "$work/strict-fields"
"$work/strict-fields"
# Darwin changes struct stat's timestamp members when strict POSIX is selected.
# Exercise its extension layout as well as the strict layout tested above.
"${CC:-cc}" -std=c11 -D_DARWIN_C_SOURCE -Wall -Wextra -Werror \
    -I "$root/bindings/c/include" "$root/bindings/c/tests/posix-fields.c" -o "$work/darwin-fields"
"$work/darwin-fields"
printf '%s\n' 'Native C99/C11/C++ headers, optional loader, and POSIX fields passed.'
