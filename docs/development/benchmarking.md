# Benchmark RCA

A benchmark measures the cost of a specific piece of work.
Use this guide to measure RCA itself. To improve an application, start with [application performance](../usage/performance.md).

| Your task | Where to start |
| --- | --- |
| Try a workload on your computer | [Run one workload](#run-one-workload). No release equipment is necessary. |
| Investigate a change to RCA | [Compare a change](#compare-a-change). First establish that both versions return the right result. |
| Check a release candidate | [Find the release reference](#prepare-a-release-comparison). If none exists, use the [first-release budget checks](#check-the-first-full-release). |

Run commands from the root of the relevant RCA checkout.

## Run one workload

Start with the [effects example](../../tests/performance-profile/README.md#run-one-workload).
It sends 100 actions to a Store, the part of RCA that owns the program's state.
Each action produces 16 replies.
The program checks the result and prints one JSON record.
The example gives commands for a guarded Mac build and an isolated Linux build. Neither needs a private machine profile.

For a different API, [choose a workload and its Cargo features](../../tests/performance-profile/README.md#choose-a-workload-and-its-features).
For SQLite, [measure writes and live queries](../../crates/rca-sqlite/benches/README.md). A writer's commit and a subscriber receiving the result are separate measurements.
For the cost of compiling RCA in an application, try a [small consumer build](../../benches/compile/README.md).
Running a workload once tells you whether it works, not whether RCA got faster.

## Compare a change

Use the [qualification guide](qualification.md#choose-performance-evidence-for-the-change) to choose an appropriate comparison.
The **candidate** is the code under review. The **reference** is the code you compare it with.
The **controller** runs the same workload on both and evaluates the results.

1. Identify the result that matters to the caller. For example, count completed imports, not requests to start an import.
2. Run both revisions on the same machine. Use the same workload, inputs, compiler, Cargo features, and build settings.
3. Keep each revision's own implementation and locked dependencies. Check that both products do the same useful work.
4. Alternate which revision runs first. Report how much the results vary.
5. If you claim a speedup, measure the time to complete the work or the completed work per second.

Do not scale times between different machines. A busy host can affect the two runs differently.
An unchanged reference compared with an independent build of itself acts as a **control**.
A difference in this comparison cannot come from the proposed code.

**Example: fewer allocations per action.** Build the [profiling program](../../tests/performance-profile/README.md) for both revisions with `deterministic,local,allocations`.
Set `parent_bin` and `candidate_bin` to the absolute paths of the two executables. Run:

```sh
python3 scripts/compare_change_resources.py --baseline-bin "$parent_bin" \
  --candidate-bin "$candidate_bin" --families dispatch
```

Compare the number and size of memory allocations for the same completed actions.
Passing the limit for an increase does not establish an improvement.
Run native latency measurements separately. Counts of allocations or instructions do not measure elapsed time or energy.

### Count instructions

Use this optional comparison to explain a change in Store work. It controls the schedule, not the timing of real concurrent callers.
Use an isolated x86-64 Linux host with an operating-system memory limit, Python 3.11 or later, and Callgrind. The collector needs both `valgrind` and `callgrind_annotate` on `PATH`.
Keep at least 20 GiB of disk space free.
From each product checkout, build the [nine fixed Store workloads](../../tests/performance-profile/README.md#controlled-store-costs) in separate target directories:

```sh
rustup run 1.100.1 cargo build --locked --release \
  --manifest-path tests/performance-profile/Cargo.toml --bin controlled_cost
```

Set `referenceBin` and `candidateBin` to the two executable paths. Set `output` to a new directory under an existing parent. Run:

```sh
python3 scripts/profile_controlled_cost.py \
  --reference "$referenceBin" --candidate "$candidateBin" --output "$output"
```

The program checks action order, final state, completed work, and destruction of the owners.
Each unchanged executable must reproduce its instruction totals and function counts.
A control adds work without changing the answer. If the counts do not rise, the comparison fails.
For controlled task costs, use the [separate task profiler](../../tests/performance-profile/README.md#native-task-and-fold-costs).

### Investigate cancellation or a slow build on Windows

Use these optional checks to investigate a change before release qualification.
Use the [guarded Windows host](#measure-on-windows). Retain the guard's receipt for the controller and all children.
Both checks use both run orders and an unchanged control. Neither can qualify a release.

**Cancellation.** Set `output` to a new directory on a volume with more than 20 GiB free.
Set `bindings` to the reviewed [build record](../../scripts/composition_cancellation_exposure.py) for the candidate and two independent reference builds.
Set `trustedDigest` to its independently recorded SHA-256 digest. Inside the guarded job, run:

```powershell
python -B scripts/composition_cancellation_exposure.py capture $output --builds $bindings --builds-sha256 $trustedDigest
```

Record the SHA-256 digest of `capture.json` outside the output directory. Set `captureDigest` to that digest for replay:

```powershell
python -B scripts/composition_cancellation_exposure.py replay $output --builds $bindings --builds-sha256 $trustedDigest --capture-sha256 $captureDigest
```

The result measures median removal cost over at least 1,024 operations per process, not the slowest requests.
Use `--witnessed-candidate` on capture and replay only for the deliberately delayed control.

**Clean build.** Set `base` and `head` to the full signed reference and candidate commits.
Set `output` to a new directory outside the checkout. Keep at least 24 GiB free throughout collection.
To compare the example that generates child paths with macros, run:

```powershell
python -B scripts/composition_compile_portfolio.py --base $base --candidate $head --fixture composed-macro --output $output --collect-only
```

The check starts eight single-job Cargo commands from empty targets. With `--collect-only`, exit zero means only that collection finished.
After the guard finishes normally, read `screen.json`. Require `decision: pass`. A missing or inconclusive decision does not pass.

If the first result is inconclusive, the [compile comparison](../../scripts/composition_compile_portfolio.py) permits one fresh confirmation.
Keep the same fixture, revisions, guard settings, 24 GiB reserve, and limit. Set `newOutput` to a new directory.
Set `firstScreen` to the original `screen.json` and `firstDigest` to its independently recorded digest:

```powershell
python -B scripts/composition_compile_portfolio.py --base $base --candidate $head --fixture composed-macro --output $newOutput --collect-only --confirm $firstScreen --confirm-sha256 $firstDigest
```

The confirmation runs up to twenty fresh blocks. It can stop once the candidate can no longer pass.
A failed candidate with an unstable control does not establish the cause. Read the saved decision after the guard finishes.

## Prepare a release comparison

Release checks use fixed budgets on macOS and Windows. Later releases also need comparisons for the [affected workloads](qualification.md#select-the-release-workloads).
The runtime suite measures the Store, effects, scheduling, and shutdown.
The composition suite measures the cost of combining features, including the cost to build applications.
A platform result cannot qualify another platform.

1. Use clean checkouts. Before running any code on a release machine, review the exact source. Check free space on the build, scratch, and output volumes. Allow for the independent builds and retained measurements, and leave the operator's disk reserve free.
2. Use the measured candidate as the controller for this procedure.
   Record the full signed commit for each role. Release-bound Windows runtime replay requires the measured candidate checkout.
3. From a checkout with the remote tags available, find the previous full release:

   ```sh
   python3 scripts/release_baseline.py revision
   ```

   The resolver checks GitHub and crates.io. If it returns a commit, use that signed release and its lockfile as the reference.
   If the checkout is the signed candidate tag, pass `--candidate-tag "$tag"`, where `tag` names that tag.
   Set `RCA_QUALIFICATION_TAG` to the candidate tag for that capture.

   If the resolver returns `none`, report “no prior released runtime”. Follow the [first-release budget checks](#check-the-first-full-release).
   If the lookup fails, stop. A failed lookup does not mean that no release exists.

4. For a later release, [record the decision](qualification.md#record-the-decision) for each workload, platform, and metric.
   If the last measurement predates the reference, check the cumulative change since that anchor too.
   If intermediate changes can affect the result, include a separate comparison against the anchor.
5. Before measurement, record the useful results, limits, controls, run order, and stopping rules.
   If the published reference completes equivalent work, compare costs. For new work, report costs without a relative claim.
   If a result is inconclusive, use only the extension its rules permit. Do not discard slow runs or retry for a pass.

### Choose how to measure a later release

For portable checks, you can run [Focused qualification](../../.github/workflows/qualification.yml) manually on the reviewed commit on `main`.
Select a scope for both macOS and Windows:

| Scope | Evidence |
| --- | --- |
| `build` | A clean release build and selected runtime tests. It also builds the four consumers from scratch on each revision and reports file sizes. |
| `allocations` | All 13 fixed limits and a comparison with the published reference. A second reference build checks repeatability. The workloads and budgets must match. |
| `sqlite` | Worker tests and [commit, delivery, and shutdown measurements](../../crates/rca-sqlite/benches/README.md) on the candidate. |
| `all` | All three checks, not the full native suites. |

Check the recorded commits, inputs, and individual results. A run on a pull request tests the workflow, not the release commit.
The build log shows the combined Cargo build and the sizes before any separate stripping step.
It does not establish individual build times or machine-specific limits. Allocation counts cannot replace timing, memory, or CPU measurements.

Two allocation workloads depend on when threads run: 32 concurrent senders and one output mapped through 16 layers.
All three builds use the same verified fixture. Before counting allocations, the 32 senders meet at the start barrier once to initialise its lock.
They wait there again for the measured start. All 32 sends and their completions still count.
For each workload, the focused check runs each executable in 64 fresh processes. The first launch counts.
It rotates the order of the candidate and the two reference builds, then reverses each order.
Every launch must meet its fixed limits. No launch can be dropped or retried.

Compare allocation counts and bytes separately. Check each of four consecutive groups of 16 launches, then check the most expensive single launch for each build.
Each group covers 512 committed sends or 1,600 mapped outputs per build.
For each comparison, the two references must agree within 10% in both directions. The candidate must be within 10% of the lower cost or better.
This compares equal amounts of work and the worst observed cost, not the order in which the operating system ran individual threads.

For each affected machine-specific metric, use the required hardware and controls. Supply the [runner profile](#supply-the-private-runner-profile) where required.
If the controller requires a complete suite, run that suite. Do not filter its results or count a partial capture as a pass.

For example, a macro can increase build time without a change in runtime behaviour.
Compare the affected [consumer builds](../../benches/compile/README.md) and stripped executables.
If the expansion changes the code that runs, include the affected runtime workloads too.

### Check the first full release

The first full release must meet all 13 allocation limits on both macOS and Windows.
On each approved runner, use the signed candidate. Run all 47 allocation workloads and both zero-allocation tests.
If a required result is missing or exceeds its limit, the release does not pass.
Record a guard stop as an incomplete run, not a measured failure.

A pre-merge check measures the pull request, not the signed squash commit on `main`.
After a squash merge, run the checks below on that commit on both platforms.

There is no earlier released runtime to compare. Keep development measurements of runtime, clean-build time, and executable size as observations.
They do not set limits for the first release. Do not report a development comparison as a release regression or a pass.

A comparison between independent builds of the same code tests repeatability, not release-to-release performance.
Keep failed controls and deliberately slowed trials with the benchmark records. Neither changes a fixed budget.
After publication, [record the signed release](releasing.md#record-the-performance-baseline) as the reference for the next release.

On macOS, [supply the approved profile](#supply-the-private-runner-profile). From a clean, signed candidate checkout, run:

```sh
output=target/qualification-evidence/composition/first-absolute
scripts/qualify-composition-performance.sh --memory-limit-gib 2 "$output"
scripts/qualify-composition-performance.sh --verify-first-release-absolute "$output"
```

Use a new output directory. The first command measures the candidate without building a reference.
The second reads the saved observations and checks all 13 allocation limits again.

If memory pressure prevents a workload from starting, the Mac guard can wait up to five minutes.
An earlier command deadline still applies. The guard records each refusal and checks the host again before it starts the workload.
Once the workload starts, a guard stop ends the capture. The controller does not repeat the measurement.

On Windows, use the [guarded native host](#measure-on-windows). Set `$output` to a new directory and `$revision` to the signed candidate commit.

```powershell
python -B scripts/composition_windows_absolute.py capture $output
```

Record the printed SHA-256 digest outside the capture directory. Set `$digest` to that value, then replay the results:

```powershell
python -B scripts/composition_windows_absolute.py replay $output --revision $revision --sha256 $digest
```

Both commands must report `passed: true`. A replay can reproduce a failure; it does not turn it into a pass.
Also check the host guard receipt for this capture. It must identify the same command and output, show that physical and committed memory stayed within the required limits, and record a successful exit. The allocation report alone cannot establish that.

### Reuse a measured PR after merge

This procedure applies only to the first release's fixed allocation limits for a merge with two parents.
For a squash merge, [measure the signed commit directly](#check-the-first-full-release). Do not use `--reuse-for`.
This procedure does not apply to later timing or size comparisons.
Keep the clean checkout of the measured PR head. Fetch `origin/main` there after merge.
Set `merged` to the full commit ID from `git rev-parse refs/remotes/origin/main`.
Git must recognise both signing keys. For a web merge, use [GitHub's public signing key](https://github.com/web-flow.gpg).
Use the original captures and Windows result digest from the preceding section.

On macOS:

```sh
scripts/qualify-composition-performance.sh --verify-first-release-absolute "$output" --reuse-for "$merged"
```

On Windows, keep `$revision` set to the **measured PR head**, not the merge:

```powershell
python -B scripts/composition_windows_absolute.py replay $output --revision $revision --sha256 $digest --reuse-for $merged
```

The verifier checks both signatures and trees. The merge's second parent must be the measured PR head.
It compares the archived workload files because Git can insert a commit ID during export.
It replays the original measurements and limits. Check both results and the guard receipts.
Record both commit IDs with the replay results. Do not edit the captures or report a new measurement on the merge.
If the source identity does not match, measure the merged tree. If a measurement failed, investigate the failure.

### Supply the private runner profile

The public rules specify the work, comparisons, allocation limits, and required measurements.
A **runner profile** identifies the approved machine. For a release comparison, the previous release supplies the timing and size limits, not the profile.
The macOS runtime, both composition suites, and the Windows support collector check the relevant profile.
The Windows runtime collector instead records the machine. A final comparison matches its record to the other two Windows records.

Set `RCA_RUNNER_PROFILE_DIR` to an absolute directory outside the checkout.
Use the operator's approved `macos.json` or `windows.json`. The controller checks the file's SHA-256 digest, a fingerprint of its exact bytes.
If the profile is missing or changed, stop. Do not use local timings as release evidence.
Keep the profile, raw output, and traces outside Git.

### Measure composition

The [macOS rules](../../benches/performance/composition-macos.json) and [Windows rules](../../benches/performance/composition-windows.json) fix the workloads and run order.
The [budget table](../../benches/performance/composition-budgets.json) covers ten runtime timings, four compile times, six executable sizes, and thirteen allocation limits.
Three allocation limits require zero. Run the allocation workloads and both Windows zero-allocation tests.

In `scoped_concurrent_senders_32`, each producer counts a successful send after the Store commits the action.
It then waits for the work that the action started. The benchmark checks both counts and the final state.

In a complete composition run, the controller compares the candidate with the reference.
It also compares two independent reference builds with each other.
Both comparisons and every absolute check must pass. A missing sample or a failed control invalidates the comparison.
If the two reference builds disagree, the run cannot tell you whether the candidate changed performance.
Clean builds start from empty targets. An empty target does not clear the operating system's file cache.
Measure the size of the stripped executable, not the unstripped build.

On macOS and in a [complete Windows run](../../benches/performance/composition-windows-complete.json), use the previous published release.
The controller sets limits from the second independent reference build (`reference-b`) in that same run. It never uses candidate results to set limits.
Time cannot exceed the reference median times 1.10. Throughput cannot fall below the reference median divided by 1.10.
For stripped executable size, the limit is the reference size times 1.10, rounded up to a whole byte.
The thirteen allocation limits stay fixed for both builds.

For either composition suite, use a fresh shell without compiler wrappers, profile overrides, or Cargo target settings.
The [controller](../../scripts/composition_runner.py) rejects inherited settings such as `RUSTC`, `RUSTDOC`, and `RUSTFLAGS`.
Choose a **new** output directory below `target/qualification-evidence/composition`. It must not exist when the run starts.

### Measure on macOS

Run the commands from the candidate checkout. Use Xcode Instruments for the CPU profiles and the [Cargo memory guard](../../CONTRIBUTING.md#build-memory-safety).
The guard runs the complete runtime capture with one Cargo job and no compiler cache.
Before you start, select a timeout and allow for the guard's memory reserve. Do not bypass a stopped guard.

**Runtime comparison with a released reference.** Set `reference` to the verified reference commit. Set `timeoutSeconds` to a whole-run limit based on a previous run on that machine, with time for both builds and profiles. Use fresh receipt and result paths:

```sh
mkdir -p target/qualification-evidence
python3 scripts/guard_cargo_memory.py \
  --receipt target/qualification-evidence/qualification-memory.json \
  --timeout "${timeoutSeconds:?set a whole-run timeout in seconds}" --qualify-performance -- \
  target/qualification-evidence/candidate.json "$reference" target/qualification-evidence/reference.json
```

The [collector](../../scripts/qualify-performance.sh) checks the machine, power settings, tools, source, and inputs.
For each workload it runs the candidate and reference in pairs. Half run the reference first and half run the candidate first.
The [stopping rules](../../scripts/native_performance_rows.jq) are fixed before measurement. Every workload also gets six separate allocation pairs.

| Normal pairs | Workloads |
| --- | --- |
| 192 | `independent_stores/multi/2`, `independent_stores/multi/8`, `payload/large_action`, `observation/fanout/8`, `observation/slow`, `action_task/finish`, `action_task/cancel`, `shutdown/graceful`, and `shutdown/abortive` |
| 10 | The four shutdown workloads that measure peak memory |
| 42 | `deterministic/budget` |
| 42 or 192 | All other workloads in a comparison with a released reference |

For a workload with two possible counts, the controller checks ranks 5 and 17 of 21 pairs per order at pair 42.
If the timing result is inconclusive and the CPU, task poll, and memory checks pass, the controller continues to 192 pairs.
It keeps the original observations and alternates launch order in the same capture.
It then checks ranks 37 and 60 of all 96 ratios per order. A second inconclusive result blocks qualification. There is no third check.
CPU, task polls, and memory use only the original 42 pairs for these workloads.

The nine fixed 192-pair workloads use ranks 37 and 60 once. The scheduler budget uses ranks 6 and 16 once.
First-release controls keep their fixed counts and bounds. The 1.10 limit is unchanged.
Assuming independent samples from the same distribution within each order, the two checks together have a one-sided error bound of 1.282% per order, below the original single check's 1.331%.
Do not append pairs to an earlier capture or reinterpret it under the new rules.

The scheduler-budget workload creates a fresh scheduler for each sample and runs it to its poll limit. Each process completes all 10,000 samples before the other process starts.
The controller also collects CPU profiles for four and eight concurrent producers. Open the two `.trace` files in Instruments. Open the JSON file listed under **Allocation** in the report in a local DHAT viewer. Do not run the underlying shell collector directly.

After the guard succeeds, replay the comparison from the same controller checkout:

```sh
scripts/compare-performance.sh \
  target/qualification-evidence/reference.json target/qualification-evidence/candidate.json
```

**Composition comparison with a released reference.** Set `referenceCheckout` to a separate clean checkout at the reference commit, not the commit ID.
Set `output` to the new composition directory. Run:

```sh
scripts/qualify-composition-performance.sh --check-prerequisites
scripts/qualify-composition-performance.sh --mode candidate-reference "$output" "$referenceCheckout"
```

The first command checks the required tool versions, including the checkout's [cargo-bloat installation](../../CONTRIBUTING.md#coverage-evidence).
The second guards preparation and measurement and runs both comparisons in one capture.
Require `passed: true` in the combined `complete.json` and matching guard receipts.

By default, a macOS memory warning stops the comparison.
If previous measurements show that each command and its children fit within one GiB, you can opt into a bounded comparison.
Keep the same inputs and use a new output directory:

```sh
scripts/qualify-composition-performance.sh --mode candidate-reference \
  --memory-limit-gib 1 --allow-memory-warning "$output" "$referenceCheckout"
```

This option requires a published reference and one Cargo job. It applies to both comparisons, including preparation and diagnostics.
The watchdog waits 100 milliseconds between checks. It stops on critical or unknown pressure, at one GiB of measured process memory, or below five GiB of estimated host headroom.
It records the highest pressure and lowest headroom it observed. Memory can grow between checks, and the estimate includes file-backed pages that may not be immediately available.
This is not a hard memory cap. Use an isolated machine for an unfamiliar build.
The option changes neither the workloads nor the pass criteria. A stopped run remains incomplete.

Each isolated process measures one workload and reports its median time.
Brief bursts of other work can distort a median taken over too few samples.
The [macOS protocol](../../benches/performance/composition-macos.json) sets the same sample count for both builds: 8,192 for effect mapping, 128 for descendant cancellation, 512 for concurrent senders, and 4,096 for each other runtime workload.
Each sample measures one iteration. For concurrent senders, that means one batch of 32 sends.
Divan's five-second limit applies to measurement, not the whole process. Both capture and replay reject a result if the sample or iteration count differs from the plan.
More samples improve the estimate inside a process. They do not count as more independent launches.

Each comparison starts with the same 20 paired blocks for every workload.
After validating every block, the controller compares the median of the first 20 candidate observations with the limit from the first 20 `reference-b` observations.
Cold builds stop at 20 pairs. All nine runtime workloads continue to 192 fresh process pairs each.
The controller fixes the extra launch orders before measurement, using the same seed with labels 11 to 96 for each order. Neither the workload nor the arguments change.

For each launch order, the evaluator sorts the slowdown ratios from smallest to largest. It uses ranks 37 and 60 of 96 for runtime workloads and ranks 2 and 9 of 10 for cold builds.
It takes the geometric mean across orders and applies the 1.10 limit, in both directions for the independent reference comparison.
Assuming independent, identically distributed observations within each order and continuous positive ratios, the joint coverage of each one-sided bound is at least 98.15% for runtime workloads and 97.85% for cold builds.
Both comparisons require every scheduled pair, even if the first 20 would pass.

Before and after each command, the controller reads macOS CPU counters twice, once on each side of the process, temperature, and load checks.
It records both readings and the share of time the CPUs were busy. This measures background load, not the command's CPU time.

If macOS reports an elevated temperature before a command, the controller waits up to one minute for a normal reading.
It records each reading and does not start the command while the temperature is elevated.
If a reading during or immediately after the command shows an elevated temperature, the capture stops. It does not repeat the measurement.

### Measure on Windows

Use a Visual Studio Developer shell on the approved Windows host. Only its operator runs these captures.
Use the operator's Windows Job Object: it limits the controller and its children to two GiB of committed memory.
Closing the job stops its processes. Reserve four GiB each of available physical memory and unused commit capacity for the host.
The commands below do not supply this outer guard. Without it, request the operator's results instead.

**Tools.** The size check requires the standard x64 Windows build of CPython 3.12 or later in the 3.x series and the [pinned LIEF wheel](../../scripts/windows_strip.py). Free-threaded Python builds do not pass the check.
LIEF removes debug information from an executable. It is not an RCA dependency.
Set `RCA_WINDOWS_LIEF_WHEEL` to the wheel's absolute path after checking its SHA-256 digest. Set `RCA_WINDOWS_LIEF_SITE` to the absolute path of a new installation directory. Neither path may be a symlink.

```powershell
python -m pip install --no-index --no-deps --no-compile --target $env:RCA_WINDOWS_LIEF_SITE $env:RCA_WINDOWS_LIEF_WHEEL
python -B scripts/composition_runner.py --platform windows --windows-complete --check-prerequisites
```

**Runtime comparison with a released reference.** Prepare normal and allocation-counting executables for both the native runtime and the deterministic test runtime.
For a runtime comparison, each product needs all four executables. This comparison is not a first-release budget check.
The [collector](../../scripts/capture-windows-performance.py) consumes eight executable paths and a source/build receipt. It does not create those inputs.
The receipt identifies the four source inventories, exact Cargo commands, transcripts, toolchain, and executable hashes.
For native measurement copies, exclude the `rca-test` development dependency. For the deterministic runtime, retain the original dependency graph.
Do not change production Rust source or the locked dependency versions.

Set each executable variable below to its corresponding full path. Set `buildReceipt` to the checked receipt.
Set `jqPath` to the path to the `jq` executable. Set `native` to a new output directory.
From the controller checkout, run these commands inside the guarded job:

```powershell
python -B scripts/capture-windows-performance.py --experimental-rank `
  --candidate-normal $candidateNormal --candidate-allocation $candidateAllocation `
  --reference-normal $referenceNormal --reference-allocation $referenceAllocation `
  --candidate-deterministic-normal $candidateDeterministic --candidate-deterministic-allocation $candidateDeterministicAllocation `
  --reference-deterministic-normal $referenceDeterministic --reference-deterministic-allocation $referenceDeterministicAllocation `
  --metadata $buildReceipt --jq $jqPath --output $native
python -B scripts/capture-windows-performance.py --verify-experimental-rank $native --release-reference --jq $jqPath
```

The full runtime comparison requires all [54 workloads](../../benches/performance/scenarios.txt). A conclusive rejection stops the capture, so a failed result need not contain later workloads.
For each workload, the collector can stop sampling once the remaining permitted observations cannot change the decision.
For comparisons with a previous release, start with 42 normal pairs. The scheduler budget keeps its ten pairs. Allocations keep their six.
For the other workloads, sort the timing ratios in each launch order. At 42 pairs, rank 6 of 21 still sets the lower bound for rejection.
Passing requires the stricter upper bound at rank 17 rather than 16. These bounds use the same 1.10 limit.

Only if timing is inconclusive and the other normal checks pass, continue the same capture to 192 pairs.
Keep the first 42 pairs for CPU, task polls, and memory. Use all 192 for timing, with ranks 37 and 60 of 96 per order.
There is no intermediate decision or third check. Do not extend an old capture, a rejection, or a same-source control.
Replay checks the original decision before it accepts the extra pairs.

With independent samples from the same distribution in each order, the two checks together bound the risk of a false pass
at 1.282% per order, below the previous 1.331%. Keeping the original rejection rule gives a separate false rejection bound of 2.252% per order.
Require `numerical_decision: pass`. A successful replay of a failing result is not a pass.

**Composition.** Set `subject` and `referenceCheckout` to the clean candidate and reference checkout paths. Preserve Git line endings in both (`core.autocrlf=false`).
Set `subjectSha` and `controllerSha` to the recorded candidate and controller commit IDs respectively.
Set `composition` to the new composition directory. From the controller checkout, run:

```powershell
python -B scripts/composition_runner.py --platform windows --windows-complete --experimental-rank --subject $subject --expected-subject $subjectSha --expected-controller $controllerSha $composition $referenceCheckout
python -B scripts/composition_runner.py --verify-experimental-rank $composition --expected-subject $subjectSha --expected-controller $controllerSha
```

Each block includes an independent reference control. Isolated runtime workloads retain their two-second measurement window.
The effect-map test at depth 16 measures a completed Store action after its output has passed through 16 mappings. More operations in the same process cannot measure variation between launches. For this test only, each comparison allows 64 fresh process pairs, 32 in each launch order. Other runtime workloads and clean builds keep their existing limits. More process pairs do not mean more clean builds.
Require `decision: pass` for the complete capture. The result cannot authorise a release by itself.
The final input check requires the records from both `--experimental-rank` commands. Fixed-count output is not a substitute.

**Additional measurements.** Use the [support collector](../../scripts/capture_windows_support.py) with the candidate's original build inputs and executable paths.
Use its `--help` for the source manifest, build receipt, tools, revision, and output parameters.
For separate source builds, also supply the independently recorded `--source-build-sha256`.
Require a clean build, stripped executable sizes, idle working set, five benchmark suites, and the asynchronous-effect allocation profile.

The collector writes two commands to `cpu_profiles.required_commands` in `support.json`. It does **not** capture their CPU samples.
Run those commands separately under Windows Performance Recorder. One uses four concurrent producers and the other uses eight.
Keep CPU samples attributed to each measured process. A trace hash alone does not identify whose CPU time it contains.
Keep profiling runs separate from normal latency measurements.

**Match all three records.** Set `support` to the **file** `support.json`, not its directory.
Set `referenceSha` to the full reference commit. Reuse the native and composition directories from this run:

```powershell
python -B scripts/check_windows_performance_inputs.py --native $native --composition $composition --support $support --controller $controllerSha --subject $subjectSha --reference $referenceSha
```

This check compares source, host, and toolchain identities. It does not decide whether all costs passed or whether both CPU profiles are present.
For full Windows qualification, require both numerical passes, the support measurements, both CPU profiles, and successful guard receipts.

## Read and retain the result

The [runtime evaluator](../../scripts/native_performance_rows.jq) checks the applicable metrics against the 1.10 ratio.
It combines paired results separately for each run order, then takes their geometric mean.
The median describes a typical observation. The 99th percentile (p99) describes the slow end of the distribution.

**How to read a timing decision.** Each process measures 10,000 batches. Those batches give one process-level result, not 10,000 independent comparisons.
The evaluator compares fresh pairs of processes in both launch orders. For median latency, p99 latency, and throughput, it uses the spread across pairs to bound the slowdown. For throughput, fewer operations per second means a higher slowdown ratio.

| Evidence against the 10% limit | Decision |
| --- | --- |
| The upper bound is at most 1.10×. | Pass this timing check against the previous release. |
| The lower bound is greater than 1.10×. | The measured cost exceeds the limit. |
| The bounds span the limit. | Inconclusive. Do not qualify the release. |

For example, a p99 estimate of 1.11× with bounds from 1.00× to 1.29× proves neither a pass nor a slowdown. Two builds of the same source must agree in **both** directions: neither should appear more than 1.10× slower than the other. A failed control, even an apparent speedup, is not evidence of a change in RCA. Investigate the host or method before repeating the run. Do not discard an unfavourable launch, retry until the run passes, or widen the limit.
When the controller stops at the first blocking check, more observations cannot turn that run into a pass. Checks it did not reach have no result. The bounds assume that fresh launch pairs represent the workload; they do not correct a systematic difference between machines or executables.
Only the three timing measures use these bounds. CPU counters, memory, and allocations keep their own checks. A bound applies to one timing measure, not the whole suite at once.

| Measurement | What it does and does not show |
| --- | --- |
| Latency and throughput | Time per completed operation and completed work per second. Count the useful work, not just outer loops. |
| CPU and scheduler | Cycles and retired instructions count different things. `task_wakes` counts scheduler poll activations, not operating-system context switches. |
| Allocation | Separate instrumented runs use DHAT to count allocated blocks, bytes, and peak live heap. They do not measure normal latency. |
| Process memory | macOS reports maximum resident memory and peak footprint. Windows reports peak working set and peak commit charge. These measures are not equivalent across platforms. |
| Shutdown | The fixed-live and bounded-burst cases check memory. Rapid create/drop checks the other costs. Peak live heap does not replace process memory. |
| Build | On macOS, `/usr/bin/time -lp` separates elapsed time, user CPU time, and system CPU time. Maximum resident size is the largest process, not the concurrent total for Cargo and rustc. |

Record a rounded zero as zero, not a positive value chosen for a ratio.
For an incremental build, record the edit and the existing build state. For a clean build, start with an empty target.
Keep the private profile and digest, signed source identities, tool versions, workload rules, ordered samples, and guard receipts together.
Retain failures. Before sharing traces, remove private paths and machine details from the copy you share.
Reuse reference binaries only with independent records of their provenance and hashes. Do not cache a release decision.

**Historical replay.** Replay reproduces a decision from saved data. It does not measure new code.
Fetch the signed, published release tag. Set `tag` to its name. Unset `RCA_QUALIFICATION_TAG` before historical replay.
Use the original inputs, approved profile, and guard receipt at their recorded paths.
For the first full release, use the checkout and output directories of the **measured** commit.
If the tag points directly to that commit, use the commands below.
If the release reused PR measurements, use the [reuse commands](#reuse-a-measured-pr-after-merge) with the tagged merge as `merged`.
Add `--replay-release "$tag"` on macOS or `--replay-release $tag` on Windows. This checks the published release, not today's tip of `main`.
On macOS, use:

```sh
scripts/qualify-composition-performance.sh --verify-first-release-absolute "$output" --replay-release "$tag"
```

On Windows, use the recorded commit and result digest:

```powershell
python -B scripts/composition_windows_absolute.py replay $output --revision $revision --sha256 $digest --replay-release $tag
```

For later releases, use the measured candidate checkout for runtime replay. For Windows composition replay, use its recorded controller checkout.
On macOS, set `referenceJson` and `candidateJson` to their recorded file paths:

```sh
scripts/compare-performance.sh --replay-release "$tag" "$referenceJson" "$candidateJson"
```

On Windows, keep the native and composition directories and their recorded commit IDs:

```powershell
python -B scripts/capture-windows-performance.py --verify-experimental-rank $native --replay-release $tag --jq $jqPath
python -B scripts/composition_runner.py --verify-experimental-rank $composition --replay-release $tag --expected-controller $controllerSha --expected-subject $subjectSha
```

Historical replay checks the published sources for the old comparison, not the current candidate.
Do not use `--release-reference` and `--replay-release` together.
