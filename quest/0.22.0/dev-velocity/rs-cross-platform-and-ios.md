# [S] Narrow CI_STRICT cross-lint to platform crates, drop bench features, parallelize iOS

## Goal

`just rs cross` (`rs_cross`) filters to `platform_crates()` under `CI_STRICT=1`
as well as locally, stops enabling bench-only `_fuzz` features that
`cross-lint.sh` never compiles, runs the `aarch64-apple-ios` check in parallel
with macOS/Windows, and reuses the pinned `.#rust-cross` Nix out-link when
`flake.nix` and `flake.lock` are unchanged.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan`): ✅ apply `platform_crates()`
filtering under `CI_STRICT=1` as well as locally (checking the 24
platform-naming crates and any library dependency they pull in, while letting
nightly `platform.yml` cover pure platform-agnostic leaf binaries such as
`moq-boy` and `uniffi-bindgen`) alongside dropping bench-only features and
parallelizing iOS (rejected: keeping all 41 crates under `CI_STRICT=1`).

In consecutive `main` queue runs
([51708048897](https://github.com/moq-dev/moq/actions/runs/51708048897),
[51710685234](https://github.com/moq-dev/moq/actions/runs/51710685234),
[51709045442](https://github.com/moq-dev/moq/actions/runs/51709045442)),
`rs_cross` took **46–51 s** every Rust PR: **28.85 s** (6 hits, **146 misses**)
cross-clippying all 41 crates for macOS + Windows (with bench `_fuzz` features
pulled in by `required_features "$building" all` at `sh/rs/select.sh:502` even
though `sh/rs/cross-lint.sh:95` only passes `--bins --examples --lib`),
followed **serially** by **19.15 s** (0 hits, 6 misses) checking
`aarch64-apple-ios` at `sh/rs/cross-lint.sh:108-110`.

Implementation:

1. **Keep `platform_crates()` active under `CI_STRICT=1`
   (`sh/rs/select.sh:449-466`)**:
   - Remove the `-z "${CI_STRICT:-}"` bypass so both local `just check` and
     `CI_STRICT=1` (`just ci` / merge queue) filter selected crates through
     `platform_crates()` (24/41 crates; editing a platform-agnostic library
     such as `moq-hls` or `moq-net` still selects platform dependents like
     `moq-cli` / `moq-relay` / `moq-tokio` and compiles that library for macOS
     and Windows).
   - Keep `platform_crates()` accurate (audit that crates naming `libc`/`nix`
     or `tokio::signal::unix` / `tokio::net::UnixStream` are matched).
2. **Exclude bench-only `required-features` in `sh/rs/select.sh:502`**:
   - Add a `bins-examples` mode (or filter `.kind` to `bin`/`example`/`lib`) in
     `required_features()` so `cross` does not turn on bench-only `_fuzz`
     features that `cross-lint.sh` does not compile.
3. **Parallelize iOS check and cache `.#rust-cross` out-link
   (`sh/rs/cross-lint.sh:34-40`, `:95-110`)**:
   - Run the `aarch64-apple-ios` clippy check concurrently with the
     macOS+Windows check using a dedicated target directory (`target/cross-ios`)
     and wait on both processes, propagating any non-zero exit code cleanly.
   - Reuse the existing `target/nix-rust-cross` symlink when it exists and
     matches a combined stamp of `flake.nix` (where `rust-cross`'s version and
     targets live at `flake.nix:92,814`) and `flake.lock` instead of invoking
     `nix build` on every run.
4. **Verify**:
   - Update `sh/rs/select.test.py` and `CONTRIBUTING.md` (if it describes
     `CI_STRICT` cross-linting all crates) to match the settled behavior.
   - Measure `quest gate env CI_STRICT=1 just rs cross-lint-changed origin/main`
     before and after, and run `just gh test` and `just ci`.

Public API: none. Wire: none.

## Hosts

- nix - builds `.#rust-cross` through Nix

## Related

- [/quest/0.22.0/dev-velocity/rs-select-narrow-tests-and-dedup-checks.md](/quest/0.22.0/dev-velocity/rs-select-narrow-tests-and-dedup-checks.md) - also edits `sh/rs/select.sh`
