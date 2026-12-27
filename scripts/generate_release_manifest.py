#!/usr/bin/env python3
"""Generate a Lafiya release manifest (docs/release-manifest/schema.json) from repo state.

Reads the workspace version, per-contract storage schema version, built wasm
artifacts (if present), generated TypeScript bindings, contract event
definitions, and config/networks.toml, and emits one JSON document that binds
them together for a release. See docs/adr/0010-release-manifest-and-compatibility.md.

Usage:
    scripts/generate_release_manifest.py [--previous PATH] [--sbom-dir DIR] [--vex PATH]
                                         [--builder-image IMAGE] [--source-date-epoch EPOCH]
                                         [--remap-path-prefix FROM=TO] [--toolchain VERSION]
                                         [--stellar-cli VERSION]
                                         [--pretty] [-o PATH]

--sbom-dir lists the CycloneDX SBOMs written by scripts/generate_sboms.py (and
the syft scans in the release workflow) under `sboms`; --vex records the VEX
document and its statements under `vex`. Both are release assets, so paths
in the manifest are file names relative to the manifest.

The reproducibility inputs (--builder-image, --source-date-epoch,
--remap-path-prefix, --toolchain, --stellar-cli) are recorded on each
contract's `wasm` entry so third parties can rebuild the deployed bytecode and
compare hashes (issue #874). They default to the corresponding environment
variables (LAFIYA_BUILDER_IMAGE, SOURCE_DATE_EPOCH, LAFIYA_REMAP_PATH_PREFIX,
LAFIYA_RUST_TOOLCHAIN, LAFIYA_STELLAR_CLI_VERSION) and are omitted when unset.
"""

import os

Building the wasm artifacts first (`make wasm`) lets the manifest include real
sha256 hashes; without a build, wasm.sha256 is null and the manifest still
generates (useful for CI dry-runs and for validating the tooling itself).
"""

import argparse
import hashlib
import json
import re
import subprocess
import tomllib
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

from check_wasm_meta import meta_digest, read_meta
from check_storage_layout import layout_digest, parse_udts

Json = dict[str, Any]

ROOT = Path(__file__).resolve().parents[1]

# name -> (crate directory, wasm file stem)
CONTRACTS = {
    "attester-registry": ("contracts/attester-registry", "attester_registry"),
    "attestation-registry": ("contracts/attestation-registry", "attestation_registry"),
    "incentive-pool": ("contracts/incentive-pool", "incentive_pool"),
    "multisig-account": ("contracts/multisig-account", "multisig_account"),
}

WASM_DIR = ROOT / "target" / "wasm32v1-none" / "release"


def run_git(*args: str) -> str:
    return subprocess.run(
        ["git", *args], cwd=ROOT, capture_output=True, text=True, check=True
    ).stdout.strip()


def workspace_version() -> str:
    with open(ROOT / "Cargo.toml", "rb") as f:
        data = tomllib.load(f)
    return str(data["workspace"]["package"]["version"])


def storage_schema_version(crate_dir: str) -> int | None:
    lib_rs = ROOT / crate_dir / "src" / "lib.rs"
    text = lib_rs.read_text(encoding="utf-8")
    m = re.search(r"const\s+SCHEMA_VERSION\s*:\s*u32\s*=\s*(\d+)", text)
    return int(m.group(1)) if m else None


def storage_layout_info(crate_dir: str) -> Json:
    """Digest of the contract's storage-reachable UDT definitions (see
    scripts/check_storage_layout.py). The compatibility checker compares this
    against the latest released manifest entry to detect breaking layout
    changes; the digest is null when the crate has no parseable UDTs."""
    lib_rs = ROOT / crate_dir / "src" / "lib.rs"
    if not lib_rs.is_file():
        return {"udt_count": 0, "digest": None}
    udts = parse_udts(lib_rs.read_text(encoding="utf-8"))
    return {"udt_count": len(udts), "digest": layout_digest(udts) if udts else None}


def reproducibility_info(repro: Json | None) -> Json:
    """Reproducibility inputs recorded on each contract's `wasm` entry.

    Only keys with a known value are emitted, so the manifest stays valid when
    the build inputs are unknown (e.g. a local dry-run without the pinned
    builder image)."""
    if not repro:
        return {}
    return {k: v for k, v in repro.items() if v is not None}


def wasm_info(stem: str, repro: Json | None = None) -> Json:
    wasm_path = WASM_DIR / f"{stem}.wasm"
    if not wasm_path.is_file():
        return {
            "target": "wasm32v1-none",
            "optimize": False,
            "sha256": None,
            "size_bytes": None,
            "meta_digest": None,
            **reproducibility_info(repro),
        }
    data = wasm_path.read_bytes()
    return {
        "meta_digest": meta_digest(read_meta(data)) if data[:4] == b"\0asm" else None,
        "target": "wasm32v1-none",
        "optimize": False,
        "sha256": hashlib.sha256(data).hexdigest(),
        "size_bytes": len(data),
        **reproducibility_info(repro),
    }


def build_contracts(repro: Json | None = None) -> list[Json]:
    contracts: list[Json] = []
    for name, (crate_dir, stem) in CONTRACTS.items():
        contracts.append(
            {
                "name": name,
                "crate_path": crate_dir,
                "package_version": workspace_version(),
                "storage_schema_version": storage_schema_version(crate_dir),
                "storage_layout": storage_layout_info(crate_dir),
                "wasm": wasm_info(stem, repro),
            }
        )
    return contracts


def build_bindings(contracts_by_name: dict[str, Json]) -> list[Json]:
    bindings: list[Json] = []
    bindings_dir = ROOT / "bindings"
    if not bindings_dir.is_dir():
        return bindings
    for pkg_dir in sorted(bindings_dir.iterdir()):
        package_json = pkg_dir / "package.json"
        if not package_json.is_file():
            continue
        pkg = json.loads(package_json.read_text(encoding="utf-8"))
        contract_name = pkg_dir.name
        contract = contracts_by_name.get(contract_name)
        bindings.append(
            {
                "contract": contract_name,
                "language": "typescript",
                "package_name": pkg.get("name", contract_name),
                "package_version": pkg.get("version", "0.0.0"),
                "path": str(pkg_dir.relative_to(ROOT)),
                "generated_from_wasm_sha256": contract["wasm"]["sha256"] if contract else None,
            }
        )
    return bindings


EVENT_RE = re.compile(
    r"#\[contractevent\]\s*(?:#\[[^\]]*\]\s*)*pub struct (\w+)\s*\{(.*?)\n\}",
    re.DOTALL,
)
FIELD_RE = re.compile(r"(#\[topic\]\s*)?pub\s+(\w+)\s*:")


def parse_events(crate_dir: str, contract_name: str) -> list[Json]:
    lib_rs = ROOT / crate_dir / "src" / "lib.rs"
    text = lib_rs.read_text(encoding="utf-8")
    events: list[Json] = []
    for name, body in EVENT_RE.findall(text):
        topic_fields: list[str] = []
        data_fields: list[str] = []
        for is_topic, field in FIELD_RE.findall(body):
            (topic_fields if is_topic else data_fields).append(field)
        events.append(
            {
                "contract": contract_name,
                "name": name,
                "topic_fields": topic_fields,
                "data_fields": data_fields,
            }
        )
    return events


def classify_events(
    events: list[Json], previous_events_by_key: dict[tuple[str, str], Json]
) -> list[Json]:
    for ev in events:
        key = (ev["contract"], ev["name"])
        prev = previous_events_by_key.get(key)
        if previous_events_by_key == {}:
            ev["compatibility"] = "unclassified"
        elif prev is None:
            ev["compatibility"] = "new"
        elif prev["topic_fields"] == ev["topic_fields"] and set(prev["data_fields"]) <= set(
            ev["data_fields"]
        ):
            # Topics are positional and part of the event's identity/ABI: any
            # change there is breaking. Data fields may grow (new optional
            # data) without breaking an existing decoder that reads by name.
            ev["compatibility"] = "compatible"
        else:
            ev["compatibility"] = "breaking"
    return events


def build_events(previous_manifest: Json | None) -> list[Json]:
    previous_events_by_key: dict[tuple[str, str], Json] = {}
    if previous_manifest is not None:
        previous_events_by_key = {
            (e["contract"], e["name"]): e for e in previous_manifest.get("events", [])
        }
    events: list[Json] = []
    for name, (crate_dir, _stem) in CONTRACTS.items():
        events.extend(parse_events(crate_dir, name))
    classify_events(events, previous_events_by_key)
    if previous_manifest is not None:
        current_keys = {(e["contract"], e["name"]) for e in events}
        for key, prev in previous_events_by_key.items():
            if key not in current_keys:
                events.append({**prev, "compatibility": "removed"})
    return events


def latest_ledger_records(network_name: str) -> dict[str, Json]:
    """The most recent deployments/<network>.jsonl record per contract_id, or
    {} if the ledger doesn't exist yet (e.g. local/standalone, or a network
    that predates the ledger -- see deployments/README.md and issue #409)."""
    ledger_path = ROOT / "deployments" / f"{network_name}.jsonl"
    if not ledger_path.is_file():
        return {}
    latest: dict[str, Json] = {}
    for line in ledger_path.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if not line:
            continue
        record = json.loads(line)
        latest[record["contract_id"]] = record
    return latest


def build_deployments(contracts_by_name: dict[str, Json]) -> list[Json]:
    networks_toml = ROOT / "config" / "networks.toml"
    with open(networks_toml, "rb") as f:
        networks = tomllib.load(f)
    deployments: list[Json] = []
    for network_name, network in networks.items():
        ledger = latest_ledger_records(network_name)
        for contract_name, contract_id in network.get("contracts", {}).items():
            # networks.toml uses snake_case keys; manifest contract names are
            # kebab-case to match crates/ and bindings/ directory names.
            name = contract_name.replace("_", "-")
            contract = contracts_by_name.get(name)
            record = ledger.get(contract_id) if contract_id else None
            if record is not None:
                deployments.append(
                    {
                        "network": network_name,
                        "contract": name,
                        "contract_id": contract_id,
                        "wasm_sha256": record.get("wasm_sha256"),
                        "storage_schema_version": contract["storage_schema_version"] if contract else None,
                        "deployed_at": record.get("timestamp"),
                        "upgrade_tx": record.get("tx_hash"),
                        "previous_wasm_sha256": record.get("previous_wasm_sha256"),
                        "status": "deployed",
                        "source": f"deployments/{network_name}.jsonl (latest {record.get('event')} record)",
                    }
                )
            else:
                deployments.append(
                    {
                        "network": network_name,
                        "contract": name,
                        "contract_id": contract_id or None,
                        # No ledger record for this contract_id yet -- either
                        # it's not deployed, or it was deployed before
                        # deployments/<network>.jsonl existed. See issue #409.
                        "wasm_sha256": None,
                        "storage_schema_version": contract["storage_schema_version"] if contract else None,
                        "deployed_at": None,
                        "upgrade_tx": None,
                        "previous_wasm_sha256": None,
                        "status": "deployed" if contract_id else "not_deployed",
                        "source": "config/networks.toml (current pointer only; no deployments/*.jsonl record found)",
                    }
                )
    return deployments


def build_compatibility() -> Json:
    return {
        "policy_ref": "docs/adr/0010-release-manifest-and-compatibility.md#compatibility-policy",
        "consumers": [
            {
                "repo": "lafiya-web",
                "requirements_ref": "docs/release-manifest/examples/lafiya-web.requirements.json",
            }
        ],
    }


def sha256_file(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def build_sboms(sbom_dir: Path) -> list[Json]:
    sboms: list[Json] = []
    for path in sorted(sbom_dir.glob(f"*{SBOM_SUFFIX}")):
        prefix, _, artifact = path.name.removesuffix(SBOM_SUFFIX).partition("-")
        if prefix not in SBOM_KINDS:
            raise ValueError(f"{path.name}: unknown SBOM kind prefix {prefix!r}")
        doc = json.loads(path.read_text(encoding="utf-8"))
        sboms.append(
            {
                "artifact": artifact,
                "kind": SBOM_KINDS[prefix],
                "path": path.name,
                "format": doc["bomFormat"],
                "spec_version": doc["specVersion"],
                "sha256": sha256_file(path),
            }
        )
    return sboms


def build_vex(vex_path: Path) -> Json:
    doc = json.loads(vex_path.read_text(encoding="utf-8"))
    return {
        "path": vex_path.name,
        "format": doc["bomFormat"],
        "spec_version": doc["specVersion"],
        "sha256": sha256_file(vex_path),
        "statements": [
            {
                "id": v["id"],
                "state": v["analysis"]["state"],
                "justification": v["analysis"].get("justification"),
                "affects": sorted(a["ref"] for a in v.get("affects", [])),
            }
            for v in doc.get("vulnerabilities", [])
        ],
    }


def build_soak(soak_path: Path | None) -> Json | None:
    """Summarize an RC soak report (docs/releasing.md#release-candidate-soak)."""
    if soak_path is None:
        return None
    report = json.loads(soak_path.read_text(encoding="utf-8"))
    return {
        "path": soak_path.name,
        "sha256": sha256_file(soak_path),
        "status": report.get("status", "in_progress"),
        "git_commit": report["git_commit"],
        "started_at": report["started_at"],
        "finished_at": report["finished_at"],
        "duration_days": report.get("duration_days", 0),
        "network": report.get("network", "testnet"),
        "report_url": report.get("report_url"),
    }


def generate(
    previous_manifest: Json | None,
    sbom_dir: Path | None = None,
    vex_path: Path | None = None,
    soak_path: Path | None = None,
    repro: Json | None = None,
) -> Json:
    contracts = build_contracts(repro)
    contracts_by_name = {c["name"]: c for c in contracts}
    catalog = {
        path.stem: {
            "path": str(path.relative_to(ROOT)),
            "sha256": hashlib.sha256(path.read_bytes()).hexdigest(),
        }
        for path in sorted((ROOT / "catalog").glob("*.json"))
    }
    try:
        git_tag: str | None = run_git("describe", "--tags", "--exact-match", "HEAD")
    except subprocess.CalledProcessError:
        git_tag = None
    manifest: Json = {
        "manifest_version": 1,
        "release": {
            "workspace_version": workspace_version(),
            "git_commit": run_git("rev-parse", "HEAD"),
            "git_tag": git_tag,
            "generated_at": datetime.now(UTC).strftime("%Y-%m-%dT%H:%M:%SZ"),
        },
        "contracts": contracts,
        "bindings": build_bindings(contracts_by_name),
        "events": build_events(previous_manifest),
        "deployments": build_deployments(contracts_by_name),
        "compatibility": build_compatibility(),
        "catalog": catalog,
    }
    if sbom_dir is not None:
        manifest["sboms"] = build_sboms(sbom_dir)
    if vex_path is not None:
        manifest["vex"] = build_vex(vex_path)
    return manifest


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--previous", type=Path, help="prior release manifest, used to classify event compatibility"
    )
    parser.add_argument("--sbom-dir", type=Path, help="directory holding *.sbom.cdx.json files")
    parser.add_argument("--vex", type=Path, help="CycloneDX VEX document for this release")
    parser.add_argument(
        "--builder-image",
        default=os.environ.get("LAFIYA_BUILDER_IMAGE"),
        help="digest-pinned builder container image used for the wasm build",
    )
    parser.add_argument(
        "--source-date-epoch",
        default=os.environ.get("SOURCE_DATE_EPOCH"),
        help="SOURCE_DATE_EPOCH used for the reproducible wasm build",
    )
    parser.add_argument(
        "--remap-path-prefix",
        action="append",
        default=None,
        help="--remap-path-prefix mapping (FROM=TO); repeatable",
    )
    parser.add_argument(
        "--toolchain",
        default=os.environ.get("LAFIYA_RUST_TOOLCHAIN"),
        help="Rust toolchain version used for the wasm build",
    )
    parser.add_argument(
        "--stellar-cli",
        default=os.environ.get("LAFIYA_STELLAR_CLI_VERSION"),
        help="stellar CLI version used for the wasm build",
    )
    parser.add_argument("-o", "--output", type=Path, help="write to this path instead of stdout")
    parser.add_argument("--pretty", action="store_true", help="indent the JSON output")
    args = parser.parse_args()

    previous_manifest = None
    if args.previous:
        previous_manifest = json.loads(args.previous.read_text(encoding="utf-8"))

    remap = args.remap_path_prefix
    if remap is None:
        env_remap = os.environ.get("LAFIYA_REMAP_PATH_PREFIX")
        remap = [env_remap] if env_remap else None
    repro: Json = {
        "builder_image": args.builder_image,
        "source_date_epoch": args.source_date_epoch,
        "remap_path_prefix": remap,
        "toolchain": args.toolchain,
        "stellar_cli_version": args.stellar_cli,
    }

    manifest = generate(previous_manifest, args.sbom_dir, args.vex, repro=repro)
    text = json.dumps(manifest, indent=2 if args.pretty else None, sort_keys=False)
    if args.output:
        args.output.write_text(text + "\n", encoding="utf-8")
    else:
        print(text)


if __name__ == "__main__":
    main()
