#include "vfsi.h"
#include "vfsi_dynamic.h"

#include <assert.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

#if UINTPTR_MAX == UINT64_MAX
_Static_assert(sizeof(struct vfsi_attrs) == 104, "ABI-v4 attribute layout changed");
_Static_assert(offsetof(struct vfsi_attrs, fileid) == 32, "ABI-v4 fileid offset changed");
#endif

static bool same_object(const struct vfsi_object_id *a, const struct vfsi_object_id *b)
{
    return a->namespace_id && a->namespace_id == b->namespace_id &&
        a->fs_id[0] == b->fs_id[0] && a->fs_id[1] == b->fs_id[1] && a->fileid == b->fileid;
}

static bool list_one(const char *name, const struct vfsi_attrs *attrs, void *userdata)
{
    (void)attrs;
    char **out = (char **)userdata;
    size_t len = strlen(name) + 1;
    *out = malloc(len);
    if (*out == NULL)
        return false;
    memcpy(*out, name, len);
    return true;
}

static bool list_one_indexed(size_t index, const char *dir, const char *name,
                             const struct vfsi_attrs *attrs, const struct vfsi_object_id *id,
                             struct vfsi_dir_cursor *child, void *userdata)
{
    assert(!id && !child);
    (void)dir;
    return index == 0 && list_one(name, attrs, userdata);
}

int main(int argc, char **argv)
{
    vfsi_dynamic_api dynamic_api;
    if (vfsi_dynamic_load(&dynamic_api, RTLD_DEFAULT) != 0 ||
        dynamic_api.abi_version == NULL || dynamic_api.free == NULL ||
        dynamic_api.local_open_mount == NULL)
        return 2;

    bool smb = (argc == 4 || argc == 7) && strcmp(argv[1], "--smb") == 0;
    bool nfs = argc == 4 && strcmp(argv[1], "--nfs") == 0;
    if ((argc != 2 && !smb && !nfs) ||
        (nfs && strcmp(argv[3], "1") && strcmp(argv[3], "2"))) {
        fprintf(stderr, "usage: smoke <root>\n"
                        "       smoke --nfs <server> <minor-version>\n"
                        "       smoke --smb <server> <share> [username password domain]\n");
        return 2;
    }

    uint32_t nfs_minor = nfs ? (uint32_t)(argv[3][0] - '0') : 0;
    if (vfsi_abi_version() != VFSI_ABI_VERSION) {
        fprintf(stderr, "vfsi ABI mismatch: library=%u header=%u\n",
                vfsi_abi_version(), VFSI_ABI_VERSION);
        return 1;
    }

    struct vfsi_fs *fs = NULL;
    int rc;
    const char *backend;
    if (smb) {
        backend = "SMB";
        rc = vfsi_smb_open(argv[2], argv[3], argc == 7 ? argv[4] : "",
                           argc == 7 ? argv[5] : "", argc == 7 ? argv[6] : "", &fs);
    } else if (nfs) {
        backend = "NFS";
        rc = vfsi_nfs_open_minor(argv[2], nfs_minor, &fs);
    } else {
        backend = "dummy";
        /* Backends require an existing root; create this test's fixture explicitly. */
        if (mkdir(argv[1], 0700) != 0 && errno != EEXIST) {
            perror("create smoke-test root");
            return 1;
        }
        rc = vfsi_local_open(argv[1], &fs);
    }
    if (rc != 0 || fs == NULL) {
        fprintf(stderr, "%s open failed: %d\n", backend, rc);
        return 1;
    }
    uint16_t dialect = vfsi_smb_dialect(fs);
    uint64_t capabilities = vfsi_capabilities(fs);
    uint64_t unix_capabilities = VFSI_CAP_POSIX_METADATA | VFSI_CAP_SYMLINKS |
                                 VFSI_CAP_HARDLINKS | VFSI_CAP_NON_UTF8_PATHS |
                                 VFSI_CAP_LSTAT;
    bool identity_ok = nfs
                           ? vfsi_nfs_minorversion(fs) == nfs_minor && dialect == 0 &&
                                 (capabilities & unix_capabilities) == unix_capabilities &&
                                 ((nfs_minor == 2) ==
                                  ((capabilities & VFSI_CAP_SERVER_COPY) != 0))
                       : smb ? vfsi_nfs_minorversion(fs) == 0 && dialect >= 0x0202 &&
                                   dialect <= 0x0311 &&
                                   (capabilities & unix_capabilities) == 0
                             : vfsi_nfs_minorversion(fs) == 0 && dialect == 0 &&
                                   (capabilities & unix_capabilities) == unix_capabilities &&
                                   (capabilities & VFSI_CAP_SERVER_COPY) == 0;
    if (!identity_ok) {
        fprintf(stderr, "backend capability report is inconsistent\n");
        return 1;
    }

    char dir[96];
    char source[128];
    char copied[128];
    snprintf(dir, sizeof(dir), "/vfsi-c-smoke-%ld", (long)getpid());
    snprintf(source, sizeof(source), "%s/f.bin", dir);
    snprintf(copied, sizeof(copied), "%s/copied.bin", dir);

    /* SMB creation inherits server ACLs; POSIX mode overrides are unsupported. */
    struct vfsi_mkdir_op mkdir_op = {.path = dir, .mode = smb ? 0777 : 0755};
    struct vfsi_result item_result;
    struct vfsi_result batch = vfsi_mkdirv(fs, &mkdir_op, 1, &item_result);
    if (batch.category != VFSI_ERROR_NONE || batch.index != 1) {
        fprintf(stderr, "vector mkdir failed: category=%u status=%u index=%zu\n",
                batch.category, batch.err_no, batch.index);
        return 1;
    }

    int fd = vfsi_open(fs, source, O_CREAT | O_RDWR | O_TRUNC, smb ? 0666 : 0644);
    if (fd < 0) {
        fprintf(stderr, "open failed: %d\n", fd);
        return 1;
    }
    size_t wrote = 0;
    rc = vfsi_pwrite(fs, fd, "hello", 5, 0, &wrote);
    if (rc != 0 || wrote != 5) {
        fprintf(stderr, "write failed: %d\n", rc);
        return 1;
    }
    if (!smb) {
        struct vfsi_object_id ids[2] = {
            { .struct_size = sizeof(ids[0]), .version = VFSI_OBJECT_ID_VERSION },
            { .struct_size = sizeof(ids[0]), .version = VFSI_OBJECT_ID_VERSION }
        };
        struct vfsi_attrs coherent;
        struct vfsi_object_id_op ops[2] = {
            { .path = source, .fd = -1, .out = &ids[0], .attrs = &coherent },
            { .path = NULL, .fd = fd, .out = &ids[1] }
        };
        struct vfsi_result items[2];
        if (!dynamic_api.get_object_id || !dynamic_api.fget_object_id || !dynamic_api.get_object_idv)
            return 1;
        batch = dynamic_api.get_object_idv(fs, ops, 2, items);
        if (batch.category || batch.index != 2 || items[0].category || items[1].category ||
            !same_object(&ids[0], &ids[1]) || coherent.fileid != ids[0].fileid || coherent.size != 5)
            return 1;
        struct vfsi_object_id original = ids[0];
        if (dynamic_api.get_object_id(fs, source, 0, &ids[0]).category ||
            dynamic_api.fget_object_id(fs, fd, &ids[1]).category ||
            !same_object(&original, &ids[0]) || !same_object(&original, &ids[1]))
            return 1;
    }
    rc = vfsi_close(fs, fd);
    if (rc != 0)
        return 1;

    rc = vfsi_copy(fs, source, 0, copied, 0, 0, true);
    if (rc != 0) {
        fprintf(stderr, "copy failed: %d\n", rc);
        return 1;
    }
    if (nfs && nfs_minor == 2 && getenv("VFSI_REQUIRE_SERVER_COPY") != NULL &&
        (vfsi_capabilities(fs) & VFSI_CAP_SERVER_COPY) == 0) {
        fprintf(stderr, "NFSv4.2 copy fell back to the client\n");
        return 1;
    }

    fd = vfsi_open(fs, copied, O_RDONLY, 0);
    if (fd < 0) {
        fprintf(stderr, "reopen failed: %d\n", fd);
        return 1;
    }
    char buf[8] = {0};
    size_t got = 0;
    rc = vfsi_pread(fs, fd, buf, sizeof(buf), 0, &got);
    if (rc != 0 || got != 5 || memcmp(buf, "hello", 5) != 0) {
        fprintf(stderr, "read failed: rc=%d got=%zu\n", rc, got);
        return 1;
    }
    vfsi_close(fs, fd);
    if (vfsi_remove(fs, copied) != 0)
        return 1;

    char *seen = NULL;
    if (smb) {
        /* Legacy listdir promises Unix ownership fields SMB cannot provide. */
        const char *dirs[] = {dir};
        struct vfsi_listing_options options = {
            .max_entries = 2, .max_path_bytes = 4096, .attributes = VFSI_ATTR_SIZE};
        struct vfsi_listing_result result;
        rc = vfsi_vvisit(fs, dirs, NULL, 1, &options, 0, list_one_indexed, &seen, &result);
        if (rc == 0 && (result.completion != 1 || result.delivered != 1))
            return 1;
    } else {
        rc = vfsi_listdir(fs, dir, list_one, &seen);
    }
    if (rc != 0 || seen == NULL || strcmp(seen, "f.bin") != 0) {
        fprintf(stderr, "listdir failed: rc=%d seen=%s\n", rc, seen ? seen : "(null)");
        return 1;
    }
    free(seen);
    if (vfsi_remove(fs, source) != 0 || vfsi_remove(fs, dir) != 0)
        return 1;
    vfsi_free(fs);
    puts("smoke ok");
    return 0;
}
