# vfsi-python-native

This private Rust crate shares PyO3 bindings between
[nfs4fs](../nfs4fs/README.md) and [vsmb](../vsmb/README.md). To use the
bindings from Python, install the corresponding adapter.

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
