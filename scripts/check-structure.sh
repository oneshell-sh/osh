#!/usr/bin/env bash
set -euo pipefail

ROOT="${1:-.}"
MAX_LOC="${OSH_MAX_LOC:-750}"
status=0

# 1. Verify zero `unsafe` tokens outside the two audited unsafe boundary crates (`osh-sys`, `osh-jit-forge`).
if rg -n '\bunsafe\b' "$ROOT/crates" \
    --glob '*.rs' \
    --glob '!**/osh-sys/**' \
    --glob '!**/osh-jit-forge/**'; then
    echo "FAIL: unsafe code found outside osh-sys and osh-jit-forge" >&2
    status=1
fi

# 2. Verify every crate outside `osh-sys` and `osh-jit-forge` declares `#![forbid(unsafe_code)]`.
while IFS= read -r lib_rs; do
    case "$lib_rs" in
        */osh-sys/src/lib.rs|*/osh-jit-forge/src/lib.rs) continue ;;
    esac
    if ! rg -q '^#!\[forbid\(unsafe_code\)\]' "$lib_rs"; then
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

if (( status == 0 )); then
    echo "OK: structural gates passed (unsafe boundaries + <= ${MAX_LOC} LOC cap)"
fi
exit "$status"
