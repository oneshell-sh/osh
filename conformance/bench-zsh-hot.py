#!/usr/bin/env python3
"""Vetted Zsh hot-path benchmark suite comparing baseline vs optimized osh-blood vs osh-rust vs zsh.

Follows pstack benchmark-checklist discipline:
- Prints host uptime, nproc, binary paths, and sizes.
- Runs 1 uncounted warmup + N interleaved rounds.
- Asserts exact stdout parity and exit code 0 on every measured run.
- Reports p50 (ms), min-max range (ms), errors, and speedup vs baseline.
"""

from __future__ import annotations

import argparse
import statistics
import subprocess
import sys
import tempfile
import time
from dataclasses import dataclass
from pathlib import Path


@dataclass
class ShellCfg:
    name: str
    cmd: list[str]
    env: dict[str, str]


@dataclass
class Workload:
    name: str
    desc: str
    script: str
    expected: str


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--baseline-bin", help="Path to baseline osh-blood binary")
    parser.add_argument("--blood-bin", help="Path to osh-blood binary")
    parser.add_argument("--rust-bin", help="Path to osh-rust binary")
    parser.add_argument(
        "--bin",
        dest="extra_bins",
        action="append",
        default=[],
        help="Additional target binary as NAME=PATH (repeatable)",
    )
    parser.add_argument(
        "--no-ref-zsh",
        action="store_true",
        help="Do not include /usr/bin/zsh -f as a reference configuration",
    )
    parser.add_argument("--rounds", type=int, default=5)
    args = parser.parse_args()

    targets: list[tuple[str, str]] = []
    if args.baseline_bin:
        targets.append(("blood-base", str(Path(args.baseline_bin).resolve())))
    if args.blood_bin:
        label = "blood-new" if args.baseline_bin else "osh-blood"
        targets.append((label, str(Path(args.blood_bin).resolve())))
    if args.rust_bin:
        targets.append(("osh-rust", str(Path(args.rust_bin).resolve())))
    for spec in args.extra_bins:
        if "=" not in spec:
            print(f"error: --bin expects NAME=PATH, got {spec!r}", file=sys.stderr)
            return 2
        name, path = spec.split("=", 1)
        targets.append((name, str(Path(path).resolve())))
    if not targets:
        print("error: specify at least one of --baseline-bin, --blood-bin, --rust-bin, or --bin NAME=PATH", file=sys.stderr)
        return 2

    print("=== HOST & BINARIES ===")
    print("uptime:", subprocess.check_output(["uptime"], text=True).strip())
    print("nproc:", subprocess.check_output(["nproc"], text=True).strip())
    printed_paths = [p for _, p in targets]
    if not args.no_ref_zsh:
        printed_paths.append("/usr/bin/zsh")
    for p in printed_paths:
        if Path(p).exists():
            st = Path(p).stat()
            print(f"  {p}: {st.st_size:,} bytes ({st.st_size/1024:.1f} KiB)")

    base_env = {"PATH": "/usr/local/bin:/usr/bin:/bin", "LC_ALL": "C", "OSH_NO_CACHE": "1"}

    workloads = [
        Workload(
            "Z1_zsh_while_200k",
            "200k while (( i < 200000 ))",
            "i=0; s=0; while (( i < 200000 )); do (( s += i )); (( i++ )); done; echo $s",
            "19999900000\n",
        ),
        Workload(
            "Z2_zsh_arith_for_200k",
            "200k for (( i=0; i<200000; i++ ))",
            "s=0; for (( i=0; i<200000; i++ )); do (( s += i )); done; echo $s",
            "19999900000\n",
        ),
        Workload(
            "Z3_zsh_str_concat_50k",
            "50k scalar s+='x'",
            's=""; i=0; while (( i < 50000 )); do s+="x"; (( i++ )); done; echo ${#s}',
            "50000\n",
        ),
        Workload(
            "Z4_zsh_arr_push_50k",
            "50k array a+=($i)",
            "a=(); i=0; while (( i < 50000 )); do a+=($i); (( i++ )); done; echo ${#a}",
            "50000\n",
        ),
        Workload(
            "Z5_zsh_assoc_20k",
            "20k typeset -A m[$i]=$i",
            "typeset -A m; i=0; while (( i < 20000 )); do m[$i]=$i; (( i++ )); done; echo ${#m}",
            "20000\n",
        ),
        Workload(
            "Z6_zsh_arr_push_pair_20k",
            "20k array a+=($i x)",
            "a=(); i=0; while (( i < 20000 )); do a+=($i x); (( i++ )); done; echo ${#a}",
            "40000\n",
        ),
        Workload(
            "Z7_zsh_param_sub_20k",
            "20k ${x//_/-} + [[ == *bar* ]]",
            "x=foo_bar_baz_qux; i=0; while (( i < 20000 )); do y=${x//_/-}; [[ $y == *bar* ]]; (( i++ )); done; echo $y",
            "foo-bar-baz-qux\n",
        ),
        Workload(
            "Z7b_zsh_param_sub_4kb",
            "500x 4KB ${x//_/-}",
            'x=$(printf "foo_bar_%.0s" {1..512}); i=0; while (( i < 500 )); do y=${x//_/-}; (( i++ )); done; echo ${#y}',
            "4096\n",
        ),
        Workload(
            "Z8_zsh_neg_index_20k",
            "10k build + 20k ${a[-1]}",
            "a=(); i=0; while (( i < 10000 )); do a+=($i); (( i++ )); done; i=0; last=0; while (( i < 20000 )); do last=${a[-1]}; (( i++ )); done; echo $last",
            "9999\n",
        ),
    ]

    with tempfile.TemporaryDirectory(prefix="osh-zbench-") as td:
        configs: list[ShellCfg] = []
        # Use separate dirs so argv[0] is literally "zsh" for each binary.
        for idx, (label, target) in enumerate(targets):
            d = Path(td) / f"zsh-{idx}"
            d.mkdir()
            (d / "zsh").symlink_to(target)
            configs.append(ShellCfg(label, [str(d / "zsh")], dict(base_env)))
        if not args.no_ref_zsh and Path("/usr/bin/zsh").exists():
            configs.append(ShellCfg("/usr/bin/zsh", ["/usr/bin/zsh", "-f"], dict(base_env)))
        ref_name = "blood-base" if any(c.name == "blood-base" for c in configs) else configs[0].name

        for w in workloads:
            print(f"\n=== {w.name}: {w.desc} (expected={w.expected.strip()!r}, rounds={args.rounds}, 1 warmup) ===")
            timings: dict[str, list[float]] = {c.name: [] for c in configs}
            errors: dict[str, int] = {c.name: 0 for c in configs}

            def run_one(c: ShellCfg) -> tuple[float, bool]:
                t0 = time.perf_counter()
                try:
                    r = subprocess.run(
                        [*c.cmd, "-c", w.script],
                        stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE,
                        env=c.env,
                        text=True,
                        timeout=60,
                    )
                    dt_ms = (time.perf_counter() - t0) * 1000.0
                    ok = r.returncode == 0 and r.stdout == w.expected
                    if not ok:
                        print(f"  ERROR {c.name}: rc={r.returncode} stdout={r.stdout!r} stderr={r.stderr!r}")
                    return dt_ms, ok
                except subprocess.TimeoutExpired:
                    return 60000.0, False

            for c in configs:
                run_one(c)
            for _ in range(args.rounds):
                for c in configs:
                    dt_ms, ok = run_one(c)
                    timings[c.name].append(dt_ms)
                    if not ok:
                        errors[c.name] += 1

            base_p50 = statistics.median(timings[ref_name])
            print(f"{'Config':<16} {'p50 (ms)':>10} {'min-max':>22} {'speedup':>10} {'err':>5}")
            for c in configs:
                xs = timings[c.name]
                p50 = statistics.median(xs)
                lo, hi = min(xs), max(xs)
                spd = base_p50 / p50 if p50 > 0 else 0.0
                print(f"{c.name:<16} {p50:>10.2f} {lo:>8.2f}-{hi:<8.2f}     {spd:>7.2f}x {errors[c.name]:>5}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
