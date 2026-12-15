"""Check portable allocation limits on a fresh macOS or Windows CI runner."""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile

import composition_performance as evidence
import composition_runner as runner
import composition_windows_absolute as absolute


ROLES = ("reference", "candidate", "control")
REPEATED = ("scoped_concurrent_senders_32", "effect_map_depth_16_outputs_1")
BLOCK = 16


def launch_orders():
    """Rotate the starting role and reverse each triple to balance every pair."""
    for pair in range(4 * BLOCK // 2):
        index = pair % len(ROLES)
        order = ROLES[index:] + ROLES[:index]
        yield order
        yield order[::-1]


ORDERS = tuple(launch_orders())


def collect_repeats(root, binaries, env):
    """Keep the initial observations. Run only the two schedule-sensitive cases again."""
    manifest = evidence.validate_allocation_manifest(evidence.DEFAULT_ALLOCATION_MANIFEST)
    for name in REPEATED:
        settings = {**env, "RCA_COMPOSITION_ALLOCATION_SCENARIO": name,
                    "RCA_COMPOSITION_ALLOCATION_SAMPLES": str(manifest[name]["samples"])}
        with (root / f"{name}.txt").open("x", encoding="utf-8") as log:
            for index, order in enumerate(ORDERS[1:], 2):
                for role in order:
                    label = f"{name}: {role} launch {index}"
                    try:
                        result = subprocess.run([str(binaries[role])], env=settings, check=True,
                                                stdout=subprocess.PIPE, text=True, timeout=30)
                    except subprocess.SubprocessError as error:
                        log.write(f"{label} failed: {error.stdout!r}\n")
                        raise RuntimeError(label) from error
                    log.write(f"{role}\t{result.stdout}")
                    if len(result.stdout.splitlines()) != 1 or not result.stdout.endswith("\n"):
                        raise ValueError(f"malformed output from {label}")


def repeated_counts(root, reports):
    """Require the predeclared launch order, workload, sample count, and operation count."""
    manifest = evidence.validate_allocation_manifest(evidence.DEFAULT_ALLOCATION_MANIFEST)
    for name in REPEATED:
        workload = manifest[name]
        pattern = re.compile(
            rf"scenario={name} samples={workload['samples']} logical_operations={workload['logical_operations']} "
            r"allocations=(\d+) allocated_bytes=(\d+) retained_bytes=\d+ peak_live_bytes=\d+")
        lines = (root / f"{name}.txt").read_text(encoding="utf-8").splitlines()
        expected = (role for order in ORDERS[1:] for role in order)
        extra = {role: [] for role in ROLES}
        for role, line in zip(expected, lines, strict=True):
            actor, _, record = line.partition("\t")
            match = pattern.fullmatch(record)
            if actor != role or not match:
                raise ValueError(f"invalid allocation repeat for {role}: {name}")
            extra[role].append(tuple(map(int, match.groups())))
        for role, report in reports.items():
            rows = {row["scenario"]: row for row in report["rows"]}
            for index, metric in enumerate(("allocations", "allocated_bytes")):
                row = rows[f"allocation/{name}/{metric}"]
                values = [row["value"], *(pair[index] for pair in extra[role])]
                row["blocks"] = [sum(values[i:i + BLOCK]) for i in range(0, len(values), BLOCK)]
                row["maximum"] = max(values)
                row["passed"] = row["maximum"] <= row["absolute_budget"]
                report["passed"] &= row["passed"]


def compare(root):
    """Require absolute limits, independent controls, and a comparison per cost."""
    reports = {role: absolute.fixed_allocation_results(root / role) for role in ROLES}
    repeated_counts(root, reports)

    def costs(role):
        for row in reports[role]["rows"]:
            name = row["scenario"]
            if "blocks" in row:
                for i, total in enumerate(row["blocks"], 1):
                    yield f"{name}/block-{i}", total
                yield f"{name}/maximum", row["maximum"]
            else:
                yield name, row["value"]

    rows = {role: dict(costs(role)) for role in ROLES}
    controls = []
    regressions = []
    for name, baseline in rows["reference"].items():
        control = rows["control"][name]
        if max(control, baseline) > evidence.REGRESSION_LIMIT * min(control, baseline):
            controls.append(name)
        if rows["candidate"][name] > evidence.REGRESSION_LIMIT * min(control, baseline):
            regressions.append(name)
    return {
        "passed": not controls and not regressions and all(r["passed"] for r in reports.values()),
        "controls_passed": not controls, "unstable": controls, "over_limit": regressions,
        "limit": evidence.REGRESSION_LIMIT, "reports": reports,
    }


class HostedJob:
    """Run the existing allocation collector only on disposable hosted runners."""

    @staticmethod
    def run(command, log, root, env):
        log.parent.mkdir(parents=True, exist_ok=True)
        with log.open("xb") as output:
            subprocess.run(command, cwd=root, env=env, stdout=output, check=True)


def main():
    if os.environ.get("RUNNER_ENVIRONMENT") != "github-hosted":
        raise SystemExit("Use the guarded native controller outside GitHub-hosted CI")
    if runner.read(["git", "rev-parse", "HEAD"], runner.ROOT) != os.environ["GITHUB_SHA"]:
        raise SystemExit("Candidate checkout differs from the workflow revision")
    protocol = evidence.load_protocol(
        runner.WINDOWS_PROTOCOL if os.name == "nt" else runner.CURRENT_PROTOCOL)
    temporary = Path(os.environ["RUNNER_TEMP"]).resolve()
    output = temporary / "allocation-results"
    output.mkdir()
    env = {**os.environ, "RUSTUP_TOOLCHAIN": "1.100.1"}
    with tempfile.TemporaryDirectory(dir=temporary) as images:
        binaries = build_and_measure(output, Path(images), env, protocol)
        collect_repeats(output, binaries, env)
    result = compare(output)
    (output / "result.json").write_text(json.dumps(result, indent=2), encoding="utf-8")
    if not result["passed"]:
        raise SystemExit("Allocation limit or control failed. See result.json for individual costs.")
    print("All 13 allocation budgets and both comparisons passed.")


def build_and_measure(output, images, env, protocol):
    """Build each role independently and keep only its exact executable for the repeats."""
    binaries = {}
    for role in ROLES:
        revision = os.environ["GITHUB_SHA" if role == "candidate" else "REFERENCE"]
        tree = runner.read(["git", "rev-parse", f"{revision}^{{tree}}"], runner.ROOT)
        if shutil.disk_usage(images).free < 5 * 1024**3:
            raise SystemExit("Need 5 GiB free for disposable allocation builds")
        raw = output / role
        raw.mkdir()
        print(f"Checking {role} at {revision}", flush=True)
        with tempfile.TemporaryDirectory(dir=images) as targets:
            root = Path(targets) / "src"
            source = runner.stage_source(runner.ROOT, {"revision": revision, "tree": tree}, root, protocol)
            runner.write_json(raw / "source.json", source)
            args = (root, env, HostedJob, "cargo")
            _, binary = absolute._run_allocations(raw, Path(targets) / "bench", *args)
            absolute._run_zero_tests(raw, Path(targets) / "test", *args)
            runner.validate_staged_source(raw / "source.json")
            identity = {"revision": revision, "lock": evidence._sha256(root / "Cargo.lock"),
                        "benchmark": evidence._sha256(binary)}
            (raw / "inputs.json").write_text(json.dumps(identity), encoding="utf-8")
            binaries[role] = images / (role + binary.suffix)
            shutil.copy2(binary, binaries[role])
            if evidence._sha256(binaries[role]) != identity["benchmark"]:
                raise ValueError("allocation benchmark changed before repeated measurements")
    return binaries


if __name__ == "__main__":
    main()
