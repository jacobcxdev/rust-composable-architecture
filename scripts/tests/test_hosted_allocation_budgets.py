"""Challenge allocation limits with synthetic counts for the maintained workloads."""

from pathlib import Path
import re
import sys
import tempfile
import unittest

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

    def test_small_regression_below_fixed_ceiling_still_has_a_relative_limit(self):
        self.write("candidate", 110)
        self.assertTrue(budgets.compare(self.root)["passed"])
        self.write("candidate", 111)
        self.assertFalse(budgets.compare(self.root)["passed"])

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
