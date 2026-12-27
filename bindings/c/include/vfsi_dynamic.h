/* Optional convenience loader for applications that dlopen libvfsi_c.
 *
 * Include vfsi.h first. After a successful open or load, the caller keeps
 * the library loaded for as long as any function pointer may be used.
 * Linux consumers should link with -ldl (required on older glibc releases).
 */
#ifndef VFSI_DYNAMIC_H
#define VFSI_DYNAMIC_H

#include <dlfcn.h>
#include <errno.h>
#include <string.h>
#include <vfsi.h>

typedef struct vfsi_dynamic_api {
  void *handle;
  uint32_t (*abi_version)(void);
  void (*free)(struct vfsi_fs *);
  int (*local_open_mount)(const char *, const char *, struct vfsi_fs **);
  int (*nfs_open_mount_export)(const char *, const char *, const char *,
                               struct vfsi_fs **);
  int (*nfs_from_mount)(const char *, struct vfsi_fs **);
  int (*nfs_mount_info)(const char *, vfsi_nfs_mount_cb, void *);
  int (*listdir)(struct vfsi_fs *, const char *, vfsi_listdir_cb, void *);
  int (*vlist)(struct vfsi_fs *, const char *const *, struct vfsi_dir_cursor **,
               size_t, const struct vfsi_listing_options *, uint32_t, struct vfsi_listing *);
  void (*listing_free)(struct vfsi_listing *);
  int (*vvisit)(struct vfsi_fs *, const char *const *, struct vfsi_dir_cursor **,
               size_t, const struct vfsi_listing_options *, uint32_t,
               vfsi_vvisit_cb, void *, struct vfsi_listing_result *);
  struct vfsi_result (*preadv_ex)(struct vfsi_fs *, struct vfsi_pread_op *, size_t, struct vfsi_io_result *);
  struct vfsi_result (*pwritev_ex)(struct vfsi_fs *, struct vfsi_pwrite_op *, size_t, struct vfsi_io_result *);
  void (*dir_cursor_free)(struct vfsi_dir_cursor *);
  struct vfsi_result (*get_object_id)(struct vfsi_fs *, const char *, uint32_t,
                                      struct vfsi_object_id *);
  struct vfsi_result (*fget_object_id)(struct vfsi_fs *, int, struct vfsi_object_id *);
  struct vfsi_result (*get_object_idv)(struct vfsi_fs *, const struct vfsi_object_id_op *,
                                       size_t, struct vfsi_result *);
  int (*vprefetch_entries)(struct vfsi_fs *, struct vfsi_prefetch_op *, size_t, size_t *, size_t);
  struct vfsi_result (*vread_each)(struct vfsi_fs *, const char *const *, size_t,
                                        size_t, size_t, vfsi_indexed_read_paths_cb,
                                        void *, struct vfsi_result *);
} vfsi_dynamic_api;

/* Validate a successful listing before exposing buffered callbacks. Check
 * the call status separately so transport errors retain their original errno. */
static inline int vfsi_validate_listing(const struct vfsi_listing_result *result,
                                        size_t received) {
  return result && result->completion == VFSI_LISTING_COMPLETE &&
         result->delivered == received ? 0 : EIO;
}

/* Check both halves of the cursor ownership contract before dispatch. */
static inline bool vfsi_has_directory_cursors(const vfsi_dynamic_api *api) {
  return api && api->vvisit && api->dir_cursor_free;
}

/* Release uniquely owned seeds from this library, including any left after
 * a rejected request. Missing destructors leave ownership with the caller. */
static inline void vfsi_free_cursors(const vfsi_dynamic_api *api,
                                     struct vfsi_dir_cursor **seeds, size_t count) {
  if (!api || !api->dir_cursor_free || !seeds)
    return;
  for (size_t i = 0; i < count; ++i) {
    if (seeds[i]) {
      api->dir_cursor_free(seeds[i]);
      seeds[i] = NULL;
    }
  }
}

/* Resolve an optional symbol into a function pointer without an ISO C cast.
 * Returns 0 when found, ENOSYS when absent, or EOVERFLOW when pointer sizes
 * differ on an unsupported platform ABI.
 */
static inline int vfsi_dynamic_resolve(void *handle, const char *name,
                                       void *target, size_t target_size) {
  void *symbol = dlsym(handle, name);
  if (!symbol)
    return ENOSYS;
  if (target_size != sizeof(symbol))
    return EOVERFLOW;
  memcpy(target, &symbol, sizeof(symbol));
  return 0;
}

/* Load the common port-facing symbol set and validate its ABI. `handle` may
 * be a dlopen handle or RTLD_DEFAULT (which is null on some platforms). Only
 * abi_version and free are required; other operations remain optional so a
 * caller can select a feature based on the resulting null function pointer.
 * Does not call dlclose on failure or success.
 */
static inline int vfsi_dynamic_load(vfsi_dynamic_api *api, void *handle) {
  if (!api)
    return EINVAL;
  memset(api, 0, sizeof(*api));
  api->handle = handle;

#define VFSI_DYNAMIC_SYMBOL(member, required)                               \
  do {                                                                       \
    int error = vfsi_dynamic_resolve(handle, "vfsi_" #member,               \
                                     &api->member, sizeof(api->member));      \
    if ((required) && error)                                                 \
      return error;                                                          \
  } while (0)

  VFSI_DYNAMIC_SYMBOL(abi_version, 1);
  if (api->abi_version() != VFSI_ABI_VERSION)
    return EPROTO;
  VFSI_DYNAMIC_SYMBOL(free, 1);
  VFSI_DYNAMIC_SYMBOL(local_open_mount, 0);
  VFSI_DYNAMIC_SYMBOL(nfs_open_mount_export, 0);
  VFSI_DYNAMIC_SYMBOL(nfs_from_mount, 0);
  VFSI_DYNAMIC_SYMBOL(nfs_mount_info, 0);
  VFSI_DYNAMIC_SYMBOL(listdir, 0);
  VFSI_DYNAMIC_SYMBOL(vvisit, 0);
  VFSI_DYNAMIC_SYMBOL(vlist, 0);
  VFSI_DYNAMIC_SYMBOL(listing_free, 0);
  VFSI_DYNAMIC_SYMBOL(dir_cursor_free, 0);
  VFSI_DYNAMIC_SYMBOL(preadv_ex, 0);
  VFSI_DYNAMIC_SYMBOL(pwritev_ex, 0);
  VFSI_DYNAMIC_SYMBOL(vread_each, 0);
  VFSI_DYNAMIC_SYMBOL(vprefetch_entries, 0);
  VFSI_DYNAMIC_SYMBOL(get_object_id, 0);
  VFSI_DYNAMIC_SYMBOL(fget_object_id, 0);
  VFSI_DYNAMIC_SYMBOL(get_object_idv, 0);

#undef VFSI_DYNAMIC_SYMBOL
  return 0;
}

/* Publish a complete table only after checking all caller requirements.
 * Pass an unused output table. Close api->handle after the last SDK object
 * and call. On failure the table is untouched and the library is released.
 * For dlopen failures only, error receives a borrowed dlerror diagnostic.
 */
static inline bool vfsi_dynamic_open(vfsi_dynamic_api *api, const char *library,
    bool (*supports)(const vfsi_dynamic_api *), const char **error) {
  vfsi_dynamic_api candidate;
  void *handle;
  if (error)
    *error = NULL;
  if (!api || !library || !*library)
    return false;
  handle = dlopen(library, RTLD_NOW | RTLD_LOCAL);
  if (!handle) {
    if (error)
      *error = dlerror();
    return false;
  }
  if (vfsi_dynamic_load(&candidate, handle) || (supports && !supports(&candidate))) {
    dlclose(handle);
    return false;
  }
  *api = candidate;
  return true;
}

#endif /* VFSI_DYNAMIC_H */
