# [XS] Backport #11817 Rust parser and lockfile security fixes onto release

## Goal

Backport only the patch-safe Rust lockfile and security fixes from [PR #11817](https://github.com/moq-dev/moq/pull/11817) (`serde_json` >= 1.0.157, paired `owned_ttf_parser` >= 0.25.3 + `ab_glyph` >= 0.2.33, yanked `serde` / `pin-project-lite` replacements, and regenerated `nix/Cargo.nix`) onto `release` per `RELEASE.md`, then delete this quest on `main`.

## Plan

Follow-up from [moq-dev/moq#11817](https://github.com/moq-dev/moq/pull/11817), following the same release-port pattern as `/quest/0.22.0/release-rs-port-10848.md`. On `release` (`2942b7c200`), `Cargo.lock` still resolves vulnerable `serde_json` 1.0.154 (`RUSTSEC-2026-0649`, `-0650`, `-0659`) and `owned_ttf_parser` 0.25.1.

Steps:
- Open a PR targeting `release` that applies only the patch-safe Rust lockfile updates from PR #11817:
  - Update affected locks to `serde_json` >= 1.0.157 and pair `owned_ttf_parser` >= 0.25.3 with `ab_glyph` >= 0.2.33 (per the maintainer decision on [PR #11817](https://github.com/moq-dev/moq/pull/11817#issuecomment-7714900395), because [owned-ttf-parser#20](https://github.com/alexheretic/owned-ttf-parser/issues/20) requires matching caller changes).
  - Replace remaining yanked `serde` trio and `pin-project-lite` entries with compatible releases past cooldown.
  - Regenerate the `release` branch's `nix/Cargo.nix` (note `release` still keeps the plan at `nix/Cargo.nix` until the next cut).
  - Explicitly exclude PR #11817's breaking Python 3.11 floor bump from the `release` backport.
- Verify per `RELEASE.md`: run `cargo deny check`, `just gate`, and `just api-diff --deny` on the `release` PR.
- Once the `release` backport PR merges, remove this quest file in a deletion-only PR into `main` so [#12065](https://github.com/moq-dev/moq/issues/12065) closes cleanly.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: wait for [PR #11817](https://github.com/moq-dev/moq/pull/11817) (`audit-deps`) to merge to `main`

## Closes

- [#12065](https://github.com/moq-dev/moq/issues/12065)
