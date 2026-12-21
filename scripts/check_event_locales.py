"""Verify event template metadata in the installed v0.111.1 PCK, read-only."""

import argparse
import json
from pathlib import Path
import re
import struct


ROOT = Path(__file__).resolve().parents[1]
PLURALS = {
    "CRYSTAL_SPHERE.pages.INITIAL.options.UNCOVER_FUTURE": "PaymentPlanCount",
    "SELF_HELP_BOOK.pages.INITIAL.options.READ_PASSAGE": "Enchantment3Amount",
    "SELF_HELP_BOOK.pages.INITIAL.options.READ_THE_BACK": "Enchantment3Amount",
}


def tables(pack, locale):
    prefix = f"localization/{locale}/"
    result = {}
    with pack.open("rb") as file:
        def read(fmt):
            return struct.unpack("<" + fmt, file.read(struct.calcsize("<" + fmt)))

        if file.read(4) != b"GDPC":
            raise ValueError("Expected standalone Godot pack")
        file.seek(24)
        base, index = read("QQ")
        file.seek(index)
        for _ in range(read("I")[0]):
            name = file.read(read("I")[0]).rstrip(b"\0").decode()
            offset, length, _, _ = read("QQ16sI")
            if name.startswith(prefix) and name.endswith(".json"):
                table = Path(name).stem
                if table in {"events", "cards", "relics", "enchantments", "gameplay_ui"}:
                    pos = file.tell()
                    file.seek(base + offset)
                    result[table] = json.loads(file.read(length).decode("utf-8-sig"))
                    file.seek(pos)
    return result


def verify(pack, locale, contracts):
    data = tables(pack, locale)
    events = data["events"]
    checked = 0
    for page, profile in contracts.items():
        if page not in events:
            raise ValueError(f"{locale} missing {page}")
        for key, schema in profile["options"].items():
            title = events[key + ".title"]
            body = events.get(key + ".description", "")
            fields = set(re.findall(r"(?<!\{)\{([a-zA-Z]\w*)", title + " " + body))
            expected = set(schema) - {"TitleRarity"}
            if locale == "rus" and key in PLURALS:
                expected.add(PLURALS[key])
            if expected != fields:
                raise ValueError(f"{locale} {key} mismatch {expected ^ fields}")
            if "TitleRarity" in schema and not all("{Rarity" in s for s in (title, body)):
                raise ValueError(f"{locale} {key} missing separate rarities")
            for kind in schema.values():
                table, _, item = kind.partition(":")
                if table in ("cards", "relics", "enchantments"):
                    if item + ".title" not in data[table]:
                        raise ValueError(f"{locale} missing {kind}")
            checked += 1
    if locale == "rus" and events["ZEN_WEAVER.title"] != "Паучья медитация":
        raise ValueError("Unexpected Zen Weaver title")
    print(f"{locale} OK, {len(contracts)} pages, {checked} option templates")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("pack", type=Path)
    args = parser.parse_args()
    contracts = json.loads((ROOT / "patches/event-contracts.json").read_text(encoding="utf-8"))
    for language in ("eng", "rus"):
        verify(args.pack, language, contracts)
