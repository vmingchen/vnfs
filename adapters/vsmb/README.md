# vsmb

Use `vsmb` to work directly with SMB2 and SMB3 shares from Python.
One `stat_many` call gives you metadata for a batch of paths and identifies
individual failures so you can keep the successful results.

```sh
python -m pip install vsmb
```

Published wheels support standard CPython 3.9 and newer on Linux x86-64 and
AArch64 with glibc 2.28 or newer. A separate wheel supports free-threaded
CPython 3.14 on Linux x86-64 with the same glibc minimum.

```python
from vsmb import SmbClient

with SmbClient(
    host="files.example",
    share="data",
    username="user",
    password="secret",
) as client:
    paths = ["/reports/january.csv", "/reports/february.csv"]
    results, errors = client.stat_many(paths)
    for index, path in enumerate(paths):
        if index in errors:
            print(path, errors[index])
        else:
            print(path, results[index]["size"])
```

Use `client.close_many([fd])` to release a descriptor returned by `client.open()`.
Exiting the context manager closes the client.

This package deliberately has no fsspec dependency. Install `vsmbfs` for the
fsspec-compatible filesystem API. Rust applications should use the separate
`vfsi-smb` crate.
