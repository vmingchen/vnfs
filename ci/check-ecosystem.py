#!/usr/bin/env python3
"""Validate the VFSI external-component registry without network access."""

from __future__ import annotations

import pathlib
import re
import tomllib


ROOT = pathlib.Path(__file__).resolve().parents[1]
REGISTRY = ROOT / "ecosystem" / "ports.toml"
SHA = re.compile(r"[0-9a-f]{40}")
VERSION = re.compile(r"(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}")
CANONICAL = "https://github.com/vmingchen/vnfs"
ALLOWED_KINDS = {"application-port", "test-infrastructure"}
ALLOWED_MATURITY = {"experimental", "validated", "maintained"}
REPOSITORY_PREFIXES = {
    "application-port": "https://github.com/vfsi/vfsi-port-",
    "test-infrastructure": "https://github.com/vfsi/vfsi-infra-",
}


def matches_integer(value: object, expected: int) -> bool:
    # TOML booleans and floats compare equal to some integers in Python.
    return type(value) is int and value == expected


def main() -> None:
    data = tomllib.loads(REGISTRY.read_text())
    if not matches_integer(data.get("schema_version"), 1):
        raise SystemExit("ecosystem registry must use schema_version = 1")

    components = data.get("component", [])
    if not components:
        raise SystemExit("ecosystem registry must contain components")

    seen: set[str] = set()
    for component in components:
        identifier = component.get("id")
        if not isinstance(identifier, str) or not identifier:
            raise SystemExit("every component needs a non-empty id")
        if identifier in seen:
            raise SystemExit(f"duplicate component id: {identifier}")
        seen.add(identifier)

        kind = component.get("kind")
        if kind not in ALLOWED_KINDS:
            raise SystemExit(f"{identifier}: invalid kind")
        if component.get("maturity") not in ALLOWED_MATURITY:
            raise SystemExit(f"{identifier}: invalid maturity")

        for field in ("revision", "upstream_base"):
            value = component.get(field, "")
            if not isinstance(value, str) or SHA.fullmatch(value) is None:
                raise SystemExit(f"{identifier}: {field} must be a full Git SHA")

        for field in ("repository", "upstream"):
            value = component.get(field, "")
            if not isinstance(value, str) or not value.startswith("https://github.com/"):
                raise SystemExit(f"{identifier}: {field} must be a GitHub HTTPS URL")

        repository = component["repository"]
        if not repository.startswith(REPOSITORY_PREFIXES[kind]):
            raise SystemExit(
                f"{identifier}: {kind} repository must use the "
                f"{REPOSITORY_PREFIXES[kind]} prefix"
            )

        test_path = ROOT / component.get("compatibility_test", "")
        if not test_path.is_file():
            raise SystemExit(f"{identifier}: missing compatibility test {test_path}")

        abi = component.get("vfsi_c_abi")
        if type(abi) is not int or abi < 0:
            raise SystemExit(f"{identifier}: vfsi_c_abi must be a non-negative integer")

    ports = {c['id']: c['revision'] for c in components if c['kind'] == 'application-port'}
    if set(ports) != {'coreutils', 'findutils', 'git', 'rsync'}:
        raise SystemExit('register all four current application ports')
    baseline = tomllib.loads((ROOT / 'ecosystem/versions.toml').read_text())
    if not matches_integer(baseline.get('schema_version'), 1) or baseline['platform']['canonical'] != CANONICAL:
        raise SystemExit('invalid baseline schema or canonical repository')
    if baseline['platform']['mirror'] != 'https://github.com/vfsi/vfsi':
        raise SystemExit('invalid platform mirror')
    if baseline['ports'] != ports:
        raise SystemExit('version manifest port revisions differ from the registry')
    versions = {'rust': {}, 'python': {}}
    for path in ROOT.glob('crates/*/Cargo.toml'):
        package = tomllib.loads(path.read_text())['package']
        if package.get('publish') is not False:
            versions['rust'][package['name']] = package['version']
    for path in ROOT.glob('adapters/*/pyproject.toml'):
        package = tomllib.loads(path.read_text()).get('project', {})
        if 'version' in package:
            versions['python'][package['name']] = package['version']
    sdk = tomllib.loads((ROOT / 'bindings/c/Cargo.toml').read_text())['package']

    def numeric_version(name, value):
        if not isinstance(value, str) or not VERSION.fullmatch(value):
            raise SystemExit(f'{name}: expected a numeric major.minor.patch version')
        return tuple(map(int, value.split('.')))

    def check_version(name, published, source):
        if numeric_version(name, published) > numeric_version(name, source):
            raise SystemExit(f'{name}: baseline version exceeds source')

    check_version(sdk['name'], baseline['c']['version'], sdk['version'])
    # New packages can be built together before their first publication.
    # Keep them out of the published provenance table.
    unreleased = baseline.get('unreleased', {})
    if not isinstance(unreleased, dict) or set(unreleased) - versions.keys():
        raise SystemExit('invalid unreleased package groups')
    for language, expected in versions.items():
        pending = unreleased.get(language, [])
        if (not isinstance(pending, list) or not all(isinstance(name, str) for name in pending)
                or len(set(pending)) != len(pending) or set(pending) & baseline[language].keys()
                or set(pending) - expected.keys()):
            raise SystemExit(f'invalid unreleased {language.title()} packages')
        for name in pending:
            numeric_version(name, expected.pop(name))
        if set(baseline[language]) != set(expected):
            raise SystemExit(f'baseline {language} packages differ from manifests')
        for name, version in expected.items():
            check_version(name, baseline[language][name]['version'], version)
    revisions = [baseline['platform']['code_revision'], baseline['c']['revision'],
                 baseline['c']['scoped_identity_revision'],
                 *(p['revision'] for group in versions for p in baseline[group].values())]
    if any(SHA.fullmatch(rev) is None for rev in revisions):
        raise SystemExit('baseline revisions must be full Git SHAs')
    if baseline['c']['package'] != sdk['name'] or sdk['name'] != 'vfsi-c' or not matches_integer(baseline['c']['abi'], 3):
        raise SystemExit('invalid C package/ABI baseline')
    print(f"validated {len(components)} ecosystem components and package baseline")


if __name__ == "__main__":
    main()
