# [M] Add since-minor additions diff mode to just api-diff

## Goal

`just api-diff --since-minor` writes `target/api-diff/report.md` listing every public API addition and break across Rust, JS, and FFI since the last breaking minor bump (derived from `version.json`'s `minor` for shared-minor packages and each off-minor package's own current minor `.0` release), leaving default `just api-diff`, `--deny`, and `--changed=BASE` behavior unchanged.

## Plan

Settled 2026-12-13 (maintainer, `/quest-plan` recurring API audits): ✅ add a `--since-minor` additions-diff mode to `just api-diff` in `0.22.0` so [audit-api](/quest/0.23/audit-api.md) runs get an exact mechanical diff across Rust, JS, and FFI without ad-hoc scripts (rejected: ad-hoc diff commands in `audit-api.md`'s Plan).

- **CLI flag (`sh/api-diff/run.sh`)**: add `--since-minor`, mutually exclusive with `--deny` and `--changed=BASE` (fail fast with usage error if combined). Keep default `just api-diff`, `--deny`, and `--changed=BASE` untouched so merge-queue and Nightly additive enforcement do not change.
- **Baseline resolution under `--since-minor`**:
  - Read `minor` from `version.json` (fail loud if `null`).
  - **Rust**: from each crate's crates.io index JSON (already fetched by `sh/api-diff/run.sh`), pick the earliest non-yanked release in its current semver-compatible minor (e.g. `0.22.0` for `0.22.x`, `0.1.0` for `kuic` `0.1.x`, `0.8.0` for `qmux` `0.8.x`; for `0.0.x` crates, read the crate's version from `Cargo.toml` at `moq-net-v<minor>.0`, or report `new` if absent then).
  - **JS**: default `base` to `moq-net-v<minor>.0` (still overridable via `API_DIFF_BASE`), reusing the existing `js/common/api.ts baseline` renderer and `compare js` diff which already emit `additions` diffs.
  - **FFI (`sh/api-diff/ffi.sh`)**: accept `--since-minor <minor>` to select `libmoq-v<minor>.0` and `moq-ffi-v<minor>.0` (falling back to the earliest release tag matching `^<prefix>-v<minor>\.` if `.0` was not published), reusing `compare ffi` which already emits `additions` diffs.
- **Rust additions diff (`sh/api-diff/rustdoc-additions.py`)**: `cargo semver-checks` only reports breaks and leaves pure additions as `unchanged`. Add a Python script modeled on `sh/api-diff/reexports.py` (no new Nix or Cargo dependencies) that reads the baseline and current rustdoc JSON files `sh/api-diff/run.sh` already generates (`$target/api-diff-baseline/doc/<lib>.json` and `$target/doc/<lib>.json`), renders a deterministic normalized list of public API items (modules, structs/fields, enums/variants, traits, functions, methods, trait impl items, type aliases, constants, and public re-exports with their signatures, ignoring docs, spans, private items, and `#[doc(hidden)]`), and emits a unified diff under `--since-minor` (classifying additions-only crates as `additions` instead of `unchanged` and including additions alongside any `break` output).
- **Verification**:
  - Add unit tests in `sh/api-diff/rustdoc-additions.test.py` (modeled on `sh/api-diff/reexports.test.py`) covering added structs/fields, enum variants, methods, re-exports, doc-only edits (empty diff), and private/`#[doc(hidden)]` items (ignored), and register it in `sh/gh/test.txt` (`sh/gh/tooling-tests.py` selects it automatically).
  - Run `just gh test` and run `just api-diff --since-minor` against the live `0.22.0` baseline to confirm `target/api-diff/report.md` surfaces real `0.22.x` Rust, JS, and FFI additions without doc-only or private noise.

## Related

- [Audit additive API changes for better breaking shapes](/quest/0.23/audit-api.md) - primary consumer at the start of each breaking phase
- [Diff CLI flags, env vars, and config keys in just api-diff](/quest/m4/api-diff-cli.md) - complementary surface coverage
- [Diff GStreamer element properties in just api-diff](/quest/parked/api-diff-gst.md) - complementary surface coverage
