"""Apply owner exceptions only to the reviewed card, including both build manifests."""
import argparse
import hashlib
import json
from pathlib import Path
from scorecard import CARD, evaluate

APPROVED_CARD = "fbf5e67ec4e27b22c11aca595a1e9c9f16873c6850e94a589bb9bf9536e577c9"
FAILURE = {"absolute": "{profile} {workload} run {run} {metric}", "paired": "{profile}/{workload} {metric}",
           "all": "all rows {metric}"}

def check(card, base):
    failures = evaluate(card, base)
    entries = card.get("owner_exceptions", [])
    if entries and hashlib.sha256(json.dumps(card, sort_keys=True).encode()).hexdigest() != APPROVED_CARD:
        raise ValueError("Owner exceptions belong to a different card")
    for entry in entries if card != base else ():
        failure = FAILURE[entry["kind"]].format(**entry)
        if failure not in failures:
            raise ValueError(f"Stale exception for {failure}")
        failures.remove(failure)
        print(f"EXCEPTED (owner): {failure} · {entry['reason']}")
    if failures:
        raise SystemExit("Regressed metrics: " + ", ".join(sorted(failures)))

if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--base", type=Path)
    base = parser.parse_args().base
    check(json.loads(CARD.read_text()), json.loads(base.read_text()) if base else None)
