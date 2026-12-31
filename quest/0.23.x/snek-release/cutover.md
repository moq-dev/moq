# [M] Cut release-rs.yml and tooling over to snek release and delete release-plz

## Goal

Cut `.github/workflows/release-rs.yml` (preserving the exact workflow filename `release-rs.yml` and `environment: publish` for crates.io OIDC trusted publishing), `sh/rs/release.sh`, `sh/version.py`, `sh/version.test.py`, `RELEASE.md`, and `flake.nix` from `release-plz` to `snek release {plan, bump, publish}`, keep `just api-diff` for JS and UniFFI bindings until `snek ffi` ships, prove all release and failure/rollback cases offline, and delete `.release-plz.toml`, `sh/release-audit.py`, `sh/rs/verify-packages.py`, and the Nix `release-plz` dependency.

Non-goals: renaming `.github/workflows/release-rs.yml` or moving publishing out of `environment: publish`; replacing `just api-diff` for JS or UniFFI bindings (`moq-ffi` and wrappers) before `snek ffi` ships; public API or wire changes.

## Plan

1. **Cut `.github/workflows/release-rs.yml` (`release-rs.yml:1-176`) and `sh/rs/release.sh` over to `snek release`:**
   - **Preserve OIDC trusted publishing:** Keep the exact workflow filename `.github/workflows/release-rs.yml` (retaining `workflow_dispatch` so manual `release`-branch dispatches keep working) and `environment: publish` (`release-rs.yml:87,136-138`, `RELEASE.md:28`), which every published crate's crates.io trusted publisher registration names.
   - Update `on.push.paths` (`release-rs.yml:19-32`) to replace `.release-plz.toml` and `sh/rs/verify-packages.py` with `snek.toml` and `rattle/**` (plus any updated release helper paths).
   - Keep the two-job split (`verify` without write credentials, then `release` in `environment: publish` with `id-token: write`) so the 30-minute crates.io OIDC token is minted only after tarball verification succeeds:
     - In `verify`: verify every workspace crate version crates.io lacks in **one** `cargo package` invocation (or a proven `snek` equivalent that resolves all unpublished siblings together, matching `RELEASE.md:28` so shared-minor cuts resolve sibling requirements before any publish), plus `snek rs verify-package` for every materialized Rattle crate and dual-license (`LICENSE-APACHE` / `LICENSE-MIT`) checks, all with no write credentials.
     - In `release`: run `sh/rs/release.sh` invoking `snek release publish` via OIDC trusted publishing (or the OIDC token-exchange step settled in [pilot.md](/quest/0.23.x/snek-release/pilot.md), with `--archive` verification where prebuilt tarballs are staged), preserving commit-accurate `<crate>-v<version>` tags pushed safely for GitHub workflow triggers and handling materialized Rattle crates safely on partial-tag recovery (via `snek release publish`'s checksum-verified tag resume or an updated `sh/rs/release-tags.py` that verifies the materialized digest rather than rejecting `dirty: true` unconditionally; retain manual backfill via `just rs release-tags` unless `snek` covers it).
   - Replace `release-plz release-pr` (`sh/rs/release.sh:15`) and the `release-plz-` branch lockfile refresh (`release-rs.yml:147-176`) with the workflow settled in [pilot.md](/quest/0.23.x/snek-release/pilot.md) (`snek release bump` + `post-bump = ["just", "version", "sync-locks"]` and `moq-bot[bot]` PR updates if automated release PRs remain).
   - Keep `just api-diff` untouched for JS and UniFFI bindings (`sh/api-diff/run.sh`, `.github/workflows/queue-build.yml`) until `snek ffi` ships.
2. **Migrate `sh/version.py` (`sh/version.py:391-405`) and `sh/version.test.py` off `release-plz`:**
   - Replace `set_rust`'s `release-plz set-version` call in `sh/version.py:391-405` with the mechanism settled in [pilot.md](/quest/0.23.x/snek-release/pilot.md) so `just version <minor>`, `just version --group <group> <minor>`, and `just version sync-locks` work without `release-plz` installed, preserving atomic rollback on partial failure and `CHANGELOG.md` `stamp_changelog` behavior.
   - Keep `sh/version.py` enforcing consistency between `version.json` and root `snek.toml`'s `[release]` (`groups`, `policy`).
   - Update `sh/version.test.py` to test `snek release` integration offline (replacing `test_release_plz_keeps_manual_cut_despite_breaking_commits` and the fake `release-plz` rollback fixture).
3. **Cover release cases and fail-closed rollback with deterministic offline tests:**
   - Exercise and verify all required scenarios (in `sh/version.test.py` and `sh/rs/` tooling tests):
     - **Unchanged:** `snek release plan` proposes no bumps and `snek release publish --dry-run` is a clean no-op.
     - **Rust-only:** detects semver level via `cargo-semver-checks`, enforces `[release.policy]` / `--max`, keeps unchanged group siblings at their existing patches, and computes dependency publish order.
     - **Rattle-interface:** catches `.rpkg.zst` interface breaks/additions before `rustc` and validates materialized crate tarballs with `snek rs verify-package`.
     - **Mixed:** combines Rust-only, Rattle-backed, grouped (`kio`, `kuic`), and exempt (`kixel-net`, `qmux`) changes while keeping group minors aligned with independent patches and exempt crates independent.
     - **All-siblings-unpublished (shared-minor cut):** verifies a whole-workspace minor cut where every sibling crate version is absent from the registry in one `cargo package` / `snek` verification pass, and confirms a crate depending on a sibling's unreleased change without bumping that sibling fails `verify` before any publish.
     - **Failed publish and rerun:** a mid-batch publish failure rolls back/preserves clean local state, reconciles tags only for published crate versions (including materialized Rattle crates whose `.crate` packaged `src/generated/`), and rerunning skips already-published crates without duplicating work.
     - **Partial tags:** missing `<crate>-v<version>` tags on already-published crates (both ordinary Rust crates and materialized Rattle crates) are reconciled fail-closed without re-publishing or moving older binary/FFI tags backward.
   - Verify fail-closed rollback on any `verify`, `bump`, or `just version` error leaves manifests, lockfiles, and changelogs untouched and publishes nothing.
4. **Delete `release-plz` and clean up Nix, dispatch, scripts, and docs:**
   - Delete `.release-plz.toml`, `sh/release-audit.py`, `sh/release-audit.test.py`, `sh/rs/verify-packages.py`, and `sh/rs/verify-packages.test.py`. Preserve the `crate_licenses` dual-license (`LICENSE-APACHE` / `LICENSE-MIT`) workspace check in `sh/dispatch.d/rust.sh:62,130` via `snek` or a focused standalone check so workspace license verification does not regress.
   - Update `justfile` (`justfile:97` `cargo install` list; `justfile:173-177` `release-audit` invoking `snek release plan` directly) and `rs/manual.just:274-287` (`verify-packages`, `release`, `release-tags`).
   - Remove `release-plz` from `flake.nix:195` (updating `flake.lock` only if required), remove `.release-plz.toml` and `release-plz` from `quest.toml:833`, `sh/dispatch.d/gh.sh:10,15-16`, and `sh/dispatch-query.test.py:267,1061`, and update comments in `.github/actions/rust-cache/action.yml`, `.github/workflows/queue-build.yml`, and `sh/rs/arch.py`.
   - Update `RELEASE.md` (and `quest/README.md` if `release-plz` references remain) to document `snek release {plan, bump, publish}`, `[release]` in root `snek.toml`, OIDC trusted publishing, and partial-publish recovery.
   - Confirm `git grep release-plz` finds no remaining live workflow, script, Nix, or active doc references (outside historical changelogs or archived quest notes).
5. **Verify:** Run `just gh check` (`actionlint`, `zizmor`, `alert.sh check-coverage`), `just gh test`, `just version`, `snek release plan --json`, `snek release publish --dry-run`, `snek rs verify-package`, and `just ci`.

Public API: none. Wire: none.

## Required

- [Shadow-mode snek release pilot and config validation](/quest/0.23.x/snek-release/pilot.md) - validates `[release]` config, shadow diffs against `release-plz`, and settles PR-bot, `set-version`, and tag/release details before cutover

## Closes

- [#15066](https://github.com/moq-dev/moq/issues/15066)

## Related

- [Bump snek toolchain pin to snek-v0.3.0 and refresh mir/ records](/quest/0.23/bump-snek-v0-3-0.md) - prerequisite `snek` pin upgrade
- [Revoke the crates.io token once a release publishes without it](/quest/0.23.x/revoke-crates-token.md) - relies on the same `release-rs.yml` + `environment: publish` OIDC trusted publishing registration
- [Land release through Kixel Quest's guarded candidate instead of GitHub's merge queue](/quest/0.23.x/ci-release-guarded-candidate.md) - `release`-branch landing gate that release PRs must satisfy
