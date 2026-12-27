"""Bounded SM-07 timing study. Requires a local Defect A6 capture directory."""
import argparse
from collections import Counter
import json
from pathlib import Path
import subprocess
from summarize_hybrid import quantiles

# Twelve equally spaced ordinal samples among 222 snapshots with top policy < 0.7.
IDS = (12, 535, 604, 695, 735, 798, 897, 929, 979, 1026, 1052, 1079)


def measure(exe, captures):
    def replay(ids, budget):
        cmd = [exe, "plan-hybrid", "--budget-ms", str(budget)]
        for idx in ids:
            path, = captures.glob(f"*-{idx}.json")
            cmd.extend(["--capture", path])
        return json.loads(subprocess.check_output(cmd))["results"]
    out = {}
    baseline = {}
    for budget in (100, 250, 500, 1000):
        rows = [replay([i], budget)[0] for i in IDS]
        for r in rows:
            if baseline.setdefault(r["state"], r["baseline"]) != r["baseline"]:
                raise ValueError("baseline changed")
        out[budget] = {
            "reason": Counter(r["error"]["code"] if r["error"] else r["pick"]["reason"] for r in rows),
            "baseline_ms": quantiles([1000*r["baseline_ms"] for r in rows]),
            "search_ms": quantiles([1000*r["search_ms"] for r in rows])}
    old, new = replay(IDS[:2], 500)
    if not old.get("superseded") or old["pick"] or old.get("action") or new.get("superseded"):
        raise ValueError("stale worker result")
    return out


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("exe", type=Path)
    p.add_argument("captures", type=Path)
    args = p.parse_args()
    print(json.dumps(measure(args.exe.resolve(), args.captures), indent=2))
