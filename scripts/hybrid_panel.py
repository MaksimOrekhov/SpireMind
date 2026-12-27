"""Offline SM-07 panel. Fixed design, one CLI process per seed (or per arm for costs)."""
import argparse
import ctypes
import json
import os
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import subprocess
import time

# Separate from SM-05 and from the synthetic world ids. Do not select by result.
HEROES = ("defect", "silent", "regent", "ironclad", "necrobinder")
PILOT = [(hero, 97031001+i, (6, 4, 6, 9, 6)[i], (3, 5, 3, 5, 3)[i],
          (2, 3, 2, 3, 2)[i]) for i, hero in enumerate(HEROES)]
FINAL = [(hero, 98145040+i, (6, 9, 6, 9, 6)[i], 3, 2)
         for i, hero in enumerate(HEROES)]


def resources(proc):
    if os.name != "nt":
        return {}
    # FILETIME in 100 ns units, PROCESS_MEMORY_COUNTERS in bytes.
    handle = ctypes.c_void_p(int(proc._handle))
    times = [ctypes.c_ulonglong() for _ in range(4)]
    if not ctypes.windll.kernel32.GetProcessTimes(handle, *(ctypes.byref(t) for t in times)):
        raise ctypes.WinError()
    return {"cpu_s": (times[2].value + times[3].value) / 1e7}


def run(job):
    exe, out, case, arm = job
    hero, seed, asc, top, horizon = case
    cmd = [exe, "plan-hybrid", "--character", hero, "--ascension", str(asc),
           "--seed", str(seed), "--top", str(top), "--horizon", str(horizon)]
    if arm:
        cmd += ["--only", arm]
    path = out / f"{hero}{arm}.json"
    start = time.monotonic()
    with path.open("xb") as stream, path.with_suffix(".err").open("xb") as err:
        proc = subprocess.Popen(cmd, stdout=stream, stderr=err)
        peak = 0
        while proc.poll() is None:
            if os.name == "nt":
                counters = (ctypes.c_size_t * 12)()
                size = ctypes.sizeof(counters)
                counters[0] = size
                if ctypes.windll.psapi.GetProcessMemoryInfo(
                        ctypes.c_void_p(int(proc._handle)), ctypes.byref(counters), size):
                    peak = max(peak, counters[8 // ctypes.sizeof(ctypes.c_size_t)])
            time.sleep(.10)
        perf = dict(resources(proc), seconds=time.monotonic()-start,
                    peak_ws_bytes=peak or None, returncode=proc.returncode)
        path.with_suffix(".metrics").write_text(json.dumps(perf), encoding="utf-8")
    print(hero, arm, perf, flush=True)
    return proc.returncode


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("exe", type=Path)
    p.add_argument("output", type=Path)
    p.add_argument("panel", choices=("pilot", "final", "cost"))
    p.add_argument("--workers", type=int, default=1, choices=range(1, 6))
    p.add_argument("--heroes", nargs="+", choices=HEROES, default=HEROES)
    args = p.parse_args()
    args.output.mkdir(parents=True, exist_ok=True)
    cases = {"pilot": PILOT, "final": FINAL, "cost": PILOT[:1]}[args.panel]
    arms = "abcd" if args.panel == "cost" else [""]
    jobs = [(args.exe.resolve(), args.output, case, arm)
            for case in cases if case[0] in args.heroes for arm in arms]
    if not jobs:
        p.error("empty panel")
    with ThreadPoolExecutor(args.workers) as pool:
        codes = list(pool.map(run, jobs))
    raise SystemExit(int(any(codes)))
