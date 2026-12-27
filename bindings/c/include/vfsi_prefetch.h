/* Best-effort whole-file prefetch using existing directory metadata. */
#ifndef VFSI_PREFETCH_H
#define VFSI_PREFETCH_H
#include <vfsi_dynamic.h>
#include <stdlib.h>

/* Return a path valid until vfsi_vprefetch_entries returns and its borrowed listing attributes,
 * or NULL to skip an application-specific entry. */
typedef const char *(*vfsi_prefetch_entry_cb)(size_t, const struct vfsi_attrs **, void *);

struct vfsi_prefetch_batch {
  size_t *indices;
  size_t count, delivered, limit, *remaining;
  vfsi_indexed_read_paths_cb store;
  void *data;
  int error;
};

static inline void vfsi_prefetch_deliver(size_t i, const uint8_t *bytes, size_t len, void *data) {
  struct vfsi_prefetch_batch *batch = (struct vfsi_prefetch_batch *)data;
  if (i >= batch->count || batch->indices[i] == SIZE_MAX || len > *batch->remaining ||
      len > batch->limit || (len && !bytes)) {
    batch->error = EIO;
    return;
  }
  *batch->remaining -= len;
  ++batch->delivered;
  batch->store(batch->indices[i], bytes, len, batch->data);
  batch->indices[i] = SIZE_MAX;
}

/* Admit regular files with known sizes in input order. A skipped or failed
 * file gets no callback. Store receives original indices and borrowed bytes.
 * Only delivered bytes reduce *remaining, including on a later batch error.
 * The per-file limit bounds admission and delivery, not backend allocation.
 * A read may observe a newer object than the listing. */
static inline int vfsi_vprefetch_entries(const vfsi_dynamic_api *api, struct vfsi_fs *fs,
    size_t count, size_t *remaining, size_t max_file_bytes, vfsi_prefetch_entry_cb entry,
    vfsi_indexed_read_paths_cb store, void *data, size_t *delivered) {
  if (!api || !api->vread_each || !fs || !remaining || !entry || !store || !delivered || delivered == remaining)
    return EINVAL;
  *delivered = 0;
  if (!count) return 0;
  size_t capacity = count < 4096 ? count : 4096;
  const char **paths = (const char **)malloc(capacity * sizeof(*paths));
  struct vfsi_result *results = (struct vfsi_result *)malloc(capacity * sizeof(*results));
  size_t *indices = (size_t *)malloc(capacity * sizeof(*indices));
  struct vfsi_prefetch_batch batch = {indices, 0, 0, max_file_bytes, remaining, store, data, 0};
  if (!paths || !results || !indices) batch.error = ENOMEM;
  for (size_t i = 0; !batch.error && i < count;) {
    size_t available = *remaining;
    batch.count = 0;
    while (i < count && batch.count < capacity) {
      const struct vfsi_attrs *attrs = NULL;
      size_t index = i++;
      const char *path = entry(index, &attrs, data);
      if (!path || !attrs || attrs->abi_version != VFSI_ABI_VERSION ||
          attrs->struct_size < sizeof(*attrs) || !(attrs->returned & VFSI_ATTR_SIZE) ||
          attrs->ftype != VFSI_FTYPE_REGULAR || attrs->size > available ||
          attrs->size > max_file_bytes)
        continue;
      available -= (size_t)attrs->size;
      indices[batch.count] = index;
      paths[batch.count++] = path;
    }
    if (!batch.count) break;
    struct vfsi_result rc = api->vread_each(fs, paths, batch.count, *remaining,
        max_file_bytes, vfsi_prefetch_deliver, &batch, results);
    if (rc.category != VFSI_ERROR_NONE) batch.error = EIO;
  }
  *delivered = batch.delivered;
  free(indices);
  free(results);
  free(paths);
  return batch.error;
}
#endif
