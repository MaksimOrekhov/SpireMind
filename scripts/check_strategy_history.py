"""Read local run history, pass only projected end decks to the offline CLI."""
import argparse
from collections import Counter
import json
from pathlib import Path
import subprocess
import tempfile


def card(c):
    row = dict(id=c["id"].removeprefix("CARD."),
               upgrade_level=c.get("current_upgrade_level", 0))
    if e := c.get("enchantment"):
        row.update(enchantment=e["id"].removeprefix("ENCHANTMENT."),
                   enchantment_amount=e["amount"])
    return row


def project(run):
    if (run["build_id"] != "v0.111.1" or run["game_mode"] != "standard" or
            len(run["players"]) != 1 or run.get("modifiers")):
        return None
    p = run["players"][0]
    act, nodes = max((i, nodes) for i, nodes in enumerate(run["map_point_history"], 1)
                     if nodes)
    stats = nodes[-1]["player_stats"][0]
    return dict(act=act, run_state=dict(
        character=p["character"].removeprefix("CHARACTER."),
        master_deck=[card(c) for c in p["deck"]],
        relics=[dict(id=r["id"].removeprefix("RELIC.")) for r in p["relics"]],
        hp=stats["current_hp"], max_hp=stats["max_hp"], gold=stats["current_gold"]))


def check(board, report):
    deck = board["run_state"]["master_deck"]
    facts = report["facts"]
    sources = facts["sources"].values()
    links = report["interactions"]
    return (board["act"] == report["act"] and
            board["run_state"]["character"].upper() == report["character"].upper() and
            len(deck) == facts["size"] == len(report["cards"]) and
            sum(c["upgrade_level"] for c in deck) == facts["upgraded"] and
            sum(facts["energy_curve"].values()) + facts["x_cost"] +
            facts["other_cost"] == len(deck) and
            all(0 <= i < len(deck) for indexes in sources for i in indexes) and
            all(0 <= link["source_index"] < len(deck) and
                (link["relic"] or (0 <= link["payoff_index"] < len(deck) and
                                   link["source_index"] != link["payoff_index"]))
                for link in links) and
            len(report["heuristics"]) <= 3)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe", type=Path)
    parser.add_argument("history", type=Path)
    args = parser.parse_args()
    passed, failed, links = Counter(), Counter(), Counter()
    with tempfile.TemporaryDirectory() as work:
        source = Path(work) / "deck.json"
        for path in sorted(args.history.glob("*.run")):
            board = project(json.loads(path.read_bytes()))
            if board is None:
                continue
            key = board["run_state"]["character"], board["act"]
            source.write_text(json.dumps(board), encoding="utf-8")
            result = subprocess.run([args.exe.resolve(), "strategy", source],
                                    capture_output=True, check=False)
            report = json.loads(result.stdout)["reports"][0]
            if result.returncode or not check(board, report):
                failed[key] += 1
                print(key, report.get("error", "invariant failed"))
                continue
            passed[key] += 1
            links.update(item["mechanism"] for item in report["interactions"])
    print("Validated by character and final act", passed, "failed", failed)
    print("Detected links (not manual ground truth)", links)
    if failed or not passed:
        raise SystemExit(1)


if __name__ == "__main__":
    main()
