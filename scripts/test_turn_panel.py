import unittest

from summarize_turn_panel import exact, interval, quantiles, report, strata
from turn_panel import cases, HEROES
from turn_scenarios import evaluate, ARMS, FIELDS


class PairedTests(unittest.TestCase):
    def test_seed_balance_and_separation(self):
        holdout = cases("holdout", "conservative")
        self.assertEqual(len(set(row[-1] for row in holdout)), 100)
        for hero in HEROES:
            self.assertEqual(sum(r[1] == hero for r in holdout), 20)
        seen = {row[-1] for panel in ("regression", "development")
                for row in cases(panel, "conservative")}
        self.assertFalse(seen.intersection(r[-1] for r in holdout))

    def test_mcnemar_and_paired_interval(self):
        self.assertEqual(exact(4, 1), .375)
        self.assertEqual(exact(0, 0), 1)
        self.assertEqual(exact(0, 6), .03125)
        self.assertEqual(interval([[1, 1], [-1, -1]], 100), [0, 0])
        self.assertEqual(quantiles(range(1, 101), (50, 95, 99, 100)), [50, 95, 99, 100])

    def test_failed_seed_stays_in_bounds(self):
        bad = report([dict(seed=42, failure='guard')], True)
        self.assertEqual(bad['bounds_pp'], [-100, 100])
        self.assertEqual(bad['complete'], 0)
        self.assertNotIn('exact_p', bad)

    def test_scenarios_weight_positions_not_worlds(self):
        def row(n, b_wins):
            r = dict(hero='ironclad', belt='empty', threat='covered', changed=True, complete=n)
            for horizon in ('next', 'second'):
                for arm in ARMS:
                    for field in FIELDS:
                        r[f'{horizon}_{arm}_{field}'] = int(field == 'won' and arm == 'b' and b_wins)
            return r
        stats = evaluate([row(8, True), row(2, False), row(0, True)])
        self.assertEqual(stats['all']['second']['b']['won'], .5)
        self.assertEqual(stats['complete_positions'], 1)
        self.assertEqual(stats['missing_positions'], 1)
        self.assertFalse(stats['signal'])

    def test_strata_use_weaker_arm(self):
        def arm(n):
            return {'stats': {'native': n, 'decisions': 100}}
        for n, label in [(100, 'full'), (95, '95-<100%'), (94, '<95%')]:
            self.assertEqual(strata(dict(baseline=arm(n), planned=arm(100))), label)


if __name__ == '__main__':
    unittest.main()
