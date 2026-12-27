#include <assert.h>
#include <errno.h>
#include <stdlib.h>
#include <string.h>
#include <vfsi.h>

int main(int argc, char **argv) {
    assert(argc == 2);
    struct vfsi_fs *fs = NULL;
    assert(vfsi_local_open(argv[1], &fs) == 0);
    struct vfsi_attrs file = { .struct_size = sizeof(file), .abi_version = VFSI_ABI_VERSION,
        .returned = VFSI_ATTR_MODE | VFSI_ATTR_SIZE, .ftype = VFSI_FTYPE_REGULAR, .size = 3 };
    struct vfsi_attrs unknown = file, empty = file, big = file;
    unknown.returned &= ~VFSI_ATTR_SIZE;
    empty.size = 0;
    big.size = 10;
    struct vfsi_prefetch_op ops[] = {
        {0}, {.path="/input", .attrs=&unknown}, {.path="/input", .attrs=&big},
        {.path="/missing", .attrs=&file}, {.path="/input", .attrs=&file},
        {.path="/empty", .attrs=&empty}, {.path="/input", .attrs=&file},
        {.path="/input", .attrs=&file}
    };
    size_t remaining = 9;
    assert(vfsi_vprefetch_entries(fs, ops, 8, &remaining, 3) == 0);
    assert(remaining == 3 && ops[3].err_no == ENOENT);
    assert(!ops[0].data && !ops[1].data && !ops[2].data && !ops[3].data && !ops[7].data);
    assert(ops[5].data && !ops[5].len);
    assert(ops[4].data != ops[6].data);
    vfsi_free(fs);
    for (size_t i = 4; i <= 6; ++i) {
        if (i != 5) assert(ops[i].len == 3 && !memcmp(ops[i].data, "abc", 3));
        free(ops[i].data);
    }
    return 0;
}
