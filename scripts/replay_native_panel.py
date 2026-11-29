"""Compare two SpireMind builds on the archived live native-current panel."""

import argparse
from collections import Counter
import json
from pathlib import Path
import subprocess

from live_metrics import position


COHORTS = {
    "terminal": (Counter(ok=91, forced=3, blocked=21), set()),
    "hud": (Counter(ok=78, forced=3, blocked=68), {369, 510}),
}
POLICY_FIELDS = ("legal_actions", "recommendations", "forced_action_id")


def read_panel(events, captures, expected, expected_missing):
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
            or event["status"] not in expected
        ):
            continue
        if not event.get("observation_id"):
            unidentifiable += 1
            continue
        panel.setdefault(event["observation_id"], event)
    if unidentifiable:
        raise ValueError(f"{unidentifiable} combat observations have no fingerprint")
    if Counter(e["status"] for e in panel.values()) != expected:
        raise ValueError("The archive does not reproduce the selected frozen cohort")
    missing = [e for e in panel.values() if position(e) not in files]
    if {position(e)[1] for e in missing} != expected_missing or any(
        e.get("error", {}).get("code") != "native_current_unsettled" for e in missing
    ):
        raise ValueError("The capture inventory differs from the reviewed cohort")
    replayable = {key: e for key, e in panel.items() if position(e) in files}
    return replayable, [files[position(e)] for e in replayable.values()], missing


def replay(binary, files):
    observations = []
    for i in range(0, len(files), 48):
        result = subprocess.run(
            [str(binary.resolve()), "replay", *(str(path) for path in files[i:i + 48])],
            capture_output=True,
            encoding="utf-8",
        )
        if result.returncode not in (0, 1) or not result.stdout.strip():
            raise ValueError(f"Replay failed with status {result.returncode}")
        observations.extend(json.loads(result.stdout)["observations"])
    return observations


def same_policy(left, right):
    return all(left.get(field) == right.get(field) for field in POLICY_FIELDS)


def compare(panel, before, after, expected, missing, reference_corrected):
    unchanged = 0
    changed = []
    recovered = []
    recovered_by_reason = Counter()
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
        if (live["status"] != "blocked" or not reference_corrected) and (
            baseline["status"] != live["status"] or not same_policy(baseline, live)
        ):
            raise ValueError(f"Baseline replay differs from live position {position(live)}")
        if baseline["status"] == "blocked":
            if baseline["error"] != live["error"]:
                raise ValueError(f"Baseline blocker differs from live position {position(live)}")
            if candidate["status"] == "blocked":
                remaining[candidate["error"]["code"]] += 1
            else:
                recovered.append(live["position"]["state_id"])
                recovered_by_reason[live["error"]["code"]] += 1
        elif baseline["status"] != candidate["status"] or not same_policy(baseline, candidate):
            changed.append(live["position"]["state_id"])
        else:
            unchanged += 1
    covered = sum(row["status"] in ("ok", "forced") for row in after)
    denominator = sum(expected.values())
    outcomes = Counter(row["status"] for row in after)
    return {
        "source": "offline_replay_of_sanitized_live_captures",
        "denominator": denominator,
        "replayed": len(panel),
        "not_replayable_states": [position(e)[1] for e in missing],
        "historical_live": dict(expected),
        "before": dict(Counter(row["status"] for row in before)),
        "after": dict(outcomes),
        "coverage_after_pct": round(100 * covered / denominator, 3),
        "unchanged_previously_admitted": unchanged,
        "changed_previously_admitted_states": changed,
        "recovered_states": recovered,
        "recovered_by_reason": dict(recovered_by_reason),
        "remaining_blockers": dict(remaining),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("events", type=Path, help="The frozen review JSONL")
    parser.add_argument("captures", type=Path, help="Directory of local sanitized observations")
    parser.add_argument("baseline", type=Path, help="The original iteration-8 executable")
    parser.add_argument("candidate", type=Path, help="The corrected executable")
    parser.add_argument("--cohort", choices=COHORTS, default="terminal")
    parser.add_argument("--reference-corrected", action="store_true",
                        help="Use the 115-position reference after the previous recovery")
    args = parser.parse_args()
    if args.reference_corrected and args.cohort != "terminal":
        parser.error("--reference-corrected applies only to the terminal cohort")
    try:
        expected, expected_missing = COHORTS[args.cohort]
        panel, files, missing = read_panel(args.events, args.captures, expected, expected_missing)
        before = replay(args.baseline, files)
        if args.reference_corrected and Counter(e["status"] for e in before) != Counter(ok=112, forced=3):
            raise ValueError("The corrected reference did not cover the 115-position panel")
        report = compare(panel, before, replay(args.candidate, files), expected,
                         missing, args.reference_corrected)
    except (KeyError, OSError, ValueError) as error:
        parser.exit(2, f"Panel comparison failed: {error}\n")
    print(json.dumps(report, indent=2))
    return bool(report["changed_previously_admitted_states"])


if __name__ == "__main__":
    raise SystemExit(main())
