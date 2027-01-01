#!/usr/bin/env python3
"""6-mode multi-dialect conformance matrix (sh, dash, bash, bash --posix, zsh, emulate -L sh)."""

from __future__ import annotations

import argparse
import os
import shutil
import subprocess
import sys
from dataclasses import dataclass


@dataclass(frozen=True)
class Case:
    name: str
    applet: str
    args: tuple[str, ...]
    expected_stdout: str
    expected_rc: int = 0
    env_extra: tuple[tuple[str, str], ...] = ()
    host_cmd: tuple[str, ...] | None = None


CASES: tuple[Case, ...] = (
    # Echo escape semantics across dash / bash / bash --posix / zsh.
    Case("dash_echo_escape", "dash", ("-c", r'echo "a\nb"'), "a\nb\n", host_cmd=("dash", "-c", r'echo "a\nb"')),
    Case("bash_echo_literal", "bash", ("-c", r'echo "a\nb"'), "a\\nb\n", host_cmd=("bash", "-c", r'echo "a\nb"')),
    Case("bash_posix_echo_literal", "bash", ("--posix", "-c", r'echo "a\nb"'), "a\\nb\n", host_cmd=("bash", "--posix", "-c", r'echo "a\nb"')),
    Case("zsh_echo_escape", "zsh", ("-c", r'echo "a\nb"'), "a\nb\n", host_cmd=("zsh", "-c", r'echo "a\nb"')),
    # dash local inside function.
    Case("dash_local", "dash", ("-c", "f() { local x=1; echo $x; }; f"), "1\n", host_cmd=("dash", "-c", "f() { local x=1; echo $x; }; f")),
    # Special-builtin prefix assignment persistence.
    Case("sh_special_persist", "sh", ("-c", 'x=1 :; echo "x=$x"'), "x=1\n", host_cmd=("dash", "-c", 'x=1 :; echo "x=$x"')),
    Case("dash_special_persist", "dash", ("-c", 'x=1 :; echo "x=$x"'), "x=1\n", host_cmd=("dash", "-c", 'x=1 :; echo "x=$x"')),
    Case("bash_default_no_persist", "bash", ("-c", 'x=1 :; echo "x=$x"'), "x=\n", host_cmd=("bash", "-c", 'x=1 :; echo "x=$x"')),
    Case("bash_posix_persist", "bash", ("--posix", "-c", 'x=1 :; echo "x=$x"'), "x=1\n", host_cmd=("bash", "--posix", "-c", 'x=1 :; echo "x=$x"')),
    Case(
        "bash_posixly_correct_persist",
        "bash",
        ("-c", 'x=1 :; echo "x=$x"'),
        "x=1\n",
        env_extra=(("POSIXLY_CORRECT", "1"),),
    ),
    Case("zsh_default_no_persist", "zsh", ("-c", 'x=1 :; echo "x=$x"'), "x=\n", host_cmd=("zsh", "-c", 'x=1 :; echo "x=$x"')),
    Case(
        "zsh_posix_builtins_persist",
        "zsh",
        ("-c", 'setopt POSIX_BUILTINS; x=1 :; echo "x=$x"'),
        "x=1\n",
        host_cmd=("zsh", "-c", 'setopt POSIX_BUILTINS; x=1 :; echo "x=$x"'),
    ),
    Case(
        "zsh_emulate_sh_persist",
        "zsh",
        ("-c", 'emulate -L sh; x=1 :; echo "x=$x"'),
        "x=1\n",
        host_cmd=("zsh", "-c", 'emulate -L sh; x=1 :; echo "x=$x"'),
    ),
    # Word splitting.
    Case("sh_word_split", "sh", ("-c", 's="a b"; set -- $s; echo $#'), "2\n"),
    Case("dash_word_split", "dash", ("-c", 's="a b"; set -- $s; echo $#'), "2\n", host_cmd=("dash", "-c", 's="a b"; set -- $s; echo $#')),
    Case("bash_word_split", "bash", ("-c", 's="a b"; set -- $s; echo $#'), "2\n", host_cmd=("bash", "-c", 's="a b"; set -- $s; echo $#')),
    Case("bash_posix_word_split", "bash", ("--posix", "-c", 's="a b"; set -- $s; echo $#'), "2\n"),
    Case("zsh_no_word_split", "zsh", ("-c", 's="a b"; set -- $s; echo $#'), "1\n", host_cmd=("zsh", "-c", 's="a b"; set -- $s; echo $#')),
    Case("zsh_emulate_sh_word_split", "zsh", ("-c", 'emulate -L sh; s="a b"; set -- $s; echo $#'), "2\n", host_cmd=("zsh", "-c", 'emulate -L sh; s="a b"; set -- $s; echo $#')),
    # Array indexing.
    Case("bash_array_zero_based", "bash", ("-c", 'a=(x y); echo "${a[1]}"'), "y\n", host_cmd=("bash", "-c", 'a=(x y); echo "${a[1]}"')),
    Case("zsh_array_one_based", "zsh", ("-c", 'a=(x y); echo "${a[1]}"'), "x\n", host_cmd=("zsh", "-c", 'a=(x y); echo "${a[1]}"')),
    Case("zsh_ksh_arrays_zero_based", "zsh", ("-c", 'setopt KSH_ARRAYS; a=(x y); echo "${a[1]}"'), "y\n", host_cmd=("zsh", "-c", 'setopt KSH_ARRAYS; a=(x y); echo "${a[1]}"')),
    # Builtin visibility / special builtin list.
    Case("bash_posix_enable_ps_has_source", "bash", ("--posix", "-c", "enable -ps | grep -qx 'enable source' && enable -ps | grep -qx 'enable times' && echo ok"), "ok\n"),
    Case("dash_no_shopt_or_source", "dash", ("-c", "command -v shopt >/dev/null 2>&1 || command -v source >/dev/null 2>&1 || echo clean"), "clean\n"),
    # Dynamic runtime policy flip inside repeated function calls (guards JIT & cache correctness).
    Case(
        "bash_dynamic_posix_flip",
        "bash",
        ("-c", 'f() { x=1 :; echo "x=$x"; }; set +o posix; f; set -o posix; unset x; f; set +o posix; unset x; f'),
        "x=\nx=1\nx=\n",
        host_cmd=("bash", "-c", 'f() { x=1 :; echo "x=$x"; }; set +o posix; f; set -o posix; unset x; f; set +o posix; unset x; f'),
    ),
    Case(
        "zsh_dynamic_policy_flip",
        "zsh",
        ("-c", 'a=(x y); f() { echo "${a[1]}"; }; f; setopt KSH_ARRAYS; f; unsetopt KSH_ARRAYS; f'),
        "x\ny\nx\n",
        host_cmd=("zsh", "-c", 'a=(x y); f() { echo "${a[1]}"; }; f; setopt KSH_ARRAYS; f; unsetopt KSH_ARRAYS; f'),
    ),
    Case(
        "zsh_dynamic_word_split_flip",
        "zsh",
        ("-c", 's="a b"; f() { set -- $s; echo $#; }; f; setopt SH_WORD_SPLIT; f; unsetopt SH_WORD_SPLIT; f'),
        "1\n2\n1\n",
        host_cmd=("zsh", "-c", 's="a b"; f() { set -- $s; echo $#; }; f; setopt SH_WORD_SPLIT; f; unsetopt SH_WORD_SPLIT; f'),
    ),
)


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="Run 6-mode dialect matrix against an osh binary.")
    parser.add_argument("--osh", required=True, help="Path to osh binary under test")
    parser.add_argument("--verify-host", action="store_true", help="Also verify expectations against host shells")
    args = parser.parse_args(argv)

    osh_bin = os.path.abspath(args.osh)
    failures: list[str] = []
    passed = 0

    base_env = os.environ.copy()
    base_env.pop("POSIXLY_CORRECT", None)
    base_env["OSH_NO_JIT"] = "0"

    for case in CASES:
        if args.verify_host and case.host_cmd is not None:
            exe = shutil.which(case.host_cmd[0])
            if exe is not None:
                hp = subprocess.run(
                    [exe, *case.host_cmd[1:]],
                    env=base_env,
                    capture_output=True,
                    text=True,
                )
                if hp.stdout != case.expected_stdout or hp.returncode != case.expected_rc:
                    failures.append(
                        f"HOST {case.name}: got rc={hp.returncode} out={hp.stdout!r}, expected rc={case.expected_rc} out={case.expected_stdout!r}"
                    )
                    continue

        env = base_env.copy()
        for k, v in case.env_extra:
            env[k] = v

        proc = subprocess.run(
            [osh_bin, case.applet, *case.args],
            env=env,
            capture_output=True,
            text=True,
        )
        if proc.stdout != case.expected_stdout or proc.returncode != case.expected_rc:
            failures.append(
                f"{case.name}: got rc={proc.returncode} out={proc.stdout!r} err={proc.stderr!r}, "
                f"expected rc={case.expected_rc} out={case.expected_stdout!r}"
            )
        else:
            passed += 1

    print(f"dialect_matrix: {passed}/{len(CASES)} passed")
    for f in failures:
        print(f"FAIL: {f}", file=sys.stderr)
    return 1 if failures else 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
