"""Check portable allocation limits on a fresh macOS or Windows CI runner."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

import composition_performance as evidence
import composition_runner as runner
import composition_windows_absolute as absolute


def compare(root):
    """Require absolute limits, independent controls, and a comparison per cost."""
    reports = {role: absolute.fixed_allocation_results(root / role)
               for role in ("reference", "control", "candidate")}
    rows = {role: {row["scenario"]: row["value"] for row in report["rows"]}
            for role, report in reports.items()}
    controls = []
    regressions = []
    for name, baseline in rows["reference"].items():
        control = rows["control"][name]
        if max(control, baseline) > evidence.REGRESSION_LIMIT * min(control, baseline):
            controls.append(name)
        if rows["candidate"][name] > evidence.REGRESSION_LIMIT * baseline:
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
    for role in ("reference", "candidate", "control"):
        revision = os.environ["GITHUB_SHA" if role == "candidate" else "REFERENCE"]
        tree = runner.read(["git", "rev-parse", f"{revision}^{{tree}}"], runner.ROOT)
        if shutil.disk_usage(temporary).free < 5 * 1024**3:
            raise SystemExit("Need 5 GiB free for disposable allocation builds")
        raw = output / role
        raw.mkdir()
        print(f"Checking {role} at {revision}", flush=True)
        with tempfile.TemporaryDirectory(dir=temporary) as targets:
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
    result = compare(output)
    (output / "result.json").write_text(json.dumps(result, indent=2), encoding="utf-8")
    if not result["passed"]:
        raise SystemExit("Allocation limit or control failed. See result.json for individual costs.")
    print("All 13 allocation budgets and both comparisons passed.")


if __name__ == "__main__":
    main()
