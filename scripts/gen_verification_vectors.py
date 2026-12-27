#!/usr/bin/env python3
"""Generate exhaustive precedence vectors from docs/specs/verification-model.json.

    python3 scripts/gen_verification_vectors.py            # rewrite the vectors
    python3 scripts/gen_verification_vectors.py --check    # CI: fail if stale

The Rust crate, the contract tests and the TypeScript SDK all assert against
the generated file, so changing any precedence means changing the JSON model.

Each table enumerates the Cartesian product of `inputs` with the first input
varying slowest. `expected[n]` is the base-36 index into `rules` of the rule
that decides row `n`. `offline` is left out: it only sets the qualifier.
"""

import itertools
import json
import sys
from pathlib import Path
from typing import Any

from verification_model import MODEL, first_match

OUT = Path(__file__).resolve().parents[1] / "docs/specs/vectors/verification-vectors.json"
DIGITS = "0123456789abcdefghijklmnopqrstuvwxyz"


def table(domains: dict[str, list[Any]], rules: list[dict[str, Any]]) -> dict[str, Any]:
    """Evaluate `rules` on every combination of `domains`."""
    if rules[-1]["when"] or any(not rule["when"] for rule in rules[:-1]):
        raise SystemExit("the last precedence rule, and only it, must match everything")
    expected = "".join(
        DIGITS[first_match(rules, dict(zip(domains, combo, strict=True)))]
        for combo in itertools.product(*domains.values())
    )
    unreachable = [r for n, r in enumerate(rules) if DIGITS[n] not in expected]
    if unreachable:
        raise SystemExit(f"unreachable precedence rules: {unreachable}")
    return {
        "inputs": [{"name": name, "values": values} for name, values in domains.items()],
        "rules": [{k: v for k, v in rule.items() if k != "when"} for rule in rules],
        "expected": expected,
    }


def generate() -> str:
    model_domains = {
        key: MODEL["domains"].get(key, [False, True])
        for key in MODEL["default_input"]
        if key != "offline"
    }
    contract = MODEL["contract_state"]
    doc = {
        "generated_by": "scripts/gen_verification_vectors.py",
        "model_version": MODEL["model_version"],
        "model": table(model_domains, MODEL["precedence"]),
        "contract_state": table(
            {key: [False, True] for key in contract["inputs"]}, contract["precedence"]
        ),
    }
    return json.dumps(doc, indent=2) + "\n"


def main() -> int:
    content = generate()
    if "--check" not in sys.argv[1:]:
        OUT.write_text(content, encoding="utf-8")
        return 0
    if OUT.exists() and OUT.read_text(encoding="utf-8") == content:
        return 0
    print(f"{OUT.name} is stale: run python3 scripts/gen_verification_vectors.py")
    return 1


if __name__ == "__main__":
    sys.exit(main())
