/* POSIX.1-2008 mount selection for dynamically loaded VFSI clients.
 * Define _XOPEN_SOURCE=700 or _GNU_SOURCE before system headers on Linux. */
#ifndef VFSI_MOUNT_H
#define VFSI_MOUNT_H

#include <vfsi_dynamic.h>
#include <stdio.h>
#include <stdlib.h>

struct vfsi_mount_options {
    const char *host, *export_root, *mountpoint;
    /* Validate the entire mapped mount if cursors may leave the initial subtree. */
    bool whole_mount;
};

/* Normalize explicit port selection. NULL keeps native traversal active. */
static inline const char *vfsi_selected_backend(const char *value)
{
    if (value && (!strcmp(value, "local") || !strcmp(value, "dummy")))
        return "local";
    return value && !strcmp(value, "nfs") ? "nfs" : NULL;
}

/* Borrow overrides for the next open. Do not retain across environment changes. */
static inline struct vfsi_mount_options vfsi_mount_options_from_env(bool whole_mount)
{
    struct vfsi_mount_options options = {
        getenv("VFSI_HOST"), getenv("VFSI_EXPORT"), getenv("VFSI_MOUNT"), whole_mount
    };
    return options;
}

static inline bool vfsi_path_under(const char *path, const char *root)
{
    size_t len = strlen(root);
    return len && !strncmp(path, root, len) &&
           (len == 1 || path[len] == '\0' || path[len] == '/');
}

#ifdef __linux__
static inline bool vfsi_decode_mountpoint(char *path)
{
    char *dst = path;
    const char *src = path;
    while (*src) {
        if (*src != '\\') {
            *dst++ = *src++;
            continue;
        }
        if (!strncmp(src, "\\040", 4)) *dst++ = ' ';
        else if (!strncmp(src, "\\011", 4)) *dst++ = '\t';
        else if (!strncmp(src, "\\012", 4)) *dst++ = '\n';
        else if (!strncmp(src, "\\134", 4)) *dst++ = '\\';
        else return false;
        src += 4;
    }
    *dst = 0;
    return *path == '/';
}
#endif

/* Both paths are absolute. Reject ambiguous paths, intervening mounts and
 * mounts below the selected traversal scope. Recheck when reusing a session. */
static inline bool vfsi_validate_mount(const char *path, const char *root, bool whole)
{
#ifdef __linux__
    const char *scope = whole ? root : path;
    FILE *table;
    size_t cap = 0;
    char *line = NULL, *canonical;
    bool covered = false;
    if (!root || !path || *root != '/' || !vfsi_path_under(path, root))
        return false;
    canonical = realpath(root, NULL);
    if (!canonical || strcmp(root, canonical)) {
        free(canonical);
        return false;
    }
    free(canonical);
    canonical = realpath(path, NULL);
    if (!canonical || strcmp(path, canonical)) {
        free(canonical);
        return false;
    }
    free(canonical);
    table = fopen("/proc/self/mountinfo", "r");
    if (!table) return false;
    while (getline(&line, &cap, table) >= 0) {
        char *point = line, *end;
        for (int i = 0; i < 4; i++) {
            end = strchr(point, ' ');
            if (!end || end == point) goto fail;
            point = end + 1;
        }
        end = strchr(point, ' ');
        if (!end) goto fail;
        *end = 0;
        if (!vfsi_decode_mountpoint(point)) goto fail;
        if (vfsi_path_under(root, point)) covered = true;
        else if (vfsi_path_under(point, scope) || vfsi_path_under(scope, point)) goto fail;
    }
    covered = covered && feof(table) && !ferror(table);
    free(line);
    fclose(table);
    return covered;
fail:
    free(line);
    fclose(table);
#else
    (void)path; (void)root; (void)whole;
#endif
    return false;
}

struct vfsi_mount_info_copy {
    char *host, *export_root, *mountpoint;
};

static inline char *vfsi_mount_copy_string(const char *value)
{
    size_t size = strlen(value) + 1;
    char *result = (char *)malloc(size);
    if (result) memcpy(result, value, size);
    return result;
}

static inline void vfsi_collect_mount(const char *host, const char *export_root,
                                      const char *point, void *data)
{
    struct vfsi_mount_info_copy *m = (struct vfsi_mount_info_copy *)data;
    m->host = vfsi_mount_copy_string(host);
    m->export_root = vfsi_mount_copy_string(export_root);
    m->mountpoint = vfsi_mount_copy_string(point);
}

/* With no overrides inherit the kernel mount's security and protocol.
 * On success *scope is caller-owned (free it), and NULL for automatic discovery.
 * EXDEV indicates a rejected explicit mapping before connection. */
static inline int vfsi_nfs_open_path(const vfsi_dynamic_api *api, const char *path,
                                      const struct vfsi_mount_options *opts,
                                      struct vfsi_fs **out, char **scope)
{
    struct vfsi_mount_info_copy m = {NULL, NULL, NULL};
    const char *root, *host, *export_root;
    int rc = EXDEV;
    if (!api || !path || !out || !scope) return EINVAL;
    *scope = NULL;
    *out = NULL;
    if (!opts || (!opts->host && !opts->export_root && !opts->mountpoint))
        return api->nfs_from_mount ? api->nfs_from_mount(path, out) : ENOSYS;
    if (!api->nfs_open_mount_export) return ENOSYS;
    if ((!opts->host || !opts->export_root || !opts->mountpoint) && api->nfs_mount_info &&
        !api->nfs_mount_info(path, vfsi_collect_mount, &m) &&
        (!m.host || !m.export_root || !m.mountpoint)) {
        rc = ENOMEM;
        goto done;
    }
    root = opts->mountpoint ? opts->mountpoint : m.mountpoint;
    export_root = opts->export_root ? opts->export_root : m.export_root;
    host = opts->host ? opts->host : (m.host ? m.host : "127.0.0.1");
    if (!root || !export_root || !vfsi_validate_mount(path, root, opts->whole_mount))
        goto done;
    *scope = vfsi_mount_copy_string(root);
    if (!*scope) { rc = ENOMEM; goto done; }
    rc = api->nfs_open_mount_export(host, export_root, root, out);
    if (rc) { free(*scope); *scope = NULL; }
done:
    free(m.host);
    free(m.export_root);
    free(m.mountpoint);
    return rc;
}
#endif
