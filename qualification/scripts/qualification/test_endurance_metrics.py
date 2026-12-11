"""Deterministic tests requiring neither a simulator nor host resource access."""

import unittest

from endurance_metrics import admission_failures, device_counts, growth, measured


class EnduranceMetricsTest(unittest.TestCase):
    def test_nearest_rank_and_failure_denominator(self):
        self.assertEqual(measured(range(1, 101)),
                         dict(n=100, p50=50, p95=95, p99=99, max=100,
                              attempts=100, failures=0, failure_rate=0))
        self.assertEqual(measured([None, 20, 10, None]),
                         dict(n=2, p50=10, p95=20, p99=20, max=20,
                              attempts=4, failures=2, failure_rate=0.5))
        self.assertIsNone(measured([])["failure_rate"])
        self.assertIsNone(measured([None])["p99"])
        self.assertEqual(measured([None])["failure_rate"], 1)

    def test_growth_uses_elapsed_time_and_ignores_missing_observations(self):
        self.assertEqual(growth([(80, 10), (90, 12), (100, None), (110, 16)]), 12)
        self.assertEqual(growth([(100, 20), (130, 14), (160, 8)]), -12)
        self.assertIsNone(growth([(10, 2), (10, 5)]))
        self.assertIsNone(growth([(10, 2), (20, None)]))

    def test_count_validation_and_opt_in(self):
        self.assertEqual(device_counts([3, 6]), [3, 6])
        self.assertEqual(device_counts([1], allow_single=True), [1])
        self.assertEqual(device_counts([3, 7, 8], allow_feasibility=True), [3, 7, 8])
        for counts in ([8], [1], [3, 3], [True], [3.0], ["6"], [], {"count": 6}):
            with self.subTest(counts=counts), self.assertRaises(ValueError):
                device_counts(counts)
        with self.assertRaises(ValueError):
            device_counts([9], allow_feasibility=True)

    def test_admission_checks_exact_residency_and_feasibility_headroom(self):
        gib = 1024 ** 2
        resources = {"logical_cpus": 4, "memory_available_kib": 10 * gib,
                     "swap_free_kib": 4 * gib, "disk_free_kib": 2 * gib}
        self.assertEqual(admission_failures([], [], resources, feasibility=True, initial=True), [])
        self.assertEqual(admission_failures(["a", "b"], ["b", "a"], resources), [])
        self.assertTrue(admission_failures(["a", "b"], ["a", "other"], resources))
        self.assertTrue(admission_failures(["a", "b"], ["a", "a"], resources))
        resources["swap_free_kib"] -= 1
        self.assertIn("swap_free_kib", admission_failures([], [], resources, feasibility=True, initial=True)[0])
        self.assertEqual(admission_failures([], [], resources, feasibility=True), [])
        resources["memory_available_kib"] = gib - 1
        self.assertIn("memory_available_kib", admission_failures([], [], resources, feasibility=True)[0])
        self.assertEqual(admission_failures([], [], resources), [])


if __name__ == "__main__":
    unittest.main()
