#define _XOPEN_SOURCE 700
#include <vfsi_mount.h>
#include <assert.h>

int main(void)
{
    assert(!vfsi_selected_backend(NULL));
    assert(!vfsi_selected_backend(""));
    assert(!vfsi_selected_backend("off"));
    assert(!vfsi_selected_backend("NFS"));
    assert(!strcmp(vfsi_selected_backend("local"), "local"));
    assert(!strcmp(vfsi_selected_backend("dummy"), "local"));
    assert(!strcmp(vfsi_selected_backend("nfs"), "nfs"));

    assert(!setenv("VFSI_HOST", "server", 1));
    assert(!unsetenv("VFSI_EXPORT"));
    assert(!setenv("VFSI_MOUNT", "/mnt", 1));
    struct vfsi_mount_options options = vfsi_mount_options_from_env(true);
    assert(options.whole_mount && !options.export_root);
    assert(!strcmp(options.host, "server"));
    assert(!strcmp(options.mountpoint, "/mnt"));
    assert(!vfsi_mount_options_from_env(false).whole_mount);
    return 0;
}
