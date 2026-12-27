"""Run find-lethal locally. Print aggregate counts only, never raw captures."""
import argparse
from collections import Counter
import json
from math import ceil
from pathlib import Path
import subprocess


def run(exe, files, sweep):
    rows = []
    for i in range(0, len(files), 48):
        command = [exe, 'find-lethal', *(['--sweep'] if sweep else []), *files[i:i + 48]]
        result = subprocess.run(command, capture_output=True, check=False)
        panel = json.loads(result.stdout)['rows']
        if len(panel) != len(files[i:i + 48]):
            raise ValueError('incomplete panel')
        rows.extend(panel)
    return rows


def summary(rows, budget):
    counts = Counter()
    lengths = Counter()
    elapsed = []
    for row in rows:
        if 'blocked' in row:
            counts['blocked/' + row['blocked']] += 1
            continue
        result, = [v for v in row['results'] if v['budget'] == budget]
        report = result['report']
        elapsed.append(report['elapsed_ms'])
        counts['timeout'] += report['timeout']
        counts['missing_roots'] += row['actions'] != report['roots']
        plan = report['plan']
        if plan is not None:
            counts['wins'] += 1
            counts['failed_audit'] += result['verified'] is not True
            counts['potion'] += plan['potions_used'] > 0
            counts[{None: 'unknown', True: 'greedy', False: 'missed'}[row['greedy_win']]] += 1
            lengths[len(plan['steps'])] += 1
    elapsed.sort()
    print(json.dumps(dict(budget=budget, rows=len(rows), evaluated=len(elapsed), counts=counts,
                          lengths=lengths, ms={p: elapsed[ceil(p * len(elapsed) / 100) - 1]
                                              for p in (50, 95, 99, 100) if elapsed})))
    if counts['failed_audit'] or counts['missing_roots']:
        raise ValueError('proof audit or root coverage failed')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('exe', type=Path)
    parser.add_argument('directories', nargs='+', type=Path)
    parser.add_argument('--stress', action='store_true',
                        help='Sweep the 20 most branching frames per directory')
    args = parser.parse_args()
    selected = []
    for directory in args.directories:
        files = [p for p in sorted(directory.glob('*.json'))
                 if json.loads(p.read_bytes()).get('advice_for') == 'combat_action']
        if not files:
            raise ValueError('no combat captures')
        rows = run(args.exe.resolve(), files, False)
        summary(rows, 50)
        if args.stress:
            selected.extend(p for _, p in sorted(zip(rows, files),
                                                 key=lambda pair: -pair[0].get('actions', 0))[:20])
    if selected:
        stress = run(args.exe.resolve(), selected, True)
        for budget in (25, 50, 100, 250, 500):
            summary(stress, budget)


if __name__ == '__main__':
    main()
