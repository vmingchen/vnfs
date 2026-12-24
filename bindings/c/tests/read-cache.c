/* Run against a private writable export containing /cfixture. */
#include "vfsi.h"
#include <assert.h>
#include <fcntl.h>
#include <string.h>

int main(int argc, char **argv) {
    assert(argc == 3);
    struct vfsi_fs *fs = NULL;
    assert(!vfsi_nfs_open(argv[1], &fs));
    assert(!vfsi_nfs_enable_read_cache(fs, argv[2], 1048576, 4096));

    unsigned char buf[4096] = {0};
    size_t got = 0;
    int fd = vfsi_open(fs, "/cfixture", O_RDONLY, 0);
    assert(fd >= 0);
    assert(!vfsi_pread(fs, fd, buf, sizeof buf, 0, &got));
    assert(got == sizeof buf && buf[0] == 'a');
    assert(!vfsi_close(fs, fd));

    fd = vfsi_open(fs, "/cfixture", O_RDONLY, 0);
    assert(fd >= 0);
    struct vfsi_pread_op req = {fd, buf, sizeof buf, 0, 0};
    struct vfsi_result out;
    memset(buf, 0, sizeof buf);
    assert(!vfsi_preadv(fs, &req, 1, &out).err_no);
    assert(req.got == sizeof buf && buf[0] == 'a');

    /* Writing through a second open must invalidate the reader. */
    int writer = vfsi_open(fs, "/cfixture", O_WRONLY, 0);
    assert(writer >= 0);
    assert(!vfsi_pwrite(fs, writer, "x", 1, 0, &got));
    assert(got == 1);
    assert(!vfsi_close(fs, writer));
    struct vfsi_io_result item;
    assert(!vfsi_preadv_ex(fs, &req, 1, &item).err_no);
    assert(req.got == sizeof buf && buf[0] == 'x');
    assert(!vfsi_close(fs, fd));
    vfsi_free(fs);
    return 0;
}
