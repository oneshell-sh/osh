#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

CARGO_BIN="${CARGO_BIN:-rust-forge}"

run_tla() {
    command -v everystate >/dev/null 2>&1 || {
        echo "error: everystate not found on PATH" >&2
        exit 1
    }
    echo "==> Checking TLA+ specs with everystate"
    everystate docs/tla/HistFileSync.tla
    everystate docs/tla/FgJobControl.tla
    everystate docs/tla/OsrDeoptBridge.tla
    everystate docs/tla/ZleFdWatchFairness.tla
    everystate docs/tla/PipeAboveStdio.tla
    everystate docs/tla/FdTableLifecycle.tla

    echo "==> Checking TLA+ negative-control mutants (each must exit 12)"
    local count=0
    for cfg in docs/tla/mutants/*.cfg; do
        spec_base="$(basename "$cfg" | cut -d_ -f1)"
        spec="docs/tla/${spec_base}.tla"
        set +e
        out="$(everystate -config "$cfg" "$spec" 2>&1)"
        rc=$?
        set -e
        if [ "$rc" -ne 12 ]; then
            echo "error: mutant $cfg exited $rc instead of 12 (invariant violation)" >&2
            echo "$out" >&2
            exit 1
        fi
        echo "  [OK] $cfg failed as expected (exit 12)"
        count=$((count + 1))
    done
    echo "==> Verified $count negative-control mutant(s)"
}

run_conform() {
    command -v everystate >/dev/null 2>&1 || {
        echo "error: everystate not found on PATH" >&2
        exit 1
    }
    echo "==> Checking real Rust traces against TLA+ specs via everystate conform"
    OSH_REQUIRE_EVERYSTATE=1 setsid -w "$CARGO_BIN" nextest run \
        -p osh \
        --test tla_conformance \
        --locked </dev/null
}

mode="${1:---all}"
case "$mode" in
    --tla)
        run_tla
        ;;
    --conform)
        run_conform
        ;;
    --all)
        run_tla
        run_conform
        ;;
    *)
        echo "usage: $0 [--all|--tla|--conform]" >&2
        exit 2
        ;;
esac
