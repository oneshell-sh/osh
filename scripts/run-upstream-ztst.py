#!/usr/bin/env python3
"""Runner for upstream Zsh Test/*.ztst files via Zsh's official Test/ztst.zsh harness.

Creates an isolated temporary Zsh build-tree layout per `.ztst` file so all 65 upstream
tests (including `P*`, `W*`, `X*`, `Y*`, `Z*`, stdin `<`, stateful `%prep`/`%test`, and
`$ZTST_testdir/../Src/zsh`) execute faithfully against either `osh` or control `/usr/bin/zsh`.
"""

from __future__ import annotations

import argparse
from collections import Counter
import concurrent.futures
from dataclasses import asdict, dataclass, field
import errno
import fnmatch
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import time
from typing import Literal

DEFAULT_ZTST_ROOT = Path("/tmp/zsh-5.9.3-ztst")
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
TEST_FAILED_REASON_RE = re.compile(r"^Test .+ failed: (.+)$")
TEST_XPASSED_RE = re.compile(r"^Test .+ was expected to fail, but passed\.$")
WAS_TESTING_RE = re.compile(r"^Was testing: (.*)$")
CASE_SKIPPED_RE = re.compile(r"^Test case skipped: (.*)$")
TEMP_ROOT_RE = re.compile(r"(?:/[^\s:/'\"]+)+/upstream-ztst-[^\s:/'\"]+")
ZTST_TMP_PID_RE = re.compile(r"(/tmp/zsh\.ztst\.)\d+")

POST_KILL_DRAIN_TIMEOUT_SEC = 2.0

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
    full_code: str = ""
    diagnostic: str = ""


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
    completed: bool = False
    harness_error: str = ""


def _normalize_text(text: str) -> str:
    """Strips volatile per-run temp paths/PIDs and normalizes whitespace."""
    normalized = TEMP_ROOT_RE.sub("<TEMP_ROOT>", text)
    normalized = ZTST_TMP_PID_RE.sub(r"\1<PID>", normalized)
    return " ".join(normalized.strip().split())


def _normalize_failure_category(header: str) -> tuple[str, bool]:
    """Returns `(normalized_category, is_ztst_failure_block)` for a failure header."""
    if TEST_XPASSED_RE.match(header):
        return "xpassed", True
    m = TEST_FAILED_REASON_RE.match(header)
    if m:
        reason = m.group(1).strip()
        if reason == "output differs from expected as shown above for:":
            return "output differs", True
        if reason == "error output differs from expected as shown above for:":
            return "error output differs", True
        if reason.startswith("bad status ") and reason.endswith(" from:"):
            return _normalize_text(reason[: -len(" from:")]), True
        if reason == "non-zero status from preparation code:":
            return "%prep: non-zero status", True
        return _normalize_text(reason.rstrip(":")), True
    return _normalize_text(header), False


def _normalize_code_lines(code: str) -> list[str]:
    return [
        _normalize_text(line)
        for line in code.splitlines()
        if line.strip() and not WAS_TESTING_RE.match(line.strip())
    ]


def _fingerprint_code_block(code: str) -> tuple[str, str]:
    """Returns `(sha256_prefix16, first_normalized_line)` over ALL normalized lines of `code`."""
    norm_lines = _normalize_code_lines(code)
    if not norm_lines:
        return "", ""
    digest = hashlib.sha256("\n".join(norm_lines).encode("utf-8")).hexdigest()[:16]
    return digest, norm_lines[0]


def failure_identity(snip: FailureSnippet) -> str:
    """Returns a stable, path-independent category+cause identity string for a failure block."""
    category, is_ztst_block = _normalize_failure_category(snip.header)
    if snip.was_testing:
        return f"{category} | {_normalize_text(snip.was_testing)}"
    if is_ztst_block:
        parts = [category]
        digest, first_line = _fingerprint_code_block(snip.full_code or snip.excerpt)
        if digest:
            parts.append(f"sha256:{digest}")
            parts.append(first_line)
        if snip.diagnostic:
            parts.append(f"stderr: {_normalize_text(snip.diagnostic)}")
        return " | ".join(parts)
    return category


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

    base_cmd = [str(resolved), "zsh"] if resolved.name == "osh" else [str(resolved)]
    probe_cmd = (
        'for __d in $module_path; do print -r -- "MP:$__d"; done; '
        'for __m in $(zmodload 2>/dev/null); do print -r -- "LD:$__m"; done; '
        'zmodload -Ld 2>/dev/null | while IFS= read -r __line; do print -r -- "DP:$__line"; done'
    )
    try:
        proc = subprocess.run(
            [*base_cmd, "+Z", "-fc", probe_cmd],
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
                [*base_cmd, "+Z", "-fc", static_probe],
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
    escaped_name = re.escape(file_name)
    starting_re = re.compile(rf"^(?:.+/)?{escaped_name}: starting\.$")
    all_successful_re = re.compile(rf"^(?:.+/)?{escaped_name}: all tests successful\.$")
    file_skipped_re = re.compile(rf"^(?:.+/)?{escaped_name}: skipped \((.*)\)$")
    end_fail_re = re.compile(rf"^(?:.+/)?{escaped_name}: test (?:failed|XPassed)\.$")

    lines = stdout.splitlines()
    failures: list[FailureSnippet] = []
    skipped_cases = 0
    skip_reason = ""
    saw_starting = False
    saw_all_successful = False
    saw_file_skipped = False
    saw_empty_file_skip = False
    unclosed_failure_blocks = 0

    i = 0
    n = len(lines)
    while i < n:
        line = lines[i]
        if starting_re.match(line):
            saw_starting = True
            i += 1
            continue

        if all_successful_re.match(line):
            saw_all_successful = True
            i += 1
            continue

        m_case_skip = CASE_SKIPPED_RE.match(line)
        if m_case_skip:
            skipped_cases += 1
            i += 1
            continue

        m_file_skip = file_skipped_re.match(line)
        if m_file_skip:
            reason = m_file_skip.group(1).strip()
            if reason:
                saw_file_skipped = True
                skip_reason = reason
            else:
                saw_empty_file_skip = True
            i += 1
            continue

        if TEST_FAILED_RE.match(line) or TEST_XPASSED_RE.match(line):
            header = line
            was_testing = ""
            body_lines: list[str] = []
            full_body_lines: list[str] = []
            block_closed = False
            i += 1
            while i < n:
                cur = lines[i]
                if TEST_FAILED_RE.match(cur) or TEST_XPASSED_RE.match(cur):
                    break
                m_was = WAS_TESTING_RE.match(cur)
                if m_was and not was_testing:
                    was_testing = m_was.group(1)
                if end_fail_re.match(cur):
                    block_closed = True
                    i += 1
                    break
                full_body_lines.append(cur)
                if len(body_lines) < 12:
                    body_lines.append(cur)
                i += 1
            if not block_closed:
                unclosed_failure_blocks += 1
            failures.append(
                FailureSnippet(
                    header=header,
                    was_testing=was_testing,
                    excerpt="\n".join(body_lines).strip(),
                    full_code="\n".join(full_body_lines).strip(),
                )
            )
            continue

        i += 1

    stderr_tail = "\n".join(stderr.splitlines()[-10:]).strip()
    stderr_non_empty = [line.strip() for line in stderr.splitlines() if line.strip()]
    first_stderr_diag = _normalize_text(stderr_non_empty[0]) if stderr_non_empty else ""
    if first_stderr_diag:
        for snip in failures:
            category, _ = _normalize_failure_category(snip.header)
            if category == "%prep: non-zero status" and not snip.diagnostic:
                snip.diagnostic = first_stderr_diag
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
            completed=False,
            harness_error="timed out",
        )

    excerpt = stderr_tail or "\n".join(lines[-10:]).strip()
    completed = False
    harness_error = ""

    if exit_code < 0:
        status = "fail"
        harness_error = f"terminated by signal {-exit_code} (rc={exit_code})"
        if not failures:
            failures.append(
                FailureSnippet(
                    header=f"ztst.zsh {harness_error}",
                    excerpt=excerpt,
                )
            )
    elif unclosed_failure_blocks > 0:
        status = "fail"
        harness_error = (
            f"{unclosed_failure_blocks} incomplete failure block(s) "
            f"missing upstream completion marker (rc={exit_code})"
        )
    elif failures:
        status = "fail"
        if exit_code != 1:
            harness_error = (
                f"reported {len(failures)} failure(s) with unexpected exit code {exit_code}"
            )
        elif not saw_starting:
            harness_error = "failure reported without upstream starting marker"
        else:
            completed = True
    elif saw_file_skipped:
        if exit_code in (0, 2) and saw_starting:
            status = "skip"
            completed = True
        else:
            status = "fail"
            if not saw_starting:
                harness_error = "skipped marker emitted without upstream starting marker"
            else:
                harness_error = f"skipped marker emitted with unexpected exit code {exit_code}"
            failures.append(
                FailureSnippet(
                    header=f"ztst.zsh harness error: {harness_error}",
                    excerpt=excerpt,
                )
            )
    elif exit_code == 0:
        if saw_all_successful and saw_starting:
            status = "pass"
            completed = True
        else:
            status = "fail"
            if not saw_all_successful:
                harness_error = "exited 0 without upstream completion marker"
            else:
                harness_error = "exited 0 without upstream starting marker"
            failures.append(
                FailureSnippet(
                    header=f"ztst.zsh harness error: {harness_error}",
                    excerpt=excerpt,
                )
            )
    else:
        status = "fail"
        if saw_empty_file_skip:
            harness_error = f"exited {exit_code} with empty upstream skipped () reason"
        elif exit_code == 2:
            harness_error = "exited 2 without upstream skipped (...) marker"
        else:
            harness_error = f"exited {exit_code} without recognized upstream failure block"
        failures.append(
            FailureSnippet(
                header=f"ztst.zsh harness error: {harness_error}",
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
        completed=completed,
        harness_error=harness_error,
    )


ProcReadStatus = Literal["ok", "gone", "unknown"]
ProcState = Literal["alive", "exited", "unknown"]


def _read_proc_stat_checked(pid: int) -> tuple[ProcReadStatus, tuple[int, int, int] | None]:
    """Reads `(ppid, pgrp, starttime)` from Linux `/proc/<pid>/stat`, distinguishing
    confirmed disappearance (`ENOENT`/`ESRCH`) from indeterminate read errors (`EMFILE`, etc.).
    """
    try:
        stat_text = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8", errors="replace")
    except OSError as exc:
        if exc.errno in (errno.ENOENT, errno.ESRCH):
            return "gone", None
        return "unknown", None
    rparen = stat_text.rfind(")")
    if rparen == -1:
        return "unknown", None
    fields = stat_text[rparen + 2 :].split()
    if len(fields) < 20:
        return "unknown", None
    try:
        ppid = int(fields[1])
        pgrp = int(fields[2])
        starttime = int(fields[19])
    except ValueError:
        return "unknown", None
    return "ok", (ppid, pgrp, starttime)


def _read_proc_stat(pid: int) -> tuple[int, int, int] | None:
    """Reads `(ppid, pgrp, starttime)` from Linux `/proc/<pid>/stat`."""
    status, info = _read_proc_stat_checked(pid)
    return info if status == "ok" else None


def _protected_ancestor_pids(ppid_map: dict[int, int] | None = None) -> set[int]:
    """Returns PID 1, self PID, and every ancestor PID up to PID 1."""
    self_pid = os.getpid()
    protected: set[int] = {1, self_pid}
    if ppid_map is not None:
        cur: int | None = ppid_map.get(self_pid, os.getppid())
        while cur is not None and cur > 0 and cur not in protected:
            protected.add(cur)
            cur = ppid_map.get(cur)
        return protected
    cur_pid = os.getppid()
    while cur_pid > 0 and cur_pid not in protected:
        protected.add(cur_pid)
        stat_info = _read_proc_stat(cur_pid)
        if stat_info is None:
            break
        cur_pid = stat_info[0]
    return protected


def _read_pid_starttime_file(path: Path) -> tuple[int, int] | None:
    """Reads `<pid> <starttime>` written by a self-check helper process."""
    if not path.is_file():
        return None
    parts = path.read_text(encoding="utf-8").strip().split()
    if len(parts) != 2 or not (parts[0].isdigit() and parts[1].isdigit()):
        return None
    return int(parts[0]), int(parts[1])


def _inspect_process_state(pid: int, expected_starttime: int) -> ProcState:
    """Classifies `(pid, expected_starttime)` as confirmed `alive`, confirmed `exited`, or `unknown`."""
    status, info = _read_proc_stat_checked(pid)
    if status == "gone":
        return "exited"
    if status == "unknown" or info is None:
        return "unknown"
    return "alive" if info[2] == expected_starttime else "exited"


def _wait_and_cleanup_verified_helper(
    pid: int,
    expected_starttime: int,
    *,
    deadline_sec: float = 2.0,
    allow_kill: bool = True,
) -> bool:
    """Fails closed on indeterminate `/proc` reads; returns True ONLY when exit is confirmed."""
    deadline = time.monotonic() + deadline_sec
    killed = False
    while True:
        state = _inspect_process_state(pid, expected_starttime)
        if state == "exited":
            return True
        if state == "alive" and allow_kill and not killed:
            killed = _kill_verified_pid(pid, expected_starttime, _protected_ancestor_pids())
        if time.monotonic() >= deadline:
            return False
        time.sleep(0.02)


def _find_scoped_descendants(root_pid: int) -> tuple[dict[int, int], set[int]]:
    """Returns `(descendant_starttimes, protected_pids)` strictly by Linux `/proc` ancestry and pgrp.

    Never scans `cwd` or `environ` so unrelated processes inspecting the temp root are never targeted.
    """
    self_pid = os.getpid()
    proc_dir = Path("/proc")
    if not proc_dir.is_dir():
        return {}, {1, self_pid}

    ppid_map: dict[int, int] = {}
    pgrp_map: dict[int, int] = {}
    starttime_map: dict[int, int] = {}

    for entry in proc_dir.iterdir():
        if not entry.name.isdigit():
            continue
        pid = int(entry.name)
        parsed = _read_proc_stat(pid)
        if parsed is None:
            continue
        ppid, pgrp, starttime = parsed
        ppid_map[pid] = ppid
        pgrp_map[pid] = pgrp
        starttime_map[pid] = starttime

    protected = _protected_ancestor_pids(ppid_map)

    descendants: dict[int, int] = {}
    if root_pid <= 1 or root_pid in protected:
        return descendants, protected

    children: dict[int, list[int]] = {}
    for pid, ppid in ppid_map.items():
        if pid > 1:
            children.setdefault(ppid, []).append(pid)

    stack: list[int] = [root_pid]
    seen: set[int] = {root_pid}

    # Include non-protected members of root_pid's unique process group (start_new_session=True).
    for pid, pgrp in pgrp_map.items():
        if (
            pgrp == root_pid
            and pid > 1
            and pid != root_pid
            and pid not in protected
            and pid not in seen
        ):
            seen.add(pid)
            descendants[pid] = starttime_map[pid]
            stack.append(pid)

    while stack:
        node = stack.pop()
        node_start = starttime_map.get(node)
        for child in children.get(node, ()):
            if child <= 1 or child in seen or child in protected:
                continue
            child_start = starttime_map.get(child)
            if child_start is None:
                continue
            if node_start is not None and child_start < node_start:
                continue
            seen.add(child)
            descendants[child] = child_start
            stack.append(child)

    descendants.pop(root_pid, None)
    for pid in protected:
        descendants.pop(pid, None)
    return descendants, protected


def _kill_verified_pid(pid: int, expected_starttime: int, protected: set[int]) -> bool:
    """Revalidates `/proc/<pid>/stat` starttime and ancestor protection before sending SIGKILL."""
    if pid <= 1 or pid in protected:
        return False
    current = _read_proc_stat(pid)
    if current is None:
        return False
    _, _, current_starttime = current
    if current_starttime != expected_starttime:
        return False
    try:
        os.kill(pid, signal.SIGKILL)
        return True
    except (ProcessLookupError, PermissionError, OSError):
        return False


def _coerce_bytes(chunk: bytes | str | None) -> bytes:
    if chunk is None:
        return b""
    if isinstance(chunk, bytes):
        return chunk
    return chunk.encode("utf-8", errors="replace")


def _terminate_and_drain_timed_out_proc(
    proc: subprocess.Popen[bytes],
    first_exc: subprocess.TimeoutExpired,
    drain_timeout: float = POST_KILL_DRAIN_TIMEOUT_SEC,
) -> tuple[bytes, bytes]:
    """Kills a timed-out test process group + verified ancestry descendants and drains output."""
    descendants, protected = _find_scoped_descendants(proc.pid)

    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except (ProcessLookupError, PermissionError, OSError):
        pass
    try:
        proc.kill()
    except (ProcessLookupError, PermissionError, OSError):
        pass
    for pid, expected_starttime in descendants.items():
        _kill_verified_pid(pid, expected_starttime, protected)

    try:
        return proc.communicate(timeout=drain_timeout)
    except subprocess.TimeoutExpired as drain_exc:
        raw_out = _coerce_bytes(drain_exc.output) or _coerce_bytes(first_exc.output)
        raw_err = _coerce_bytes(drain_exc.stderr) or _coerce_bytes(first_exc.stderr)
        for stream in (proc.stdout, proc.stderr):
            if stream is not None:
                try:
                    stream.close()
                except OSError:
                    pass
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except (ProcessLookupError, PermissionError, OSError):
            pass
        try:
            proc.kill()
        except (ProcessLookupError, PermissionError, OSError):
            pass
        remaining, remaining_protected = _find_scoped_descendants(proc.pid)
        for pid, expected_starttime in remaining.items():
            _kill_verified_pid(pid, expected_starttime, remaining_protected)
        try:
            proc.wait(timeout=drain_timeout)
        except subprocess.TimeoutExpired:
            pass
        return raw_out, raw_err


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
        except subprocess.TimeoutExpired as exc:
            raw_out, raw_err = _terminate_and_drain_timed_out_proc(
                proc, exc, drain_timeout=POST_KILL_DRAIN_TIMEOUT_SEC
            )
            duration = time.monotonic() - start
            stdout = raw_out.decode("utf-8", errors="replace")
            stderr = raw_err.decode("utf-8", errors="replace")
            parsed = parse_ztst_output(
                ztst_file.name, -9, stdout, stderr, duration, timed_out=True
            )
            parsed.harness_error = f"timed out after {timeout:.1f}s"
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
            err_suffix = f", harness_error={res.harness_error}" if res.harness_error else ""
            extra = (
                f" ({res.failed_cases} failed case{'s' if res.failed_cases != 1 else ''}, "
                f"rc={res.exit_code}{err_suffix})"
            )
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
    parser.add_argument(
        "--self-check",
        action="store_true",
        help="Run negative-control self-checks verifying harness error, gap identity, skip ceiling, and bounded timeout handling.",
    )
    return parser.parse_args(argv)


def _check_expected_failures(
    section: str,
    fname: str,
    res: FileResult,
    expected_raw: object,
    *,
    require_non_empty: bool,
) -> list[str]:
    errs: list[str] = []
    if require_non_empty and (not isinstance(expected_raw, list) or not expected_raw):
        errs.append(f"{section} {fname}: baseline missing non-empty expected_failures list")
        return errs
    if not isinstance(expected_raw, list):
        return errs

    expected_counts = Counter(str(item) for item in expected_raw)
    actual_counts = Counter(failure_identity(snip) for snip in res.failures)
    for ident, count in sorted(actual_counts.items()):
        if ident not in expected_counts:
            errs.append(
                f"{section} {fname}: unexpected failure identity {ident!r} "
                f"(not in pinned expected_failures)"
            )
        elif count > expected_counts[ident]:
            errs.append(
                f"{section} {fname}: failure identity {ident!r} occurred {count} times "
                f"(expected at most {expected_counts[ident]})"
            )
    return errs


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
    max_skipped_cases_map: dict[str, int] = {
        str(k): int(v) for k, v in dict(data.get("max_skipped_cases", {})).items()
    }

    # Global fail-closed invariants: timeouts, signal exits, and harness errors
    # ALWAYS fail evaluation regardless of known_gaps / xpass_only / allowed_skip.
    for r in report.results:
        if r.status == "timeout":
            errors.append(f"{r.file}: timed out")
        if r.exit_code is not None and r.exit_code < 0:
            errors.append(f"{r.file}: abnormal signal exit rc={r.exit_code}")
        if r.harness_error and r.status != "timeout":
            errors.append(f"{r.file}: harness error: {r.harness_error}")

    for fname in required_pass:
        res = by_file.get(fname)
        if res is None:
            errors.append(f"required_pass {fname}: missing from run")
            continue
        if res.status != "pass":
            errors.append(
                f"required_pass {fname}: expected pass, got {res.status} "
                f"(failed_cases={res.failed_cases}, rc={res.exit_code})"
            )
            continue
        if not res.completed:
            errors.append(f"required_pass {fname}: missing upstream completion marker")
        max_skip = max_skipped_cases_map.get(fname, 0)
        if res.skipped_cases > max_skip:
            errors.append(
                f"required_pass {fname}: skipped_cases={res.skipped_cases} "
                f"exceeds max_skipped_cases={max_skip}"
            )

    for fname, spec in xpass_only.items():
        res = by_file.get(fname)
        if res is None:
            errors.append(f"xpass_only {fname}: missing from run")
            continue
        max_skip = int(spec.get("max_skipped_cases", max_skipped_cases_map.get(fname, 0)))
        if res.skipped_cases > max_skip:
            errors.append(
                f"xpass_only {fname}: skipped_cases={res.skipped_cases} "
                f"exceeds max_skipped_cases={max_skip}"
            )
        if res.status == "pass":
            if not res.completed:
                errors.append(f"xpass_only {fname}: missing upstream completion marker")
            continue
        if res.status != "fail":
            errors.append(f"xpass_only {fname}: unexpected status {res.status}")
            continue
        if not res.completed:
            errors.append(
                f"xpass_only {fname}: did not complete cleanly (completed=False, rc={res.exit_code})"
            )
            continue
        if res.harness_error or (res.exit_code is not None and res.exit_code < 0):
            continue
        max_xpass = int(spec.get("max_xpass", 0))
        non_xpass = [f for f in res.failures if not TEST_XPASSED_RE.match(f.header)]
        if non_xpass:
            errors.append(
                f"xpass_only {fname}: {len(non_xpass)} real failure(s): "
                f"{failure_identity(non_xpass[0])}"
            )
        if res.failed_cases > max_xpass or len(res.failures) != res.failed_cases:
            errors.append(
                f"xpass_only {fname}: failed_cases={res.failed_cases} "
                f"(blocks={len(res.failures)}) exceeds max_xpass={max_xpass}"
            )
        if "expected_failures" in spec:
            errors.extend(
                _check_expected_failures(
                    "xpass_only",
                    fname,
                    res,
                    spec.get("expected_failures"),
                    require_non_empty=max_xpass > 0,
                )
            )

    for fname in allowed_skip:
        res = by_file.get(fname)
        if res is None:
            errors.append(f"allowed_skip {fname}: missing from run")
            continue
        if res.status not in ("skip", "pass"):
            errors.append(
                f"allowed_skip {fname}: expected skip/pass, got {res.status} "
                f"(failed_cases={res.failed_cases}, rc={res.exit_code})"
            )
            continue
        if not res.completed:
            errors.append(f"allowed_skip {fname}: missing upstream completion marker")
        if res.status == "skip" and not res.skip_reason.strip():
            errors.append(f"allowed_skip {fname}: empty skip reason")
        max_skip = max_skipped_cases_map.get(fname, 0)
        if res.skipped_cases > max_skip:
            errors.append(
                f"allowed_skip {fname}: skipped_cases={res.skipped_cases} "
                f"exceeds max_skipped_cases={max_skip}"
            )

    for fname, spec in known_gaps.items():
        res = by_file.get(fname)
        if res is None:
            errors.append(f"known_gaps {fname}: missing from run")
            continue
        max_skip = int(spec.get("max_skipped_cases", max_skipped_cases_map.get(fname, 0)))
        if res.skipped_cases > max_skip:
            errors.append(
                f"known_gaps {fname}: skipped_cases={res.skipped_cases} "
                f"exceeds max_skipped_cases={max_skip}"
            )
        if res.status == "pass":
            if not res.completed:
                errors.append(f"known_gaps {fname}: missing upstream completion marker")
            continue
        if res.status != "fail":
            errors.append(f"known_gaps {fname}: unexpected status {res.status}")
            continue
        if not res.completed:
            errors.append(
                f"known_gaps {fname}: did not complete cleanly (completed=False, rc={res.exit_code})"
            )
            continue
        if res.harness_error or (res.exit_code is not None and res.exit_code < 0):
            continue
        max_fails = int(spec.get("max_failed_cases", 0))
        if res.failed_cases > max_fails or len(res.failures) != res.failed_cases:
            errors.append(
                f"known_gaps {fname}: regressed failed_cases={res.failed_cases} "
                f"(blocks={len(res.failures)}) > max={max_fails}"
            )
        errors.extend(
            _check_expected_failures(
                "known_gaps",
                fname,
                res,
                spec.get("expected_failures"),
                require_non_empty=max_fails > 0,
            )
        )

    accounted = set(required_pass) | set(xpass_only) | set(allowed_skip) | set(known_gaps)
    for fname, res in sorted(by_file.items()):
        if fname not in accounted:
            if res.status != "pass":
                errors.append(
                    f"untracked {fname}: status={res.status} failed_cases={res.failed_cases}"
                )
            elif not res.completed:
                errors.append(f"untracked {fname}: missing upstream completion marker")
            else:
                max_skip = max_skipped_cases_map.get(fname, 0)
                if res.skipped_cases > max_skip:
                    errors.append(
                        f"untracked {fname}: skipped_cases={res.skipped_cases} "
                        f"exceeds max_skipped_cases={max_skip}"
                    )

    return errors


def _write_executable(path: Path, content: str) -> Path:
    path.write_text(content, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return path


def _make_stub_probe(script_path: Path) -> ShellProbe:
    return ShellProbe(
        shell_path=script_path.resolve(),
        module_dir=None,
        loaded_modules=("zsh/main",),
        dynamic_modules=(),
        module_deps={},
    )


def _make_single_report(res: FileResult, shell_name: str, ztst_root: Path) -> SuiteReport:
    return SuiteReport(
        shell=shell_name,
        ztst_root=str(ztst_root),
        glob=res.file,
        continue_on_fail=True,
        total=1,
        passed=1 if res.status == "pass" else 0,
        failed=1 if res.status == "fail" else 0,
        skipped=1 if res.status == "skip" else 0,
        timed_out=1 if res.status == "timeout" else 0,
        total_failed_cases=res.failed_cases,
        duration_sec=res.duration_sec,
        results=[res],
    )


def run_self_check() -> int:
    """Runs 9 negative/observer-control checks (plus positive controls) proving harness & baseline integrity."""
    with tempfile.TemporaryDirectory(prefix="upstream-ztst-selfcheck-") as tmpdir:
        tmp = Path(tmpdir)
        fake_root = tmp / "fake_ztst"
        fake_test = fake_root / "Test"
        fake_test.mkdir(parents=True, exist_ok=True)
        (fake_test / "ztst.zsh").write_text("# stub ztst.zsh\n", encoding="utf-8")
        for name in (
            "S01empty.ztst",
            "S02skip.ztst",
            "S03crash.ztst",
            "S04gap.ztst",
            "S05pass.ztst",
            "S06timeout.ztst",
            "A05execution.ztst",
            "Y01completion.ztst",
        ):
            (fake_test / name).write_text("%test\n  true\n0:stub\n", encoding="utf-8")

        def eval_with(res: FileResult, baseline_obj: dict[str, object]) -> list[str]:
            bpath = tmp / f"baseline-{res.file}.json"
            bpath.write_text(json.dumps(baseline_obj), encoding="utf-8")
            return evaluate_baseline(_make_single_report(res, "stub", fake_root), bpath)

        # (1) Empty stdout with rc=0 must NOT be classified as pass.
        stub_empty = _write_executable(tmp / "stub_empty_rc0.sh", "#!/bin/sh\nexit 0\n")
        res_empty = run_single_file(
            fake_test / "S01empty.ztst", fake_root, _make_stub_probe(stub_empty), 5.0, True
        )
        if res_empty.status == "pass" or res_empty.completed or not res_empty.harness_error:
            print(
                f"UPSTREAM_SELF_CHECK_FAIL(1a): empty rc=0 was not rejected as harness_error: {res_empty}",
                file=sys.stderr,
            )
            return 2
        viol_empty = eval_with(res_empty, {"min_total_files": 1, "required_pass": ["S01empty.ztst"]})
        if not viol_empty:
            print("UPSTREAM_SELF_CHECK_FAIL(1b): evaluate_baseline accepted empty rc=0", file=sys.stderr)
            return 2

        # Also reject rc=0 with completion marker but missing starting marker.
        stub_no_start = _write_executable(
            tmp / "stub_no_start.sh",
            "#!/bin/sh\nprintf 'S01empty.ztst: all tests successful.\\n'\nexit 0\n",
        )
        res_no_start = run_single_file(
            fake_test / "S01empty.ztst", fake_root, _make_stub_probe(stub_no_start), 5.0, True
        )
        if res_no_start.status == "pass" or res_no_start.completed or not res_no_start.harness_error:
            print(
                f"UPSTREAM_SELF_CHECK_FAIL(1c): rc=0 without starting marker was not rejected: {res_no_start}",
                file=sys.stderr,
            )
            return 2

        # (2) Bare rc=2 without `: skipped (...)` marker must NOT be classified as skip.
        stub_bare_rc2 = _write_executable(tmp / "stub_bare_rc2.sh", "#!/bin/sh\nexit 2\n")
        res_bare_rc2 = run_single_file(
            fake_test / "S02skip.ztst", fake_root, _make_stub_probe(stub_bare_rc2), 5.0, True
        )
        if res_bare_rc2.status == "skip" or res_bare_rc2.completed or not res_bare_rc2.harness_error:
            print(
                f"UPSTREAM_SELF_CHECK_FAIL(2a): bare rc=2 was not rejected as harness_error: {res_bare_rc2}",
                file=sys.stderr,
            )
            return 2
        viol_bare_rc2 = eval_with(
            res_bare_rc2, {"min_total_files": 1, "allowed_skip": {"S02skip.ztst": "stub"}}
        )
        if not viol_bare_rc2:
            print("UPSTREAM_SELF_CHECK_FAIL(2b): evaluate_baseline accepted bare rc=2", file=sys.stderr)
            return 2

        # Also reject rc=2 with empty `: skipped (   )` reason, and accept valid skip with reason.
        stub_empty_reason = _write_executable(
            tmp / "stub_empty_skip_reason.sh",
            "#!/bin/sh\nprintf 'S02skip.ztst: starting.\\nS02skip.ztst: skipped (   )\\n'\nexit 2\n",
        )
        res_empty_reason = run_single_file(
            fake_test / "S02skip.ztst", fake_root, _make_stub_probe(stub_empty_reason), 5.0, True
        )
        if res_empty_reason.status == "skip" or not res_empty_reason.harness_error:
            print(
                f"UPSTREAM_SELF_CHECK_FAIL(2c): empty skip reason was not rejected: {res_empty_reason}",
                file=sys.stderr,
            )
            return 2

        stub_good_skip = _write_executable(
            tmp / "stub_good_skip.sh",
            "#!/bin/sh\nprintf 'S02skip.ztst: starting.\\nS02skip.ztst: skipped (requires root)\\n'\nexit 2\n",
        )
        res_good_skip = run_single_file(
            fake_test / "S02skip.ztst", fake_root, _make_stub_probe(stub_good_skip), 5.0, True
        )
        viol_good_skip = eval_with(
            res_good_skip, {"min_total_files": 1, "allowed_skip": {"S02skip.ztst": "requires root"}}
        )
        if res_good_skip.status != "skip" or not res_good_skip.completed or viol_good_skip:
            print(
                f"UPSTREAM_SELF_CHECK_FAIL(2d): valid skip rejected: res={res_good_skip} viol={viol_good_skip}",
                file=sys.stderr,
            )
            return 2

        # (3) Signal crash (rc=-11 / SIGSEGV) on a known_gaps file must be rejected by evaluate_baseline.
        stub_segv = _write_executable(
            tmp / "stub_sigsegv.py",
            f"#!{sys.executable}\n"
            "import os, signal, sys\n"
            "sys.stdout.write('S03crash.ztst: starting.\\n')\n"
            "sys.stdout.write('Test S03crash.ztst failed: output differs from expected as shown above for:\\n')\n"
            "sys.stdout.write('  echo fail\\n')\n"
            "sys.stdout.write('Was testing: Known gap A\\n')\n"
            "sys.stdout.write('S03crash.ztst: test failed.\\n')\n"
            "sys.stdout.flush()\n"
            "os.kill(os.getpid(), signal.SIGSEGV)\n",
        )
        res_segv = run_single_file(
            fake_test / "S03crash.ztst", fake_root, _make_stub_probe(stub_segv), 5.0, True
        )
        if res_segv.exit_code != -signal.SIGSEGV or res_segv.completed or not res_segv.harness_error:
            print(
                f"UPSTREAM_SELF_CHECK_FAIL(3a): SIGSEGV not flagged as signal harness_error: {res_segv}",
                file=sys.stderr,
            )
            return 2
        viol_segv = eval_with(
            res_segv,
            {
                "min_total_files": 1,
                "known_gaps": {
                    "S03crash.ztst": {
                        "max_failed_cases": 1,
                        "expected_failures": ["output differs | Known gap A"],
                        "reason": "stub",
                    }
                },
            },
        )
        if not viol_segv or not any("signal" in v for v in viol_segv):
            print(
                f"UPSTREAM_SELF_CHECK_FAIL(3b): evaluate_baseline failed to reject SIGSEGV on known_gap: {viol_segv}",
                file=sys.stderr,
            )
            return 2

        # (4) Swapped failure identity on a known_gaps file (same count 1 <= max_failed_cases,
        # different Was testing) must be rejected; exact pinned identity must pass.
        stub_swapped = _write_executable(
            tmp / "stub_swapped_gap.sh",
            "#!/bin/sh\n"
            "cat <<'EOF'\n"
            "S04gap.ztst: starting.\n"
            "Test S04gap.ztst failed: output differs from expected as shown above for:\n"
            "  echo regression\n"
            "Was testing: Unexpected new regression B\n"
            "S04gap.ztst: test failed.\n"
            "EOF\n"
            "exit 1\n",
        )
        res_swapped = run_single_file(
            fake_test / "S04gap.ztst", fake_root, _make_stub_probe(stub_swapped), 5.0, True
        )
        gap_baseline = {
            "min_total_files": 1,
            "known_gaps": {
                "S04gap.ztst": {
                    "max_failed_cases": 1,
                    "expected_failures": ["output differs | Known gap A"],
                    "reason": "stub",
                }
            },
        }
        viol_swapped = eval_with(res_swapped, gap_baseline)
        if (
            res_swapped.failed_cases != 1
            or not res_swapped.completed
            or not viol_swapped
            or not any("unexpected failure identity" in v for v in viol_swapped)
        ):
            print(
                f"UPSTREAM_SELF_CHECK_FAIL(4a): swapped gap identity not rejected: res={res_swapped} viol={viol_swapped}",
                file=sys.stderr,
            )
            return 2

        stub_pinned = _write_executable(
            tmp / "stub_pinned_gap.sh",
            "#!/bin/sh\n"
            "cat <<'EOF'\n"
            "S04gap.ztst: starting.\n"
            "Test S04gap.ztst failed: output differs from expected as shown above for:\n"
            "  echo known\n"
            "Was testing: Known gap A\n"
            "S04gap.ztst: test failed.\n"
            "EOF\n"
            "exit 1\n",
        )
        res_pinned = run_single_file(
            fake_test / "S04gap.ztst", fake_root, _make_stub_probe(stub_pinned), 5.0, True
        )
        viol_pinned = eval_with(res_pinned, gap_baseline)
        if not res_pinned.completed or viol_pinned:
            print(
                f"UPSTREAM_SELF_CHECK_FAIL(4b): pinned known_gap rejected: res={res_pinned} viol={viol_pinned}",
                file=sys.stderr,
            )
            return 2

        # (5) Unexpected case-skip spike (`Test case skipped: ...`) on a required_pass file
        # must be rejected; explicitly budgeted skip count must pass.
        stub_skip_spike = _write_executable(
            tmp / "stub_skip_spike.sh",
            "#!/bin/sh\n"
            "cat <<'EOF'\n"
            "S05pass.ztst: starting.\n"
            "Test case skipped: unexpected skip spike\n"
            "S05pass.ztst: all tests successful.\n"
            "EOF\n"
            "exit 0\n",
        )
        res_skip_spike = run_single_file(
            fake_test / "S05pass.ztst", fake_root, _make_stub_probe(stub_skip_spike), 5.0, True
        )
        viol_spike = eval_with(
            res_skip_spike, {"min_total_files": 1, "required_pass": ["S05pass.ztst"]}
        )
        if (
            res_skip_spike.status != "pass"
            or res_skip_spike.skipped_cases != 1
            or not viol_spike
            or not any("max_skipped_cases=0" in v for v in viol_spike)
        ):
            print(
                f"UPSTREAM_SELF_CHECK_FAIL(5a): skip spike not rejected: res={res_skip_spike} viol={viol_spike}",
                file=sys.stderr,
            )
            return 2

        viol_budgeted = eval_with(
            res_skip_spike,
            {
                "min_total_files": 1,
                "required_pass": ["S05pass.ztst"],
                "max_skipped_cases": {"S05pass.ztst": 1},
            },
        )
        if viol_budgeted:
            print(
                f"UPSTREAM_SELF_CHECK_FAIL(5b): budgeted skip rejected: viol={viol_budgeted}",
                file=sys.stderr,
            )
            return 2

        # (6) Timeout with a surviving detached descendant in a NEW process group (os.setsid)
        # holding stdout/stderr open for 30s must return status=="timeout" within <4s.
        pidfile = tmp / "detached_sleeper.pid"
        sleeper_code = (
            "import os, time\n"
            "stat_txt = open('/proc/self/stat', encoding='utf-8').read()\n"
            "start = int(stat_txt[stat_txt.rfind(')') + 2:].split()[19])\n"
            f"tmp_pidfile = {str(pidfile) + '.tmp'!r}\n"
            "with open(tmp_pidfile, 'w', encoding='utf-8') as f:\n"
            "    f.write(f'{os.getpid()} {start}\\n')\n"
            "    f.flush()\n"
            f"os.replace(tmp_pidfile, {str(pidfile)!r})\n"
            "time.sleep(30)\n"
        )
        stub_timeout = _write_executable(
            tmp / "stub_detached_timeout.py",
            f"#!{sys.executable}\n"
            "import os, subprocess, sys, time\n"
            "sys.stdout.write('S06timeout.ztst: starting.\\n')\n"
            "sys.stdout.flush()\n"
            "if os.fork() == 0:\n"
            "    os.setsid()\n"
            "    subprocess.Popen(\n"
            f"        [{sys.executable!r}, '-c', {sleeper_code!r}],\n"
            "        cwd='/',\n"
            "        env={},\n"
            "        stdin=subprocess.DEVNULL,\n"
            "        start_new_session=True,\n"
            "        close_fds=False,\n"
            "    )\n"
            "    os._exit(0)\n"
            "time.sleep(30)\n",
        )
        sleeper_pid: int | None = None
        sleeper_starttime: int | None = None
        sleeper_confirmed_exited = False
        try:
            t0 = time.monotonic()
            res_timeout = run_single_file(
                fake_test / "S06timeout.ztst",
                fake_root,
                _make_stub_probe(stub_timeout),
                0.4,
                True,
            )
            elapsed = time.monotonic() - t0
            sleeper_info = _read_pid_starttime_file(pidfile)
            if sleeper_info is not None:
                sleeper_pid, sleeper_starttime = sleeper_info
                if _inspect_process_state(sleeper_pid, sleeper_starttime) == "exited":
                    sleeper_confirmed_exited = True
        finally:
            if sleeper_pid is None or sleeper_starttime is None:
                sleeper_info = _read_pid_starttime_file(pidfile)
                if sleeper_info is not None:
                    sleeper_pid, sleeper_starttime = sleeper_info
            if (
                sleeper_pid is not None
                and sleeper_starttime is not None
                and not sleeper_confirmed_exited
            ):
                sleeper_confirmed_exited = _wait_and_cleanup_verified_helper(
                    sleeper_pid, sleeper_starttime, deadline_sec=2.0, allow_kill=True
                )

        if sleeper_pid is None or sleeper_starttime is None:
            print(
                "UPSTREAM_SELF_CHECK_FAIL(6a): detached sleeper did not record its PID and starttime",
                file=sys.stderr,
            )
            return 2
        if not sleeper_confirmed_exited:
            print(
                f"UPSTREAM_SELF_CHECK_FAIL(6e): detached sleeper pid={sleeper_pid} survived verified cleanup",
                file=sys.stderr,
            )
            return 2
        if res_timeout.status != "timeout" or res_timeout.completed or not res_timeout.harness_error:
            print(
                f"UPSTREAM_SELF_CHECK_FAIL(6b): detached timeout misclassified: {res_timeout}",
                file=sys.stderr,
            )
            return 2
        if elapsed >= 4.0:
            print(
                f"UPSTREAM_SELF_CHECK_FAIL(6c): detached timeout hung for {elapsed:.2f}s (>= 4.0s)",
                file=sys.stderr,
            )
            return 2
        viol_timeout = eval_with(
            res_timeout,
            {
                "min_total_files": 1,
                "known_gaps": {
                    "S06timeout.ztst": {
                        "max_failed_cases": 5,
                        "expected_failures": ["Timed out after 0.4s"],
                        "reason": "stub",
                    }
                },
            },
        )
        if not viol_timeout or not any("timed out" in v for v in viol_timeout):
            print(
                f"UPSTREAM_SELF_CHECK_FAIL(6d): evaluate_baseline failed to reject timeout on known_gap: {viol_timeout}",
                file=sys.stderr,
            )
            return 2

        # (7) Counterexample A: A05execution.ztst reporting `bad status 139, expected 0`
        # (child SIGSEGV crash) under a pinned `Was testing:` description must be rejected,
        # while the pinned `output differs` failure category passes.
        a05_was_testing = "'wait' exit status for unknown ID (POSIX mode)"
        a05_baseline = {
            "min_total_files": 1,
            "known_gaps": {
                "A05execution.ztst": {
                    "max_failed_cases": 2,
                    "expected_failures": [
                        f"output differs | {a05_was_testing}",
                    ],
                    "reason": "stub",
                }
            },
        }
        stub_a05_bad_status = _write_executable(
            tmp / "stub_a05_bad_status.sh",
            "#!/bin/sh\n"
            "cat <<'EOF'\n"
            "A05execution.ztst: starting.\n"
            "Test /tmp/upstream-ztst-A05execution.fake1234/Test/A05execution.ztst failed: bad status 139, expected 0 from:\n"
            "  (setopt POSIX_BUILTINS; wait 1)\n"
            "Was testing: 'wait' exit status for unknown ID (POSIX mode)\n"
            "A05execution.ztst: test failed.\n"
            "EOF\n"
            "exit 1\n",
        )
        res_a05_bad = run_single_file(
            fake_test / "A05execution.ztst",
            fake_root,
            _make_stub_probe(stub_a05_bad_status),
            5.0,
            True,
        )
        viol_a05_bad = eval_with(res_a05_bad, a05_baseline)
        if (
            not res_a05_bad.completed
            or not viol_a05_bad
            or not any("bad status 139, expected 0" in v for v in viol_a05_bad)
        ):
            print(
                f"UPSTREAM_SELF_CHECK_FAIL(7a): bad status 139 under pinned Was testing was not rejected: res={res_a05_bad} viol={viol_a05_bad}",
                file=sys.stderr,
            )
            return 2

        stub_a05_expected = _write_executable(
            tmp / "stub_a05_expected.sh",
            "#!/bin/sh\n"
            "cat <<'EOF'\n"
            "A05execution.ztst: starting.\n"
            "Test /tmp/upstream-ztst-A05execution.fake5678/Test/A05execution.ztst failed: output differs from expected as shown above for:\n"
            "  (setopt POSIX_BUILTINS; wait 1)\n"
            "Was testing: 'wait' exit status for unknown ID (POSIX mode)\n"
            "A05execution.ztst: test failed.\n"
            "EOF\n"
            "exit 1\n",
        )
        res_a05_ok = run_single_file(
            fake_test / "A05execution.ztst",
            fake_root,
            _make_stub_probe(stub_a05_expected),
            5.0,
            True,
        )
        viol_a05_ok = eval_with(res_a05_ok, a05_baseline)
        if not res_a05_ok.completed or viol_a05_ok:
            print(
                f"UPSTREAM_SELF_CHECK_FAIL(7b): pinned output differs A05 case rejected: res={res_a05_ok} viol={viol_a05_ok}",
                file=sys.stderr,
            )
            return 2

        # (8) Counterexample B: Y01completion.ztst `%prep` failing on `touch file2`
        # (either as an unrelated %prep chunk or with a stderr error inside the same chunk)
        # must be rejected against the pinned full-block `comptestinit` %prep identity.
        y01_real_prep_body = (
            "  ZSH_TEST_LANG=$(ZTST_find_UTF8)\n"
            "  if ( zmodload zsh/zpty 2>/dev/null ); then\n"
            "    . $ZTST_srcdir/comptest\n"
            "    mkdir comp.tmp\n"
            "    cd comp.tmp\n"
            "    comptestinit -z $ZTST_testdir/../Src/zsh &&\n"
            "    {\n"
            "      comptesteval 'compdef _tst tst'\n"
            "      mkdir dir1 &&\n"
            "      mkdir dir2 &&\n"
            "      touch file1 &&\n"
            "      touch file2\n"
            "    }\n"
            "  else\n"
            "    ZTST_unimplemented=\"the zsh/zpty module is not available\"\n"
            "  fi\n"
        )
        y01_pinned_ident = (
            "%prep: non-zero status | sha256:fdac15f928121185 | "
            "ZSH_TEST_LANG=$(ZTST_find_UTF8)"
        )
        y01_baseline = {
            "min_total_files": 1,
            "known_gaps": {
                "Y01completion.ztst": {
                    "max_failed_cases": 1,
                    "expected_failures": [y01_pinned_ident],
                    "reason": "stub",
                }
            },
        }
        stub_y01_touch_chunk = _write_executable(
            tmp / "stub_y01_touch_chunk.sh",
            "#!/bin/sh\n"
            "cat <<'EOF'\n"
            "Y01completion.ztst: starting.\n"
            "Test /tmp/upstream-ztst-Y01completion.fake1111/Test/Y01completion.ztst failed: non-zero status from preparation code:\n"
            "  touch file2\n"
            "Y01completion.ztst: test failed.\n"
            "EOF\n"
            "exit 1\n",
        )
        res_y01_touch = run_single_file(
            fake_test / "Y01completion.ztst",
            fake_root,
            _make_stub_probe(stub_y01_touch_chunk),
            5.0,
            True,
        )
        viol_y01_touch = eval_with(res_y01_touch, y01_baseline)
        if (
            not res_y01_touch.completed
            or not viol_y01_touch
            or not any("touch file2" in v for v in viol_y01_touch)
        ):
            print(
                f"UPSTREAM_SELF_CHECK_FAIL(8a): Y01 %prep failure on touch file2 chunk was not rejected: res={res_y01_touch} viol={viol_y01_touch}",
                file=sys.stderr,
            )
            return 2

        stub_y01_touch_stderr = _write_executable(
            tmp / "stub_y01_touch_stderr.sh",
            "#!/bin/sh\n"
            "cat <<'EOF'\n"
            "Y01completion.ztst: starting.\n"
            "Test /tmp/upstream-ztst-Y01completion.fake2222/Test/Y01completion.ztst failed: non-zero status from preparation code:\n"
            f"{y01_real_prep_body}"
            "Y01completion.ztst: test failed.\n"
            "EOF\n"
            "echo \"touch: cannot touch 'file2': Permission denied\" >&2\n"
            "exit 1\n",
        )
        res_y01_stderr = run_single_file(
            fake_test / "Y01completion.ztst",
            fake_root,
            _make_stub_probe(stub_y01_touch_stderr),
            5.0,
            True,
        )
        viol_y01_stderr = eval_with(res_y01_stderr, y01_baseline)
        if (
            not res_y01_stderr.completed
            or not viol_y01_stderr
            or not any("touch: cannot touch" in v for v in viol_y01_stderr)
        ):
            print(
                f"UPSTREAM_SELF_CHECK_FAIL(8b): Y01 %prep failure with touch stderr was not rejected: res={res_y01_stderr} viol={viol_y01_stderr}",
                file=sys.stderr,
            )
            return 2

        stub_y01_pinned = _write_executable(
            tmp / "stub_y01_pinned.sh",
            "#!/bin/sh\n"
            "cat <<'EOF'\n"
            "Y01completion.ztst: starting.\n"
            "Test /tmp/upstream-ztst-Y01completion.fake3333/Test/Y01completion.ztst failed: non-zero status from preparation code:\n"
            f"{y01_real_prep_body}"
            "Y01completion.ztst: test failed.\n"
            "EOF\n"
            "exit 1\n",
        )
        res_y01_ok = run_single_file(
            fake_test / "Y01completion.ztst",
            fake_root,
            _make_stub_probe(stub_y01_pinned),
            5.0,
            True,
        )
        viol_y01_ok = eval_with(res_y01_ok, y01_baseline)
        if not res_y01_ok.completed or viol_y01_ok:
            print(
                f"UPSTREAM_SELF_CHECK_FAIL(8c): pinned Y01 %prep comptestinit rejected: res={res_y01_ok} viol={viol_y01_ok}",
                file=sys.stderr,
            )
            return 2

        # (9) Ancestry-only timeout termination + verified PID/starttime revalidation:
        # - Unrelated sibling observer sharing temp_root cwd AND TMPPREFIX MUST survive.
        # - Real child-tree descendant in its own session (setsid, still child of proc.pid) MUST be killed.
        # - Ancestor exclusion MUST include both self_pid and parent PID.
        # - Mismatched starttime MUST block SIGKILL in _kill_verified_pid.
        obs_temp_root = tmp / "obs_temp_root"
        (obs_temp_root / "tmp").mkdir(parents=True, exist_ok=True)
        shared_env = dict(os.environ)
        shared_env["TMPPREFIX"] = str(obs_temp_root / "tmp" / "zsh")

        child_pidfile = tmp / "setsid_child.pid"
        setsid_child_code = (
            "import os, time\n"
            "stat_txt = open('/proc/self/stat', encoding='utf-8').read()\n"
            "start = int(stat_txt[stat_txt.rfind(')') + 2:].split()[19])\n"
            f"tmp_pidfile = {str(child_pidfile) + '.tmp'!r}\n"
            "with open(tmp_pidfile, 'w', encoding='utf-8') as f:\n"
            "    f.write(f'{os.getpid()} {start}\\n')\n"
            "    f.flush()\n"
            f"os.replace(tmp_pidfile, {str(child_pidfile)!r})\n"
            "time.sleep(30)\n"
        )
        parent_spawner_code = (
            "import subprocess, sys, time\n"
            "subprocess.Popen(\n"
            f"    [{sys.executable!r}, '-c', {setsid_child_code!r}],\n"
            "    stdin=subprocess.DEVNULL,\n"
            "    stdout=subprocess.DEVNULL,\n"
            "    stderr=subprocess.DEVNULL,\n"
            "    start_new_session=True,\n"
            ")\n"
            "time.sleep(30)\n"
        )

        observer: subprocess.Popen[bytes] | None = None
        timed_proc: subprocess.Popen[bytes] | None = None
        child_pid: int | None = None
        child_starttime: int | None = None
        child_confirmed_exited = False
        try:
            observer = subprocess.Popen(
                [sys.executable, "-c", "import time; time.sleep(30)"],
                cwd=str(obs_temp_root),
                env=shared_env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            timed_proc = subprocess.Popen(
                [sys.executable, "-c", parent_spawner_code],
                cwd=str(obs_temp_root),
                env=shared_env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                start_new_session=True,
            )

            wait_deadline = time.monotonic() + 2.0
            while time.monotonic() < wait_deadline:
                child_info = _read_pid_starttime_file(child_pidfile)
                if child_info is not None:
                    child_pid, child_starttime = child_info
                    break
                time.sleep(0.02)

            if child_pid is None or child_starttime is None:
                print(
                    "UPSTREAM_SELF_CHECK_FAIL(9a): setsid child-tree descendant did not record its PID and starttime",
                    file=sys.stderr,
                )
                return 2

            desc_map, protected_pids = _find_scoped_descendants(timed_proc.pid)
            if os.getpid() not in protected_pids or os.getppid() not in protected_pids:
                print(
                    f"UPSTREAM_SELF_CHECK_FAIL(9b): ancestor protection missing self/ppid: protected={protected_pids}",
                    file=sys.stderr,
                )
                return 2
            if observer.pid in desc_map:
                print(
                    f"UPSTREAM_SELF_CHECK_FAIL(9c): unrelated observer pid={observer.pid} included in descendants={desc_map}",
                    file=sys.stderr,
                )
                return 2
            if child_pid not in desc_map or desc_map[child_pid] != child_starttime:
                print(
                    f"UPSTREAM_SELF_CHECK_FAIL(9d): setsid child-tree pid={child_pid} "
                    f"starttime={child_starttime} missing/mismatched in descendants={desc_map}",
                    file=sys.stderr,
                )
                return 2

            obs_stat = _read_proc_stat(observer.pid)
            if obs_stat is None or _kill_verified_pid(observer.pid, obs_stat[2] + 1, set()):
                print(
                    "UPSTREAM_SELF_CHECK_FAIL(9e): _kill_verified_pid did not reject mismatched starttime",
                    file=sys.stderr,
                )
                return 2
            if observer.poll() is not None:
                print(
                    "UPSTREAM_SELF_CHECK_FAIL(9f): observer died after rejected starttime check",
                    file=sys.stderr,
                )
                return 2

            t_obs = time.monotonic()
            try:
                timed_proc.communicate(timeout=0.2)
                print(
                    "UPSTREAM_SELF_CHECK_FAIL(9g): timed_proc unexpectedly exited before timeout",
                    file=sys.stderr,
                )
                return 2
            except subprocess.TimeoutExpired as obs_exc:
                _terminate_and_drain_timed_out_proc(
                    timed_proc, obs_exc, drain_timeout=POST_KILL_DRAIN_TIMEOUT_SEC
                )
            obs_elapsed = time.monotonic() - t_obs

            if obs_elapsed >= 4.0:
                print(
                    f"UPSTREAM_SELF_CHECK_FAIL(9h): observer-survival timeout cleanup took {obs_elapsed:.2f}s (>= 4.0s)",
                    file=sys.stderr,
                )
                return 2
            if observer.poll() is not None:
                print(
                    f"UPSTREAM_SELF_CHECK_FAIL(9i): unrelated observer sharing temp_root & TMPPREFIX was killed (rc={observer.returncode})",
                    file=sys.stderr,
                )
                return 2

            if not _wait_and_cleanup_verified_helper(
                child_pid, child_starttime, deadline_sec=2.0, allow_kill=False
            ):
                print(
                    f"UPSTREAM_SELF_CHECK_FAIL(9j): setsid child-tree descendant pid={child_pid} "
                    f"did not reach confirmed exited state (state={_inspect_process_state(child_pid, child_starttime)})",
                    file=sys.stderr,
                )
                return 2
            child_confirmed_exited = True
        finally:
            if observer is not None:
                if observer.poll() is None:
                    try:
                        observer.kill()
                    except OSError:
                        pass
                try:
                    observer.wait(timeout=2.0)
                except subprocess.TimeoutExpired:
                    pass
            if timed_proc is not None:
                if timed_proc.poll() is None:
                    try:
                        os.killpg(timed_proc.pid, signal.SIGKILL)
                    except OSError:
                        pass
                    try:
                        timed_proc.kill()
                    except OSError:
                        pass
                try:
                    timed_proc.wait(timeout=2.0)
                except subprocess.TimeoutExpired:
                    pass
            if child_pid is None or child_starttime is None:
                child_info = _read_pid_starttime_file(child_pidfile)
                if child_info is not None:
                    child_pid, child_starttime = child_info
            if (
                child_pid is not None
                and child_starttime is not None
                and not child_confirmed_exited
            ):
                child_confirmed_exited = _wait_and_cleanup_verified_helper(
                    child_pid, child_starttime, deadline_sec=2.0, allow_kill=True
                )

        # (10) Silent full-%prep fingerprint counterexample:
        # Same 6-line Y01 %prep prefix followed by `touch file2` on line 7 with EMPTY stderr
        # (and a >12-line tail mutation beyond display excerpt with EMPTY stderr) MUST be rejected,
        # while the real unmodified 16-line Y01 %prep block with EMPTY stderr MUST be accepted.
        y01_silent_line7_stdout = (
            "Y01completion.ztst: starting.\n"
            "Test /tmp/upstream-ztst-Y01completion.fake4444/Test/Y01completion.ztst failed: non-zero status from preparation code:\n"
            "  ZSH_TEST_LANG=$(ZTST_find_UTF8)\n"
            "  if ( zmodload zsh/zpty 2>/dev/null ); then\n"
            "    . $ZTST_srcdir/comptest\n"
            "    mkdir comp.tmp\n"
            "    cd comp.tmp\n"
            "    comptestinit -z $ZTST_testdir/../Src/zsh &&\n"
            "    touch file2\n"
            "  fi\n"
            "Y01completion.ztst: test failed.\n"
        )
        res_y01_silent_line7 = parse_ztst_output(
            "Y01completion.ztst", 1, y01_silent_line7_stdout, "", 0.05
        )
        viol_y01_silent_line7 = eval_with(res_y01_silent_line7, y01_baseline)
        if (
            not res_y01_silent_line7.completed
            or res_y01_silent_line7.failed_cases != 1
            or res_y01_silent_line7.failures[0].diagnostic != ""
            or not viol_y01_silent_line7
            or not any("unexpected failure identity" in v for v in viol_y01_silent_line7)
        ):
            print(
                f"UPSTREAM_SELF_CHECK_FAIL(10a): silent line-7 touch file2 with empty stderr was not rejected: "
                f"res={res_y01_silent_line7} viol={viol_y01_silent_line7}",
                file=sys.stderr,
            )
            return 2

        y01_silent_tail_stdout = (
            "Y01completion.ztst: starting.\n"
            "Test /tmp/upstream-ztst-Y01completion.fake5555/Test/Y01completion.ztst failed: non-zero status from preparation code:\n"
            f"{y01_real_prep_body}"
            "  touch file3\n"
            "Y01completion.ztst: test failed.\n"
        )
        res_y01_silent_tail = parse_ztst_output(
            "Y01completion.ztst", 1, y01_silent_tail_stdout, "", 0.05
        )
        viol_y01_silent_tail = eval_with(res_y01_silent_tail, y01_baseline)
        if (
            not res_y01_silent_tail.completed
            or len(res_y01_silent_tail.failures[0].excerpt.splitlines()) != 12
            or len(res_y01_silent_tail.failures[0].full_code.splitlines()) != 17
            or not viol_y01_silent_tail
            or not any("unexpected failure identity" in v for v in viol_y01_silent_tail)
        ):
            print(
                f"UPSTREAM_SELF_CHECK_FAIL(10b): silent >12-line %prep tail mutation with empty stderr was not rejected: "
                f"res={res_y01_silent_tail} viol={viol_y01_silent_tail}",
                file=sys.stderr,
            )
            return 2

        y01_real_stdout = (
            "Y01completion.ztst: starting.\n"
            "Test /tmp/upstream-ztst-Y01completion.fake6666/Test/Y01completion.ztst failed: non-zero status from preparation code:\n"
            f"{y01_real_prep_body}"
            "Y01completion.ztst: test failed.\n"
        )
        res_y01_real_parse = parse_ztst_output(
            "Y01completion.ztst", 1, y01_real_stdout, "", 0.05
        )
        viol_y01_real_parse = eval_with(res_y01_real_parse, y01_baseline)
        if (
            not res_y01_real_parse.completed
            or len(res_y01_real_parse.failures[0].excerpt.splitlines()) != 12
            or len(res_y01_real_parse.failures[0].full_code.splitlines()) != 16
            or viol_y01_real_parse
        ):
            print(
                f"UPSTREAM_SELF_CHECK_FAIL(10c): real unmodified Y01 %prep block rejected: "
                f"res={res_y01_real_parse} viol={viol_y01_real_parse}",
                file=sys.stderr,
            )
            return 2

        # (11) Indeterminate /proc read failure (e.g. transient EMFILE) MUST fail closed:
        # never misclassified as confirmed exit and never signals an unverified PID.
        indet_helper: subprocess.Popen[str] | None = None
        orig_read_text = Path.read_text
        try:
            indet_helper = subprocess.Popen(
                [sys.executable, "-c", "import time; time.sleep(30)"],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                text=True,
            )
            indet_stat = _read_proc_stat_checked(indet_helper.pid)
            if indet_stat[0] != "ok" or indet_stat[1] is None:
                print(
                    f"UPSTREAM_SELF_CHECK_FAIL(11a): could not read helper stat: {indet_stat}",
                    file=sys.stderr,
                )
                return 2
            indet_start = indet_stat[1][2]
            target_stat_path = f"/proc/{indet_helper.pid}/stat"

            def _emfile_read_text(self: Path, *args: object, **kwargs: object) -> str:
                if str(self) == target_stat_path:
                    raise OSError(errno.EMFILE, "Too many open files")
                return orig_read_text(self, *args, **kwargs)  # type: ignore[arg-type]

            Path.read_text = _emfile_read_text  # type: ignore[method-assign]
            if _read_proc_stat_checked(indet_helper.pid) != ("unknown", None):
                print(
                    "UPSTREAM_SELF_CHECK_FAIL(11b): EMFILE from /proc/<pid>/stat was not classified unknown",
                    file=sys.stderr,
                )
                return 2
            if _inspect_process_state(indet_helper.pid, indet_start) != "unknown":
                print(
                    "UPSTREAM_SELF_CHECK_FAIL(11c): transient /proc EMFILE was not classified unknown",
                    file=sys.stderr,
                )
                return 2
            if _wait_and_cleanup_verified_helper(
                indet_helper.pid, indet_start, deadline_sec=0.06, allow_kill=True
            ):
                print(
                    "UPSTREAM_SELF_CHECK_FAIL(11d): transient /proc EMFILE falsely reported confirmed exit",
                    file=sys.stderr,
                )
                return 2
            Path.read_text = orig_read_text  # type: ignore[method-assign]
            if indet_helper.poll() is not None:
                print(
                    "UPSTREAM_SELF_CHECK_FAIL(11e): helper was signaled despite unknown stat state",
                    file=sys.stderr,
                )
                return 2
            indet_helper.kill()
            indet_helper.wait(timeout=2.0)
            if _inspect_process_state(indet_helper.pid, indet_start) != "exited":
                print(
                    "UPSTREAM_SELF_CHECK_FAIL(11f): reaped helper did not report confirmed exited",
                    file=sys.stderr,
                )
                return 2
        finally:
            Path.read_text = orig_read_text  # type: ignore[method-assign]
            if indet_helper is not None:
                if indet_helper.poll() is None:
                    try:
                        indet_helper.kill()
                    except OSError:
                        pass
                try:
                    indet_helper.wait(timeout=2.0)
                except subprocess.TimeoutExpired:
                    pass

        # (12) One-shot EMFILE during _kill_verified_pid revalidation MUST NOT permanently
        # suppress retries: once the transient error clears, the helper MUST be killed & confirmed exited.
        oneshot_helper: subprocess.Popen[str] | None = None
        try:
            oneshot_helper = subprocess.Popen(
                [sys.executable, "-c", "import time; time.sleep(30)"],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                text=True,
            )
            os_stat = _read_proc_stat_checked(oneshot_helper.pid)
            if os_stat[0] != "ok" or os_stat[1] is None:
                print(
                    f"UPSTREAM_SELF_CHECK_FAIL(12a): could not read oneshot helper stat: {os_stat}",
                    file=sys.stderr,
                )
                return 2
            os_start = os_stat[1][2]
            os_stat_path = f"/proc/{oneshot_helper.pid}/stat"
            read_calls = 0

            def _oneshot_second_emfile(self: Path, *args: object, **kwargs: object) -> str:
                nonlocal read_calls
                if str(self) == os_stat_path:
                    read_calls += 1
                    if read_calls == 2:
                        raise OSError(errno.EMFILE, "Too many open files")
                return orig_read_text(self, *args, **kwargs)  # type: ignore[arg-type]

            Path.read_text = _oneshot_second_emfile  # type: ignore[method-assign]
            # Poll helper exit in background reap loop or reap right after kill so /proc disappears.
            reap_err: list[BaseException] = []

            def _reap_when_signaled() -> None:
                try:
                    assert oneshot_helper is not None
                    oneshot_helper.wait(timeout=2.0)
                except BaseException as exc:
                    reap_err.append(exc)

            import threading

            reaper = threading.Thread(target=_reap_when_signaled, daemon=True)
            reaper.start()
            ok_recovered = _wait_and_cleanup_verified_helper(
                oneshot_helper.pid, os_start, deadline_sec=2.0, allow_kill=True
            )
            reaper.join(timeout=2.0)
            Path.read_text = orig_read_text  # type: ignore[method-assign]
            if not ok_recovered or read_calls < 3 or reap_err:
                print(
                    f"UPSTREAM_SELF_CHECK_FAIL(12b): one-shot revalidation EMFILE suppressed retry: "
                    f"ok={ok_recovered} read_calls={read_calls} reap_err={reap_err}",
                    file=sys.stderr,
                )
                return 2
        finally:
            Path.read_text = orig_read_text  # type: ignore[method-assign]
            if oneshot_helper is not None:
                if oneshot_helper.poll() is None:
                    try:
                        oneshot_helper.kill()
                    except OSError:
                        pass
                try:
                    oneshot_helper.wait(timeout=2.0)
                except subprocess.TimeoutExpired:
                    pass

    print(
        "UPSTREAM_SELF_CHECK_OK: 12 controls passed (empty rc=0, bare rc=2, signal crash on known_gap, "
        "swapped gap identity, required_pass skip spike, detached-descendant bounded timeout "
        f"({elapsed:.2f}s < 4.0s), A05 bad status 139 category pin, Y01 %prep cause/stderr pin, "
        f"ancestry-only observer survival + setsid child kill ({obs_elapsed:.2f}s < 4.0s), "
        "silent line-7 touch file2 empty-stderr full-%prep sha256 counterexample, "
        "fail-closed persistent /proc EMFILE, and one-shot revalidation EMFILE retry recovery)"
    )
    return 0


def main(argv: list[str]) -> int:
    args = parse_args(argv)

    if args.self_check:
        return run_self_check()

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
