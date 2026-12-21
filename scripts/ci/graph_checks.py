"""Shared cargo-tree graph validation helpers for isolated backend builds."""

import argparse
from pathlib import Path
import sys


EXTENSION_PACKAGES = {"schema-forge-cli", "schema-forge-acton", "acton-service"}


def parse_cargo_tree(text):
    """Parse cargo tree's `{p}|{f}` output, merging repeated dependency entries."""
    packages = {}
    for line in text.splitlines():
        # Cargo includes headings for build and dev edges in this tree format.
        if not line or line in ("[build-dependencies]", "[dev-dependencies]"):
            continue
        if "|" not in line:
            raise ValueError(f"Malformed dependency record: {line}")
        package, features = line.split("|", 1)
        name = package.split()[0]
        packages.setdefault(name, set()).update(filter(None, features.removesuffix(" (*)").split(",")))
    return packages


def check_no_surrealdb(packages):
    return [
        f"Embedded SurrealDB dependency: {name}"
        for name, features in packages.items()
        if "surrealdb" in name or "surrealdb" in features or "test-surrealdb" in features
    ]


def check_extensions(packages, extensions):
    failures = []
    for name in EXTENSION_PACKAGES & packages.keys():
        features = packages[name]
        if extensions:
            absent = {"oauth", "sse"} - features
            if absent:
                failures.append(f"{name}: missing extensions {', '.join(sorted(absent))}")
        else:
            unexpected = features & {"oauth", "sse", "graphql"}
            if unexpected:
                failures.append(f"{name}: extensions enabled {', '.join(sorted(unexpected))}")
    return failures


def run_cli(label, description, check_fn):
    parser = argparse.ArgumentParser(description=description)
    parser.add_argument("graph", type=Path)
    parser.add_argument("--extensions", required=True, choices=("enabled", "disabled"))
    args = parser.parse_args()
    try:
        failures = check_fn(args.graph.read_text(), args.extensions == "enabled")
    except (OSError, ValueError) as error:
        sys.exit(f"Invalid {label} dependency graph: {error}")
    if failures:
        sys.exit(f"{label} graph check failed: " + "; ".join(failures))
    print(f"{label} graph is isolated; extensions {args.extensions}.")
