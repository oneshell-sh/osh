#!/usr/bin/env bash
set -euo pipefail

ROOT="${1:-.}"
MAX_LOC="${OSH_MAX_LOC:-750}"
status=0

# 1. Verify zero `unsafe` tokens outside the two audited unsafe boundary crates (`osh-sys`, `osh-jit`).
if find "$ROOT/crates" -name '*.rs' ! -path '*/osh-sys/*' ! -path '*/osh-jit/*' -print0 \
    | xargs -0 grep -En '\bunsafe\b'; then
    echo "FAIL: unsafe code found outside osh-sys and osh-jit" >&2
    status=1
fi

# 2. Verify every crate outside `osh-sys` and `osh-jit` declares `#![forbid(unsafe_code)]`.
while IFS= read -r lib_rs; do
    case "$lib_rs" in
        */osh-sys/src/lib.rs|*/osh-jit/src/lib.rs) continue ;;
    esac
    if ! grep -qE '^#!\[forbid\(unsafe_code\)\]' "$lib_rs"; then
        echo "FAIL: missing #![forbid(unsafe_code)] in $lib_rs" >&2
        status=1
    fi
done < <(find "$ROOT/crates" -path '*/src/lib.rs' | sort)

# 3. Verify every `.rs` source file stays within MAX_LOC lines.
while IFS= read -r rs_file; do
    lines=$(wc -l < "$rs_file")
    if (( lines > MAX_LOC )); then
        echo "FAIL: $rs_file has $lines lines (cap: $MAX_LOC)" >&2
        status=1
    fi
done < <(find "$ROOT/crates" -name '*.rs' | sort)

# 4. Verify zero `.unwrap(` calls in non-test production source code across `crates/*/src/**/*.rs`
#    and `crates/*/build.rs`.
if ! python3 - "$ROOT" <<'PY'
import pathlib
import re
import sys

root = pathlib.Path(sys.argv[1]) / "crates"
cfg_test_re = re.compile(
    r"^\s*#\[cfg\(\s*(?:test|all\([^)]*\btest\b[^)]*\)|any\(\s*test\b[^)]*\))\s*\)\]\s*$"
)
attr_re = re.compile(r"^\s*#\[")
unwrap_re = re.compile(r"\.unwrap\s*\(")
char_lit_re = re.compile(r"^'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]+\}|.)|[^'\\])'")


def sanitize_line(line: str, state: dict) -> str:
    """Strip Rust comments, string literals, raw strings, and char literals from one line."""
    out = []
    i = 0
    n = len(line)
    while i < n:
        if state["block_comment"] > 0:
            if line.startswith("/*", i):
                state["block_comment"] += 1
                i += 2
            elif line.startswith("*/", i):
                state["block_comment"] -= 1
                i += 2
            else:
                i += 1
            continue

        if state["raw_hashes"] is not None:
            end_tok = '"' + "#" * state["raw_hashes"]
            if line.startswith(end_tok, i):
                state["raw_hashes"] = None
                i += len(end_tok)
            else:
                i += 1
            continue

        if state["in_string"]:
            ch = line[i]
            if ch == "\\":
                i += 2
            elif ch == '"':
                state["in_string"] = False
                i += 1
            else:
                i += 1
            continue

        if line.startswith("//", i):
            break
        if line.startswith("/*", i):
            state["block_comment"] = 1
            i += 2
            continue

        # Raw string: r#"..."#, br#"..."#, cr#"..."#
        raw_start = i
        if line[i] in ("b", "c") and i + 1 < n and line[i + 1] == "r":
            raw_start = i + 1
        if line[raw_start] == "r":
            prev_ok = i == 0 or not (line[i - 1].isalnum() or line[i - 1] == "_")
            if prev_ok:
                j = raw_start + 1
                while j < n and line[j] == "#":
                    j += 1
                if j < n and line[j] == '"':
                    state["raw_hashes"] = j - (raw_start + 1)
                    i = j + 1
                    continue

        if line[i] == '"':
            state["in_string"] = True
            i += 1
            continue

        if line[i] == "'":
            m = char_lit_re.match(line[i:])
            if m:
                i += m.end()
                continue

        out.append(line[i])
        i += 1
    return "".join(out)


candidates = sorted(
    list(root.glob("*/src/**/*.rs")) + list(root.glob("*/build.rs"))
)
violations = []

def is_test_rs(path: pathlib.Path) -> bool:
    return (
        any(part == "tests" for part in path.parts)
        or path.name == "tests.rs"
        or path.name.startswith("tests_")
        or path.name.endswith("_tests.rs")
    )


for path in candidates:
    if is_test_rs(path):
        continue
    state = {"block_comment": 0, "in_string": False, "raw_hashes": None}
    pending_test_item = False
    test_brace_depth = 0
    for lineno, raw_line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        code = sanitize_line(raw_line, state)
        stripped = code.strip()
        if test_brace_depth > 0:
            test_brace_depth += code.count("{") - code.count("}")
            if test_brace_depth <= 0:
                test_brace_depth = 0
            continue
        if cfg_test_re.match(code):
            pending_test_item = True
            continue
        if pending_test_item:
            if not stripped or attr_re.match(code):
                continue
            opens = code.count("{")
            closes = code.count("}")
            if opens > 0:
                test_brace_depth = max(0, opens - closes)
                pending_test_item = False
                continue
            if ";" in code:
                pending_test_item = False
                continue
            continue
        if unwrap_re.search(code):
            violations.append(f"{path}:{lineno}: {raw_line.rstrip()}")

if violations:
    for v in violations:
        print(v)
    print(
        f"FAIL: found {len(violations)} production .unwrap() call(s) (use ? or .expect(...))",
        file=sys.stderr,
    )
    sys.exit(1)
PY
then
    status=1
fi

# 5. Verify `osh-builtins` imports only allowed seam symbols from `osh-vm`.
if ! python3 - "$ROOT" <<'PY'
import pathlib
import re
import sys

root = pathlib.Path(sys.argv[1]) / "crates" / "osh-builtins" / "src"
ALLOWED = {
    "BuiltinDispatcher",
    "BuiltinHandler",
    "BuiltinLookup",
    "BuiltinServices",
    "ControlFlow",
    "EvalHost",
    "NoopEvalHost",
    "VmError",
}

def strip_comments_and_strings(text: str) -> str:
    out = []
    i = 0
    n = len(text)
    while i < n:
        if text.startswith("//", i):
            nl = text.find("\n", i)
            if nl == -1:
                break
            out.append("\n")
            i = nl + 1
            continue
        if text.startswith("/*", i):
            depth = 1
            i += 2
            while i < n and depth > 0:
                if text.startswith("/*", i):
                    depth += 1
                    i += 2
                elif text.startswith("*/", i):
                    depth -= 1
                    i += 2
                else:
                    if text[i] == "\n":
                        out.append("\n")
                    i += 1
            continue
        ch = text[i]
        if ch in ('"',):
            i += 1
            while i < n:
                if text[i] == "\\":
                    i += 2
                elif text[i] == '"':
                    i += 1
                    break
                else:
                    if text[i] == "\n":
                        out.append("\n")
                    i += 1
            out.append('""')
            continue
        if ch in ("b", "c", "r") and text[i:i+2] in ('r"', 'r#') or (ch in ("b", "c") and i + 1 < n and text[i+1] == "r"):
            raw_start = i + 1 if ch in ("b", "c") else i
            j = raw_start + 1
            hashes = 0
            while j < n and text[j] == "#":
                hashes += 1
                j += 1
            if j < n and text[j] == '"':
                end_tok = '"' + "#" * hashes
                end_idx = text.find(end_tok, j + 1)
                if end_idx == -1:
                    break
                out.append("\n" * text[i:end_idx + len(end_tok)].count("\n"))
                out.append('""')
                i = end_idx + len(end_tok)
                continue
        out.append(ch)
        i += 1
    return "".join(out)

use_group_re = re.compile(r"\buse\s+osh_vm::\{([^}]*)\}", re.S)
inline_re = re.compile(r"\bosh_vm::([A-Za-z_][A-Za-z0-9_]*)")
violations = []

for path in sorted(root.rglob("*.rs")):
    cleaned = strip_comments_and_strings(path.read_text(encoding="utf-8"))
    for m in use_group_re.finditer(cleaned):
        body = m.group(1)
        if "::" in body or "{" in body or "*" in body:
            violations.append(f"{path}: nested/glob osh_vm use group: {{{body.strip()}}}")
            continue
        for item in body.split(","):
            tok = item.strip()
            if not tok:
                continue
            ident = tok.split(" as ", 1)[0].strip()
            if ident not in ALLOWED:
                violations.append(f"{path}: disallowed osh_vm import '{ident}'")
    for m in inline_re.finditer(cleaned):
        ident = m.group(1)
        if ident not in ALLOWED:
            violations.append(f"{path}: disallowed osh_vm reference 'osh_vm::{ident}'")

if violations:
    for v in violations:
        print(v, file=sys.stderr)
    print(
        f"FAIL: found {len(violations)} non-seam osh-builtins -> osh-vm reference(s)",
        file=sys.stderr,
    )
    sys.exit(1)
PY
then
    status=1
fi

# 6. Verify no `.rs` file or Rust symbol (`fn`/`mod`/`struct`/`enum`) uses process/tool/wave naming.
if ! python3 - "$ROOT" <<'PY'
import pathlib
import re
import sys

root = pathlib.Path(sys.argv[1]) / "crates"
file_bad_re = re.compile(
    r"(?:^|_)(?:wave[0-9]+|codex|claude|gemini|challenger|audit_wave[0-9]*|w[0-9]+[a-z]?|p[0-9]+[a-z]|phase[0-9]+)(?:$|_)",
    re.I,
)
sym_def_re = re.compile(
    r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:const\s+)?(?:unsafe\s+)?(?:fn|mod|struct|enum)\s+([A-Za-z_][A-Za-z0-9_]*)"
)
sym_bad_re = re.compile(
    r"(?:^|_)(?:wave[0-9]+|codex|claude|gemini|challenger|audit_wave[0-9]*|w[0-9]+[a-z]?|finding[0-9]*|p[0-9]+_[0-9]+|high[0-9]+|medium[0-9]+|low[0-9]+)(?:$|_)",
    re.I,
)

violations = []
for path in sorted(root.rglob("*.rs")):
    if file_bad_re.search(path.stem):
        violations.append(
            f"FAIL: process/tool-named file: {path} "
            "(name by subsystem/behavior, e.g. exec_and_bg_parity.rs instead of codex_wave20_regressions.rs)"
        )
    for lineno, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        m = sym_def_re.match(line)
        if m and sym_bad_re.search(m.group(1)):
            ident = m.group(1)
            violations.append(
                f"FAIL: process/tool-named symbol '{ident}' in {path}:{lineno} "
                "(name by behavior under test, e.g. argv0_gated_on_zsh instead of wave20_high5_argv0)"
            )

if violations:
    for v in violations:
        print(v, file=sys.stderr)
    sys.exit(1)
PY
then
    status=1
fi

# 7. Verify shared conformance/ manifest matches file digests.
if ! python3 "$ROOT/conformance/sync.py" --check; then
    status=1
fi

# 8. Enforce audited waitpid/wait_pid allowlist outside osh-sys (non-test production code).
# 9. Ratchet raw `dialect ==/!= DialectId::` checks in non-test production code (incl. test_expr.rs & file_test.rs).
# 10. Ratchet non-test `#[path = ...]` directives and overflow-named production files.
# 11. Enforce `osh-vm`/`osh` zero `#[path = ...]`, `osh-vm` `osh_jit` confinement, DAG purity (incl. grouped & super:: imports), and proc-op allowlist.
MAX_RAW_DIALECT_CHECKS="${OSH_MAX_RAW_DIALECT_CHECKS:-194}"
MAX_PATH_ATTRS="${OSH_MAX_PATH_ATTRS:-10}"
if ! python3 - "$ROOT" "$MAX_RAW_DIALECT_CHECKS" "$MAX_PATH_ATTRS" <<'PY'
import pathlib
import re
import sys

root = pathlib.Path(sys.argv[1]) / "crates"
max_dialect_checks = int(sys.argv[2])
max_path_attrs = int(sys.argv[3])

ALLOWED_WAITPID_FILES = {
    "crates/osh-builtins/src/modules/bash_jobs.rs",
    "crates/osh-builtins/src/modules/zpty_reap.rs",
    "crates/osh-builtins/src/modules/zsh_misc.rs",
    "crates/osh-builtins/src/system/jobs.rs",
    "crates/osh-builtins/src/system/wait.rs",
    "crates/osh-state/src/proc/job_ops.rs",
    "crates/osh-vm/src/redir/frame.rs",
    "crates/osh-vm/src/vm/jobs.rs",
    "crates/osh-vm/src/vm/traps.rs",
    "crates/osh/src/agent/agent_mcp/reactor.rs",
    "crates/osh/src/agent/agent_mcp/worker_bg.rs",
}

ALLOWED_OVERFLOW_FILES = {
    "crates/osh-builtins/src/bash_ext.rs",
    "crates/osh-builtins/src/modules/sys_extra.rs",
    "crates/osh-jit/src/lower_ext.rs",
    "crates/osh-jit/src/osr/analyze_helpers.rs",
}

ALLOWED_VM_JIT_FILES = {
    "crates/osh-vm/src/osr.rs",
    "crates/osh-vm/src/vm.rs",
    "crates/osh-vm/src/vm/trace.rs",
}

ALLOWED_VM_PROC_FILES = {
    "crates/osh-vm/src/builtin_services.rs",
    "crates/osh-vm/src/redir.rs",
    "crates/osh-vm/src/redir/frame.rs",
    "crates/osh-vm/src/redir/multios.rs",
    "crates/osh-vm/src/vm/cmd_subst_fast.rs",
    "crates/osh-vm/src/vm/coproc.rs",
    "crates/osh-vm/src/vm/exec.rs",
    "crates/osh-vm/src/vm/external.rs",
    "crates/osh-vm/src/vm/jobs.rs",
    "crates/osh-vm/src/vm/pipeline.rs",
    "crates/osh-vm/src/vm/pipeline_fast.rs",
    "crates/osh-vm/src/vm/step/exec_builtin.rs",
    "crates/osh-vm/src/vm/step/nullcmd.rs",
    "crates/osh-vm/src/vm/traps.rs",
}

cfg_test_re = re.compile(
    r"^\s*#\[cfg\(\s*(?:test|all\([^)]*\btest\b[^)]*\)|any\(\s*test\b[^)]*\))\s*\)\]\s*$"
)
attr_re = re.compile(r"^\s*#\[")
char_lit_re = re.compile(r"^'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]+\}|.)|[^'\\])'")
dialect_re = re.compile(r"\bdialect\s*[!=]=\s*DialectId::")
waitpid_re = re.compile(r"\bwait_?pid\b")
path_attr_re = re.compile(r"#\s*\[\s*path\s*=")
overflow_re = re.compile(r"_(?:slow|cold|compat|helpers|ext|extra|more|part\d*)\.rs$")
vm_jit_re = re.compile(r"\bosh_jit\b")
vm_proc_re = re.compile(
    r"\b(?:wait_?pid|fork_subshell|fork_raw|spawn_external\w*|spawn_multio\w*|exec_replace|kill_process|kill_pgid)\b"
)
use_group_path_re = re.compile(r"\buse\s+(?:crate|super)(?:::(?:super|self))*::\{([^}]*)\}", re.S)
rel_or_crate_path_re = re.compile(r"\b(?:crate|super)(?:::(?:super|self))*::([A-Za-z_][A-Za-z0-9_]*(?:::[A-Za-z_][A-Za-z0-9_]*)?)")


def is_test_rs(path: pathlib.Path) -> bool:
    return (
        any(part == "tests" for part in path.parts)
        or path.name == "tests.rs"
        or path.name.startswith("tests_")
        or path.name.endswith("_tests.rs")
    )


def vm_domain_forbidden(rel: str):
    if rel == "crates/osh-vm/src/arith.rs" or rel.startswith("crates/osh-vm/src/arith/"):
        return ("arith", {"bytecode", "osr", "redir", "cond"})
    if rel == "crates/osh-vm/src/cond.rs" or rel.startswith("crates/osh-vm/src/cond/"):
        return ("cond", {"bytecode", "osr", "redir"})
    if rel == "crates/osh-vm/src/expand.rs" or rel.startswith("crates/osh-vm/src/expand/"):
        return ("expand", {"bytecode", "osr", "redir"})
    if rel == "crates/osh-vm/src/bytecode.rs" or rel.startswith("crates/osh-vm/src/bytecode/"):
        return ("bytecode", {"arith", "cond", "expand", "redir", "vm::step"})
    return None


def sanitize_line(line: str, state: dict) -> str:
    out = []
    i = 0
    n = len(line)
    while i < n:
        if state["block_comment"] > 0:
            if line.startswith("/*", i):
                state["block_comment"] += 1
                i += 2
            elif line.startswith("*/", i):
                state["block_comment"] -= 1
                i += 2
            else:
                i += 1
            continue
        if state["raw_hashes"] is not None:
            end_tok = '"' + "#" * state["raw_hashes"]
            if line.startswith(end_tok, i):
                state["raw_hashes"] = None
                i += len(end_tok)
            else:
                i += 1
            continue
        if state["in_string"]:
            if line[i] == "\\":
                i += 2
            elif line[i] == '"':
                state["in_string"] = False
                i += 1
            else:
                i += 1
            continue
        if line.startswith("//", i):
            break
        if line.startswith("/*", i):
            state["block_comment"] = 1
            i += 2
            continue
        raw_start = i + 1 if line[i] in ("b", "c") and i + 1 < n and line[i + 1] == "r" else i
        if line[raw_start] == "r" and (i == 0 or not (line[i - 1].isalnum() or line[i - 1] == "_")):
            j = raw_start + 1
            while j < n and line[j] == "#":
                j += 1
            if j < n and line[j] == '"':
                state["raw_hashes"] = j - (raw_start + 1)
                i = j + 1
                continue
        if line[i] == '"':
            state["in_string"] = True
            i += 1
            continue
        if line[i] == "'":
            m = char_lit_re.match(line[i:])
            if m:
                i += m.end()
                continue
        out.append(line[i])
        i += 1
    return "".join(out)


dialect_hits = 0
path_attr_hits = 0
waitpid_files = set()
overflow_files = set()
vm_proc_files = set()
vm_violations = []
repo_root = root.parent
vm_src_root = root / "osh-vm" / "src"
osh_src_root = root / "osh" / "src"

for path in sorted(root.glob("*/src/**/*.rs")):
    if is_test_rs(path):
        continue
    rel = str(path.relative_to(repo_root))
    in_vm = vm_src_root in path.parents
    in_osh = osh_src_root in path.parents
    if overflow_re.search(path.name):
        overflow_files.add(rel)
    state = {"block_comment": 0, "in_string": False, "raw_hashes": None}
    pending_test = False
    depth = 0
    sanitized_lines = []
    for lineno, raw in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        code = sanitize_line(raw, state)
        stripped = code.strip()
        if depth > 0:
            depth += code.count("{") - code.count("}")
            if depth <= 0:
                depth = 0
            continue
        if cfg_test_re.match(code):
            pending_test = True
            continue
        if pending_test:
            if not stripped or attr_re.match(code):
                continue
            opens, closes = code.count("{"), code.count("}")
            if opens > 0:
                depth = max(0, opens - closes)
                pending_test = False
                continue
            if ";" in code:
                pending_test = False
                continue
            continue
        sanitized_lines.append((lineno, code))
        dialect_hits += len(dialect_re.findall(code))
        if path_attr_re.search(code):
            path_attr_hits += 1
            if in_vm or in_osh:
                vm_violations.append(f"FAIL: Gate 11a #[path = ...] forbidden in osh-vm/osh: {rel}:{lineno}")
        if "osh-sys" not in path.parts and waitpid_re.search(code):
            waitpid_files.add(rel)
        if in_vm:
            if (
                vm_jit_re.search(code)
                and rel not in ALLOWED_VM_JIT_FILES
                and not rel.startswith("crates/osh-vm/src/osr/")
            ):
                vm_violations.append(f"FAIL: Gate 11b unauthorized osh_jit ref: {rel}:{lineno}")
            if vm_proc_re.search(code):
                vm_proc_files.add(rel)
    if in_vm:
        dom_info = vm_domain_forbidden(rel)
        if dom_info is not None:
            dom_name, forbidden = dom_info
            full_code = "\n".join(c for _, c in sanitized_lines)
            for m in rel_or_crate_path_re.finditer(full_code):
                target = m.group(1)
                head = target.split("::", 1)[0]
                if head in forbidden or target in forbidden:
                    vm_violations.append(
                        f"FAIL: Gate 11c {dom_name} forbidden edge '{m.group(0)}' in {rel}"
                    )
            for m in use_group_path_re.finditer(full_code):
                for item in m.group(1).split(","):
                    tok = item.split(" as ", 1)[0].strip()
                    if not tok:
                        continue
                    head = tok.split("::", 1)[0].strip()
                    pair = "::".join(p.strip() for p in tok.split("::")[:2])
                    if head in forbidden or pair in forbidden:
                        vm_violations.append(
                            f"FAIL: Gate 11c {dom_name} forbidden grouped import '{tok}' in {rel}"
                        )

failed = False
unexpected = sorted(waitpid_files - ALLOWED_WAITPID_FILES)
stale = sorted(ALLOWED_WAITPID_FILES - waitpid_files)
if unexpected:
    for f in unexpected:
        print(f"FAIL: unauthorized waitpid/wait_pid usage outside osh-sys: {f}", file=sys.stderr)
    failed = True
if stale:
    for f in stale:
        print(f"FAIL: stale ALLOWED_WAITPID_FILES entry (remove it): {f}", file=sys.stderr)
    failed = True
if dialect_hits > max_dialect_checks:
    print(
        f"FAIL: raw `dialect ==/!= DialectId::` count {dialect_hits} exceeds ratchet {max_dialect_checks} "
        "(use DialectCaps or EvalPolicy instead)",
        file=sys.stderr,
    )
    failed = True
if path_attr_hits > max_path_attrs:
    print(
        f"FAIL: production #[path = ...] count {path_attr_hits} exceeds ratchet {max_path_attrs} "
        "(use normal module directory layout instead)",
        file=sys.stderr,
    )
    failed = True
unexpected_overflow = sorted(overflow_files - ALLOWED_OVERFLOW_FILES)
stale_overflow = sorted(ALLOWED_OVERFLOW_FILES - overflow_files)
if unexpected_overflow:
    for f in unexpected_overflow:
        print(f"FAIL: new overflow-named file (name by domain): {f}", file=sys.stderr)
    failed = True
if stale_overflow:
    for f in stale_overflow:
        print(f"FAIL: stale ALLOWED_OVERFLOW_FILES entry (remove it): {f}", file=sys.stderr)
    failed = True
if vm_violations:
    for v in vm_violations:
        print(v, file=sys.stderr)
    failed = True
unexpected_vm_proc = sorted(vm_proc_files - ALLOWED_VM_PROC_FILES)
stale_vm_proc = sorted(ALLOWED_VM_PROC_FILES - vm_proc_files)
if unexpected_vm_proc:
    for f in unexpected_vm_proc:
        print(f"FAIL: Gate 11d unauthorized osh-vm process op: {f}", file=sys.stderr)
    failed = True
if stale_vm_proc:
    for f in stale_vm_proc:
        print(f"FAIL: Gate 11d stale ALLOWED_VM_PROC_FILES entry (remove it): {f}", file=sys.stderr)
    failed = True
if failed:
    sys.exit(1)
PY
then
    status=1
fi

if (( status == 0 )); then
    echo "OK: structural gates passed (unsafe boundaries + <= ${MAX_LOC} LOC cap + zero production .unwrap() + osh-builtins->osh-vm seam + domain file & symbol naming + conformance manifest gate + waitpid allowlist + raw dialect ratchet <= ${MAX_RAW_DIALECT_CHECKS} + path-attr ratchet <= ${MAX_PATH_ATTRS} & overflow allowlist + osh-vm internal DAG)"
fi
exit "$status"
