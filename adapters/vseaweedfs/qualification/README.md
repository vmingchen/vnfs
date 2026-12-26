# Application compatibility

Use a private Python environment with the candidate wheels for `vfsi-fsspec`
and `vseaweedfs`. Install PyArrow, Pandas, Polars, Dask distributed, psutil and
a CPU build of PyTorch compatible with that interpreter. Keep the same wheels
and application versions across runs. The runner requires all packages.

From the vNFS checkout, generate the reference once in a private workspace.

```sh
cargo build --release --locked -p vfsi-seaweedfs --example verify_reads
runner=adapters/vseaweedfs/qualification/apps.py
work=$(mktemp -d)
python "$runner" --prepare "$work/reference"
```

Use the incumbent uploader to copy the four files unchanged to a dedicated
staging directory. Keep it immutable. The runner only reads the remote
directory. Supply the service owner's end-to-end latency and process-tree
RSS budgets. The following numbers are examples. Allow time for worker
startup and restart. Use an outer watchdog in case a native call stalls.

```sh
timeout -k 15s 180s python "$runner" --verify "$work/reference" \
  --host "$FILER" --root "$STAGING_ROOT" --mtls ca.crt reader.crt reader.key reader.token \
  --volume volume1.example.org:8080 --volume volume2.example.org:8080 \
  --rust "$PWD/target/release/examples/verify_reads" \
  --max-seconds 120 --max-mib 4096 > "$work/result.json"
```

Use `--plaintext` instead of `--mtls` only on isolated, trusted fixtures.
The paths and identity must be valid for both the Python and Rust clients.
Repeat `--volume` for each advertised replica to enforce the same HTTPS
allowlist in Python and Rust. Omitting it trusts the filer's endpoint
selection. Plaintext runs reject the flag.
The runner reuses a client across fsspec bulk operations, seeks, mixed
missing-file errors, Arrow filtering, Pandas projection and lazy Polars
scans. Spawned PyTorch workers and two local Dask workers independently read
each partition and compare SHA-256 values with the reference. Dask cancels a
queued read, restarts workers and repeats the comparison. Two Rust verifier
processes compare all bytes and lengths. Each application uses the same
4,096 deterministic rows. Errors, leaked multiprocessing workers, incomplete
sampling and budget overruns fail the run.

Retain the exit status, JSON report, wheel and verifier digests and immutable
dataset generation. RSS sums samples taken every 100 ms and can count shared
pages more than once. Latency includes imports and process management.
A local distributed scheduler exercises process boundaries. It cannot
qualify a particular multi-host Dask deployment.
