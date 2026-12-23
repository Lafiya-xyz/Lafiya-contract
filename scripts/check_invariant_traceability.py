#!/usr/bin/env python3
"""Check that every invariant in audit/invariants.md is covered by a test.

Parses every invariant ID from ``audit/invariants.md``, scans the Rust test
sources for references to each ID, and exits non-zero listing any invariant ID
that has no referencing test (and any invariant still marked **gap**).

Modeled on ``scripts/check_threat_traceability.py``.
"""

from __future__ import annotations

import argparse
import re
import sys
from pathlib import Path

INVARIANTS_FILE = Path("audit") / "invariants.md"

# Matches invariant IDs such as KI-1, KI-9, INV-3, etc.
INVARIANT_ID_RE = re.compile(r"\b([A-Z]{2,}-[0-9]+)\b")

# Matches a line that marks an invariant as a gap, e.g. "**gap**" or "gap".
GAP_RE = re.compile(r"\*\*gap\*\*", re.IGNORECASE)

# Directories that may contain Rust test sources.
TEST_SOURCE_DIRS = ("tests", "src", "contracts", "crates")

# File suffixes to scan for test references.
SOURCE_SUFFIXES = (".rs",)


def parse_invariants(invariants_path: Path) -> tuple[list[str], list[str]]:
    """Return (all_ids, gap_ids) parsed from the invariants markdown file."""
    text = invariants_path.read_text(encoding="utf-8")
    all_ids: list[str] = []
    gap_ids: list[str] = []
    seen: set[str] = set()

    for line in text.splitlines():
        ids = INVARIANT_ID_RE.findall(line)
        if not ids:
            continue
        is_gap = bool(GAP_RE.search(line))
        for inv_id in ids:
            if inv_id not in seen:
                seen.add(inv_id)
                all_ids.append(inv_id)
            if is_gap and inv_id not in gap_ids:
                gap_ids.append(inv_id)

    return all_ids, gap_ids


def collect_source_files(root: Path) -> list[Path]:
    """Collect Rust source files that may contain test references."""
    files: list[Path] = []
    for dirname in TEST_SOURCE_DIRS:
        base = root / dirname
        if not base.is_dir():
            continue
        for path in base.rglob("*"):
            if path.is_file() and path.suffix in SOURCE_SUFFIXES:
                files.append(path)
    return files


def find_referenced_ids(files: list[Path]) -> set[str]:
    """Return the set of invariant IDs referenced anywhere in the sources."""
    referenced: set[str] = set()
    for path in files:
        try:
            text = path.read_text(encoding="utf-8", errors="ignore")
        except OSError:
            continue
        referenced.update(INVARIANT_ID_RE.findall(text))
    return referenced


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=(
            "Verify that every invariant in audit/invariants.md is referenced "
            "by a test and that none remain marked as a gap."
        )
    )
    parser.add_argument(
        "--root",
        type=Path,
        default=Path("."),
        help="Repository root (default: current directory).",
    )
    args = parser.parse_args(argv)

    root: Path = args.root.resolve()
    invariants_path = root / INVARIANTS_FILE

    if not invariants_path.is_file():
        print(f"ERROR: invariants file not found: {invariants_path}", file=sys.stderr)
        return 1

    all_ids, gap_ids = parse_invariants(invariants_path)
    if not all_ids:
        print(
            f"ERROR: no invariant IDs found in {invariants_path}",
            file=sys.stderr,
        )
        return 1

    source_files = collect_source_files(root)
    referenced = find_referenced_ids(source_files)

    untested = [inv_id for inv_id in all_ids if inv_id not in referenced]

    print(f"Invariants found: {len(all_ids)}")
    print(f"Source files scanned: {len(source_files)}")
    print(f"Invariants referenced by tests: {len(all_ids) - len(untested)}")
    print(f"Invariants still marked gap: {len(gap_ids)}")

    failed = False

    if gap_ids:
        failed = True
        print("\nInvariants still marked **gap**:")
        for inv_id in gap_ids:
            print(f"  - {inv_id}")

    if untested:
        failed = True
        print("\nInvariants with no referencing test:")
        for inv_id in untested:
            print(f"  - {inv_id}")

    if failed:
        print("\nFAIL: invariant traceability check failed.", file=sys.stderr)
        return 1

    print("\nOK: all invariants are referenced by tests and none are marked gap.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())