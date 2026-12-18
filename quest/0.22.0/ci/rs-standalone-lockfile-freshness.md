# [S] Check and refresh all tracked standalone Cargo.lock files

## Goal

Every tracked standalone `Cargo.lock` is checked for freshness on manifest changes (without failing on uncached external registry deps) and refreshed by `just fix`, eliminating silent `--locked` drift across benches and verification crates.

Non-goals: merging standalone workspaces (`bench/cc-sim`, `bench/fanout/session`, `demo/carla/bridge`, or the Verus proof workspaces) into the root workspace or root `Cargo.lock`.

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12376](https://github.com/moq-dev/moq/issues/12376)): ✅ add a freshness check covering all 7 tracked non-root `Cargo.lock` files (discovered via `git ls-files`, handling uncached external crates.io dependencies safely on fresh CI runners) whenever workspace manifests change, and refresh stale standalone locks in `just fix` alongside `just rs cargo-nix` (rejected: check-only without `just fix`, 2-lockfile subset, Close).

Today `rs/xtask/src/jobs.rs:102-106` checks only a hardcoded 3-lockfile list (`rs/kio/verify`, `rs/moq-net/verify-verus`, `rs/moq-relay/verify`), leaving the other 4 tracked non-root `Cargo.lock` files (`bench/cc-sim/Cargo.lock`, `bench/fanout/session/Cargo.lock`, `demo/carla/bridge/Cargo.lock`, `rs/kongest/verify/Cargo.lock`) unchecked until someone runs `just bench-cc` or Verus `--locked` and hits drift (as in [moq-dev/moq#12342](https://github.com/moq-dev/moq/pull/12342)).

Approach:
- Replace the hardcoded 3-path loop in `rs/xtask/src/jobs.rs:102-106` with dynamic discovery via `git ls-files '**/Cargo.lock'` (matching `sh/js/audit.sh` and [rs-audit-standalone-locks](/quest/0.22.0/ci/rs-audit-standalone-locks.md)) so all 7 current and any future tracked non-root `Cargo.lock` files are checked automatically whenever workspace manifests change.
- Ensure the freshness check handles external crates.io dependencies absent from the root `Cargo.lock` (e.g. `moq-noq-proto` / `quinn-proto` in `bench/cc-sim/Cargo.toml`, `vstd` in the Verus workspaces) safely on fresh CI runners (using `cargo metadata --locked --format-version 1 --manifest-path ...` without breaking on missing offline caches, or verifying exact offline/online behavior in `sh/dispatch.sh` and CI).
- Wire refreshing stale standalone lockfiles (`cargo update --workspace --manifest-path ...` or targeted refresh when stale, without gratuitously bumping external registry versions) into `just fix` (`rs/justfile` / `sh/dispatch.sh` alongside `fix:cargo_nix`) so a single `just fix` keeps every standalone lockfile in sync after path-dependency manifest changes.
- Add a repository tooling test (registered in `sh/gh/test.txt` and `quest.toml` per `CONTRIBUTING.md`) verifying discovery of all tracked standalone lockfiles, failure on a stale standalone lockfile, and recovery via the refresh path.

Public API: none. Wire: none.

## Closes

- [#12376](https://github.com/moq-dev/moq/issues/12376)

## Related

- [Audit every tracked standalone Cargo.lock in just rs audit](/quest/0.22.0/ci/rs-audit-standalone-locks.md) - sibling `git ls-files` discovery for advisory audits across the same standalone lockfiles
