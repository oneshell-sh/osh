#!/usr/bin/env python3
"""Manifest generator and dual-repo drift checker for shared conformance/."""

from __future__ import annotations

import argparse
import hashlib
import shutil
import sys
from pathlib import Path


CONFORMANCE_DIR = Path(__file__).resolve().parent
MANIFEST_NAME = "MANIFEST.sha256"
IGNORED_PARTS = {"__pycache__"}
IGNORED_SUFFIXES = {".pyc", ".pyo"}


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def list_tracked_files(conf_dir: Path) -> dict[str, str]:
    entries: dict[str, str] = {}
    if not conf_dir.is_dir():
        return entries
    for path in sorted(conf_dir.rglob("*")):
        if not path.is_file():
            continue
        rel = path.relative_to(conf_dir)
        if any(part in IGNORED_PARTS for part in rel.parts):
            continue
        if path.name == MANIFEST_NAME or path.suffix in IGNORED_SUFFIXES:
            continue
        entries[rel.as_posix()] = sha256_file(path)
    return dict(sorted(entries.items()))


def format_manifest(entries: dict[str, str]) -> str:
    return "".join(f"{digest}  {rel}\n" for rel, digest in sorted(entries.items()))


def parse_manifest(path: Path) -> dict[str, str]:
    entries: dict[str, str] = {}
    for lineno, raw in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
        line = raw.strip()
        if not line:
            continue
        parts = line.split("  ", 1)
        if len(parts) != 2 or len(parts[0]) != 64:
            raise ValueError(f"invalid manifest line {lineno} in {path}: {raw!r}")
        entries[parts[1]] = parts[0]
    return dict(sorted(entries.items()))


def check_dir(conf_dir: Path, label: str) -> list[str]:
    errors: list[str] = []
    manifest_path = conf_dir / MANIFEST_NAME
    if not manifest_path.is_file():
        return [f"{label}: missing {manifest_path}"]
    try:
        expected = parse_manifest(manifest_path)
    except ValueError as exc:
        return [f"{label}: {exc}"]
    actual = list_tracked_files(conf_dir)
    for rel in sorted(set(expected) - set(actual)):
        errors.append(f"{label}: missing tracked file {rel}")
    for rel in sorted(set(actual) - set(expected)):
        errors.append(f"{label}: untracked file not in {MANIFEST_NAME}: {rel}")
    for rel in sorted(set(expected) & set(actual)):
        if actual[rel] != expected[rel]:
            errors.append(
                f"{label}: digest mismatch for {rel} "
                f"(manifest={expected[rel][:12]}, actual={actual[rel][:12]})"
            )
    return errors


def check_peer(local_dir: Path, peer_root: Path) -> list[str]:
    peer_dir = peer_root / "conformance"
    errors = check_dir(peer_dir, f"peer({peer_root.name})")
    local_manifest = local_dir / MANIFEST_NAME
    peer_manifest = peer_dir / MANIFEST_NAME
    if local_manifest.is_file() and peer_manifest.is_file():
        if local_manifest.read_bytes() != peer_manifest.read_bytes():
            errors.append(
                f"drift between {local_dir / MANIFEST_NAME} and {peer_manifest}"
            )
    return errors


def sync_to_peer(local_dir: Path, peer_root: Path) -> int:
    errors = check_dir(local_dir, "local")
    if errors:
        for err in errors:
            print(f"FAIL: {err}", file=sys.stderr)
        return 1
    manifest_path = local_dir / MANIFEST_NAME
    expected = parse_manifest(manifest_path)
    peer_dir = peer_root / "conformance"
    peer_dir.mkdir(parents=True, exist_ok=True)

    # Remove stale files not listed in manifest (preserve __pycache__ cleanup only if stale).
    for existing in sorted(peer_dir.rglob("*"), reverse=True):
        if not existing.is_file():
            continue
        rel = existing.relative_to(peer_dir)
        if any(part in IGNORED_PARTS for part in rel.parts):
            continue
        if existing.name == MANIFEST_NAME or existing.suffix in IGNORED_SUFFIXES:
            continue
        if rel.as_posix() not in expected:
            existing.unlink()

    for rel in sorted(expected):
        src = local_dir / rel
        dst = peer_dir / rel
        dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, dst)
    shutil.copy2(manifest_path, peer_dir / MANIFEST_NAME)

    peer_errors = check_peer(local_dir, peer_root)
    if peer_errors:
        for err in peer_errors:
            print(f"FAIL: {err}", file=sys.stderr)
        return 1
    print(f"OK: synced {len(expected)} conformance file(s) -> {peer_dir}")
    return 0


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(
        description="Manage and verify conformance/MANIFEST.sha256 across osh and osh-blood."
    )
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument(
        "--update-manifest",
        action="store_true",
        help="Regenerate conformance/MANIFEST.sha256 from current files",
    )
    mode.add_argument(
        "--check",
        action="store_true",
        help="Verify conformance/ matches MANIFEST.sha256 (and optional --peer)",
    )
    mode.add_argument(
        "--sync",
        metavar="PEER_REPO_ROOT",
        help="Copy conformance/ and MANIFEST.sha256 to PEER_REPO_ROOT/conformance/",
    )
    parser.add_argument(
        "--peer",
        metavar="PEER_REPO_ROOT",
        help="With --check, also verify byte-for-byte parity with PEER_REPO_ROOT/conformance/",
    )
    args = parser.parse_args(argv)

    if args.update_manifest:
        entries = list_tracked_files(CONFORMANCE_DIR)
        (CONFORMANCE_DIR / MANIFEST_NAME).write_text(
            format_manifest(entries), encoding="utf-8"
        )
        print(f"OK: wrote {CONFORMANCE_DIR / MANIFEST_NAME} ({len(entries)} files)")
        return 0

    if args.sync:
        return sync_to_peer(CONFORMANCE_DIR, Path(args.sync).resolve())

    errors = check_dir(CONFORMANCE_DIR, "local")
    if args.peer:
        errors.extend(check_peer(CONFORMANCE_DIR, Path(args.peer).resolve()))
    if errors:
        for err in errors:
            print(f"FAIL: {err}", file=sys.stderr)
        return 1
    suffix = f" and peer {args.peer}" if args.peer else ""
    print(f"OK: conformance manifest verified{suffix}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
