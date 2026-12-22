#!/usr/bin/env python3
"""Map changed PR paths to minimal safe CI shards and product contracts.

Follows the standard affected-targets pattern:
- Pure version/release-metadata bumps run only `Policy and architecture` +
  `check-release-contract` (`version_bump=true`).
- Changes inside a single crate run only its affected `rust-core` shard(s) and
  directly impacted contracts, skipping unrelated cross-OS/linker suites.
- Global build/config/CI changes and non-PR events fall back conservatively to
  the full matrix.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

import is_version_bump

ALL_SHARDS = [
    {
        "shard": "frontend",
        "crates": "-p arandu_base -p arandu_lexer -p arandu_diagnostics -p arandu_parser -p arandu_resolve -p arandu_typeck",
    },
    {
        "shard": "middle-end",
        "crates": "-p arandu_middle -p arandu_mir -p arandu_semantics -p arandu_query",
    },
    {
        "shard": "backend-runtime",
        "crates": "-p arandu_codegen -p arandu_testing_contract -p arandu_backend_c -p arandu_backend_cranelift -p arandu_runtime",
    },
    {
        "shard": "tooling",
        "crates": "-p arandu_cli -p arandu_lsp -p arandu_fmt -p arandu_doc -p arandu_web -p arandu_test_support -p arandu_fuzz_support -p xtask",
    },
]
SHARD_NAMES = [entry["shard"] for entry in ALL_SHARDS]


def empty_flags() -> dict[str, object]:
    return {
        "shards": set(),
        "portability": False,
        "host_sensitive": False,
        "linker": False,
        "diag_determinism": False,
        "editor": False,
        "distribution": False,
        "version_bump": False,
    }


def all_flags() -> dict[str, object]:
    return {
        "shards": set(SHARD_NAMES),
        "portability": True,
        "host_sensitive": True,
        "linker": True,
        "diag_determinism": True,
        "editor": True,
        "distribution": True,
        "version_bump": False,
    }


def mark_crate(flags: dict[str, object], crate: str) -> None:
    shards: set[str] = flags["shards"]  # type: ignore[assignment]
    if crate == "arandu_base":
        shards.update(SHARD_NAMES)
        flags["diag_determinism"] = True
        flags["portability"] = True
    elif crate == "arandu_middle":
        shards.update(SHARD_NAMES)
        flags["diag_determinism"] = True
        flags["linker"] = True
        flags["portability"] = True
        flags["host_sensitive"] = True
    elif crate in {"arandu_lexer", "arandu_parser"}:
        shards.update({"frontend", "middle-end", "tooling"})
        flags["diag_determinism"] = True
    elif crate == "arandu_resolve":
        shards.update({"frontend", "middle-end"})
        flags["diag_determinism"] = True
    elif crate == "arandu_diagnostics":
        shards.update({"frontend", "middle-end", "tooling"})
        flags["diag_determinism"] = True
        flags["editor"] = True
    elif crate == "arandu_typeck":
        shards.update({"frontend", "middle-end"})
        flags["diag_determinism"] = True
    elif crate == "arandu_mir":
        shards.update({"middle-end", "backend-runtime"})
        flags["linker"] = True
    elif crate == "arandu_semantics":
        shards.update({"middle-end", "backend-runtime"})
        flags["diag_determinism"] = True
    elif crate == "arandu_query":
        shards.update({"middle-end", "backend-runtime", "tooling"})
    elif crate in {"arandu_codegen", "arandu_testing_contract", "arandu_backend_c"}:
        shards.add("backend-runtime")
        flags["linker"] = True
        flags["portability"] = True
        flags["host_sensitive"] = True
    elif crate == "arandu_backend_cranelift":
        shards.add("backend-runtime")
        flags["linker"] = True
        flags["portability"] = True
        flags["host_sensitive"] = True
    elif crate == "arandu_backend_llvm":
        shards.add("backend-runtime")
        flags["portability"] = True
    elif crate == "arandu_backend_wasm":
        shards.add("backend-runtime")
    elif crate == "arandu_runtime":
        shards.add("backend-runtime")
        flags["linker"] = True
        flags["portability"] = True
        flags["host_sensitive"] = True
        flags["distribution"] = True
    elif crate == "arandu_cli":
        shards.add("tooling")
        flags["linker"] = True
        flags["portability"] = True
        flags["host_sensitive"] = True
        flags["editor"] = True
        flags["distribution"] = True
    elif crate == "arandu_lsp":
        shards.add("tooling")
        flags["portability"] = True
        flags["host_sensitive"] = True
        flags["editor"] = True
        flags["distribution"] = True
    elif crate == "arandu_fmt":
        shards.add("tooling")
        flags["editor"] = True
    elif crate == "arandu_ide":
        shards.add("tooling")
        flags["editor"] = True
    elif crate in {"arandu_doc", "arandu_ffi", "arandu_web", "arandu_test_support", "arandu_fuzz_support"}:
        shards.add("tooling")
    else:
        # Unknown crate: be conservative.
        flags.update(all_flags())


def classify_files(files: list[str]) -> dict[str, object]:
    flags = empty_flags()
    shards: set[str] = flags["shards"]  # type: ignore[assignment]

    for path in files:
        if path in {"Cargo.toml", "Cargo.lock", "rust-toolchain.toml"} or path.startswith(
            (".github/actions/", ".github/workflows/")
        ):
            return all_flags()
        if path.startswith("crates/"):
            parts = path.split("/", 2)
            if len(parts) >= 2:
                mark_crate(flags, parts[1])
            else:
                return all_flags()
        elif path.startswith("xtask/"):
            shards.add("tooling")
            flags["distribution"] = True
            flags["host_sensitive"] = True
        elif path.startswith("tests/projects/"):
            shards.add("tooling")
        elif path.startswith("tests/"):
            shards.update(SHARD_NAMES)
        elif path.startswith("examples/"):
            shards.add("tooling")
        elif path.startswith("stdlib/"):
            shards.update({"middle-end", "backend-runtime", "tooling"})
            flags["linker"] = True
            flags["portability"] = True
            flags["host_sensitive"] = True
            flags["distribution"] = True
        elif path.startswith("editors/vscode/"):
            flags["editor"] = True
            flags["distribution"] = True
        elif path in {
            "scripts/package-release.sh",
            "scripts/package-release.ps1",
            "scripts/smoke_distribution.py",
            "scripts/check-package-reproducibility.sh",
        } or path.startswith(("scripts/install-from-", "scripts/smoke-install.")):
            flags["distribution"] = True
            flags["portability"] = True
            flags["host_sensitive"] = True
        elif path == "scripts/check-diag-determinism.sh":
            flags["diag_determinism"] = True
        elif path == "scripts/test_bisect_smith.py":
            shards.add("tooling")
        elif path.startswith("scripts/"):
            shards.add("tooling")
            flags["portability"] = True
            flags["host_sensitive"] = True

    return flags


def format_outputs(flags: dict[str, object]) -> dict[str, str]:
    selected: set[str] = flags["shards"]  # type: ignore[assignment]
    matrix = [entry for entry in ALL_SHARDS if entry["shard"] in selected]
    code = bool(matrix)
    return {
        "code": "true" if code else "false",
        "rust_shards": json.dumps(matrix, separators=(",", ":")),
        "portability": "true" if flags["portability"] else "false",
        "host_sensitive": "true" if flags["host_sensitive"] else "false",
        "linker": "true" if flags["linker"] else "false",
        "diag_determinism": "true" if flags["diag_determinism"] else "false",
        "editor": "true" if flags["editor"] else "false",
        "distribution": "true" if flags["distribution"] else "false",
        "version_bump": "true" if flags["version_bump"] else "false",
    }


def self_test() -> int:
    # 1. Pure docs -> nothing heavy.
    out = format_outputs(classify_files(["docs/README.md"]))
    assert out["code"] == "false" and out["portability"] == "false" and out["linker"] == "false", out

    # 2. Project manifest fixture -> tooling only, skips cross-OS/linker.
    out = format_outputs(classify_files(["tests/projects/medium/comptime_core/arandu.toml"]))
    assert out["code"] == "true", out
    assert [e["shard"] for e in json.loads(out["rust_shards"])] == ["tooling"], out
    assert out["portability"] == "false" and out["linker"] == "false" and out["diag_determinism"] == "false", out

    # 3. Single utility crate (arandu_fmt) -> tooling + editor only.
    out = format_outputs(classify_files(["crates/arandu_fmt/src/lib.rs"]))
    assert [e["shard"] for e in json.loads(out["rust_shards"])] == ["tooling"], out
    assert out["editor"] == "true" and out["portability"] == "false" and out["linker"] == "false", out

    # 4. Parser -> frontend + middle-end + tooling + diag_determinism; skips OS/linker.
    out = format_outputs(classify_files(["crates/arandu_parser/src/lib.rs"]))
    assert [e["shard"] for e in json.loads(out["rust_shards"])] == ["frontend", "middle-end", "tooling"], out
    assert out["diag_determinism"] == "true" and out["portability"] == "false" and out["linker"] == "false", out

    # 5. Runtime -> backend + linker + portability + host_sensitive + distribution.
    out = format_outputs(classify_files(["crates/arandu_runtime/src/lib.rs"]))
    assert [e["shard"] for e in json.loads(out["rust_shards"])] == ["backend-runtime"], out
    assert out["linker"] == "true" and out["portability"] == "true" and out["host_sensitive"] == "true" and out["distribution"] == "true", out

    # 6. arandu_web -> tooling only, skips OS/linker/editor.
    out = format_outputs(classify_files(["crates/arandu_web/tests/test_in_node.mjs"]))
    assert [e["shard"] for e in json.loads(out["rust_shards"])] == ["tooling"], out
    assert out["portability"] == "false" and out["linker"] == "false" and out["editor"] == "false", out

    # 7. Global CI/Cargo.toml -> full matrix.
    out = format_outputs(classify_files([".github/workflows/ci.yml"]))
    assert len(json.loads(out["rust_shards"])) == 4 and out["portability"] == "true" and out["linker"] == "true", out

    # 8. Pure version bump via git diff -> version_bump=true, all heavy false.
    with tempfile.TemporaryDirectory() as d:
        r = lambda *args: subprocess.run(args, cwd=d, check=True, capture_output=True, text=True)
        r("git", "init")
        r("git", "config", "user.email", "t@t")
        r("git", "config", "user.name", "t")
        p = Path(d)
        (p / "Cargo.toml").write_text('[package]\nname = "x"\nversion = "0.4.0"\n')
        (p / "docs/releases").mkdir(parents=True)
        (p / "docs/releases/0.4.0.md").write_text("# 0.4.0\n")
        (p / "tests/projects/a").mkdir(parents=True)
        (p / "tests/projects/a/arandu.toml").write_text('[toolchain]\narandu = ">=0.3.0, <0.4.0"\n')
        r("git", "add", ".")
        r("git", "commit", "-m", "base")
        base = r("git", "rev-parse", "HEAD").stdout.strip()
        (p / "Cargo.toml").write_text('[package]\nname = "x"\nversion = "0.4.1"\n')
        (p / "docs/releases/0.4.1.md").write_text("# 0.4.1\n")
        (p / "tests/projects/a/arandu.toml").write_text('[toolchain]\narandu = ">=0.4.0, <0.5.0"\n')
        r("git", "add", ".")
        r("git", "commit", "-m", "bump")
        head = r("git", "rev-parse", "HEAD").stdout.strip()
        cwd = os.getcwd()
        try:
            os.chdir(d)
            assert is_version_bump.main(["is_version_bump.py", base, head]) == 0
        finally:
            os.chdir(cwd)

    print("classify.py self-test: ok (8/8 scenarios)")
    return 0


def main(argv: list[str]) -> int:
    if len(argv) == 2 and argv[1] == "--self-test":
        return self_test()

    if len(argv) != 4:
        print("usage: classify.py <event_name> <base_sha> <head_sha>", file=sys.stderr)
        return 2

    event_name, base_sha, head_sha = argv[1], argv[2], argv[3]
    if event_name != "pull_request":
        flags = all_flags()
    elif is_version_bump.main(["is_version_bump.py", base_sha, head_sha]) == 0:
        flags = empty_flags()
        flags["version_bump"] = True
        print("Detected pure version/release-metadata bump; skipping heavy matrix.")
    else:
        proc = subprocess.run(
            ["git", "diff", "--name-only", "--diff-filter=ACMRD", base_sha, head_sha],
            check=True,
            capture_output=True,
            text=True,
        )
        files = [line.strip() for line in proc.stdout.splitlines() if line.strip()]
        for f in files:
            print(f"changed: {f}")
        flags = classify_files(files)

    outputs = format_outputs(flags)
    lines = [f"{key}={value}" for key, value in outputs.items()]
    for line in lines:
        print(line)
    if gh_out := os.environ.get("GITHUB_OUTPUT"):
        with open(gh_out, "a", encoding="utf-8") as handle:
            handle.write("\n".join(lines) + "\n")
    if gh_sum := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(gh_sum, "a", encoding="utf-8") as handle:
            handle.write("\n".join(lines) + "\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
