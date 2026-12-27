#include <assert.h>
#include <vfsi_snapshot.h>

static int released, incomplete;
static char seed;
static void release(struct vfsi_dir_cursor *cursor) {
    assert(cursor == (void *)&seed);
    ++released;
}
static int list(struct vfsi_fs *fs, const char *const *dirs, struct vfsi_dir_cursor **seeds,
                size_t count, const struct vfsi_listing_options *options, uint32_t flags,
                vfsi_vlist_cb cb, void *data, struct vfsi_listing_result *results) {
    (void)fs; (void)seeds; (void)options;
    assert(count == 2 && flags == VFSI_LIST_CHILDREN);
    struct vfsi_attrs attrs = { .struct_size = sizeof(attrs), .abi_version = VFSI_ABI_VERSION,
                                .ftype = VFSI_FTYPE_DIRECTORY, .returned = VFSI_ATTR_MODE };
    if (!cb(1, dirs[1], "child", &attrs, (void *)0, (void *)&seed, data)) return 0;
    results[1].delivered = 1;
    results[0].completion = VFSI_LISTING_COMPLETE;
    if (!incomplete) results[1].completion = VFSI_LISTING_COMPLETE;
    return 0;
}
int main(void) {
    vfsi_dynamic_api api = { .vlist = list, .dir_cursor_free = release };
    struct vfsi_snapshot a = {0}, b = {0}, *out[] = {&a, &b};
    const char *paths[] = {"/empty", "/dir"};
    struct vfsi_dir_cursor *seeds[2] = {0};
    struct vfsi_listing_options options = { .max_entries = 1, .max_path_bytes = 10,
                                            .attributes = VFSI_ATTR_MODE };
    assert(!vfsi_vsnapshot(&api, NULL, paths, seeds, 2, &options, 11, out));
    vfsi_snapshot_free(&api, &a);
    assert(b.count == 1 && b.path_bytes == 10 && !strcmp(vfsi_snapshot_name(&b, 0), "child"));
    struct vfsi_dir_cursor *child = vfsi_snapshot_take(&b.entries[0]);
    vfsi_snapshot_free(&api, &b);
    assert(!released);
    release(child);
    incomplete = 1;
    assert(vfsi_vsnapshot(&api, NULL, paths, seeds, 2, &options, 11, out) == EIO);
    assert(released == 2 && !b.entries && !b.names);
    assert(vfsi_vsnapshot(&api, NULL, paths, seeds, 2, &options, 10, out) == ENAMETOOLONG);
    assert(released == 3 && !b.entries);
    options.max_path_bytes = 9;
    assert(vfsi_vsnapshot(&api, NULL, paths, seeds, 2, &options, 11, out) == EFBIG);
    assert(released == 4 && !b.entries);
    return 0;
}
