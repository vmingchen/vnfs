/* Inject aggregate limits at the cursor API used by both ports. */
#include <vfsi.h>
#include <dlfcn.h>
#include <stdlib.h>
#include <stdio.h>
#include <string.h>
#include <errno.h>

static void *symbol(const char *name)
{
    static void *handle;
    void *result;
    if (!handle) handle = dlopen(getenv("VFSI_REAL_LIBRARY"), RTLD_NOW | RTLD_LOCAL);
    result = handle ? dlsym(handle, name) : NULL;
    if (!result) { fprintf(stderr, "missing test adapter symbol: %s\n", name); abort(); }
    return result;
}
#define REAL(name) ((__typeof__(&name))symbol(#name))
uint32_t vfsi_abi_version(void) { return VFSI_ABI_VERSION; }
int vfsi_dummy_open_mount(const char *root, const char *mount, struct vfsi_fs **out)
{ return REAL(vfsi_dummy_open_mount)(root, mount, out); }
int vfsi_nfs_open_mount_export(const char *host, const char *root, const char *mount, struct vfsi_fs **out)
{ return REAL(vfsi_nfs_open_mount_export)(host, root, mount, out); }
void vfsi_free(struct vfsi_fs *fs) { REAL(vfsi_free)(fs); }
void vfsi_dir_cursor_free(struct vfsi_dir_cursor *c) { REAL(vfsi_dir_cursor_free)(c); }
struct vfsi_result vfsi_read_paths_each(struct vfsi_fs *fs, const char *const *paths,
    size_t count, size_t total, size_t limit, vfsi_indexed_read_paths_cb cb,
    void *data, struct vfsi_result *results)
{ return REAL(vfsi_read_paths_each)(fs, paths, count, total, limit, cb, data, results); }

int vfsi_listdirs_from_cursors_with_ids(struct vfsi_fs *fs, const char *const *dirs,
    struct vfsi_dir_cursor **seeds, size_t count, const struct vfsi_listing_options *options,
    vfsi_indexed_listdir_cursor_ids_cb cb, void *data, struct vfsi_listing_result *results)
{
    if (options->attributes == VFSI_ATTR_MODE)
        return REAL(vfsi_listdirs_from_cursors_with_ids)(fs, dirs, seeds, count,
                                                        options, cb, data, results);
    struct vfsi_attrs attrs = { .struct_size = sizeof(attrs), .abi_version = VFSI_ABI_VERSION,
                               .returned = VFSI_ATTR_MODE | VFSI_ATTR_FILEID | VFSI_ATTR_BLOCKS | VFSI_ATTR_SIZE,
                               .ftype = 1, .mode = 0100644, .nlink = 1 };
    struct vfsi_object_id id = { .struct_size = sizeof(id), .version = VFSI_OBJECT_ID_VERSION,
                                 .namespace_id = 1 };
    const char *configured = getenv("VFSI_TEST_ENTRIES");
    size_t total = configured ? strtoull(configured, NULL, 10) : 200001;
    if (!count) return 0;
    if (total > options->max_entries) return EFBIG;
    for (size_t i = 0; i < count; i++) {
        vfsi_dir_cursor_free(seeds[i]);
        seeds[i] = NULL;
        results[i] = (struct vfsi_listing_result){0};
    }
    for (size_t i = 0; i < total; i++) {
        size_t index = i % count;
        results[index].delivered++;
        if (!cb(index, dirs[index], "prefix", &attrs, &id, NULL, data)) return 0;
    }
    for (size_t i = 0; i < count; i++) results[i].completion = VFSI_LISTING_COMPLETE;
    return 0;
}

int vfsi_listdirs_from_cursors(struct vfsi_fs *fs, const char *const *dirs,
    struct vfsi_dir_cursor **seeds, size_t count, const struct vfsi_listing_options *options,
    vfsi_indexed_listdir_cursor_cb cb, void *data, struct vfsi_listing_result *results)
{
    (void)fs; (void)dirs; (void)seeds; (void)count; (void)cb; (void)data; (void)results;
    fprintf(stderr, "test: rsync listing overflow\n");
    return options->max_entries < 200001 ? EFBIG : EINVAL;
}
