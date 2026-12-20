"""Report the fixed SM-05 development study. Bootstrap position means, never individual worlds."""
import argparse
from collections import Counter, defaultdict
import csv
import json
from pathlib import Path
from statistics import mean

from summarize_turn_panel import interval
from turn_panel import HEROES

ARMS = ('a', 'b', 'c')
FIELDS = ('won', 'dead', 'hp', 'drinks', 'potions', 'upstream_value', 'strength',
          'weak', 'vulnerable', 'powers', 'enemy_hp')


def read(data):
    if not (data['synthetic'] and data['offline'] and data['ascension'] == 10):
        raise ValueError('Expected synthetic development data')
    panels = data['panels']
    if tuple(p['hero'].lower() for p in panels) != HEROES:
        raise ValueError('Unexpected heroes')
    seen = set()
    rows = []
    errors = Counter()
    coverage = {}
    for entry in panels:
        hero, panel = entry['hero'], entry['panel']
        coverage[hero] = {k: v for k, v in panel.items() if k != 'rows'}
        coverage[hero]['error'] = entry['error']
        for root in panel['rows']:
            if len(root['worlds']) != 8:
                raise ValueError('Missing world')
            valid = []
            for world in root['worlds']:
                if world['world'] in seen:
                    raise ValueError('Duplicate world')
                seen.add(world['world'])
                failed = [(a, world[a]['error']) for a in ARMS if 'error' in world[a]]
                errors.update(f'{arm}/{reason}' for arm, reason in failed)
                if not failed:
                    valid.append(world)
            threat = ('unknown' if root['incoming'] is None else
                      'exposed' if root['incoming'] > root['before']['block'] else 'covered')
            row = dict(hero=hero, decision=root['decision'], floor=root['floor'], turn=root['turn'],
                       changed=root['changed'], candidate=root['candidate'], alternative=root['alternative'],
                       threat=threat, belt='stock' if root['before']['potions'] else 'empty',
                       complete=len(valid))
            for horizon in ('next', 'second'):
                for arm in ARMS:
                    states = [w[arm][horizon] for w in valid]
                    for field in FIELDS:
                        values = [(s if field in s else s['state'])[field] for s in states]
                        row[f'{horizon}_{arm}_{field}'] = mean(values) if values else None
            rows.append(row)
    return rows, coverage, errors


def summarize(rows):
    if not rows:
        return {'n': 0}
    out = {'n': len(rows), 'worlds': sum(r['complete'] for r in rows)}
    for horizon in ('next', 'second'):
        out[horizon] = {
            arm: {f: mean(r[f'{horizon}_{arm}_{f}'] for r in rows) for f in FIELDS}
            for arm in ARMS}
    return out


def evaluate(rows):
    good = [r for r in rows if r['complete']]
    results = {'all': summarize(good), 'complete_positions': sum(r['complete'] == 8 for r in rows),
               'missing_positions': len(rows)-len(good)}
    for k in ('hero', 'threat', 'belt', 'changed'):
        groups = defaultdict(list)
        for row in good:
            groups[row[k]].append(row)
        results[k] = {name: summarize(group) for name, group in groups.items()}
    if not good:
        return results
    diffs = defaultdict(list)
    for r in good:
        diffs[r['hero']].append(r['second_b_won'] - r['second_a_won'])
    results['interval_pp'] = ci = interval(list(diffs.values()), 10000)
    a, b = [results['all']['second'][k] for k in ('a', 'b')]
    results['signal'] = (results['complete_positions'] >= 20 and ci[0] > 0
                         and b['won'] - a['won'] >= .05 and b['dead'] <= a['dead']
                         and b['hp'] >= a['hp'] and b['drinks'] <= a['drinks'])
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('input', type=Path)
    parser.add_argument('--csv', type=Path)
    args = parser.parse_args()
    data = json.loads(args.input.read_bytes())
    rows, coverage, errors = read(data)
    if args.csv and rows:
        with args.csv.open('w', encoding='utf-8', newline='') as f:
            writer = csv.DictWriter(f, fieldnames=list(rows[0]), lineterminator='\n')
            writer.writeheader()
            writer.writerows(rows)
    print(json.dumps(dict(coverage=coverage, errors=errors, **evaluate(rows)), indent=2))
    return int(bool(errors) or not data['complete'] or not rows)


if __name__ == '__main__':
    raise SystemExit(main())
