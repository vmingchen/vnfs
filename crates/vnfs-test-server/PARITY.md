# Session-based NFS operation coverage

The optional [RENAME2 extension](../../docs/NFS_EXTENSIONS.md) is private to
vNFS and excluded from the standard operation matrix.

The reference is the VFS export at `vfsi/xattr` commit
`ec1993746f815f32396f0de36cc7614658a33173`, pinned in
`ci/nfs-ganesha/Dockerfile`. The local Ganesha checkout has a remote named
`vfsi` with branches `next` and `xattr`. Both have the same dispatch table in
`src/Protocols/NFS/nfs4_Compound.c`. This comparison covers operations,
including opt-in features, and does not imply identical server configuration
or support for every optional argument, state protection method or FSAL.

| Area | Implemented operations |
| --- | --- |
| Session and recovery | EXCHANGE_ID, CREATE_SESSION, BIND_CONN_TO_SESSION, BACKCHANNEL_CTL, SEQUENCE, DESTROY_SESSION, DESTROY_CLIENTID, RECLAIM_COMPLETE |
| Navigation | PUTROOTFH, PUTPUBFH, PUTFH, GETFH, SAVEFH, RESTOREFH, LOOKUP, LOOKUPP, READDIR, READLINK |
| Attributes and discovery | ACCESS, GETATTR, SETATTR, VERIFY, NVERIFY, SECINFO, SECINFO_NO_NAME |
| Namespace and data | CREATE, LINK, REMOVE, RENAME, READ, WRITE, COMMIT |
| File state | OPEN, OPEN_DOWNGRADE, CLOSE, LOCK, LOCKT, LOCKU, TEST_STATEID, FREE_STATEID, DELEGRETURN |
| File layouts with `--pnfs` | GETDEVICEINFO, GETDEVICELIST, LAYOUTGET, LAYOUTCOMMIT, LAYOUTRETURN |
| v4.2 storage | ALLOCATE, DEALLOCATE, READ_PLUS, SEEK, IO_ADVISE |
| v4.2 intra-export copies | COPY, OFFLOAD_STATUS, OFFLOAD_CANCEL |
| v4.2 inter-server copies (opt-in) | COPY_NOTIFY, synchronous COPY, OFFLOAD_CANCEL |
| v4.2 layout reports | LAYOUTERROR, LAYOUTSTATS |
| v4.2 Linux user attributes | GETXATTR, SETXATTR, LISTXATTRS (LISTXATTR in the bindings), REMOVEXATTR |

Use `--rw` for mutations and `--delegations` for delegation grants and recalls.
IO_ADVISE can report no accepted hints. A backchannel is required for callback
delivery. The default VFS fixture has no separate data server.

DELEGPURGE, OPENATTR, GET_DIR_DELEGATION and WANT_DELEGATION return
NOTSUPP. No shared secret is negotiated, so SET_SSV returns INVAL.
The v4.0-only operations OPEN_CONFIRM, RENEW, SETCLIENTID,
SETCLIENTID_CONFIRM and RELEASE_LOCKOWNER return NOTSUPP in a session.
WRITE_SAME and CLONE return NOTSUPP in v4.2. COPY_NOTIFY returns NOTSUPP
unless `--copy-peer` enables the two-server fixture. A v4.2 operation
sent to v4.1 returns OP_ILLEGAL. A recognized operation can be targeted by a
failure or delay rule even when its ordinary result is NOTSUPP. Reply drops
require successful execution.

## Ganesha discrepancies and Linux cross-checks

These findings come from source comparison with the pinned revision and
[Linux v6.18 nfsd](https://github.com/torvalds/linux/tree/v6.18/fs/nfsd).
The loopback tests exercise the Rust server. They do not require Ganesha.

* In `src/FSAL/posix_acls.c`, Ganesha sets DELETE_CHILD on a directory
  entry with raw write permission even when the POSIX ACL mask removes
  write access. The fixture derives directory permissions from the masked
  entry. As in Linux [nfs4acl.c](https://github.com/torvalds/linux/blob/v6.18/fs/nfsd/nfs4acl.c),
  group allows precede group denies, and ordered EVERYONE@ entries apply
  to the owner, owning group and named principals.
* Ganesha dispatches BACKCHANNEL_CTL and WANT_DELEGATION to
  `nfs4_op_illegal` despite their defined v4.1 opcodes. See
  [RFC 8881 §18.33](https://www.rfc-editor.org/rfc/rfc8881#section-18.33).
  Linux handles callback updates in `nfs4state.c` and decodes WANT_DELEGATION
  as unsupported in `nfs4xdr.c`. The fixture follows that distinction.
* The ordering checks in `nfs4_Compound.c` omit the failing result for
  OP_NOT_IN_SESSION and NOT_ONLY_OP. Linux `nfs41_check_op_ordering` and
  `nfsd4_proc_compound` identify the failing first operation. The Rust
  response includes its opcode and status and executes no later operation.
* `nfs4_op_exchange_id.c` unconditionally selects SP4_NONE. A protected
  request must not silently establish unprotected state. The fixture rejects
  unsupported protection before changing any client record. Linux
  `nfsd4_exchange_id` also rejects unprotected machine-credential requests
  and unsupported SSV encryption. Linux additionally supports machine
  credentials over suitable GSS connections.
* VFS `vfs/main-c.in.cmake` advertises a 1024-byte MAXNAME even where the
  filesystem limits components to 255 bytes. Like Linux
  `nfsd4_encode_fattr4_maxname`, the fixture queries the backing filesystem.
  GETATTR, VERIFY, NVERIFY and READDIR use the same value.
* VFS LOCKT can miss a local POSIX lock. Ganesha can also expose its internal
  zero length and synthetic `ganesha_unknown_owner` in conflict replies.
  Linux `nfsd4_lockt` tests the backing lock and `nfs4_set_lock_denied`
  preserves known owners. The fixture queries OFD locks and encodes an
  unbounded NFS range per [RFC 8881 §18.10](https://www.rfc-editor.org/rfc/rfc8881#section-18.10).
* Ganesha MDCACHE `mdcache_xattrs.c` passes mutations through without
  invalidating cached timestamps. The fixture refreshes attributes and
  reports change info after each successful mutation, as in Linux
  `nfsd4_setxattr` and `nfsd4_removexattr`. A symlink xattr request can
  give SERVERFAULT on Ganesha VFS. The fixture applies Linux
  `fs/xattr.c` user namespace restrictions without touching the target.
* Ganesha's `nfs4_op_seek` only calls the filesystem when state lookup
  returns a state object. An accepted anonymous stateid can therefore
  bypass the extent search. The fixture checks the actual file for both
  anonymous and stateful requests. For READ_PLUS, Linux
  `nfsd4_encode_read_plus` emits no segments at EOF
  and preserves the offset of returned data. The fixture does the same.
  For SEEK_DATA inside a trailing hole, the fixture follows
  [RFC 7862 §15.11](https://www.rfc-editor.org/rfc/rfc7862#section-15.11)
  and reports success with EOF even when Linux lseek returns ENXIO.

## Reproduction

Run `cargo test --locked -p vnfs-test-server --bin vnfs-test-server` for
unit tests including the opcode-to-fault mapping. Run
`bash scripts/test-vnfs-server.sh MODE` from the workspace root on Linux with
the runner's isolated network and mount namespaces. Use `protocol` for
session ordering, protection and name limits, `delegation` for the changed
callback program and replay, `locking` for local and NFS conflicts, `sparse`
for extent handling and `xattr` for attribute mutations. The `pnfs`,
`offload`, `fault`, `replay`, `native-mount` and `client-suites` modes cover
the remaining major client paths.

To inject failures into callback control and recover a dropped reply on a
private loopback port, run the following from the workspace root.

```sh
cargo build --locked -p vnfs-test-server
for minor in 1 2; do
    python3 -B crates/vnfs-test-server/tests/session_lifecycle.py "$minor" control-faults \
        target/debug/vnfs-test-server
done
```
