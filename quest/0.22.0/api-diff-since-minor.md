# [M] Add since-minor additions diff mode to just api-diff

## Goal

`just api-diff --since-minor` writes `target/api-diff/report.md` listing every public API addition, newly introduced surface, and break across Rust, JS, and FFI since the last breaking cut snapshot (`moq-net-v<minor>.0` from `version.json`'s `minor`, plus matching `libmoq-v<minor>.0` / `moq-ffi-v<minor>.0` tags for FFI), leaving default `just api-diff`, `--deny`, and `--changed=BASE` behavior unchanged.

## Plan

Settled 2026-12-13 (maintainer, `/quest-plan` recurring API audits): ✅ add a `--since-minor` additions-diff mode to `just api-diff` in `0.22.0` so [audit-api](/quest/0.23/audit-api.md) runs get an exact mechanical diff across Rust, JS, and FFI without ad-hoc scripts (rejected: ad-hoc diff commands in `audit-api.md`'s Plan).

- **CLI flag (`sh/api-diff/run.sh`)**: add `--since-minor`, mutually exclusive with `--deny` and `--changed=BASE` (fail fast with usage error if combined). Keep default `just api-diff`, `--deny`, and `--changed=BASE` untouched so merge-queue and Nightly additive enforcement do not change.
- **Unified cut-snapshot baseline under `--since-minor`**:
  - Read `minor` from `version.json` (fail loud if `null`). Every backend compares against one consistent published snapshot (the last breaking cut, `moq-net-v<minor>.0`), so shared-minor, grouped (`kio`, `kuic`), exempt (`kixel-net`, `qmux`, `@moq/qmux`), and `0.0.x` packages all share one resolvable baseline and off-minor packages never re-list already-audited additions from prior cycles.
  - **Rust**: read every workspace crate's baseline version directly from `git show moq-net-v<minor>.0:Cargo.lock` (matching workspace entries without a `source =` line), then fetch `=<version>` and its features from the crates.io index (already fetched by `sh/api-diff/run.sh`) so the shared baseline manifest always resolves consistently. If a published workspace library crate was absent or unpublished at `moq-net-v<minor>.0` (such as `kixel-net`), classify it as `new` and still generate its current rustdoc JSON so the additions diff renders its entire public API against an empty baseline.
  - **JS**: default `base` to `moq-net-v<minor>.0` (still overridable via `API_DIFF_BASE`), reusing `js/common/api.ts baseline` and `compare js`. Under `--since-minor`, when `compare()` hits a `new` entrypoint (`! -f "$old"`), diff the current `.api.md` against `/dev/null` so every declaration on newly added JS entrypoints appears in `target/api-diff/report.md`.
  - **FFI (`sh/api-diff/ffi.sh`)**: accept `--since-minor <minor>` to select `libmoq-v<minor>.0` and `moq-ffi-v<minor>.0` (falling back to the earliest release tag matching `^<prefix>-v<minor>\.` if `.0` was not published), reusing `compare ffi` which already emits `additions` diffs.
- **Rust additions diff (`sh/api-diff/rustdoc-additions.py`)**: `cargo semver-checks` only reports breaks and leaves pure additions as `unchanged`. Add a compact Python script modeled on `sh/api-diff/reexports.py` (no new Nix or Cargo dependencies) that reads the baseline (or empty for `new` crates) and current rustdoc JSON files `sh/api-diff/run.sh` already generates (`$target/api-diff-baseline/doc/<lib>.json` and `$target/doc/<lib>.json`), renders a deterministic sorted inventory of public API paths and item kinds (modules, structs/fields, enums/variants, traits, functions, inherent/trait methods, type aliases, constants, and public re-exports, ignoring docs, spans, private items, and `#[doc(hidden)]`), and emits a unified diff under `--since-minor` (classifying additions-only crates as `additions` instead of `unchanged`, rendering `new` crates' full inventory, and appending additions alongside any `break` output). Keep rendering focused on paths, item kinds, and field/variant/method names rather than full rustdoc type-AST pretty-printing so rustc toolchain bumps stay low-maintenance.
- **Verification**:
  - Add unit tests in `sh/api-diff/rustdoc-additions.test.py` (modeled on `sh/api-diff/reexports.test.py`) covering added structs/fields, enum variants, methods, re-exports, `new` (empty-baseline) crates, doc-only edits (empty diff), and private/`#[doc(hidden)]` items (ignored), and register it in `sh/gh/test.txt` (`sh/gh/tooling-tests.py` selects it automatically).
  - Run `just gh test` and run `just api-diff --since-minor` against the live `0.22.0` baseline (`moq-net-v0.22.0`) to confirm `target/api-diff/report.md` surfaces real `0.22.x` Rust, JS, and FFI additions (including `new` surfaces such as `kixel-net`) without doc-only or private noise.

## Related

- [Audit additive API changes for better breaking shapes](/quest/0.23/audit-api.md) - primary consumer at the start of each breaking phase
- [Diff CLI flags, env vars, and config keys in just api-diff](/quest/m4/api-diff-cli.md) - complementary surface coverage
- [Diff GStreamer element properties in just api-diff](/quest/parked/api-diff-gst.md) - complementary surface coverage
