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
    expected_out_spec: list[tuple[bool, str]]


def ztst_glob_to_regex(pat: str) -> re.Pattern[str]:
    """Converts a Zsh extended-glob `*>` expectation line into an anchored regex."""
    out = ["^"]
    i = 0
    n = len(pat)
    while i < n:
        c = pat[i]
        if c == "\\" and i + 1 < n:
            out.append(re.escape(pat[i + 1]))
            i += 2
            continue
        if c == "<":
            end = pat.find(">", i + 1)
            if end != -1:
                inner = pat[i + 1 : end]
                if re.fullmatch(r"[0-9]*-[0-9]*", inner):
                    out.append("[0-9]+")
                    i = end + 1
                    continue
        if c == "[":
            j = i + 1
            if j < n and pat[j] in ("^", "!"):
                j += 1
            if j < n and pat[j] == "]":
                j += 1
            while j < n and pat[j] != "]":
                j += 1
            if j < n:
                cls = pat[i : j + 1]
                i = j + 1
                if pat[i : i + 2] == "##":
                    out.append(cls + "+")
                    i += 2
                elif pat[i : i + 1] == "#":
                    out.append(cls + "*")
                    i += 1
                else:
                    out.append(cls)
                continue
        if c == "*":
            out.append(".*")
        elif c == "?":
            out.append(".")
        else:
            out.append(re.escape(c))
        i += 1
    out.append("$")
    return re.compile("".join(out))


def matches_expected_spec(raw: bytes, spec: list[tuple[bool, str]]) -> bool:
    """Returns True if `raw` stdout lines match every `(is_pattern, line)` entry in `spec`."""
    lines = raw.decode("utf-8", errors="surrogateescape").splitlines()
    if len(lines) != len(spec):
        return False
    for line, (is_pat, exp) in zip(lines, spec):
        if is_pat:
            if ztst_glob_to_regex(exp).match(line) is None:
                return False
        elif line != exp:
            return False
    return True


def extract_prep_state(prep: str) -> tuple[str, bool]:
    """Extracts top-level in-shell setup from `%prep` (modules, options, vars, functions).

    Tracks control-flow nesting (`if`/`fi`, `{`/`}`) so `setopt` statements nested inside
    helper conditionals (e.g. `C03traps` / `C05debug`) are never hoisted to top level.
    """
    needs_utf8 = "ZTST_find_UTF8" in prep
    lines = prep.splitlines()
    out: list[str] = []
    i = 0
    n = len(lines)
    if_depth = 0
    brace_depth = 0
    while i < n:
        raw = lines[i]
        s = raw.strip()
        if not s or s.startswith("#"):
            i += 1
            continue
        if if_depth == 0 and brace_depth == 0 and (
            s.startswith("function ")
            or re.match(r"^[A-Za-z_][A-Za-z0-9_]*\s*\(\s*\)\s*\{", s)
        ):
            block = [raw]
            depth = raw.count("{") - raw.count("}")
            i += 1
            while i < n and depth > 0:
                block.append(lines[i])
                depth += lines[i].count("{") - lines[i].count("}")
                i += 1
            out.extend(block)
            continue
        if re.match(r"^(if\s+!\s*)?zmodload\b", s) and brace_depth == 0:
            m = re.search(r"(zmodload\s+[^;&|\n]+)", s)
            if m:
                out.append(f"{m.group(1).strip()} 2>/dev/null || true")
        elif if_depth == 0 and brace_depth == 0:
            if re.match(r"^(setopt|unsetopt|hash\s+-d)\b", s):
                out.append(s)
            elif re.match(r"^(typeset\s+.*-A\b|mydir=\$PWD$|SHLVL=[0-9]+$)", s):
                out.append(s)
        if re.match(r"^if\b", s) and not re.search(r"\bfi\b", s):
            if_depth += 1
        elif re.match(r"^fi\b", s):
            if_depth = max(0, if_depth - 1)
        brace_depth = max(0, brace_depth + s.count("{") - s.count("}"))
        i += 1
    return "\n".join(out), needs_utf8


def normalize_output(
    raw: bytes,
    work_dir: Path,
    shell_bin: str,
    shell_name: str,
) -> bytes:
    text = raw.decode("utf-8", errors="surrogateescape")
    text = text.replace(str(work_dir), "<ZTST_TMP>")
    text = text.replace(shell_bin, "<ZTST_SHELL>")
    text = re.sub(rf"(?m)^\+{re.escape(shell_name)}:(\d+)>", r"+<SHELL>:\1>", text)
    text = re.sub(rf"(?m)^(%N:\s+){re.escape(shell_name)}$", r"\1<SHELL>", text)
    text = re.sub(r"(?:osh: (?:eval: )?|(?:zsh|\(eval\)):\d+: )", "<DIAG>: ", text)
    return text.encode("utf-8", errors="surrogateescape")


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
                out_spec: list[tuple[bool, str]] = []
                while i < n:
                    nxt = lines[i]
                    if nxt.startswith(">"):
                        out_lines.append(nxt[1:])
                        out_spec.append((False, nxt[1:]))
                        i += 1
                    elif nxt.startswith("?"):
                        err_lines.append(nxt[1:])
                        i += 1
                    elif nxt.startswith("*>"):
                        out_spec.append((True, nxt[2:]))
                        i += 1
                    elif nxt.startswith("<") or nxt.startswith("*?") or nxt.startswith("F:"):
                        # Stdin, pattern-matched stderr expectations, or ZTST failure explanation.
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
                            expected_out_spec=out_spec,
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

    prep_state, needs_utf8 = extract_prep_state(prep)
    zsh_name = os.path.basename(zsh_bin)
    osh_name = os.path.basename(osh_bin)

    # Run all cases in a file by preparing identically-named work directories per shell and
    # running each case with `%prep`'s in-shell state restored.
    passed = 0
    failed = 0
    env_skip = 0
    timeouts = 0
    failures: list[tuple[int, str, str]] = []

    tmp = tempfile.mkdtemp(prefix=f"ztst_{ztst_path.stem}_")
    try:
        z_dir = Path(tmp) / "z" / "p" / "work"
        o_dir = Path(tmp) / "o" / "p" / "work"
        z_dir.mkdir(parents=True)
        o_dir.mkdir(parents=True)

        env = os.environ.copy()
        if needs_utf8:
            env.pop("LC_ALL", None)
            env["LANG"] = "en_US.UTF-8"
        else:
            env["LC_ALL"] = "C"
        env["TERM"] = "dumb"
        env["ZTST_testdir"] = str(ztst_path.parent)
        env["ZTST_srcdir"] = str(ztst_path.parent)

        # Run %prep once in each dir if present (with zsh_bin so both dirs have identical fixtures,
        # including chmod 000 files like C02cond's unmodish).
        if prep.strip():
            utf8_helper = (
                "ZTST_fd=2\n"
                "ZTST_find_UTF8 () { echo en_US.UTF-8; return 0; }\n"
                if needs_utf8
                else "ZTST_fd=2\n"
            )
            z_cwd_file = Path(tmp) / "z_cwd"
            prep_script_z = (
                f"{utf8_helper}ZTST_testdir={ztst_path.parent!s}\n{prep}\npwd > '{z_cwd_file}'\n"
            )
            prep_script_o = f"{utf8_helper}ZTST_testdir={ztst_path.parent!s}\n{prep}\n"
            zp = subprocess.run(
                [zsh_bin, "-fc", prep_script_z],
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
                [zsh_bin, "-fc", prep_script_o],
                cwd=o_dir,
                env={**env, "ZTST_exe": osh_bin},
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                timeout=timeout_s,
            )
            if z_cwd_file.exists():
                rel = os.path.relpath(z_cwd_file.read_text().strip(), z_dir)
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
            run_code = f"{prep_state}\n{case.code}" if prep_state else case.code
            try:
                zr = subprocess.run(
                    [zsh_bin, "-fc", run_code],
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

            # If system /usr/bin/zsh itself disagrees with expected_rc or expected_out_spec
            # (needs build-tree Src/zsh, unavailable module, or exhibits a known upstream Zsh bug),
            # skip as ENV_SKIP rather than comparing against broken control output.
            if zr.returncode != case.expected_rc:
                env_skip += 1
                continue
            has_patterns = any(is_pat for is_pat, _ in case.expected_out_spec)
            if (
                case.expected_out_spec
                and "d" not in case.flags
                and "q" not in case.flags
                and "(eval)" not in case.expected_out
                and "(anon)" not in case.expected_out
                and not matches_expected_spec(zr.stdout, case.expected_out_spec)
            ):
                z_lines = zr.stdout.decode("utf-8", errors="replace").rstrip("\n").splitlines()
                e_lines = [ln for _, ln in case.expected_out_spec]
                if not (
                    not has_patterns
                    and "typeset -A" in case.code
                    and sorted(z_lines) == sorted(e_lines)
                ):
                    env_skip += 1
                    continue

            try:
                orr = subprocess.run(
                    [osh_bin, "-fc", run_code],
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

            z_out_norm = normalize_output(zr.stdout, z_dir, zsh_bin, zsh_name)
            o_out_norm = normalize_output(orr.stdout, o_dir, osh_bin, osh_name)
            rc_ok = orr.returncode == zr.returncode
            if "d" in case.flags or o_out_norm == z_out_norm:
                out_ok = True
            elif has_patterns:
                out_ok = matches_expected_spec(orr.stdout, case.expected_out_spec)
            elif (
                "typeset -A" in case.code
                and "(o" not in case.code
                and "(O" not in case.code
                and sorted(o_out_norm.splitlines()) == sorted(z_out_norm.splitlines())
            ):
                # Associative array iteration order is unspecified by Zsh unless sorted with `(o)`/`(O)`.
                out_ok = True
            else:
                out_ok = False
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
