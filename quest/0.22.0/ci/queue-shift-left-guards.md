# [S] Add diff-scoped cross-OS action smoke and ARM/release guards to main's merge queue

## Goal

`main`'s merge queue catches three cheap, recurring Nightly failure classes before merge without adding full `--all-features` or cross-OS latency to ordinary PRs: (1) `.github/actions/**` edits are smoke-tested on hosted Windows and macOS, (2) touched FFI/plugin crates check target-dependent `c_char`/ARM casts cleanly, and (3) touched `kio` changes compile cleanly under `--release` with warnings denied.

## Plan

Decided 2026-12-12 (maintainer, `/quest-plan` on aggressive Nightly/CI fixing): ✅ add narrow diff-scoped guards only — Windows/macOS hosted smoke on `.github/actions/**` edits plus `c_char`/ARM cast checks on touched FFI/plugin crates, keeping full `--all-features` in Nightly per the 2026-10-31 queue-latency decision in [CI cost and latency](/quest/0.22.0/ci/README.md) (rejected: diff-scoped `--all-features` clippy/nextest on every `main` merge-queue run; leaving `main`'s merge queue unchanged beyond [PR #11336](https://github.com/moq-dev/moq/pull/11336)).

Motivating regressions that landed on `main` and broke Nightly [49036477014](https://github.com/moq-dev/moq/actions/runs/49036477014):
- [moq-dev/moq#11379](https://github.com/moq-dev/moq/pull/11379) broke `.github/actions/just` on Windows (`unzip: command not found`), failing 8 Nightly jobs.
- [moq-dev/moq#11026](https://github.com/moq-dev/moq/pull/11026) added `as u8` casts on `c_char` in `rs/moq-audio/src/filter/plugin/host/vst3.rs` that passed x86_64 (`i8`) and failed `ubuntu-24.04-arm` (`u8`) with `clippy::unnecessary_cast`.
- [moq-dev/moq#10993](https://github.com/moq-dev/moq/pull/10993) left `clippy::extra_unused_type_parameters` in `rs/kio/src/order.rs` under `#[cfg(not(debug_assertions))]`, breaking release builds (`x11 / SHM and GetImage`).

Implementation guidance:
1. **`.github/actions/**` cross-OS smoke:** in `.github/workflows/queue.yml` (using a diff output from `queue-build.yml`, as `nvidia` does today), trigger a tiny hosted `windows-latest` + `macos-latest` smoke job that runs `.github/actions/just` (and `just --version`, plus `jq` LF sanity) only when the merge group's diff touches `.github/actions/**` or Windows/macOS action helper scripts. Skip on all other PRs so normal queue latency is untouched; keep `queue.yml` read-only with no write secrets.
2. **`c_char`/ARM cast check:** add a narrow, fast guard in `just ci` (or `rs/justfile` clippy/lint config) so code touching FFI/plugin crates (such as `moq-audio` plugin hosts, `libmoq`, `moq-ffi`) catches signed/unsigned `c_char` mismatches on `x86_64` before hitting `ubuntu-24.04-arm` — for example via `cargo clippy --target aarch64-unknown-linux-gnu` if the target/std is cheap in the dev shell, or a targeted clippy/static check (measure wall time on a touched-crate diff and keep it under a few seconds).
3. **`--release` warning catch for `#[cfg(not(debug_assertions))]`:** when `rs/kio/` changes, run `cargo clippy --locked -p kio --release --all-targets -- -D warnings` (or a small `--release` check for crates with `#[cfg(debug_assertions)]` splits) inside `just ci`'s diff-scoped check so release-only lint failures cannot slip past dev-profile CI.

Verify each guard catches a deliberately broken variant (missing `unzip`/bad action script, `c_char as u8`, unused release generic) and skips cleanly on unrelated diffs. Run `just gh check` and `just ci origin/main`.

Public API: none. Wire: none.

## Related

- [Fix missing unzip in .github/actions/just on Windows](/quest/0/windows-just-unzip.md) - motivating Windows action regression
- [Fix ARM vst3.rs clippy casts and build test_plugins in rs features test](/quest/0/vst3-arm-casts-and-fixture.md) - motivating ARM `c_char` regression
- [Fix unused type parameter warning in kio::order::acquire under --release](/quest/0/kio-order-release-warning.md) - motivating release-only warning regression
- [Run diff-scoped api-diff in main's merge queue during additive phase](/quest/0.22.0/queue-api-diff.md) - sibling shift-left queue guard
