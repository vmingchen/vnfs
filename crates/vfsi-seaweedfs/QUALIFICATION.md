# SeaweedFS qualification

A passing loopback run establishes compatibility for the tested fixture.
Production approval belongs to the deployment owner. Keep read, cache,
secure transport, write and individual tree mode decisions separate.

## G — Freeze the candidate

From the vNFS checkout run the following commands. The checked-in matrix
describes local trials. Copy it to the evidence directory and expand it
for the actual hosts, runtimes, server releases, stores and policies.
Declare unsupported formats explicitly and require a negative test for each.
Retain the digest separately before testing. Use the same digest when
evaluating the results. Never remove a failed row to make a run pass.

```sh
cd crates/vfsi-seaweedfs/qualification
python3 -B support.py matrix.json
python3 -B -m unittest discover
```

Record both repository revisions, wheel and binary digests and lockfiles.
The pinned workflow builds each server with SQLite once on amd64 and arm64.
All fixtures use that binary. Dispatch with stress enabled for extended
coverage. A push alone only runs the basic checks. Save raw evidence
privately, including stderr, sanitized failure logs and missing results.
Requalify affected rows after changing the candidate. The release process
requires separate authorization for pushes and publication.
