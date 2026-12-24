#!/usr/bin/env python3
"""Differential testing of the verification model across implementations.

    python3 scripts/differential_verification.py                  # fixed seeds (CI on every PR)
    python3 scripts/differential_verification.py --random         # random seed (nightly sweep)
    python3 scripts/differential_verification.py --seeds 7 --samples 2000

Generates scenarios from docs/specs/verification-model.json (every truth-table
case, the full input space while it is small enough, and seeded random
samples), runs the Python reference (scripts/verification_model.py), the Rust
crate (crates/lafiya-verification-model) and the TypeScript SDK
(packages/verifier-sdk/src/model.ts) on each one, and diffs verdict, reason,
and qualifier. On any discrepancy it shrinks the scenario to a minimal set of
overrides from `default_input` and exits 1. It also reports which model
verdicts and reasons were exercised and fails if a verdict was never reached.

Implementations other than the reference are external commands speaking
JSON lines on stdin/stdout; override them with `--impl name=command`.
"""

from __future__ import annotations

import argparse
import itertools
import json
import os
import random
import shlex
import subprocess
import sys
import tempfile
import unicodedata
from collections import Counter
from pathlib import Path
from typing import Any

from verification_model import TABLE, explain

ROOT = Path(__file__).resolve().parents[1]

Scenario = dict[str, Any]
Outcome = dict[str, Any]

DEFAULT_IMPLS = {
    "rust": "cargo run --quiet --locked -p lafiya-verification-model",
    "ts": "node packages/verifier-sdk/scripts/model-eval.mjs",
}
DEFAULT_SEEDS = "1,2,3,4,5"

# --- LRC-1 / LRC-2 commitment differential harness -------------------------

COMMITMENT_IMPLS = {
    "rust": "cargo run --quiet --locked -p lafiya-commitment --bin lrc-eval",
    "python": "python3 crates/lafiya-commitment/reference-py/lrc1.py --jsonl",
    "ts": "node packages/verifier-sdk/scripts/commitment-eval.mjs",
}
COMMITMENT_VECTORS_DIR = ROOT / "docs" / "specs" / "vectors"

# Adversarial Unicode fragments: combining marks, NFC/NFD pairs, astral planes,
# bidi controls, zero-width characters and lone surrogates are avoided (JSON
# cannot carry them) but everything else that has bitten encoders is here.
UNICODE_FRAGMENTS = [
    "e\u0301",  # NFD e + combining acute
    "\u00e9",  # NFC e-acute
    "\u0301",  # bare combining acute
    "\u0308\u0301",  # stacked combining marks
    "\u212b",  # ANGSTROM SIGN (NFKC -> A + ring)
    "\u00c5",  # LATIN CAPITAL A WITH RING ABOVE
    "\U0001f600",  # astral plane emoji
    "\U0001f469\u200d\U0001f4bb",  # ZWJ sequence
    "\U0001d11e",  # musical symbol (astral)
    "\u202e",  # right-to-left override
    "\u200b",  # zero-width space
    "\u0000",  # NUL
    "\u007f",  # DEL
    "\u00a0",  # no-break space
    "\ufeff",  # BOM
    "\u3000",  # ideographic space
    "\u0e33",  # Thai SARA AM (decomposes)
    "\u1e9b\u0323",  # long s with dot above + dot below
    "a\u0300\u0316\u0301",  # multiple combining marks
    "\u0915\u094d\u0937",  # Devanagari conjunct
]

# Field kinds the commitment record schema can carry. The generator keeps the
# shape stable so every implementation sees the same record.
FIELD_KINDS = ("string", "string_array", "int", "bool", "null")


def _random_string(rng: random.Random, max_len: int = 64) -> str:
    """A random string mixing ASCII, Unicode fragments and long runs."""
    choice = rng.random()
    if choice < 0.15:
        return ""
    if choice < 0.35:
        return rng.choice(UNICODE_FRAGMENTS)
    if choice < 0.45:
        # Very long string (up to ~8 KiB) to exercise length prefixes.
        return "".join(rng.choice(UNICODE_FRAGMENTS) for _ in range(rng.randint(64, 512)))
    if choice < 0.55:
        return "".join(rng.choice("abcXYZ019 _-./") for _ in range(rng.randint(1, max_len)))
    if choice < 0.65:
        # NFC/NFD pair: same visual text, different code points.
        base = rng.choice(["caf\u00e9", "na\u00efve", "\u00c5ngstr\u00f6m", "\u1e9b\u0323"])
        return unicodedata.normalize(rng.choice(["NFC", "NFD"]), base)
    return "".join(
        rng.choice(UNICODE_FRAGMENTS + list("abcXYZ019"))
        for _ in range(rng.randint(0, max_len))
    )


def _random_field_value(rng: random.Random) -> Any:
    kind = rng.choice(FIELD_KINDS)
    if kind == "string":
        return _random_string(rng)
    if kind == "string_array":
        n = rng.choice([0, 0, 1, 2, 3, 8])
        return [_random_string(rng, max_len=16) for _ in range(n)]
    if kind == "int":
        return rng.choice([0, 1, -1, 2**31 - 1, -(2**31), rng.randint(-10**6, 10**6)])
    if kind == "bool":
        return rng.choice([True, False])
    return None


def generate_commitment_records(
    seeds: list[int], samples: int
) -> list[dict[str, Any]]:
    """Generate random LRC-1/LRC-2 records covering adversarial inputs."""
    records: list[dict[str, Any]] = []
    # Fixed edge cases first so they are always exercised.
    records.extend(
        [
            {"id": "", "fields": {}},
            {"id": "empty-fields", "fields": {"a": "", "b": [], "c": None}},
            {"id": "nfc", "fields": {"name": unicodedata.normalize("NFC", "caf\u00e9")}},
            {"id": "nfd", "fields": {"name": unicodedata.normalize("NFD", "caf\u00e9")}},
            {"id": "astral", "fields": {"emoji": "\U0001f600\U0001f469\u200d\U0001f4bb"}},
            {"id": "long", "fields": {"blob": "x" * 8192}},
            {"id": "empty-array", "fields": {"items": []}},
            {"id": "ordering", "fields": {"b": "2", "a": "1", "c": "3"}},
        ]
    )
    for seed in seeds:
        rng = random.Random(seed)
        for _ in range(samples):
            n_fields = rng.choice([0, 1, 2, 3, 5, 8])
            fields = {
                f"f{i}_{rng.choice(['a', 'b', 'c', '\u00e9', '\U0001f600'])}": _random_field_value(rng)
                for i in range(n_fields)
            }
            records.append({"id": _random_string(rng, max_len=32), "fields": fields})
    return records


def _commitment_reference(record: dict[str, Any]) -> dict[str, Any]:
    """Compute LRC-1 and LRC-2 commitments with the Python reference."""
    # Import lazily so the verification-model mode does not require the
    # commitment reference to be importable.
    sys.path.insert(0, str(ROOT / "crates" / "lafiya-commitment" / "reference-py"))
    try:
        import lrc1 as lrc_ref  # type: ignore
    finally:
        sys.path.pop(0)
    return {
        "lrc1": lrc_ref.commit_lrc1(record),
        "lrc2": lrc_ref.commit_lrc2(record),
    }


def _run_commitment_external(command: str, records: list[dict[str, Any]]) -> list[dict[str, Any]]:
    stdin = "".join(json.dumps(r, ensure_ascii=False) + "\n" for r in records)
    proc = subprocess.run(
        shlex.split(command),
        input=stdin,
        capture_output=True,
        text=True,
        cwd=ROOT,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"`{command}` exited {proc.returncode}:\n{proc.stderr}")
    lines = [line for line in proc.stdout.splitlines() if line.strip()]
    if len(lines) != len(records):
        raise RuntimeError(
            f"`{command}` returned {len(lines)} results for {len(records)} inputs"
        )
    return [json.loads(line) for line in lines]


def _first_differing_field(
    expected: dict[str, Any], actual: dict[str, Any]
) -> str | None:
    """Return the first field (e.g. 'lrc1' or 'lrc2') that differs, else None."""
    for key in sorted(set(expected) | set(actual)):
        if expected.get(key) != actual.get(key):
            return key
    return None


def _shrink_record(
    record: dict[str, Any],
    impls: dict[str, str],
    reference_fn,
) -> dict[str, Any]:
    """Greedily shrink a record while the divergence persists."""
    current = json.loads(json.dumps(record))

    def diverges(candidate: dict[str, Any]) -> bool:
        expected = reference_fn(candidate)
        for command in impls.values():
            actual = _run_commitment_external(command, [candidate])[0]
            if _first_differing_field(expected, actual) is not None:
                return True
        return False

    # Shrink fields: drop keys, then shorten string values.
    changed = True
    while changed:
        changed = False
        fields = current.get("fields", {})
        for key in list(fields):
            candidate = {**current, "fields": {k: v for k, v in fields.items() if k != key}}
            if diverges(candidate):
                current = candidate
                fields = current["fields"]
                changed = True
        for key, value in list(fields.items()):
            if isinstance(value, str) and len(value) > 1:
                for cut in (len(value) // 2, len(value) - 1):
                    if cut < 1:
                        continue
                    candidate = {
                        **current,
                        "fields": {**fields, key: value[:cut]},
                    }
                    if diverges(candidate):
                        current = candidate
                        fields = current["fields"]
                        changed = True
                        break
            elif isinstance(value, list) and value:
                candidate = {**current, "fields": {**fields, key: value[: len(value) // 2]}}
                if diverges(candidate):
                    current = candidate
                    fields = current["fields"]
                    changed = True
        if isinstance(current.get("id"), str) and len(current["id"]) > 0:
            candidate = {**current, "id": ""}
            if diverges(candidate):
                current = candidate
                changed = True
    return current


def _write_counterexample_vector(
    record: dict[str, Any], outcomes: dict[str, Any], differing: str
) -> Path:
    """Persist a minimized counterexample vector under docs/specs/vectors."""
    COMMITMENT_VECTORS_DIR.mkdir(parents=True, exist_ok=True)
    digest = abs(hash(json.dumps(record, sort_keys=True, ensure_ascii=False))) % (10**8)
    path = COMMITMENT_VECTORS_DIR / f"lrc-counterexample-{digest:08d}.json"
    payload = {
        "record": record,
        "differing_field": differing,
        "outcomes": outcomes,
    }
    path.write_text(json.dumps(payload, indent=2, ensure_ascii=False, sort_keys=True) + "\n")
    return path


def run_commitment_mode(args: argparse.Namespace) -> int:
    """Three-way differential fuzzing of LRC-1/LRC-2 commitments."""
    if args.random:
        seeds = [int.from_bytes(os.urandom(4), "big")]
    else:
        seeds = [int(s) for s in args.seeds.split(",") if s.strip()]
    impls = parse_impls(args.impl) if args.impl else dict(COMMITMENT_IMPLS)
    print(
        f"[commitment-differential] seeds={','.join(map(str, seeds))} "
        f"impls=reference,{','.join(impls)}"
    )

    records = generate_commitment_records(seeds, args.samples)
    expected = [_commitment_reference(r) for r in records]
    results = {name: _run_commitment_external(cmd, records) for name, cmd in impls.items()}

    failures = 0
    for index, record in enumerate(records):
        differing: str | None = None
        bad: list[str] = []
        for name, outs in results.items():
            field = _first_differing_field(expected[index], outs[index])
            if field is not None:
                bad.append(name)
                differing = differing or field
        if not bad:
            continue
        failures += 1
        minimal = _shrink_record(record, impls, _commitment_reference)
        outcomes = {"reference": _commitment_reference(minimal)}
        for name, command in impls.items():
            outcomes[name] = _run_commitment_external(command, [minimal])[0]
        differing = differing or _first_differing_field(
            outcomes["reference"], next(iter(outcomes.values()))
        )
        path = _write_counterexample_vector(minimal, outcomes, differing or "unknown")
        print(
            f"[commitment-differential] DISCREPANCY ({', '.join(sorted(set(bad)))}) "
            f"in field `{differing}`; minimal record:"
        )
        print("  record: " + json.dumps(minimal, ensure_ascii=False, sort_keys=True))
        for name, outcome in outcomes.items():
            print(f"  {name:>9}: {json.dumps(outcome, ensure_ascii=False, sort_keys=True)}")
        print(f"  vector written to {path.relative_to(ROOT)}")
        break  # one minimal repro is enough to act on

    status = "FAIL" if failures else "ok"
    print(f"[commitment-differential] {len(records)} records, {status}")
    return 1 if failures else 0


def input_domains(table: dict[str, Any]) -> dict[str, list[Any]]:
    """Values each input can take, derived from the model itself.

    Booleans take both values; enum (string) inputs take every value that
    appears in `default_input` or any case, so a new enum value is generated
    as soon as one truth-table case uses it.
    """
    domains: dict[str, list[Any]] = {}
    for key, default in table["default_input"].items():
        if isinstance(default, bool):
            domains[key] = [False, True]
            continue
        seen = {default} | {c["input"][key] for c in table["cases"] if key in c["input"]}
        domains[key] = sorted(seen)
    return domains


def generate(
    table: dict[str, Any], seeds: list[int], samples: int, max_exhaustive: int
) -> list[Scenario]:
    defaults = table["default_input"]
    domains = input_domains(table)
    scenarios: list[Scenario] = [{**defaults, **c["input"]} for c in table["cases"]]
    keys = list(domains)
    space = 1
    for values in domains.values():
        space *= len(values)
    if space <= max_exhaustive:
        for combo in itertools.product(*(domains[k] for k in keys)):
            scenarios.append(dict(zip(keys, combo, strict=True)))
    for seed in seeds:
        rng = random.Random(seed)
        for _ in range(samples):
            scenarios.append({k: rng.choice(domains[k]) for k in keys})
    return scenarios


def reference(scenario: Scenario) -> Outcome:
    verdict, reason, qualifier = explain(scenario)
    return {"verdict": verdict, "reason": reason, "qualifier": qualifier}


def run_external(command: str, scenarios: list[Scenario]) -> list[Outcome]:
    stdin = "".join(json.dumps(s) + "\n" for s in scenarios)
    proc = subprocess.run(
        shlex.split(command),
        input=stdin,
        capture_output=True,
        text=True,
        cwd=ROOT,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"`{command}` exited {proc.returncode}:\n{proc.stderr}")
    lines = [line for line in proc.stdout.splitlines() if line.strip()]
    if len(lines) != len(scenarios):
        raise RuntimeError(f"`{command}` returned {len(lines)} results for {len(scenarios)} inputs")
    return [json.loads(line) for line in lines]


def diff(scenario: Scenario, impls: dict[str, str]) -> dict[str, Outcome] | None:
    """Outcomes per implementation if they disagree on `scenario`, else None."""
    outcomes = {"reference": reference(scenario)}
    for name, command in impls.items():
        outcomes[name] = run_external(command, [scenario])[0]
    return outcomes if len({json.dumps(o, sort_keys=True) for o in outcomes.values()}) > 1 else None


def minimize(scenario: Scenario, defaults: Scenario, impls: dict[str, str]) -> Scenario:
    """Greedily reset inputs to their defaults while the discrepancy persists."""
    current = dict(scenario)
    changed = True
    while changed:
        changed = False
        for key, default in defaults.items():
            if current[key] == default:
                continue
            candidate = {**current, key: default}
            if diff(candidate, impls) is not None:
                current = candidate
                changed = True
    return current


def overrides(scenario: Scenario, defaults: Scenario) -> Scenario:
    return {k: v for k, v in scenario.items() if defaults[k] != v}


def coverage_report(table: dict[str, Any], outcomes: list[Outcome]) -> tuple[str, list[str]]:
    verdicts = Counter(o["verdict"] for o in outcomes)
    reasons = Counter(o["reason"] for o in outcomes)
    missing = [v for v in table["verdicts"] if verdicts[v] == 0]
    lines = [
        f"### Verification-model differential coverage (model {table['model_version']})",
        "",
        "| Verdict | Scenarios |",
        "|---|---|",
        *(f"| `{v}` | {verdicts[v]} |" for v in table["verdicts"]),
        "",
        "| Reason | Scenarios |",
        "|---|---|",
        *(f"| `{r}` | {n} |" for r, n in sorted(reasons.items())),
        "",
    ]
    return "\n".join(lines), missing


def parse_impls(values: list[str] | None) -> dict[str, str]:
    if not values:
        return dict(DEFAULT_IMPLS)
    impls = {}
    for value in values:
        name, _, command = value.partition("=")
        if not command:
            raise SystemExit(f"--impl expects name=command, got {value!r}")
        impls[name] = command
    return impls


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0] if __doc__ else None)
    parser.add_argument("--seeds", default=DEFAULT_SEEDS, help="comma-separated RNG seeds")
    parser.add_argument("--random", action="store_true", help="use one fresh random seed")
    parser.add_argument("--samples", type=int, default=500, help="random scenarios per seed")
    parser.add_argument(
        "--max-exhaustive",
        type=int,
        default=1 << 16,
        help="enumerate the whole input space while it has at most this many points",
    )
    parser.add_argument("--impl", action="append", help="name=command (repeatable)")
    parser.add_argument(
        "--commitment",
        action="store_true",
        help="run the LRC-1/LRC-2 commitment differential harness instead of the verification model",
    )
    args = parser.parse_args(argv)

    if args.commitment:
        return run_commitment_mode(args)

    table = json.loads(TABLE.read_text())
    defaults: Scenario = table["default_input"]
    if args.random:
        seeds = [int.from_bytes(os.urandom(4), "big")]
    else:
        seeds = [int(s) for s in args.seeds.split(",") if s.strip()]
    impls = parse_impls(args.impl)
    print(f"[differential] seeds={','.join(map(str, seeds))} impls=reference,{','.join(impls)}")

    scenarios = generate(table, seeds, args.samples, args.max_exhaustive)
    expected = [reference(s) for s in scenarios]
    results = {name: run_external(cmd, scenarios) for name, cmd in impls.items()}

    failures = 0
    for index, scenario in enumerate(scenarios):
        bad = [name for name, outs in results.items() if outs[index] != expected[index]]
        bad += [n for n, outs in results.items() if outs[index]["verdict"] not in table["verdicts"]]
        if not bad:
            continue
        failures += 1
        minimal = minimize(scenario, defaults, impls)
        outcomes = diff(minimal, impls) or {}
        print(f"[differential] DISCREPANCY ({', '.join(sorted(set(bad)))}); minimal scenario:")
        print("  input: " + json.dumps(overrides(minimal, defaults), sort_keys=True))
        for name, outcome in outcomes.items():
            print(f"  {name:>9}: {json.dumps(outcome, sort_keys=True)}")
        break  # one minimal repro is enough to act on

    report, missing = coverage_report(table, expected)
    print(report)
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a") as fh:
            fh.write(f"Seeds: `{','.join(map(str, seeds))}`\n\n{report}\n")
    if missing:
        print(f"[differential] verdicts never reached: {', '.join(missing)}")
    status = "FAIL" if failures or missing else "ok"
    print(f"[differential] {len(scenarios)} scenarios, {status}")
    return 1 if failures or missing else 0


if __name__ == "__main__":
    sys.exit(main())
