#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OSH_BIN="${OSH_BIN:-}"
ZSH_BIN="${ZSH_BIN:-/usr/bin/zsh}"
ZTST_CACHE_DIR="${ZTST_CACHE_DIR:-/tmp/zsh-5.9.2-ztst}"
BASELINE_FILE="${BASELINE_FILE:-$ROOT_DIR/scripts/ztst-baseline.json}"
UPSTREAM_BASELINE_FILE="${UPSTREAM_BASELINE_FILE:-$ROOT_DIR/scripts/ztst-upstream-baseline.json}"
ZTST_TAG="zsh-5.9.2"
ZTST_COMMIT="ddee3e7a751a4f03d5a1041fd44bb7af7bc0cebb"

UPSTREAM_MODE=0
UPSTREAM_ARGS=()

usage() {
  echo "usage: $0 [--osh <path>] [--zsh <path>] [--ztst-dir <dir>] [--baseline <file>] [--upstream [run-upstream-ztst.py args...]]" >&2
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --osh)
      if [[ $# -lt 2 ]]; then usage; exit 2; fi
      OSH_BIN="$2"
      shift 2
      ;;
    --zsh)
      if [[ $# -lt 2 ]]; then usage; exit 2; fi
      ZSH_BIN="$2"
      shift 2
      ;;
    --ztst-dir)
      if [[ $# -lt 2 ]]; then usage; exit 2; fi
      ZTST_CACHE_DIR="$2"
      shift 2
      ;;
    --baseline)
      if [[ $# -lt 2 ]]; then usage; exit 2; fi
      if [[ "$UPSTREAM_MODE" -eq 1 ]]; then
        UPSTREAM_ARGS+=("$1" "$2")
      else
        BASELINE_FILE="$2"
      fi
      shift 2
      ;;
    --upstream-baseline)
      if [[ $# -lt 2 ]]; then usage; exit 2; fi
      UPSTREAM_BASELINE_FILE="$2"
      shift 2
      ;;
    --upstream)
      UPSTREAM_MODE=1
      shift
      ;;
    --glob|--timeout|--show-failures|--json-out|--jobs)
      if [[ "$UPSTREAM_MODE" -ne 1 || $# -lt 2 ]]; then usage; exit 2; fi
      UPSTREAM_ARGS+=("$1" "$2")
      shift 2
      ;;
    --continue|--compare-zsh|--self-check)
      if [[ "$UPSTREAM_MODE" -ne 1 ]]; then usage; exit 2; fi
      UPSTREAM_ARGS+=("$1")
      shift
      ;;
    *)
      usage
      exit 2
      ;;
  esac
done

if [[ -z "$ZTST_CACHE_DIR" ]]; then
  echo "error: --ztst-dir / ZTST_CACHE_DIR must not be empty" >&2
  exit 2
fi

while [[ "$ZTST_CACHE_DIR" != "/" && "$ZTST_CACHE_DIR" == */ ]]; do
  ZTST_CACHE_DIR="${ZTST_CACHE_DIR%/}"
done

if [[ -z "$OSH_BIN" ]]; then
  if [[ -x "$ROOT_DIR/target/release/osh" ]]; then
    OSH_BIN="$ROOT_DIR/target/release/osh"
  elif [[ -x "$ROOT_DIR/target/forge/release/osh" ]]; then
    OSH_BIN="$ROOT_DIR/target/forge/release/osh"
  elif [[ -x "$ROOT_DIR/target/forge/debug/osh" ]]; then
    OSH_BIN="$ROOT_DIR/target/forge/debug/osh"
  elif [[ -x "$ROOT_DIR/target/debug/osh" ]]; then
    OSH_BIN="$ROOT_DIR/target/debug/osh"
  else
    echo "error: osh binary not found; build first or pass --osh <path>" >&2
    exit 2
  fi
fi

if [[ ! -x "$ZSH_BIN" ]]; then
  echo "error: control zsh binary not found at $ZSH_BIN" >&2
  exit 2
fi

if [[ "$UPSTREAM_MODE" -eq 0 && ! -f "$BASELINE_FILE" ]]; then
  echo "error: coverage baseline file not found at $BASELINE_FILE" >&2
  exit 2
fi
if [[ "$UPSTREAM_MODE" -eq 0 && ! -f "$UPSTREAM_BASELINE_FILE" ]]; then
  echo "error: upstream ztst baseline file not found at $UPSTREAM_BASELINE_FILE" >&2
  exit 2
fi

NEEDS_CLONE=0
EMPTY_TARGET=0

if [[ -e "$ZTST_CACHE_DIR" || -L "$ZTST_CACHE_DIR" ]]; then
  if [[ ! -d "$ZTST_CACHE_DIR" ]]; then
    echo "error: refusing to modify or delete '$ZTST_CACHE_DIR': path exists and is not a directory" >&2
    exit 1
  fi
  if [[ -z "$(find "$ZTST_CACHE_DIR" -mindepth 1 -maxdepth 1 -print -quit 2>/dev/null)" ]]; then
    NEEDS_CLONE=1
    EMPTY_TARGET=1
  else
    if [[ ! -e "$ZTST_CACHE_DIR/.git" ]]; then
      echo "error: refusing to delete or overwrite non-empty directory '$ZTST_CACHE_DIR': not a git checkout of $ZTST_TAG ($ZTST_COMMIT)" >&2
      exit 1
    fi
    actual="$(git -C "$ZTST_CACHE_DIR" rev-parse HEAD 2>/dev/null || true)"
    if [[ "$actual" != "$ZTST_COMMIT" ]]; then
      echo "error: refusing to delete or overwrite '$ZTST_CACHE_DIR': expected commit $ZTST_COMMIT, found '${actual:-unknown}'" >&2
      exit 1
    fi
    if [[ ! -f "$ZTST_CACHE_DIR/Test/A01grammar.ztst" ]]; then
      echo "error: refusing to delete or overwrite '$ZTST_CACHE_DIR': missing Test/A01grammar.ztst at pinned commit $ZTST_COMMIT" >&2
      exit 1
    fi
    MISSING_SPARSE=()
    for subdir in Functions Completion Misc; do
      if [[ ! -d "$ZTST_CACHE_DIR/$subdir" ]]; then
        MISSING_SPARSE+=("$subdir")
      fi
    done
    if [[ "${#MISSING_SPARSE[@]}" -gt 0 ]]; then
      echo "==> Adding missing sparse-checkout directories (${MISSING_SPARSE[*]}) to $ZTST_CACHE_DIR"
      git -C "$ZTST_CACHE_DIR" sparse-checkout add "${MISSING_SPARSE[@]}"
    fi
  fi
else
  NEEDS_CLONE=1
fi

STAGE_DIR=""
cleanup_stage() {
  if [[ -n "$STAGE_DIR" && -d "$STAGE_DIR" ]]; then
    rm -rf "$STAGE_DIR"
  fi
}
trap cleanup_stage EXIT

if [[ "$NEEDS_CLONE" -eq 1 ]]; then
  PARENT_DIR="$(dirname "$ZTST_CACHE_DIR")"
  mkdir -p "$PARENT_DIR"
  STAGE_DIR="$(mktemp -d "${PARENT_DIR}/.ztst-stage.XXXXXX")"
  echo "==> Fetching upstream Zsh $ZTST_TAG ($ZTST_COMMIT) Test/ Functions/ Completion/ Misc/ corpus into $ZTST_CACHE_DIR"
  git clone --depth 1 --filter=blob:none --sparse --branch "$ZTST_TAG" \
    https://github.com/zsh-users/zsh.git "$STAGE_DIR/repo"
  git -C "$STAGE_DIR/repo" sparse-checkout set Test Functions Completion Misc
  actual="$(git -C "$STAGE_DIR/repo" rev-parse HEAD)"
  if [[ "$actual" != "$ZTST_COMMIT" ]]; then
    echo "error: ztst commit mismatch: got $actual, expected $ZTST_COMMIT" >&2
    exit 1
  fi
  if [[ ! -f "$STAGE_DIR/repo/Test/A01grammar.ztst" ]]; then
    echo "error: cloned ztst repo missing Test/A01grammar.ztst" >&2
    exit 1
  fi
  if [[ "$EMPTY_TARGET" -eq 1 ]]; then
    rmdir "$ZTST_CACHE_DIR"
  fi
  mv "$STAGE_DIR/repo" "$ZTST_CACHE_DIR"
  rmdir "$STAGE_DIR"
  STAGE_DIR=""
fi

if [[ "$UPSTREAM_MODE" -eq 1 ]]; then
  echo "==> Running upstream Zsh $ZTST_TAG Test/ztst.zsh suite"
  python3 "$ROOT_DIR/scripts/run-upstream-ztst.py" \
    --ztst-root "$ZTST_CACHE_DIR" \
    --osh "$OSH_BIN" \
    --zsh "$ZSH_BIN" \
    "${UPSTREAM_ARGS[@]}"
  exit $?
fi

echo "==> Running ztst harness self-check"
python3 "$ROOT_DIR/scripts/run-ztst.py" \
  --self-check \
  --osh "$OSH_BIN" \
  --zsh "$ZSH_BIN" \
  --ztst-dir "$ZTST_CACHE_DIR/Test"

echo "==> Running full upstream Zsh $ZTST_TAG .ztst differential suite (100% + baseline coverage required)"
python3 "$ROOT_DIR/scripts/run-ztst.py" \
  --osh "$OSH_BIN" \
  --zsh "$ZSH_BIN" \
  --ztst-dir "$ZTST_CACHE_DIR/Test" \
  --baseline "$BASELINE_FILE"

echo "==> Running upstream Test/ztst.zsh harness self-check"
python3 "$ROOT_DIR/scripts/run-upstream-ztst.py" --self-check

echo "==> Running official upstream Zsh $ZTST_TAG Test/ztst.zsh harness (65 files + pinned baseline)"
python3 "$ROOT_DIR/scripts/run-upstream-ztst.py" \
  --ztst-root "$ZTST_CACHE_DIR" \
  --osh "$OSH_BIN" \
  --zsh "$ZSH_BIN" \
  --continue \
  --show-failures 0 \
  --baseline "$UPSTREAM_BASELINE_FILE"
