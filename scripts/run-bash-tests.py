#!/usr/bin/env python3
"""Run the official Bash test suite (`tests/run-*` from the Bash source) against osh.

Every `run-*` script prints the diff between the shell's output and the recorded `.right` file. The
score of a test is the number of differing lines, and the baseline holds the highest score allowed.

The suite contains commands such as `rm -rf *` and `kill -1 %%`, which a misparse could aim at the
wrong target. It therefore only runs inside bubblewrap: the file system is read-only except for a
scratch directory, and processes outside of the sandbox are out of reach.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import resource
import shutil
import subprocess
import sys
import tarfile
import tempfile
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
VERSION = "bash-5.3"
URL = f"https://ftp.gnu.org/gnu/bash/{VERSION}.tar.gz"
SHA256 = "0d5cd86965f869a26cf64f4b71be7b96f90a3ba8b3d74e27e8e9d9d5550f31ba"
HELPERS = ("recho", "zecho", "printenv", "xcase")
# Drivers that run other tests.
NOT_TESTS = {"run-all", "run-minimal", "run-gprof"}
# The sandbox mounts its scratch directory here.
SANDBOX = Path("/tmp")
PTY_HELPER = """
import fcntl, os, pty, select, signal, sys, termios
m, s = pty.openpty()
pid = os.fork()
if pid == 0:
    os.close(m)
    signal.signal(signal.SIGPIPE, signal.SIG_DFL)
    signal.signal(signal.SIGXFSZ, signal.SIG_DFL)
    os.setsid()
    fcntl.ioctl(s, termios.TIOCSCTTY, 0)
    os.dup2(s, 0)
    os.close(s)
    os.execvp(sys.argv[1], sys.argv[1:])
os.close(s)
watch_m = True
while True:
    if watch_m:
        try:
            r, _, _ = select.select([m], [], [], 0.05)
            if r:
                try:
                    if not os.read(m, 4096):
                        watch_m = False
                except OSError:
                    watch_m = False
        except OSError:
            watch_m = False
    else:
        _, st = os.waitpid(pid, 0)
        os.close(m)
        sys.exit(os.waitstatus_to_exitcode(st))
    wpid, st = os.waitpid(pid, os.WNOHANG)
    if wpid:
        os.close(m)
        sys.exit(os.waitstatus_to_exitcode(st))
""".strip()


BINARY_DIFF_RE = re.compile(r"^Binary files .+ differ$", re.MULTILINE)


@dataclass
class Result:
    name: str
    diff: str
    timed_out: bool
    returncode: int = 0

    @property
    def binary_diff(self) -> bool:
        return bool(BINARY_DIFF_RE.search(self.diff))

    @property
    def diff_lines(self) -> int:
        return len(re.findall(r"^[<>]", self.diff, re.MULTILINE))

    @property
    def score(self) -> int:
        lines = self.diff_lines
        if lines > 0:
            return lines
        if self.binary_diff or self.returncode != 0:
            return 1
        return 0

    @property
    def passed(self) -> bool:
        return not self.timed_out and not self.binary_diff and self.returncode == 0 and self.diff_lines == 0


def configure_and_build(source: Path) -> None:
    """Configures bash-5.3 and generates config.h, version.h, and loadables Makefile."""
    print(f"==> Configuring {source}")
    subprocess.run(
        ["./configure", "--without-bash-malloc"],
        cwd=source,
        check=True,
        stdout=subprocess.DEVNULL,
    )
    subprocess.run(
        ["make", "version.h"],
        cwd=source,
        check=True,
        stdout=subprocess.DEVNULL,
    )


def ensure_locale_archive(cache: Path) -> Path | None:
    """Builds a cached locale-archive with locales needed by the Bash test suite."""
    archive = cache / "locale-archive"
    if archive.is_file():
        return archive
    if shutil.which("localedef") is None or not Path("/usr/share/i18n/locales").is_dir():
        return None
    cache.mkdir(parents=True, exist_ok=True)
    locales = (
        ("de_DE", "UTF-8", "de_DE.UTF-8"),
        ("zh_TW", "BIG5", "zh_TW.big5"),
        ("fr_FR", "ISO-8859-1", "fr_FR.ISO8859-1"),
        ("ja_JP", "SHIFT_JIS", "ja_JP.SJIS"),
    )
    print(f"==> Building {archive}")
    with tempfile.TemporaryDirectory(dir=cache) as stage_name:
        stage = Path(stage_name)
        loc_dir = stage / "usr" / "lib" / "locale"
        loc_dir.mkdir(parents=True)
        host_archive = Path("/usr/lib/locale/locale-archive")
        if host_archive.is_file():
            shutil.copy2(host_archive, loc_dir / "locale-archive")
        for lang, charmap, name in locales:
            subprocess.run(
                [
                    "localedef",
                    "--no-warnings=ascii",
                    f"--prefix={stage}",
                    "-i",
                    lang,
                    "-f",
                    charmap,
                    name,
                ],
                check=True,
            )
        built = loc_dir / "locale-archive"
        if not built.is_file():
            return None
        built.replace(archive)
    return archive


def fetch(cache: Path) -> Path:
    """Returns the unpacked, checksummed, configured source with the helper programs built."""
    source = cache / VERSION
    if (source / ".ready-v2").is_file():
        return source
    if (source / ".ready").is_file():
        configure_and_build(source)
        (source / ".ready-v2").touch()
        return source
    if source.exists():
        sys.exit(f"error: {source} exists but is incomplete; remove it and retry")
    cache.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=cache) as stage_name:
        stage = Path(stage_name)
        archive = stage / "bash.tar.gz"
        print(f"==> Fetching {URL}")
        with urllib.request.urlopen(URL, timeout=60) as response, archive.open("wb") as out:
            shutil.copyfileobj(response, out)
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        if digest != SHA256:
            sys.exit(f"error: {URL} has SHA-256 {digest}, expected {SHA256}")
        with tarfile.open(archive) as tar:
            tar.extractall(stage, filter="data")
        tree = stage / VERSION
        (tree / "bin").mkdir()
        for helper in HELPERS:
            subprocess.run(
                ["cc", "-std=gnu11", "-w", "-o", tree / "bin" / helper, tree / "support" / f"{helper}.c"],
                check=True,
            )
        tree.rename(source)
    configure_and_build(source)
    (source / ".ready").touch()
    (source / ".ready-v2").touch()
    return source


def limits() -> None:
    _soft, hard = resource.getrlimit(resource.RLIMIT_CORE)
    resource.setrlimit(resource.RLIMIT_CORE, (0, hard))


def run_test(
    name: str,
    source: Path,
    shell: Path,
    timeout: float,
    locale_archive: Path | None = None,
) -> Result:
    with tempfile.TemporaryDirectory(prefix="osh-bash-tests-") as scratch_name:
        scratch = Path(scratch_name)
        shutil.copytree(source / "tests", scratch / "tests", symlinks=True)
        shutil.copytree(source / "bin", scratch / "bin")
        (scratch / "home").mkdir()
        # osh takes its dialect from the name it is started with.
        (scratch / "bin" / "bash").symlink_to(shell)
        env = {
            "PATH": f"{SANDBOX}/bin:/usr/local/bin:/usr/bin:/bin",
            "HOME": f"{SANDBOX}/home",
            "TMPDIR": str(SANDBOX),
            "BASH_TSTOUT": f"{SANDBOX}/test-output",
            "THIS_SH": f"{SANDBOX}/bin/bash",
            "BUILD_DIR": str(source),
            "USER": "tester",
            "LOGNAME": "tester",
            "TERM": "dumb",
            "LANG": "en_US.UTF-8",
        }
        command = [
            "bwrap", "--unshare-user", "--unshare-pid", "--unshare-net", "--unshare-ipc",
            "--die-with-parent", "--new-session", "--ro-bind", "/", "/", "--dev", "/dev",
            "--bind", str(scratch), str(SANDBOX), "--ro-bind", str(shell), str(shell),
            "--ro-bind", str(source), str(source),
        ]
        if locale_archive is not None:
            command.extend(["--ro-bind", str(locale_archive), "/usr/lib/locale/locale-archive"])
        driver_shell = "/usr/bin/bash" if Path("/usr/bin/bash").is_file() else "bash"
        command.extend(
            ["--chdir", f"{SANDBOX}/tests", sys.executable, "-c", PTY_HELPER, driver_shell, f"./{name}"]
        )
        with (scratch / "diff").open("wb") as out:
            process = subprocess.Popen(
                command, env=env, stdin=subprocess.DEVNULL, stdout=out,
                stderr=subprocess.DEVNULL, preexec_fn=limits,
            )  # fmt: skip
            try:
                process.wait(timeout)
                timed_out = False
                returncode = process.returncode
            except subprocess.TimeoutExpired:
                # The PID namespace dies with bwrap.
                process.kill()
                process.wait()
                timed_out = True
                returncode = -1
        diff = (scratch / "diff").read_bytes().decode(errors="replace")
        subprocess.run(["chmod", "-R", "u+rwX", scratch], check=False, stderr=subprocess.DEVNULL)
        return Result(name.removeprefix("run-"), diff, timed_out, returncode)


def check_baseline(results: list[Result], baseline: dict[str, int | None]) -> list[str]:
    """Lists regressions. A baseline of `null` means that the test is allowed to time out."""
    problems = []
    for result in results:
        if result.name not in baseline:
            problems.append(f"{result.name}: not in the baseline")
            continue
        allowed = baseline[result.name]
        if allowed is None:
            continue
        if result.timed_out:
            problems.append(f"{result.name}: timed out")
        elif result.binary_diff:
            problems.append(f"{result.name}: binary files differ")
        elif result.returncode != 0 and result.diff_lines == 0:
            problems.append(f"{result.name}: exited with status {result.returncode}")
        elif result.score > allowed:
            problems.append(f"{result.name}: {result.score} differing lines, at most {allowed} allowed")
    return problems


def newest_osh() -> Path | None:
    candidates = [
        path
        for directory in ("release", "forge/release", "forge/debug", "debug")
        if (path := ROOT / "target" / directory / "osh").is_file()
    ]
    return max(candidates, key=lambda path: path.stat().st_mtime, default=None)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("tests", nargs="*", help="test names without the `run-` prefix (default: all)")
    parser.add_argument("--shell", type=Path, default=newest_osh(), help="shell to test")
    parser.add_argument("--cache", type=Path, default=Path.home() / ".cache/osh-tests")
    parser.add_argument("--baseline", type=Path, default=ROOT / "scripts/bash-tests-baseline.json")
    parser.add_argument("--write-baseline", action="store_true", help="record the scores of this run")
    parser.add_argument("--diff", action="store_true", help="print the diffs")
    parser.add_argument("--no-baseline", action="store_true", help="only print the scores")
    parser.add_argument("--timeout", type=float, default=120)
    parser.add_argument("--jobs", type=int, default=min(8, os.cpu_count() or 1))
    args = parser.parse_args()
    if shutil.which("bwrap") is None:
        sys.exit("error: bubblewrap (bwrap) is required; the suite is not safe to run without it")
    if args.shell is None or not args.shell.is_file():
        sys.exit("error: osh binary not found; build first or pass --shell <path>")
    if args.write_baseline and args.tests:
        sys.exit("error: --write-baseline needs a run of all tests")

    source = fetch(args.cache.resolve())
    locale_archive = ensure_locale_archive(args.cache.resolve())
    names = sorted(
        path.name for path in (source / "tests").glob("run-*") if path.name not in NOT_TESTS
    )
    if args.tests:
        wanted = {f"run-{test}" for test in args.tests}
        if unknown := wanted - set(names):
            sys.exit(f"error: no such test: {', '.join(sorted(unknown))}")
        names = sorted(wanted)
    shell = args.shell.resolve()
    print(f"==> Testing {shell} with {VERSION} tests")
    with ThreadPoolExecutor(args.jobs) as pool:
        results = list(
            pool.map(
                lambda name: run_test(name, source, shell, args.timeout, locale_archive),
                names,
            )
        )

    for result in results:
        if result.timed_out:
            status = "TIMEOUT"
        elif result.binary_diff:
            status = "BIN"
        elif result.passed:
            status = "ok"
        elif result.diff_lines == 0 and result.returncode != 0:
            status = f"RC={result.returncode}"
        else:
            status = str(result.diff_lines)
        print(f"  {status:>7}  {result.name}")
        if args.diff:
            print(result.diff)
    passed = sum(result.passed for result in results)
    lines = sum(result.diff_lines for result in results)
    print(f"{passed} of {len(results)} tests pass, {lines} differing lines")

    if args.write_baseline:
        scores = {r.name: None if r.timed_out else r.score for r in results}
        args.baseline.write_text(json.dumps({"suite": VERSION, "max_diff": scores}, indent=2) + "\n")
        return 0
    if args.no_baseline:
        return 0
    baseline = json.loads(args.baseline.read_text())["max_diff"]
    problems = check_baseline(results, baseline)
    if not args.tests:
        problems += [f"{name}: missing" for name in baseline.keys() - {r.name for r in results}]
    for problem in problems:
        print(f"REGRESSION {problem}")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
