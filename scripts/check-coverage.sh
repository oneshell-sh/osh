#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

BASELINE="$ROOT/scripts/coverage-baseline.json"
REPORT_ONLY=0
WRITE_BASELINE=0
JSON_OUT=""
LCOV_OUT=""
SELF_CHECK=0

usage() {
    cat <<'EOF'
Usage: scripts/check-coverage.sh [options]

Measure Rust workspace line/function/region coverage using LLVM source-based
coverage (`-C instrument-coverage` + `llvm-profdata` + `llvm-cov`) and gate
against a committed baseline JSON file.

Options:
  --baseline <path>   Baseline JSON path (default: scripts/coverage-baseline.json)
  --report-only       Measure and report without failing on baseline regressions
  --write-baseline    Write/update baseline JSON from measured results
  --json-out <path>   Write structured JSON summary to <path>
  --lcov <path>       Export LCOV report to <path>
  --self-check        Run offline positive/negative controls and exit
  -h, --help          Show this help text
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --baseline)
            [[ $# -ge 2 ]] || { echo "error: --baseline requires a path" >&2; exit 2; }
            BASELINE="$2"
            shift 2
            ;;
        --report-only)
            REPORT_ONLY=1
            shift
            ;;
        --write-baseline)
            WRITE_BASELINE=1
            shift
            ;;
        --json-out)
            [[ $# -ge 2 ]] || { echo "error: --json-out requires a path" >&2; exit 2; }
            JSON_OUT="$2"
            shift 2
            ;;
        --lcov)
            [[ $# -ge 2 ]] || { echo "error: --lcov requires a path" >&2; exit 2; }
            LCOV_OUT="$2"
            shift 2
            ;;
        --self-check)
            SELF_CHECK=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "error: unknown option: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

run_py_tool() {
    python3 - "$@" <<'PY'
import json
import os
import sys
from pathlib import Path

EXPECTED_CRATES = [
    "osh",
    "osh-builtins",
    "osh-core",
    "osh-hir",
    "osh-jit",
    "osh-parse",
    "osh-pattern",
    "osh-state",
    "osh-sys",
    "osh-vm",
    "osh-zle",
]


def pct(covered: int, count: int) -> float:
    return round((100.0 * covered / count), 2) if count > 0 else 0.0


def aggregate_llvm_cov(llvm_cov_path: Path, repo_root: Path) -> dict:
    raw = json.loads(llvm_cov_path.read_text(encoding="utf-8"))
    data_list = raw.get("data") or []
    if not data_list:
        raise ValueError("llvm-cov JSON contains no data entries")
    files = data_list[0].get("files") or []
    root_resolved = repo_root.resolve()
    crates_prefix = str(root_resolved / "crates") + os.sep

    buckets = {
        c: {
            "lines": [0, 0],
            "functions": [0, 0],
            "regions": [0, 0],
        }
        for c in EXPECTED_CRATES
    }
    seen_crates = set()

    for entry in files:
        filename = entry.get("filename", "")
        if not filename:
            continue
        p = Path(filename)
        try:
            resolved = str(p.resolve())
        except OSError:
            resolved = filename
        if not resolved.startswith(crates_prefix):
            continue
        rel = resolved[len(crates_prefix):]
        parts = rel.split(os.sep)
        if len(parts) < 3 or parts[1] != "src":
            continue
        if "tests" in parts:
            continue
        crate = parts[0]
        if crate not in buckets:
            buckets[crate] = {
                "lines": [0, 0],
                "functions": [0, 0],
                "regions": [0, 0],
            }
        seen_crates.add(crate)
        summary = entry.get("summary") or {}
        for metric in ("lines", "functions", "regions"):
            m = summary.get(metric) or {}
            buckets[crate][metric][0] += int(m.get("covered", 0))
            buckets[crate][metric][1] += int(m.get("count", 0))

    ws = {"lines": [0, 0], "functions": [0, 0], "regions": [0, 0]}
    crates_out = {}
    for crate in sorted(buckets):
        if crate not in seen_crates:
            continue
        entry_out = {}
        for metric in ("lines", "functions", "regions"):
            cov, cnt = buckets[crate][metric]
            ws[metric][0] += cov
            ws[metric][1] += cnt
            entry_out[metric] = {
                "covered": cov,
                "count": cnt,
                "percent": pct(cov, cnt),
            }
        crates_out[crate] = entry_out

    workspace_out = {
        metric: {
            "covered": ws[metric][0],
            "count": ws[metric][1],
            "percent": pct(ws[metric][0], ws[metric][1]),
        }
        for metric in ("lines", "functions", "regions")
    }

    return {
        "schema": "osh-rust-coverage-v1",
        "workspace": workspace_out,
        "crates": crates_out,
    }


def floor_with_margin(value: float, margin: float) -> float:
    return max(0.0, round(value - margin, 1))


def build_baseline(summary: dict) -> dict:
    ws = summary["workspace"]
    crates = {}
    for crate, metrics in sorted(summary["crates"].items()):
        crates[crate] = {
            "min_line_pct": floor_with_margin(metrics["lines"]["percent"], 2.0),
            "min_function_pct": floor_with_margin(metrics["functions"]["percent"], 2.0),
            "min_region_pct": floor_with_margin(metrics["regions"]["percent"], 2.0),
        }
    return {
        "schema": "osh-rust-coverage-baseline-v1",
        "margins": {"workspace_pct": 1.0, "crate_pct": 2.0},
        "workspace": {
            "min_line_pct": floor_with_margin(ws["lines"]["percent"], 1.0),
            "min_function_pct": floor_with_margin(ws["functions"]["percent"], 1.0),
            "min_region_pct": floor_with_margin(ws["regions"]["percent"], 1.0),
        },
        "crates": crates,
    }


def evaluate(summary: dict, baseline: dict) -> list[str]:
    errors = []
    ws = summary.get("workspace") or {}
    ws_lines = (ws.get("lines") or {}).get("count", 0)
    if ws_lines <= 0:
        errors.append("zero instrumented lines recorded in workspace")
        return errors

    ws_base = baseline.get("workspace") or {}
    metric_keys = [
        ("lines", "min_line_pct", "line"),
        ("functions", "min_function_pct", "function"),
        ("regions", "min_region_pct", "region"),
    ]
    for metric, base_key, label in metric_keys:
        if base_key in ws_base:
            got = float(ws[metric]["percent"])
            min_v = float(ws_base[base_key])
            if got < min_v:
                errors.append(
                    f"workspace {label} coverage regression: {got:.2f}% < baseline {min_v:.1f}%"
                )

    crates = summary.get("crates") or {}
    crates_base = baseline.get("crates") or {}
    for crate, base_entry in sorted(crates_base.items()):
        if crate not in crates:
            errors.append(f"missing expected crate in coverage report: {crate}")
            continue
        for metric, base_key, label in metric_keys:
            if base_key in base_entry:
                got = float(crates[crate][metric]["percent"])
                min_v = float(base_entry[base_key])
                if got < min_v:
                    errors.append(
                        f"crate {crate} {label} coverage regression: {got:.2f}% < baseline {min_v:.1f}%"
                    )
    return errors


def format_table(summary: dict, baseline: dict | None) -> str:
    ws_base = (baseline or {}).get("workspace") or {}
    cr_base = (baseline or {}).get("crates") or {}
    lines = []
    lines.append(
        f"{'Crate':<16} {'Lines':>17} {'Functions':>17} {'Regions':>17} {'Line Min':>9}"
    )
    lines.append("-" * 80)
    for crate in sorted(summary["crates"]):
        m = summary["crates"][crate]
        l_str = f"{m['lines']['percent']:5.1f}% ({m['lines']['covered']}/{m['lines']['count']})"
        f_str = f"{m['functions']['percent']:5.1f}% ({m['functions']['covered']}/{m['functions']['count']})"
        r_str = f"{m['regions']['percent']:5.1f}% ({m['regions']['covered']}/{m['regions']['count']})"
        min_l = cr_base.get(crate, {}).get("min_line_pct")
        min_str = f"{min_l:5.1f}%" if min_l is not None else "    -"
        lines.append(f"{crate:<16} {l_str:>17} {f_str:>17} {r_str:>17} {min_str:>9}")
    lines.append("-" * 80)
    ws = summary["workspace"]
    l_str = f"{ws['lines']['percent']:5.1f}% ({ws['lines']['covered']}/{ws['lines']['count']})"
    f_str = f"{ws['functions']['percent']:5.1f}% ({ws['functions']['covered']}/{ws['functions']['count']})"
    r_str = f"{ws['regions']['percent']:5.1f}% ({ws['regions']['covered']}/{ws['regions']['count']})"
    min_l = ws_base.get("min_line_pct")
    min_str = f"{min_l:5.1f}%" if min_l is not None else "    -"
    lines.append(f"{'WORKSPACE':<16} {l_str:>17} {f_str:>17} {r_str:>17} {min_str:>9}")
    return "\n".join(lines)


def format_markdown(summary: dict, baseline: dict | None, errors: list[str]) -> str:
    ws_base = (baseline or {}).get("workspace") or {}
    cr_base = (baseline or {}).get("crates") or {}
    out = [
        "### Rust Code Coverage (osh)",
        "",
        "| Crate | Lines | Functions | Regions | Line Min |",
        "| --- | ---: | ---: | ---: | ---: |",
    ]
    for crate in sorted(summary["crates"]):
        m = summary["crates"][crate]
        min_l = cr_base.get(crate, {}).get("min_line_pct")
        min_str = f"{min_l:.1f}%" if min_l is not None else "-"
        out.append(
            f"| `{crate}` | {m['lines']['percent']:.1f}% ({m['lines']['covered']}/{m['lines']['count']}) "
            f"| {m['functions']['percent']:.1f}% ({m['functions']['covered']}/{m['functions']['count']}) "
            f"| {m['regions']['percent']:.1f}% ({m['regions']['covered']}/{m['regions']['count']}) "
            f"| {min_str} |"
        )
    ws = summary["workspace"]
    min_l = ws_base.get("min_line_pct")
    min_str = f"{min_l:.1f}%" if min_l is not None else "-"
    out.append(
        f"| **WORKSPACE** | **{ws['lines']['percent']:.1f}%** ({ws['lines']['covered']}/{ws['lines']['count']}) "
        f"| **{ws['functions']['percent']:.1f}%** ({ws['functions']['covered']}/{ws['functions']['count']}) "
        f"| **{ws['regions']['percent']:.1f}%** ({ws['regions']['covered']}/{ws['regions']['count']}) "
        f"| **{min_str}** |"
    )
    if errors:
        out.append("")
        out.append("**Gate failures:**")
        for e in errors:
            out.append(f"- {e}")
    return "\n".join(out) + "\n"


def self_check() -> None:
    sample_summary = {
        "schema": "osh-rust-coverage-v1",
        "workspace": {
            "lines": {"covered": 700, "count": 1000, "percent": 70.0},
            "functions": {"covered": 65, "count": 100, "percent": 65.0},
            "regions": {"covered": 1400, "count": 2000, "percent": 70.0},
        },
        "crates": {
            "osh-core": {
                "lines": {"covered": 400, "count": 500, "percent": 80.0},
                "functions": {"covered": 40, "count": 50, "percent": 80.0},
                "regions": {"covered": 800, "count": 1000, "percent": 80.0},
            },
            "osh-vm": {
                "lines": {"covered": 300, "count": 500, "percent": 60.0},
                "functions": {"covered": 25, "count": 50, "percent": 50.0},
                "regions": {"covered": 600, "count": 1000, "percent": 60.0},
            },
        },
    }
    base = build_baseline(sample_summary)
    assert evaluate(sample_summary, base) == [], "expected passing baseline"

    # Workspace line regression
    bad = json.loads(json.dumps(sample_summary))
    bad["workspace"]["lines"]["percent"] = 68.0
    errs = evaluate(bad, base)
    assert any("workspace line coverage regression" in e for e in errs), errs

    # Workspace function regression
    bad = json.loads(json.dumps(sample_summary))
    bad["workspace"]["functions"]["percent"] = 63.0
    errs = evaluate(bad, base)
    assert any("workspace function coverage regression" in e for e in errs), errs

    # Workspace region regression
    bad = json.loads(json.dumps(sample_summary))
    bad["workspace"]["regions"]["percent"] = 68.0
    errs = evaluate(bad, base)
    assert any("workspace region coverage regression" in e for e in errs), errs

    # Per-crate regression
    bad = json.loads(json.dumps(sample_summary))
    bad["crates"]["osh-vm"]["lines"]["percent"] = 55.0
    errs = evaluate(bad, base)
    assert any("crate osh-vm line coverage regression" in e for e in errs), errs

    # Missing expected crate
    bad = json.loads(json.dumps(sample_summary))
    del bad["crates"]["osh-core"]
    errs = evaluate(bad, base)
    assert any("missing expected crate" in e and "osh-core" in e for e in errs), errs

    # Zero instrumented lines guard
    bad = json.loads(json.dumps(sample_summary))
    bad["workspace"]["lines"]["count"] = 0
    errs = evaluate(bad, base)
    assert any("zero instrumented lines" in e for e in errs), errs

    print("OK: osh check-coverage self-check passed (7/7 controls)")


def main() -> None:
    cmd = sys.argv[1]
    if cmd == "self-check":
        self_check()
        return

    if cmd == "list-objects":
        bin_json = Path(sys.argv[2])
        target_dir = Path(sys.argv[3])
        raw = json.loads(bin_json.read_text(encoding="utf-8"))
        paths = []
        seen = set()

        def add_path(p_str: str | None) -> None:
            if not p_str:
                return
            p = Path(p_str)
            if not p.is_file() or not os.access(p, os.X_OK):
                return
            key = str(p.resolve())
            if key not in seen:
                seen.add(key)
                paths.append(str(p))

        for info in (raw.get("rust-binaries") or {}).values():
            if isinstance(info, dict):
                add_path(info.get("binary-path"))

        non_test = (raw.get("rust-build-meta") or {}).get("non-test-binaries")
        if isinstance(non_test, dict):
            for vals in non_test.values():
                if isinstance(vals, list):
                    for item in vals:
                        if isinstance(item, dict):
                            add_path(item.get("path") or item.get("binary-path"))
                        elif isinstance(item, str):
                            add_path(item)
                elif isinstance(vals, dict):
                    add_path(vals.get("path") or vals.get("binary-path"))
        elif isinstance(non_test, list):
            for item in non_test:
                if isinstance(item, dict):
                    add_path(item.get("path") or item.get("binary-path"))
                elif isinstance(item, str):
                    add_path(item)

        add_path(str(target_dir / "debug" / "osh"))
        for p in paths:
            print(p)
        return

    if cmd == "report":
        llvm_cov_path = Path(sys.argv[2])
        repo_root = Path(sys.argv[3])
        baseline_path = Path(sys.argv[4])
        report_only = sys.argv[5] == "1"
        write_baseline = sys.argv[6] == "1"
        json_out = sys.argv[7]

        summary = aggregate_llvm_cov(llvm_cov_path, repo_root)

        if json_out:
            out_p = Path(json_out)
            out_p.parent.mkdir(parents=True, exist_ok=True)
            out_p.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")

        if write_baseline:
            base = build_baseline(summary)
            baseline_path.parent.mkdir(parents=True, exist_ok=True)
            baseline_path.write_text(json.dumps(base, indent=2) + "\n", encoding="utf-8")
            print(format_table(summary, base))
            print(f"\nWrote baseline to {baseline_path}")
            return

        baseline = None
        errors: list[str] = []
        if baseline_path.is_file():
            baseline = json.loads(baseline_path.read_text(encoding="utf-8"))
            errors = evaluate(summary, baseline)
        elif not report_only:
            errors = [f"baseline file not found: {baseline_path}"]

        print(format_table(summary, baseline))

        step_summary = os.environ.get("GITHUB_STEP_SUMMARY", "")
        if step_summary:
            with open(step_summary, "a", encoding="utf-8") as fh:
                fh.write(format_markdown(summary, baseline, errors))

        if errors:
            print("\nCoverage gate findings:", file=sys.stderr)
            for e in errors:
                print(f"  FAIL: {e}", file=sys.stderr)
            if not report_only:
                sys.exit(1)
        else:
            print("\nOK: Rust code coverage meets baseline.")
        return

    raise SystemExit(f"unknown subcommand: {cmd}")


if __name__ == "__main__":
    main()
PY
}

if [[ "$SELF_CHECK" -eq 1 ]]; then
    run_py_tool self-check
    exit 0
fi

# Resolve real LLVM cargo and rustc (bypass Forge shim at ~/.local/bin/cargo).
if [[ -z "${CARGO_BIN:-}" ]]; then
    if command -v rustup >/dev/null 2>&1; then
        CARGO_BIN="$(rustup which cargo)"
    else
        CARGO_BIN="$(command -v cargo)"
    fi
fi
if [[ -z "${RUSTC_BIN:-}" ]]; then
    if command -v rustup >/dev/null 2>&1; then
        RUSTC_BIN="$(rustup which rustc)"
    else
        RUSTC_BIN="$(command -v rustc)"
    fi
fi
if [[ -z "$CARGO_BIN" || ! -x "$CARGO_BIN" ]]; then
    echo "error: could not resolve cargo binary" >&2
    exit 1
fi
if "$CARGO_BIN" --forge-version >/dev/null 2>&1; then
    echo "error: resolved cargo ($CARGO_BIN) is Forge, not LLVM cargo; set CARGO_BIN/RUSTC_BIN" >&2
    exit 1
fi
if [[ -z "$RUSTC_BIN" || ! -x "$RUSTC_BIN" ]]; then
    echo "error: could not resolve rustc binary" >&2
    exit 1
fi

unset RUSTC_WRAPPER

SYSROOT="$("$RUSTC_BIN" --print sysroot)"
HOST="$("$RUSTC_BIN" -vV | awk '/^host:/ {print $2}')"
RUSTLIB_BIN="$SYSROOT/lib/rustlib/$HOST/bin"

if [[ -z "${LLVM_PROFDATA:-}" ]]; then
    if [[ -x "$RUSTLIB_BIN/llvm-profdata" ]]; then
        LLVM_PROFDATA="$RUSTLIB_BIN/llvm-profdata"
    elif command -v llvm-profdata >/dev/null 2>&1; then
        LLVM_PROFDATA="$(command -v llvm-profdata)"
    else
        echo "error: llvm-profdata not found (run: rustup component add llvm-tools)" >&2
        exit 1
    fi
fi

if [[ -z "${LLVM_COV:-}" ]]; then
    if [[ -x "$RUSTLIB_BIN/llvm-cov" ]]; then
        LLVM_COV="$RUSTLIB_BIN/llvm-cov"
    elif command -v llvm-cov >/dev/null 2>&1; then
        LLVM_COV="$(command -v llvm-cov)"
    else
        echo "error: llvm-cov not found (run: rustup component add llvm-tools)" >&2
        exit 1
    fi
fi

if [[ -d "$HOME/.cargo/bin" ]]; then
    export PATH="$HOME/.cargo/bin:$PATH"
fi

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target/coverage}"
export CARGO_INCREMENTAL=0
export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C instrument-coverage"

mkdir -p "$CARGO_TARGET_DIR"
TMP_DIR="$(mktemp -d "${TMPDIR:-$CARGO_TARGET_DIR}/osh-rust-cov.XXXXXX")"
mkdir -p "$TMP_DIR/prof" "$TMP_DIR/home"
ORIG_CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
ORIG_RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"

sweep_default_profraw() {
    find "$ROOT" -maxdepth 3 -path "$ROOT/target" -prune -o -name 'default_*.profraw' -type f -print 2>/dev/null || true
}

cleanup() {
    local stray
    while IFS= read -r stray; do
        if [[ -n "$stray" && ! -v PRE_EXISTING_PROFRAW["$stray"] ]]; then
            rm -f "$stray"
        fi
    done < <(sweep_default_profraw)
    rm -rf "$TMP_DIR"
}
declare -A PRE_EXISTING_PROFRAW=()
while IFS= read -r existing; do
    [[ -n "$existing" ]] && PRE_EXISTING_PROFRAW["$existing"]=1
done < <(sweep_default_profraw)
trap cleanup EXIT

export LLVM_PROFILE_FILE="$TMP_DIR/prof/cov-%4m.profraw"

echo "==> Running instrumented Rust tests"
echo "    cargo:         $CARGO_BIN"
echo "    rustc:         $RUSTC_BIN"
echo "    llvm-profdata: $LLVM_PROFDATA"
echo "    llvm-cov:      $LLVM_COV"
echo "    target dir:    $CARGO_TARGET_DIR"

JOBS="$(nproc 2>/dev/null || sysctl -n hw.ncpu 2>/dev/null || echo 4)"
RUN_PREFIX=()
if command -v setsid >/dev/null 2>&1; then
    RUN_PREFIX=(setsid -w)
fi
if CARGO="$CARGO_BIN" RUSTC="$RUSTC_BIN" "$CARGO_BIN" nextest --version >/dev/null 2>&1; then
    "${RUN_PREFIX[@]}" env HOME="$TMP_DIR/home" CARGO_HOME="$ORIG_CARGO_HOME" RUSTUP_HOME="$ORIG_RUSTUP_HOME" \
        CARGO="$CARGO_BIN" RUSTC="$RUSTC_BIN" "$CARGO_BIN" nextest run \
        --workspace --locked --no-fail-fast -j "$JOBS" \
        --hide-progress-bar --failure-output final </dev/null
    env HOME="$TMP_DIR/home" CARGO_HOME="$ORIG_CARGO_HOME" RUSTUP_HOME="$ORIG_RUSTUP_HOME" \
        CARGO="$CARGO_BIN" RUSTC="$RUSTC_BIN" "$CARGO_BIN" nextest list \
        --workspace --locked --list-type binaries-only --message-format json > "$TMP_DIR/binaries.json"
    mapfile -t OBJ_PATHS < <(run_py_tool list-objects "$TMP_DIR/binaries.json" "$CARGO_TARGET_DIR")
else
    echo "warning: cargo-nextest not found; falling back to cargo test" >&2
    env HOME="$TMP_DIR/home" CARGO_HOME="$ORIG_CARGO_HOME" RUSTUP_HOME="$ORIG_RUSTUP_HOME" \
        CARGO="$CARGO_BIN" RUSTC="$RUSTC_BIN" "$CARGO_BIN" test --workspace --locked --no-run \
        --message-format=json > "$TMP_DIR/build.jsonl"
    "${RUN_PREFIX[@]}" env HOME="$TMP_DIR/home" CARGO_HOME="$ORIG_CARGO_HOME" RUSTUP_HOME="$ORIG_RUSTUP_HOME" \
        CARGO="$CARGO_BIN" RUSTC="$RUSTC_BIN" "$CARGO_BIN" test \
        --workspace --locked </dev/null
    mapfile -t OBJ_PATHS < <(python3 - "$TMP_DIR/build.jsonl" "$CARGO_TARGET_DIR" <<'PY'
import json, os, sys
from pathlib import Path
seen = set()
for line in Path(sys.argv[1]).read_text(encoding="utf-8").splitlines():
    obj = json.loads(line)
    if obj.get("reason") == "compiler-artifact" and obj.get("executable"):
        p = Path(obj["executable"])
        if p.is_file() and os.access(p, os.X_OK):
            k = str(p.resolve())
            if k not in seen:
                seen.add(k)
                print(str(p))
osh_bin = Path(sys.argv[2]) / "debug" / "osh"
if osh_bin.is_file() and os.access(osh_bin, os.X_OK):
    k = str(osh_bin.resolve())
    if k not in seen:
        print(str(osh_bin))
PY
)
fi

if [[ "${#OBJ_PATHS[@]}" -eq 0 ]]; then
    echo "error: no instrumented test binaries discovered" >&2
    exit 1
fi

mapfile -t PROFRAW_FILES < <(find "$TMP_DIR/prof" -name '*.profraw' -type f | sort)
while IFS= read -r stray; do
    if [[ -n "$stray" && ! -v PRE_EXISTING_PROFRAW["$stray"] ]]; then
        PROFRAW_FILES+=("$stray")
    fi
done < <(sweep_default_profraw)

if [[ "${#PROFRAW_FILES[@]}" -eq 0 ]]; then
    echo "error: no .profraw files produced" >&2
    exit 1
fi

echo "==> Merging ${#PROFRAW_FILES[@]} profile file(s) across ${#OBJ_PATHS[@]} binary object(s)"
"$LLVM_PROFDATA" merge -sparse "${PROFRAW_FILES[@]}" -o "$TMP_DIR/merged.profdata"

FIRST_OBJ="${OBJ_PATHS[0]}"
EXTRA_OBJ_ARGS=()
for ((i = 1; i < ${#OBJ_PATHS[@]}; i++)); do
    EXTRA_OBJ_ARGS+=(--object "${OBJ_PATHS[$i]}")
done

"$LLVM_COV" export --summary-only "$FIRST_OBJ" "${EXTRA_OBJ_ARGS[@]}" \
    -instr-profile="$TMP_DIR/merged.profdata" \
    --ignore-filename-regex='(/\.cargo/registry|/rustc/|/tests/)' \
    > "$TMP_DIR/llvm-cov.json"

if [[ -n "$LCOV_OUT" ]]; then
    mkdir -p "$(dirname "$LCOV_OUT")"
    "$LLVM_COV" export --format=lcov "$FIRST_OBJ" "${EXTRA_OBJ_ARGS[@]}" \
        -instr-profile="$TMP_DIR/merged.profdata" \
        --ignore-filename-regex='(/\.cargo/registry|/rustc/|/tests/)' \
        > "$LCOV_OUT"
    echo "==> Exported LCOV report to $LCOV_OUT"
fi

run_py_tool report "$TMP_DIR/llvm-cov.json" "$ROOT" "$BASELINE" "$REPORT_ONLY" "$WRITE_BASELINE" "$JSON_OUT"
