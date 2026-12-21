#!/usr/bin/env python3
"""Lint docs/adr: filename pattern, unique ids, status header, index and link targets."""
import re
import sys
from collections import defaultdict
from pathlib import Path

ADR_DIR = Path(__file__).resolve().parent.parent / "docs" / "adr"
NAME = re.compile(r"^(\d{4})-[a-z0-9]+(-[a-z0-9]+)*\.md$")
REDIRECT = "<!-- adr-redirect:"
REDIRECT_TARGET = re.compile(r"^<!-- adr-redirect: (\S+?) -->")
LOCAL_MD_LINK = re.compile(r"\]\(([^)#\s]+\.md)(?:#[^)]*)?\)")
STATUS_PATTERNS = (
    re.compile(r"^\s*-\s+\*\*Status:\*\*\s*(.+?)\s*$"),
    re.compile(r"^\s*-\s+Status:\s*(.+?)\s*$"),
    re.compile(r"^\|\s*\*\*Status\*\*\s*\|\s*(.+?)\s*\|\s*$"),
)
STATUS_HEADING = "## Status"
ALLOWED_STATUS = ("Proposed", "Accepted", "Deprecated", "Superseded by ADR-")


def status_of(text):
    """Return the status value from the header, or None if there is none."""
    lines = text.splitlines()[:40]
    for i, line in enumerate(lines):
        for pattern in STATUS_PATTERNS:
            m = pattern.match(line)
            if m:
                return m.group(1)
        if line.strip() == STATUS_HEADING:
            for following in lines[i + 1 :]:
                if following.strip():
                    return following.strip()
            return ""
    return None


def check(adr_dir: Path = ADR_DIR) -> list[str]:
    errors = []
    ids = defaultdict(list)
    for path in sorted(adr_dir.glob("*.md")):
        if path.name == "README.md":
            continue
        m = NAME.match(path.name)
        if not m:
            errors.append(f"{path.name}: does not match NNNN-kebab-case.md")
            continue
        text = path.read_text(encoding="utf-8")
        if text.startswith(REDIRECT):
            target = REDIRECT_TARGET.match(text)
            if not target or not (adr_dir / target.group(1)).is_file():
                errors.append(f"{path.name}: redirect stub has no existing target")
            continue
        ids[m.group(1)].append(path.name)
        status = status_of(text)
        if status is None:
            errors.append(f"{path.name}: missing Status header")
        elif not status.startswith(ALLOWED_STATUS):
            errors.append(f"{path.name}: unknown status {status!r}")
    for adr_id, names in ids.items():
        if len(names) > 1:
            errors.append(f"duplicate ADR id {adr_id}: {', '.join(names)}")
    index = (adr_dir / "README.md").read_text(encoding="utf-8")
    for adr_id, names in ids.items():
        if adr_id == "0000":
            continue
        for name in names:
            if f"]({name})" not in index:
                errors.append(f"{name}: missing from docs/adr/README.md index")
    for target in sorted(set(LOCAL_MD_LINK.findall(index))):
        if not (adr_dir / target).is_file():
            errors.append(f"README.md: link to missing file {target}")
    return errors


if __name__ == "__main__":
    errs = check()
    for e in errs:
        print(f"error: {e}", file=sys.stderr)
    sys.exit(1 if errs else 0)
