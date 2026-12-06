#!/usr/bin/env python3
"""Decide what the test suite has to run for a set of changed files.

Reads the changed paths (relative to the repository root, one per line) on
stdin and prints `key=value` lines, which are also appended to the file named
by $GITHUB_OUTPUT when it is set:

  packages     cargo package selection: `--all`, or `-p a -p b`, or empty
  features     JSON list of the feature flags worth testing: both editions
               with `--full`, otherwise only the one that builds the most
               code (enterprise, when an affected crate has the feature)
  tests        true when at least one crate has to be tested
  code         true when a file that can change a build was touched
  meilisearch  true when the `meilisearch` crate is affected
  declarative  true when the declarative tests have to run

A crate is affected when one of its files changed, or when it depends, even
through dev- or build-dependencies, on an affected crate. A path that this
script cannot place selects everything: a wrong guess must cost CI time, never
a missed test.

With `--full`, stdin is ignored and everything is selected.
"""

import fnmatch
import json
import os
import subprocess
import sys

# Files that change how every crate builds or how this selection is made.
EVERYTHING = [
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    "clippy.toml",
    ".cargo/*",
    ".config/nextest.toml",
    ".github/workflows/test-suite.yml",
    ".github/scripts/affected-crates.py",
]

# Files that no crate reads at build or test time. `*` also matches `/`.
NOTHING = [
    "*.md",
    "LICENSE*",
    ".gitignore",
    ".dockerignore",
    "Dockerfile",
    "download-latest.sh",
    "assets/*",
    "documentation/*",
    ".github/*",
    "workloads/*",
]

# The declarative tests run the `meilisearch` binary through `xtask`.
DECLARATIVE_WORKLOADS = "workloads/tests/*"
DECLARATIVE_CRATES = {"meilisearch", "xtask"}


def matches(path, patterns):
    return any(fnmatch.fnmatchcase(path, pattern) for pattern in patterns)


def workspace():
    """Returns the crates as {name: (directory, depends on, has `enterprise`)}."""
    metadata = json.loads(
        subprocess.check_output(
            ["cargo", "metadata", "--no-deps", "--format-version", "1"]
        )
    )
    root = metadata["workspace_root"]
    crates = {}
    for package in metadata["packages"]:
        directory = os.path.relpath(os.path.dirname(package["manifest_path"]), root)
        crates[package["name"]] = (
            directory + "/",
            {dep["name"] for dep in package["dependencies"] if dep.get("path")},
            "enterprise" in package["features"],
        )
    return crates


def owner(path, crates):
    """Returns the crate whose directory holds `path`, the deepest one first."""
    best = None
    for name, (directory, _, _) in crates.items():
        if path.startswith(directory):
            if best is None or len(directory) > len(crates[best][0]):
                best = name
    return best


def with_dependents(changed, crates):
    affected = set(changed)
    grew = True
    while grew:
        grew = False
        for name, (_, dependencies, _) in crates.items():
            if name not in affected and dependencies & affected:
                affected.add(name)
                grew = True
    return affected


def main():
    crates = workspace()
    everything = "--full" in sys.argv[1:]
    paths = [] if everything else [line.strip() for line in sys.stdin if line.strip()]

    changed = set()
    reasons = []
    workloads_changed = False
    for path in paths:
        if matches(path, EVERYTHING):
            everything = True
            reasons.append(path + ": changes every crate")
            continue
        crate = owner(path, crates)
        if crate is not None:
            changed.add(crate)
        elif matches(path, NOTHING):
            workloads_changed |= matches(path, [DECLARATIVE_WORKLOADS])
        else:
            everything = True
            reasons.append(path + ": not placed, everything is selected")

    affected = set(crates) if everything else with_dependents(changed, crates)
    whole_workspace = affected == set(crates)

    if whole_workspace:
        packages = "--all"
    else:
        packages = " ".join("-p " + name for name in sorted(affected))

    # A crate without the `enterprise` feature builds the same in both editions.
    # A pull request tests one edition, the enterprise one when it applies:
    # it builds the community code too, except what is behind
    # `not(feature = "enterprise")`, which the full runs still test.
    enterprise = any(crates[name][2] for name in affected)
    if "--full" in sys.argv[1:]:
        features = ["", "--features enterprise"] if enterprise else [""]
    else:
        features = ["--features enterprise"] if enterprise else [""]

    outputs = {
        "packages": packages,
        "features": json.dumps(features),
        "tests": bool(affected),
        "code": bool(affected),
        "meilisearch": "meilisearch" in affected,
        "declarative": workloads_changed or bool(affected & DECLARATIVE_CRATES),
    }

    lines = []
    for key, value in outputs.items():
        if isinstance(value, bool):
            value = "true" if value else "false"
        lines.append("%s=%s" % (key, value))
    print("\n".join(lines))
    if os.environ.get("GITHUB_OUTPUT"):
        with open(os.environ["GITHUB_OUTPUT"], "a") as output:
            output.write("\n".join(lines) + "\n")

    summary = ["### Test selection", ""]
    if whole_workspace:
        summary.append("Every crate is tested.")
    elif affected:
        summary.append("Changed crates: " + ", ".join("`%s`" % n for n in sorted(changed)))
        summary.append("")
        summary.append(
            "Tested crates (%d of %d): " % (len(affected), len(crates))
            + ", ".join("`%s`" % n for n in sorted(affected))
        )
    else:
        summary.append("No crate is affected: the tests are skipped.")
    for reason in reasons:
        summary.append("- `%s`" % reason)
    if os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(os.environ["GITHUB_STEP_SUMMARY"], "a") as output:
            output.write("\n".join(summary) + "\n")
    print("\n".join(summary), file=sys.stderr)


if __name__ == "__main__":
    main()
