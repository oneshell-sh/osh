#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OSH_BIN="${OSH_BIN:-}"
ZSH_BIN="${ZSH_BIN:-/usr/bin/zsh}"
ZTST_CACHE_DIR="${ZTST_CACHE_DIR:-/tmp/zsh-5.9.2-ztst}"
ZTST_TAG="zsh-5.9.2"
ZTST_COMMIT="ddee3e7a751a4f03d5a1041fd44bb7af7bc0cebb"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --osh)
      OSH_BIN="$2"
      shift 2
      ;;
    --zsh)
      ZSH_BIN="$2"
      shift 2
      ;;
    --ztst-dir)
      ZTST_CACHE_DIR="$2"
      shift 2
      ;;
    *)
      echo "usage: $0 [--osh <path>] [--zsh <path>] [--ztst-dir <dir>]" >&2
      exit 2
      ;;
  esac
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

if [[ ! -f "$ZTST_CACHE_DIR/Test/A01grammar.ztst" ]]; then
  echo "==> Fetching upstream Zsh $ZTST_TAG ($ZTST_COMMIT) Test/ corpus into $ZTST_CACHE_DIR"
  rm -rf "$ZTST_CACHE_DIR"
  git clone --depth 1 --filter=blob:none --sparse --branch "$ZTST_TAG" \
    https://github.com/zsh-users/zsh.git "$ZTST_CACHE_DIR"
  git -C "$ZTST_CACHE_DIR" sparse-checkout set Test
  actual="$(git -C "$ZTST_CACHE_DIR" rev-parse HEAD)"
  if [[ "$actual" != "$ZTST_COMMIT" ]]; then
    echo "error: ztst commit mismatch: got $actual, expected $ZTST_COMMIT" >&2
    exit 1
  fi
fi

echo "==> Running ztst harness self-check"
python3 "$ROOT_DIR/scripts/run-ztst.py" \
  --self-check \
  --osh "$OSH_BIN" \
  --zsh "$ZSH_BIN" \
  --ztst-dir "$ZTST_CACHE_DIR/Test"

echo "==> Running full upstream Zsh $ZTST_TAG .ztst differential suite (100% required)"
python3 "$ROOT_DIR/scripts/run-ztst.py" \
  --osh "$OSH_BIN" \
  --zsh "$ZSH_BIN" \
  --ztst-dir "$ZTST_CACHE_DIR/Test"
