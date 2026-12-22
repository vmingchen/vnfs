"""Pause an open reader across vnfs-test-server's two-second lease."""

import errno
import sys
import time
import uuid

import fsspec

from nfs_outcome_fixture import NfsOutcomeProxy, READ, operations, word

BADSESSION = 10052
EXPIRED = 10011


class LeaseProbe(NfsOutcomeProxy):
    expired = False

    def observe_reply(self, request, reply):
        if len(reply) >= 28 and word(reply, 24) in (BADSESSION, EXPIRED):
            if any(code == READ for code, *_ in operations(request)):
                self.expired = True


def main(minor):
    probe = LeaseProbe(("127.0.0.1", 12049))
    try:
        with fsspec.filesystem(
            "nfs4",
            host=probe.endpoint,
            minor_version=minor,
            auth="auth_sys",
            skip_instance_cache=True,
            cache_type="none",
        ) as fs:
            root = "/nested/lease-" + uuid.uuid4().hex
            fs.mkdir(root)
            try:
                path = root + "/data"
                fs.pipe({path: b"original", root + "/new": b"swapped!"})
                with fs.open(path, "rb") as reader:
                    assert reader.read(1) == b"o"
                    fs.mv(path, root + "/saved")
                    fs.mv(root + "/new", path)
                    time.sleep(3)
                    probe.expired = False
                    try:
                        tail = reader.read(7)
                    except OSError as error:
                        assert error.errno == errno.ESTALE and reader.tell() == 1
                    else:
                        assert tail == b"riginal"
                    assert probe.expired, "no expired READ on wire"
                assert fs.cat_file(path) == b"swapped!"
            finally:
                fs.rm(root, recursive=True)
    finally:
        probe.close()
    print(f"NFSv4.{minor} lease expiry and replacement verified")


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("qualification requires assertions")
    main(int(sys.argv[1]))
