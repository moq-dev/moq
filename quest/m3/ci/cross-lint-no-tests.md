# [XS] Drop test targets from cross-target clippy (check rs_cross)

## Goal

`sh/rs/cross-lint.sh` runs cross-target clippy for `aarch64-apple-darwin` and `x86_64-pc-windows-msvc` on library, binary, and example targets instead of `--all-targets`, cutting about three quarters of `check rs_cross` CPU (~15% of every local `just check` and `just ci`) while still catching macOS and Windows library/binary breaks locally and leaving platform-gated test-target breaks to the Nightly native lanes.

## Plan

Decided 2026-12-02 (maintainer, `/quest-import` of [moq-dev/moq#10420](https://github.com/moq-dev/moq/issues/10420)): ✅ drop `--all-targets` from `sh/rs/cross-lint.sh` (linting `--lib --bins --examples`) so `check rs_cross` stays fast in both local `just check` and the gate (rejected: keeping `--all-targets` and running `rs_cross` only in `just ci` / the merge gate).

Measured across 81 local `just check` / `just ci` runs on a 32-core host: `check rs_cross` took 23% of total check CPU (mean 6.6 CPU-min/run), and `--test` targets made up 79% of sampled `clippy-driver` time (1.81 of 2.29 core-hours).

Guidance:

- Replace `--all-targets` in `sh/rs/cross-lint.sh` with library, binary, and example targets that still work when the selection holds only bin-only crates (`moq-cli`, `moq-boy`, `moq-bench`, `uniffi-bindgen` have no lib target, and `cargo clippy --lib` fails with "no library targets found" when `sh/rs/select.sh` passes one alone): e.g. pass `--lib` only when a selected package has a library. Update the `--all-targets` required-features note in `sh/rs/select.sh` (around lines 397-403), and check whether any callers pass conflicting target flags or assume test targets are cross-linted.
- Update the header comment in `sh/rs/cross-lint.sh` to state that test targets are covered by the Nightly macOS and Windows lanes.
- Measure `just check` CPU time before and after on a representative crate selection and record the delta in the PR.

Public API: none. Wire: none.

## Closes

- [#10420](https://github.com/moq-dev/moq/issues/10420)
