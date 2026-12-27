"""Summarize completed four-way SM-07 panels without treating frames as independent runs."""
import argparse
from itertools import product
from collections import Counter
import json
from math import ceil, comb, sqrt
from pathlib import Path
from statistics import mean


def quantiles(xs):
    a = sorted(xs)
    return [round(a[ceil(len(a)*q/100)-1]/1000, 3) for q in (50, 95, 99, 100)] if a else []


def wilson(k, n):
    z = 1.959963984540054
    middle = k + z*z/2
    delta = z*sqrt(k*(1-k/n) + z*z/4)
    return [round(100*(middle+i*delta)/(n+z*z), 2) for i in (-1, 1)]


def matched(a, b):
    wins = sum(x == "lost" and y == "won" for x, y in zip(a, b, strict=True))
    losses = sum(x == "won" and y == "lost" for x, y in zip(a, b, strict=True))
    n = wins + losses
    p = min(1., 2*sum(comb(n, i) for i in range(min(wins, losses)+1))/2**n)
    return dict(gained=wins, lost=losses, exact_p=p)


def hp_bootstrap(panel, arm):
    """Enumerate the paired campaign bootstrap exactly for this five-seed panel."""
    if len(panel) > 6:
        return None
    d = [p["runs"][arm]["hp"] - p["runs"][0]["hp"] for p in panel]
    ordered = sorted(mean(x) for x in product(d, repeat=len(d)))
    return [mean(d), ordered[ceil(.025*len(ordered))-1], ordered[ceil(.975*len(ordered))-1]]


def compare(change):
    pair = change["paired"]
    a, b = pair["a"], pair["alt"]
    if "error" in a or "error" in b:
        return "error"
    if a["outcome"] != b["outcome"]:
        return "rescue" if b["outcome"] == "won" else "death"
    if a["outcome"] != "won":
        return "both_lost"
    # HP and consumables are a partial order, not a weighted score.
    dh, dp = b["hp"]-a["hp"], a["drinks"]-b["drinks"]
    if dh*dp < 0:
        return "tradeoff"
    return "better" if dh+dp > 0 else "worse" if dh+dp < 0 else "even"


def counters(rows, key):
    result = Counter()
    for r in rows:
        result.update(r["stats"][key])
    return result


def summarize(panel, field):
    groups = ([p["runs"] for p in panel] if field == "runs"
              else [m["results"] for p in panel for m in p["fights"]])
    for group in groups:
        if [r["arm"] for r in group] != list("ABCD"):
            raise ValueError("unpaired arm")
    output = {}
    baseline = [r[0]["outcome"] for r in groups]
    for i, arm in enumerate("ABCD"):
        rows = [group[i] for group in groups]
        stats = [r["stats"] for r in rows]
        choices = [c for s in stats for c in s["changes"]]
        audit = [c for c in choices if c.get("paired")]
        times = [us for s in stats for us in s["latency_us"]]
        outcomes = [r["outcome"] for r in rows]
        k = outcomes.count("won")
        decisions = sum(s["decisions"] for s in stats)
        def avg(values):
            values = list(values)
            return round(mean(values), 3) if values else None
        output[arm] = dict(wins=k, n=len(rows), interval=wilson(k, len(rows)),
            paired=matched(baseline, outcomes),
            paired_end_hp=hp_bootstrap(panel, i) if field == "runs" else None,
            hp=avg(r["hp"] for r in rows),
            loss=avg(s["lost"] for s in stats), healing=avg(s["gains"] for s in stats),
            drinks=avg(s["drinks"] for s in stats),
            turns_to_win=avg(r["round"] for r in rows if "round" in r and r["outcome"] == "won"),
            floor=avg(r["floor"] for r in rows if "floor" in r),
            changes=len(choices), decisions=decisions, native=len(times),
            pct=round(100*len(choices)/len(times), 3) if times else None,
            latency_ms=quantiles(times), calls=sum(s["calls"] for s in stats),
            reasons=counters(rows, "reasons"), blocked=counters(rows,"blocked"),
            changes_by_reason=Counter(c["reason"] for c in choices),
            uncertain=sum(s["uncertain"] for s in stats),
            changed_uncertain=sum(c["policy"] < .7 for c in choices),
            audited=Counter(compare(c) for c in audit),
            extra_same_turn_wins=sum(m["alt"].get("outcome") == "won" and
                m["alt"]["end_turns"] == 0 and
                (m["a"].get("end_turns",0) > 0 or m["a"].get("outcome") == "lost")
                for m in (c["paired"] for c in audit)))
    return output


def report(panel):
    if not panel or len({p["config"]["seed"] for p in panel}) != len(panel):
        raise ValueError("missing or duplicate seed")
    if any(not p["complete"] for p in panel):
        raise ValueError("incomplete campaign: report errors before computing paired results")
    return dict(runs=summarize(panel, "runs"), fights=summarize(panel, "fights"),
                tiers=Counter(x["tier"] for p in panel for x in p["fights"]))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    args = parser.parse_args()
    print(json.dumps(report([json.loads(f.read_bytes()) for f in sorted(args.directory.glob("*.json"))]),
                     indent=2))
