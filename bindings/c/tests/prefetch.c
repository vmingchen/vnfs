#include <vfsi_prefetch.h>
#include <assert.h>

static int calls;
static const char *entry(size_t i, const struct vfsi_attrs **out, void *data) {
    (void)data;
    static struct vfsi_attrs a = { .struct_size = sizeof(a), .abi_version = VFSI_ABI_VERSION,
                                   .ftype = VFSI_FTYPE_REGULAR };
    a.returned = i == 1 ? 0 : VFSI_ATTR_SIZE;
    a.size = i == 2 ? 7 : 2;
    *out = &a;
    return i ? "small" : NULL;
}
static void store(size_t i, const uint8_t *bytes, size_t len, void *data) {
    (void)data;
    assert(i == 3 && len == 2 && !memcmp(bytes, "ok", 2));
    ++calls;
}
static struct vfsi_result read_batch(struct vfsi_fs *fs, const char *const *paths, size_t n,
    size_t total, size_t limit, vfsi_indexed_read_paths_cb cb, void *data,
    struct vfsi_result *results) {
    (void)fs; (void)results;
    assert(n == 2 && !strcmp(paths[0], "small") && total == 5 && limit == 3);
    cb(0, (const uint8_t *)"ok", 2, data);
    /* The other item fails and consumes no budget. */
    return (struct vfsi_result){ .category = VFSI_ERROR_NONE };
}
int main(void) {
    vfsi_dynamic_api api = { .vread_each = read_batch };
    size_t remaining = 5, delivered = 0;
    assert(!vfsi_vprefetch_entries(&api, (void *)&api, 6, &remaining, 3,
                                    entry, store, NULL, &delivered));
    assert(calls == 1 && delivered == 1 && remaining == 3);
    return 0;
}
