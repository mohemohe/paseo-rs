#!/usr/bin/env python3
"""Pin every workspace manifest to the version of a release tag.

The release workflow checks out the tag commit, then runs this script before building so
`env!("CARGO_PKG_VERSION")` and the packaged app report the tag's version (the tag `v0.2.0`
builds version `0.2.0`). Workspace members depend on each other with `path` plus a caret
`version` requirement, so those requirements must move with the workspace version. Cargo's
lockfile records the members' versions as well, and the release builds run with `--locked`.

Usage: python3 scripts/apply-release-version.py 0.2.0
"""

from __future__ import annotations

import argparse
import json
import pathlib
import re
import subprocess
import sys

SEMVER = re.compile(
    r"^(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)"
    r"(?:-(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"
    r"(?:\.(?:0|[1-9][0-9]*|[0-9]*[A-Za-z-][0-9A-Za-z-]*))*)?"
    r"(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$"
)
VERSION_ASSIGNMENT = re.compile(r'(?m)^(\s*version\s*=\s*)"[^"]*"')


def fail(message: str) -> None:
    print(f"error: {message}", file=sys.stderr)
    raise SystemExit(1)


def replace_workspace_version(text: str, version: str) -> tuple[str, bool]:
    """Replace `version` under `[workspace.package]` only."""
    lines = text.splitlines(keepends=True)
    in_package = False
    for index, line in enumerate(lines):
        stripped = line.strip()
        if stripped.startswith("["):
            in_package = stripped == "[workspace.package]"
            continue
        if in_package and re.match(r"^version\s*=", stripped):
            lines[index] = VERSION_ASSIGNMENT.sub(
                lambda match: f'{match.group(1)}"{version}"', line, count=1
            )
            return "".join(lines), True
    return text, False


def replace_path_dependency_versions(text: str, version: str) -> tuple[str, int]:
    """Move inline `{ version = "...", path = "../..." }` requirements to `version`."""
    lines = text.splitlines(keepends=True)
    changed = 0
    for index, line in enumerate(lines):
        if "path = \"../" not in line or "version = \"" not in line:
            continue
        updated = re.sub(
            r'version\s*=\s*"[^"]*"', f'version = "{version}"', line, count=1
        )
        if updated != line:
            lines[index] = updated
            changed += 1
    return "".join(lines), changed


def lock_package_versions(text: str) -> dict[str, str]:
    """Read `[[package]]` name/version pairs without requiring tomllib (Python 3.11+)."""
    versions = {}
    for block in text.split("[[package]]"):
        name = re.search(r'(?m)^name = "([^"]+)"', block)
        version = re.search(r'(?m)^version = "([^"]+)"', block)
        if name and version:
            versions[name.group(1)] = version.group(1)
    return versions


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("version", help="release version without the leading v, e.g. 0.2.0")
    parser.add_argument(
        "--root",
        type=pathlib.Path,
        default=pathlib.Path(__file__).resolve().parent.parent,
        help="workspace root (defaults to the repository containing this script)",
    )
    args = parser.parse_args()

    version = args.version[1:] if args.version.startswith("v") else args.version
    if not SEMVER.match(version):
        fail(f"{args.version!r} is not a SemVer version (use a tag such as v0.2.0 or v0.2.0-rc.1)")

    root: pathlib.Path = args.root
    workspace_manifest = root / "Cargo.toml"
    if not workspace_manifest.is_file():
        fail(f"missing workspace manifest: {workspace_manifest}")

    text = workspace_manifest.read_text(encoding="utf-8")
    text, changed = replace_workspace_version(text, version)
    if not changed:
        fail("could not find [workspace.package].version in Cargo.toml")
    workspace_manifest.write_text(text, encoding="utf-8")

    manifests = sorted((root / "crates").glob("*/Cargo.toml"))
    if not manifests:
        fail(f"no crate manifests found under {root / 'crates'}")
    requirements = 0
    for manifest in manifests:
        crate = manifest.read_text(encoding="utf-8")
        crate, count = replace_path_dependency_versions(crate, version)
        if count:
            manifest.write_text(crate, encoding="utf-8")
            requirements += count

    # Refresh Cargo.lock so the later `cargo build --locked` steps see the new member
    # versions. Metadata does not compile anything. Cargo writes UTF-8; without an explicit
    # encoding Python decodes with the locale's code page (cp1252 on Windows runners).
    result = subprocess.run(
        ["cargo", "metadata", "--format-version", "1"],
        cwd=root,
        check=False,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        encoding="utf-8",
        errors="replace",
    )
    if result.returncode != 0:
        fail(f"cargo metadata failed:\n{result.stderr.strip()}")

    metadata = json.loads(result.stdout)
    members = {
        package["name"]: package["version"]
        for package in metadata["packages"]
        if package.get("source") is None
    }
    wrong = {name: value for name, value in members.items() if value != version}
    if wrong:
        fail(f"workspace members did not pick up {version}: {wrong}")
    locked = lock_package_versions(
        (root / "Cargo.lock").read_text(encoding="utf-8")
    )
    locked = {name: value for name, value in locked.items() if name in members}
    wrong_lock = {name: value for name, value in locked.items() if value != version}
    if wrong_lock:
        fail(f"Cargo.lock did not pick up {version}: {wrong_lock}")

    print(
        f"Applied version {version} to {len(members)} workspace members"
        f" and {requirements} path dependency requirements."
    )


if __name__ == "__main__":
    main()
