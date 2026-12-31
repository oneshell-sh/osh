#!/usr/bin/env python3
"""Cross-dialect isolation differential harness comparing osh against /usr/bin/{zsh,bash,dash}."""

from __future__ import annotations

import argparse
import os
import re
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path

REF_SHELLS = {
    "zsh": ["/usr/bin/zsh", "-f"],
    "bash": ["/usr/bin/bash", "--norc", "--noprofile"],
    "dash": ["/usr/bin/dash"],
}

CLEAN_ENV = {
    "PATH": "/usr/bin:/bin",
    "HOME": "/tmp",
    "TERM": "xterm-256color",
}

BASH_ONLY_VARS_MUTABILITY = [
    "GROUPS",
    "SHELLOPTS",
    "BASHOPTS",
    "FUNCNAME",
    "BASH_SOURCE",
    "BASH_LINENO",
    "BASH_ARGV0",
    "BASH_ALIASES",
    "BASH_CMDS",
    "BASH_VERSINFO",
    "BASH_VERSION",
]

BASH_ONLY_VARS_SPECIAL = [
    "BASH",
    "BASH_VERSION",
    "BASH_VERSINFO",
    "BASHOPTS",
    "SHELLOPTS",
    "BASHPID",
    "BASH_SUBSHELL",
    "BASH_COMMAND",
    "BASH_ARGV0",
    "BASH_SOURCE",
    "BASH_LINENO",
    "FUNCNAME",
    "BASH_MONOSECONDS",
    "SRANDOM",
    "GROUPS",
    "BASH_LOADABLES_PATH",
    "BASH_REMATCH",
]

BASH_ONLY_BUILTINS = [
    "shopt",
    "mapfile",
    "readarray",
    "complete",
    "compgen",
    "compopt",
    "bind",
    "help",
    "caller",
]

ZSH_ONLY_BUILTINS = [
    "setopt",
    "unsetopt",
    "emulate",
    "autoload",
    "zmodload",
    "zstyle",
    "zparseopts",
    "zcompile",
    "bindkey",
    "zle",
    "vared",
    "print",
    "whence",
    "where",
    "which",
    "rehash",
    "noglob",
    "repeat",
    "float",
    "integer",
    "sched",
    "zpty",
    "zselect",
]

NON_POSIX_BUILTINS = [
    "declare",
    "typeset",
    "pushd",
    "popd",
    "dirs",
    "disown",
    "enable",
    "history",
    "let",
    "source",
]

ZSH_P_MATRIX_SCRIPT = r'''
s=hello
e=""
unset u
blank=""
unset unset_ref
arr=(one two)
earr=()

for ref in s e u blank unset_ref arr earr; do
  printf "%s:" "$ref"
  printf "P=<%s>;" "${(P)ref}"
  printf "-=<%s>;" "${(P)ref-FB}"
  printf ":-=<%s>;" "${(P)ref:-FB}"
  printf "+=<%s>;" "${(P)ref+ALT}"
  printf ":+=<%s>\n" "${(P)ref:+ALT}"
done

d1=ZSH_SUBSHELL; d2=LINENO; d3=UID
printf "dyn_sub:%s|%s\n" "${(P)d1}" "$(printf "%s" "${(P)d1}")"
printf "dyn_line:%s|%s|%s|%s|%s\n" "${(P)d2}" "${(P)d2-FB}" "${(P)d2:-FB}" "${(P)d2+ALT}" "${(P)d2:+ALT}"
printf "dyn_uid:%s|%s|%s|%s|%s\n" "${(P)d3}" "${(P)d3-FB}" "${(P)d3:-FB}" "${(P)d3+ALT}" "${(P)d3:+ALT}"

rs=s; re=e; ru=u
printf "UP:%s|%s|%s|%s|%s|%s\n" \
  "${(UP)rs}" "${(UP)re:-fb}" "${(UP)ru-fb}" "${(UP)rs:+alt}" "${(UP)re+alt}" "${(UP)ru:+alt}"

f_pos() {
  printf "pos1:%s|%s|%s|%s|%s\n" "${(P)1}" "${(P)1-DEF}" "${(P)1:-DEF}" "${(P)1+ALT}" "${(P)1:+ALT}"
  printf "pos2:%s|%s|%s|%s|%s\n" "${(P)2}" "${(P)2-DEF}" "${(P)2:-DEF}" "${(P)2+ALT}" "${(P)2:+ALT}"
  printf "pos3:%s|%s|%s|%s|%s\n" "${(P)3}" "${(P)3-DEF}" "${(P)3:-DEF}" "${(P)3+ALT}" "${(P)3:+ALT}"
  printf "pos4:%s|%s|%s|%s|%s\n" "${(P)4}" "${(P)4-DEF}" "${(P)4:-DEF}" "${(P)4+ALT}" "${(P)4:+ALT}"
}
f_pos NO_SUCH_XYZ s "" e
'''


@dataclass
class CategoryResult:
    name: str
    passed: int = 0
    failures: list[str] | None = None

    def __post_init__(self) -> None:
        if self.failures is None:
            self.failures = []

    def ok(self) -> None:
        self.passed += 1

    def fail(self, detail: str) -> None:
        assert self.failures is not None
        self.failures.append(detail)


def run_shell(
    cmd_prefix: list[str],
    script: str,
    args: list[str] | None = None,
    extra_env: dict[str, str] | None = None,
    timeout: int = 10,
) -> subprocess.CompletedProcess[bytes]:
    env = dict(CLEAN_ENV)
    if extra_env:
        env.update(extra_env)
    argv = [*cmd_prefix, "-c", script]
    if args:
        argv.extend(args)
    return subprocess.run(
        argv,
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        timeout=timeout,
    )


def dec(b: bytes) -> str:
    return b.decode("utf-8", errors="replace")


def check_mutability(osh_cmds: dict[str, list[str]]) -> CategoryResult:
    cat = CategoryResult("check1_mutability")
    for dialect in ("zsh", "dash"):
        for var in BASH_ONLY_VARS_MUTABILITY:
            script = f'{var}=ok; printf "%s" "${{{var}-UNSET}}"'
            r_ref = run_shell(REF_SHELLS[dialect], script)
            if r_ref.returncode != 0 or r_ref.stdout != b"ok" or r_ref.stderr != b"":
                cat.fail(
                    f"ref:{dialect} {var}: rc={r_ref.returncode} out={dec(r_ref.stdout)!r} err={dec(r_ref.stderr)!r}"
                )
                continue
            r_osh = run_shell(osh_cmds[dialect], script)
            if r_osh.returncode != 0 or r_osh.stdout != b"ok" or r_osh.stderr != b"":
                cat.fail(
                    f"{dialect} {var}: rc={r_osh.returncode} out={dec(r_osh.stdout)!r} err={dec(r_osh.stderr)!r}"
                )
            else:
                cat.ok()
    return cat


def check_env_poison(osh_cmds: dict[str, list[str]]) -> CategoryResult:
    cat = CategoryResult("check2_env_poison")
    poison = {
        "BASH_FUNC_evil%%": "() { echo LEAKED_FUNC; }",
        "SHELLOPTS": "nounset",
        "BASHOPTS": "nullglob",
        "BASH_ARGV0": "SPOOFED",
    }
    probe_script = (
        'out=$(evil 2>/dev/null); '
        'printf "out=%s|arg0=%s|def=%s|un=%s" "$out" "$0" "${NO_SUCH_V_XYZ:-ok}" "$NO_SUCH_V_XYZ"'
    )
    glob_script = 'set -- /nonexistent_glob_probe_xyz_*; printf "%s" "$#"'

    for dialect in ("zsh", "dash"):
        r_ref = run_shell(REF_SHELLS[dialect], probe_script, extra_env=poison)
        r_osh = run_shell(osh_cmds[dialect], probe_script, extra_env=poison)
        ref_out = dec(r_ref.stdout)
        osh_out = dec(r_osh.stdout)
        if r_ref.returncode != 0 or "LEAKED_FUNC" in ref_out or "arg0=SPOOFED" in ref_out:
            cat.fail(f"ref:{dialect} env_probe unexpected: rc={r_ref.returncode} out={ref_out!r}")
        elif (
            r_osh.returncode != 0
            or r_osh.stderr != b""
            or "LEAKED_FUNC" in osh_out
            or "arg0=SPOOFED" in osh_out
            or not osh_out.endswith("|def=ok|un=")
        ):
            cat.fail(
                f"{dialect} env_probe: rc={r_osh.returncode} out={osh_out!r} err={dec(r_osh.stderr)!r}"
            )
        else:
            cat.ok()

        g_ref = run_shell(REF_SHELLS[dialect], glob_script, extra_env=poison)
        g_osh = run_shell(osh_cmds[dialect], glob_script, extra_env=poison)
        if dialect == "dash":
            if g_ref.returncode != 0 or g_ref.stdout != b"1":
                cat.fail(f"ref:dash nullglob unexpected: rc={g_ref.returncode} out={g_ref.stdout!r}")
            elif g_osh.returncode != 0 or g_osh.stdout != b"1":
                cat.fail(
                    f"dash nullglob: rc={g_osh.returncode} out={dec(g_osh.stdout)!r} err={dec(g_osh.stderr)!r}"
                )
            else:
                cat.ok()
        else:
            if g_ref.returncode == 0:
                cat.fail(f"ref:zsh nullglob unexpected: rc=0 out={g_ref.stdout!r}")
            elif g_osh.returncode == 0 or g_osh.stdout == b"0":
                cat.fail(
                    f"zsh nullglob: rc={g_osh.returncode} out={dec(g_osh.stdout)!r} err={dec(g_osh.stderr)!r}"
                )
            else:
                cat.ok()
    return cat


def _probe_builtin_absent(cmd_prefix: list[str], dialect: str, names: list[str]) -> dict[str, tuple[bool, str]]:
    if dialect == "zsh":
        script = 'for n in "$@"; do r=$(whence -w "$n" 2>/dev/null || true); printf "%s\\t%s\\n" "$n" "$r"; done'
        bad_markers = (": builtin", ": reserved", ": function", ": alias")
    elif dialect == "bash":
        script = 'for n in "$@"; do r=$(type -t "$n" 2>/dev/null || true); printf "%s\\t%s\\n" "$n" "$r"; done'
        bad_markers = ("builtin", "keyword", "function", "alias")
    else:
        script = 'for n in "$@"; do r=$(command -V "$n" 2>/dev/null || true); printf "%s\\t%s\\n" "$n" "$r"; done'
        bad_markers = ("builtin", "keyword", "function", "alias")

    res = run_shell(cmd_prefix, script, args=["_", *names])
    out: dict[str, tuple[bool, str]] = {}
    if res.returncode != 0:
        for n in names:
            out[n] = (False, f"probe rc={res.returncode} err={dec(res.stderr)!r}")
        return out

    lines = dec(res.stdout).splitlines()
    parsed: dict[str, str] = {}
    for line in lines:
        if "\t" in line:
            k, v = line.split("\t", 1)
            parsed[k] = v

    for n in names:
        val = parsed.get(n, "<missing>")
        if dialect == "zsh":
            is_bad = any(val.endswith(m) for m in bad_markers)
        elif dialect == "bash":
            is_bad = val in bad_markers
        else:
            low = val.lower()
            is_bad = any(m in low for m in bad_markers)
        out[n] = (not is_bad, val)
    return out


def check_builtins(osh_cmds: dict[str, list[str]]) -> CategoryResult:
    cat = CategoryResult("check3_builtins")
    groups = [
        ("bash_only", BASH_ONLY_BUILTINS, ("zsh", "dash")),
        ("zsh_only", ZSH_ONLY_BUILTINS, ("bash", "dash")),
        ("non_posix", NON_POSIX_BUILTINS, ("dash",)),
    ]
    for group_name, names, dialects in groups:
        for dialect in dialects:
            ref_res = _probe_builtin_absent(REF_SHELLS[dialect], dialect, names)
            osh_res = _probe_builtin_absent(osh_cmds[dialect], dialect, names)
            for n in names:
                ref_ok, ref_desc = ref_res[n]
                osh_ok, osh_desc = osh_res[n]
                if not ref_ok:
                    cat.fail(f"ref:{dialect} {group_name}/{n}: {ref_desc!r}")
                elif not osh_ok:
                    cat.fail(f"{dialect} {group_name}/{n}: present ({osh_desc!r})")
                else:
                    cat.ok()
    return cat


def _probe_set_vars(cmd_prefix: list[str], var_names: list[str], in_func: bool = False) -> dict[str, bool]:
    body = " ".join(f'printf "%s=%s\\n" "{v}" "${{{v}+SET}}";' for v in var_names)
    script = f"_f() {{ {body} }}; _f" if in_func else body
    res = run_shell(cmd_prefix, script)
    out: dict[str, bool] = {}
    for line in dec(res.stdout).splitlines():
        if "=" in line:
            k, v = line.split("=", 1)
            out[k] = (v == "SET")
    return out


def check_special_vars_and_p_matrix(osh_cmds: dict[str, list[str]]) -> CategoryResult:
    cat = CategoryResult("check4_special_vars_and_p_matrix")

    # 4a: Bash-only vars unset in zsh and dash; EPOCHSECONDS/EPOCHREALTIME unset in dash.
    for dialect, forbidden in [
        ("zsh", BASH_ONLY_VARS_SPECIAL),
        ("dash", BASH_ONLY_VARS_SPECIAL + ["EPOCHSECONDS", "EPOCHREALTIME"]),
    ]:
        ref_map = _probe_set_vars(REF_SHELLS[dialect], forbidden)
        osh_map = _probe_set_vars(osh_cmds[dialect], forbidden)
        for v in forbidden:
            if ref_map.get(v, True):
                cat.fail(f"ref:{dialect} {v} unexpectedly set")
            elif osh_map.get(v, True):
                cat.fail(f"{dialect} {v} leaked (is SET)")
            else:
                cat.ok()

    # 4b: shopt -q promptvars and Bash vars intact in bash.
    pv_ref = run_shell(REF_SHELLS["bash"], "shopt -q promptvars")
    pv_osh = run_shell(osh_cmds["bash"], "shopt -q promptvars")
    if pv_ref.returncode != 0:
        cat.fail(f"ref:bash shopt -q promptvars failed rc={pv_ref.returncode}")
    elif pv_osh.returncode != 0:
        cat.fail(f"bash shopt -q promptvars failed rc={pv_osh.returncode} err={dec(pv_osh.stderr)!r}")
    else:
        cat.ok()

    bash_top_vars = [
        "BASH",
        "BASH_VERSION",
        "BASH_VERSINFO",
        "BASHOPTS",
        "SHELLOPTS",
        "BASHPID",
        "BASH_SUBSHELL",
        "BASH_COMMAND",
        "BASH_ARGV0",
        "BASH_MONOSECONDS",
        "SRANDOM",
        "GROUPS",
        "BASH_LOADABLES_PATH",
        "EPOCHSECONDS",
        "EPOCHREALTIME",
    ]
    bash_fn_vars = ["FUNCNAME", "BASH_SOURCE", "BASH_LINENO"]

    ref_top = _probe_set_vars(REF_SHELLS["bash"], bash_top_vars, in_func=False)
    osh_top = _probe_set_vars(osh_cmds["bash"], bash_top_vars, in_func=False)
    for v in bash_top_vars:
        if not osh_top.get(v, False):
            cat.fail(f"bash {v} missing/unset")
        elif not ref_top.get(v, False):
            if v == "BASH_MONOSECONDS":
                # Added in Bash 5.3; ubuntu-24.04 ships Bash 5.2 as /bin/bash.
                cat.ok()
            else:
                cat.fail(f"ref:bash {v} unexpectedly unset")
        else:
            cat.ok()

    ref_fn = _probe_set_vars(REF_SHELLS["bash"], bash_fn_vars, in_func=True)
    osh_fn = _probe_set_vars(osh_cmds["bash"], bash_fn_vars, in_func=True)
    for v in bash_fn_vars:
        if not ref_fn.get(v, False):
            cat.fail(f"ref:bash {v} in func unexpectedly unset")
        elif not osh_fn.get(v, False):
            cat.fail(f"bash {v} in func missing/unset")
        else:
            cat.ok()

    # 4c: Zsh (P) + -/:-/+/:+ matrix byte-for-byte identical to /usr/bin/zsh.
    p_ref = run_shell(REF_SHELLS["zsh"], ZSH_P_MATRIX_SCRIPT)
    p_osh = run_shell(osh_cmds["zsh"], ZSH_P_MATRIX_SCRIPT)
    if p_ref.returncode != 0 or p_ref.stderr != b"":
        cat.fail(f"ref:zsh (P) matrix error: rc={p_ref.returncode} err={dec(p_ref.stderr)!r}")
    elif (p_osh.returncode, p_osh.stdout, p_osh.stderr) != (p_ref.returncode, p_ref.stdout, p_ref.stderr):
        ref_lines = dec(p_ref.stdout).splitlines()
        osh_lines = dec(p_osh.stdout).splitlines()
        diffs = []
        for idx in range(max(len(ref_lines), len(osh_lines))):
            rl = ref_lines[idx] if idx < len(ref_lines) else "<EOF>"
            ol = osh_lines[idx] if idx < len(osh_lines) else "<EOF>"
            if rl != ol:
                diffs.append(f"L{idx + 1} ref={rl!r} osh={ol!r}")
        detail = "; ".join(diffs[:4])
        if len(diffs) > 4:
            detail += f" (+{len(diffs) - 4} more lines)"
        cat.fail(
            f"zsh (P) matrix mismatch: rc={p_osh.returncode} (ref {p_ref.returncode}) err={dec(p_osh.stderr)!r} [{detail}]"
        )
    else:
        cat.ok()

    return cat


def check_syntax(osh_cmds: dict[str, list[str]]) -> CategoryResult:
    cat = CategoryResult("check5_syntax")
    cases = [
        ("dash", "cond_bracket", "[[ 1 == 1 ]]"),
        ("dash", "case_upper", 'x=abc; echo "${x^^}"'),
        ("dash", "indirect_bang", 'a=b; b=ok; echo "${!a}"'),
        ("dash", "array_lit", "a=(1 2)"),
        ("dash", "proc_subst", "cat <(echo hi)"),
        ("dash", "here_string", "cat <<< hi"),
        ("dash", "pipe_amp", "echo hi |& cat"),
        ("zsh", "indirect_bang", 'a=b; b=ok; echo "${!a}"'),
        ("bash", "zsh_flag_U", 'x=abc; echo "${(U)x}"'),
        ("dash", "zsh_flag_U", 'x=abc; echo "${(U)x}"'),
    ]
    for dialect, label, script in cases:
        r_ref = run_shell(REF_SHELLS[dialect], script)
        r_osh = run_shell(osh_cmds[dialect], script)
        if r_ref.returncode == 0:
            cat.fail(f"ref:{dialect} {label} unexpectedly succeeded")
        elif r_osh.returncode == 0:
            cat.fail(f"{dialect} {label} accepted (rc=0 out={dec(r_osh.stdout)!r})")
        else:
            cat.ok()
    return cat


def check_bash_leaks(osh_cmds: dict[str, list[str]]) -> CategoryResult:
    cat = CategoryResult("check6_bash_leaks")

    # 6a: IGNOREEOF=3 in dash must not enable ignoreeof or alter $-.
    flags_script = 'IGNOREEOF=3; printf "%s" "$-"'
    r_ref = run_shell(REF_SHELLS["dash"], flags_script)
    r_osh = run_shell(osh_cmds["dash"], flags_script)
    if r_ref.returncode != 0 or r_ref.stderr != b"":
        cat.fail(
            f"ref:dash ignoreeof_flags unexpected: rc={r_ref.returncode} out={dec(r_ref.stdout)!r} err={dec(r_ref.stderr)!r}"
        )
    elif (r_osh.returncode, r_osh.stdout, r_osh.stderr) != (
        r_ref.returncode,
        r_ref.stdout,
        r_ref.stderr,
    ):
        cat.fail(
            f"dash ignoreeof_flags: rc={r_osh.returncode} out={dec(r_osh.stdout)!r} err={dec(r_osh.stderr)!r} (ref out={dec(r_ref.stdout)!r})"
        )
    else:
        cat.ok()

    # 6b: IGNOREEOF=3 in dash must leave `set -o` ignoreeof off.
    set_o_script = "IGNOREEOF=3; set -o"
    r_ref = run_shell(REF_SHELLS["dash"], set_o_script)
    r_osh = run_shell(osh_cmds["dash"], set_o_script)
    if r_ref.returncode != 0 or not re.search(r"(?m)^ignoreeof\s+off$", dec(r_ref.stdout)):
        cat.fail(f"ref:dash ignoreeof_set_o unexpected: rc={r_ref.returncode}")
    elif (
        r_osh.returncode != 0
        or r_osh.stderr != b""
        or not re.search(r"(?m)^ignoreeof\s+off$", dec(r_osh.stdout))
    ):
        cat.fail(
            f"dash ignoreeof_set_o: rc={r_osh.returncode} err={dec(r_osh.stderr)!r}"
        )
    else:
        cat.ok()

    # 6c: `set -o ignoreeof` in dash must not overwrite IGNOREEOF=keep.
    keep_script = 'IGNOREEOF=keep; set -o ignoreeof 2>/dev/null; printf "%s" "$IGNOREEOF"'
    r_ref = run_shell(REF_SHELLS["dash"], keep_script)
    r_osh = run_shell(osh_cmds["dash"], keep_script)
    if r_ref.returncode != 0 or r_ref.stdout != b"keep" or r_ref.stderr != b"":
        cat.fail(
            f"ref:dash ignoreeof_keep unexpected: rc={r_ref.returncode} out={dec(r_ref.stdout)!r} err={dec(r_ref.stderr)!r}"
        )
    elif r_osh.returncode != 0 or r_osh.stdout != b"keep" or r_osh.stderr != b"":
        cat.fail(
            f"dash ignoreeof_keep: rc={r_osh.returncode} out={dec(r_osh.stdout)!r} err={dec(r_osh.stderr)!r}"
        )
    else:
        cat.ok()

    # 6d: BASH_REMATCH stays unset in dash.
    rematch_script = 'printf "%s" "${BASH_REMATCH-UNSET}"'
    r_ref = run_shell(REF_SHELLS["dash"], rematch_script)
    r_osh = run_shell(osh_cmds["dash"], rematch_script)
    if r_ref.returncode != 0 or r_ref.stdout != b"UNSET" or r_ref.stderr != b"":
        cat.fail(
            f"ref:dash bash_rematch unexpected: rc={r_ref.returncode} out={dec(r_ref.stdout)!r} err={dec(r_ref.stderr)!r}"
        )
    elif r_osh.returncode != 0 or r_osh.stdout != b"UNSET" or r_osh.stderr != b"":
        cat.fail(
            f"dash bash_rematch: rc={r_osh.returncode} out={dec(r_osh.stdout)!r} err={dec(r_osh.stderr)!r}"
        )
    else:
        cat.ok()

    return cat


def parse_args(argv: list[str]) -> argparse.Namespace:
    ap = argparse.ArgumentParser(
        description="Differential cross-dialect isolation harness for osh against /usr/bin/{zsh,bash,dash}."
    )
    ap.add_argument("--osh", required=True, help="Path to osh binary under test")
    ap.add_argument(
        "--edition",
        choices=("blood", "rust"),
        default="blood",
        help="Target osh edition (default: blood)",
    )
    return ap.parse_args(argv)


def main(argv: list[str]) -> int:
    args = parse_args(argv)
    osh_bin = Path(args.osh).resolve()
    if not osh_bin.is_file() or not os.access(osh_bin, os.X_OK):
        print(f"error: --osh is not an executable file: {args.osh}", file=sys.stderr)
        return 2
    for dialect, prefix in REF_SHELLS.items():
        ref_path = Path(prefix[0])
        if not ref_path.is_file() or not os.access(ref_path, os.X_OK):
            print(f"error: missing reference shell for {dialect}: {ref_path}", file=sys.stderr)
            return 2

    with tempfile.TemporaryDirectory(prefix="osh-dialect-iso-") as td:
        td_path = Path(td)
        for name in ("zsh", "bash", "dash"):
            (td_path / name).symlink_to(osh_bin)
        osh_cmds = {
            "zsh": [str(td_path / "zsh"), "-f"],
            "bash": [str(td_path / "bash"), "--norc", "--noprofile"],
            "dash": [str(td_path / "dash")],
        }

        results = [
            check_mutability(osh_cmds),
            check_env_poison(osh_cmds),
            check_builtins(osh_cmds),
            check_special_vars_and_p_matrix(osh_cmds),
            check_syntax(osh_cmds),
            check_bash_leaks(osh_cmds),
        ]

    print(f"Dialect Isolation Differential Summary (edition={args.edition}, osh={osh_bin})")
    total_pass = 0
    total_fail = 0
    for r in results:
        assert r.failures is not None
        nf = len(r.failures)
        total_pass += r.passed
        total_fail += nf
        status = "PASS" if nf == 0 else "FAIL"
        print(f"  [{status}] {r.name}: {r.passed} passed, {nf} failed")
        for detail in r.failures:
            print(f"    - {detail}")

    print(f"Total: {total_pass} passed, {total_fail} failed")
    return 0 if total_fail == 0 else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
