#!/usr/bin/env bash
set -euo pipefail

ROOT="${1:-.}"
MAX_LOC="${OSH_MAX_LOC:-750}"
status=0

# 1. Verify zero `unsafe` tokens outside the two audited unsafe boundary crates (`osh-sys`, `osh-jit-forge`).
if find "$ROOT/crates" -name '*.rs' ! -path '*/osh-sys/*' ! -path '*/osh-jit-forge/*' -print0 \
    | xargs -0 grep -En '\bunsafe\b'; then
    echo "FAIL: unsafe code found outside osh-sys and osh-jit-forge" >&2
    status=1
fi

# 2. Verify every crate outside `osh-sys` and `osh-jit-forge` declares `#![forbid(unsafe_code)]`.
while IFS= read -r lib_rs; do
    case "$lib_rs" in
        */osh-sys/src/lib.rs|*/osh-jit-forge/src/lib.rs) continue ;;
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

for path in candidates:
    if any(part == "tests" for part in path.parts) or "test" in path.name:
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

if (( status == 0 )); then
    echo "OK: structural gates passed (unsafe boundaries + <= ${MAX_LOC} LOC cap + zero production .unwrap())"
fi
exit "$status"
