#!/usr/bin/env bash
set -euo pipefail

OSH_VER=""
BLOOD_VER=""
DRY_RUN=0
ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --osh) OSH_VER="${2:-}"; shift 2 ;;
    --blood) BLOOD_VER="${2:-}"; shift 2 ;;
    --root) ROOT_DIR="${2:-}"; shift 2 ;;
    --dry-run) DRY_RUN=1; shift ;;
    -h|--help)
      echo "Usage: $(basename "$0") [--osh <ver>] [--blood <ver>] [--root <org-dir>] [--dry-run]"
      exit 0
      ;;
    *) echo "Unknown arg: $1" >&2; exit 2 ;;
  esac
done

if [[ -z "$OSH_VER" && -z "$BLOOD_VER" ]]; then
  echo "Error: specify --osh <ver> and/or --blood <ver>" >&2
  exit 2
fi

python3 - "$ROOT_DIR" "$OSH_VER" "$BLOOD_VER" "$DRY_RUN" <<'PY'
import pathlib, re, shutil, subprocess, sys

root = pathlib.Path(sys.argv[1]).resolve()
osh_ver = sys.argv[2].lstrip("v")
blood_ver = sys.argv[3].lstrip("v")
dry_run = sys.argv[4] == "1"

def fetch_sums(repo: str, tag: str) -> dict[str, str]:
    out = subprocess.check_output(
        ["gh", "release", "download", tag, "-R", repo, "-p", "SHA256SUMS", "-O", "-"],
        text=True,
    )
    sums = {}
    for line in out.splitlines():
        parts = line.split()
        if len(parts) == 2:
            sums[parts[1].lstrip("*")] = parts[0]
    if not sums:
        raise SystemExit(f"No SHA256 entries found in {repo}@{tag}")
    return sums

def write_if_changed(path: pathlib.Path, new: str) -> bool:
    old = path.read_text()
    if old == new:
        print(f"OK (no drift): {path.relative_to(root)}")
        return False
    if dry_run:
        print(f"DRIFT (would update): {path.relative_to(root)}")
        return True
    path.write_text(new)
    print(f"UPDATED: {path.relative_to(root)}")
    return True

def require_sub(text: str, pattern: str, repl: str, label: str) -> str:
    new, count = re.subn(pattern, repl, text, flags=re.M)
    if count == 0:
        raise SystemExit(f"Pattern not matched for {label}: {pattern}")
    return new

def update_formula(path: pathlib.Path, ver: str, repo: str, sums: dict[str, str], targets: list[str]) -> bool:
    tag = f"v{ver}"
    text = path.read_text()
    text = require_sub(text, r'^(\s*version\s+)"[^"]+"', rf'\1"{ver}"', f"{path.name}:version")
    for t in targets:
        tarball = f"osh-{tag}-{t}.tar.gz"
        if tarball not in sums:
            raise SystemExit(f"Missing {tarball} in {repo}@{tag} SHA256SUMS")
        url = f"https://github.com/{repo}/releases/download/{tag}/{tarball}"
        pat = rf'(url\s+)"https://github\.com/{re.escape(repo)}/releases/download/[^"]*-{re.escape(t)}\.tar\.gz"(\s*\n\s*sha256\s+)"[0-9a-f]{{64}}"'
        text = require_sub(text, pat, rf'\1"{url}"\2"{sums[tarball]}"', f"{path.name}:{t}")
    return write_if_changed(path, text)

drift = 0

if osh_ver:
    osh_tag = f"v{osh_ver}"
    osh_sums = fetch_sums("oneshell-sh/osh", osh_tag)
    drift += update_formula(
        root / "homebrew-tap/Formula/osh.rb",
        osh_ver,
        "oneshell-sh/osh",
        osh_sums,
        [
            "x86_64-unknown-linux-gnu",
            "aarch64-unknown-linux-gnu",
            "aarch64-apple-darwin",
            "x86_64-apple-darwin",
        ],
    )
    site_ts = root / "website/src/data/site.ts"
    drift += write_if_changed(
        site_ts,
        require_sub(site_ts.read_text(), r"export const SITE_VERSION = '[^']+';", f"export const SITE_VERSION = '{osh_ver}';", "site.ts"),
    )
    setup_md = root / "website/public/setup.md"
    s = setup_md.read_text()
    s = require_sub(s, r"\(`osh` [0-9][^)]*\)", f"(`osh` {osh_ver})", "setup.md:title")
    s = require_sub(s, r"\(`v[0-9][^)]*`\):", f"(`{osh_tag}`):", "setup.md:targets")
    s = require_sub(s, r"# Expected: osh [0-9][^\s]*", f"# Expected: osh {osh_ver}", "setup.md:expected")
    s = require_sub(s, r"# Zsh shim:  zsh 5\.9\.3 \(osh [0-9][^)]*\)", f"# Zsh shim:  zsh 5.9.3 (osh {osh_ver})", "setup.md:shim")
    drift += write_if_changed(setup_md, s)
    blog_intro = root / "website/src/content/blog/introducing-oneshell.md"
    drift += write_if_changed(
        blog_intro,
        require_sub(blog_intro.read_text(), r"Prebuilt `v[0-9][^`]*` archives", f"Prebuilt `{osh_tag}` archives", "introducing-oneshell.md"),
    )
    for src, dst in [
        (root / "osh/skills/osh/SKILL.md", root / "website/public/SKILL.md"),
        (root / "osh/scripts/install.sh", root / "website/public/install.sh"),
    ]:
        if src.read_bytes() != dst.read_bytes():
            if dry_run:
                print(f"DRIFT (would copy): {src.relative_to(root)} -> {dst.relative_to(root)}")
            else:
                shutil.copyfile(src, dst)
                print(f"COPIED: {src.relative_to(root)} -> {dst.relative_to(root)}")
            drift += 1
        else:
            print(f"OK (no drift): {dst.relative_to(root)}")
    profile = root / ".github/profile/README.md"
    drift += write_if_changed(
        profile,
        require_sub(profile.read_text(), r"(Forge JIT \(`v)[^`]+(`\))", rf"\g<1>{osh_ver}\g<2>", ".github/profile:osh"),
    )

if blood_ver:
    blood_tag = f"v{blood_ver}"
    blood_sums = fetch_sums("oneshell-sh/osh-blood", blood_tag)
    drift += update_formula(
        root / "homebrew-tap/Formula/osh-blood.rb",
        blood_ver,
        "oneshell-sh/osh-blood",
        blood_sums,
        [
            "x86_64-unknown-linux-gnu",
            "aarch64-unknown-linux-gnu",
            "aarch64-apple-darwin",
        ],
    )
    blood_ts = root / "website/src/data/blood.ts"
    drift += write_if_changed(
        blood_ts,
        require_sub(blood_ts.read_text(), r"export const BLOOD_VERSION = '[^']+';", f"export const BLOOD_VERSION = '{blood_ver}';", "blood.ts"),
    )
    profile = root / ".github/profile/README.md"
    drift += write_if_changed(
        profile,
        require_sub(profile.read_text(), r"(rewrite \(`v)[^`]+(`, `)", rf"\g<1>{blood_ver}\g<2>", ".github/profile:blood"),
    )

if dry_run and drift > 0:
    raise SystemExit(f"Found {drift} drifted downstream file(s).")
print(f"Done. changes={drift}")
PY