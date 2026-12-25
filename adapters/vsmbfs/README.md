# vsmbfs

Read a batch of files from an SMB share with one `fs.cat(paths)` call.
`vsmbfs` brings the `vsmb` client to Python libraries that use `fsspec`.

```sh
python -m pip install vsmbfs
```

```python
import os

import fsspec
import vsmbfs

with fsspec.filesystem(
    "vsmbfs",
    host="files.example",
    share="data",
    username=os.environ["SMB_USER"],
    password=os.environ["SMB_PASSWORD"],
) as fs:
    files = fs.cat(["/reports/january.csv", "/reports/february.csv"])
for path, data in files.items():
    print(path, len(data))
```

Set `SMB_USER` and `SMB_PASSWORD` and substitute your server, share and paths.
Give `cat` the whole list so the client can batch independent SMB requests.
For larger files, use `fs.cat_ranges(paths, starts, ends)` to fetch only
the byte ranges you need.

Transactional writes are currently unsupported: the SMB backend cannot enforce
private creation permissions or preserve POSIX modes. They raise
`NotImplementedError` before allocating a write spool or changing remote files.
Ordinary reads, writes, uploads, and vector buffering remain supported.
