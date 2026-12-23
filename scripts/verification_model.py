#!/usr/bin/env python3
"""Reference implementation of docs/specs/verification-model.md.

    python3 scripts/verification_model.py    # run the truth table, exit 1 on mismatch

Every consumer (contract view, TS SDK, Rust verifier) must produce the same
verdicts as this function for every case in docs/specs/verification-model.json.
"""

import json
import sys
from pathlib import Path
from typing import Any

TABLE = Path(__file__).resolve().parents[1] / "docs" / "specs" / "verification-model.json"


MODEL: dict[str, Any] = json.loads(TABLE.read_text(encoding="utf-8"))


def matches(when: dict[str, Any], i: dict[str, Any]) -> bool:
    """Whether input `i` satisfies every condition of a precedence rule.

    A condition is a required value, a list of accepted values, or
    `{"lt": other_input}`.
    """
    for key, want in when.items():
        if isinstance(want, dict):
            if not i[key] < i[want["lt"]]:
                return False
        elif isinstance(want, list):
            if i[key] not in want:
                return False
        elif i[key] != want:
            return False
    return True


def first_match(rules: list[dict[str, Any]], i: dict[str, Any]) -> int:
    """Index of the first rule matching `i`; the last rule matches everything."""
    return next(n for n, rule in enumerate(rules) if matches(rule["when"], i))


def explain(i: dict[str, Any]) -> tuple[str, str, str | None]:
    """Return (verdict, reason, qualifier) for a fully-populated input dict.

    Interprets the `precedence` list of the JSON model, so the reference has no
    order of its own. `reason` names the rule (spec section 3) that matched;
    the differential harness compares it across implementations.
    """
    rule = MODEL["precedence"][first_match(MODEL["precedence"], i)]
    return rule["verdict"], rule["reason"], "as_of_bundle" if i["offline"] else None


def evaluate(i: dict[str, Any]) -> tuple[str, str | None]:
    """Return (verdict, qualifier) for a fully-populated input dict."""
    verdict, _, qualifier = explain(i)
    return verdict, qualifier


def main() -> None:
    table = MODEL
    failures = 0
    for case in table["cases"]:
        got = evaluate({**table["default_input"], **case["input"]})
        want = (case["verdict"], case.get("qualifier"))
        if got[0] not in table["verdicts"] or got != want:
            print(f"[verification-model] {case['id']}: expected {want}, got {got}")
            failures += 1
    total = len(table["cases"])
    print(
        f"[verification-model] {total - failures}/{total} cases pass (model {table['model_version']})"
    )
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
