"""Compare two SpireMind builds on the archived live native-current panel."""

import argparse
from collections import Counter
import json
from pathlib import Path
import subprocess

from live_metrics import position


EXPECTED_BASELINE = Counter(ok=91, forced=3, blocked=21)
POLICY_FIELDS = ("legal_actions", "recommendations", "forced_action_id")


def read_panel(events, captures):
    files = {}
    for path in captures.glob("advisor-*.json"):
        key = tuple(map(int, path.stem.split("-")[2:]))
        if key in files:
            raise ValueError(f"Duplicate capture position {key}")
        files[key] = path
    panel = {}
    unidentifiable = 0
    for line in events.read_text(encoding="utf-8-sig").splitlines():
        event = json.loads(line)
        if (
            event.get("context") != "combat"
            or event.get("observation") != "native-current-v1"
            or event["status"] not in EXPECTED_BASELINE
        ):
            continue
        if not event.get("observation_id"):
            unidentifiable += 1
            continue
        panel.setdefault(event["observation_id"], event)
    if unidentifiable:
        raise ValueError(f"{unidentifiable} combat observations have no fingerprint")
    if Counter(e["status"] for e in panel.values()) != EXPECTED_BASELINE:
        raise ValueError("The archive does not reproduce the frozen 115-position cohort")
    return panel, [files[position(event)] for event in panel.values()]


def replay(binary, files):
    result = subprocess.run(
        [str(binary.resolve()), "replay", *(str(path) for path in files)],
        capture_output=True,
        encoding="utf-8",
    )
    if result.returncode not in (0, 1) or not result.stdout.strip():
        raise ValueError(f"Replay failed with status {result.returncode}")
    return json.loads(result.stdout)["observations"]


def same_policy(left, right):
    return all(left.get(field) == right.get(field) for field in POLICY_FIELDS)


def compare(panel, before, after):
    unchanged = 0
    changed = []
    recovered = []
    remaining = Counter()
    for (fingerprint, live), baseline, candidate in zip(panel.items(), before, after, strict=True):
        if any(
            result["observation_id"] != fingerprint
            or result["context"] != "combat"
            or result["observation"] != "native-current-v1"
            or result["model"] != live["model"]
            for result in (baseline, candidate)
        ):
            raise ValueError("Replay observation, profile or model differs from the archive")
        if baseline["status"] != live["status"] or not same_policy(baseline, live):
            raise ValueError(f"Baseline replay differs from live position {position(live)}")
        if baseline["status"] == "blocked":
            if baseline["error"] != live["error"]:
                raise ValueError(f"Baseline blocker differs from live position {position(live)}")
            if candidate["status"] == "blocked":
                remaining[candidate["error"]["code"]] += 1
            else:
                recovered.append(live["position"]["state_id"])
        elif baseline["status"] != candidate["status"] or not same_policy(baseline, candidate):
            changed.append(live["position"]["state_id"])
        else:
            unchanged += 1
    covered = sum(row["status"] in ("ok", "forced") for row in after)
    return {
        "source": "offline_replay_of_sanitized_live_captures",
        "denominator": len(panel),
        "before": dict(EXPECTED_BASELINE),
        "after": dict(Counter(row["status"] for row in after)),
        "coverage_after_pct": round(100 * covered / len(panel), 3),
        "unchanged_previously_admitted": unchanged,
        "changed_previously_admitted_states": changed,
        "recovered_states": recovered,
        "remaining_blockers": dict(remaining),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("events", type=Path, help="The frozen review JSONL")
    parser.add_argument("captures", type=Path, help="Directory of local sanitized observations")
    parser.add_argument("baseline", type=Path, help="The original iteration-8 executable")
    parser.add_argument("candidate", type=Path, help="The corrected executable")
    args = parser.parse_args()
    try:
        panel, files = read_panel(args.events, args.captures)
        report = compare(panel, replay(args.baseline, files), replay(args.candidate, files))
    except (KeyError, OSError, ValueError) as error:
        parser.exit(2, f"Panel comparison failed: {error}\n")
    print(json.dumps(report, indent=2))
    return bool(report["changed_previously_admitted_states"])


if __name__ == "__main__":
    raise SystemExit(main())
