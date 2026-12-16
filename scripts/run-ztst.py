#!/usr/bin/env python3
"""Parallel differential runner for upstream Zsh Test/*.ztst files.

Runs each `%test` block (with its file's `%prep` setup in an isolated temp dir) under
both `/usr/bin/zsh` (control) and `osh`, comparing exit code and stdout/stderr parity.
Tests that fail or skip under control `/usr/bin/zsh` (e.g. build-tree-only modules or
root-only tests) are reported as ENV_SKIP rather than false failures.
"""

import argparse
import concurrent.futures
import glob
import os
import re
import shutil
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path

STATUS_LINE_RE = re.compile(r"^(-?\d+)([dDfq]*):(.*)$")


@dataclass
class ZtstCase:
    file: str
    index: int
    desc: str
    expected_rc: int
    flags: str
    code: str
    expected_out: str
    expected_err: str


def parse_ztst(path: Path) -> tuple[str, list[ZtstCase]]:
    lines = path.read_text(errors="replace").splitlines()
    section = None
    prep_lines: list[str] = []
    cases: list[ZtstCase] = []

    i = 0
    n = len(lines)
    while i < n:
        line = lines[i]
        stripped = line.strip()
        if stripped in ("%prep", "%test", "%clean"):
            section = stripped
            i += 1
            continue
        if section == "%prep":
            if line.startswith(" ") or line.startswith("\t") or not stripped:
                prep_lines.append(line[2:] if line.startswith("  ") else line.lstrip("\t"))
            i += 1
            continue
        if section != "%test":
            i += 1
            continue

        # Skip comments / blank lines between test blocks.
        if not stripped or line.startswith("#"):
            i += 1
            continue

        # Collect indented code lines until a status line.
        code_lines: list[str] = []
        while i < n:
            cur = lines[i]
            if cur.strip() in ("%prep", "%test", "%clean"):
                break
            m = STATUS_LINE_RE.match(cur)
            if m:
                expected_rc = int(m.group(1))
                flags = m.group(2)
                desc = m.group(3).strip()
                i += 1
                out_lines: list[str] = []
                err_lines: list[str] = []
                while i < n:
                    nxt = lines[i]
                    if nxt.startswith(">"):
                        out_lines.append(nxt[1:])
                        i += 1
                    elif nxt.startswith("?"):
                        err_lines.append(nxt[1:])
                        i += 1
                    elif (
                        nxt.startswith("<")
                        or nxt.startswith("*>")
                        or nxt.startswith("*?")
                        or nxt.startswith("F:")
                    ):
                        # Stdin, pattern-matched expectations, or ZTST failure explanation.
                        i += 1
                    else:
                        break
                code = "\n".join(code_lines).strip()
                if code:
                    cases.append(
                        ZtstCase(
                            file=path.name,
                            index=len(cases) + 1,
                            desc=desc,
                            expected_rc=expected_rc,
                            flags=flags,
                            code=code,
                            expected_out="\n".join(out_lines),
                            expected_err="\n".join(err_lines),
                        )
                    )
                break
            if cur.startswith("  "):
                code_lines.append(cur[2:])
            elif cur.startswith("\t"):
                code_lines.append(cur[1:])
            elif not cur.strip():
                code_lines.append("")
            else:
                # Non-indented directive (e.g. `<stdin` before status)
                code_lines.append(cur)
            i += 1
        else:
            break

    return "\n".join(prep_lines), cases


def run_file_suite(
    ztst_path: Path,
    zsh_bin: str,
    osh_bin: str,
    timeout_s: float,
    max_cases: int,
) -> dict:
    prep, cases = parse_ztst(ztst_path)
    if max_cases > 0:
        cases = cases[:max_cases]

    # Run all cases in a file by preparing a fresh directory per shell and running each case
    # inside a clean sub-invocation with the prep script sourced in the prepared cwd.
    passed = 0
    failed = 0
    env_skip = 0
    timeouts = 0
    failures: list[tuple[int, str, str]] = []

    tmp = tempfile.mkdtemp(prefix=f"ztst_{ztst_path.stem}_")
    try:
        z_dir = Path(tmp) / "zsh"
        o_dir = Path(tmp) / "osh"
        z_dir.mkdir()
        o_dir.mkdir()

        env = os.environ.copy()
        env["LC_ALL"] = "C"
        env["TERM"] = "dumb"
        env["ZTST_testdir"] = str(ztst_path.parent)
        env["ZTST_srcdir"] = str(ztst_path.parent)

        # Run %prep once in each dir if present (with zsh_bin so both dirs have identical fixtures,
        # including chmod 000 files like C02cond's unmodish).
        if prep.strip():
            prep_script = f"ZTST_testdir={ztst_path.parent!s}\n{prep}\npwd > .ztst_cwd\n"
            zp = subprocess.run(
                [zsh_bin, "-fc", prep_script],
                cwd=z_dir,
                env={**env, "ZTST_exe": zsh_bin},
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                timeout=timeout_s,
            )
            if zp.returncode != 0:
                return {
                    "file": ztst_path.name,
                    "total": len(cases),
                    "passed": 0,
                    "failed": 0,
                    "env_skip": len(cases),
                    "timeouts": 0,
                    "failures": [],
                    "prep_skip": True,
                }
            subprocess.run(
                [zsh_bin, "-fc", prep_script],
                cwd=o_dir,
                env={**env, "ZTST_exe": osh_bin},
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                timeout=timeout_s,
            )
            cwd_file = z_dir / ".ztst_cwd"
            if cwd_file.exists():
                rel = os.path.relpath(cwd_file.read_text().strip(), z_dir)
                z_cwd = z_dir / rel
                o_cwd = o_dir / rel
            else:
                z_cwd, o_cwd = z_dir, o_dir
        else:
            z_cwd, o_cwd = z_dir, o_dir

        for case in cases:
            if "f" in case.flags:
                env_skip += 1
                continue
            try:
                zr = subprocess.run(
                    [zsh_bin, "-fc", case.code],
                    cwd=z_cwd,
                    env={**env, "ZTST_exe": zsh_bin},
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    timeout=timeout_s,
                )
            except subprocess.TimeoutExpired:
                env_skip += 1
                continue

            # If system /usr/bin/zsh itself disagrees with expected_rc (needs prep state or module), skip as ENV_SKIP.
            if zr.returncode != case.expected_rc:
                env_skip += 1
                continue

            try:
                orr = subprocess.run(
                    [osh_bin, "-fc", case.code],
                    cwd=o_cwd,
                    env={**env, "ZTST_exe": osh_bin},
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    timeout=timeout_s,
                )
            except subprocess.TimeoutExpired:
                timeouts += 1
                failed += 1
                failures.append((case.index, case.desc, f"TIMEOUT ({timeout_s}s)"))
                continue

            z_out_norm = zr.stdout.replace(str(z_dir).encode(), b"<ZTST_TMP>")
            o_out_norm = orr.stdout.replace(str(o_dir).encode(), b"<ZTST_TMP>")
            rc_ok = orr.returncode == zr.returncode
            out_ok = ("d" in case.flags) or (o_out_norm == z_out_norm)
            err_ok = (
                ("D" in case.flags)
                or (not case.expected_err and not zr.stderr and not orr.stderr)
                or (bool(zr.stderr) == bool(orr.stderr))
            )
            if rc_ok and out_ok and err_ok:
                passed += 1
            else:
                failed += 1
                detail = (
                    f"rc {orr.returncode}!={zr.returncode} | "
                    f"out osh={orr.stdout[:80]!r} vs zsh={zr.stdout[:80]!r} | "
                    f"err osh={orr.stderr[:80]!r} vs zsh={zr.stderr[:80]!r}"
                )
                failures.append((case.index, case.desc, detail))
    finally:
        for root, dirs, files in os.walk(tmp, topdown=False):
            for name in files:
                p = os.path.join(root, name)
                if not os.path.islink(p):
                    try:
                        os.chmod(p, 0o600)
                    except OSError:
                        pass
            for name in dirs:
                p = os.path.join(root, name)
                if not os.path.islink(p):
                    try:
                        os.chmod(p, 0o700)
                    except OSError:
                        pass
        shutil.rmtree(tmp, ignore_errors=True)

    return {
        "file": ztst_path.name,
        "total": len(cases),
        "passed": passed,
        "failed": failed,
        "env_skip": env_skip,
        "timeouts": timeouts,
        "failures": failures,
        "prep_skip": False,
    }


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--ztst-dir", required=True)
    ap.add_argument("--osh", required=True)
    ap.add_argument("--zsh", default="/usr/bin/zsh")
    ap.add_argument("--glob", default="[ABCDEVZ]*.ztst")
    ap.add_argument("--timeout", type=float, default=3.0)
    ap.add_argument("--max-cases", type=int, default=0)
    ap.add_argument("--show-failures", type=int, default=5)
    ap.add_argument("--self-check", action="store_true")
    args = ap.parse_args()

    osh_bin = os.path.abspath(args.osh) if "/" in args.osh else args.osh
    zsh_bin = os.path.abspath(args.zsh) if "/" in args.zsh else args.zsh

    if args.self_check:
        # Seed known-bad binary (/bin/false) to prove harness detects mismatches (Build the Lever).
        sample = sorted(Path(args.ztst_dir).glob("A01grammar.ztst"))
        if not sample:
            print("SELF_CHECK_FAIL: missing A01grammar.ztst", file=sys.stderr)
            return 2
        res = run_file_suite(sample[0], zsh_bin, "/bin/false", 2.0, 5)
        if res["failed"] == 0:
            print("SELF_CHECK_FAIL: harness failed to detect /bin/false mismatch", file=sys.stderr)
            return 2
        print(f"SELF_CHECK_OK: detected {res['failed']} failures on seeded /bin/false")
        return 0

    files = sorted(Path(p) for p in glob.glob(os.path.join(args.ztst_dir, args.glob)))
    if not files:
        print(f"ERROR: no files matched {args.glob} in {args.ztst_dir}", file=sys.stderr)
        return 2

    results = []
    with concurrent.futures.ThreadPoolExecutor(max_workers=min(12, os.cpu_count() or 4)) as ex:
        futs = [
            ex.submit(run_file_suite, f, zsh_bin, osh_bin, args.timeout, args.max_cases)
            for f in files
        ]
        for fut in concurrent.futures.as_completed(futs):
            results.append(fut.result())

    results.sort(key=lambda r: r["file"])
    tot_p = tot_f = tot_s = tot_t = 0
    print(f"{'File':<24} {'Pass':>5} {'Fail':>5} {'Skip':>5} {'Rate':>7}")
    print("-" * 52)
    for r in results:
        tot_p += r["passed"]
        tot_f += r["failed"]
        tot_s += r["env_skip"]
        tot_t += r["timeouts"]
        denom = r["passed"] + r["failed"]
        rate = f"{(100.0 * r['passed'] / denom):5.1f}%" if denom else "  n/a"
        print(f"{r['file']:<24} {r['passed']:>5} {r['failed']:>5} {r['env_skip']:>5} {rate:>7}")
        if args.show_failures > 0 and r["failures"]:
            for idx, desc, detail in r["failures"][: args.show_failures]:
                print(f"   #{idx} {desc}: {detail}")
    print("-" * 52)
    denom = tot_p + tot_f
    rate = f"{(100.0 * tot_p / denom):5.1f}%" if denom else "n/a"
    print(f"{'TOTAL':<24} {tot_p:>5} {tot_f:>5} {tot_s:>5} {rate:>7}  (timeouts={tot_t})")
    return 0 if tot_f == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
