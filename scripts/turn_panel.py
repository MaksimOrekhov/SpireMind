"""Run one predeclared offline panel. Preserve incomplete runs for reporting."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import subprocess

HEROES = ('ironclad', 'silent', 'defect', 'regent', 'necrobinder')
PROFILES = ('iteration1', 'conservative', 'prior', 'roots', 'nodes', 'suffixes')
DEV = [('regent', 0, 581720), ('regent', 10, 672440),
       ('silent', 0, 581521), ('silent', 10, 672240),
       ('ironclad', 10, 672141), ('defect', 10, 672340)]


def cases(panel, selected):
    if panel == 'development':
        return [(p, *row) for row in DEV for p in PROFILES]
    count = 20 if panel == 'holdout' else 2
    level, first = (10, 9347100) if panel == 'holdout' else (0, 581420)
    return [(selected, hero, level, first + i*100 + j)
            for j in range(count) for i, hero in enumerate(HEROES)]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('panel', choices=('development', 'holdout', 'regression'))
    parser.add_argument('output', type=Path)
    parser.add_argument('--exe', type=Path, default=Path('target/release') /
                        ('spiremind.exe' if os.name == 'nt' else 'spiremind'))
    parser.add_argument('--workers', type=int, default=3)
    parser.add_argument('--profile', choices=PROFILES)
    args = parser.parse_args()
    if args.panel != 'development' and not args.profile:
        parser.error('Specify the frozen profile')
    exe = args.exe.resolve()
    if not exe.is_file():
        parser.error('Missing release executable')
    args.output.mkdir(parents=True, exist_ok=False)
    cases_to_run = cases(args.panel, args.profile)
    (args.output/'manifest.json').write_text(json.dumps(cases_to_run), encoding='utf-8')

    def pair(case):
        profile, hero, asc, seed = case
        command = [str(exe), 'plan-benchmark', '--profile', profile,
                   '--character', hero, '--ascension', str(asc), '--first-seed', str(seed)]
        if args.panel == 'development':
            command.append('--diagnose')
        result = subprocess.run(command, capture_output=True, check=False)
        path = args.output/f'{seed}-{profile}.json'
        path.write_bytes(result.stdout)
        if result.stderr:
            path.with_suffix('.err').write_bytes(result.stderr)
        return result.returncode

    with ThreadPoolExecutor(args.workers) as pool:
        codes = list(pool.map(pair, cases_to_run))
    print(len(codes), 'pairs,', sum(code != 0 for code in codes), 'incomplete')
    return int(any(codes))


if __name__ == '__main__':
    raise SystemExit(main())
