#!/usr/bin/env python3
"""Return exit 0 only when a PR diff is strictly a version/release-metadata bump.

Any other file or any non-version line change returns exit 1 so CI falls back
conservatively to the full validation matrix.
"""

from __future__ import annotations

import re
import subprocess
import sys

SEMVER_LINE_TOML = re.compile(r'^[+-]version\s*=\s*"[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?"$')
SEMVER_LINE_JSON = re.compile(r'^[+-]\s*"version":\s*"[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?",?$')
TOOLCHAIN_LINE_TOML = re.compile(r'^[+-]arandu\s*=\s*"[^"]+"$')
DOC_VERSION_FILES = {"editors/vscode/CHANGELOG.md"}


def is_cargo_manifest(path: str) -> bool:
    return (
        path in {"Cargo.toml", "arandu_fuzz/Cargo.toml", "xtask/Cargo.toml"}
        or (path.startswith("crates/") and path.endswith("/Cargo.toml"))
    )


def is_lockfile(path: str) -> bool:
    return path in {"Cargo.lock", "arandu_fuzz/Cargo.lock"}


def is_json_manifest(path: str) -> bool:
    return path in {"editors/vscode/package.json", "editors/vscode/package-lock.json"}


def is_project_manifest(path: str) -> bool:
    return path.startswith("tests/projects/") and path.endswith("/arandu.toml")


def is_always_safe_metadata(path: str) -> bool:
    return path.startswith("docs/") or path in DOC_VERSION_FILES


def diff_lines(base_sha: str, head_sha: str, path: str) -> list[str]:
    proc = subprocess.run(
        ["git", "diff", "--unified=0", base_sha, head_sha, "--", path],
        check=True,
        capture_output=True,
        text=True,
    )
    out: list[str] = []
    for line in proc.stdout.splitlines():
        if line.startswith(("+++ ", "--- ", "@@ ", "diff --git ", "index ", "new file ", "deleted file ")):
            continue
        if line.startswith(("+", "-")):
            out.append(line)
    return out


def is_allowed_file_diff(base_sha: str, head_sha: str, path: str) -> bool:
    if is_always_safe_metadata(path):
        return True
    if is_cargo_manifest(path) or is_lockfile(path):
        lines = diff_lines(base_sha, head_sha, path)
        return bool(lines) and all(SEMVER_LINE_TOML.match(line) for line in lines)
    if is_json_manifest(path):
        lines = diff_lines(base_sha, head_sha, path)
        return bool(lines) and all(SEMVER_LINE_JSON.match(line) for line in lines)
    if is_project_manifest(path):
        lines = diff_lines(base_sha, head_sha, path)
        return bool(lines) and all(TOOLCHAIN_LINE_TOML.match(line) for line in lines)
    return False


def main(argv: list[str]) -> int:
    if len(argv) != 3:
        print("usage: is_version_bump.py <base_sha> <head_sha>", file=sys.stderr)
        return 2
    base_sha, head_sha = argv[1], argv[2]
    proc = subprocess.run(
        ["git", "diff", "--name-only", "--diff-filter=ACMRD", base_sha, head_sha],
        check=True,
        capture_output=True,
        text=True,
    )
    files = [line.strip() for line in proc.stdout.splitlines() if line.strip()]
    if not files:
        return 1
    # Require at least one actual version-file change so pure docs PRs keep
    # their existing classification path.
    saw_version_file = any(
        is_cargo_manifest(f) or is_lockfile(f) or is_json_manifest(f) or is_project_manifest(f)
        for f in files
    )
    if not saw_version_file:
        return 1
    for path in files:
        if not is_allowed_file_diff(base_sha, head_sha, path):
            return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
