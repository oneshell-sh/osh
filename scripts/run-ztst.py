#!/usr/bin/env python3
"""Parallel differential runner for upstream Zsh Test/*.ztst files.

Runs each `%test` block (with its file's `%prep` setup in an isolated temp dir) under
both `/usr/bin/zsh` (control) and `osh`, comparing exit code and stdout/stderr parity.
Tests that fail or skip under control `/usr/bin/zsh` (e.g. build-tree-only modules or
root-only tests) are reported as ENV_SKIP rather than false failures, and coverage is
checked against a pinned baseline so silent skips cannot inflate pass rates.
"""

import argparse
import concurrent.futures
import glob
import json
import os
import re
import shutil
import stat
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
    expected_err_spec: list[tuple[bool, str]]


def ztst_glob_to_regex(pat: str) -> re.Pattern[str]:
    """Converts a Zsh extended-glob `*>` / `*?` expectation line into an anchored regex."""
    out = ["^"]
    i = 0
    n = len(pat)
    while i < n:
        c = pat[i]
        if c == "\\" and i + 1 < n:
            out.append(re.escape(pat[i + 1]))
            i += 2
            continue
        if pat[i : i + 3] == "(#c":
            end = pat.find(")", i + 3)
            if end != -1:
                inner = pat[i + 3 : end]
                if re.fullmatch(r"\d+(?:,\d*)?|,\d+", inner):
                    out.append("{" + inner + "}")
                    i = end + 1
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
    """Returns True if `raw` lines match every `(is_pattern, line)` entry in `spec`."""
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


def normalize_stderr(
    raw: bytes,
    work_dir: Path,
    shell_bin: str,
    shell_name: str,
) -> bytes:
    """Normalizes only genuine shell-identity, line-number prefix, and workdir differences."""
    text = raw.decode("utf-8", errors="surrogateescape")
    text = text.replace(str(work_dir), "<ZTST_TMP>")
    text = text.replace(shell_bin, "<ZTST_SHELL>")
    sh_re = rf"(?:<ZTST_SHELL>|{re.escape(shell_name)}|zsh|osh|\(eval\)|\(anon\))"
    text = re.sub(
        rf"(?m)^\+(?:<ZTST_SHELL>|{re.escape(shell_name)}|zsh|osh|\(eval\)):(\d+)>",
        r"+<sh>:\1>",
        text,
    )
    text = re.sub(
        rf"(?m)^{sh_re}:(?![0-9]+:)([^:\s]+):(?:[0-9]+:)? ",
        r"<sh>: \1: ",
        text,
    )
    text = re.sub(
        rf"(?m)^{sh_re}(?::\d+)?: (?:eval: )?",
        "<sh>: ",
        text,
    )
    text = re.sub(r"(?m)^([A-Za-z_][A-Za-z0-9_-]*):\d+: ", r"\1: ", text)
    text = re.sub(
        rf"(?<=: )(?:<ZTST_SHELL>|{re.escape(shell_name)}|zsh|osh|\(eval\))(?::\d+)?: ",
        "<sh>: ",
        text,
    )
    return text.encode("utf-8", errors="surrogateescape")


def normalize_err_spec(spec: list[tuple[bool, str]]) -> list[tuple[bool, str]]:
    """Normalizes leading shell-identity prefixes in `?` / `*?` expectations."""
    out: list[tuple[bool, str]] = []
    for is_pat, line in spec:
        if is_pat:
            norm = re.sub(
                r"^(?:\\\(eval\\\)|\\\(anon\\\)|zsh):(?!(?:[0-9]+|\*|\?):)([^:\s]+):(?:(?:\d+|\*|\?):)? ",
                r"<sh>: \1: ",
                line,
            )
            norm = re.sub(
                r"^(?:\\\(eval\\\)|\\\(anon\\\)|zsh)(?::(?:\d+|\*|\?))?: ",
                "<sh>: ",
                norm,
            )
            out.append((True, norm))
        else:
            norm = normalize_stderr(
                line.encode("utf-8", errors="surrogateescape"),
                Path("/nonexistent"),
                "/nonexistent",
                "zsh",
            ).decode("utf-8", errors="surrogateescape")
            out.append((False, norm))
    return out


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
                err_spec: list[tuple[bool, str]] = []
                while i < n:
                    nxt = lines[i]
                    if nxt.startswith(">"):
                        out_lines.append(nxt[1:])
                        out_spec.append((False, nxt[1:]))
                        i += 1
                    elif nxt.startswith("?"):
                        err_lines.append(nxt[1:])
                        err_spec.append((False, nxt[1:]))
                        i += 1
                    elif nxt.startswith("*>"):
                        out_spec.append((True, nxt[2:]))
                        i += 1
                    elif nxt.startswith("*?"):
                        err_spec.append((True, nxt[2:]))
                        i += 1
                    elif nxt.startswith("<") or nxt.startswith("F:"):
                        # Stdin or ZTST failure explanation.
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
                            expected_err_spec=err_spec,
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

        if osh_name == "osh":
            o_bin_dir = Path(tmp) / "bin"
            o_bin_dir.mkdir()
            o_exec_path = o_bin_dir / "zsh"
            o_exec_path.symlink_to(osh_bin)
            osh_exec = str(o_exec_path)
            osh_exec_name = "zsh"
        else:
            osh_exec = osh_bin
            osh_exec_name = osh_name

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
                env={**env, "ZTST_exe": osh_exec},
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
                    [osh_exec, "-fc", run_code],
                    cwd=o_cwd,
                    env={**env, "ZTST_exe": osh_exec},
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
            o_out_norm = normalize_output(orr.stdout, o_dir, osh_exec, osh_exec_name)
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

            z_err_norm = normalize_stderr(zr.stderr, z_dir, zsh_bin, zsh_name)
            o_err_norm = normalize_stderr(orr.stderr, o_dir, osh_exec, osh_exec_name)
            if "D" in case.flags:
                err_ok = True
            elif o_err_norm == z_err_norm:
                err_ok = True
            elif case.expected_err_spec and "q" not in case.flags:
                norm_err_spec = normalize_err_spec(case.expected_err_spec)
                if matches_expected_spec(o_err_norm, norm_err_spec):
                    err_ok = True
                else:
                    # When unset `$ZTST_fd` produces identical leading `print -u` lines in both
                    # shells, strip matching leading lines and verify the remaining lines against
                    # `norm_err_spec` (e.g. `D03procsubst#20` with PID-suffixed `nosuchcommand$$`).
                    z_lines = z_err_norm.splitlines(keepends=True)
                    o_lines = o_err_norm.splitlines(keepends=True)
                    common = 0
                    while (
                        common < len(z_lines)
                        and common < len(o_lines)
                        and z_lines[common] == o_lines[common]
                    ):
                        common += 1
                    err_ok = common > 0 and matches_expected_spec(
                        b"".join(o_lines[common:]), norm_err_spec
                    )
            elif (
                "q" in case.flags
                and case.expected_err_spec
                and any("$myfd" in line for _, line in case.expected_err_spec)
            ):
                # Upstream `q` tests explicitly interpolate the shell-allocated `{myfd}` (>= 10)
                # because different shells keep different internal FDs open above 9.
                z_fd_norm = re.sub(rb"\b[1-9][0-9]+\b", b"<ALLOC_FD>", z_err_norm)
                o_fd_norm = re.sub(rb"\b[1-9][0-9]+\b", b"<ALLOC_FD>", o_err_norm)
                err_ok = o_fd_norm == z_fd_norm
            else:
                err_ok = False

            if rc_ok and out_ok and err_ok:
                passed += 1
            else:
                failed += 1
                kinds = []
                if not rc_ok:
                    kinds.append("rc")
                if not out_ok:
                    kinds.append("out")
                if not err_ok:
                    kinds.append("err")
                rc_op = "==" if rc_ok else "!="
                parts = [f"[{'+'.join(kinds)}] rc {orr.returncode}{rc_op}{zr.returncode}"]
                if not out_ok:
                    parts.append(f"out osh={o_out_norm[:120]!r} vs zsh={z_out_norm[:120]!r}")
                if not err_ok:
                    parts.append(f"err osh={o_err_norm[:160]!r} vs zsh={z_err_norm[:160]!r}")
                failures.append((case.index, case.desc, " | ".join(parts)))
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


def load_baseline(path: Path) -> dict:
    """Loads and validates a pinned coverage baseline JSON file."""
    data = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(data, dict):
        raise ValueError("baseline root must be a JSON object")
    min_total = data.get("min_total_executed")
    files = data.get("files")
    excluded = data.get("excluded_files", {})
    if not isinstance(min_total, int) or min_total <= 0:
        raise ValueError("baseline 'min_total_executed' must be a positive integer")
    if not isinstance(files, dict) or not all(
        isinstance(k, str) and isinstance(v, int) and v > 0 for k, v in files.items()
    ):
        raise ValueError("baseline 'files' must map filename -> positive int")
    if not isinstance(excluded, dict) or not all(
        isinstance(k, str) and isinstance(v, str) and v.strip() for k, v in excluded.items()
    ):
        raise ValueError("baseline 'excluded_files' must map filename -> non-empty reason string")
    return data


def evaluate_coverage(results: list[dict], baseline: dict | None) -> tuple[bool, list[str]]:
    """Checks zero-executed guard and optional pinned per-file/total coverage baseline."""
    violations: list[str] = []
    by_file = {r["file"]: r for r in results}
    tot_executed = sum(r["passed"] + r["failed"] for r in results)

    if tot_executed <= 0:
        violations.append("0 test cases executed (all skipped); refusing to report pass")

    if baseline is not None:
        min_total = baseline["min_total_executed"]
        expected_files: dict[str, int] = baseline["files"]
        excluded_files: dict[str, str] = baseline.get("excluded_files", {})

        for fname, min_count in sorted(expected_files.items()):
            if fname not in by_file:
                violations.append(f"missing baseline file: {fname} (expected >= {min_count} executed)")
                continue
            executed = by_file[fname]["passed"] + by_file[fname]["failed"]
            if executed < min_count:
                violations.append(
                    f"coverage regression in {fname}: executed {executed} < baseline {min_count}"
                )

        for fname in sorted(excluded_files):
            if fname not in by_file:
                violations.append(f"missing excluded baseline file from run: {fname}")

        for fname, r in sorted(by_file.items()):
            executed = r["passed"] + r["failed"]
            if executed == 0 and fname not in excluded_files:
                violations.append(
                    f"undocumented 0-executed file: {fname} (total={r['total']}, skipped={r['env_skip']})"
                )

        if tot_executed < min_total:
            violations.append(
                f"total executed {tot_executed} < baseline min_total_executed {min_total}"
            )

    return len(violations) == 0, violations


def make_executable_script(path: Path, body: str) -> str:
    path.write_text(body, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return str(path)


def run_self_check(zsh_bin: str, ztst_dir: str | None) -> int:
    """Runs negative and positive controls proving the harness catches rc, stdout, stderr, and coverage failures."""
    with tempfile.TemporaryDirectory(prefix="ztst_selfcheck_") as tmpdir:
        tmp = Path(tmpdir)

        # (a) Wrong rc and wrong stdout negative controls.
        rc_out_ztst = tmp / "S01rc_out.ztst"
        rc_out_ztst.write_text(
            "%test\n"
            "  print hello\n"
            "0:stdout and rc check\n"
            ">hello\n",
            encoding="utf-8",
        )
        res_false = run_file_suite(rc_out_ztst, zsh_bin, "/bin/false", 2.0, 0)
        if res_false["failed"] != 1 or res_false["passed"] != 0:
            print("SELF_CHECK_FAIL(a1): harness failed to catch /bin/false rc mismatch", file=sys.stderr)
            return 2

        wrong_stdout_bin = make_executable_script(
            tmp / "fake_wrong_stdout.sh",
            "#!/bin/sh\nprintf 'wrong\\n'\nexit 0\n",
        )
        res_out = run_file_suite(rc_out_ztst, zsh_bin, wrong_stdout_bin, 2.0, 0)
        if res_out["failed"] != 1 or "[out]" not in res_out["failures"][0][2]:
            print(
                f"SELF_CHECK_FAIL(a2): harness failed to catch wrong stdout (res={res_out})",
                file=sys.stderr,
            )
            return 2

        if ztst_dir:
            sample = sorted(Path(ztst_dir).glob("A01grammar.ztst"))
            if not sample:
                print("SELF_CHECK_FAIL(a3): missing A01grammar.ztst in --ztst-dir", file=sys.stderr)
                return 2
            res_real = run_file_suite(sample[0], zsh_bin, "/bin/false", 2.0, 5)
            if res_real["failed"] == 0:
                print(
                    "SELF_CHECK_FAIL(a3): harness failed to detect /bin/false mismatch on A01grammar.ztst",
                    file=sys.stderr,
                )
                return 2

        # (b) IDENTICAL stdout & exit code (0) with DELIBERATELY WRONG stderr must fail,
        # while normalized equivalent shell prefix must pass.
        err_ztst = tmp / "S02stderr.ztst"
        err_ztst.write_text(
            "%test\n"
            "  print ok\n"
            "  print -u2 'zsh:1: real diagnostic message'\n"
            "  true\n"
            "0:strict stderr parity check\n"
            ">ok\n"
            "?(eval):1: real diagnostic message\n",
            encoding="utf-8",
        )
        bogus_err_bin = make_executable_script(
            tmp / "fake_bogus_stderr.sh",
            "#!/bin/sh\nprintf 'ok\\n'\nprintf 'bogus error\\n' >&2\nexit 0\n",
        )
        res_bogus_err = run_file_suite(err_ztst, zsh_bin, bogus_err_bin, 2.0, 0)
        if (
            res_bogus_err["failed"] != 1
            or res_bogus_err["passed"] != 0
            or "[err]" not in res_bogus_err["failures"][0][2]
            or "rc 0==0" not in res_bogus_err["failures"][0][2]
        ):
            print(
                f"SELF_CHECK_FAIL(b1): harness failed to catch bogus stderr with identical rc=0 & stdout (res={res_bogus_err})",
                file=sys.stderr,
            )
            return 2

        good_err_bin = make_executable_script(
            tmp / "osh",
            "#!/bin/sh\nprintf 'ok\\n'\nprintf 'osh: real diagnostic message\\n' >&2\nexit 0\n",
        )
        res_good_err = run_file_suite(err_ztst, zsh_bin, good_err_bin, 2.0, 0)
        if res_good_err["passed"] != 1 or res_good_err["failed"] != 0:
            print(
                f"SELF_CHECK_FAIL(b2): harness rejected equivalent shell-prefix stderr (res={res_good_err})",
                file=sys.stderr,
            )
            return 2

        # (c) Zero-executed and below-baseline coverage negative controls.
        zero_res = [{"file": "A01grammar.ztst", "total": 5, "passed": 0, "failed": 0, "env_skip": 5}]
        ok_zero, viol_zero = evaluate_coverage(zero_res, None)
        if ok_zero or not any("0 test cases executed" in v for v in viol_zero):
            print(f"SELF_CHECK_FAIL(c1): failed to reject zero-executed run ({viol_zero})", file=sys.stderr)
            return 2

        sample_baseline = {
            "min_total_executed": 100,
            "files": {"A01grammar.ztst": 91, "B01cd.ztst": 9},
            "excluded_files": {"B06fc.ztst": "build-tree binary"},
        }
        below_file_res = [
            {"file": "A01grammar.ztst", "total": 109, "passed": 90, "failed": 0, "env_skip": 19},
            {"file": "B01cd.ztst", "total": 10, "passed": 10, "failed": 0, "env_skip": 0},
            {"file": "B06fc.ztst", "total": 4, "passed": 0, "failed": 0, "env_skip": 4},
        ]
        ok_below_file, viol_below_file = evaluate_coverage(below_file_res, sample_baseline)
        if ok_below_file or not any("A01grammar.ztst" in v for v in viol_below_file):
            print(
                f"SELF_CHECK_FAIL(c2): failed to catch per-file coverage drop ({viol_below_file})",
                file=sys.stderr,
            )
            return 2

        missing_file_res = [
            {"file": "A01grammar.ztst", "total": 109, "passed": 100, "failed": 0, "env_skip": 9},
            {"file": "B06fc.ztst", "total": 4, "passed": 0, "failed": 0, "env_skip": 4},
        ]
        ok_missing, viol_missing = evaluate_coverage(missing_file_res, sample_baseline)
        if ok_missing or not any("B01cd.ztst" in v for v in viol_missing):
            print(
                f"SELF_CHECK_FAIL(c3): failed to catch missing baseline file ({viol_missing})",
                file=sys.stderr,
            )
            return 2

        below_total_res = [
            {"file": "A01grammar.ztst", "total": 109, "passed": 91, "failed": 0, "env_skip": 18},
            {"file": "B01cd.ztst", "total": 10, "passed": 9, "failed": 0, "env_skip": 1},
            {"file": "B06fc.ztst", "total": 4, "passed": 0, "failed": 0, "env_skip": 4},
        ]
        ok_valid, viol_valid = evaluate_coverage(below_total_res, sample_baseline)
        if not ok_valid:
            print(f"SELF_CHECK_FAIL(c4): rejected valid baseline coverage ({viol_valid})", file=sys.stderr)
            return 2

        strict_total_baseline = {**sample_baseline, "min_total_executed": 101}
        ok_below_tot, viol_below_tot = evaluate_coverage(below_total_res, strict_total_baseline)
        if ok_below_tot or not any("min_total_executed" in v for v in viol_below_tot):
            print(
                f"SELF_CHECK_FAIL(c5): failed to catch total coverage drop ({viol_below_tot})",
                file=sys.stderr,
            )
            return 2

    print(
        "SELF_CHECK_OK: caught rc/stdout mismatch, caught bogus stderr with rc=0 & identical stdout, "
        "accepted normalized shell-prefix stderr, and caught zero-executed/below-baseline/missing-file coverage"
    )
    return 0


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--ztst-dir")
    ap.add_argument("--osh")
    ap.add_argument("--zsh", default="/usr/bin/zsh")
    ap.add_argument("--baseline")
    ap.add_argument("--glob", default="[ABCDEVZ]*.ztst")
    # The slowest case, in A05execution, takes three seconds.
    ap.add_argument("--timeout", type=float, default=10.0)
    ap.add_argument("--max-cases", type=int, default=0)
    ap.add_argument("--show-failures", type=int, default=5)
    ap.add_argument("--self-check", action="store_true")
    args = ap.parse_args()

    zsh_bin = os.path.abspath(args.zsh) if "/" in args.zsh else args.zsh

    if args.self_check:
        return run_self_check(zsh_bin, args.ztst_dir)

    if not args.ztst_dir or not args.osh:
        ap.error("--ztst-dir and --osh are required unless --self-check is set")

    osh_bin = os.path.abspath(args.osh) if "/" in args.osh else args.osh

    baseline = None
    if args.baseline:
        try:
            baseline = load_baseline(Path(args.baseline))
        except (OSError, ValueError, json.JSONDecodeError) as exc:
            print(f"ERROR: invalid baseline file '{args.baseline}': {exc}", file=sys.stderr)
            return 2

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
        if args.show_failures != 0 and r["failures"]:
            shown = r["failures"] if args.show_failures < 0 else r["failures"][: args.show_failures]
            for idx, desc, detail in shown:
                print(f"   #{idx} {desc}: {detail}")
    print("-" * 52)
    denom = tot_p + tot_f
    rate = f"{(100.0 * tot_p / denom):5.1f}%" if denom else "n/a"
    print(f"{'TOTAL':<24} {tot_p:>5} {tot_f:>5} {tot_s:>5} {rate:>7}  (timeouts={tot_t})")

    cov_ok, violations = evaluate_coverage(results, baseline)
    active_files = sum(1 for r in results if (r["passed"] + r["failed"]) > 0)
    zero_files = [r for r in results if (r["passed"] + r["failed"]) == 0]
    total_parsed = denom + tot_s
    print(
        f"COVERAGE: files={len(results)} (active={active_files}, excluded/0-exec={len(zero_files)}) "
        f"executed={denom}/{total_parsed} env_skip={tot_s}"
    )
    if baseline is not None:
        excluded_reasons = baseline.get("excluded_files", {})
        for r in zero_files:
            reason = excluded_reasons.get(r["file"], "UNDOCUMENTED")
            print(f"  EXCLUDED {r['file']} ({r['env_skip']} skipped): {reason}")
        if cov_ok:
            print(
                f"BASELINE_OK: executed={denom} >= min_total_executed={baseline['min_total_executed']} "
                f"across {len(baseline['files'])} required files"
            )
    if not cov_ok:
        for v in violations:
            print(f"COVERAGE_FAIL: {v}", file=sys.stderr)
        return 1

    return 0 if tot_f == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
