#!/usr/bin/env python3
"""Fault-injecting Soroban RPC proxy and scenario runner (stdlib only).

  chaos.py run sandbox/chaos/scenarios.toml        # run every scenario
  chaos.py proxy --upstream URL --fault stale_tip  # standalone proxy

The proxy forwards JSON-RPC calls to --upstream and applies one fault per
scenario. Each scenario starts the proxy, runs `command` with `{rpc_url}`
substituted, and asserts on its exit code and output. Without --upstream the
runner uses a built-in stub RPC, so it needs no network. See README.md.
"""

import argparse
import http.server
import json
import subprocess
import sys
import threading
import time
import tomllib
import urllib.request

LATEST = 5000


def stub_result(method, params):
    if method == "getLatestLedger":
        return {"id": "stub", "protocolVersion": 23, "sequence": LATEST}
    if method == "getEvents":
        start = (params or {}).get("startLedger", LATEST - 3)
        return {"events": [{"ledger": l, "id": f"{l:010d}-0"} for l in range(start, LATEST + 1)],
                "latestLedger": LATEST}
    if method == "getHealth":
        return {"status": "healthy", "latestLedger": LATEST}
    return {}


# --- faults -----------------------------------------------------------------
# Each fault takes (request_json, upstream_response_bytes, opts) and returns
# (status, body_bytes), or raises ConnectionAbortedError to drop the socket.
# To add one: write a function, register it in FAULTS, add a scenario.

def latency(req, body, o):
    time.sleep(o.get("delay_ms", 1500) / 1000)
    return 200, body


def truncated_body(req, body, o):
    return 200, body[: max(1, len(body) // 2)]


def malformed_json(req, body, o):
    return 200, b"<html>502 Bad Gateway</html>"


def http_500(req, body, o):
    return 500, b'{"error":"internal"}'


def rate_limited(req, body, o):
    return 429, b'{"error":"rate limited"}'


def connection_drop(req, body, o):
    raise ConnectionAbortedError


def empty_result(req, body, o):
    return 200, json.dumps({"jsonrpc": "2.0", "id": req.get("id"), "result": {}}).encode()


def stale_tip(req, body, o):
    """getLatestLedger / latestLedger lag the real tip by `lag` ledgers."""
    doc = json.loads(body)
    r = doc.get("result") or {}
    for key in ("sequence", "latestLedger"):
        if key in r:
            r[key] -= o.get("lag", 100)
    return 200, json.dumps(doc).encode()


def ledger_gap(req, body, o):
    """getEvents silently omits every `every`-th ledger."""
    doc = json.loads(body)
    evs = (doc.get("result") or {}).get("events")
    if evs is not None:
        doc["result"]["events"] = [e for e in evs if e["ledger"] % o.get("every", 2)]
    return 200, json.dumps(doc).encode()


def clock_skew(req, body, o):
    """Shift every ledger close time field by `skew_s` seconds."""
    doc = json.loads(body)

    def shift(x):
        if isinstance(x, dict):
            for k, v in x.items():
                if k in ("ledgerClosedAt", "closedAt") and isinstance(v, str):
                    x[k] = f"skewed+{o.get('skew_s', 3600)}s:{v}"
                else:
                    shift(v)
        elif isinstance(x, list):
            for i in x:
                shift(i)
    shift(doc)
    return 200, json.dumps(doc).encode()


def lying_rpc(req, body, o):
    """Reports success with a fabricated, plausible-looking result."""
    return 200, json.dumps({"jsonrpc": "2.0", "id": req.get("id"),
                            "result": {"status": "SUCCESS", "hash": "00" * 32}}).encode()


# --- coordinated emergency stop ---------------------------------------------
# The four contracts that must pause together (ADR 0021). The stub RPC models
# each contract's `is_paused` flag per ledger so a scenario can assert that the
# pause lands in a single ledger with no partially-paused intermediate state.

EMERGENCY_STOP_CONTRACTS = (
    "attester-registry",
    "attestation-pool",
    "fee-vault",
    "dispute-arbiter",
)


def _pause_state(ledger, paused_at):
    """Per-contract is_paused flags as of `ledger` (None => never paused)."""
    paused = paused_at is not None and ledger >= paused_at
    return {c: paused for c in EMERGENCY_STOP_CONTRACTS}


def _emergency_stop_ledger(req, o):
    """Ledger at which the coordinated pause took effect, or None."""
    params = req.get("params") or {}
    if isinstance(params, dict):
        for key in ("pauseLedger", "pause_ledger", "ledger"):
            if key in params:
                return params[key]
    return o.get("pause_ledger")


def emergency_stop_state(req, body, o):
    """Answer is_paused queries from the modelled pause ledger.

    A correct `lafiya emergency-stop` pauses all four contracts in one ledger,
    so every contract reports the same flag for any given ledger. If the
    command pauses contracts in separate ledgers (or only some of them), the
    per-contract flags diverge and the scenario fails.
    """
    doc = json.loads(body)
    result = doc.get("result") or {}
    contract = result.get("contract") or (req.get("params") or {}).get("contract")
    ledger = result.get("ledger", LATEST)
    paused_at = _emergency_stop_ledger(req, o)
    state = _pause_state(ledger, paused_at)
    if contract in state:
        result["is_paused"] = state[contract]
    else:
        # Unknown contract: report the whole map so the runner can check it.
        result["is_paused"] = state
    doc["result"] = result
    return 200, json.dumps(doc).encode()


FAULTS = {f.__name__: f for f in (
    latency, truncated_body, malformed_json, http_500, rate_limited,
    connection_drop, empty_result, stale_tip, ledger_gap, clock_skew, lying_rpc,
    emergency_stop_state)}


class Proxy(http.server.ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, upstream, fault, opts=None):
        self.upstream, self.opts = upstream, opts or {}
        self.fault = FAULTS[fault] if fault else None
        super().__init__(("127.0.0.1", 0), Handler)

    @property
    def url(self):
        return f"http://127.0.0.1:{self.server_address[1]}"


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        req = json.loads(raw or b"{}")
        if self.server.upstream:
            r = urllib.request.Request(self.server.upstream, raw,
                                       {"Content-Type": "application/json"})
            body = urllib.request.urlopen(r, timeout=30).read()
        else:
            body = json.dumps({"jsonrpc": "2.0", "id": req.get("id"),
                               "result": stub_result(req.get("method"), req.get("params"))}).encode()
        status = 200
        try:
            if self.server.fault:
                status, body = self.server.fault(req, body, self.server.opts)
        except ConnectionAbortedError:
            self.connection.close()
            return
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def _check_emergency_stop(sc, out):
    """Assert every contract reports is_paused in the same ledger.

    The command is expected to print one JSON object per line (or a single
    JSON document) describing the pause result, e.g.
      {"ledger": 5000, "is_paused": {"attester-registry": true, ...}}
    A partial pause (some contracts false, or different ledgers) fails.
    """
    errs = []
    docs = []
    for line in out.splitlines():
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            docs.append(json.loads(line))
        except json.JSONDecodeError:
            continue
    if not docs:
        return ["emergency-stop produced no JSON result to verify is_paused"]
    ledgers = set()
    for doc in docs:
        if "ledger" in doc:
            ledgers.add(doc["ledger"])
        state = doc.get("is_paused")
        if isinstance(state, dict):
            for c in EMERGENCY_STOP_CONTRACTS:
                if state.get(c) is not True:
                    errs.append(f"{c} is_paused is {state.get(c)!r}, expected True")
        elif state is not True:
            errs.append(f"is_paused is {state!r}, expected True")
    if len(ledgers) > 1:
        errs.append(f"pause landed across multiple ledgers {sorted(ledgers)}; not atomic")
    return errs


def run_scenario(sc, upstream):
    proxy = Proxy(upstream, sc.get("fault"), sc.get("options"))
    threading.Thread(target=proxy.serve_forever, daemon=True).start()
    try:
        cmd = [a.replace("{rpc_url}", proxy.url) for a in sc["command"]]
        p = subprocess.run(cmd, capture_output=True, text=True, timeout=sc.get("timeout_s", 30))
        out = p.stdout + p.stderr
    except subprocess.TimeoutExpired:
        p, out = None, ""
    finally:
        proxy.shutdown()
    errs = []
    if p is None:
        errs.append("command timed out (tooling hung under fault)")
    else:
        if "expect_exit" in sc and p.returncode != sc["expect_exit"]:
            errs.append(f"exit {p.returncode}, expected {sc['expect_exit']}")
        for needle in sc.get("expect_output", []):
            if needle not in out:
                errs.append(f"output missing {needle!r}")
        if sc.get("assert_emergency_stop"):
            errs.extend(_check_emergency_stop(sc, out))
    return errs, out


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("run")
    r.add_argument("scenarios")
    r.add_argument("--upstream")
    x = sub.add_parser("proxy")
    x.add_argument("--upstream")
    x.add_argument("--fault", choices=sorted(FAULTS))
    args = ap.parse_args(argv)
    if args.cmd == "proxy":
        p = Proxy(args.upstream, args.fault)
        print(p.url, flush=True)
        p.serve_forever()
    with open(args.scenarios, "rb") as f:
        scenarios = tomllib.load(f)["scenario"]
    failed = 0
    for sc in scenarios:
        errs, out = run_scenario(sc, args.upstream)
        print(("FAIL " if errs else "ok   ") + sc["name"])
        for e in errs:
            print("     -", e)
        failed += bool(errs)
    return 1 if failed else 0


# Scenario list for the coordinated emergency stop (ADR 0021). Kept here so the
# runner can be pointed at it directly: `chaos.py run sandbox/chaos/emergency_stop.toml`.
EMERGENCY_STOP_SCENARIOS = [
    {
        "name": "emergency-stop-atomic",
        "fault": "emergency_stop_state",
        "options": {"pause_ledger": LATEST},
        "command": ["lafiya", "emergency-stop", "--rpc-url", "{rpc_url}", "--json"],
        "expect_exit": 0,
        "assert_emergency_stop": True,
    },
]


if __name__ == "__main__":
    sys.exit(main())
