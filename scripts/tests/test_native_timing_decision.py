"""Check fixed-limit timing decisions using independent synthetic process pairs."""

import itertools
import json
from math import comb
from pathlib import Path
import shutil
import subprocess
import unittest


SCRIPTS = Path(__file__).resolve().parents[1]
ORDERS = ("reference-candidate", "candidate-reference")


def row(left, right, *, scenario="observation/fanout/64"):
    """Each supplied value is one process's p99; the reference p99 is 100."""
    reference = dict(latency_ns={"p50": 50, "p99": 100}, throughput_per_second=100,
                     cpu_cycles=100, task_wakes=100, peak_commit_bytes=100, peak_working_set_bytes=100,
                     peak_resident_bytes=100, peak_memory_footprint_bytes=100)
    normal = []
    for first, second in zip(left, right, strict=True):
        for order, p99 in zip(ORDERS, (first, second), strict=True):
            normal.append({"order": order, "reference": reference,
                           "candidate": {**reference, "latency_ns": {"p50": 50, "p99": p99}}})
    allocation = dict(allocations=5, allocated_bytes=80, peak_bytes=48)
    return {"scenario": scenario, "pairs": {"normal": normal, "allocation": [
        {"order": order, "reference": allocation, "candidate": allocation.copy()} for order in ORDERS * 3
    ]}}


@unittest.skipUnless(shutil.which("jq"), "native qualification needs jq")
class NativeTimingDecisionTests(unittest.TestCase):
    def evaluate(self, expression, rows, *, valid=True):
        result = subprocess.run(
            ["jq", "-c", "-L", str(SCRIPTS), 'include "native_performance_rows"; ' + expression],
            input="".join(json.dumps(value) + "\n" for value in rows),
            capture_output=True, text=True,
        )
        if not valid:
            self.assertNotEqual(result.returncode, 0, result.stdout)
            return
        self.assertEqual(result.returncode, 0, result.stderr)
        answers = [json.loads(line) for line in result.stdout.splitlines()]
        self.assertEqual(len(answers), len(rows))
        return answers

    def compare(self, *rows):
        return self.evaluate("native_row_comparison_v2(.; true; .policy)", rows)

    def test_five_pairs_per_order_distinguish_spread_from_excess(self):
        cases = [
            ([110] * 5, [110] * 5, "pass"),
            ([111] * 5, [111] * 5, "regression"),
            ([111] * 5, [100] + [111] * 4, "inconclusive"),
            ([99] * 5, [99] * 4 + [115], "inconclusive"),
            ([100] * 5, [121] * 5, "inconclusive"),
        ]
        answers = self.compare(*(row(left, right) for left, right, _ in cases))
        for answer, (left, right, expected) in zip(answers, cases, strict=True):
            with self.subTest(left=left, right=right):
                self.assertEqual(answer["decision"], expected)
                self.assertEqual(answer["regressed_metrics"], ["p99_ratio"] if expected == "regression" else [])
                self.assertEqual(answer["inconclusive_metrics"], ["p99_ratio"] if expected == "inconclusive" else [])
                bounds = answer["timing_bounds"]["p99_ratio"]
                self.assertAlmostEqual(bounds["lower"], min(left + right) / 100)
                self.assertAlmostEqual(bounds["upper"], max(left + right) / 100)

    def test_ordinary_bounds_use_sixth_and_sixteenth_order_statistics(self):
        # Twenty-one independent pairs per order. Use different order medians
        # so pooling times or taking the worse order gives a different answer.
        left = list(range(95, 116))
        right = list(range(116, 137))
        answer, = self.compare(row(left, right))
        bounds = answer["timing_bounds"]["p99_ratio"]
        self.assertEqual((bounds["lower_rank"], bounds["upper_rank"]), (6, 16))
        self.assertAlmostEqual(bounds["lower"], 1.10)  # sqrt(1.00 * 1.21)
        self.assertAlmostEqual(bounds["upper"], (1.10 * 1.31) ** 0.5)
        self.assertAlmostEqual(answer["p99_ratio"], (1.05 * 1.26) ** 0.5)
        self.assertEqual(answer["decision"], "inconclusive")

    def test_throughput_uses_cost_direction(self):
        item = row([100] * 21, [100] * 21)
        for pair in item["pairs"]["normal"]:
            pair["candidate"]["throughput_per_second"] = 80
        answer, = self.compare(item)
        self.assertEqual(answer["decision"], "regression")
        self.assertEqual(answer["regressed_metrics"], ["throughput_ratio"])
        self.assertAlmostEqual(answer["timing_bounds"]["throughput_ratio"]["lower"], 1.25)

    def test_mac_extended_pairs_preserve_the_ordinary_rank_confidence(self):
        # Sixty at the limit in each order suffice; one fewer cannot pass.
        def observation(count):
            values = [110] * count + [125] * (96 - count)
            return row(values, values, scenario="observation/slow")

        passed, uncertain, regressed = self.evaluate(
            "native_row_comparison_v2(.; false; null)", [observation(n) for n in (60, 59, 36)])
        self.assertEqual([r["decision"] for r in (passed, uncertain, regressed)],
                         ["pass", "inconclusive", "regression"])
        bounds = passed["timing_bounds"]["p99_ratio"]
        self.assertEqual((bounds["lower_rank"], bounds["upper_rank"]), (37, 60))
        # Compare exact binomial tails with the existing sixth rank of 21.
        ordinary = sum(comb(21, i) for i in range(6))
        tail = sum(comb(96, i) for i in range(bounds["lower_rank"]))
        self.assertLessEqual(tail * 2**21, ordinary * 2**96)
        self.assertGreater((tail + comb(96, 37)) * 2**21, ordinary * 2**96)
        self.evaluate("native_row_comparison_v2(.; true; null)", [observation(60)], valid=False)
        self.evaluate('native_timing_prefix("normal"; 0)', [observation(60)], valid=False)

    def test_mac_two_looks_spend_no_more_error_than_the_original_single_look(self):
        def observations(good):
            values = [110] * good + [111] * (21 - good)
            return row(values, values)

        first = self.evaluate("native_mac_first_look", [observations(n) for n in (17, 16, 5, 4)])
        self.assertEqual([r["decision"] for r in first], ["pass", "inconclusive", "inconclusive", "regression"])
        bounds = first[0]["timing_bounds"]["p99_ratio"]
        self.assertEqual((bounds["lower_rank"], bounds["upper_rank"]), (5, 17))

        def continued(good):
            # Both orders start inconclusive, with sixteen good and five slow pairs.
            values = [110] * 16 + [111] * 5 + [110] * (good - 16) + [111] * (91 - good)
            return dict(row(values, values), normal_repetitions=192)

        results = self.evaluate('native_mac_comparison(null; "release-comparison")',
                                [continued(n) for n in (60, 59, 37, 36)])
        self.assertEqual([r["decision"] for r in results], ["pass", "inconclusive", "inconclusive", "regression"])
        final = results[0]["timing_bounds"]["p99_ratio"]
        self.assertEqual((final["lower_rank"], final["upper_rank"]), (37, 60))
        # Exact one-sided binomial tails, compared at a common denominator.
        spent = sum(comb(21, i) for i in range(bounds["lower_rank"])) * 2**75
        spent += sum(comb(96, i) for i in range(final["lower_rank"]))
        self.assertLessEqual(spent, sum(comb(21, i) for i in range(6)) * 2**75)

    def test_mac_timing_uncertainty_cannot_dilute_a_failed_cost(self):
        values = [100] * 16 + [120] * 5 + [100] * 75
        for counter in ("cpu_cycles", "task_wakes", "peak_memory_footprint_bytes", "peak_resident_bytes"):
            with self.subTest(counter=counter):
                item = row(values, values)
                for pair in item["pairs"]["normal"][:42]:
                    pair["candidate"][counter] = 111
                required, = self.evaluate('native_mac_required_pairs("release-comparison")', [item])
                self.assertEqual(required, 42)
                item["pairs"]["normal"] = item["pairs"]["normal"][:42]
                result, = self.evaluate('native_mac_comparison(null; "release-comparison")', [item])
                self.assertEqual(result["decision"], "regression")

    def test_budget_and_first_release_keep_one_42_pair_look(self):
        values = [100] * 16 + [120] * 5
        for mode, scenario in (("first-release-enrolment", "query/multi"),
                               ("release-comparison", "deterministic/budget")):
            item = row(values, values, scenario=scenario)
            result, = self.evaluate(f'native_mac_comparison(null; "{mode}")', [item])
            self.assertEqual(result["decision"], "pass")
            bounds = result["timing_bounds"]["p99_ratio"]
            self.assertEqual((bounds["lower_rank"], bounds["upper_rank"]), (6, 16))

    def test_uncertainty_cannot_be_waived(self):
        item = row([111] * 5, [100] + [111] * 4)
        item["rationale_id"] = "reviewed"
        item["policy"] = {"accepted_regressions": [{
            "id": "reviewed", "scenario": item["scenario"], "review": "Reviewed the additional copies.",
            "metrics": ["allocated_bytes_ratio", "p99_ratio"],
        }]}
        for pair in item["pairs"]["allocation"]:
            pair["candidate"]["allocated_bytes"] *= 2
        unreviewed, reviewed = self.compare({**item, "policy": None}, item)
        self.assertEqual(unreviewed["decision"], "regression")
        self.assertEqual(reviewed["decision"], "inconclusive")
        for answer in (unreviewed, reviewed):
            self.assertEqual(answer["regressed_metrics"], ["allocated_bytes_ratio"])
            self.assertEqual(answer["inconclusive_metrics"], ["p99_ratio"])

    def test_bounded_shutdown_only_gates_memory(self):
        item = row([200] * 5, [200] * 5, scenario="shutdown/abortive/live/1")
        diagnostic, = self.compare(item)
        self.assertEqual(diagnostic["p99_ratio"], 2)
        self.assertEqual(diagnostic["timing_bounds"], {})
        self.assertEqual(diagnostic["decision"], "pass")
        for pair in item["pairs"]["normal"]:
            pair["candidate"]["peak_commit_bytes"] = 200
        over_budget, = self.compare(item)
        self.assertEqual(over_budget["regressed_metrics"], ["peak_memory_ratio"])

    def test_empty_short_and_unbalanced_series_are_not_accepted(self):
        uneven = row([100] * 5, [100] * 5)
        uneven["pairs"]["normal"].pop()
        for item in (row([], []), row([100] * 4, [100] * 4), uneven):
            with self.subTest(pairs=len(item["pairs"]["normal"])):
                self.evaluate("native_row_comparison_v2(.; true; null)", [item], valid=False)

    def test_invalid_timing_and_remaining_counts_fail_closed(self):
        item = row([100] * 5, [100] * 5)
        for value in [0, -1, None, "100"]:
            item["pairs"]["normal"][0]["candidate"]["latency_ns"]["p99"] = value
            self.evaluate("native_row_comparison_v2(.; true; null)", [item], valid=False)
        for missing in [-1, 0.5, 22, {}, {"reference-candidate": 1}]:
            self.evaluate('native_timing_prefix("normal"; .missing)', [
                {**row([100] * 5, [100] * 5), "missing": missing},
            ], valid=False)

    def test_allocation_prefix_ignores_absent_timings(self):
        item = row([], [])
        for pair in item["pairs"]["allocation"]:
            pair["candidate"]["allocations"] = 6
        result, = self.evaluate('native_timing_prefix("allocation"; 0)', [item])
        self.assertEqual(result["decision"], "regression")
        self.assertAlmostEqual(result["lower_bounds"]["allocation_ratio"], 1.2)
        for pair in item["pairs"]["allocation"]:
            pair["candidate"]["allocations"] = 4
        smaller, = self.evaluate('native_timing_prefix("allocation"; 0; true)', [item])
        self.assertEqual(smaller["decision"], "pass")

    def test_no_early_verdict_can_be_changed_by_remaining_pairs(self):
        # Leave one pair in each order. With costs 1.0 or 1.25, ranks six
        # and sixteen can cross the limit when the final sample is inserted.
        # The cross-order value for one high and one low rank is sqrt(1.25),
        # which is above 1.10. Pass therefore needs two low upper ranks, and
        # regression needs at least one high lower rank.
        counts = [(20, 20), (0, 0), (5, 5), (15, 16), (10, 10), (6, 5)]
        inputs, possible = [], []
        for first, second in counts:
            inputs.append(row([100] * first + [125] * (20 - first),
                              [100] * second + [125] * (20 - second)))
            endings = set()
            for a, b in itertools.product((0, 1), repeat=2):
                lows = (first + a, second + b)
                endings.add("pass" if min(lows) >= 16 else "regression" if min(lows) < 6 else "inconclusive")
            possible.append(endings)
        reports = self.evaluate('native_timing_prefix("normal"; {"reference-candidate":1,"candidate-reference":1})',
                                inputs)
        for result, endings in zip(reports, possible, strict=True):
            with self.subTest(endings=endings):
                if len(endings) > 1:
                    self.assertEqual(result["decision"], "continue")
                elif result["decision"] != "continue":
                    self.assertEqual({result["decision"]}, endings)
        self.assertEqual([r["decision"] for r in reports[:2]], ["pass", "regression"])
        self.assertEqual(reports[2]["decision"], "continue")

    def test_complete_ambiguous_prefix_does_not_request_more_samples(self):
        item = row([100] * 5, [125] * 5)
        result, = self.evaluate('native_timing_prefix("normal"; 0)', [item])
        self.assertEqual(result["decision"], "inconclusive")
        self.assertEqual(result["inconclusive_metrics"], ["p99_ratio"])

    def test_same_source_requires_repeatability_in_both_directions(self):
        items = [row([p99] * 5, [p99] * 5) for p99 in (80, 100, 110, 115)]
        items.append(row([89, 89, 89, 95, 95], [89] * 5))
        edge = row([100] * 5, [100] * 5)
        for pair in edge["pairs"]["normal"]:
            pair["reference"]["latency_ns"]["p99"] = 110
        items.append(edge)
        aa = self.evaluate("native_row_comparison_v2(.; true; null; true)", items)
        ab = self.evaluate("native_row_comparison_v2(.; true; null; false)", items)
        self.assertEqual([v["decision"] for v in aa],
                         ["regression", "pass", "pass", "regression", "inconclusive", "pass"])
        self.assertEqual([v["decision"] for v in ab], ["pass", "pass", "pass", "regression", "pass", "pass"])

    def test_a_reviewed_cost_cannot_excuse_failed_repeatability(self):
        item = row([117] * 5, [117] * 5)
        item["rationale_id"] = "reviewed-cost"
        item["policy"] = {"accepted_regressions": [{"id": "reviewed-cost", "scenario": item["scenario"],
                          "review": "New work has a known cost.", "metrics": ["p99_ratio"]}]}
        aa, = self.evaluate("native_row_comparison_v2(.; true; .policy; true)", [item])
        ab, = self.evaluate("native_row_comparison_v2(.; true; .policy; false)", [item])
        self.assertEqual((aa["decision"], aa["accepted"]), ("regression", False))
        self.assertEqual((ab["decision"], ab["accepted"]), ("pass", True))

    def test_same_source_prefix_checks_fast_and_slow_completions(self):
        # Five fast samples per order: a sixth would put the lower bound at
        # 0.80; a normal final pair would instead put it at 1.00.
        maybe = row([80] * 5 + [100] * 15, [80] * 5 + [100] * 15)
        too_fast = row([80] * 20, [80] * 20)
        steady = row([100] * 20, [100] * 20)
        reports = self.evaluate('native_timing_prefix("normal"; 1; true)', [maybe, too_fast, steady])
        self.assertEqual([r["decision"] for r in reports], ["continue", "regression", "pass"])
        self.assertAlmostEqual(reports[1]["upper_bounds"]["p99_ratio"], 0.8)

        # All-low or all-high endings would both reject, in opposite
        # directions. They must not hide a passing ending between them.
        undecided, = self.evaluate('native_timing_prefix("normal"; 17; true)', [row([100] * 4, [100] * 4)])
        self.assertEqual(undecided["decision"], "continue")
