import unittest

from hybrid_panel import PILOT, FINAL
from summarize_hybrid import compare, matched, quantiles, report, wilson


class Measurements(unittest.TestCase):
    def test_partitions(self):
        self.assertEqual(len({case[1] for case in PILOT + FINAL}), 10)
        self.assertEqual({case[0] for case in FINAL}, {case[0] for case in PILOT})
        self.assertEqual({case[3:] for case in FINAL}, {(3, 2)})
        self.assertIn(6, {case[2] for case in FINAL})

    def test_resources(self):
        def result(hp, drinks):
            return {"outcome": "won" if hp else "lost", "hp": hp, "drinks": drinks}
        def paired(hp, drinks):
            return compare({"paired": {"a": result(5, 1), "alt": result(hp, drinks)}})
        self.assertEqual(paired(8, 2), "tradeoff")
        self.assertEqual(paired(8, 1), "better")
        self.assertEqual(paired(1, 1), "worse")
        self.assertEqual(paired(0, 0), "death")
        self.assertEqual(paired(5, 1), "even")

    def test_paired_statistics(self):
        self.assertEqual(matched(["lost"]*5, ["won"]*5)["exact_p"], .0625)
        self.assertEqual(matched(["won"], ["won"])["exact_p"], 1.)
        self.assertEqual(quantiles([2000, 1000, 3000]), [2, 3, 3, 3])
        self.assertEqual(wilson(5, 5), [56.55, 100.])
        with self.assertRaises(ValueError):
            report([{"complete": False, "config": {"seed": 1}}])
        with self.assertRaises(ValueError):
            report([{"complete": True, "config": {"seed": 1}}]*2)


if __name__ == "__main__":
    unittest.main()
