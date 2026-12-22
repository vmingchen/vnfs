"""Exercise four framework integrations on an isolated vnfs-test-server."""

import gc
import json
import os
import sys
import uuid
from importlib.metadata import version

import pytest
from nfs4fs import Nfs4FileSystem


def batch(options, keys):
    with Nfs4FileSystem(**options) as fs:
        before = fs.stats()["rpc_calls"]
        values = fs.cat(keys)
        calls = fs.stats()["rpc_calls"] - before
        assert 0 < calls < len(keys), calls
        try:
            fs.cat_file("/missing")
        except FileNotFoundError:
            pass
        else:
            raise AssertionError("missing file accepted")
        assert not fs.stats()["open_handles"]
    assert fs.stats()["closed"]
    return [int(values[k]) for k in keys], calls, os.getpid()


class Samples:
    def __init__(self, options):
        self.options = options

    def __len__(self):
        return 32

    def __getitems__(self, indices):
        values, calls, pid = batch(self.options, [f"/{i}" for i in indices])
        return [(v, calls, pid) for v in values]


def workers(options):
    from distributed import Client, LocalCluster
    from torch.utils.data import DataLoader

    loader = DataLoader(
        Samples(options),
        batch_size=8,
        num_workers=2,
        multiprocessing_context="spawn",
        timeout=60,
    )
    rows = [
        (int(v), int(n), int(pid))
        for values, calls, pids in loader
        for v, n, pid in zip(values, calls, pids)
    ]
    assert [v for v, _, _ in rows] == list(range(32))
    assert len({pid for _, _, pid in rows}) == 2
    print("torch", [rows[i][1] for i in range(0, 32, 8)])
    missing = DataLoader(
        Samples(options),
        batch_sampler=[[99]],
        num_workers=1,
        multiprocessing_context="spawn",
        timeout=60,
    )
    with pytest.raises(FileNotFoundError):
        list(missing)
    with LocalCluster(
        n_workers=2, threads_per_worker=1, processes=True, dashboard_address=None
    ) as cluster, Client(cluster) as client:
        client.wait_for_workers(2, timeout=45)
        futures = [
            client.submit(
                batch,
                options,
                [f"/{j}" for j in range(i * 8, i * 8 + 8)],
                workers=[worker],
            )
            for i, worker in enumerate(client.scheduler_info()["workers"])
        ]
        results = client.gather(futures)
        assert len({pid for _, _, pid in results}) == 2
        assert [v for values, _, _ in results for v in values] == list(range(16))
        with pytest.raises(FileNotFoundError):
            client.submit(batch, options, ["/missing"]).result(timeout=30)
        print("distributed", [n for _, n, _ in results])


def tables(options):
    import pandas as pd
    import pyarrow as pa
    import pyarrow.dataset as ds
    import pyarrow.parquet as pq

    with Nfs4FileSystem(**options) as fs:
        frame = pd.DataFrame({"id": range(8), "value": range(10, 18)})
        fs.mkdir("/parts")
        sink = pa.BufferOutputStream()
        pq.write_table(
            pa.Table.from_pandas(frame, preserve_index=False), sink, row_group_size=2
        )
        fs.pipe(
            {
                "/input.csv": frame.to_csv(index=False).encode(),
                "/parts/input.parquet": sink.getvalue().to_pybytes(),
            }
        )
        for label in ("csv", "parquet", "dataset"):
            before = fs.stats()["rpc_calls"]
            if label == "csv":
                with fs.open("/input.csv", "rb") as source:
                    pd.testing.assert_frame_equal(pd.read_csv(source), frame)
            elif label == "parquet":
                with fs.open("/parts/input.parquet", "rb") as source:
                    pd.testing.assert_frame_equal(
                        pd.read_parquet(source, engine="pyarrow"), frame
                    )
            else:
                dataset = ds.dataset("/parts", filesystem=fs, format="parquet")
                (fragment,) = dataset.get_fragments()
                groups = fragment.split_by_row_group(filter=ds.field("id") >= 6)
                assert [g.id for part in groups for g in part.row_groups] == [3]
                selected = dataset.to_table(
                    columns=["value"], filter=ds.field("id") >= 6
                )
                assert selected.to_pydict() == {"value": [16, 17]}
            stats = fs.stats()
            assert stats["rpc_calls"] > before
            if label != "dataset":
                assert not stats["open_handles"]
            else:
                del dataset, selected, fragment, groups
                with pytest.raises(FileNotFoundError):
                    ds.dataset("/missing", filesystem=fs, format="parquet")
                gc.collect()
                assert not fs.stats()["open_handles"]
            print(label, json.dumps({"rpc_calls": stats["rpc_calls"] - before}))
    assert fs.stats()["closed"] and not fs.stats()["open_handles"]


def main(minor):
    if not __debug__:
        raise SystemExit("enable assertions")
    options = dict(
        host="127.0.0.1:12049",
        root="apps-" + uuid.uuid4().hex,
        minor_version=minor,
        auth="auth_sys",
        metrics=True,
        skip_instance_cache=True,
    )
    with Nfs4FileSystem(**options) as fs:
        assert fs.diagnostics()["slots"][0]["minor_version"] == minor
        print(
            minor,
            {
                k: version(k)
                for k in ("pandas", "pyarrow", "torch", "distributed", "dask", "fsspec")
            },
        )
        fs.mkdir("/", create_parents=False)
        try:
            fs.pipe({f"/{i}": str(i).encode() for i in range(32)})
            tables(options)
            workers(options)
        finally:
            fs.rm("/", recursive=True)


if __name__ == "__main__":
    main(int(sys.argv[1]))
