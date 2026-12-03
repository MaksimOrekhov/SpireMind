"""Summarize Advisor JSONL and its sanitized captures. No game files are read."""

import argparse
from collections import Counter, defaultdict
import json
import math
from pathlib import Path


CONTEXTS = {"combat", "card_reward", "map"}


def latency(values):
    rows = sorted(values)
    if not rows:
        return {"count": 0, "p50_ms": None, "p95_ms": None, "max_ms": None}
    return {
        "count": len(rows),
        "p50_ms": round(rows[math.ceil(0.50 * len(rows)) - 1], 3),
        "p95_ms": round(rows[math.ceil(0.95 * len(rows)) - 1], 3),
        "max_ms": round(rows[-1], 3),
    }


def position(event):
    value = event.get("position") or {}
    if "session" in value and "state_id" in value:
        return value["session"], value["state_id"]
    return None


def load_captures(directory):
    result = {}
    for file in directory.glob("advisor-*.json"):
        _, _, session, state = file.stem.split("-")
        key = (int(session), int(state))
        if key in result:
            raise ValueError(f"Duplicate capture position {key}")
        result[key] = json.loads(file.read_text(encoding="utf-8"))
    return result


def decision_key(event, capture):
    context = event["context"]
    if context == "combat":
        return event["observation_id"]
    if capture is None:
        raise ValueError(f"Missing sanitized capture for {position(event)}")
    actions = [row["action"] for row in event["legal_actions"]]
    if context == "map":
        offered = sorted((row["row"], row["col"], row["room_type"]) for row in actions)
    else:
        offered = sorted(json.dumps({k: v for k, v in row.items() if k != "offer_index"}, sort_keys=True)
                         for row in actions)
    graph = capture["map"]
    graph_identity = [graph["boss"], graph["current"], graph["visited"], graph["nodes"]]
    return json.dumps([capture["act"], capture["floor"], graph_identity, offered], sort_keys=True)


def summarize(events, captures):
    totals = Counter(e["status"] for e in events)
    contexts = defaultdict(Counter)
    reasons = Counter()
    stale_reasons = Counter()
    observation_ids = defaultdict(Counter)
    decisions = defaultdict(set)
    scored_decisions = defaultdict(set)
    scored_observations = defaultdict(set)
    inferred = defaultdict(set)
    forwards = defaultdict(list)
    receive = defaultdict(list)
    distinct_forwards = defaultdict(list)
    distinct_receive = defaultdict(list)
    duplicate_forwards = defaultdict(list)
    duplicate_receive = defaultdict(list)
    published = {}
    longest = {}
    native_admitted = set()
    native_blocked = set()
    native_unfingerprintable = 0
    for event in events:
        status = event["status"]
        context = event.get("context")
        key = position(event)
        if context in CONTEXTS:
            contexts[context][status] += 1
        if status == "blocked":
            reasons[event["error"]["code"]] += 1
            if event.get("observation") == "native-current-v1":
                if "observation_id" in event:
                    native_blocked.add(event["observation_id"])
                else:
                    native_unfingerprintable += 1
        elif status == "stale":
            stale_reasons[event["reason"]] += 1
            published.pop(key, None)
        elif status in {"ok", "forced"}:
            published[key] = event["elapsed_ms"]
            observation_ids[context][event["observation_id"]] += 1
            decision = decision_key(event, captures.get(key))
            decisions[context].add(decision)
            if event.get("observation") == "native-current-v1":
                native_admitted.add(event["observation_id"])
            if event.get("reused"):
                contexts[context]["reused"] += 1
            if status == "ok":
                scored_decisions[context].add(decision)
                scored_observations[context].add(event["observation_id"])
                contexts[context]["inference" if "forward_ms" in event else "cached_ok"] += 1
                if "forward_ms" in event:
                    repeated = event["observation_id"] in inferred[context]
                    (duplicate_forwards if repeated else distinct_forwards)[context].append(event["forward_ms"])
                    (duplicate_receive if repeated else distinct_receive)[context].append(event["receive_to_result_ms"])
                    inferred[context].add(event["observation_id"])
                    forwards[context].append(event["forward_ms"])
                    receive[context].append(event["receive_to_result_ms"])
        elif status == "confirmed" and key in published:
            length = event["elapsed_ms"] - published[key]
            longest[key] = max(longest.get(key, 0), length)
    detail = {}
    for context in sorted(CONTEXTS):
        counts = contexts[context]
        fingerprints = observation_ids[context]
        detail[context] = {
            **counts,
            "unique_observations_ok_or_forced": len(fingerprints),
            "duplicate_observations_ok_or_forced": sum(fingerprints.values()) - len(fingerprints),
            "distinct_decisions_ok_or_forced": len(decisions[context]),
            "distinct_scored_decisions": len(scored_decisions[context]),
            "unique_scored_observations": len(scored_observations[context]),
            "duplicate_scored_observations": counts["ok"] - len(scored_observations[context]),
            "unique_published_inferences": len(inferred[context]),
            "receive_to_result": latency(receive[context]),
            "forward": latency(forwards[context]),
        }
    longest_position = max(longest, key=longest.get) if longest else None
    native_blocked_only = native_blocked - native_admitted
    native_total = len(native_admitted) + len(native_blocked_only)
    return {
        "events": dict(totals),
        "blocked_reasons": dict(reasons),
        "stale_reasons": dict(stale_reasons),
        "contexts": detail,
        "unique_scored_observations": sum(map(len, scored_observations.values())),
        "native_current_combat_coverage": {
            "admitted_unique": len(native_admitted),
            "blocked_unique": len(native_blocked_only),
            "admitted_and_blocked_unique": len(native_admitted & native_blocked),
            "blocked_without_fingerprint": native_unfingerprintable,
            "eligible_unique_fingerprinted": native_total,
            "coverage_fingerprinted_pct": round(100 * len(native_admitted) / native_total, 3)
            if native_total else None,
            "coverage_counting_unfingerprintable_as_distinct_pct":
                round(100 * len(native_admitted) / (native_total + native_unfingerprintable), 3)
                if native_total + native_unfingerprintable else None,
        },
        "receive_to_result": latency([v for ctx in receive.values() for v in ctx]),
        "forward": latency([v for ctx in forwards.values() for v in ctx]),
        "distinct_receive_to_result": latency([v for ctx in distinct_receive.values() for v in ctx]),
        "distinct_forward": latency([v for ctx in distinct_forwards.values() for v in ctx]),
        "duplicate_receive_to_result": latency([v for ctx in duplicate_receive.values() for v in ctx]),
        "duplicate_forward": latency([v for ctx in duplicate_forwards.values() for v in ctx]),
        "longest_confirmed_display": (
            {"session": longest_position[0], "state_id": longest_position[1],
             "elapsed_ms": longest[longest_position]} if longest_position else None
        ),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("events", type=Path, nargs="+")
    parser.add_argument("--captures", type=Path, required=True)
    parser.add_argument("--by-character", action="store_true",
                        help="Report each character and unattributed events separately")
    args = parser.parse_args()
    events = [
        json.loads(row)
        for file in args.events
        for row in file.read_text(encoding="utf-8-sig").splitlines()
        if row.strip()
    ]
    captures = load_captures(args.captures)
    if args.by_character:
        characters = {
            position(event): event["character"]
            for event in events
            if position(event) is not None and isinstance(event.get("character"), str)
        }
        groups = defaultdict(list)
        for event in events:
            groups[characters.get(position(event), "unattributed")].append(event)
        result = {}
        for character, group in sorted(groups.items()):
            result[character] = summarize(group, captures)
            result[character]["scored_checkpoints"] = dict(Counter(
                event["model"]["file"] for event in group
                if event["status"] == "ok" and "model" in event
            ))
    else:
        result = summarize(events, captures)
    print(json.dumps(result, indent=2))


if __name__ == "__main__":
    main()
