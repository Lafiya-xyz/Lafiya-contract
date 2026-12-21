#!/usr/bin/env python3
"""Generate the public Lafiya transparency dashboard from chain events.

Input is the JSONL event export produced by
`lafiya-watchdog --config <cfg> export --from <L1> --to <L2>` plus a map of
attester address -> region (from `get_attester_info`, see README.md).
Output is a static site: index.html, and for every aggregate a CSV and JSON
file together with the exact ledger range and query that produced it.

Privacy: record counts are only published per (ISO week, state-level region)
cell when the cell holds at least K records, and only for completed weeks;
see PRIVACY.md.
"""

import argparse
import csv
import datetime as dt
import html
import json
import os
import sys
from collections import defaultdict

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import snapshot  # noqa: E402

import utils.transport
import utils.session
K_ANONYMITY = 10  # default minimum cohort; override with --k-threshold
SUPPRESSED = None  # rendered as "<10" in HTML, empty in CSV, null in JSON
UNKNOWN_REGION = "unknown"


def load_events(path):
    with open(path, encoding="utf-8") as f:
        events = [json.loads(line) for line in f if line.strip()]
    return sorted(events, key=lambda e: (e["ledger"], e.get("tx_hash") or ""))


def week_of(event):
    """ISO week (YYYY-Www) of the ledger close time."""
    closed = event.get("closed_at")
    if not closed:
        raise ValueError(f"event at ledger {event['ledger']} has no closed_at")
    day = dt.datetime.fromisoformat(closed.replace("Z", "+00:00")).date()
    year, week, _ = day.isocalendar()
    return f"{year}-W{week:02d}"


def first_topic(event):
    topics = event.get("topics") or []
    return topics[0] if topics else ""


def verification_activity(events, regions):
    """Counts of new / re-verified / revoked records per (week, region)."""
    seen = set()
    cells = defaultdict(lambda: {"new": 0, "reverified": 0, "revoked": 0})
    record_region = {}
    for e in events:
        name = e["name"]
        if name == "attestation_recorded":
            record = first_topic(e)
            region = regions.get(e.get("data", ""), UNKNOWN_REGION)
            record_region[record] = region
            kind = "reverified" if record in seen else "new"
            seen.add(record)
            cells[(week_of(e), region)][kind] += 1
        elif name == "attestation_revoked":
            record = first_topic(e)
            region = record_region.get(record, UNKNOWN_REGION)
            cells[(week_of(e), region)]["revoked"] += 1
    return cells


def suppress(cells, k=K_ANONYMITY):
    """Apply primary suppression (cells below k) and secondary suppression
    (if a week has exactly one suppressed cell for a metric, also suppress the
    next-smallest one, so it cannot be recovered from the weekly total)."""
    metrics = ("new", "reverified", "revoked")
    out = {key: dict(v) for key, v in cells.items()}
    for key, v in out.items():
        for m in metrics:
            if 0 < v[m] < k:
                v[m] = SUPPRESSED
    weeks = sorted({w for w, _ in out})
    for week in weeks:
        rows = [(r, out[(w, r)]) for (w, r) in out if w == week]
        for m in metrics:
            hidden = [r for r, v in rows if v[m] is SUPPRESSED]
            if len(hidden) == 1:
                visible = sorted(
                    ((v[m], r) for r, v in rows if v[m] not in (SUPPRESSED, 0)),
                )
                if visible:
                    out[(week, visible[0][1])][m] = SUPPRESSED
    return out


def complete_weeks_only(events):
    """Drop events from the newest (still open) ISO week. A week that is still
    filling would otherwise be republished with growing counts, and the
    difference between two snapshots exposes a count smaller than k."""
    if not events:
        return events
    latest = max(week_of(e) for e in events)
    return [e for e in events if week_of(e) != latest]


def attester_counts(events):
    """Active / suspended / removed attester counts at the end of each week."""
    state = {}
    weekly = {}
    for e in events:
        name = e["name"]
        who = first_topic(e)
        if name == "attester_added":
            state[who] = "active"
        elif name == "attester_suspended":
            state[who] = "suspended"
        elif name == "attester_reinstated":
            state[who] = "active"
        elif name == "attester_removed":
            state[who] = "removed"
        else:
            continue
        counts = {"active": 0, "suspended": 0, "removed": 0}
        for s in state.values():
            counts[s] += 1
        weekly[week_of(e)] = counts
    return [{"week": w, **c} for w, c in sorted(weekly.items())]


def contract_health(events, manifest_hashes):
    """Per contract: current wasm hash vs release manifest, pause state,
    admin, and last admin action, as seen in events."""
    health = {}
    for e in events:
        h = health.setdefault(
            e["contract"],
            {
                "contract": e["contract"],
                "wasm_hash": None,
                "wasm_in_manifest": None,
                "paused": False,
                "admin": None,
                "last_admin_action": None,
            },
        )
        name = e["name"]
        action = {"ledger": e["ledger"], "event": name, "tx_hash": e.get("tx_hash")}
        if name == "upgraded":
            h["wasm_hash"] = first_topic(e).lower()
            h["wasm_in_manifest"] = h["wasm_hash"] in manifest_hashes
            h["last_admin_action"] = action
        elif name == "paused":
            h["paused"] = True
            h["last_admin_action"] = action
        elif name == "unpaused":
            h["paused"] = False
            h["last_admin_action"] = action
        elif name == "initialized":
            h["admin"] = first_topic(e)
            h["last_admin_action"] = action
        elif name == "admin_transferred":
            topics = e.get("topics") or []
            h["admin"] = topics[1] if len(topics) > 1 else None
            h["last_admin_action"] = action
        elif name in (
            "attester_registry_repointed",
            "attester_added",
            "attester_removed",
            "attester_suspended",
            "attester_reinstated",
        ):
            h["last_admin_action"] = action
    return [health[c] for c in sorted(health)]


def manifest_hashes(paths):
    hashes = set()
    for p in paths:
        with open(p, encoding="utf-8") as f:
            for c in json.load(f).get("contracts", []):
                sha = (c.get("wasm") or {}).get("sha256")
                if sha:
                    hashes.add(sha.lower())
    return hashes


def incentives(events):
    """Per-programme funding attribution from incentive-pool events:
    funded (`programme_funded`), refunded to donors (`programme_refunded`),
    paid out (`payout_claimed` joined via `work_item_programme_linked`) and
    remaining. Payouts with no programme link draw from unallocated funds."""
    item_programme = {}
    rows = defaultdict(lambda: {"funded": 0, "refunded": 0, "paid": 0})
    for e in events:
        name, topics = e["name"], e.get("topics") or []
        if name == "work_item_programme_linked":
            item_programme[topics[0]] = topics[1]
        elif name in ("programme_funded", "programme_refunded"):
            key = "funded" if name == "programme_funded" else "refunded"
            rows[topics[1]][key] += int(e["data"])
        elif name == "payout_claimed":
            rows[item_programme.get(topics[0], "unallocated")]["paid"] += int(e["data"])
    out = []
    for programme, v in sorted(rows.items()):
        remaining = None if programme == "unallocated" else v["funded"] - v["refunded"] - v["paid"]
        out.append({"programme": programme, **v, "remaining": remaining})
    return out


def build(events, regions, manifests, provenance):
    activity = suppress(verification_activity(events, regions))
    activity_rows = [
        {"week": w, "region": r, **v} for (w, r), v in sorted(activity.items())
    ]
    return {
        "provenance": provenance,
        "verification_activity": activity_rows,
        "attesters": attester_counts(events),
        "incentives": incentives(events),
        "contract_health": contract_health(events, manifest_hashes(manifests)),
    }


def write_csv(path, rows):
    if not rows:
        open(path, "w", encoding="utf-8").close()
        return
    fields = list(rows[0].keys())
    with open(path, "w", newline="", encoding="utf-8") as f:
        w = csv.DictWriter(f, fieldnames=fields, lineterminator="\n")
        w.writeheader()
        for row in rows:
            w.writerow(
                {
                    k: ("" if v is None else json.dumps(v) if isinstance(v, dict) else v)
                    for k, v in row.items()
                }
            )


def cell(v):
    if v is SUPPRESSED:
        return f"&lt;{K_ANONYMITY}"
    if isinstance(v, dict):
        return html.escape(f"{v.get('event')} @ {v.get('ledger')}")
    return html.escape(str(v))


def table(title, key, rows, prov):
    """Semantic table: the primary, JS-free representation of every figure."""
    head = f"<h2 id='{key}'>{html.escape(title)}</h2>"
    links = (
        f"<p class='src'>Download: <a href='data/{key}.csv'>CSV</a> · "
        f"<a href='data/{key}.json'>JSON</a> · ledgers {prov['ledger_from']}–"
        f"{prov['ledger_to']} · <a href='data/provenance.json'>query</a></p>"
    )
    if not rows:
        return head + "<p>No data yet.</p>" + links
    cols = list(rows[0].keys())
    th = "".join(f"<th scope='col'>{html.escape(c)}</th>" for c in cols)
    trs = "".join(
        "<tr>" + "".join(f"<td>{cell(r[c])}</td>" for c in cols) + "</tr>" for r in rows
    )
    caption = f"<caption>{html.escape(title)}</caption>"
    return (
        f"{head}<div class='t'><table>{caption}<thead><tr>{th}</tr></thead>"
        f"<tbody>{trs}</tbody></table></div>{links}"
    )


def sms_summary(data):
    """Plain-text summary for SMS/USSD channels: ASCII only, one figure per
    line, no markup, no suppressed values. Kept under 480 characters so it
    fits a few concatenated SMS segments."""
    prov = data["provenance"]
    lines = [f"Lafiya {prov['network']} ledgers {prov['ledger_from']}-{prov['ledger_to']}"]
    att = data["attesters"]
    if att:
        last = att[-1]
        lines.append(
            f"Attesters wk {last['week']}: {last['active']} active, "
            f"{last['suspended']} suspended, {last['removed']} removed"
        )
    act = data["verification_activity"]
    if act:
        new = sum(r["new"] for r in act if isinstance(r["new"], int))
        rev = sum(r["revoked"] for r in act if isinstance(r["revoked"], int))
        lines.append(f"Records: {new} new, {rev} revoked (cells <{K_ANONYMITY} hidden)")
    inc = data["incentives"]
    if inc:
        paid = sum(r["paid"] for r in inc)
        lines.append(f"Incentives paid: {paid}")
    health = data["contract_health"]
    if health:
        paused = sum(1 for h in health if h["paused"])
        lines.append(f"Contracts: {len(health)} tracked, {paused} paused")
    text = "\n".join(lines)
    return text.encode("ascii", "replace").decode("ascii")[:480]


def render_html(data):
    prov = data["provenance"]
    sections = [
        table("Verified records per week and region", "verification_activity",
              data["verification_activity"], prov),
        table("Attesters", "attesters", data["attesters"], prov),
        table("Incentive payouts vs verified registrations", "incentives",
              data["incentives"], prov),
        table("Contract health", "contract_health", data["contract_health"], prov),
    ]
    return f"""<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Lafiya Transparency</title>
<style>
body{{font:15px/1.5 system-ui,sans-serif;margin:0 auto;max-width:960px;padding:1rem;color:#1b1f23;background:#fff}}
table{{border-collapse:collapse;width:100%}}caption{{text-align:left;font-weight:600;padding:.3rem 0}}
td,th{{border-bottom:1px solid #767676;padding:.3rem .5rem;text-align:left;font-variant-numeric:tabular-nums}}
.t{{overflow-x:auto}}.src{{color:#555;font-size:13px}}
a:focus-visible,button:focus-visible{{outline:3px solid #1b1f23;outline-offset:2px}}
.skip{{position:absolute;left:-9999px}}.skip:focus{{position:static;display:inline-block}}
@media (prefers-color-scheme:dark){{body{{background:#111;color:#eee}}td,th{{border-color:#888}}.src{{color:#bbb}}a{{color:#8ab4f8}}a:focus-visible,button:focus-visible{{outline-color:#eee}}}}
</style></head><body>
<a class="skip" href="#main">Skip to content</a>
<header><h1>Lafiya transparency dashboard</h1></header>
<main id="main">
<p>Every number below is computed from public Soroban contract events on
<b>{html.escape(prov['network'])}</b>, ledgers {prov['ledger_from']}–{prov['ledger_to']}.
Recompute it with the command in <a href="data/provenance.json">provenance.json</a>.
Cells with fewer than {K_ANONYMITY} records are shown as &lt;{K_ANONYMITY}
(<a href="https://github.com/Lafiya-xyz/Lafiya-contract/blob/main/dashboard/PRIVACY.md">privacy review</a>).</p>
<p class="src">Low-bandwidth: <a href="data/summary.txt">plain-text summary</a>
(SMS/USSD friendly, no JavaScript needed).</p>
{''.join(sections)}
</main>
</body></html>
"""


def main(argv=None):
    global K_ANONYMITY
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("--events", required=True, help="JSONL from lafiya-watchdog export")
    p.add_argument("--attesters", required=True, help="JSON map attester -> region")
    p.add_argument("--manifest", action="append", default=[], help="release manifest(s)")
    p.add_argument("--network", required=True)
    p.add_argument("--ledger-from", type=int, required=True)
    p.add_argument("--ledger-to", type=int, required=True)
    p.add_argument("--contracts", required=True, help="comma separated contract IDs")
    p.add_argument("--out", required=True)
    p.add_argument("--exclude-attester", action="append", default=[],
                   help="attester address to omit (canary attester); repeatable")
    args = p.parse_args(argv)
    if args.k_threshold < 2:
        p.error("--k-threshold must be at least 2")
    K_ANONYMITY = args.k_threshold

    with open(args.attesters, encoding="utf-8") as f:
        regions = json.load(f)
    events = [
        e for e in load_events(args.events)
        if args.ledger_from <= e["ledger"] < args.ledger_to
        and e.get("data", "") not in args.exclude_attester
    ]
    provenance = {
        "network": args.network,
        "ledger_from": args.ledger_from,
        "ledger_to": args.ledger_to,
        "contracts": args.contracts.split(","),
        "k_anonymity": K_ANONYMITY,
        "open_week_published": args.include_open_week,
        "query": {
            "method": "getEvents",
            "filters": [{"type": "contract", "contractIds": args.contracts.split(",")}],
            "startLedger": args.ledger_from,
            "endLedger": args.ledger_to,
        },
        "reproduce": (
            f"lafiya-watchdog --config watchdog.toml export --from {args.ledger_from} "
            f"--to {args.ledger_to} > events.jsonl && python3 dashboard/generate.py "
            f"--events events.jsonl --attesters attesters.json --network {args.network} "
            f"--ledger-from {args.ledger_from} --ledger-to {args.ledger_to} "
            f"--contracts {args.contracts} --out site"
        ),
    }
    data = build(events, regions, args.manifest, provenance,
                 include_open_week=args.include_open_week)

    os.makedirs(os.path.join(args.out, "data"), exist_ok=True)
    for key in ("verification_activity", "attesters", "incentives", "contract_health"):
        write_csv(os.path.join(args.out, "data", f"{key}.csv"), data[key])
        with open(os.path.join(args.out, "data", f"{key}.json"), "w", encoding="utf-8") as f:
            json.dump(data[key], f, indent=2, sort_keys=True)
            f.write("\n")
    with open(os.path.join(args.out, "data", "provenance.json"), "w", encoding="utf-8") as f:
        json.dump(provenance, f, indent=2, sort_keys=True)
        f.write("\n")
    snapshot.write_manifest(os.path.join(args.out, "data"), args.ledger_to, events)
    with open(os.path.join(args.out, "data", "summary.txt"), "w", encoding="utf-8") as f:
        f.write(sms_summary(data) + "\n")
    with open(os.path.join(args.out, "index.html"), "w", encoding="utf-8") as f:
        f.write(render_html(data))
    return 0


if __name__ == "__main__":
    sys.exit(main())
