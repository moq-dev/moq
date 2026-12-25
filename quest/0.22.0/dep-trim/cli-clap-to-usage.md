# [S] Migrate moq-shaper and xtask off clap onto usage-rs

## Goal

`moq-shaper` and `rs/xtask` migrate from `clap 4` (`derive`) onto `usage-rs`,
matching the other 7 workspace CLIs, while preserving all existing CLI flags, short
flags, defaults, subcommands, and environment variables used by `bench` and `test/`.
All direct `clap` dependencies are removed from root `Cargo.toml`, `rs/moq-shaper`,
and `rs/xtask`, cutting 14 crates (including `clap_derive`) from `moq-shaper` and
`xtask`.

Non-goals: touching standalone external-workspace `test/smoke/clients/cloudflare`,
removing transitive `clap` pulled by `cbindgen` (`rs/libmoq`) or `uniffi`'s opt-in
`cli` feature (`rs/uniffi-bindgen`), or changing any `moq-shaper` / `xtask` CLI
behavior.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` dependency audit): ✅ migrate
`rs/moq-shaper` and `rs/xtask` off `clap` onto `usage-rs` so every workspace CLI
uses one parser and all direct `clap` dependencies leave root `Cargo.toml`
(rejected: keeping `clap` alongside `usage-rs` for two internal binaries).

Implementation:

1. Port `rs/moq-shaper/src/main.rs` (`clap::Parser` and `clap::ValueEnum`) to
   `usage_rs::Args` / `usage_rs::parse`, preserving every flag, short option,
   value enum, default, range check, and env var invoked by `test/ts/run.sh`,
   `test/audio-quality/run.sh`, `rs/moq-shaper/tests/`, and `moq-dev/bench`.
2. Port `rs/xtask/src/{main,jobs,harness,ports,sdk}.rs` (`clap::Parser`,
   `clap::Subcommand`, `clap::Args`, and `ports.rs`'s `1024..` range validation)
   to `usage_rs`.
3. Remove `clap` from root `Cargo.toml:93`, `rs/moq-shaper/Cargo.toml:25`, and
   `rs/xtask/Cargo.toml:12` (leaving standalone `test/smoke/clients/cloudflare`
   untouched). Regenerate `Cargo.lock`, `rs/workspace-hack/Cargo.toml`, and
   `rs/Cargo.nix`, confirming `moq-shaper` and `xtask` drop 14 crates (`clap`,
   `clap_derive`, `clap_builder`, `clap_lex`, `anstream`, `anstyle*`, `colorchoice`,
   `heck`, `is_terminal_polyfill`, `once_cell_polyfill`, `utf8parse`). Note:
   transitive `clap` remains in `Cargo.lock` via `cbindgen` (`rs/libmoq`) and
   `uniffi` (`rs/uniffi-bindgen` `cli` feature), so `cargo hakari generate`
   determines whether `workspace-hack` still retains a unified `clap` entry.
4. Add/run CLI parse tests covering all `moq-shaper` and `xtask` subcommands and
   flags, run `cargo nextest run -p moq-shaper -p xtask`, and run `just ci`.

Public API: none (both crates are `publish = false`). Wire: none.

## Related

- [Replace s3s and s3s-fs dev-dependencies in moq-archive with axum fake](/quest/0.22.0/dep-trim/archive-drop-s3s.md) - removes `s3s-test`'s transitive `clap` edge from `moq-archive` tests
