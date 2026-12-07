# [M] Consolidate excluded fuzz crates into one out-of-workspace fuzz crate

## Goal

The 8 `rs/*/fuzz` crates move out of the root Cargo workspace into one standalone `fuzz/` workspace crate whose gitignored `Cargo.lock` is seeded from the root `Cargo.lock` before each fuzz build, removing `no_fuzz` exclude maintenance and compiling shared instrumented dependencies once.

Non-goals: moving fuzzing into the merge queue or dropping stable regression replays inside each crate's unit tests.

## Plan

Imported 2026-12-06 from [moq-dev/moq#10851](https://github.com/moq-dev/moq/issues/10851).

Verified on `main`: root `Cargo.toml:8-19` lists 8 `rs/*/fuzz` members only to share `Cargo.lock`, forcing `rs/justfile:12-16` (`no_fuzz`) and `sh/rs/no-fuzz.sh` to exclude them everywhere.

Steps:
- Create one standalone `fuzz/` crate with `[workspace]` and one `[[bin]]` per fuzz target (thin shims calling each crate's `fuzz` module behind a `fuzz` feature), removing the 8 `rs/*/fuzz` members from root `Cargo.toml` and deleting `no_fuzz` / `sh/rs/no-fuzz.sh`.
- Gitignore `fuzz/Cargo.lock` and have `sh/rs/fuzz.sh` seed it from the root `Cargo.lock` before invoking `cargo fuzz --fuzz-dir fuzz`, ensuring `CARGO_TARGET_DIR` / `mbx` alignment and preserving committed corpora and stable regression tests.
- Coordinate with [Share instrumented builds across Nightly fuzz targets](/quest/m4/ci-fuzz-shared-builds.md) so Nightly compiles the unified fuzz crate once per batch instead of 27+ times.

Public API: none. Wire: none.

## Closes

- [#10851](https://github.com/moq-dev/moq/issues/10851)

## Related

- [Share instrumented builds across Nightly fuzz targets](/quest/m4/ci-fuzz-shared-builds.md) - Nightly fuzz build sharing ([#10258](https://github.com/moq-dev/moq/issues/10258))
