# Publish RCA to crates.io

Use this procedure to publish a reviewed RCA release to the Rust package registry.
It requires access to the release signing key, the repository, and the `crates-io` environment in GitHub Actions.
Before tagging, check that the environment has required reviewers. Naming it in the workflow does not require approval by itself.
**Do not push a release tag as a test.** A new release tag matching `v*` starts the [publication workflow](../../.github/workflows/publish-crates.yml).
Merging a pull request does not publish packages.

RCA releases its [library packages](../../Cargo.toml) together. The optional coding-agent plugin shares their version but ships from the Git repository, not crates.io.
The main package is `rca`. The long-name package, `rust-composable-architecture`, exposes the same API and features.
Cargo publishes `rca` before the package that depends on it.

## Before you tag

1. Fetch `origin/main`. Review the complete diff from the last published release to the tip of `origin/main`.
2. Complete the [documentation and skill review](#review-documentation-and-skills).
   Check the package versions, required continuous integration (CI) checks, and [release qualification](qualification.md).
3. Check the existing Git tags, [GitHub releases](https://github.com/jacobcxdev/rust-composable-architecture/releases), and crates.io versions.
   Use a maintainer account to see draft releases. Resolve any partial or conflicting release first.
4. Select the next version according to the [release sequence](../../scripts/check_release_tag.py).
   Do not skip a patch, minor, or major number within the chosen release type.
5. Check [trusted publishing](#check-trusted-publishing) for each crate. Confirm that the [changelog](../../CHANGELOG.md) names the release and covers the full diff.
6. After merge, [qualify the signed commit on `main`](#qualify-the-merged-commit).
   Fetch `origin/main` again immediately before tagging. If its tip has changed, stop.
7. Create a signed, **annotated** tag directly on that commit. An annotated tag carries the release name, a message, and the signature.
   Push only that tag. Even if the files match, do not tag a pull request's head.
8. Until the upload finishes, keep `main` at that commit.

### Qualify the merged commit

Fetch `origin/main`. Check the signature and required CI results for its tip. This is the commit you will tag.
A merge creates a new commit ID. Its Git tree identifies the tracked files, their contents, and their modes.

Use the last published runtime release as the comparison point.
The [first-release allocation checks](benchmarking.md#check-the-first-full-release) established the starting point. They do not replace the following comparisons.

1. [Select the workloads](qualification.md#select-the-release-workloads) from the complete diff and the changes since each workload's last measurement.
2. Before measurement, [record the decision](qualification.md#record-the-decision) for each workload, platform, and metric.
3. [Run the required comparisons](benchmarking.md#prepare-a-release-comparison) on the signed commit. Check each fixed budget and independent control that applies.
4. [Check the release evidence](qualification.md#check-the-release-evidence). If a required result is missing, failed, or inconclusive, stop before tagging.

Keep the original receipts. Record the measured commit and the release commit separately, even when their trees match.
The performance selection does not change the requirements for review, CI, production coverage, or packaged consumers.

### Review documentation and skills

Before you sign the tag, compare the README, guides, API reference, examples, and [agent skills](../../plugins/rca/skills) with the proposed release.
If a reader cannot use the documented API as shown, fix it through a pull request.

- Review any failed docs.rs builds from the last release. If a package caused a failure, check that its new archive builds before you tag.
  A successful build on RCA's own site does not check the settings that docs.rs uses.
- For each changed public behaviour, compare the instructions with a current example or test. Run the affected example or documentation test.
- Check the [standalone SQLite consumer](../../tests/downstream-sqlite) and its [RCA adapter consumer](../../tests/downstream-sqlite-rca) against the package archives.
  The first runs the same editor with handwritten and derived models, using the staged crates, embedded migrations, and a renamed SQLite dependency. It checks live joins, rollback, and stored rows after reopen. The second reads a subscription through the RCA facade.
- Run the [SQL schema fixture](../../tests/downstream-sqlite-dsl) against the same archives.
  Its only direct dependency is the renamed SQLite package. It checks that generated query and migration code uses that package's Diesel types.
- For each deprecated API, record the version, replacement, and migration steps in the [changelog](../../CHANGELOG.md).
  Link to the replacement from the old API. Update affected examples and skills.
  If no replacement exists, tell callers what they can do. Record removals in the release that removes the API.
- Check that a reader can install RCA from the registry without a source checkout. If a skill or plugin changed, install it from the candidate checkout.
  Try an affected task. Compare the result with the real API or contributor workflow.
- Keep general guidance free of release numbers, commit hashes, and private machine details. State compatibility limits where they apply.
  Match the version in the [plugin manifest](../../plugins/rca/plugin.json) to the workspace version.

The signed tag identifies one revision of the code, guides, examples, and skills. Do not move an old tag to change its guidance.

## Check trusted publishing

The [publication workflow](../../.github/workflows/publish-crates.yml) requests a short-lived token for existing crates.
Only the first full release used a stored token. Do not set a new bootstrap secret for a normal release.

1. Compare the packages in the release with the crates listed on crates.io.
   If the release introduces a new crate, check its first upload procedure before tagging.
   The current workflow has no new-crate upload step for later releases.
2. Check [trusted publishing](https://crates.io/docs/trusted-publishing) for each crate.
   Match repository `jacobcxdev/rust-composable-architecture`, workflow `publish-crates.yml`, and environment `crates-io`.
3. Check that the GitHub Actions allowlist permits the pinned [official sign-in action](https://github.com/rust-lang/crates-io-auth-action).

## What you approve

The first job checks that the signed tag points to the current tip of `main`. It checks the crate and plugin versions against the tag.
It builds the crate archives without upload credentials. Before it records their hashes, it runs the same [docs.rs check](../../.github/actions/check-docs-rs/action.yml) as CI.
The check unpacks the archives and builds each library on Linux with nightly Rust and its own docs.rs settings.
It uses the other archives in this release for dependencies between RCA crates. A build error or missing library page stops the release.
The job summary links to the source changes and review checklist at that commit.
The tag workflow does not run the consumer tests. Check the [packaged downstream job](../../.github/workflows/ci.yml) on the release commit for those results.

Before approving the **crates-io** deployment, review the summary, the workflow, and the archive results.
Your approval records the documentation and skill review and permits the upload. If that review is incomplete, do not approve.

After approval, the next job packages the crates again.
It compares the archive hashes with the first job's results. A matching hash identifies identical archive bytes.
For versions the registry already lists with the same checksum, it skips the upload.
For missing versions, Cargo uploads the archives in dependency order.
Before each upload, the credential helper checks the checksum Cargo requests. A mismatch denies Cargo the upload token.
The final check requires a matching checksum in the public registry for every crate in the release.

**If an upload stops:** Inspect the failed step and existing registry entries.
Fix the cause first. If the tag's commit is still the tip of `main`, rerun the failed job on the **same tag**.
The workflow cannot replace an existing version. If the tag, commit, or published bytes are wrong, stop.
Do not move the tag or retry with different files.

## Record the performance baseline

Each published runtime release supplies the reference for the next release. The preview contains no runtime to measure.
The tag identifies the source. The registry identifies the bytes that application authors can install. A GitHub Release page alone establishes neither fact.

After all uploads finish, fetch the full release tag history. The resolver needs the local tags, an authenticated GitHub CLI, and access to crates.io.
From the repository root, run:

```sh
python3 scripts/release_baseline.py record
```

The command prints the published baseline. Check its tag against the signed tag you pushed.
Compare its commit, source tree, and lockfile hash with the release identity in the qualification record.
If the registry has only a partial release or any identity differs, stop. Do not substitute the pull request's commit.

Keep a private copy of the record alongside the runner profile, ordered measurements, and guard receipts.
Include the profile and measurement file hashes, toolchain, workloads, and benchmark rules.
Another maintainer can then repeat the checks after the CI artefacts expire.
Keep the [measurement anchor](qualification.md#select-the-release-workloads) for each workload, platform, and metric alongside this record.
Advance only the anchors for fresh, valid measurements. A new release tag alone does not reset the history of costs.

## Check the published documentation

Check both sites:

- For each published crate, open `https://docs.rs/crate/<package>/<version>/builds` and check the API page for that version.
  [docs.rs](https://docs.rs/about/builds) builds the uploaded package in its own sandbox. Its toolchain, dependencies, resource limits, and target platforms can differ from CI.
  If a build fails, check its log. A fix to the package needs a new release. You cannot replace the published archive.
- Check the release tag on [RCA's documentation site](https://docs.jacobcx.dev/).
  Its [publication workflow](documentation-publishing.md#configure-automatic-publication) uses separate credentials and can publish automatically.
