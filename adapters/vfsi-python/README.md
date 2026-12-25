# vfsi-python-native

Expose batched filesystem operations to Python with one set of PyO3
bindings for NFS, SMB and local test backends. This private crate is
for adapter authors. Python applications can install
[nfs4fs](../nfs4fs/README.md) or [vsmb](../vsmb/README.md) directly.

## Choosing a backend

The adapter selects a backend through Cargo features. None are enabled by
default.

| Feature | Backend |
| --- | --- |
| `nfs` | NFS with server-side copy support |
| `nfs-rpcsec-gss` | NFS with RPCSEC_GSS authentication |
| `smb` | SMB2 and SMB3 |
| `dummy` | Local POSIX filesystem for testing |

This crate has its own Cargo workspace. From the repository root, check the
bindings against the local backend with

```sh
cargo check --locked --manifest-path adapters/vfsi-python/Cargo.toml --features dummy
```
