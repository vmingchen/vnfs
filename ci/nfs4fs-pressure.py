"""Check actual server write limits in scripts/test-vnfs-server.sh python-pressure."""

import argparse
import errno

import fsspec


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("minor", type=int, choices=(1, 2))
    parser.add_argument("limit", choices=("quota", "space"))
    args = parser.parse_args()
    if not __debug__:
        parser.error("run without Python optimization to enable checks")
    expected = errno.EDQUOT if args.limit == "quota" else errno.ENOSPC
    options = dict(
        host="127.0.0.1:12049",
        auth="auth_sys",
        minor_version=args.minor,
        skip_instance_cache=True,
    )
    data = b"x" * (128 * 1024)
    with fsspec.filesystem("nfs4", **options) as fs:
        with fs.open("/pressure", "xb", write_buffering=False) as writer:
            assert writer.write(data) == len(data)
            try:
                writer.write(b"!")
            except OSError as error:
                assert error.errno == expected, error
            else:
                raise AssertionError("write unexpectedly exceeded the server limit")
    with fsspec.filesystem("nfs4", **options) as observer:
        assert observer.cat_file("/pressure") == data
        observer.rm("/pressure")
    print(f"NFSv4.{args.minor} {errno.errorcode[expected]} verified")


if __name__ == "__main__":
    main()
