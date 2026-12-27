/* Exercise loader error paths without depending on installed library versions.
 * The normal smoke test covers the real dlsym/RTLD_DEFAULT path.
 */
#include "vfsi.h"
#include <assert.h>
#include <dlfcn.h>
#include <errno.h>
#include <string.h>

enum fixture {
    OPTIONALS_ABSENT,
    OPTIONAL_PRESENT,
    WRONG_ABI,
    MISSING_VERSION,
    MISSING_FREE
};
static enum fixture fixture;

static uint32_t library_version(void)
{
    return fixture == WRONG_ABI ? VFSI_ABI_VERSION + 1 : VFSI_ABI_VERSION;
}

static void library_free(struct vfsi_fs *fs)
{
    (void)fs;
}

static int library_local_open_mount(const char *root, const char *mount,
                                  struct vfsi_fs **out)
{
    (void)root;
    (void)mount;
    (void)out;
    return ENOTSUP;
}

static struct vfsi_result library_preadv_ex(struct vfsi_fs *fs, struct vfsi_pread_op *ops,
                                          size_t count, struct vfsi_io_result *results)
{
    (void)fs; (void)ops; (void)count; (void)results;
    struct vfsi_result result = {0};
    return result;
}

#define RETURN_SYMBOL(pointer)                                               \
    do {                                                                     \
        void *symbol;                                                        \
        _Static_assert(sizeof(pointer) == sizeof(symbol), "unsupported ABI"); \
        memcpy(&symbol, &(pointer), sizeof(symbol));                          \
        return symbol;                                                       \
    } while (0)

static void *fixture_dlsym(void *handle, const char *name)
{
    assert(handle == RTLD_DEFAULT || handle == &fixture);
    if (strcmp(name, "vfsi_abi_version") == 0 && fixture != MISSING_VERSION) {
        uint32_t (*function)(void) = library_version;
        RETURN_SYMBOL(function);
    }
    if (strcmp(name, "vfsi_free") == 0 && fixture != MISSING_FREE) {
        void (*function)(struct vfsi_fs *) = library_free;
        RETURN_SYMBOL(function);
    }
    if (strcmp(name, "vfsi_local_open_mount") == 0 && fixture == OPTIONAL_PRESENT) {
        int (*function)(const char *, const char *, struct vfsi_fs **) =
            library_local_open_mount;
        RETURN_SYMBOL(function);
    }
    if (strcmp(name, "vfsi_preadv_ex") == 0 && fixture == OPTIONAL_PRESENT) {
        struct vfsi_result (*function)(struct vfsi_fs *, struct vfsi_pread_op *,
                                       size_t, struct vfsi_io_result *) = library_preadv_ex;
        RETURN_SYMBOL(function);
    }
    return NULL;
}

#undef RETURN_SYMBOL
static int closed;
static void *fake_open(const char *path, int flags)
{
    assert(flags == (RTLD_NOW | RTLD_LOCAL));
    return strcmp(path, "ok") ? NULL : &fixture;
}
static char *fake_error(void) { return "unavailable"; }
static int fake_close(void *handle)
{
    assert(handle == &fixture);
    closed++;
    return 0;
}
#define dlopen fake_open
#define dlerror fake_error
#define dlclose fake_close
#define dlsym fixture_dlsym
#include "vfsi_dynamic.h"
#undef dlsym
#undef dlopen
#undef dlerror
#undef dlclose

static int freed;

static void release_seed(struct vfsi_dir_cursor *seed)
{
    assert(seed);
    freed++;
}

int main(void)
{
    vfsi_dynamic_api api;
    struct vfsi_listing_result listing = {0};
    assert(vfsi_validate_listing(NULL, 0) == EIO);
    assert(vfsi_validate_listing(&listing, 0) == EIO);
    listing.completion = VFSI_LISTING_COMPLETE;
    assert(vfsi_validate_listing(&listing, 0) == 0);
    assert(vfsi_validate_listing(&listing, 1) == EIO);
    listing.delivered = 1;
    assert(vfsi_validate_listing(&listing, 1) == 0);
    assert(vfsi_dynamic_load(NULL, RTLD_DEFAULT) == EINVAL);

    fixture = OPTIONALS_ABSENT;
    assert(vfsi_dynamic_load(&api, RTLD_DEFAULT) == 0);
    assert(api.handle == RTLD_DEFAULT);
    assert(api.abi_version == library_version && api.free == library_free);
    assert(api.local_open_mount == NULL && api.nfs_open_mount_export == NULL);
    assert(api.preadv_ex == NULL && api.pwritev_ex == NULL);
    assert(api.nfs_from_mount == NULL && api.listdir == NULL);
    assert(api.vvisit == NULL && api.dir_cursor_free == NULL);
    assert(api.vread_each == NULL);
    assert(api.get_object_id == NULL && api.fget_object_id == NULL && api.get_object_idv == NULL);

    assert(!vfsi_has_directory_cursors(&api));
    struct vfsi_dir_cursor *seeds[] = {NULL, (struct vfsi_dir_cursor *)&api};
    vfsi_free_cursors(&api, seeds, 2);
    assert(seeds[1] && !freed);
    api.dir_cursor_free = release_seed;
    assert(!vfsi_has_directory_cursors(&api));
    vfsi_free_cursors(&api, seeds, 2);
    vfsi_free_cursors(&api, seeds, 2);
    assert(!seeds[1] && freed == 1);

    fixture = OPTIONAL_PRESENT;
    assert(vfsi_dynamic_load(&api, &fixture) == 0);
    assert(api.handle == &fixture);
    assert(api.local_open_mount == library_local_open_mount);

    /* Reusing a table must clear optional pointers from a previous load. */
    assert(api.preadv_ex == library_preadv_ex && api.pwritev_ex == NULL);

    fixture = OPTIONALS_ABSENT;
    assert(vfsi_dynamic_load(&api, &fixture) == 0);
    assert(api.local_open_mount == NULL);

    fixture = WRONG_ABI;
    assert(vfsi_dynamic_load(&api, &fixture) == EPROTO);
    fixture = MISSING_VERSION;
    assert(vfsi_dynamic_load(&api, &fixture) == ENOSYS);
    fixture = MISSING_FREE;
    assert(vfsi_dynamic_load(&api, &fixture) == ENOSYS);

    const char *error;
    vfsi_dynamic_api opened = {0};
    assert(!vfsi_dynamic_open(&opened, "bad", NULL, &error));
    assert(error && !strcmp(error, "unavailable") && !closed);
    fixture = WRONG_ABI;
    assert(!vfsi_dynamic_open(&opened, "ok", NULL, &error));
    assert(!error && !opened.handle && closed == 1);
    fixture = OPTIONALS_ABSENT;
    assert(!vfsi_dynamic_open(&opened, "ok", vfsi_has_directory_cursors, &error));
    assert(!error && !opened.handle && !opened.free && closed == 2);
    assert(vfsi_dynamic_open(&opened, "ok", NULL, &error));
    assert(!error && opened.handle == &fixture && opened.free && closed == 2);
    fake_close(opened.handle);

    uint32_t (*version)(void) = NULL;
    fixture = OPTIONALS_ABSENT;
    assert(vfsi_dynamic_resolve(&fixture, "vfsi_abi_version", &version, 0) == EOVERFLOW);
    assert(version == NULL);
    return 0;
}
