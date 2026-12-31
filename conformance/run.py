#!/usr/bin/env python3
"""Unified conformance runner shared by oneshell-sh/osh and oneshell-sh/osh-blood."""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
from pathlib import Path


CONFORMANCE_DIR = Path(__file__).resolve().parent


def run_step(label: str, cmd: list[str]) -> bool:
    print(f"\n=== [{label}] ===")
    proc = subprocess.run(cmd)
    ok = proc.returncode == 0
    print(f"--- [{label}] {'PASS' if ok else f'FAIL (rc={proc.returncode})'} ---")
    return ok


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(
        description="Run shared conformance suites for osh (Rust) or osh-blood (Blood)."
    )
    parser.add_argument("--osh", required=True, help="Path to osh binary under test")
    parser.add_argument(
        "--edition",
        required=True,
        choices=("blood", "rust"),
        help="Target osh edition",
    )
    parser.add_argument(
        "--suite",
        choices=("ci", "pty", "bench", "all"),
        default="ci",
        help="Suite selection (default: ci; 'all' runs ci + pty)",
    )
    parser.add_argument(
        "--rounds",
        type=int,
        default=3,
        help="Benchmark rounds for --suite bench (default: 3)",
    )
    args = parser.parse_args(argv)

    osh_bin = os.path.abspath(args.osh)
    py = sys.executable
    steps: list[tuple[str, list[str]]] = []

    if args.suite in ("ci", "all"):
        steps.extend(
            [
                (
                    "dialect-isolation",
                    [
                        py,
                        str(CONFORMANCE_DIR / "test-dialect-isolation.py"),
                        "--osh",
                        osh_bin,
                        "--edition",
                        args.edition,
                    ],
                ),
                (
                    "mcp-contract",
                    [
                        py,
                        str(CONFORMANCE_DIR / "test-mcp-contract.py"),
                        "--osh",
                        osh_bin,
                        "--edition",
                        args.edition,
                    ],
                ),
            ]
        )

    if args.suite in ("pty", "all"):
        zle_zsh = [
            py,
            str(CONFORMANCE_DIR / "test-pty-zle.py"),
            "--shell",
            osh_bin,
            "--mode",
            "zsh",
        ]
        if args.edition == "blood":
            zle_zsh.append("--expect-ghost")
        steps.extend(
            [
                ("pty-zle-zsh", zle_zsh),
                (
                    "pty-zle-bash",
                    [
                        py,
                        str(CONFORMANCE_DIR / "test-pty-zle.py"),
                        "--shell",
                        osh_bin,
                        "--mode",
                        "bash",
                    ],
                ),
                (
                    "pty-zle-sh",
                    [
                        py,
                        str(CONFORMANCE_DIR / "test-pty-zle.py"),
                        "--shell",
                        osh_bin,
                        "--mode",
                        "sh",
                    ],
                ),
                (
                    "pty-jobctl",
                    [py, str(CONFORMANCE_DIR / "test-pty-jobctl.py"), "--shell", osh_bin],
                ),
                (
                    "pty-autosuggest",
                    [
                        py,
                        str(CONFORMANCE_DIR / "test-pty-autosuggest.py"),
                        "--shell",
                        osh_bin,
                    ],
                ),
                (
                    "pty-atuin",
                    [py, str(CONFORMANCE_DIR / "test-pty-atuin.py"), "--shell", osh_bin],
                ),
            ]
        )

    if args.suite == "bench":
        flag = "--blood-bin" if args.edition == "blood" else "--rust-bin"
        steps.append(
            (
                "bench-zsh-hot",
                [
                    py,
                    str(CONFORMANCE_DIR / "bench-zsh-hot.py"),
                    flag,
                    osh_bin,
                    "--rounds",
                    str(args.rounds),
                ],
            )
        )

    failed: list[str] = []
    for label, cmd in steps:
        if not run_step(label, cmd):
            failed.append(label)

    print(
        f"\nConformance Summary (edition={args.edition}, suite={args.suite}): "
        f"{len(steps) - len(failed)}/{len(steps)} passed"
    )
    if failed:
        print("Failed:", ", ".join(failed), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
