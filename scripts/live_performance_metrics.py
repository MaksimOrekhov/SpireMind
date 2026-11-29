"""Summarize paired profiling windows from the observer and PresentMon."""

import argparse
from collections import Counter
import csv
import json
import math
from pathlib import Path
from statistics import fmean


def distributions(values):
    ordered = sorted(values)
    return {
        label: ordered[math.ceil(len(ordered) * percentile) - 1]
        for label, percentile in (("p50", .5), ("p95", .95), ("p99", .99), ("max", 1))
    }


def number(row, *fields):
    for field in fields:
        try:
            value = float(row.get(field, ""))
        except (ValueError, TypeError):
            continue
        if math.isfinite(value) and value >= 0:
            return value
    return None


def presents(path):
    if not path.exists():
        return None
    with path.open(encoding="utf-8-sig", newline="") as stream:
        rows = list(csv.DictReader(stream))
    if not rows:
        return None
    # A single game's main swapchain accounts for the most app presents.
    def key(row):
        return row.get("ProcessID"), row.get("SwapChainAddress")

    chain = Counter(map(key, rows)).most_common(1)[0][0]
    frames = []
    gpu = []
    for row in rows:
        if key(row) != chain:
            continue
        frame = number(row, "MsBetweenPresents", "msBetweenPresents", "FrameTime")
        if not frame:
            continue
        frames.append(frame)
        work = number(row, "MsGPUBusy", "msGPUActive", "MsGPUActive", "GPUBusy")
        if work is not None:
            gpu.append(work)
    if not frames:
        return None
    return {
        "frames": len(frames),
        "fps": 1000 / fmean(frames),
        "frame_ms": distributions(frames),
        "gpu_busy_ms": distributions(gpu) if gpu else None,
        "gpu_frame_samples": len(gpu),
    }


def run(directory):
    windows = {}
    for path in sorted(directory.glob("*.json")):
        window = json.loads(path.read_text(encoding="utf-8-sig"))
        window["presents"] = presents(path.with_suffix(".csv"))
        observer = window.get("observer")
        if observer is not None:
            window["stable_recommendation"] = (
                window["valid_foreground"]
                and observer["initial_connected"]
                and observer["initial_state"] is not None
                and observer["state_changes"] == 0
            )
        windows[path.stem] = window
    if not windows:
        raise ValueError("No profiling windows")
    return windows


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    print(json.dumps(run(parser.parse_args().directory), indent=2))
