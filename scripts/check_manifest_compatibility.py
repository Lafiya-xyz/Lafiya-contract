#!/usr/bin/env python3
"""Check a release manifest against a consumer's declared compatibility requirements.

This is the "consumer compatibility check" a downstream repo (e.g. lafiya-web)
runs in its own CI against a Lafiya-contract release manifest before bumping
its pinned contract/binding version, per
docs/adr/0010-release-manifest-and-compatibility.md.

A requirements file (see docs/release-manifest/examples/lafiya-web.requirements.json)
declares, per contract, the minimum storage schema version and binding
package-version range the consumer's code was written against. This script
fails (non-zero exit) if the manifest doesn't satisfy them, printing exactly
which requirement was violated.

Usage:
    scripts/check_manifest_compatibility.py MANIFEST.json REQUIREMENTS.json
"""

import argparse
import json
import re
import sys
from pathlib import Path
from typing import Any

Version = tuple[int, int, int]


def parse_caret_range(range_str: str) -> tuple[Version, Version]:
    """'^X.Y.Z' SemVer caret range, per npm semver rules: the leftmost
    non-zero component is pinned, so ^1.2.3 allows <2.0.0 but ^0.2.3 allows
    only <0.3.0 and ^0.0.3 allows only <0.0.4 (0.x releases are not assumed
    backward compatible with each other)."""
    m = re.match(r"^\^(\d+)\.(\d+)\.(\d+)$", range_str)
    if not m:
        raise ValueError(f"unsupported version range syntax: {range_str!r} (only ^X.Y.Z supported)")
    major, minor, patch = (int(g) for g in m.groups())
    lo = (major, minor, patch)
    hi: Version
    if major > 0:
        hi = (major + 1, 0, 0)
    elif minor > 0:
        hi = (major, minor + 1, 0)
    else:
        hi = (major, minor, patch + 1)
    return lo, hi


def parse_version(version_str: str) -> Version:
    m = re.match(r"^(\d+)\.(\d+)\.(\d+)", version_str)
    if not m:
        raise ValueError(f"unsupported version syntax: {version_str!r}")
    major, minor, patch = (int(g) for g in m.groups())
    return major, minor, patch


def version_in_range(version_str: str, range_str: str) -> bool:
    lo, hi = parse_caret_range(range_str)
    v = parse_version(version_str)
    return lo <= v < hi


# Contracts that must appear in the manifest's compatibility matrix. The
# incentive-pool is held to the same coverage as the registries so its
# interface and binding versions are validated on every release.
REQUIRED_MATRIX_CONTRACTS = ("incentive-pool",)


def _interface_major(contract: dict[str, Any]) -> int | None:
    """Extract the interface major version from a manifest contract entry.

    Accepts either an explicit ``interface_major_version`` field or an
    ``interface_version`` string of the form ``X.Y.Z`` (or ``X.Y``).
    Returns None when the manifest does not declare one.
    """
    explicit = contract.get("interface_major_version")
    if explicit is not None:
        return int(explicit)
    version_str = contract.get("interface_version")
    if version_str is None:
        return None
    m = re.match(r"^(\d+)", str(version_str))
    if not m:
        raise ValueError(f"unsupported interface_version syntax: {version_str!r}")
    return int(m.group(1))


def _required_major(dep: dict[str, Any]) -> int | None:
    """Extract the interface major version a dependent requires of a dependency.

    Accepts ``interface_major_version``, ``required_interface_major_version``,
    or a ``required_interface_version`` string (``X.Y.Z`` / ``X.Y``).
    Returns None when the dependent does not pin a major version.
    """
    for key in ("interface_major_version", "required_interface_major_version"):
        value = dep.get(key)
        if value is not None:
            return int(value)
    version_str = dep.get("required_interface_version")
    if version_str is None:
        return None
    m = re.match(r"^(\d+)", str(version_str))
    if not m:
        raise ValueError(f"unsupported required_interface_version syntax: {version_str!r}")
    return int(m.group(1))


def check_dependency_graph(manifest: dict[str, Any]) -> list[str]:
    """Validate the manifest's declared dependency graph.

    For every contract that declares ``dependencies``, each dependency edge
    must name a contract present in the manifest, and the dependency's
    interface major version must match the major version the dependent
    requires. Any mismatch is reported as an incompatible edge.
    """
    errors: list[str] = []
    contracts_by_name = {c["name"]: c for c in manifest.get("contracts", [])}

    for contract in manifest.get("contracts", []):
        dependent_name = contract["name"]
        dependencies = contract.get("dependencies") or []
        for dep in dependencies:
            if isinstance(dep, str):
                dep_name, dep_req = dep, {}
            else:
                dep_name = dep.get("name") or dep.get("contract")
                dep_req = dep
            if not dep_name:
                errors.append(
                    f"{dependent_name}: dependency entry missing a contract name"
                )
                continue

            target = contracts_by_name.get(dep_name)
            if target is None:
                errors.append(
                    f"{dependent_name} -> {dep_name}: dependency not present in manifest"
                )
                continue

            required_major = _required_major(dep_req)
            if required_major is None:
                continue

            actual_major = _interface_major(target)
            if actual_major is None:
                errors.append(
                    f"{dependent_name} -> {dep_name}: dependent requires interface major "
                    f"{required_major}, but manifest declares no interface version for "
                    f"{dep_name}"
                )
            elif actual_major != required_major:
                errors.append(
                    f"{dependent_name} -> {dep_name}: incompatible dependency edge — "
                    f"dependent requires interface major {required_major}, "
                    f"manifest has {actual_major}"
                )

    return errors


def check(manifest: dict[str, Any], requirements: dict[str, Any]) -> list[str]:
    errors: list[str] = []
    contracts_by_name = {c["name"]: c for c in manifest.get("contracts", [])}
    bindings_by_contract = {b["contract"]: b for b in manifest.get("bindings", [])}

    matrix = manifest.get("compatibility_matrix", {})
    matrix_contracts = matrix.get("contracts", {}) if isinstance(matrix, dict) else {}
    for contract_name in REQUIRED_MATRIX_CONTRACTS:
        if contract_name not in matrix_contracts:
            errors.append(f"{contract_name}: missing from manifest compatibility matrix")

    errors.extend(check_dependency_graph(manifest))

    for contract_name, req in requirements.get("contracts", {}).items():
        contract = contracts_by_name.get(contract_name)
        if contract is None:
            errors.append(f"{contract_name}: manifest has no such contract")
            continue

        min_schema = req.get("min_storage_schema_version")
        if min_schema is not None:
            actual = contract["storage_schema_version"]
            if actual is None or actual < min_schema:
                errors.append(
                    f"{contract_name}: requires storage_schema_version >= {min_schema}, "
                    f"manifest has {actual}"
                )

        binding_range = req.get("binding_version_range")
        if binding_range is not None:
            binding = bindings_by_contract.get(contract_name)
            if binding is None:
                errors.append(f"{contract_name}: requires bindings, manifest has none")
            elif not version_in_range(binding["package_version"], binding_range):
                errors.append(
                    f"{contract_name}: requires bindings version {binding_range}, "
                    f"manifest has {binding['package_version']}"
                )

    for event_req in requirements.get("events", []):
        contract_name, event_name = event_req["contract"], event_req["name"]
        matches = [
            e
            for e in manifest.get("events", [])
            if e["contract"] == contract_name and e["name"] == event_name
        ]
        if not matches:
            errors.append(f"{contract_name}.{event_name}: required event missing from manifest")
        elif matches[0]["compatibility"] == "breaking":
            errors.append(
                f"{contract_name}.{event_name}: manifest reports a breaking change "
                "since the consumer's last checked release"
            )
        elif matches[0]["compatibility"] == "removed":
            errors.append(f"{contract_name}.{event_name}: required event was removed")

    return errors


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path, help="path to the release manifest JSON to check")
    parser.add_argument("requirements", type=Path, help="path to the consumer's requirements JSON")
    args = parser.parse_args()

    manifest = json.loads(args.manifest.read_text(encoding="utf-8"))
    requirements = json.loads(args.requirements.read_text(encoding="utf-8"))

    errors = check(manifest, requirements)
    if errors:
        repo = requirements.get("repo", "<consumer>")
        print(f"INCOMPATIBLE: {repo} vs {args.manifest}", file=sys.stderr)
        for err in errors:
            print(f"  - {err}", file=sys.stderr)
        return 1

    print(f"COMPATIBLE: {requirements.get('repo', '<consumer>')} vs {args.manifest}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
