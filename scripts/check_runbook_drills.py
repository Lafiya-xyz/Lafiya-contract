#!/usr/bin/env python3
"""Lint docs/runbooks: every runbook must record a 'Last drilled' date.

The date is `YYYY-MM-DD` of the most recent sandbox drill that passed, or
`never` before the first drill. Drills themselves run from the sandbox CI
workflow; this check only enforces that the record is present and well-formed.
"""
import re
import sys
from pathlib import Path

RUNBOOK_DIR = Path(__file__).resolve().parent.parent / "docs" / "runbooks"
LINE = re.compile(r"^\*\*Last drilled:\*\* (\d{4}-\d{2}-\d{2}|never)\b", re.MULTILINE)


def check(runbook_dir: Path = RUNBOOK_DIR) -> list[str]:
    errors = []
    for path in sorted(runbook_dir.glob("*.md")):
        if not LINE.search(path.read_text(encoding="utf-8")):
            errors.append(
                f"{path.name}: missing '**Last drilled:** YYYY-MM-DD' (or 'never') line"
            )
    return errors


if __name__ == "__main__":
    errs = check()
    for e in errs:
        print(f"error: {e}", file=sys.stderr)
    sys.exit(1 if errs else 0)
