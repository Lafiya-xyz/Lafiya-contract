"""Tests for scripts/check_mutants_ratchet.py (#924)."""

from __future__ import annotations

import importlib.util
import json
from pathlib import Path

import pytest

SCRIPT = Path(__file__).resolve().parents[1] / "check_mutants_ratchet.py"


@pytest.fixture(scope="module")
def ratchet():
    spec = importlib.util.spec_from_file_location("check_mutants_ratchet", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


def _outcomes(out_dir: Path, caught: int, missed: list[str], timeout: int = 0, unviable: int = 0) -> Path:
    out_dir.mkdir(parents=True, exist_ok=True)
    (out_dir / "caught.txt").write_text("\n".join(f"c{i}" for i in range(caught)) + "\n", encoding="utf-8")
    (out_dir / "missed.txt").write_text("\n".join(missed) + ("\n" if missed else ""), encoding="utf-8")
    (out_dir / "timeout.txt").write_text("\n".join(f"t{i}" for i in range(timeout)) + "\n", encoding="utf-8")
    (out_dir / "unviable.txt").write_text("\n".join(f"u{i}" for i in range(unviable)) + "\n", encoding="utf-8")
    return out_dir


def _baseline(path: Path, scores: dict[str, float]) -> Path:
    path.write_text(json.dumps({"_comment": "doc", **scores}), encoding="utf-8")
    return path


def test_kill_score_counts_timeouts_as_killed_and_excludes_unviable(ratchet):
    assert ratchet.kill_score(caught=6, timeout=2, missed=2) == 80.0


def test_kill_score_is_none_without_measured_mutants(ratchet):
    assert ratchet.kill_score(caught=0, timeout=0, missed=0) is None


def test_fails_when_score_drops_below_baseline(ratchet, tmp_path):
    out = _outcomes(tmp_path / "mutants.out", caught=7, missed=["src/a.rs:1: replace x"] * 3)
    baseline = _baseline(tmp_path / "base.json", {"attester-registry": 80.0})
    assert ratchet.main(["x", "--contract", "attester-registry", "--out-dir", str(out), "--baseline", str(baseline)]) == 1


def test_passes_when_score_meets_baseline(ratchet, tmp_path):
    out = _outcomes(tmp_path / "mutants.out", caught=8, missed=["m"] * 2)
    baseline = _baseline(tmp_path / "base.json", {"attester-registry": 80.0})
    assert ratchet.main(["x", "--contract", "attester-registry", "--out-dir", str(out), "--baseline", str(baseline)]) == 0


def test_passes_when_score_rises_above_baseline(ratchet, tmp_path):
    out = _outcomes(tmp_path / "mutants.out", caught=9, missed=["m"])
    baseline = _baseline(tmp_path / "base.json", {"attester-registry": 80.0})
    assert ratchet.main(["x", "--contract", "attester-registry", "--out-dir", str(out), "--baseline", str(baseline)]) == 0


def test_missing_baseline_entry_warns_but_passes(ratchet, tmp_path, capsys):
    out = _outcomes(tmp_path / "mutants.out", caught=1, missed=["m"])
    baseline = _baseline(tmp_path / "base.json", {})
    assert ratchet.main(["x", "--contract", "facility-registry", "--out-dir", str(out), "--baseline", str(baseline)]) == 0
    assert "::warning::facility-registry" in capsys.readouterr().out


def test_no_viable_mutants_fails(ratchet, tmp_path):
    out = _outcomes(tmp_path / "mutants.out", caught=0, missed=[], unviable=4)
    baseline = _baseline(tmp_path / "base.json", {"attester-registry": 0.0})
    assert ratchet.main(["x", "--contract", "attester-registry", "--out-dir", str(out), "--baseline", str(baseline)]) == 1


def test_summary_lists_surviving_mutants(ratchet, tmp_path):
    out = _outcomes(tmp_path / "mutants.out", caught=1, missed=["src/auth.rs:10: replace is_admin -> bool with true"])
    baseline = _baseline(tmp_path / "base.json", {})
    summary = tmp_path / "summary.md"
    ratchet.main(["x", "--contract", "attester-registry", "--out-dir", str(out), "--baseline", str(baseline), "--summary", str(summary)])
    text = summary.read_text(encoding="utf-8")
    assert "Kill score: **50.0%**" in text
    assert "src/auth.rs:10: replace is_admin" in text
