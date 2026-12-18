#!/usr/bin/env python3
"""Runner for upstream Zsh Test/*.ztst files via Zsh's official Test/ztst.zsh harness.

Creates an isolated temporary Zsh build-tree layout per `.ztst` file so all 65 upstream
tests (including `P*`, `W*`, `X*`, `Y*`, `Z*`, stdin `<`, stateful `%prep`/`%test`, and
`$ZTST_testdir/../Src/zsh`) execute faithfully against either `osh` or control `/usr/bin/zsh`.
"""

from __future__ import annotations

import argparse
import concurrent.futures
from dataclasses import asdict, dataclass, field
import fnmatch
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from typing import Literal

DEFAULT_ZTST_ROOT = Path("/tmp/zsh-5.9.2-ztst")
DEFAULT_ZSH = Path("/usr/bin/zsh")

# Standard Zsh 5.9.2 module dependencies (from upstream Src/**/*.mdd `moddeps`).
# Used alongside runtime `zmodload -Ld` probing so V01zmodload.ztst can load and
# unload every dynamic module in valid dependency order.
STANDARD_MODDEPS: dict[str, tuple[str, ...]] = {
    "zsh/compctl": ("zsh/complete", "zsh/zle"),
    "zsh/complete": ("zsh/zle",),
    "zsh/complist": ("zsh/complete", "zsh/zle"),
    "zsh/computil": ("zsh/complete", "zsh/zle"),
    "zsh/deltochar": ("zsh/zle",),
    "zsh/zftp": ("zsh/net/tcp",),
    "zsh/zleparameter": ("zsh/zle",),
    "zsh/zutil": ("zsh/complete",),
}

# Standard Zsh 5.9.2 modules probed for static/builtin-module shells where
# `$module_path` has no `.so` files on disk (such as `osh`).
STANDARD_ZSH_MODULES: tuple[str, ...] = (
    "zsh/attr",
    "zsh/cap",
    "zsh/clone",
    "zsh/compctl",
    "zsh/complete",
    "zsh/complist",
    "zsh/computil",
    "zsh/curses",
    "zsh/datetime",
    "zsh/deltochar",
    "zsh/example",
    "zsh/files",
    "zsh/langinfo",
    "zsh/main",
    "zsh/mapfile",
    "zsh/mathfunc",
    "zsh/nearcolor",
    "zsh/net/socket",
    "zsh/net/tcp",
    "zsh/newuser",
    "zsh/param/private",
    "zsh/parameter",
    "zsh/pcre",
    "zsh/regex",
    "zsh/rlimits",
    "zsh/sched",
    "zsh/stat",
    "zsh/system",
    "zsh/termcap",
    "zsh/terminfo",
    "zsh/watch",
    "zsh/zftp",
    "zsh/zle",
    "zsh/zleparameter",
    "zsh/zprof",
    "zsh/zpty",
    "zsh/zselect",
    "zsh/zutil",
)

TEST_FAILED_RE = re.compile(r"^Test .+ failed: .*")
TEST_XPASSED_RE = re.compile(r"^Test .+ was expected to fail, but passed\.$")
WAS_TESTING_RE = re.compile(r"^Was testing: (.*)$")
FILE_SKIPPED_RE = re.compile(r"^.+: skipped \((.*)\)$")
CASE_SKIPPED_RE = re.compile(r"^Test case skipped: (.*)$")
END_FAIL_RE = re.compile(r"^.+: test (?:failed|XPassed)\.$")

StatusKind = Literal["pass", "fail", "skip", "timeout"]


@dataclass(frozen=True)
class ShellProbe:
    shell_path: Path
    module_dir: Path | None
    loaded_modules: tuple[str, ...]
    dynamic_modules: tuple[str, ...]
    module_deps: dict[str, tuple[str, ...]]


@dataclass
class FailureSnippet:
    header: str
    was_testing: str = ""
    excerpt: str = ""


@dataclass
class FileResult:
    file: str
    status: StatusKind
    exit_code: int | None
    duration_sec: float
    failed_cases: int = 0
    skipped_cases: int = 0
    skip_reason: str = ""
    failures: list[FailureSnippet] = field(default_factory=list)
    stderr_tail: str = ""


@dataclass
class SuiteReport:
    shell: str
    ztst_root: str
    glob: str
    continue_on_fail: bool
    total: int
    passed: int
    failed: int
    skipped: int
    timed_out: int
    total_failed_cases: int
    duration_sec: float
    results: list[FileResult]


def find_default_osh() -> Path | None:
    repo_root = Path(__file__).resolve().parent.parent
    candidates = [
        repo_root / "target" / "release" / "osh",
        repo_root / "target" / "forge" / "release" / "osh",
        repo_root / "target" / "forge" / "debug" / "osh",
        repo_root / "target" / "debug" / "osh",
    ]
    for path in candidates:
        if path.is_file() and os.access(path, os.X_OK):
            return path
    return None


def probe_shell(shell_path: Path) -> ShellProbe:
    """Queries the shell for module_path, loaded modules, and dependency declarations."""
    resolved = shell_path.resolve()
    module_dir: Path | None = None
    loaded: list[str] = []
    deps: dict[str, list[str]] = {}

    probe_cmd = (
        'for __d in $module_path; do print -r -- "MP:$__d"; done; '
        'for __m in $(zmodload 2>/dev/null); do print -r -- "LD:$__m"; done; '
        'zmodload -Ld 2>/dev/null | while IFS= read -r __line; do print -r -- "DP:$__line"; done'
    )
    try:
        proc = subprocess.run(
            [str(resolved), "+Z", "-fc", probe_cmd],
            capture_output=True,
            text=True,
            timeout=5.0,
            check=False,
        )
        for line in proc.stdout.splitlines():
            if line.startswith("MP:") and module_dir is None:
                cand = Path(line[3:].strip())
                if cand.is_dir() and (cand / "zsh").is_dir():
                    module_dir = cand
            elif line.startswith("LD:"):
                mod = line[3:].strip()
                if mod and mod not in loaded:
                    loaded.append(mod)
            elif line.startswith("DP:"):
                parts = line[3:].split()
                # Format: zmodload -d <mod> <dep1> [<dep2> ...]
                if len(parts) >= 4 and parts[0] == "zmodload" and parts[1] == "-d":
                    deps[parts[2]] = parts[3:]
    except (OSError, subprocess.TimeoutExpired):
        pass

    if not loaded:
        loaded = ["zsh/main"]

    dynamic: list[str] = []
    if module_dir is not None:
        zsh_mod_root = module_dir / "zsh"
        for so_file in sorted(zsh_mod_root.rglob("*.so")):
            rel = so_file.relative_to(module_dir)
            mod_name = rel.with_suffix("").as_posix()
            if mod_name not in dynamic:
                dynamic.append(mod_name)
    else:
        cand_str = " ".join(STANDARD_ZSH_MODULES)
        static_probe = (
            f"for __m in {cand_str}; do "
            '(zmodload "$__m" >/dev/null 2>&1) && print -r -- "ST:$__m"; '
            "done"
        )
        try:
            proc2 = subprocess.run(
                [str(resolved), "+Z", "-fc", static_probe],
                capture_output=True,
                text=True,
                timeout=5.0,
                check=False,
            )
            for line in proc2.stdout.splitlines():
                if line.startswith("ST:"):
                    mod = line[3:].strip()
                    if mod and mod not in loaded and mod not in dynamic:
                        dynamic.append(mod)
        except (OSError, subprocess.TimeoutExpired):
            pass

    available = set(loaded) | set(dynamic)
    merged_deps: dict[str, tuple[str, ...]] = {}
    for mod in available:
        raw_deps = deps.get(mod)
        if raw_deps is None:
            raw_deps = list(STANDARD_MODDEPS.get(mod, ()))
        filtered = tuple(d for d in raw_deps if d in available)
        if filtered:
            merged_deps[mod] = filtered

    return ShellProbe(
        shell_path=resolved,
        module_dir=module_dir,
        loaded_modules=tuple(sorted(loaded)),
        dynamic_modules=tuple(sorted(dynamic)),
        module_deps=merged_deps,
    )


def render_config_h() -> str:
    """Generates a host-truthful minimal config.h for upstream Test/*.ztst checks."""
    lines = ["/* Auto-generated host-truthful config.h for upstream ztst harness */"]
    if Path("/proc/self/fd").is_dir():
        lines.append('#define PATH_DEV_FD "/proc/self/fd"')
    elif Path("/dev/fd").is_dir():
        lines.append('#define PATH_DEV_FD "/dev/fd"')

    if hasattr(os, "mkfifo"):
        lines.append("#define HAVE_FIFOS 1")
    if hasattr(os, "link"):
        lines.append("#define HAVE_LINK 1")
    if hasattr(os, "lstat"):
        lines.append("#define HAVE_LSTAT 1")
    if hasattr(os, "symlink"):
        lines.append("#define HAVE_SYMLINK 1")
    if hasattr(os, "setresuid"):
        lines.append("#define HAVE_SETRESUID 1")
    if hasattr(os, "setreuid"):
        lines.append("#define HAVE_SETREUID 1")
    if hasattr(os, "initgroups"):
        lines.append("#define HAVE_INITGROUPS 1")

    return "\n".join(lines) + "\n"


def write_config_modules(root: Path, probe: ShellProbe) -> None:
    """Writes config.modules and matching synthetic .mdd files under `root`."""
    mdd_dir = root / "mdd"
    mdd_dir.mkdir(parents=True, exist_ok=True)
    lines = ["# Auto-generated config.modules for upstream ztst harness"]

    dynamic_set = set(probe.dynamic_modules)
    all_mods: list[tuple[str, str, bool]] = []
    for mod in probe.loaded_modules:
        if mod not in dynamic_set:
            all_mods.append((mod, "static", True))
    loadable_link = "dynamic" if probe.module_dir is not None else "static"
    for mod in probe.dynamic_modules:
        all_mods.append((mod, loadable_link, False))

    for mod, link, preload in all_mods:
        safe = mod.replace("/", "_")
        rel_mdd = f"mdd/{safe}.mdd"
        mdd_lines = [f"name={mod}"]
        deps = probe.module_deps.get(mod)
        if deps:
            mdd_lines.append(f'moddeps="{" ".join(deps)}"')
        (root / rel_mdd).write_text("\n".join(mdd_lines) + "\n", encoding="utf-8")
        auto = "yes" if preload else "no"
        load = "yes" if preload else "no"
        lines.append(
            f"name={mod} modfile={rel_mdd} link={link} auto={auto} load={load}"
        )

    lines.append("# end of config.modules")
    (root / "config.modules").write_text("\n".join(lines) + "\n", encoding="utf-8")


def prepare_isolated_root(root: Path, ztst_root: Path, probe: ShellProbe) -> Path:
    """Creates an isolated build-tree layout for running a single `.ztst` file."""
    src_dir = root / "Src"
    test_dir = root / "Test"
    tmp_dir = root / "tmp"
    src_dir.mkdir(parents=True, exist_ok=True)
    test_dir.mkdir(parents=True, exist_ok=True)
    tmp_dir.mkdir(parents=True, exist_ok=True)

    os.symlink(probe.shell_path, src_dir / "zsh")

    for sub in ("Functions", "Completion", "Misc"):
        target = ztst_root / sub
        if target.exists():
            os.symlink(target, root / sub)

    upstream_test = ztst_root / "Test"
    for entry in upstream_test.iterdir():
        os.symlink(entry, test_dir / entry.name)

    if probe.module_dir is not None and not (test_dir / "Modules").exists():
        os.symlink(probe.module_dir, test_dir / "Modules")

    (root / "config.h").write_text(render_config_h(), encoding="utf-8")
    write_config_modules(root, probe)
    return test_dir


def _make_writable_tree(path: Path) -> None:
    if path.is_symlink():
        return
    if path.is_dir():
        try:
            os.chmod(path, 0o700)
        except OSError:
            pass
        try:
            entries = list(path.iterdir())
        except OSError:
            return
        for entry in entries:
            _make_writable_tree(entry)
    else:
        try:
            os.chmod(path, 0o600)
        except OSError:
            pass


def safe_rmtree(root: Path) -> None:
    """Removes `root` even if tests created read-only files or chmod-000 dirs."""
    if not root.exists() and not root.is_symlink():
        return
    _make_writable_tree(root)
    shutil.rmtree(root, ignore_errors=False)


def parse_ztst_output(
    file_name: str,
    exit_code: int,
    stdout: str,
    stderr: str,
    duration_sec: float,
    *,
    timed_out: bool = False,
) -> FileResult:
    """Parses stdout/stderr and exit code from `Test/ztst.zsh` into a FileResult."""
    lines = stdout.splitlines()
    failures: list[FailureSnippet] = []
    skipped_cases = 0
    skip_reason = ""

    i = 0
    n = len(lines)
    while i < n:
        line = lines[i]
        m_case_skip = CASE_SKIPPED_RE.match(line)
        if m_case_skip:
            skipped_cases += 1
            i += 1
            continue

        m_file_skip = FILE_SKIPPED_RE.match(line)
        if m_file_skip:
            skip_reason = m_file_skip.group(1)
            i += 1
            continue

        if TEST_FAILED_RE.match(line) or TEST_XPASSED_RE.match(line):
            header = line
            was_testing = ""
            body_lines: list[str] = []
            i += 1
            while i < n:
                cur = lines[i]
                if TEST_FAILED_RE.match(cur) or TEST_XPASSED_RE.match(cur):
                    break
                m_was = WAS_TESTING_RE.match(cur)
                if m_was and not was_testing:
                    was_testing = m_was.group(1)
                if END_FAIL_RE.match(cur):
                    i += 1
                    break
                if len(body_lines) < 12:
                    body_lines.append(cur)
                i += 1
            failures.append(
                FailureSnippet(
                    header=header,
                    was_testing=was_testing,
                    excerpt="\n".join(body_lines).strip(),
                )
            )
            continue

        i += 1

    stderr_tail = "\n".join(stderr.splitlines()[-10:]).strip()
    real_failed_cases = len(failures)

    if timed_out:
        status: StatusKind = "timeout"
        return FileResult(
            file=file_name,
            status=status,
            exit_code=None,
            duration_sec=duration_sec,
            failed_cases=real_failed_cases,
            skipped_cases=skipped_cases,
            skip_reason=skip_reason,
            failures=failures,
            stderr_tail=stderr_tail,
        )

    if failures:
        status = "fail"
    elif exit_code == 2:
        status = "skip"
    elif exit_code == 0:
        status = "pass"
    else:
        status = "fail"
        if not failures:
            excerpt = stderr_tail or "\n".join(lines[-10:]).strip()
            failures.append(
                FailureSnippet(
                    header=f"ztst.zsh exited with status {exit_code} without a Test failure block",
                    excerpt=excerpt,
                )
            )

    failed_cases = len(failures) if status == "fail" else 0
    return FileResult(
        file=file_name,
        status=status,
        exit_code=exit_code,
        duration_sec=duration_sec,
        failed_cases=failed_cases,
        skipped_cases=skipped_cases,
        skip_reason=skip_reason,
        failures=failures,
        stderr_tail=stderr_tail if status != "pass" else "",
    )


def run_single_file(
    ztst_file: Path,
    ztst_root: Path,
    probe: ShellProbe,
    timeout: float,
    continue_on_fail: bool,
) -> FileResult:
    """Runs one `.ztst` file through `Test/ztst.zsh` in an isolated temp root."""
    temp_root = Path(tempfile.mkdtemp(prefix=f"upstream-ztst-{ztst_file.stem}."))
    start = time.monotonic()
    try:
        test_dir = prepare_isolated_root(temp_root, ztst_root, probe)
        shell_exe = temp_root / "Src" / "zsh"
        cmd = [
            str(shell_exe),
            "+Z",
            "-f",
            str(test_dir / "ztst.zsh"),
            str(test_dir / ztst_file.name),
        ]

        env = {
            k: v
            for k, v in os.environ.items()
            if not k.startswith("LC_")
            and k not in ("ZDOTDIR", "ZTST_verbose", "ZTST_continue", "ZTST_srcdir", "ZTST_exe")
        }
        env["ZTST_srcdir"] = str(test_dir)
        env["ZTST_exe"] = str(shell_exe)
        env["ZTST_continue"] = "1" if continue_on_fail else "0"
        env["ZTST_verbose"] = "0"
        env["TMPPREFIX"] = str(temp_root / "tmp" / "zsh")
        env.setdefault("TERM", "xterm-256color")

        proc = subprocess.Popen(
            cmd,
            cwd=str(test_dir),
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            start_new_session=True,
        )
        try:
            raw_out, raw_err = proc.communicate(timeout=timeout)
        except subprocess.TimeoutExpired:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            raw_out, raw_err = proc.communicate()
            duration = time.monotonic() - start
            stdout = raw_out.decode("utf-8", errors="replace")
            stderr = raw_err.decode("utf-8", errors="replace")
            parsed = parse_ztst_output(
                ztst_file.name, -9, stdout, stderr, duration, timed_out=True
            )
            parsed.failures.append(
                FailureSnippet(
                    header=f"Timed out after {timeout:.1f}s",
                    excerpt=(parsed.stderr_tail or "\n".join(stdout.splitlines()[-10:])).strip(),
                )
            )
            return parsed

        duration = time.monotonic() - start
        stdout = raw_out.decode("utf-8", errors="replace")
        stderr = raw_err.decode("utf-8", errors="replace")
        return parse_ztst_output(ztst_file.name, proc.returncode, stdout, stderr, duration)
    finally:
        safe_rmtree(temp_root)


def run_suite(
    shell_path: Path,
    ztst_root: Path,
    files: list[Path],
    timeout: float,
    continue_on_fail: bool,
    jobs: int,
) -> SuiteReport:
    """Runs all selected `.ztst` files against `shell_path`."""
    probe = probe_shell(shell_path)
    start = time.monotonic()
    results: list[FileResult] = []

    if jobs <= 1:
        for ztst_file in files:
            results.append(
                run_single_file(ztst_file, ztst_root, probe, timeout, continue_on_fail)
            )
    else:
        with concurrent.futures.ThreadPoolExecutor(max_workers=jobs) as pool:
            future_map = {
                pool.submit(
                    run_single_file, ztst_file, ztst_root, probe, timeout, continue_on_fail
                ): ztst_file.name
                for ztst_file in files
            }
            by_name: dict[str, FileResult] = {}
            for fut in concurrent.futures.as_completed(future_map):
                res = fut.result()
                by_name[res.file] = res
            results = [by_name[f.name] for f in files]

    duration = time.monotonic() - start
    passed = sum(1 for r in results if r.status == "pass")
    failed = sum(1 for r in results if r.status == "fail")
    skipped = sum(1 for r in results if r.status == "skip")
    timed_out = sum(1 for r in results if r.status == "timeout")
    total_failed_cases = sum(r.failed_cases for r in results)

    return SuiteReport(
        shell=str(probe.shell_path),
        ztst_root=str(ztst_root),
        glob="",
        continue_on_fail=continue_on_fail,
        total=len(results),
        passed=passed,
        failed=failed,
        skipped=skipped,
        timed_out=timed_out,
        total_failed_cases=total_failed_cases,
        duration_sec=round(duration, 2),
        results=results,
    )


def print_report(report: SuiteReport, label: str, show_failures: int) -> None:
    print(
        f"=== Upstream Test/ztst.zsh [{label}] ({report.shell}) ===\n"
        f"Files: {report.passed} pass, {report.failed} fail, "
        f"{report.skipped} skip, {report.timed_out} timeout / {report.total} total "
        f"(failed cases: {report.total_failed_cases}, wall: {report.duration_sec:.2f}s)"
    )

    for res in report.results:
        tag = res.status.upper()
        extra = ""
        if res.status == "skip" and res.skip_reason:
            extra = f" ({res.skip_reason})"
        elif res.status == "fail":
            extra = f" ({res.failed_cases} failed case{'s' if res.failed_cases != 1 else ''}, rc={res.exit_code})"
        elif res.status == "timeout":
            extra = f" (timeout, {res.failed_cases} failed cases before kill)"
        elif res.skipped_cases:
            extra = f" ({res.skipped_cases} case skip{'s' if res.skipped_cases != 1 else ''})"
        print(f"  [{tag:7s}] {res.file:24s} {res.duration_sec:5.2f}s{extra}")

        if res.status in ("fail", "timeout") and show_failures > 0:
            for snip in res.failures[:show_failures]:
                print(f"      - {snip.header}")
                if snip.was_testing:
                    print(f"        Was testing: {snip.was_testing}")
                if snip.excerpt:
                    for line in snip.excerpt.splitlines()[:6]:
                        print(f"        | {line}")
            if len(res.failures) > show_failures:
                print(f"      ... ({len(res.failures) - show_failures} more failure blocks)")


def print_comparison(osh_report: SuiteReport, zsh_report: SuiteReport) -> None:
    print("\n=== Comparison (osh vs control zsh) ===")
    zsh_by_file = {r.file: r for r in zsh_report.results}
    only_osh_fail = 0
    both_pass = 0
    for osh_r in osh_report.results:
        zsh_r = zsh_by_file[osh_r.file]
        if osh_r.status == "pass" and zsh_r.status == "pass":
            both_pass += 1
        elif zsh_r.status == "pass" and osh_r.status != "pass":
            only_osh_fail += 1
    print(
        f"  both pass: {both_pass}/{osh_report.total}, "
        f"control-zsh pass & osh non-pass: {only_osh_fail}, "
        f"control-zsh pass: {zsh_report.passed}/{zsh_report.total}, "
        f"osh pass: {osh_report.passed}/{osh_report.total}"
    )


def discover_ztst_files(ztst_root: Path, pattern: str) -> list[Path]:
    test_dir = ztst_root / "Test"
    if not test_dir.is_dir() or not (test_dir / "ztst.zsh").is_file():
        raise FileNotFoundError(
            f"upstream Test/ztst.zsh not found under {ztst_root}"
        )
    all_files = sorted(p for p in test_dir.iterdir() if p.name.endswith(".ztst"))
    return [p for p in all_files if fnmatch.fnmatch(p.name, pattern)]


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Run upstream Zsh Test/*.ztst files through Test/ztst.zsh."
    )
    parser.add_argument(
        "--ztst-root",
        type=Path,
        default=DEFAULT_ZTST_ROOT,
        help="Path to upstream Zsh checkout containing Test/, Functions/, Completion/.",
    )
    parser.add_argument(
        "--osh",
        type=Path,
        default=None,
        help="Path to shell binary under test (auto-detects osh if omitted).",
    )
    parser.add_argument(
        "--zsh",
        type=Path,
        default=DEFAULT_ZSH,
        help="Path to control /usr/bin/zsh binary (used with --compare-zsh).",
    )
    parser.add_argument(
        "--glob",
        default="*.ztst",
        help="Filename glob under Test/ (default: *.ztst, all 65 files).",
    )
    parser.add_argument(
        "--timeout",
        type=float,
        default=45.0,
        help="Per-file timeout in seconds (default: 45.0; W02jobs takes ~26s on zsh).",
    )
    parser.add_argument(
        "--continue",
        dest="continue_on_fail",
        action="store_true",
        help="Set ZTST_continue=1 so all test cases in a file run after failures.",
    )
    parser.add_argument(
        "--compare-zsh",
        action="store_true",
        help="Also run control --zsh and print side-by-side summary.",
    )
    parser.add_argument(
        "--show-failures",
        type=int,
        default=3,
        help="Max failure blocks to print per failing file (default: 3).",
    )
    parser.add_argument(
        "--jobs",
        type=int,
        default=min(8, os.cpu_count() or 4),
        help="Parallel worker threads across .ztst files (default: min(8, cpu_count)).",
    )
    parser.add_argument(
        "--json-out",
        type=Path,
        default=None,
        help="Optional path to write structured JSON report.",
    )
    parser.add_argument(
        "--baseline",
        type=Path,
        default=None,
        help="Optional pinned upstream baseline JSON enforcing required_pass / xpass_only / allowed_skip / known_gaps.",
    )
    return parser.parse_args(argv)


def evaluate_baseline(report: SuiteReport, baseline_path: Path) -> list[str]:
    """Validates `report` against a pinned upstream Test/ztst.zsh baseline."""
    data = json.loads(baseline_path.read_text(encoding="utf-8"))
    errors: list[str] = []

    min_total = int(data.get("min_total_files", 0))
    if report.total < min_total:
        errors.append(f"total files {report.total} < min_total_files {min_total}")

    by_file = {r.file: r for r in report.results}
    required_pass: list[str] = list(data.get("required_pass", []))
    xpass_only: dict[str, dict[str, object]] = dict(data.get("xpass_only", {}))
    allowed_skip: dict[str, str] = dict(data.get("allowed_skip", {}))
    known_gaps: dict[str, dict[str, object]] = dict(data.get("known_gaps", {}))

    for r in report.results:
        if r.status == "timeout":
            errors.append(f"{r.file}: timed out")

    for fname in required_pass:
        res = by_file.get(fname)
        if res is None:
            errors.append(f"required_pass {fname}: missing from run")
        elif res.status != "pass":
            errors.append(
                f"required_pass {fname}: expected pass, got {res.status} "
                f"(failed_cases={res.failed_cases}, rc={res.exit_code})"
            )

    for fname, spec in xpass_only.items():
        res = by_file.get(fname)
        if res is None:
            errors.append(f"xpass_only {fname}: missing from run")
            continue
        if res.status == "pass":
            continue
        if res.status != "fail":
            errors.append(f"xpass_only {fname}: unexpected status {res.status}")
            continue
        max_xpass = int(spec.get("max_xpass", 0))
        non_xpass = [f for f in res.failures if not TEST_XPASSED_RE.match(f.header)]
        if non_xpass:
            errors.append(
                f"xpass_only {fname}: {len(non_xpass)} real failure(s): "
                f"{non_xpass[0].was_testing or non_xpass[0].header}"
            )
        if res.failed_cases > max_xpass or len(res.failures) != res.failed_cases:
            errors.append(
                f"xpass_only {fname}: failed_cases={res.failed_cases} "
                f"(blocks={len(res.failures)}) exceeds max_xpass={max_xpass}"
            )

    for fname in allowed_skip:
        res = by_file.get(fname)
        if res is None:
            errors.append(f"allowed_skip {fname}: missing from run")
        elif res.status not in ("skip", "pass"):
            errors.append(
                f"allowed_skip {fname}: expected skip/pass, got {res.status} "
                f"(failed_cases={res.failed_cases})"
            )

    for fname, spec in known_gaps.items():
        res = by_file.get(fname)
        if res is None:
            errors.append(f"known_gaps {fname}: missing from run")
            continue
        if res.status == "pass":
            continue
        if res.status != "fail":
            errors.append(f"known_gaps {fname}: unexpected status {res.status}")
            continue
        max_fails = int(spec.get("max_failed_cases", 0))
        if res.failed_cases > max_fails:
            errors.append(
                f"known_gaps {fname}: regressed failed_cases={res.failed_cases} > max={max_fails}"
            )

    accounted = set(required_pass) | set(xpass_only) | set(allowed_skip) | set(known_gaps)
    for fname, res in sorted(by_file.items()):
        if fname not in accounted and res.status != "pass":
            errors.append(f"untracked {fname}: status={res.status} failed_cases={res.failed_cases}")

    return errors


def main(argv: list[str]) -> int:
    args = parse_args(argv)

    osh_path = args.osh if args.osh is not None else find_default_osh()
    if osh_path is None or not osh_path.is_file() or not os.access(osh_path, os.X_OK):
        print(
            f"error: shell under test not found or not executable: {osh_path}",
            file=sys.stderr,
        )
        return 2

    if args.compare_zsh and (
        not args.zsh.is_file() or not os.access(args.zsh, os.X_OK)
    ):
        print(
            f"error: control zsh not found or not executable: {args.zsh}",
            file=sys.stderr,
        )
        return 2

    if args.baseline is not None and not args.baseline.is_file():
        print(f"error: baseline file not found: {args.baseline}", file=sys.stderr)
        return 2

    try:
        files = discover_ztst_files(args.ztst_root, args.glob)
    except FileNotFoundError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2

    if not files:
        print(
            f"error: no .ztst files matched '{args.glob}' in {args.ztst_root / 'Test'}",
            file=sys.stderr,
        )
        return 2

    missing_dirs = [d for d in ("Functions", "Completion", "Misc") if not (args.ztst_root / d).is_dir()]
    if missing_dirs:
        print(
            f"warning: missing upstream directories under {args.ztst_root}: {', '.join(missing_dirs)} "
            f"(run `scripts/check-ztst.sh` or `git -C {args.ztst_root} sparse-checkout add {' '.join(missing_dirs)}`)",
            file=sys.stderr,
        )

    jobs = max(1, args.jobs)
    continue_flag = args.continue_on_fail or (args.baseline is not None)
    target_report = run_suite(
        shell_path=osh_path,
        ztst_root=args.ztst_root,
        files=files,
        timeout=args.timeout,
        continue_on_fail=continue_flag,
        jobs=jobs,
    )
    target_report.glob = args.glob
    print_report(target_report, "target", args.show_failures)

    control_report: SuiteReport | None = None
    if args.compare_zsh:
        control_report = run_suite(
            shell_path=args.zsh,
            ztst_root=args.ztst_root,
            files=files,
            timeout=args.timeout,
            continue_on_fail=continue_flag,
            jobs=jobs,
        )
        control_report.glob = args.glob
        print()
        print_report(control_report, "control-zsh", args.show_failures)
        print_comparison(target_report, control_report)

    if args.json_out is not None:
        payload: dict[str, object] = {"target": asdict(target_report)}
        if control_report is not None:
            payload["control_zsh"] = asdict(control_report)
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")

    if args.baseline is not None:
        violations = evaluate_baseline(target_report, args.baseline)
        if violations:
            print("UPSTREAM_BASELINE_FAIL:", file=sys.stderr)
            for v in violations:
                print(f"  - {v}", file=sys.stderr)
            return 1
        print(
            f"UPSTREAM_BASELINE_OK: {target_report.passed} pass, "
            f"{target_report.skipped} skip, {target_report.failed} tracked xpass/gap, "
            f"0 timeouts across {target_report.total} files"
        )
        return 0

    return 0 if (target_report.failed == 0 and target_report.timed_out == 0) else 1


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
