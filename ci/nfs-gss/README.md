# Kerberos checks for installed nfs4fs wheels

Run from the checkout as a non-root user on a disposable Linux runner with
passwordless sudo, network, mount and PID namespaces, rpcbind, MIT Kerberos
KDC and admin tools, and Ganesha with GSS and VFS support. Use a fresh
environment containing the wheel pair and fsspec.

```bash
ci/run-nfs-gss-integration.sh --wheel-lifecycle "$VIRTUAL_ENV/bin/python"
```

This mode builds and installs nothing. It runs the interpreter in isolated
mode outside the checkout and checks the installed package locations.
It uses private loopback, rpcbind, Ganesha state and a disposable realm.
The export is a fresh directory under `/var/tmp` on a filesystem that must
support VFS file handles, such as ext4. Realm and client files live under
`/tmp`. Keep raw logs private. The client test has a 90-second timeout.

## What a pass establishes

The fixture derives a read-only export from [ganesha.conf](ganesha.conf)
with NFSv4.1 and 4.2 enabled, zero attribute expiration time and all clients
mapped to the runner UID and GID. It tests explicit `nfs@localhost.` with
`krb5` and `krb5i`, one connection per instance, no instance or listing cache,
`cache_type="none"`, automatic reconnect and a one-second RPC timeout.

- The export denies AUTH_SYS. The adapter rejects unsupported `krb5p`.
  An unlisted service principal fails GSS negotiation.
- A valid client reads the fixture. Create, overwrite and remove fail with
  `EROFS`. Local inspection verifies both paths. Removing search permission
  on the parent makes `cat_file`, `info` and `exists` raise `PermissionError`.
  The same instance reads again once permission is restored.
- A renewable 30-second ticket expires. After `klist -s` reports expiry and
  both GSS peers exceed the fixture's one-second clock skew, fresh sessions
  raise a GSS negotiation error and existing clients raise `PermissionError`
  on `exists`. The fixture disconnects their TCP streams and runs `kinit -R`.
  Each original filesystem then reads the expected bytes on a new connection
  and closes while the renewed ticket is valid.
- A loopback proxy checks the RPCSEC_GSS service and minor on every observed
  COMPOUND for these Kerberos clients, including recovery. A downgrade fails
  the run. The test does not inspect key material or modify signed messages.

## Limits

This profile exercises one squashed identity. Distinct principal mapping,
revocation of access through already open handles, confidential transport
and production realm policies need separate evidence. A TGT expiry check
alone cannot establish that a previously negotiated context has expired.
With the server's default clock skew an established session still answered
two seconds after the ticket expired during qualification.

Stop new work on an authentication error and renew before retrying.
A follow-up read while credentials remained expired spent over 90 seconds
retrying in an exploratory run. A one-second RPC timeout does not bound
recovery. A shorter 15-second renewed ticket also produced a shutdown
authentication error after successful reconnects during testing. Retain
close errors and qualify the renewal margin for the actual workload.
