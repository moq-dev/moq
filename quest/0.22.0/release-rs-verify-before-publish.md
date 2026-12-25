# [S] Verify Rust crate packages before release-plz OIDC publish

## Goal

Eliminate `release-rs.yml`'s 30-minute crates.io OIDC token expiration cliff
before `0.23`'s [moq-wire-crate](/quest/0.23/moq-wire-crate.md) split adds four
more crates, by running a single multi-package `cargo package` verification
pass over all publishable bumped crates up front (outside the OIDC publish
window) and passing `--no-verify` to `release-plz release` so the authenticated
publish step finishes in ~3-5 minutes instead of ~25+ minutes.

Non-goals: moving `release-rs.yml` publishing off GitHub-hosted trusted
publishing; weakening crate packaging verification (every bumped crate must
still pass full `cargo package` verification before upload); changing
`version.json` release-train grouping.

## Plan

Decided 2026-12-25 (maintainer, Year-2 scaling audit planning): ✅ verify
packaged tarballs up front (outside the OIDC publish window or in the release
queue), then run `release-plz release --no-verify` so publish finishes well
inside crates.io's 30-minute OIDC token TTL (rejected: splitting
`release-rs.yml` into sequential OIDC batch jobs; moving `release-rs.yml` onto
a self-hosted 64-core runner; keeping manual job reruns as the fallback).

### Traced baseline

- `RELEASE.md:26` (the crates.io trusted-publishing bullet): *"One OIDC token
  covers the whole run and expires after 30 minutes, while publishing most of
  the workspace takes about 25: if a run outlasts it, rerun the job, which
  skips what already published."*
- `.github/workflows/release-rs.yml:95-100` runs `just rs release`
  (`rs/justfile:737-739`), which runs `release-plz release` (defaulting to full
  per-crate `cargo publish` verification builds sequentially on 4-core
  `ubuntu-latest` while the single 30-minute crates.io OIDC token is ticking)
  followed by `release-plz release-pr`.
- Running `release-plz release --dry-run` or one-crate-at-a-time `cargo package`
  fails on multi-crate breaking cuts because `release_plz_core` runs
  `cargo publish --package X --dry-run` per crate, so a dependent crate cannot
  resolve an unpublished sibling's new minor version from crates.io. By
  contrast, Cargo 1.98+ (pinned in `rust-toolchain.toml`) supports one
  multi-package `cargo package --locked -p ...` invocation over all bumped
  workspace crates, which resolves sibling versions locally.
- `quest/0.23/moq-wire-crate.md` adds four new published crates
  (`moq-wire-common`, `moq-wire-lite`, `moq-wire-ietf`, `moq-wire`), which will
  push breaking cuts past the 30-minute token limit reliably.

### Approach

1. **Multi-package pre-publish verification outside the OIDC token window**:
   - Add a pre-publish verification step/job ahead of `release-plz release`
     (with no crates.io OIDC token minted yet, using the warm `mbx` Rust cache)
     that determines the publishable workspace crates to be published (or all
     publishable workspace crates via `cargo metadata`) and verifies them in a
     single multi-package `cargo package --locked -p <crate1> -p <crate2> ...`
     invocation so Cargo resolves unpublished sibling versions locally and
     verifies every tarball build before any upload begins.
   - Keep `release-plz release` in a separate subsequent step/job that mints
     its fresh 30-minute OIDC token only after packaging passes and invokes
     `release-plz release --no-verify --git-token "$GITHUB_TOKEN"`, so the
     token covers only tarball upload and crates.io index propagation
     (~3-5 minutes across ~35 crates).
2. **Coordinate with `release-plz-missing-tag-retry.md` & `RELEASE.md`**:
   - Keep `rs/justfile`'s `release` recipe and `.github/workflows/release-rs.yml`
     compatible with [release-plz-missing-tag-retry](/quest/0.22.0/release-plz-missing-tag-retry.md)'s
     post-release tag verification step.
   - Update `RELEASE.md:26` (the crates.io trusted-publishing bullet) to
     document the multi-package pre-verify + `--no-verify` publish flow instead
     of the 25/30-minute manual rerun cliff.
3. **Verify**:
   - Run the multi-package `cargo package` verification recipe locally against
     the workspace (including a local test where a base crate and a dependent
     crate both carry an unpublished minor bump to prove local sibling
     resolution succeeds).
   - Confirm the pinned `release-plz` version in `flake.lock` accepts
     `release-plz release --no-verify` (`release-plz release --help`).
   - Run `actionlint`, `zizmor --offline .github`, and `just check`.

Public API: none. Wire: none.

## Related

- [Verify and retry missing release-plz git tags](/quest/0.22.0/release-plz-missing-tag-retry.md) - edits the same `rs/justfile` `release` recipe and `.github/workflows/release-rs.yml`
- [Move wire protocols and sessions out of moq-net into moq-wire](/quest/0.23/moq-wire-crate.md) - adds 4 crates in `0.23` that would trip the 30-minute OIDC cliff without this fix
