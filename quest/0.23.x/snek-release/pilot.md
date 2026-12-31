# [M] Shadow-mode snek release pilot and config validation

## Goal

Add `[release]` configuration to root `snek.toml` aligned with `version.json`, wire non-publishing `snek release plan` and `snek rs verify-package` shadow checks into `just release-audit` and dry-run CI across the full Rust + Rattle workspace, diff proposed versions, dependency publish ordering, and packaged tarballs against `release-plz`, settle how `moq` replaces `release-plz release-pr` and `release-plz set-version`, and file any missing upstream capabilities in `kixel-ai/snek` before cutover.

Non-goals: publishing or tagging crates with `snek release publish`; changing `.github/workflows/release-rs.yml`'s live publish path; deleting `.release-plz.toml`, `sh/release-audit.py`, `sh/rs/verify-packages.py`, or the Nix `release-plz` dependency (owned by [cutover.md](/quest/0.23.x/snek-release/cutover.md)); replacing `just api-diff` for JS or UniFFI bindings before `snek ffi` ships.

## Plan

1. **Add `[release]` config to root `snek.toml` (`snek.toml:1-27`) mapped from `version.json`:**
   - Configure `[release]` using `snek`'s kebab-case root manifest schema (`groups`, `policy`, `post-bump`, `check`, leaving `[release.ffi]` unset until `snek ffi` replaces UniFFI):
     - Map `version.json`'s `groups.rust` (`kio = ["kio", "kio-macros"]`, `kuic = ["kongest", "kuic", "kuic-sock"]`) and the shared-minor MoQ Rust crates into `[release.groups]` **only if** `snek` groups share `MAJOR.MINOR` with independent per-crate patch versions (`RELEASE.md:41-44`, never lockstep patch bumps); if `snek` locks full versions across a group, leave crates out of `[release.groups]` and file the gap upstream. Keep `version.json`'s `exemptions.rust` (`kixel-net`, `qmux`) and unpromoted `0.0.x` experiments ungrouped so they version independently.
     - Map `version.json`'s `phase` (`additive` or `breaking`) into `[release.policy]` (`default = "additive"` during `0.23.x`, tightenable via `--max`; `breaking` during breaking cycles).
     - Set `post-bump = ["just", "version", "sync-locks"]` so `snek release bump` refreshes standalone `Cargo.lock` files alongside workspace manifests.
   - Add a consistency check in `sh/version.py` (covered by `sh/version.test.py`) ensuring `snek.toml`'s `[release.groups]` and `[release.policy]` cannot drift from `version.json` (including `version.json`'s rule promoting `0.0.x` library dependencies into the shared minor).
2. **Wire non-publishing shadow runs into `just release-audit` and dry-run CI:**
   - Extend `sh/release-audit.py` (`justfile:176-177`) so `just release-audit [REV]` runs `snek release plan --json` (and `snek release plan --candidate <REV>` when auditing a candidate against `release`) alongside `release-plz update` in a clean scratch clone under `.tmp/`, leaving the caller's checkout untouched and publishing nothing.
   - Add a non-publishing dry-run CI step running `snek release plan --json` and `snek rs verify-package` over every materialized Rattle-backed Rust crate alongside `sh/rs/verify-packages.py`, checking offline `cargo check` / `cargo test` with `snek` removed from `PATH`, tarball size under crates.io's 10 MiB limit, and dual-license (`LICENSE-APACHE` / `LICENSE-MIT`) inclusion.
3. **Diff `snek release` outputs against `release-plz` over the full workspace:**
   - Compare proposed versions, dependency publish ordering, unchanged-crate behavior, single-crate patch independence inside groups (confirming a one-crate fix does not bump unchanged siblings in `[release.groups]`), Rattle `.rpkg.zst` interface semver detection, and packaged `.crate` tarballs across every publishable crate (shared-minor MoQ crates, `kio` and `kuic` groups, exempt `kixel-net` and `qmux`, and materialized Rattle crates).
   - Compare `snek release plan --max additive` and `--max breaking` against `just api-diff --deny` on representative additive, breaking, and reverted-`!` diffs (`RELEASE.md:21`) to confirm zero missed breaks and no unintended minor bumps.
4. **Settle workflow replacements and file upstream `kixel-ai/snek` gaps before cutover:**
   - **Release PR and standalone lockfile refresh:** Because `kixel-ai/snek` `m20` dropped built-in GitHub PR-bot automation (`run`/`verify`), settle the exact replacement in `moq-dev/moq` for `release-plz release-pr` (`sh/rs/release.sh:15`) and the post-PR standalone lockfile refresh (`.github/workflows/release-rs.yml:147-176`) while preserving `moq-bot[bot]` authorship, `queue-pr.yml` / guarded-candidate landing compatibility, and no unintended third-party `Cargo.lock` upgrades (`.release-plz.toml:6`).
   - **Explicit shared and group minor cuts (`sh/version.py:391-405`):** Settle how `sh/version.py` replaces `release-plz set-version` for manual `just version <minor>` and `just version --group <group> <minor>` breaking cuts (updating crate versions, workspace dependency requirements, lockfiles, and `CHANGELOG.md` `stamp_changelog` headings) with atomic rollback on failure.
   - **OIDC trusted-publishing exchange:** Verify that the pinned `snek` release's `snek release publish` exchanges GitHub Actions OIDC (`ACTIONS_ID_TOKEN_REQUEST_URL` / `ACTIONS_ID_TOKEN_REQUEST_TOKEN`) for a crates.io trusted-publishing token on `moq-dev/moq`, `release-rs.yml`, and `environment: publish` without `CARGO_REGISTRY_TOKEN` (and handles crates.io's 30-minute token expiry across full-workspace publishes); otherwise settle on an explicit OIDC exchange step in `release-rs.yml` or file the gap upstream before cutover.
   - **Tags, GitHub Releases, materialized-crate tag recovery, and changelogs:** Verify `snek release publish`'s tag naming (`<crate>-v<version>`), per-tag push behavior (GitHub suppresses workflow triggers when >3 tags push at once; see `sh/rs/release-tags.py:100`), GitHub Release creation (currently disabled via `git_release_enable = false` in `.release-plz.toml:7` so tag-triggered binary and FFI workflows own release assets), partial-tag recovery, and changelog workflow against `moq`'s downstream tag-triggered workflows (`release-py-ffi.yml`, `release-swift-ffi.yml`, `release-go-ffi.yml`, `release-kt-ffi.yml`, and binary releases). Specifically settle tag recovery for materialized Rattle crates whose gitignored `src/generated/` causes `cargo package --allow-dirty` to record `dirty: true` in `.cargo_vcs_info.json` (which `sh/rs/release-tags.py:88-89` currently refuses): verify whether `snek release publish`'s checksum-verified tag resume covers materialized crates cleanly (and how manual backfill works) or update `sh/rs/release-tags.py` to verify a clean commit plus materialized archive digest instead of unconditionally rejecting `dirty: true`.
   - **File upstream gaps:** File any missing OIDC-exchange, workspace-group (independent patches or dynamic promotion), changelog, tag-push, `--no-github-release`, `set-version`, or PR-workflow capabilities as verified issues in `kixel-ai/snek` (naming `moq-dev/moq` PR context, use-case, and alternatives) and update [cutover.md](/quest/0.23.x/snek-release/cutover.md) with the settled answers and any upstream `## Waiting` gates before completing this quest.
5. **Verify:** Run `just release-audit`, `just version`, `just gh test` (`sh/release-audit.test.py`, `sh/version.test.py`), `snek release plan --json`, `snek rs verify-package`, and `just ci`.

Public API: none. Wire: none.

## Required

- [Bump snek toolchain pin to snek-v0.3.0 and refresh mir/ records](/quest/0.23/bump-snek-v0-3-0.md) - updates the synchronized `snek` pin, kebab-case `snek.toml` schema, and `mir/` records that `[release]` builds on

## Waiting

- kixel-ai/snek: publish a snek release carrying PRs #685, #781, and #805 (expected in snek-v0.3.0; check: snek release --help and snek ffi publish --help succeed on the pinned snek release)

## Related

- [#15066](https://github.com/moq-dev/moq/issues/15066) - tracking issue (closed by [cutover.md](/quest/0.23.x/snek-release/cutover.md))
- [Cut release-rs.yml and tooling over to snek release and delete release-plz](/quest/0.23.x/snek-release/cutover.md) - stage 2 cutover gated on this pilot
