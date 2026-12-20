"""Audit paired simulator outcomes. Never replace or silently discard a seed."""
import argparse
from collections import Counter, defaultdict
import csv
import json
from math import ceil, comb
from pathlib import Path
from random import Random

from turn_panel import cases, PROFILES

ARMS = ('baseline', 'planned')
TERMINAL = {'won', 'lost'}


def exact(gained, lost):
    n = gained + lost
    return min(1., 2 * sum(comb(n, k) for k in range(min(gained, lost)+1)) / 2**n)


def quantiles(samples, percentiles):
    data = sorted(samples)
    return [data[ceil(len(data)*q/100)-1] for q in percentiles] if data else None


def interval(groups, repetitions=20000):
    """Stratified paired bootstrap of win-rate difference, in percentage points."""
    rng = Random(5052)
    n = sum(map(len, groups))
    delta = [100 * sum(sum(rng.choices(g, k=len(g))) for g in groups) / n
             for _ in range(repetitions)]
    return quantiles(delta, [2.5, 97.5])


def load(panel, folder, profile):
    manifest = json.loads((folder/'manifest.json').read_bytes())
    if [tuple(row) for row in manifest] != cases(panel, profile):
        raise ValueError('Panel does not match the predeclared seeds and profile')
    pins = Path(__file__).resolve().parents[1] / 'pins'
    expected = {name: json.loads((pins / name).read_bytes())['sha256']
                for name in ('instinct.json', 'instinct-allchar.json')}
    rows = []
    for cfg, hero, level, seed in manifest:
        f = folder/f'{seed}-{cfg}.json'
        try:
            a = json.loads(f.read_bytes())
        except (OSError, ValueError) as error:
            rows.append(dict(profile=cfg, hero=hero, seed=seed, failure=str(error)))
            continue
        pair, = a['pairs']
        settings = dict(roots=5 if cfg == 'roots' else 3,
                        max_nodes=96 if cfg == 'nodes' else 32,
                        max_plans=32 if cfg == 'suffixes' else 16,
                        prior=.5 if cfg == 'prior' else .25,
                        margin=.06 if cfg == 'conservative' else None)
        pin = 'instinct.json' if hero == 'ironclad' else 'instinct-allchar.json'
        if (not a['offline'] or a['schema_version'] != 2 or a['depth'] != 8
                or a['shadow_on_greedy'] != (panel == 'development')
                or a['ascension'] != level or a['character'].lower() != hero
                or a['profile'] != cfg or a['settings'] != settings or pair['seed'] != seed
                or a['model']['sha256'] != expected[pin]):
            raise ValueError(f'Inconsistent provenance for {f}')
        pair.update(hero=hero, profile=cfg)
        if not a['complete'] or any(pair[k]['outcome'] not in TERMINAL for k in ARMS):
            pair['failure'] = {k: (pair[k]['outcome'], pair[k]['error']) for k in ARMS}
        for k in ARMS:
            if 'stats' not in pair[k]:
                continue
            s = pair[k]['stats']
            searches = k == 'planned' or panel == 'development'
            if (s['native'] + sum(s['blocked'].values()) != s['decisions']
                    or s['matched'] + sum(s['search_errors'].values()) != s['native']*searches
                    or s['changed'] != sum(s['changes'].values())
                    or len(pair[k]['samples_us']['baseline']) != s['native']
                    or len(pair[k]['samples_us']['search']) != s['native']*searches
                    or len(pair[k]['samples_us']['total']) != s['native']*searches):
                raise ValueError(f'Broken denominator for {seed} {k}')
        rows.append(pair)
    return rows


def summary(pts):
    counts = Counter()
    for a in pts:
        counts.update({k: v for k, v in a['stats'].items() if type(v) in (int, float)})
    counts.update(floors=sum(a['floor'] for a in pts), hp=sum(a['hp'] for a in pts),
                  won=sum(a['outcome'] == 'won' for a in pts),
                  act2=sum(a['act'] >= 2 for a in pts), act3=sum(a['act'] >= 3 for a in pts))
    result = dict(counts)
    for field in ('blocked', 'boundaries', 'search_errors', 'changes'):
        result[field] = sum((Counter(a['stats'][field]) for a in pts), Counter())
    for name in ('baseline', 'search', 'total'):
        times = [x for a in pts for x in a['samples_us'][name]]
        result[name+'_us'] = quantiles(times, (50, 95, 99, 100))
    for k in ('end_turns', 'encounters', 'floors'):
        if counts[k]:
            result['potions_per_100_'+k] = 100*counts['potion_actions']/counts[k]
    return result


def strata(row):
    cover = min(row[k]['stats']['native']/max(1, row[k]['stats']['decisions']) for k in ARMS)
    return 'full' if cover == 1 else '95-<100%' if cover >= .95 else '<95%'


def compare_control_runs(rows):
    """Detect accidental effects of shadow search on the control trajectories."""
    controls = {}
    for row in rows:
        if 'failure' in row:
            continue
        control = row['baseline']
        identity = ([control[k] for k in ('outcome', 'floor', 'hp', 'steps', 'act_entries')],
                    [control['stats'][k] for k in ('decisions', 'native', 'blocked',
                                                   'root_classes', 'potion_actions', 'hp_loss')])
        if controls.setdefault(row['seed'], identity) != identity:
            raise ValueError(f"Different control trajectory for {row['seed']}")


def report(rows, bootstrap):
    valid = [r for r in rows if 'failure' not in r]
    out = {'n': len(rows), 'complete': len(valid),
           'failures': {r['seed']: r['failure'] for r in rows if 'failure' in r}}
    if valid:
        for key in ARMS:
            out[key] = summary([r[key] for r in valid])
    groups = defaultdict(list)
    for r in valid:
        groups[r['hero']].append(int(r['planned']['outcome'] == 'won')
                                 - int(r['baseline']['outcome'] == 'won'))
    delta = sum(groups.values(), [])
    gained, lost = delta.count(1), delta.count(-1)
    missing = len(rows)-len(valid)
    out.update(gained=gained, lost=lost, bounds_pp=[
        100*(sum(delta)+d)/len(rows) for d in (-missing, missing)])
    if not missing:
        out['exact_p'] = exact(gained, lost)
        if bootstrap:
            out['ci95_pp'] = interval(list(groups.values()))
    return out


def write_pairs(path, rows):
    fields = ['profile', 'hero', 'seed', 'failure']
    metrics = ['outcome', 'floor', 'hp', 'act', 'hp_loss', 'end_turns', 'encounters',
               'potion_actions', 'decisions', 'native', 'matched', 'confirmed', 'changed']
    with path.open('w', newline='', encoding='utf-8') as f:
        writer = csv.writer(f, lineterminator='\n')
        writer.writerow(fields + [k+'_'+m for k in ARMS for m in metrics])
        for r in rows:
            flat = [r.get(key, '') for key in fields]
            for k in ARMS:
                arm = r.get(k, {})
                flat.extend(arm.get(m, arm.get('stats', {}).get(m, '')) for m in metrics)
            writer.writerow(flat)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('panel', choices=('development', 'holdout', 'regression'))
    parser.add_argument('folder', type=Path)
    parser.add_argument('--csv', type=Path)
    args = parser.parse_args()
    dev = args.panel == 'development'
    rows = load(args.panel, args.folder, 'conservative')
    if dev:
        compare_control_runs(rows)
    if args.csv:
        write_pairs(args.csv, rows)
    results = {}
    for cfg in PROFILES if dev else ['conservative']:
        sample = [r for r in rows if r['profile'] == cfg]
        results[cfg] = report(sample, args.panel == 'holdout')
        if not dev:
            for field, key in [('hero', lambda r: r['hero']), ('coverage', strata)]:
                parts = defaultdict(list)
                for r in sample:
                    parts[key(r) if 'failure' not in r else 'incomplete'].append(r)
                results[field] = {k: report(v, False) for k, v in parts.items()}
    print(json.dumps(results, indent=2))
    return int(any('failure' in r for r in rows))


if __name__ == '__main__':
    raise SystemExit(main())
