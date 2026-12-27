/* Owned, independently releasable shallow directory snapshots. */
#ifndef VFSI_SNAPSHOT_H
#define VFSI_SNAPSHOT_H
#include <vfsi_dynamic.h>
#include <stdlib.h>

struct vfsi_snapshot_entry {
  struct vfsi_attrs attrs;
  struct vfsi_dir_cursor *cursor;
  size_t offset;
};

struct vfsi_snapshot {
  struct vfsi_snapshot_entry *entries;
  char *names;
  size_t count, capacity, used, bytes, path_bytes;
};

/* Pass a live snapshot and index < count. Names live until snapshot release. */
static inline char *vfsi_snapshot_name(const struct vfsi_snapshot *s, size_t i) {
  return s->names + s->entries[i].offset;
}

/* Move an admitted child's cursor out before releasing its parent. */
static inline struct vfsi_dir_cursor *vfsi_snapshot_take(struct vfsi_snapshot_entry *entry) {
  struct vfsi_dir_cursor *cursor = entry->cursor;
  entry->cursor = NULL;
  return cursor;
}

static inline void vfsi_snapshot_free(const vfsi_dynamic_api *api, struct vfsi_snapshot *s) {
  for (size_t i = 0; i < s->count; ++i)
    if (s->entries[i].cursor)
      api->dir_cursor_free(s->entries[i].cursor);
  free(s->entries);
  free(s->names);
  memset(s, 0, sizeof(*s));
}

struct vfsi_snapshot_state {
  const vfsi_dynamic_api *api;
  const char *const *paths;
  struct vfsi_snapshot *const *out;
  size_t count, entries_left, bytes_left, path_limit;
  int error;
};

static inline bool vfsi_snapshot_collect(size_t i, const char *path, const char *name,
    const struct vfsi_attrs *attrs, const struct vfsi_object_id *id,
    struct vfsi_dir_cursor *child, void *data) {
  struct vfsi_snapshot_state *state = (struct vfsi_snapshot_state *)data;
  struct vfsi_snapshot *s;
  size_t prefix, len, bytes;
  int error = EIO;
  if (i >= state->count || !path || strcmp(state->paths[i], path) ||
      !name || !*name || !strcmp(name, ".") || !strcmp(name, "..") || strchr(name, '/') ||
      id || !attrs || attrs->abi_version != VFSI_ABI_VERSION ||
      attrs->struct_size < sizeof(*attrs) || (child && attrs->ftype != VFSI_FTYPE_DIRECTORY))
    goto fail;
  s = state->out[i];
  prefix = strlen(path);
  prefix += prefix && path[prefix - 1] != '/';
  len = strlen(name);
  error = ENAMETOOLONG;
  if (prefix >= state->path_limit || len >= state->path_limit - prefix)
    goto fail;
  bytes = prefix + len;
  error = EFBIG;
  if (!state->entries_left || bytes > state->bytes_left || len >= SIZE_MAX - s->used)
    goto fail;
  error = ENOMEM;
  if (s->count == s->capacity) {
    if (s->capacity > SIZE_MAX / sizeof(*s->entries) / 2)
      goto fail;
    size_t cap = s->capacity ? s->capacity * 2 : 8;
    void *rows = realloc(s->entries, cap * sizeof(*s->entries));
    if (!rows) goto fail;
    s->entries = (struct vfsi_snapshot_entry *)rows;
    s->capacity = cap;
  }
  if (len >= s->bytes - s->used) {
    size_t cap = s->used + len + 1;
    if (cap <= SIZE_MAX / 2) cap *= 2;
    char *names = (char *)realloc(s->names, cap);
    if (!names) goto fail;
    s->names = names;
    s->bytes = cap;
  }
  s->entries[s->count].attrs = *attrs;
  s->entries[s->count].cursor = child;
  s->entries[s->count++].offset = s->used;
  memcpy(s->names + s->used, name, len + 1);
  s->used += len + 1;
  s->path_bytes += bytes;
  state->bytes_left -= bytes;
  --state->entries_left;
  return true;
fail:
  if (child) state->api->dir_cursor_free(child);
  state->error = error;
  return false;
}

/* Same input/seed ownership as vfsi_vlist. Supply count distinct, zeroed
 * snapshots and a path limit including the terminator. On success release each
 * snapshot with the same live API. No partial snapshots survive an error. */
static inline int vfsi_vsnapshot(const vfsi_dynamic_api *api, struct vfsi_fs *fs,
    const char *const *paths, struct vfsi_dir_cursor **seeds, size_t count,
    const struct vfsi_listing_options *options, size_t path_limit,
    struct vfsi_snapshot *const *out) {
  struct vfsi_listing_result results[VFSI_DIRECTORY_COHORT_MAX];
  if (!vfsi_has_directory_cursors(api) || !options || !seeds || !paths || !out ||
      count > VFSI_DIRECTORY_COHORT_MAX || !path_limit)
    return EINVAL;
  for (size_t i = 0; i < count; ++i)
    if (!out[i] || !paths[i]) return EINVAL;
  memset(results, 0, sizeof(results));
  struct vfsi_snapshot_state state = {api, paths, out, count, options->max_entries,
                                      options->max_path_bytes, path_limit, 0};
  int rc = api->vlist(fs, paths, seeds, count, options, VFSI_LIST_CHILDREN,
                      vfsi_snapshot_collect, &state, results);
  if (!rc) rc = state.error;
  for (size_t i = 0; !rc && i < count; ++i)
    rc = vfsi_validate_listing(&results[i], out[i]->count);
  if (rc)
    for (size_t i = 0; i < count; ++i)
      vfsi_snapshot_free(api, out[i]);
  return rc;
}
#endif
