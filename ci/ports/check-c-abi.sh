#!/usr/bin/env bash
set -euo pipefail
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd)
library=$(realpath "${1:?path to libvfsi_c.so}")
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cc -Wall -Wextra -Werror -I "$root/bindings/c/include" \
    "$root/bindings/c/tests/dynamic-loader.c" -ldl -o "$work/loader"
"$work/loader"
cat >"$work/current.c" <<'C'
#include <assert.h>
#include <vfsi_dynamic.h>
int main(int argc, char **argv) {
    vfsi_dynamic_api api;
    assert(argc == 2);
    void *handle = dlopen(argv[1], RTLD_NOW | RTLD_LOCAL);
    assert(handle && vfsi_dynamic_load(&api, handle) == 0);
    assert(api.vlist && api.listing_free);
    assert(api.vprefetch_entries && api.vread_each && vfsi_has_directory_cursors(&api));
    assert(!dlsym(handle, "vfsi_listdirs") && !dlsym(handle, "vfsi_listdirs_with_ids"));
    assert(!dlsym(handle, "vfsi_listdirs_from_cursors") &&
           !dlsym(handle, "vfsi_listdirs_from_cursors_with_ids"));
    assert(!dlsym(handle, "vfsi_read_paths") && !dlsym(handle, "vfsi_read_paths_with_limit"));
    assert(!dlsym(handle, "vfsi_nfs_open_mount"));
    return dlclose(handle);
}
C
cc -Wall -Wextra -Werror -I "$root/bindings/c/include" "$work/current.c" -ldl -o "$work/current"
"$work/current" "$library"
# This client has no dependency on today's generated public header.
cc -Wall -Wextra -Werror "$root/bindings/c/tests/abi-v4-client.c" \
    "$library" -Wl,-rpath,"$(dirname "$library")" -o "$work/layout-client"
mkdir "$work/root"
printf abc >"$work/root/input"
"$work/layout-client" "$work/root"
: >"$work/root/empty"
cc -std=c11 -Wall -Wextra -Werror -I "$root/bindings/c/include" \
    "$root/bindings/c/tests/prefetch.c" "$library" -Wl,-rpath,"$(dirname "$library")" -o "$work/prefetch"
"$work/prefetch" "$work/root"
