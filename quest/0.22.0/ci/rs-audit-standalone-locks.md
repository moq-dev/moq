# [XS] Audit every tracked standalone Cargo.lock in just rs audit

## Goal

Discover every tracked non-root `Cargo.lock` in `just rs audit` and run `cargo deny --manifest-path <dir>/Cargo.toml --locked check advisories` on each, keeping workspace bans root-only and covering discovery and failure propagation with a test fixture.

## Plan

Follow-up from [moq-dev/moq#11817](https://github.com/moq-dev/moq/pull/11817), which found vulnerable `serde_json` and yanked `pin-project-lite` in standalone `Cargo.lock` files even after the root `cargo deny check` passed. `main` currently tracks 6 non-root lockfiles (`bench/cc-sim/Cargo.lock`, `bench/fanout/session/Cargo.lock`, `demo/carla/bridge/Cargo.lock`, `rs/kio/verify/Cargo.lock`, `rs/moq-net/verify-verus/Cargo.lock`, and `rs/moq-relay/verify/Cargo.lock`).

Steps:
- Keep the full root `cargo deny check --show-stats` in `just rs audit` (`rs/justfile:251-252`).
- Mirror `sh/js/audit.sh`'s `git ls-files` lockfile discovery pattern (e.g. via a dedicated script in `sh/rs/audit.sh` called by `just rs audit`) to discover every tracked non-root `Cargo.lock` and run `cargo deny --manifest-path <dir>/Cargo.toml --locked check advisories` for each.
- Keep `[bans]` root-only so `bench/cc-sim` can keep comparing historical QUIC stacks.
- Report every failing lockfile path and fail the combined command if any scan fails.
- Add a repository tooling test (mirroring `sh/js/audit.test.py`, registered in `sh/gh/test.txt` and `quest.toml` per `CONTRIBUTING.md`) with a fixture containing an extra standalone `Cargo.lock` to verify discovery and failure propagation.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: wait for [PR #11817](https://github.com/moq-dev/moq/pull/11817) (`audit-deps`) to merge so all standalone `Cargo.lock` files pass advisories on `main`

## Closes

- [#12062](https://github.com/moq-dev/moq/issues/12062)
