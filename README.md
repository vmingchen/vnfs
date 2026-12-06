# VFSI: Vectorized Filesystem Interfaces

[![CI](https://github.com/vmingchen/vnfs/actions/workflows/ci.yml/badge.svg)](https://github.com/vmingchen/vnfs/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/vnfs.svg)](https://crates.io/crates/vnfs)
[![PyPI](https://img.shields.io/pypi/v/nfs4fs.svg)](https://pypi.org/project/nfs4fs/)
[![Python](https://img.shields.io/pypi/pyversions/nfs4fs.svg)](https://pypi.org/project/nfs4fs/)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)

VFSI is a Rust filesystem client built around vector operations. It grew out
of my PhD research on
[vNFS](https://www.usenix.org/conference/fast17/technical-sessions/presentation/chen)
and [related work on filesystem
interfaces](https://www.fsl.cs.sunysb.edu/docs/cosy-hotos/hotstorage17posux.pdf).
It batches independent file operations into a small number of protocol
requests, letting applications benefit from NFSv4 compounds and SMB2/3
compound requests without mounting a filesystem or rewriting their data paths
in C.

The original vNFS research proposed porting applications to faster,
vectorized filesystem interfaces in 2017. Making such ports widespread was
difficult then. With today's agentic coding tools, we can make them practical.

The repository provides:

- portable vector operations through `Vfsi` and singular helpers through `VfsiExt`;
- NFSv4.1, NFSv4.2, optional SMB2/3, and local backends;
- the [`nfs4fs`](https://pypi.org/project/nfs4fs/) NFS fsspec package, the
  low-level Python [`vsmb`](https://pypi.org/project/vsmb/) client, and the
  [`vsmbfs`](https://pypi.org/project/vsmbfs/) fsspec adapter for SMB;
- the [`libntirpc-sys`](https://crates.io/crates/libntirpc-sys) Rust bindings
  for libntirpc;
- a versioned [C ABI](bindings/c/) with a checked-in header;
- integration tests against NFS-Ganesha, a patched NFSv4.2 COPY server, and
  Samba dialects from SMB 2.1 through SMB 3.1.1.

Development, issues, and releases live in [vmingchen/vnfs](https://github.com/vmingchen/vnfs).
[vfsi/vfsi](https://github.com/vfsi/vfsi) is its promoted public mirror.
The [version manifest](ecosystem/versions.toml) records published packages and
the four pinned application ports; see the [repository policy](docs/PROJECT_ORGANIZATION.md).

## Read three files in one round trip

The [vNFS paper’s home-directory example](https://www.usenix.org/sites/default/files/fast17_full_proceedings.pdf#page=313)
reads three shell configuration files in one NFSv4 COMPOUND. Try it with
`python -m pip install nfs4fs` on Linux with CPython 3.9 or newer. Set the
server and the remote directory where all three files exist.

```python
import fsspec

paths = ["/.bashrc", "/.bash_profile", "/.bash_login"]
with fsspec.filesystem(
    "nfs4", host="nfs.example.com", root="/home/Bob", auth="auth_sys"
) as fs:
    contents = fs.cat_ranges(paths, 0, 4096, on_error="raise")

for path, data in zip(paths, contents):
    print(f"{path}: {len(data)} bytes")
```

`cat_ranges` reads up to 4 KiB per file. For regular files and within the
server’s negotiated limits, vNFS reuses the home directory’s filehandle and
packs the OPEN, READ, and CLOSE operations for all three files into one NFS
COMPOUND. The batch takes one network round trip after connection setup.

See the [nfs4fs guide](adapters/nfs4fs/) and [vsmbfs guide](adapters/vsmbfs/)
for installation and configuration. The [frozen `du` benchmark](docs/du-benchmark.md)
reports output parity, RPC counts, and timings for a metadata-heavy NFS tree.

## Rust operation naming

Frontend vector methods use `v` + operation, such as `Vfsi::vstatfs`.
Singular helpers in `VfsiExt` omit the prefix, such as `statfs`, and delegate
to the vector operation. Shared backend methods add `_impl`, such as
`vstatfs_impl`. Backend-specific helpers, when needed, use `_nfs`, `_local`,
or `_smb`, such as `vstatfs_nfs`. Scalar backend operations omit `v`, for
example `open_impl`. Modifiers precede the suffix, as in `vread_into_impl`.

Backend implementers import `vfsi_sync::backend::{HandleBackend, VectorBackend}`.
`HandleBackend` defines handle I/O, metadata, and lifecycle hooks;
`VectorBackend: HandleBackend` adds vector engines and workflow overrides.
Both are object-safe execution contracts. Shared defaults live in
`vfsi_sync::backend::helpers`. Applications use `Vfsi` for vector operations
and `VfsiExt` for singular helpers and composed workflows. The old `FileSystem`
and `Backend` names and `sfsi`/`vfsi` namespace aliases are removed.
Lifecycle/configuration methods keep descriptive names, and protocol internals
keep their wire vocabulary. `VfsiExt` also provides bulk composed workflows.

Vector methods on `Vfsi` return `VecResult<T>`: an outer rejection means no
input was dispatched; otherwise each input has its own success or `OpError`.
Results retain input order without requiring sequential execution. An item
error records completion certainty and any acknowledged I/O progress.
`VfsiExt` provides strict conveniences such as `getattrs_all` and
`listdirs_all`; these select one error after execution and discard other
outcomes. Use vector results directly for selective recovery, without assuming
a successful prefix or automatically replaying failed mutations.

This is a breaking Rust migration. `VecFs`/`VecFsExt` are removed, backend
typed opens use `vopen_impl` with per-input outcomes, and all writes use the
borrowed `vwrite_impl` boundary. Owned preparation storage uses
`WriteOp::borrowed()` without copying payloads. See the
[vector-result migration guide](docs/vector-results-migration.md) for ownership,
failure certainty, compatibility policies and the remaining verification gates.
Typed attribute updates use `vsetattrs_impl`; raw attribute masks use
`vsetattrs_raw_impl`. C/Python operation names are unchanged. See the
[backend guide](docs/BACKENDS.md) for current execution contracts and the
remaining compatibility aliases.

## Copy options

The shared extent-copy backend entry point is `vcopy_impl(pairs, CopyOptions)`.
`CopyOptions::new()` follows final source symlinks and allows server-side copy
with a client-copy fallback. Use `.with_follow_source_symlinks(false)` to recreate
source links with their original text; offsets and length do not apply to links.
Data-copy destination symlinks keep their existing following behavior. Local
and NFS support preserving source links; SMB returns an unsupported error for
that option. Existing whole-file frontend and binding calls retain the default
following behavior. The former backend `copyv` and `lcopyv` methods are consolidated
into `vcopy_impl`; `vcopy_data_impl` (formerly `dupv`) is the explicit client-copy engine.

## Project organization

The platform is organized as a modular monorepo: shared contracts, synchronous
interfaces, protocol backends, bindings, and adapters are separate workspace
packages while the published `vnfs` crate provides the NFS-facing application API.
Modified
third-party applications live in independent VFSI organization repositories
and are registered at pinned revisions rather than vendored or added as
submodules.

See [VFSI project organization](docs/PROJECT_ORGANIZATION.md) for the source
tree, repository ownership, API facets, port naming, maturity, compatibility,
and mirror-promotion policies.
The [documentation index](docs/README.md) separates current guides from dated
benchmark and release records.

## Rust

Use `vnfs` for the NFS-focused application crate, `vfsi-core` and
`vfsi-sync` for backend-neutral interfaces, and the protocol crates
`vfsi-nfs`, `vfsi-smb`, `vfsi-posix`, and `vfsi-uring` when selecting backends
directly. `vfsi-local` supplies shared local machinery, not a default executor.
This keeps protocol dependencies out of packages that do not use them.

NFS connections negotiate NFSv4.2 and fall back to NFSv4.1. Rust clients use
AUTH_SYS by default and can opt into Kerberos RPCSEC_GSS (`krb5` or `krb5i`)
with the `rpcsec-gss` feature. Server-side COPY is capability-aware
and falls back to client-side I/O when unavailable. The
separate `vfsi-smb` backend negotiates SMB 2.0.2 through SMB 3.1.1, observes
server credit and I/O limits, reconnects transport sessions, and uses
server-side copy when the server advertises it.

## Project status

VFSI and its Python packages are beta software. The core behavior is covered
by Rust, Python, upstream `fsspec` contract, C ABI, NFS, and Samba integration
tests. AUTH_SYS remains the default; Rust and Python clients can opt into
Kerberos RPCSEC_GSS (`krb5` or `krb5i`). The private-realm integration test
covers authentication, renewable-ticket expiry, and reconnect.
The API is synchronous, and Linux is the only native-package platform. Read-only NFS
operations recover automatically from transport and session failures with
bounded reconnect/reopen attempts; mutations are not replayed when a lost
reply makes their outcome ambiguous. See the [`vnfs` production notes and
failure semantics](crates/vnfs/README.md#before-production).

Issues and focused pull requests are welcome. Start with
[CONTRIBUTING.md](CONTRIBUTING.md); security reports follow
[SECURITY.md](SECURITY.md).

## Background

NFSv4 compounds are defined by the NFS standards, but conventional POSIX-style
APIs rarely expose them to applications. VFSI follows the idea explored in the
FAST '17 paper [vNFS: Maximizing NFS Performance with Compounds and Vectorized
I/O](https://www.usenix.org/conference/fast17/technical-sessions/presentation/chen).
The original research client was implemented in C; this repository provides a
Rust implementation and protocol-neutral bindings.

## License

Licensed under either [Apache License 2.0](LICENSE-APACHE) or
[MIT](LICENSE-MIT), at your option.
