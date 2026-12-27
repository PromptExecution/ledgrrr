#!/usr/bin/env python3
"""Proves the spending audit end to end against the real ledgerr-mcp-server, over stdio.

    just mvp-check
    just mvp-check --feed export.csv --register register.toml --kpis kpis.toml --as-of 2026-12-27

The second form also prints the status page of your own files. Everything is written to a temporary
directory. Exit 1 if any requirement fails.
"""

import argparse
import csv
import datetime
import json
import os
import shutil
import subprocess
import sys
import tempfile
import tomllib
from decimal import Decimal
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
FIXTURES = ROOT / "crates/ledgerr-spend/tests/fixtures"
SELF_REGISTER = ROOT / "crates/ledgerr-crypto-audit/self/register.toml"
MONTH = FIXTURES / "azure-2026-12.csv"
AS_OF = "2026-12-27"
EVENT_TEST = "a_month_is_replaced_not_added_and_status_changes_fire_once"


class ToolError(Exception):
    pass


class Server:
    """The real binary, with nothing of the caller's environment or files."""

    def __init__(self, home):
        self.home = Path(home)
        self.audit = self.home / "audit"
        self.audit.mkdir(exist_ok=True)
        manifest = f"[session]\nworkbook_path = {json.dumps(str(self.home / 'ledger.xlsx'))}\n"
        self.process = subprocess.Popen(
            [BIN / "ledgerr-mcp-server"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            cwd=self.home,
            env={
                "PATH": os.environ.get("PATH", ""),
                "HOME": str(self.home),
                "LEDGRRR_AUDIT_DIR": str(self.audit),
                "LEDGERR_MCP_MANIFEST": manifest + "active_year = 2026\n\n[accounts]\n",
            },
        )
        self.id = 0
        self.request("initialize", {})
        self.send({"method": "notifications/initialized"})
        tools = {tool["name"]: tool for tool in self.request("tools/list", {})["tools"]}
        actions = tools["ledgerr_focus"]["inputSchema"]["properties"]["action"]["enum"]
        if not {"ingest_focus_feed", "record_usage", "spend_status", "kpi_history"} <= set(actions):
            raise RuntimeError(f"tools/list offers only {actions}")

    def __enter__(self):
        return self

    def __exit__(self, *_):
        self.process.stdin.close()
        try:
            self.process.wait(10)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait()
        self.process.stdout.close()

    def send(self, message):
        self.process.stdin.write(json.dumps({"jsonrpc": "2.0", **message}) + "\n")
        self.process.stdin.flush()

    def request(self, method, params):
        self.id += 1
        self.send({"id": self.id, "method": method, "params": params})
        for line in self.process.stdout:
            reply = json.loads(line)
            if reply.get("id") == self.id:
                return reply["result"]
        raise RuntimeError("the server closed its output")

    def focus(self, action, **arguments):
        result = self.request(
            "tools/call", {"name": "ledgerr_focus", "arguments": {"action": action, **arguments}}
        )
        text = result["content"][0]["text"]
        if result["isError"]:
            raise ToolError(json.loads(text)["message"])
        return json.loads(text)

    def put(self, path):
        """Copies an input below the audit directory, the only place the server reads."""
        inputs = self.audit / "inputs"
        inputs.mkdir(exist_ok=True)
        name = f"{len(list(inputs.iterdir()))}-{Path(path).name}"
        shutil.copyfile(path, inputs / name)
        return f"inputs/{name}"

    def ingest(self, *feeds, format="azure_csv", **arguments):
        feeds = [self.put(f) for f in feeds]
        return self.focus("ingest_focus_feed", feeds=feeds, format=format, **arguments)

    def status(self, register="register.toml", **arguments):
        arguments = {"kpis": self.put(FIXTURES / "kpis.toml"), "group_by": "kpi", **arguments}
        return self.focus(
            "spend_status", register=self.put(FIXTURES / register), as_of=AS_OF, **arguments
        )


def csv_total(path):
    """The bill, summed here and not by ledgrrr."""
    with open(path, newline="", encoding="utf-8-sig") as file:
        return sum(Decimal(row["BilledCost"]) for row in csv.DictReader(file))


def billed(report, currency="AUD"):
    return sum(Decimal(c["billed"]) for c in report["currencies"] if c["currency"] == currency)


def kpi(report, name="ledgrrr-pqc"):
    return next(k["status"] for k in report["kpis"] if k["id"] == name)


def reads_azure(home):
    with Server(home) as server:
        summary = server.ingest(MONTH)
        total = billed(server.status())
        try:
            server.ingest(FIXTURES / "azure-bad-cost.csv")
            error = "accepted"
        except ToolError as e:
            error = str(e)
        kept = billed(server.status())
    # The bad row starts on line 5; a quoted line break above it makes it the fourth row.
    ok = total == csv_total(MONTH) == kept and "line 5" in error
    return ok, f"{summary['rows']} rows, {total} AUD; bad file: {error}"


def never_double_counts(home):
    corrected = FIXTURES / "azure-2026-12-corrected.csv"
    with Server(home) as server:
        totals = []
        for feed in (MONTH, MONTH, corrected):
            server.ingest(feed, allow_loss=feed == corrected)
            totals.append(billed(server.status()))
        # The rest of the month is missing from this file, so it must not take over unasked.
        server.ingest(MONTH)
        try:
            server.ingest(FIXTURES / "azure-2026-12-part1.csv")
            refused = False
        except ToolError as e:
            refused = "would lose stored charges" in str(e)
    ok = totals == [csv_total(MONTH), csv_total(MONTH), csv_total(corrected)]
    figures = ", ".join(f"{t} AUD" for t in totals)
    return ok and refused, (
        f"import, again, corrected: {figures}; half a month {'refused' if refused else 'ACCEPTED'}"
    )


def rules_on_signing(home):
    with Server(home) as server:
        server.ingest(MONTH)
        rulings = {}
        for register in ("register.toml", "register-post-quantum.toml"):
            asset = server.status(register)["assets"][0]
            detail = asset["reasons"][0]["detail"] if asset["reasons"] else ""
            rulings[register] = (asset["verdict"], detail)
        empty = server.status("register-empty.toml")
    services = [s["service"] for s in empty["unassessed_services"]]
    compliant = sum(Decimal(c["by_verdict"].get("compliant", 0)) for c in empty["currencies"])
    ok = (
        rulings["register.toml"][0] == "non_compliant"
        and rulings["register.toml"][1] != ""
        and rulings["register-post-quantum.toml"][0] == "compliant"
        and "Trusted Signing" in services
        and compliant == 0
    )
    today, future = rulings["register.toml"], rulings["register-post-quantum.toml"]
    unlisted = "unassessed" if "Trusted Signing" in services else "not unassessed"
    return ok, f"RSA entry: {today[0]} ({today[1]}); ML-DSA entry: {future[0]}; no entry: {unlisted}"


def totals_add_up(home):
    other = FIXTURES / "other-provider.jsonl"
    with Server(home) as server:
        server.ingest(MONTH)
        server.ingest(other, format="focus_jsonl")
        report = server.status(kpis=None)  # The fixture's KPIs are for AUD alone.
    usd = sum(Decimal(json.loads(line)["BilledCost"]) for line in other.read_text().splitlines())
    bill = {"AUD": csv_total(MONTH), "USD": usd}
    by_tag = {}
    for total in report["totals"]:
        by_tag.setdefault(total["currency"], []).append(Decimal(total["billed"]))
    ok = {c: sum(parts) for c, parts in by_tag.items()} == bill
    parts = (f"{' + '.join(map(str, p))} = {bill.get(c)} {c}" for c, p in sorted(by_tag.items()))
    return ok, "; ".join(parts)


def kpi_survives_restart(home):
    with Server(home) as server:
        empty = kpi(server.status())
        server.ingest(MONTH)
        missed = kpi(server.status())
    with Server(home) as server:
        before = [k["status"] for k in server.focus("kpi_history", id="ledgrrr-pqc")["history"]]
        met = kpi(server.status("register-post-quantum.toml"))
        after = [k["status"] for k in server.focus("kpi_history", id="ledgrrr-pqc")["history"]]
    ok = (empty, missed, met) == ("no_data", "missed", "met")
    ok = ok and before == [empty, missed] and after == [empty, missed, met]
    return ok, f"history after restart {before}, then {after}"


def hears_change_once(home):
    with Server(home) as server:
        server.ingest(MONTH)
        first = [c["kpi"] for c in server.status()["changed"]]
        second = server.status()["changed"]
    # The stdio server does not send project events to its client, so the event itself is checked
    # in-process by the integration test.
    test = subprocess.run(
        ["cargo", "test", "-q", "-p", "ledgerr-mcp", "--test", "spend_status_tool"]
        + ["--", "--exact", EVENT_TEST],
        cwd=ROOT,
        capture_output=True,
        text=True,
    )
    passed = test.returncode == 0 and "1 passed" in test.stdout
    ok = "ledgrrr-pqc" in first and second == [] and passed
    return ok, (
        f"server: `changed` lists {len(first)} KPIs, then {len(second)}; "
        f"subscriber event: in-process Rust test {'passed' if passed else 'FAILED'}, "
        "not visible over stdio"
    )


def records_own_usage(home):
    record = json.loads((FIXTURES / "record.json").read_text())
    credit = {
        **record,
        "record_id": "example-credit",
        "billed_cost": "-0.50",
        "charge_category": "Credit",
    }
    with Server(home) as server:
        outcomes = [server.focus("record_usage", **r)["outcome"] for r in (record, record, credit)]
        report = server.status()
        stored = [json.loads(s) for s in (server.audit / "records.jsonl").read_text().splitlines()]
    row = next(r for r in stored if Decimal(r["BilledCost"]) > 0)
    total = billed(report, record["currency"])
    ok = (
        outcomes == ["added", "unchanged", "added"]
        and total == Decimal("1.00")
        and Decimal(row["ConsumedQuantity"]) == Decimal(record["quantity"])
        and row["ConsumedUnit"] == record["unit"]
        and row["Tags"] == record["tags"]
        and datetime.datetime.fromisoformat(row["ChargePeriodStart"])
        == datetime.datetime.fromisoformat(record["period_start"])
        and report["totals"][0]["value"] == "ledgrrr"
    )
    return ok, (
        f"{'/'.join(outcomes)}; {row['ConsumedQuantity']} {row['ConsumedUnit']} from "
        f"{row['ChargePeriodStart']}; 1.50 - 0.50 = {total} {record['currency']}"
    )


def judges_itself(home):
    expected = [a["id"] for a in tomllib.loads(SELF_REGISTER.read_text())["asset"]]
    with Server(home) as server:
        (server.audit / "empty.jsonl").touch()  # The components are not spending.
        report = server.focus(
            "audit_crypto", feed="empty.jsonl", register=server.put(SELF_REGISTER), as_of=AS_OF
        )
    verdicts = {asset["id"]: asset["verdict"] for asset in report["assets"]}
    known = {"compliant", "non_compliant", "not_applicable", "unassessed"}
    ok = list(verdicts) == expected and set(verdicts.values()) <= known
    clean = set(verdicts.values()) <= {"compliant", "not_applicable"}
    listed = ", ".join(f"{name} {verdict}" for name, verdict in verdicts.items())
    meets = "meets" if clean else "does NOT meet"
    return ok, f"ledgrrr {meets} its own policy: {listed}"


CHECKS = [
    ("reads an Azure FOCUS export and rejects a bad row by line", reads_azure),
    ("re-importing or correcting a month never double counts", never_double_counts),
    ("rules on the Trusted Signing charge, unassessed without an entry", rules_on_signing),
    ("totals by tag add up to the bill per currency", totals_add_up),
    ("a KPI by tag reports its status and keeps its history over a restart", kpi_survives_restart),
    ("a subscriber hears a status change once", hears_change_once),
    ("our own products record usage, tags and credits", records_own_usage),
    ("ledgrrr gets a verdict for every asset of its own", judges_itself),
]


def print_own_status(args):
    with tempfile.TemporaryDirectory(prefix="ledgrrr-mvp-") as home:
        with Server(home) as server:
            server.ingest(*args.feed, format=args.format)
        command = [BIN / "ledgrrr-billing", "status", "--dir", Path(home) / "audit"]
        command += ["--register", args.register, "--as-of", args.as_of, "--group-by", "kpi"]
        if args.kpis:
            command += ["--kpis", args.kpis]
        print("\n" + subprocess.run(command, check=True, capture_output=True, text=True).stdout)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--feed", nargs="+", metavar="FILE", help="every file of one export")
    parser.add_argument("--format", choices=["azure_csv", "focus_jsonl"], default="azure_csv")
    parser.add_argument("--register", metavar="FILE")
    parser.add_argument("--kpis", metavar="FILE")
    parser.add_argument("--as-of", default=datetime.date.today().isoformat(), metavar="DATE")
    args = parser.parse_args()
    if bool(args.feed) != bool(args.register):
        parser.error("--feed and --register go together")

    build = ["cargo", "build", "-q", "-p", "ledgerr-mcp", "--bin", "ledgerr-mcp-server"]
    build += ["-p", "ledgerr-spend", "--bin", "ledgrrr-billing"]
    built = subprocess.run(build, cwd=ROOT, stderr=subprocess.PIPE, text=True)
    if built.returncode:
        sys.exit(built.stderr)

    failed = 0
    for number, (text, check) in enumerate(CHECKS, 1):
        with tempfile.TemporaryDirectory(prefix="ledgrrr-mvp-") as home:
            try:
                ok, measured = check(home)
            except Exception as e:  # A crash is a failed requirement, not the end of the run.
                ok, measured = False, f"{type(e).__name__}: {e}"
        failed += not ok
        print(f"{'PASS' if ok else 'FAIL'} {number}. {text} ({measured})", flush=True)

    if args.feed:
        try:
            print_own_status(args)
        except (ToolError, OSError, subprocess.CalledProcessError) as e:
            sys.exit(f"your files: {getattr(e, 'stderr', None) or e}")
    return 1 if failed else 0


BIN = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")) / "debug"

if __name__ == "__main__":
    sys.exit(main())
