import json
import sys
from pathlib import Path

import pytest

import commitment_differential as cd
import differential_verification as dv
from verification_model import TABLE

SCRIPTS = Path(__file__).resolve().parents[1]

# An implementation that agrees with the reference except that it ignores
# supersession: the harness must catch it and shrink to `superseded: true`.
BUGGY = f"""
import json, sys
sys.path.insert(0, {str(SCRIPTS)!r})
from verification_model import explain
for line in sys.stdin:
    s = json.loads(line)
    v, r, q = explain({{**s, "superseded": False}})
    print(json.dumps({{"verdict": v, "reason": r, "qualifier": q}}))
"""

CORRECT = BUGGY.replace('"superseded": False', '"superseded": s["superseded"]')


def impl(tmp_path: Path, name: str, source: str) -> str:
    path = tmp_path / f"{name}.py"
    path.write_text(source)
    return f"{name}={sys.executable} {path}"


def test_domains_come_from_the_model() -> None:
    table = json.loads(TABLE.read_text())
    domains = dv.input_domains(table)
    assert domains["attester_status"] == ["active", "removed", "suspended"]
    assert domains["attestation_read"] == ["failed", "ok"]
    assert domains["offline"] == [False, True]
    assert set(domains) == set(table["default_input"])


def test_generation_is_deterministic_per_seed() -> None:
    table = json.loads(TABLE.read_text())
    assert dv.generate(table, [7], 50, 0) == dv.generate(table, [7], 50, 0)
    assert dv.generate(table, [7], 50, 0) != dv.generate(table, [8], 50, 0)


def test_agreeing_implementation_passes(tmp_path: Path) -> None:
    args = ["--seeds", "1", "--samples", "50", "--impl", impl(tmp_path, "ok", CORRECT)]
    assert dv.main(args) == 0


def test_discrepancy_fails_with_minimal_scenario(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    code = dv.main(["--seeds", "1", "--samples", "50", "--impl", impl(tmp_path, "bug", BUGGY)])
    out = capsys.readouterr().out
    assert code == 1
    assert "DISCREPANCY (bug)" in out
    assert 'input: {"superseded": true}' in out


def test_bad_impl_argument() -> None:
    with pytest.raises(SystemExit):
        dv.parse_impls(["no-command"])


# --- commitment differential harness -------------------------------------

# A commitment implementation that agrees with the reference except that it
# drops empty arrays before hashing: the harness must catch it and shrink the
# counterexample to a record with an empty array.
BUGGY_COMMITMENT = f"""
import json, sys
sys.path.insert(0, {str(SCRIPTS)!r})
from commitment_model import commit
for line in sys.stdin:
    r = json.loads(line)
    r = {{k: v for k, v in r.items() if v != []}}
    print(json.dumps({{"commitment": commit(r)}}))
"""

CORRECT_COMMITMENT = BUGGY_COMMITMENT.replace(
    '    r = {k: v for k, v in r.items() if v != []}\n', ""
)


def test_commitment_generation_is_deterministic_per_seed() -> None:
    assert cd.generate([11], 40, 0) == cd.generate([11], 40, 0)
    assert cd.generate([11], 40, 0) != cd.generate([12], 40, 0)


def test_commitment_generator_covers_adversarial_cases() -> None:
    records = cd.generate([1, 2, 3], 200, 0)
    assert any(r.get("fields") == [] for r in records), "no empty-array record"
    assert any(
        isinstance(v, str) and len(v) > 1024
        for r in records
        for v in r.get("fields", [])
    ), "no long-string record"
    assert any(
        any(ord(ch) > 0x7F for ch in v)
        for r in records
        for v in r.get("fields", [])
        if isinstance(v, str)
    ), "no non-ASCII record"
    assert any(
        any(0xD800 <= ord(ch) <= 0xDFFF for ch in v)
        for r in records
        for v in r.get("fields", [])
        if isinstance(v, str)
    ), "no lone-surrogate record"


def test_commitment_agreeing_implementation_passes(tmp_path: Path) -> None:
    args = [
        "--seeds",
        "1",
        "--samples",
        "40",
        "--impl",
        impl(tmp_path, "ok", CORRECT_COMMITMENT),
    ]
    assert cd.main(args) == 0


def test_commitment_discrepancy_fails_with_minimal_vector(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    code = cd.main(
        ["--seeds", "1", "--samples", "80", "--impl", impl(tmp_path, "bug", BUGGY_COMMITMENT)]
    )
    out = capsys.readouterr().out
    assert code == 1
    assert "DISCREPANCY (bug)" in out
    assert '"fields": []' in out
    assert "vector:" in out
