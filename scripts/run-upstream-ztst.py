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
import fnmatch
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
TEST_FAILED_REASON_RE = re.compile(r"^Test .+ failed: (.+)$")
TEST_XPASSED_RE = re.compile(r"^Test .+ was expected to fail, but passed\.$")
WAS_TESTING_RE = re.compile(r"^Was testing: (.*)$")
CASE_SKIPPED_RE = re.compile(r"^Test case skipped: (.*)$")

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


def failure_identity(snip: FailureSnippet) -> str:
    """Returns a stable, path-independent identity string for a failure block."""
    if snip.was_testing:
        return snip.was_testing
    m = TEST_FAILED_REASON_RE.match(snip.header)
    if m:
        reason = m.group(1).strip()
        if reason == "non-zero status from preparation code:":
            return "%prep: non-zero status from preparation code"
        return reason
    return snip.header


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


def _find_scoped_descendants(root_pid: int, temp_root: Path) -> set[int]:
    """Best-effort Linux /proc scan for descendants of `root_pid` or processes scoped to `temp_root`."""
    proc_dir = Path("/proc")
    if not proc_dir.is_dir():
        return set()

    self_pid = os.getpid()
    ppid_map: dict[int, int] = {}
    env_marker = f"TMPPREFIX={temp_root / 'tmp' / 'zsh'}".encode("utf-8", errors="surrogateescape")
    root_prefix = str(temp_root)
    scoped: set[int] = set()

    for entry in proc_dir.iterdir():
        if not entry.name.isdigit():
            continue
        pid = int(entry.name)
        if pid <= 1 or pid == self_pid:
            continue
        try:
            stat_text = (entry / "stat").read_text(encoding="utf-8", errors="replace")
            rparen = stat_text.rfind(")")
            if rparen != -1:
                fields = stat_text[rparen + 2 :].split()
                if len(fields) >= 2:
                    ppid_map[pid] = int(fields[1])
        except OSError:
            continue

        try:
            raw_env = (entry / "environ").read_bytes()
            if env_marker in raw_env.split(b"\x00"):
                scoped.add(pid)
                continue
        except OSError:
            pass
        try:
            cwd = os.readlink(entry / "cwd")
            if cwd == root_prefix or cwd.startswith(root_prefix + os.sep):
                scoped.add(pid)
        except OSError:
            pass

    ancestors: set[int] = {self_pid}
    cur = ppid_map.get(self_pid)
    while cur and cur > 1 and cur not in ancestors:
        ancestors.add(cur)
        cur = ppid_map.get(cur)

    children: dict[int, list[int]] = {}
    for pid, ppid in ppid_map.items():
        children.setdefault(ppid, []).append(pid)

    stack = [root_pid]
    seen = {root_pid}
    while stack:
        node = stack.pop()
        for child in children.get(node, ()):
            if child not in seen and child not in ancestors:
                seen.add(child)
                scoped.add(child)
                stack.append(child)

    scoped.difference_update(ancestors)
    scoped.discard(root_pid)
    return scoped


def _coerce_bytes(chunk: bytes | str | None) -> bytes:
    if chunk is None:
        return b""
    if isinstance(chunk, bytes):
        return chunk
    return chunk.encode("utf-8", errors="replace")


def _terminate_and_drain_timed_out_proc(
    proc: subprocess.Popen[bytes],
    temp_root: Path,
    first_exc: subprocess.TimeoutExpired,
    drain_timeout: float = POST_KILL_DRAIN_TIMEOUT_SEC,
) -> tuple[bytes, bytes]:
    """Kills a timed-out test process group + scoped descendants and drains output with a hard bound."""
    descendants = _find_scoped_descendants(proc.pid, temp_root)

    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except (ProcessLookupError, PermissionError, OSError):
        pass
    try:
        proc.kill()
    except (ProcessLookupError, PermissionError, OSError):
        pass
    for pid in descendants:
        try:
            os.kill(pid, signal.SIGKILL)
        except (ProcessLookupError, PermissionError, OSError):
            pass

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
                proc, temp_root, exc, drain_timeout=POST_KILL_DRAIN_TIMEOUT_SEC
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
    """Runs 6 negative-control checks (plus positive controls) proving harness & baseline integrity."""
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
                        "expected_failures": ["Known gap A"],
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
                    "expected_failures": ["Known gap A"],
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
            f"with open({str(pidfile)!r}, 'w', encoding='utf-8') as f:\n"
            "    f.write(str(os.getpid()))\n"
            "    f.flush()\n"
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
            if pidfile.is_file():
                pid_text = pidfile.read_text(encoding="utf-8").strip()
                if pid_text.isdigit():
                    sleeper_pid = int(pid_text)
        finally:
            if sleeper_pid is None and pidfile.is_file():
                pid_text = pidfile.read_text(encoding="utf-8").strip()
                if pid_text.isdigit():
                    sleeper_pid = int(pid_text)
            if sleeper_pid is not None and sleeper_pid > 1 and sleeper_pid != os.getpid():
                try:
                    os.kill(sleeper_pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                deadline = time.monotonic() + 2.0
                while time.monotonic() < deadline and Path(f"/proc/{sleeper_pid}").exists():
                    time.sleep(0.02)

        if sleeper_pid is None:
            print(
                "UPSTREAM_SELF_CHECK_FAIL(6a): detached sleeper did not record its PID",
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

    print(
        "UPSTREAM_SELF_CHECK_OK: caught empty rc=0, bare rc=2, signal crash on known_gap, "
        "swapped gap identity, required_pass skip spike, and detached-descendant bounded timeout "
        f"({elapsed:.2f}s < 4.0s)"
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
