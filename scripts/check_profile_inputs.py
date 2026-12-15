"""Check that both products use the same profiling source, manifest and test support."""

import argparse
from pathlib import Path
import tomllib


ROOT = Path(__file__).resolve().parents[1]
PROFILE = Path("tests/performance-profile")
CONSUMER = "rca-performance-profile"


def product_packages(packages):
    """Follow Cargo's version- and source-qualified edges from the local libraries."""
    if sum(pkg["name"] == CONSUMER for pkg in packages) != 1:
        raise ValueError("expected one profiler per lockfile")

    identities = {}
    pending = []
    for index, package in enumerate(packages):
        name = package["name"]
        versioned = f'{name} {package["version"]}'
        keys = [name, versioned]
        if "source" in package:
            keys.append(f'{versioned} ({package["source"]})')
        for key in keys:
            identities.setdefault(key, []).append(index)
        if "source" not in package and name != CONSUMER:
            pending.append(index)

    product = set()
    while pending:
        index = pending.pop()
        if index in product:
            continue
        product.add(index)
        for dependency in packages[index].get("dependencies", []):
            matches = identities.get(dependency, [])
            if len(matches) != 1:
                raise ValueError(f"missing or ambiguous product dependency: {dependency}")
            pending.append(matches[0])
    if not product or any(packages[index]["name"] == CONSUMER for index in product):
        raise ValueError("expected an independent profiler and a local product")
    return product


def profile_lock(baseline, candidate):
    """Use the candidate profiler, but retain the reference product's dependency graph."""
    separator = "\n[[package]]\n"
    header, *original = baseline.split(separator)
    current = candidate.split(separator)[1:]
    blocks = []
    for records, keep_product in ((original, True), (current, False)):
        product = product_packages([tomllib.loads(block) for block in records])
        blocks.extend(block for index, block in enumerate(records) if (index in product) == keep_product)
    return separator.join([header, *sorted(blocks, key=lambda block: block.splitlines()[0])])


def sources(root):
    """Include nested workload files and reject paths redirected outside their checkout."""
    profile = root / PROFILE
    source = profile / "src"
    if not source.is_dir():
        raise ValueError(f"missing profiling source: {source}")
    files = {}
    for path in (profile / "Cargo.toml", profile / "tests/support/mod.rs", source, *source.rglob("*")):
        if path.resolve(strict=True) != path:
            raise ValueError(f"redirected profiling input: {path}")
        if not path.is_dir():
            files[path.relative_to(profile)] = path.read_bytes()
    return files


def check(baseline):
    """Verify the comparison checkout without rewriting any profiling input."""
    baseline = baseline.resolve(strict=True)
    manifest = baseline / "crates/rca-core/Cargo.toml"
    if not manifest.is_file() or manifest.resolve() != manifest:
        raise ValueError(f"unsupported performance baseline: expected {manifest}")
    if sources(baseline) != sources(ROOT):
        raise ValueError("profiling workload differs between baseline and candidate")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("baseline", type=Path, help="comparison checkout containing the candidate's profiling fixture")
    parser.add_argument("--stage-lock", action="store_true", help="prepare the archived comparison lockfile")
    args = parser.parse_args()
    check(args.baseline)
    if args.stage_lock:
        target = args.baseline.resolve() / PROFILE / "Cargo.lock"
        if target.resolve(strict=True) != target or target.is_relative_to(ROOT):
            raise ValueError("expected an independent, unredirected comparison lockfile")
        target.write_text(profile_lock(target.read_text(), (ROOT / PROFILE / "Cargo.lock").read_text()))
