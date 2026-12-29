# Release Runbook

End-to-end release checklist for OneShell (`oneshell-sh/osh` and `oneshell-sh/osh-blood`).

## 1. Cut source releases

- **`oneshell-sh/osh` (Rust):** bump `[workspace.package]` and all `osh-*` workspace deps in `Cargo.toml`, regenerate `Cargo.lock` and `fuzz/Cargo.lock`, update `skills/osh/SKILL.md` and `CHANGELOG.md`. Open PR, wait for green CI, squash-merge, then push annotated tag `vX.Y.Z`.
- **`oneshell-sh/osh-blood` (Blood):** bump `version_str()` in `app/multicall.blood`, update `README.md` and `CHANGELOG.md`. Open PR, wait for green CI, squash-merge, then push annotated tag `vX.Y.Z-alpha.N`.
- Wait for both `Release` GitHub Actions workflows to finish and publish `SHA256SUMS` plus all target tarballs.

## 2. Sync downstream repositories

Run the deterministic sync helper from `oneshell-sh/osh`:

```sh
scripts/sync-downstream-release.sh --osh X.Y.Z --blood X.Y.Z-alpha.N
```

Use `--dry-run` to check for drift without modifying files. It updates:

1. `homebrew-tap`: `Formula/osh.rb` and `Formula/osh-blood.rb` (versions, URLs, SHA256s).
2. `website`: `src/data/site.ts`, `src/data/blood.ts`, `public/SKILL.md`, `public/setup.md`, `public/install.sh`, and `src/content/blog/introducing-oneshell.md` (historical benchmark numbers remain untouched).
3. `.github`: `profile/README.md` version badges/descriptions.

Verify and merge PRs in each repo:

- `homebrew-tap`: `ruby -c Formula/osh.rb Formula/osh-blood.rb` (when Ruby is available), open PR, merge.
- `website`: `bun run check && bun run build && bun run verify`, open PR, wait for CI, merge (auto-deploys Cloudflare Workers on push to `main`).
- `.github`: open PR, merge.

## 3. Verify live distribution

- Confirm GitHub Releases assets and `SHA256SUMS` are present for both tags.
- Confirm Cloudflare Workers deploy workflow succeeded on `oneshell-sh/website` `main`.
- Spot-check `https://oneshell.sh/SKILL.md`, `https://oneshell.sh/setup.md`, and `https://oneshell.sh/install.sh`.

## 4. Local dogfood

- Build or install the released binary atomically to `~/.local/bin/osh`.
- Run `osh --version`, `osh doctor`, `osh setup --help`, and `scripts/run-live-smoke.sh` (for `osh-blood`).
- Check host zombie count (`0`).

## 5. Optional CI automation

To automate `homebrew-tap` PR creation directly from `release.yml`, add a fine-grained PAT with `contents:write` and `pull_requests:write` on `oneshell-sh/homebrew-tap` as the `HOMEBREW_TAP_TOKEN` repository secret in `osh` and `osh-blood`.
