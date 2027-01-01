/* Scatter independently owned listings into a caller's directory frontier. */
#ifndef VFSI_SNAPSHOT_H
#define VFSI_SNAPSHOT_H
#include <vfsi_dynamic.h>

static inline bool vfsi_has_listings(const vfsi_dynamic_api *api) {
  return api && api->vlist && api->listing_free && api->dir_cursor_free;
}

static inline struct vfsi_dir_cursor *vfsi_listing_take_cursor(struct vfsi_entry *entry) {
  struct vfsi_dir_cursor *cursor = entry->cursor;
  entry->cursor = NULL;
  return cursor;
}

/* Paths, cursors and options follow vfsi_vlist. Supply count distinct zeroed
 * slots, and a limit including the terminating NUL. Validate before exposing
 * any names. Original (unmapped) paths also count against the caller's quota. */
static inline int vfsi_vsnapshot(const vfsi_dynamic_api *api, struct vfsi_fs *fs,
    const char *const *paths, struct vfsi_dir_cursor **seeds, size_t count,
    const struct vfsi_listing_options *options, size_t path_limit,
    struct vfsi_listing *const *out) {
  struct vfsi_listing lists[VFSI_DIRECTORY_COHORT_MAX];
  if (!vfsi_has_listings(api) || !options || !seeds || !paths || !out ||
      count > VFSI_DIRECTORY_COHORT_MAX || !path_limit)
    return EINVAL;
  for (size_t i = 0; i < count; ++i)
    if (!out[i] || !paths[i]) return EINVAL;
  memset(lists, 0, count * sizeof(*lists));
  int rc = api->vlist(fs, paths, seeds, count, options, VFSI_LIST_CHILDREN, lists);
  size_t bytes = options->max_path_bytes, entries = options->max_entries;
  const uint32_t required = options->attributes | VFSI_ATTR_MODE;
  for (size_t i = 0; !rc && i < count; ++i) {
    const struct vfsi_listing *s = lists + i;
    if (!s->storage || (s->count && !s->entries)) { rc = EIO; break; }
    if (s->count > entries || s->path_bytes > bytes) { rc = EFBIG; break; }
    entries -= s->count;
    bytes -= s->path_bytes;
    size_t prefix = strlen(paths[i]);
    prefix += prefix && paths[i][prefix - 1] != '/';
    for (size_t j = 0; j < s->count; ++j) {
      const struct vfsi_entry *row = s->entries + j;
      if (prefix >= path_limit || row->name_len >= path_limit - prefix) {
        rc = ENAMETOOLONG;
        break;
      }
      if (row->attrs.abi_version != VFSI_ABI_VERSION ||
          row->attrs.struct_size < sizeof(row->attrs) ||
          (row->attrs.returned & required) != required ||
          !row->name || !row->name_len ||
          strcspn(row->name, "/") != row->name_len || row->name[row->name_len] ||
          !strcmp(row->name, ".") || !strcmp(row->name, "..") ||
          (row->cursor && row->attrs.ftype != VFSI_FTYPE_DIRECTORY)) {
        rc = EIO;
        break;
      }
    }
  }
  for (size_t i = 0; i < count; i++) {
    if (rc) api->listing_free(lists + i);
    else *out[i] = lists[i];
  }
  return rc;
}
#endif
