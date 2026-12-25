# vfsi-fsspec

Give `fsspec` a list of paths and let the backend batch the work.
`vfsi-fsspec` shares buffering, caching and transaction support between
[nfs4fs](https://pypi.org/project/nfs4fs/) for NFS and
[vsmbfs](https://pypi.org/project/vsmbfs/) for SMB. Install the package
for your protocol to get this engine automatically.

## Batching files

With a configured `nfs4fs` or `vsmbfs` filesystem, pass the paths together
so the backend can schedule independent I/O in batches.

```python
paths = ["/incoming/a.csv", "/incoming/b.csv"]
contents = fs.cat(paths)  # Complete files, keyed by path.
```

If you only need the first 128 bytes of each file, request the same
range for every path. Results follow input order.

```python
headers = fs.cat_ranges(paths, 0, 128, on_error="raise")
```

## Read buffering

Native buffering requires [development builds of both packages](https://github.com/vmingchen/vnfs/blob/main/adapters/nfs4fs/README.md#local-development).
With published `vfsi-fsspec` 0.1.24, omit `cache_engine`.

On Linux with direct NFS, use `cache_engine="native"` to compare Rust
read-ahead, fixed headers, sliding byte windows, whole files, known parts,
block retention, sparse range planning and listing storage
with the default `"python"` engine. Python coordinates open files, vector
dispatch, background workers, JSON encoding, source validation and recovery.
The native persistent wrapper uses Rust for backing-file I/O and atomic index
replacement. Its directory remains readable by the Python engine.
See [nfs4fs buffering](https://github.com/vmingchen/vnfs/blob/main/adapters/nfs4fs/README.md#file-buffering) for memory
limits, bypass and counters.

## Read limits and transactions

The shared engine requires a native extension with bounded `read_all_many`
support. It checks this requirement before connecting.

Partial open-ended `cat_file` reads and all open-ended `cat_ranges` reads use
the EOF observed during size validation as their exclusive end. Later growth
is excluded from that read, so it cannot exceed the checked allocation budget;
truncation may produce a short read. This bounds the range, not a snapshot of
its contents.
Whole-file `cat_file` reads (normalized start zero, no end) retain the native
read-to-EOF fast path, which enforces the allocation budget while reading.

Transactional writes require both a native creation-permissions API and a backend
with POSIX permission support. Unsupported backends, including current SMB,
reject transactional writes before allocating a spool or creating staging files;
ordinary I/O remains supported. A method signature alone is not a capability.

## Independent native I/O outcomes

Native modules with independent I/O outcomes provide `preadv`, `pwritev`, `appendv` and
`read_allv`. These return one success value or exception per input. Exceptions
retain `failure_state` (`not_attempted`, `failed` or `unknown`) and optional
`read_prefix`/`read_offset`/`read_eof` or `bytes_written`. Within an accepted
batch, an unsupported input returns a `NotImplementedError` in its own slot.
Rejection of the entire batch before dispatch raises an exception.
A failed operation can still report partial progress. Never replay a mutation
whose outcome is unknown.

Grouped buffered I/O uses these methods when available: healthy reads are kept,
only failed read suffixes can recover, and healthy writes continue through later
waves. If a native module lacks independent outcomes, grouped I/O uses its
`*_many` methods and their more limited failure information.
