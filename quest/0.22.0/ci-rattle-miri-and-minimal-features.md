# [S] Run diff-scoped Rattle Miri, minimal-feature checks, and nightly fuzz smoke

## Goal

Close the three async verification gaps that recently leaked release blockers into `quest/0/` (`#14926` Rattle Miri failure, `#14909`/`#14947` `--no-default-features --all-targets` break) and weekly-only fuzz lag: (1) run diff-scoped `just rattle-rust miri` in `just ci` for affected translated harnesses (`rattle/parity` and `rattle/*_cases`), (2) run `--no-default-features --all-targets` (or `--lib` where tests require default features) on affected library crates in `just ci`, and (3) add a short nightly fuzz smoke lane across parser and wire targets while keeping deep 5-15 minute runs in Weekly.

Non-goals: running full workspace `--all-features` tests in the merge queue (stays in Weekly release), replacing Weekly's deep fuzzing and full `rs miri-seeds` sweeps, or changing public APIs or wire formats.

## Plan

Decided 2026-12-29 (maintainer, `/quest-plan` vision/agents audit):
- ✅ Gate diff-scoped Rattle Miri and minimal-feature checks in `just ci` and add short nightly fuzz coverage so parser, Miri, and feature-flag regressions catch on the PR or within 24 hours instead of weekly (rejected: keeping all three in Nightly/Weekly only).

### Steps

1. **Diff-scoped `rattle-rust miri` (`sh/rattle-rust.sh` + `sh/dispatch.d/rattle.sh`):**
   - Extend `sh/rattle-rust.sh` to accept optional crate name(s) (`just rattle-rust miri [crate...]`) so `just ci` runs Miri only on the harnesses in its `crates` list (`parity` and each `*_cases`) that a changed `rattle/` crate reaches, keeping runtime fast while catching missing `miri` marks (`#14926`) and UB before landing.
   - Wire as a `strict` Linux check in `sh/dispatch.d/rattle.sh` (cached in `quest.toml`), skipping cleanly when nightly `miri` is absent locally and failing closed under `CI_STRICT` on Linux (or using the flake's pinned nightly with `miri`/`rust-src`).
2. **Diff-scoped `--no-default-features` check (`sh/rs/select.sh` + `sh/dispatch.d/rust.sh`):**
   - For affected library crates that support `--no-default-features --all-targets` (including `moq-hls`, `moq-rtmp`, `moq-webrtc`, and the isolated libraries in `rs/justfile`'s `features isolated` shard), run `CARGO_BUILD_WARNINGS=deny cargo check --locked -p <crate> --no-default-features --all-targets` (or `--lib` for crates whose test targets explicitly require default features, documented in one explicit list) under `just ci` (`CI_STRICT`).
   - Verify that `#14909`'s missing `#[cfg(feature = "server")]` test gate in `moq-hls` fails immediately under `just ci`.
3. **Short nightly fuzz smoke (`.github/workflows/nightly.yml` or `suite-tests.yml`):**
   - Add a bounded nightly fuzz pass (e.g., 60 s per target, sharded across a few runners with corpus caching shared with Weekly) covering the 53 targets in `.github/workflows/suite-weekly.yml` so hostile-input parser/wire regressions surface within 24 hours rather than 7 days.
   - Keep `sh/gh/test-inventory.py` and `sh/gh/workflow-security.test.ts` green.
4. **Verify:**
   - Run `python3 sh/quest-tasks.test.py`, `just gh test`, and `just ci`.

Public API: none. Wire: none.

## Related

- [Run diff-scoped Verus, Kani, and Agda formal proofs in just ci](/quest/0.22.0/ci-diff-scoped-formal-proofs.md) - sibling formal-proof merge gates
- [#14973](https://github.com/moq-dev/moq/pull/14973) - `#14926` Rattle Miri regression that motivated gating Miri in `just ci`

## Hosts

- linux - Rattle Miri and nightly fuzz runs execute on Linux
- x86_64
- aarch64
- nix
