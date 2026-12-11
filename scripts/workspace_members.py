#!/usr/bin/env python3
"""Derive publishable workspace member crates in topological dependency order.

Reads `cargo metadata --no-deps --format-version 1` so publish and verification
scripts stay synchronized with `Cargo.toml` without hardcoded crate lists.
"""
from __future__ import annotations

import argparse
import heapq
import json
from pathlib import Path
import subprocess
import sys


def topological_members(metadata: dict) -> list[dict]:
    """Return publishable `crates/*` packages sorted in topological dependency order."""
    workspace_root = Path(metadata["workspace_root"]).resolve()
    crates_root = workspace_root / "crates"

    selected: dict[str, dict] = {}
    for pkg in metadata.get("packages", []):
        publish = pkg.get("publish")
        if publish is not None and len(publish) == 0:
            continue
        manifest = Path(pkg["manifest_path"]).resolve()
        try:
            rel_manifest = manifest.relative_to(workspace_root)
            manifest.relative_to(crates_root)
        except ValueError:
            continue
        selected[pkg["name"]] = {
            "name": pkg["name"],
            "version": pkg["version"],
            "dir": rel_manifest.parent.as_posix(),
            "manifest": rel_manifest.as_posix(),
            "deps": [
                dep["name"]
                for dep in pkg.get("dependencies", [])
                if dep.get("kind") in (None, "build")
            ],
        }

    in_degree: dict[str, int] = {name: 0 for name in selected}
    dependents: dict[str, list[str]] = {name: [] for name in selected}
    for name, info in selected.items():
        seen: set[str] = set()
        for dep in info["deps"]:
            if dep in selected and dep != name and dep not in seen:
                seen.add(dep)
                in_degree[name] += 1
                dependents[dep].append(name)

    heap: list[str] = [name for name, deg in in_degree.items() if deg == 0]
    heapq.heapify(heap)
    ordered: list[dict] = []

    while heap:
        current = heapq.heappop(heap)
        ordered.append(
            {
                "name": selected[current]["name"],
                "version": selected[current]["version"],
                "dir": selected[current]["dir"],
                "manifest": selected[current]["manifest"],
            }
        )
        for nxt in dependents[current]:
            in_degree[nxt] -= 1
            if in_degree[nxt] == 0:
                heapq.heappush(heap, nxt)

    if len(ordered) != len(selected):
        remaining = sorted(set(selected) - {item["name"] for item in ordered})
        raise ValueError(f"cycle detected among workspace member crates: {', '.join(remaining)}")

    return ordered


def load_metadata(manifest_path: str | None = None) -> dict:
    cmd = ["cargo", "metadata", "--no-deps", "--format-version", "1"]
    if manifest_path:
        cmd.extend(["--manifest-path", manifest_path])
    proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
    if proc.returncode != 0:
        raise RuntimeError(f"cargo metadata failed: {proc.stderr.strip()}")
    return json.loads(proc.stdout)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--format",
        choices=("tsv", "json"),
        default="tsv",
        help="Output format (default: tsv with name, dir, manifest, version).",
    )
    parser.add_argument(
        "--manifest-path",
        default=None,
        help="Optional path to root Cargo.toml.",
    )
    args = parser.parse_args(argv)

    members = topological_members(load_metadata(args.manifest_path))
    if args.format == "json":
        print(json.dumps(members, indent=2))
    else:
        for m in members:
            print(f"{m['name']}\t{m['dir']}\t{m['manifest']}\t{m['version']}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
