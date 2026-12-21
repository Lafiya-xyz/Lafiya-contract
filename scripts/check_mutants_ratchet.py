#!/usr/bin/env python3
"""Ratchet gate for cargo-mutants results (#924).

Reads the outcome lists cargo-mutants writes to `mutants.out/` (`caught.txt`,
`missed.txt`, `timeout.txt`, `unviable.txt`; one mutant per line), computes the
kill score for one contract, and compares it with the baseline recorded in
`.github/mutants-baseline.json`:

* score < baseline           -> exit 1 (the ratchet only moves up)
* score > baseline           -> notice that the baseline can be raised
* no baseline for contract   -> warning; seed the entry in a reviewed commit
* no viable mutants at all   -> exit 1 (nothing was measured)

Score = (caught + timeout) / (caught + timeout + missed) * 100. Unviable
mutants do not compile, so they are excluded. Timeouts count as killed,
matching cargo-mutants' own treatment of hung tests.

With --summary, a markdown report (score plus every surviving mutant) is
appended to that file, which CI points at $GITHUB_STEP_SUMMARY.

Usage:
  python3 scripts/check_mutants_ratchet.py --contract NAME \
      --out-dir mutants.out --baseline .github/mutants-baseline.json \
      [--summary FILE]
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path

# Scores are rounded to 2 dp; this absorbs float noise so an unchanged score
# never fails the ratchet.
EPSILON = 0.005


def read_outcome(out_dir: Path, name: str) -> list[str]:
    path = out_dir / name
    if not path.exists():
        return []
    return [line.strip() for line in path.read_text(encoding="utf-8").splitlines() if line.strip()]


def kill_score(caught: int, timeout: int, missed: int) -> float | None:
    measured = caught + timeout + missed
    if measured == 0:
        return None
    return round(100.0 * (caught + timeout) / measured, 2)


def load_baseline(path: Path) -> dict[str, float]:
    if not path.exists():
        return {}
    data = json.loads(path.read_text(encoding="utf-8"))
    # Keys starting with "_" are documentation, not contract entries.
    return {str(k): float(v) for k, v in data.items() if not str(k).startswith("_")}


def write_summary(summary: Path, contract: str, score: float | None, baseline: float | None,
                  missed: list[str], counts: dict[str, int], verdict: str) -> None:
    lines = [
        f"## cargo-mutants: `{contract}`",
        "",
        f"- Kill score: **{score if score is not None else 'n/a'}%**"
        f" (baseline: {baseline if baseline is not None else 'none recorded'}%)",
        f"- Verdict: {verdict}",
        f"- Caught {counts['caught']}, timeout {counts['timeout']}, "
        f"missed {counts['missed']}, unviable {counts['unviable']}",
        "",
    ]
    if missed:
        lines += [
            f"<details><summary>{len(missed)} surviving mutant(s)</summary>",
            "",
            "```text",
            *missed,
            "```",
            "",
            "</details>",
            "",
        ]
    else:
        lines += ["No surviving mutants.", ""]
    with summary.open("a", encoding="utf-8") as fh:
        fh.write("\n".join(lines) + "\n")


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--contract", required=True)
    parser.add_argument("--out-dir", type=Path, default=Path("mutants.out"))
    parser.add_argument("--baseline", type=Path, default=Path(".github/mutants-baseline.json"))
    parser.add_argument("--summary", type=Path, help="append a markdown report to this file")
    args = parser.parse_args(argv[1:])

    missed = read_outcome(args.out_dir, "missed.txt")
    counts = {
        "caught": len(read_outcome(args.out_dir, "caught.txt")),
        "timeout": len(read_outcome(args.out_dir, "timeout.txt")),
        "missed": len(missed),
        "unviable": len(read_outcome(args.out_dir, "unviable.txt")),
    }
    score = kill_score(counts["caught"], counts["timeout"], counts["missed"])
    baseline = load_baseline(args.baseline).get(args.contract)

    errors: list[str] = []
    if score is None:
        verdict = "FAIL: no viable mutants were measured"
        errors.append(f"{args.contract}: {verdict}")
    elif baseline is None:
        verdict = "WARN: no baseline recorded; seed it in .github/mutants-baseline.json"
        print(f"::warning::{args.contract}: {verdict} (score {score}%)")
    elif score + EPSILON < baseline:
        verdict = f"FAIL: score {score}% dropped below baseline {baseline}%"
        errors.append(f"{args.contract}: {verdict}")
    elif score > baseline + EPSILON:
        verdict = f"PASS: score {score}% is above baseline {baseline}%; the baseline can be raised"
        print(f"::notice::{args.contract}: {verdict}")
    else:
        verdict = f"PASS: score {score}% meets baseline {baseline}%"
        print(f"{args.contract}: {verdict}")

    if args.summary is not None:
        write_summary(args.summary, args.contract, score, baseline, missed, counts, verdict)

    for error in errors:
        print(f"::error::{error}")
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
