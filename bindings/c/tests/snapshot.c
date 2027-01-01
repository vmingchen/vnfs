#include <assert.h>
#include <vfsi_snapshot.h>

static int released, incomplete;
static size_t name_len = 5;
static char seed;
static void release(struct vfsi_dir_cursor *cursor) {
    assert(cursor == (void *)&seed);
    ++released;
}
static struct vfsi_entry row;
static void clear(struct vfsi_listing *s) {
    if (s->count && s->entries->cursor) release(s->entries->cursor);
    memset(s, 0, sizeof(*s));
}
static int list(struct vfsi_fs *fs, const char *const *dirs, struct vfsi_dir_cursor **seeds,
                size_t count, const struct vfsi_listing_options *options, uint32_t flags,
                struct vfsi_listing *results) {
    (void)fs; (void)dirs; (void)seeds; (void)options;
    assert(count == 2 && flags == VFSI_LIST_CHILDREN);
    for (size_t i = 0; i < count; ++i) {
        assert(!results[i].storage && !results[i].entries);
        assert(!results[i].count && !results[i].path_bytes);
    }
    row = (struct vfsi_entry){ .name="child", .name_len=name_len, .cursor=(void *)&seed,
        .attrs={.struct_size=sizeof(row.attrs), .abi_version=VFSI_ABI_VERSION,
                .ftype=VFSI_FTYPE_DIRECTORY, .returned=VFSI_ATTR_MODE} };
    if (!incomplete) results[0].storage=(void *)&seed;
    results[1]=(struct vfsi_listing){.entries=&row, .count=1, .path_bytes=10, .storage=(void *)&seed};
    return 0;
}
int main(void) {
    vfsi_dynamic_api api = { .vlist = list, .listing_free = clear, .dir_cursor_free = release };
    struct vfsi_listing a = {0}, b = {0}, *out[] = {&a, &b};
    const char *paths[] = {"/empty", "/dir"};
    struct vfsi_dir_cursor *seeds[2] = {0};
    struct vfsi_listing_options options = { .max_entries = 1, .max_path_bytes = 10,
                                            .attributes = VFSI_ATTR_MODE };
    assert(!vfsi_vsnapshot(&api, NULL, paths, seeds, 2, &options, 11, out));
    clear(&a);
    assert(b.count == 1 && b.path_bytes == 10 && !strcmp(b.entries[0].name, "child"));
    struct vfsi_dir_cursor *child = vfsi_listing_take_cursor(&b.entries[0]);
    clear(&b);
    assert(!released);
    release(child);
    incomplete = 1;
    assert(vfsi_vsnapshot(&api, NULL, paths, seeds, 2, &options, 11, out) == EIO);
    incomplete = 0;
    assert(released == 2 && !b.entries && !b.storage);
    assert(vfsi_vsnapshot(&api, NULL, paths, seeds, 2, &options, 10, out) == ENAMETOOLONG);
    assert(released == 3 && !b.entries);
    options.max_path_bytes = 9;
    assert(vfsi_vsnapshot(&api, NULL, paths, seeds, 2, &options, 11, out) == EFBIG);
    assert(released == 4 && !b.entries);
    options.max_path_bytes = 10;
    options.attributes |= VFSI_ATTR_SIZE;
    assert(vfsi_vsnapshot(&api, NULL, paths, seeds, 2, &options, 11, out) == EIO);
    assert(released == 5 && !a.storage && !b.storage);
    options.attributes = 0;
    options.optional_attributes = VFSI_ATTR_SIZE;
    name_len = 4;
    assert(vfsi_vsnapshot(&api, NULL, paths, seeds, 2, &options, 11, out) == EIO);
    assert(released == 6 && !a.storage && !b.storage);
    name_len = 5;
    assert(!vfsi_vsnapshot(&api, NULL, paths, seeds, 2, &options, 11, out));
    clear(&a);
    clear(&b);
    assert(released == 7);
    return 0;
}
