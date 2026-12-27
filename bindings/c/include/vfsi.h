#ifndef VFSI_H
#define VFSI_H

#include <stdarg.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#define VFSI_INDEX_UNKNOWN SIZE_MAX

/*
 * C pointer contract
 *
 * Non-null handles must originate from this SDK and stay live throughout
 * the call. Strings must be readable and NUL-terminated. Arrays and buffers
 * must be aligned, valid for their stated lengths, and fit within one
 * allocation. Writable storage must be exclusive and disjoint from any
 * other borrowed storage. Null pointers are allowed where documented for
 * the individual function.
 *
 * Callbacks may use borrowed data only during the callback and must keep
 * the filesystem handle and input storage valid until the call returns.
 */


/**
 * ABI version implemented by this library.
 */
#define VFSI_ABI_VERSION 3

/**
 * No error occurred.
 */
#define VFSI_ERROR_NONE 0

/**
 * A filesystem/backend status was returned.
 */
#define VFSI_ERROR_FILESYSTEM 1

/**
 * The transport failed without a filesystem status.
 */
#define VFSI_ERROR_TRANSPORT 2

/**
 * The selected backend does not implement the requested operation.
 */
#define VFSI_ERROR_UNSUPPORTED 3

/**
 * The C request itself was malformed.
 */
#define VFSI_ERROR_INVALID_ARGUMENT 4

/**
 * The operation was not submitted, for example because an earlier dependency failed.
 */
#define VFSI_ERROR_NOT_ATTEMPTED 5

/**
 * The backend batch failed and this element's final state cannot be proven.
 */
#define VFSI_ERROR_INDETERMINATE 6

/**
 * Fixed capacity of [`vfsi_result::message`], including its trailing NUL.
 */
#define VFSI_RESULT_MESSAGE_SIZE 160

/**
 * ABI-v3 file type values for vfsi_attrs.ftype.
 */
#define VFSI_FTYPE_REGULAR 1

#define VFSI_FTYPE_DIRECTORY 2

#define VFSI_FTYPE_BLOCK 3

#define VFSI_FTYPE_CHAR 4

#define VFSI_FTYPE_SYMLINK 5

#define VFSI_FTYPE_SOCKET 6

#define VFSI_FTYPE_FIFO 7

#define VFSI_ATTR_MODE (1 << 0)

#define VFSI_ATTR_SIZE (1 << 1)

#define VFSI_ATTR_NLINK (1 << 2)

#define VFSI_ATTR_FILEID (1 << 3)

#define VFSI_ATTR_BLOCKS (1 << 4)

#define VFSI_ATTR_UID (1 << 5)

#define VFSI_ATTR_GID (1 << 6)

#define VFSI_ATTR_RDEV (1 << 7)

#define VFSI_ATTR_ATIME (1 << 8)

#define VFSI_ATTR_MTIME (1 << 9)

#define VFSI_ATTR_CTIME (1 << 10)

/**
 * The backend will currently attempt server-side COPY.
 */
#define VFSI_CAP_SERVER_COPY (1 << 0)

/**
 * The backend reports and honors Unix metadata such as modes and ownership.
 */
#define VFSI_CAP_POSIX_METADATA (1 << 1)

/**
 * The backend supports symbolic links.
 */
#define VFSI_CAP_SYMLINKS (1 << 2)

/**
 * The backend supports hard links.
 */
#define VFSI_CAP_HARDLINKS (1 << 3)

/**
 * The backend accepts arbitrary non-UTF-8 Unix path bytes.
 */
#define VFSI_CAP_NON_UTF8_PATHS (1 << 4)

/**
 * The backend implements no-follow metadata operations.
 */
#define VFSI_CAP_LSTAT (1 << 5)

/**
 * Native atomic no-replace rename is implemented (filesystem support may vary).
 */
#define VFSI_CAP_RENAME_NOREPLACE (1 << 6)

/**
 * Native atomic name exchange is implemented (filesystem support may vary).
 */
#define VFSI_CAP_RENAME_EXCHANGE (1 << 7)

/**
 * Genuine retained directory handles are implemented.
 */
#define VFSI_CAP_DIRECTORY_HANDLES (1 << 8)

/**
 * Contents removal can be anchored to a retained directory handle.
 */
#define VFSI_CAP_ANCHORED_REMOVAL (1 << 9)

#define VFSI_IO_SUCCESS 0

#define VFSI_IO_NOT_ATTEMPTED 1

#define VFSI_IO_FAILED 2

#define VFSI_IO_UNKNOWN 3

#define VFSI_READ_PATHS_EACH_VERSION 1

/**
 * Values of vfsi_listing_result.completion.
 */
#define VFSI_LISTING_INCOMPLETE 0

#define VFSI_LISTING_COMPLETE 1

#define VFSI_LISTING_STOPPED 2

/**
 * Version of the additive listing callback with scoped object identity.
 */
#define VFSI_LISTDIR_IDS_VERSION 1

/**
 * Version of the additive validated Linux NFS mount discovery callback.
 */
#define VFSI_MOUNT_INFO_VERSION 1

/**
 * Layout version of vfsi_object_id (independent of the library ABI version).
 */
#define VFSI_OBJECT_ID_VERSION 1

/**
 * Query the final path component itself rather than following a symlink.
 */
#define VFSI_OBJECT_ID_NOFOLLOW 1

/**
 * Additive directory-cohort/cursor API; the C ABI remains version three.
 */
#define VFSI_DIRECTORY_CURSORS_VERSION 1

/**
 * Retained cursor listings with scoped identities from the same observation.
 */
#define VFSI_DIRECTORY_CURSOR_IDS_VERSION 1

/**
 * Maximum number of directory operands in one retained-cursor cohort.
 */
#define VFSI_DIRECTORY_COHORT_MAX 32

/**
 * Opaque, uniquely owned directory seed. Free unused seeds with
 * vfsi_dir_cursor_free. Seeds preserve native parent identity when supported.
 */
typedef struct vfsi_dir_cursor vfsi_dir_cursor;

/**
 * Opaque filesystem handle owned by C.
 */
typedef struct vfsi_fs vfsi_fs;

/**
 * Uniform ABI-v3 result for scalar and vector operations.
 *
 * `index` is the function's count on success, the failing operation index on
 * an attributable error, or `VFSI_INDEX_UNKNOWN`. When the function takes an
 * item result array, inspect every item even when the overall result fails.
 * Confirmed outcomes can survive a sibling failure. An indeterminate item
 * has an unconfirmed outcome. `err_no` retains the backend status and
 * `category` is portable across protocols.
 */
typedef struct vfsi_result {
  uint32_t struct_size;
  uint32_t abi_version;
  size_t index;
  uint32_t category;
  uint32_t err_no;
  char message[VFSI_RESULT_MESSAGE_SIZE];
} vfsi_result;

/**
 * Complete object identity, not an open-instance ID or a durable global ID.
 * Initialize struct_size=sizeof(vfsi_object_id), version=VFSI_OBJECT_ID_VERSION.
 * Compare namespace_id, both fs_id words and fileid; zero values in fs_id or
 * fileid are valid. namespace_id is an opaque nonzero token scoped to this
 * process and loaded library instance; never persist it across reloads.
 * Local mount views share one namespace; NFS views share a configured endpoint
 * regardless of export root/minor version. Different endpoint spellings are
 * conservatively distinct. IDs may be reused after deletion/server changes.
 */
typedef struct vfsi_object_id {
  uint32_t struct_size;
  uint32_t version;
  uint64_t namespace_id;
  /**
   * Full 128-bit backend filesystem ID, high word first. Never truncate it.
   */
  uint64_t fs_id[2];
  uint64_t fileid;
} vfsi_object_id;

/**
 * Attributes returned by [`vfsi_stat`] and passed to listdir callbacks.
 */
typedef struct vfsi_attrs {
  /**
   * Fixed ABI-v3 layout size; do not extend this structure within ABI v3.
   */
  uint32_t struct_size;
  /**
   * ABI version used to populate this structure.
   */
  uint32_t abi_version;
  uint32_t ftype;
  uint32_t mode;
  uint64_t size;
  uint32_t nlink;
  uint64_t fileid;
  uint32_t uid;
  uint32_t gid;
  uint64_t blocks;
  int64_t atime_sec;
  uint32_t atime_nsec;
  int64_t mtime_sec;
  uint32_t mtime_nsec;
  int64_t ctime_sec;
  uint32_t ctime_nsec;
} vfsi_attrs;

/**
 * Exactly one target: path != NULL and fd == -1, or path == NULL and fd >= 0.
 * flags is zero or VFSI_OBJECT_ID_NOFOLLOW (paths only). out points to an
 * initialized version/size header. attrs is optional output-only ABI-v3 storage;
 * when non-NULL, attributes and identity come from the same GETATTR response.
 * Output pointers must be distinct, exclusive and disjoint from all inputs.
 */
typedef struct vfsi_object_id_op {
  const char *path;
  int fd;
  uint32_t flags;
  struct vfsi_object_id *out;
  struct vfsi_attrs *attrs;
} vfsi_object_id_op;

/**
 * Aggregate limits for complete shallow vector listings. Zero is a zero
 * budget; SIZE_MAX explicitly opts out. MODE is always requested.
 */
typedef struct vfsi_listing_options {
  size_t max_entries;
  size_t max_path_bytes;
  uint32_t attributes;
} vfsi_listing_options;

typedef bool (*vfsi_indexed_listdir_cursor_cb)(size_t,
                                               const char*,
                                               const char*,
                                               const struct vfsi_attrs*,
                                               struct vfsi_dir_cursor*,
                                               void*);

/**
 * Check completion against VFSI_LISTING_COMPLETE. Empty directories are explicitly
 * complete with zero delivered entries. Failure leaves every result incomplete.
 */
typedef struct vfsi_listing_result {
  uint32_t completion;
  size_t delivered;
} vfsi_listing_result;

typedef bool (*vfsi_indexed_listdir_cursor_ids_cb)(size_t,
                                                   const char*,
                                                   const char*,
                                                   const struct vfsi_attrs*,
                                                   const struct vfsi_object_id*,
                                                   struct vfsi_dir_cursor*,
                                                   void*);

/**
 * Borrowed server endpoint, export root and local mount point, respectively.
 */
typedef void (*vfsi_nfs_mount_cb)(const char*, const char*, const char*, void*);

typedef bool (*vfsi_indexed_listdir_cb)(size_t,
                                        const char*,
                                        const char*,
                                        const struct vfsi_attrs*,
                                        void*);

typedef bool (*vfsi_indexed_listdir_ids_cb)(size_t,
                                            const char*,
                                            const char*,
                                            const struct vfsi_attrs*,
                                            const struct vfsi_object_id*,
                                            void*);

/**
 * Resource policy for an incremental tree traversal. Zero is a zero limit,
 * not unlimited. Set SIZE_MAX explicitly to opt out of a limit.
 */
typedef struct vfsi_walk_options {
  size_t max_entries;
  size_t max_path_bytes;
  size_t max_depth;
  uint32_t attributes;
  uint8_t sort_by_name;
} vfsi_walk_options;

/**
 * Event kinds: 0=enter directory, 1=entry, 2=leave directory.
 * Return 0=continue, 1=prune directory, 2=stop. Arguments are borrowed.
 */
typedef uint32_t (*vfsi_walk_cb)(const char*, uint32_t, size_t, const struct vfsi_attrs*, void*);

typedef bool (*vfsi_listdir_cb)(const char *name, const struct vfsi_attrs *attrs, void *userdata);

typedef bool (*vfsi_listdirv_cb)(const char *dir,
                                 const char *name,
                                 const struct vfsi_attrs *attrs,
                                 void *userdata);

typedef struct vfsi_open_op {
  const char *path;
  int flags;
  uint32_t mode;
  int fd;
} vfsi_open_op;

typedef struct vfsi_stat_op {
  const char *path;
  struct vfsi_attrs attrs;
} vfsi_stat_op;

typedef struct vfsi_setattr_op {
  const char *path;
  /**
   * Only MODE, SIZE, ATIME and MTIME have value fields in this ABI.
   * Other mask bits are rejected before any operation is submitted.
   */
  uint32_t mask;
  uint32_t mode;
  uint64_t size;
  int64_t atime_sec;
  uint32_t atime_nsec;
  int64_t mtime_sec;
  uint32_t mtime_nsec;
} vfsi_setattr_op;

typedef struct vfsi_pread_op {
  int fd;
  void *buf;
  size_t len;
  uint64_t offset;
  size_t got;
} vfsi_pread_op;

typedef struct vfsi_pwrite_op {
  int fd;
  const void *buf;
  size_t len;
  uint64_t offset;
  size_t wrote;
} vfsi_pwrite_op;

typedef bool (*vfsi_read_stream_cb)(const char *path,
                                    size_t index,
                                    uint64_t offset,
                                    const uint8_t *data,
                                    size_t len,
                                    bool eof,
                                    void *userdata);

typedef bool (*vfsi_read_paths_cb)(const char *path, const uint8_t *data, size_t len, void *userdata);

typedef void (*vfsi_indexed_read_paths_cb)(size_t index,
                                           const uint8_t *data,
                                           size_t len,
                                           void *userdata);

/**
 * Independent I/O status from the optional extended vector symbols.
 * failure_state: 0=success, 1=not attempted, 2=failed, 3=unknown.
 * Counts live only in the corresponding operation's got/wrote field.
 * offset_known is 1 only for an actual confirmed position; eof describes
 * successful reads only. A failed append prefix has no invented position.
 */
typedef struct vfsi_io_result {
  struct vfsi_result status;
  uint32_t failure_state;
  uint64_t offset;
  uint8_t offset_known;
  uint8_t eof;
} vfsi_io_result;

typedef struct vfsi_mkdir_op {
  const char *path;
  uint32_t mode;
} vfsi_mkdir_op;

typedef struct vfsi_rename_op {
  const char *oldpath;
  const char *newpath;
} vfsi_rename_op;

typedef struct vfsi_copy_op {
  const char *src;
  uint64_t src_offset;
  const char *dst;
  uint64_t dst_offset;
  uint64_t length;
  uint8_t to_eof;
} vfsi_copy_op;

#ifdef __cplusplus
extern "C" {
#endif // __cplusplus

/**
 * Query path or retained-descriptor identities in backend vector batches.
 * Returns ABI-v3 results; output IDs are usable only for successful items.
 * Preflight validates every target/header before any backend request. Valid
 * output payloads are cleared before dispatch, including on backend failure.
 * Missing identity components report Unsupported, never fabricated zeros.
 * Follow/no-follow policy changes partition the batch into contiguous runs.
 * A failed backend run retains confirmed sibling identities and leaves later
 * runs not attempted.
 * Planning is bounded by the default directory entry/path-byte limits.
 * A count above the entry limit returns EFBIG with VFSI_INDEX_UNKNOWN
 * without accessing either array.
 *
 * # Safety
 * Follow the module C pointer contract. Each out supplies a readable 8-byte
 * header and exclusive storage for its declared size, at least the v1 layout.
 * Older/smaller headers are rejected without reading/writing past the header.
 * No pointers/outputs may alias. Zero and oversized counts permit null arrays.
 */
struct vfsi_result vfsi_get_object_idv(struct vfsi_fs *fs,
                                       const struct vfsi_object_id_op *ops,
                                       size_t count,
                                       struct vfsi_result *item_results);

/**
 * Query a path identity, with optional VFSI_OBJECT_ID_NOFOLLOW.
 * # Safety
 * Same output-header, storage and pointer contract as vfsi_get_object_idv.
 */
struct vfsi_result vfsi_get_object_id(struct vfsi_fs *fs,
                                      const char *path,
                                      uint32_t flags,
                                      struct vfsi_object_id *out);

/**
 * Query the object pinned by a retained C descriptor, independent of its name.
 * # Safety
 * Same output-header, storage and pointer contract as vfsi_get_object_idv.
 */
struct vfsi_result vfsi_fget_object_id(struct vfsi_fs *fs, int fd, struct vfsi_object_id *out);

/**
 * Free a child cursor not submitted for descent. Null is accepted. This
 * performs no directory enumeration and does not need a live filesystem.
 *
 * # Safety
 * A non-null cursor must be uniquely owned and originate from this API.
 */
void vfsi_dir_cursor_free(struct vfsi_dir_cursor *cursor);

/**
 * Complete bounded shallow listings for an application-owned frontier.
 * Null cursor slots start fresh directory operands. Non-null slots must be
 * unique child seeds returned by this function for the same filesystem handle
 * and original path. After input validation, ALL slots are consumed and set to null,
 * including on listing failure. Invalid inputs leave the slots unchanged.
 *
 * Native child seeds survive between calls. Page continuations stay on the
 * same backend cursor while each cohort is collected, without reopening
 * ancestor paths.
 * Path-based child fallbacks require no-follow resolution. Initial roots use
 * ordinary shallow-listing resolution. All rows/attributes are validated
 * before any callback, with shared entry/path quotas from options.
 *
 * Every non-null child passed to the callback transfers ownership to it,
 * including when it returns false. Retain admitted directories for later
 * descent; free excluded/unused children. Undelivered children are freed by
 * this function. Completion/cancellation match vfsi_listdirs. The callback
 * runs outside the backend lock and may call other filesystem operations.
 *
 * # Safety
 * The vfsi_listdirs pointer contract applies. cursors and results hold count
 * exclusive elements, disjoint from each other and all other inputs. count
 * is at most VFSI_DIRECTORY_COHORT_MAX. Callback strings/attrs are borrowed
 * only during the call; child cursors are uniquely owned after delivery.
 */
int vfsi_listdirs_from_cursors(struct vfsi_fs *fs,
                               const char *const *dirs,
                               struct vfsi_dir_cursor **cursors,
                               size_t count,
                               const struct vfsi_listing_options *options,
                               vfsi_indexed_listdir_cursor_cb cb,
                               void *userdata,
                               struct vfsi_listing_result *results);

/**
 * Retained cursor listings with attributes and scoped identity from the same
 * READDIR observation. No extra GETATTR pass is performed. Unsupported
 * identities fail before callbacks. ABI-v3 attributes and existing symbols
 * remain unchanged; dynamically resolve this optional symbol before use.
 *
 * # Safety
 * The vfsi_listdirs_from_cursors contract applies, including unconditional
 * ownership transfer of delivered children. Identity pointers are borrowed
 * only during their callback; copy the value before returning.
 */
int vfsi_listdirs_from_cursors_with_ids(struct vfsi_fs *fs,
                                        const char *const *dirs,
                                        struct vfsi_dir_cursor **cursors,
                                        size_t count,
                                        const struct vfsi_listing_options *options,
                                        vfsi_indexed_listdir_cursor_ids_cb cb,
                                        void *userdata,
                                        struct vfsi_listing_result *results);

/**
 * Return the ABI version implemented by the loaded library.
 */
uint32_t vfsi_abi_version(void);

/**
 * Return the negotiated NFS minor version, or zero for a non-NFS/invalid
 * handle.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
uint32_t vfsi_nfs_minorversion(const struct vfsi_fs *fs);

/**
 * Return the negotiated SMB dialect revision (`0x0202` through `0x0311`),
 * or zero for a non-SMB/invalid handle.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
uint16_t vfsi_smb_dialect(const struct vfsi_fs *fs);

/**
 * Return the current `VFSI_CAP_*` capability bitset.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
uint64_t vfsi_capabilities(const struct vfsi_fs *fs);

/**
 * Create a local-directory vfsi backend rooted at `root`.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
int vfsi_dummy_open(const char *root, struct vfsi_fs **out);

/**
 * Create a local-directory vfsi backend rooted at `root`, treating
 * `mountpoint` as the kernel-visible root of the same directory. Callers can
 * pass ordinary kernel paths under `mountpoint`, which are mapped to `/`-rooted
 * vfsi paths before they reach the backend.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
int vfsi_dummy_open_mount(const char *root, const char *mountpoint, struct vfsi_fs **out);

/**
 * Connect to an NFSv4 server at `host` and open the export root.
 * Negotiate NFSv4.2, falling back to NFSv4.1.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
int vfsi_nfs_open(const char *host, struct vfsi_fs **out);

/**
 * Connect using an explicit supported NFS minor version (1 or 2).
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
int vfsi_nfs_open_minor(const char *host, uint32_t minorversion, struct vfsi_fs **out);

/**
 * Connect to an NFSv4.1/4.2 server and treat `mountpoint` (a local kernel mount
 * path) as the vfsi root. Callers can then pass ordinary kernel paths.
 * The mountpoint must be absolute and contain no `..` components.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
int vfsi_nfs_open_mount(const char *host, const char *mountpoint, struct vfsi_fs **out);

/**
 * Discover a Linux NFS mount and inherit its version, port and security.
 * `path` must be an absolute directory. Ordinary paths beneath it are mapped
 * to the corresponding remote directory. No AUTH_SYS downgrade or kernel
 * fallback is performed; direct access does not share the kernel cache.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
int vfsi_nfs_from_mount(const char *path, struct vfsi_fs **out);

/**
 * Discover a supported Linux NFS mount without connecting. Uses the same
 * security/version/covering-mount checks as nfs_from_mount. Callback strings
 * preserve path bytes and are borrowed only during one successful invocation.
 * Errors invoke no callback. Other platforms return ENOTSUP.
 *
 * # Safety
 * path must be a live NUL-terminated absolute directory path. The callback
 * and userdata must remain valid; copy any returned strings before returning.
 */
int vfsi_nfs_mount_info(const char *path, vfsi_nfs_mount_cb cb, void *userdata);

/**
 * Connect to an NFSv4.1/4.2 server, mapping a local kernel `mountpoint` to the
 * server-side `export_root` beneath the NFSv4 pseudo-root.
 * Both paths must be absolute and contain no `..` components.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
int vfsi_nfs_open_mount_export(const char *host,
                               const char *export_root,
                               const char *mountpoint,
                               struct vfsi_fs **out);

/**
 * Connect to an SMB2/3 share. `server` may omit port 445; empty username and
 * password strings request guest access. Paths are rooted at the share root.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
int vfsi_smb_open(const char *server,
                  const char *share,
                  const char *username,
                  const char *password,
                  const char *domain,
                  struct vfsi_fs **out);

/**
 * Connect to an SMB2/3 share and map a kernel-visible `mountpoint` onto
 * `share_root` within that share. Both paths must be absolute and may not
 * contain parent-directory components. The share root must be valid UTF-8.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
int vfsi_smb_open_mount(const char *server,
                        const char *share,
                        const char *username,
                        const char *password,
                        const char *domain,
                        const char *share_root,
                        const char *mountpoint,
                        struct vfsi_fs **out);

/**
 * Destroy a filesystem handle returned by one of the `vfsi_*_open*`
 * functions.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
void vfsi_free(struct vfsi_fs *fs);

/**
 * Complete bounded vector listings, with callbacks outside backend locks.
 * Collect the bounded cohort before delivery, so callers may safely fall back
 * on a listing error without mixing a partial snapshot into ordinary scanning.
 * Budgets include duplicate operands. Results are associated with input indices.
 * A false callback stops delivery successfully and is distinguishable from EOF.
 * A callback stop marks the entire cohort stopped, even if an earlier empty
 * directory had no entries to deliver. Requested but absent attributes fail
 * with ENOTSUP before delivery; applications must not fabricate stat values.
 * Operand planning is additionally capped by the default directory entry/path
 * limits, independently of the configured response quotas.
 * Backend first-page fetches use bounded directory cohorts; aggregate quotas
 * and deferred callback delivery span all cohorts, including duplicate inputs.
 *
 * # Safety
 * `fs` must be a live handle. `dirs` and `results` must hold `count` elements,
 * and each directory must be NUL-terminated. `options` must be readable for the
 * call. Callback strings/attributes are borrowed only during the invocation.
 * The callback must not free `fs` or mutate the input/result arrays.
 */
int vfsi_listdirs(struct vfsi_fs *fs,
                  const char *const *dirs,
                  size_t count,
                  const struct vfsi_listing_options *options,
                  vfsi_indexed_listdir_cb cb,
                  void *userdata,
                  struct vfsi_listing_result *results);

/**
 * Bounded listings with attributes and scoped identity from the same READDIR
 * observation. ABI-v3 vfsi_attrs is unchanged. Unsupported identity fails
 * before any delivery; budgets, cancellation and lock behavior match listdirs.
 * No additional per-entry GETATTR pass is performed.
 *
 * # Safety
 * Same pointer and lifetime contract as vfsi_listdirs. The identity pointer
 * is borrowed only for the callback invocation; copy it before returning.
 */
int vfsi_listdirs_with_ids(struct vfsi_fs *fs,
                           const char *const *dirs,
                           size_t count,
                           const struct vfsi_listing_options *options,
                           vfsi_indexed_listdir_ids_cb cb,
                           void *userdata,
                           struct vfsi_listing_result *results);

/**
 * Incremental no-follow traversal. Callbacks run outside the filesystem lock.
 * Pruned directories are never listed. Errors can follow delivered events;
 * callers must not replay side-effectful callbacks through another backend.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
int vfsi_walk(struct vfsi_fs *fs,
              const char *root,
              const struct vfsi_walk_options *options,
              vfsi_walk_cb cb,
              void *userdata);

/**
 * List `dir` and call `cb` for each entry. Returning `false` from `cb`
 * stops the listing.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
int vfsi_listdir(struct vfsi_fs *fs, const char *dir, vfsi_listdir_cb cb, void *userdata);

/**
 * One bounded directory listing. Zero permits only an empty directory.
 * Callbacks run outside the filesystem lock.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
int vfsi_listdir_with_limits(struct vfsi_fs *fs,
                             const char *dir,
                             size_t max_entries,
                             size_t max_path_bytes,
                             vfsi_listdir_cb cb,
                             void *userdata);

/**
 * List several directories in vectorized batches, calling `cb` for each
 * entry with the directory the entry came from.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
int vfsi_listdirv(struct vfsi_fs *fs,
                  const char *const *dirs,
                  size_t count,
                  size_t max_entries,
                  bool recursive,
                  vfsi_listdirv_cb cb,
                  void *userdata);

/**
 * Open a file and return a vfsi descriptor (`>= 0`), or a negative errno.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
int vfsi_open(struct vfsi_fs *fs, const char *path, int flags, uint32_t mode);

/**
 * Close a descriptor opened by [`vfsi_open`].
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
int vfsi_close(struct vfsi_fs *fs, int fd);

/**
 * Open `count` files in one backend vector call. ABI-v2 functions remain
 * available; this and the other `*v` entry points use the uniform ABI-v3
 * overall and per-element result contract.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
struct vfsi_result vfsi_openv(struct vfsi_fs *fs,
                              struct vfsi_open_op *ops,
                              size_t count,
                              struct vfsi_result *item_results);

/**
 * Close a descriptor array in one backend vector call.
 * A successful retry can release the descriptor after an earlier failure
 * transferred remote cleanup to the backend's original session.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
struct vfsi_result vfsi_closev(struct vfsi_fs *fs,
                               const int *fds,
                               size_t count,
                               struct vfsi_result *item_results);

/**
 * Stat `path`, following a final symlink.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
int vfsi_stat(struct vfsi_fs *fs, const char *path, struct vfsi_attrs *out);

/**
 * Stat a path array in one backend vector call.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
struct vfsi_result vfsi_statv(struct vfsi_fs *fs,
                              struct vfsi_stat_op *ops,
                              size_t count,
                              struct vfsi_result *item_results);

/**
 * Set selected attributes for a path array in one backend vector call.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
struct vfsi_result vfsi_setattrv(struct vfsi_fs *fs,
                                 const struct vfsi_setattr_op *ops,
                                 size_t count,
                                 struct vfsi_result *item_results);

/**
 * Enable a private Linux NFS close-to-open data cache before opening files.
 * Returns an errno, or zero on success. The directory must be private (0700).
 *
 * # Safety
 * Supply an exclusively owned live filesystem and a NUL-terminated directory.
 */
int vfsi_nfs_enable_read_cache(struct vfsi_fs *fs,
                               const char *directory,
                               uint64_t max_bytes,
                               uint64_t block_size);

/**
 * Read up to `len` bytes at `offset` into `buf`; writes the actual count to
 * `*got` when non-NULL.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 * The scalar read buffer must contain initialized bytes before this call,
 * because it is borrowed directly as a mutable Rust byte slice.
 */
int vfsi_pread(struct vfsi_fs *fs, int fd, void *buf, size_t len, uint64_t offset, size_t *got);

/**
 * Write `len` bytes at `offset`; writes the actual count to `*wrote`.
 * Handles opened with `O_APPEND` write at EOF regardless of `offset`.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
int vfsi_pwrite(struct vfsi_fs *fs,
                int fd,
                const void *buf,
                size_t len,
                uint64_t offset,
                size_t *wrote);

/**
 * Positioned vector read using caller-owned buffers.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
struct vfsi_result vfsi_preadv(struct vfsi_fs *fs,
                               struct vfsi_pread_op *ops,
                               size_t count,
                               struct vfsi_result *item_results);

/**
 * Positioned vector write using caller-owned buffers.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
struct vfsi_result vfsi_pwritev(struct vfsi_fs *fs,
                                struct vfsi_pwrite_op *ops,
                                size_t count,
                                struct vfsi_result *item_results);

/**
 * Stream several paths in bounded vectorized chunks. Returning `false` from
 * `cb` cancels successfully. Callbacks provide backpressure between bounded
 * read waves and run outside the backend lock. They may query this filesystem.
 * Each file is held open across its read waves. The stream processes bounded
 * groups in input order and may interleave paths within a group.
 * The handle and input arrays must remain live and unchanged during callbacks.
 * On success, `index` counts files whose EOF was delivered to the callback,
 * including an EOF callback that cancels the stream.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
struct vfsi_result vfsi_read_streamv(struct vfsi_fs *fs,
                                     const char *const *paths,
                                     size_t count,
                                     size_t chunk_size,
                                     size_t memory_limit,
                                     vfsi_read_stream_cb cb,
                                     void *userdata);

/**
 * Read the full contents of several files in one vectorized batch, calling
 * `cb` for each file after its data has been fetched.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
int vfsi_read_paths(struct vfsi_fs *fs,
                    const char *const *paths,
                    size_t count,
                    vfsi_read_paths_cb cb,
                    void *userdata);

/**
 * Whole-file vector with an explicit aggregate payload budget. Oversized
 * results are an error, never successful truncation. Zero is a zero budget.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
int vfsi_read_paths_with_limit(struct vfsi_fs *fs,
                               const char *const *paths,
                               size_t count,
                               size_t max_bytes,
                               vfsi_read_paths_cb cb,
                               void *userdata);

/**
 * Read whole files with one status per input and a callback for each success.
 * Indices preserve duplicates. Data is borrowed only during the callback.
 * A successful batch status means inspect all item results, including failures.
 * The total bounds the backend read. The per-file ceiling additionally rejects
 * oversized results before delivery. Neither limit permits successful truncation.
 *
 * # Safety
 * Follow the module pointer contract. Provide count input paths and disjoint
 * writable item results. For count zero, paths, results and callback may be null.
 */
struct vfsi_result vfsi_read_paths_each(struct vfsi_fs *fs,
                                        const char *const *paths,
                                        size_t count,
                                        size_t max_total_bytes,
                                        size_t max_bytes_per_file,
                                        vfsi_indexed_read_paths_cb cb,
                                        void *userdata,
                                        struct vfsi_result *item_results);

/**
 * Independent positioned reads. A successful return means the batch was accepted:
 * inspect every item, including siblings after failures. A return error rejects
 * the batch before dispatch. got includes confirmed failed prefixes;
 * progress never grants replay permission. Never fall back after dispatch.
 * # Safety
 * Same pointer, lifetime and non-aliasing contract as the legacy vector API,
 * with count writable vfsi_io_result outputs. Read buffers may be uninitialized.
 */
struct vfsi_result vfsi_preadv_ex(struct vfsi_fs *fs,
                                  struct vfsi_pread_op *ops,
                                  size_t count,
                                  struct vfsi_io_result *results);

/**
 * Independent positioned writes. A successful return means the batch was accepted:
 * inspect every item, including siblings after failures. A return error rejects
 * the batch before dispatch. wrote includes confirmed failed prefixes;
 * progress never grants replay permission. Never fall back after dispatch.
 * # Safety
 * Same pointer, lifetime and non-aliasing contract as the legacy vector API,
 * with count writable vfsi_io_result outputs. Each nonempty write payload
 * must contain initialized bytes for the full call.
 */
struct vfsi_result vfsi_pwritev_ex(struct vfsi_fs *fs,
                                   struct vfsi_pwrite_op *ops,
                                   size_t count,
                                   struct vfsi_io_result *results);

/**
 * Create a directory (`create_parents != 0` behaves like `mkdir -p`).
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
int vfsi_mkdir(struct vfsi_fs *fs, const char *path, uint32_t mode, int create_parents);

/**
 * Remove a path (directories must be empty).
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
int vfsi_remove(struct vfsi_fs *fs, const char *path);

/**
 * Rename `oldpath` to `newpath`.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
int vfsi_rename(struct vfsi_fs *fs, const char *oldpath, const char *newpath);

/**
 * Copy one extent. When `to_eof` is true, `length` is ignored and copying
 * continues to the source EOF. The backend uses NFSv4.2 COPY or SMB
 * server-side copy when available and falls back to client-side I/O.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
int vfsi_copy(struct vfsi_fs *fs,
              const char *src,
              uint64_t src_offset,
              const char *dst,
              uint64_t dst_offset,
              uint64_t length,
              bool to_eof);

/**
 * Create a directory array in one backend vector call.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
struct vfsi_result vfsi_mkdirv(struct vfsi_fs *fs,
                               const struct vfsi_mkdir_op *ops,
                               size_t count,
                               struct vfsi_result *item_results);

/**
 * Remove a path array in one backend vector call.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
struct vfsi_result vfsi_removev(struct vfsi_fs *fs,
                                const char *const *paths,
                                size_t count,
                                struct vfsi_result *item_results);

/**
 * Rename a path-pair array in one backend vector call.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
struct vfsi_result vfsi_renamev(struct vfsi_fs *fs,
                                const struct vfsi_rename_op *ops,
                                size_t count,
                                struct vfsi_result *item_results);

/**
 * Copy independent extent pairs in one backend vector call.
 * Submit a dependent copy separately after checking its predecessor's result.
 *
 * # Safety
 * All pointers, buffers and callbacks must satisfy the module-level C
 * pointer contract for their documented lengths and the full call duration.
 */
struct vfsi_result vfsi_copyv(struct vfsi_fs *fs,
                              const struct vfsi_copy_op *ops,
                              size_t count,
                              struct vfsi_result *item_results);

#ifdef __cplusplus
}  // extern "C"
#endif  // __cplusplus

#endif  /* VFSI_H */
