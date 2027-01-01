"""Build the release archives with the Cargo metadata that docs.rs reads.

Run with cargo-docs-rs on a Linux nightly toolchain after cargo package.
"""

import json
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import tomllib

from package_registry import RCA_PACKAGES


def prepare_workspace(root, archives, workspace):
    """Resolve sibling dependencies from the same release before any upload."""
    version = tomllib.loads((root / "Cargo.toml").read_text())["workspace"]["package"]["version"]
    members = {name: f"{name}-{version}" for name in sorted(RCA_PACKAGES)}
    for member in members.values():
        with tarfile.open(archives / f"{member}.crate", "r:gz") as archive:
            archive.extractall(workspace, filter="data")

    # Cargo replaces path dependencies with registry versions when packaging.
    patches = [f'{name} = {{ path = "{member}" }}' for name, member in members.items()]
    (workspace / "Cargo.toml").write_text(
        f'[workspace]\nresolver = "3"\nmembers = {json.dumps(list(members.values()))}\n'
        '[patch.crates-io]\n' + "\n".join(patches) + "\n"
    )
    # Start with the release pins. Let Cargo prune unpublished examples and tests.
    shutil.copyfile(root / "Cargo.lock", workspace / "Cargo.lock")
    graph = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1", "--all-features"], cwd=workspace
    ))
    libraries = {}
    for package in graph["packages"]:
        name = package["name"]
        if name not in members:
            continue
        if Path(package["manifest_path"]) != workspace / members[name] / "Cargo.toml":
            raise ValueError(f"{name} did not resolve to the candidate archive")
        for target in package["targets"]:
            if target["kind"] in (["lib"], ["proc-macro"]) and target["doc"]:
                libraries[name] = target["name"]
    if missing := RCA_PACKAGES - libraries.keys():
        raise ValueError(f"missing documentation targets: {sorted(missing)}")
    return libraries


def check_docs(root, archives):
    """Build each library separately so Cargo does not combine their features."""
    with tempfile.TemporaryDirectory(prefix="rca-docs-rs-") as scratch:
        workspace = Path(scratch).resolve()
        libraries = prepare_workspace(root, archives, workspace)
        target = workspace / "target"

        for name, library in sorted(libraries.items()):
            print(f"Checking docs.rs build for {name}", flush=True)
            subprocess.run(
                ["cargo", "docs-rs", "--locked", "-p", name, "--target-dir", target],
                cwd=workspace, check=True,
            )
            # Cargo puts proc macros in the host directory and libraries under a target triple.
            page = f"doc/{library}/index.html"
            if not (target / page).is_file() and not any(path.is_file() for path in target.glob(f"*/{page}")):
                raise ValueError(f"docs.rs build produced no index page for {name}")


if __name__ == "__main__":
    try:
        check_docs(Path(__file__).resolve().parents[1], Path("target/package"))
    except (OSError, ValueError, tarfile.TarError, subprocess.CalledProcessError) as error:
        sys.exit(str(error))
