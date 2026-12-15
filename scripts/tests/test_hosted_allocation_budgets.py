"""Challenge allocation limits with synthetic counts for the maintained workloads."""

from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

from scripts.tests.composition_inputs import allocation_output, zero_output

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
import composition_windows_absolute as absolute
import hosted_allocation_budgets as budgets


class AllocationComparisonTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.manifest = absolute.evidence.validate_allocation_manifest(
            absolute.evidence.DEFAULT_ALLOCATION_MANIFEST)
        for role in ("reference", "control", "candidate"):
            self.write(role, 100)
        self.write_repeats()

    def write(self, role, count):
        raw = self.root / role
        (raw / "allocation").mkdir(parents=True, exist_ok=True)
        for label, test in absolute.ZERO_TESTS.items():
            (raw / f"zero-{label}.txt").write_text(zero_output(test))
        lines = []
        for line in allocation_output(self.manifest).splitlines():
            name = line.split()[0].removeprefix("scenario=")
            if name == "keyed_initial_lineage_100000":
                line = re.sub(r" allocations=\d+", f" allocations={count}", line)
            (raw / "allocation" / f"{name}.txt").write_text(line + "\n")
            lines.append(line)
        (raw / "allocations.txt").write_text("\n".join(lines) + "\n")

    def write_repeats(self):
        for name in budgets.REPEATED:
            line = (self.root / "reference/allocation" / f"{name}.txt").read_text()
            (self.root / f"{name}.txt").write_text("".join(
                f"{role}\t{line}" for order in budgets.ORDERS[1:] for role in order))

    def senders(self, role, amounts):
        name = "scoped_concurrent_senders_32"
        raw = self.root / role
        path = raw / "allocation" / f"{name}.txt"
        original = path.read_text()

        def measured(line, amount):
            return re.sub(r" allocated_bytes=\d+", f" allocated_bytes={amount}", line)

        first = measured(original, amounts[0])
        path.write_text(first)
        aggregate = raw / "allocations.txt"
        aggregate.write_text(aggregate.read_text().replace(original, first))
        repeats = self.root / f"{name}.txt"
        rest = iter(amounts[1:])
        repeats.write_text("".join(
            measured(line, next(rest)) if line.startswith(role + "\t") else line
            for line in repeats.read_text().splitlines(keepends=True)))

    def test_balanced_batches_preserve_every_sample_and_single_launch_peaks(self):
        self.assertEqual(len(budgets.ORDERS), 64)
        for start in range(0, 64, 16):
            orders = budgets.ORDERS[start:start + 16]
            for a, b in (("candidate", "reference"), ("candidate", "control"), ("reference", "control")):
                self.assertEqual(sum(order.index(a) < order.index(b) for order in orders), 8)
        self.senders("reference", [14600] + [13200] * 63)
        self.senders("control", [13200, 14600] + [13200] * 62)
        self.senders("candidate", [13152] * 64)
        self.assertTrue(budgets.compare(self.root)["passed"])
        self.senders("candidate", [13152] * 63 + [16061])
        self.assertFalse(budgets.compare(self.root)["passed"])
        self.senders("candidate", [13152] * 64)
        self.senders("control", [13200] * 64)
        self.assertFalse(budgets.compare(self.root)["controls_passed"])

    def test_one_bad_block_cannot_hide_behind_equal_peaks_or_other_blocks(self):
        for role in ("reference", "control"):
            self.senders(role, [120] + [100] * 63)
        self.senders("candidate", [120] + [100] * 47 + [110] * 16)
        self.assertTrue(budgets.compare(self.root)["passed"])
        self.senders("candidate", [120] + [100] * 47 + [110] * 15 + [111])
        self.assertFalse(budgets.compare(self.root)["passed"])
        for role in ("reference", "control", "candidate"):
            self.senders(role, [100] * 63 + [63089])
        self.assertFalse(budgets.compare(self.root)["passed"])

    def test_incomplete_extra_or_misordered_repeat_records_fail(self):
        path = self.root / "scoped_concurrent_senders_32.txt"
        lines = path.read_text().splitlines(keepends=True)
        for records in (lines[1:], lines + lines[:1], lines[:2][::-1] + lines[2:],
                        [lines[0].replace("logical_operations=32", "logical_operations=31")] + lines[1:]):
            path.write_text("".join(records))
            with self.assertRaises(ValueError):
                budgets.compare(self.root)

    def test_small_regression_below_fixed_ceiling_still_has_a_relative_limit(self):
        self.write("candidate", 110)
        self.assertTrue(budgets.compare(self.root)["passed"])
        self.write("candidate", 111)
        self.assertFalse(budgets.compare(self.root)["passed"])

    def test_candidate_must_match_both_references(self):
        self.write("control", 95)
        self.write("candidate", 104)
        self.assertTrue(budgets.compare(self.root)["passed"])
        self.write("candidate", 105)
        report = budgets.compare(self.root)
        self.assertTrue(report["controls_passed"])
        self.assertFalse(report["passed"])

    def test_collector_launches_the_exact_remainder_and_stops_on_failure(self):
        binaries = {role: self.root / role for role in budgets.ROLES}

        def run(command, *, env, check, **kwargs):
            self.assertTrue(check)
            name = env["RCA_COMPOSITION_ALLOCATION_SCENARIO"]
            self.assertEqual(env["RCA_COMPOSITION_ALLOCATION_SAMPLES"], str(self.manifest[name]["samples"]))
            line = (Path(command[0]) / "allocation" / f"{name}.txt").read_text()
            return subprocess.CompletedProcess(command, 0, stdout=line)

        for name in budgets.REPEATED:
            (self.root / f"{name}.txt").unlink()
        with patch.object(subprocess, "run", side_effect=run) as invoked:
            budgets.collect_repeats(self.root, binaries, {})
            self.assertEqual(invoked.call_count, 2 * 63 * 3)
            self.assertTrue(budgets.compare(self.root)["passed"])

        (self.root / f"{budgets.REPEATED[0]}.txt").unlink()
        with patch.object(subprocess, "run", side_effect=subprocess.CalledProcessError(1, "bench")):
            with self.assertRaisesRegex(RuntimeError, "scoped_concurrent_senders_32.*control.*2"):
                budgets.collect_repeats(self.root, binaries, {})

    def test_control_disagreement_in_either_direction_blocks_a_faster_candidate(self):
        self.write("candidate", 80)
        for count in (90, 111):
            with self.subTest(count=count):
                self.write("control", count)
                report = budgets.compare(self.root)
                self.assertFalse(report["controls_passed"])
                self.assertFalse(report["passed"])

    def test_matching_costs_cannot_override_the_absolute_budget(self):
        for role in ("reference", "control", "candidate"):
            self.write(role, 220091)
        self.assertFalse(budgets.compare(self.root)["passed"])

    def test_failed_zero_or_missing_workload_cannot_pass(self):
        (self.root / "reference/zero-combine.txt").write_text("test failed\n")
        with self.assertRaisesRegex(ValueError, "zero-allocation"):
            budgets.compare(self.root)
        self.write("reference", 100)
        (self.root / "candidate/allocations.txt").write_text("")
        with self.assertRaisesRegex(ValueError, "47"):
            budgets.compare(self.root)
