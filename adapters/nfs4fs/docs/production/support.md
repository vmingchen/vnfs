# Python support and migration policy

This policy covers nfs4fs and its vfsi-fsspec dependency. Python package
versions, deprecations and support decisions are independent of Rust crate
version numbers. A successful install alone does not qualify a deployment.

## Maintenance

- **Maintained branch.** Fixes land on `main` and ship in the next suitable
  release. There are no separate maintenance branches or promised backports.
  Separate maintenance for an older release ends when its successor ships.
  Record that date in the release notes. This is a rolling policy with no
  fixed support term for the current release.
- **Cadence.** Review open release risks weekly. Release when a tested fix or
  feature is ready. Security fixes can take priority. There is no calendar
  guarantee or on-call service.
- **Security.** Follow [SECURITY.md](../../../../SECURITY.md). Report privately
  through a GitHub security advisory. Expect acknowledgement within seven
  days. Coordinate remediation and disclosure privately. Do not put secrets,
  production paths, tickets or raw crash logs in public issues.
- **Compatibility.** Before 1.0 even a patch can require migration. Where
  feasible, announce incompatible changes one Python release in advance,
  emit a DeprecationWarning and provide a working replacement. Security and
  data-integrity fixes can remove unsafe behavior immediately. Explain the
  exception and test the migration in that release.
- **Runtime changes.** Record interpreter, platform, dependency and wheel
  changes in the release notes. Keep an interpreter in the advertised
  matrix until an explicit metadata and policy update. Test both dependency
  bounds and evaluate upstream end-of-support before a release. Never infer
  vendor security support from a passing compatibility test.

## Package pairs and upgrade path

The original comparison baseline is nfs4fs 0.3.24 with vfsi-fsspec 0.1.23.
It predates the guarded OPEN fix and diagnostics. See the
[baseline comparison](qualification.md) before using writes. The nfs4fs build in
this checkout requires vfsi-fsspec 0.1.24 or later in the 0.1 series.
Its native version number still matches the older PyPI release. Use the
artifact hash to distinguish them. No pair currently has production approval.

1. Save the working environment lock, artifact hashes and mounted fallback.
   Check the [qualification index](releases.md) for the exact profile.
2. Install the approved pair together into a new environment. Pin fsspec
   and transitive dependencies with hashes. Run `python -m pip check`, both
   entry-point probes and the [read-only doctor](operations.md) where supported.
3. Compare the pinned manifest, a sample read, and expected denials with
   the mount. Start new worker processes. Do not migrate live handles.
4. If verification fails, stop expansion and switch readers to the verified
   mount or a previously qualified environment. Fence writers and reconcile
   every unresolved mutation before resuming.

## Release notes and 1.0

Each release must identify the exact pair, supported platforms, support
end rule and predecessor end date, fixes, incompatible behavior, replacement
examples, dependency changes, outstanding risks, rollback procedure and
qualification evidence. Explicitly note when no migration is needed.

**1.0 deferred.** Require stable public APIs and error semantics, documented
deprecation experience, named maintainers with backup coverage, qualified
distribution and upgrade paths, and signed production results. Reassess with
the evidence for each Python release. A milestone date cannot authorize 1.0.
