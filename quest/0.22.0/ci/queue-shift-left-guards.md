# [S] Add diff-scoped cross-OS action smoke and c_char/ARM cast guard

## Goal

Catch two cheap, recurring Nightly failure classes without adding full `--all-features` latency or hosted-runner waits to `main`'s self-hosted merge queue: (1) `.github/actions/**` edits are smoke-tested on hosted Windows and macOS immediately on push to `main` (without waiting 24 hours for Nightly or putting `queue.yml` behind GitHub's hosted macOS cap), and (2) `just ci` catches raw `c_char` `as u8`/`as i8` casts in FFI and plugin crates before they hit `ubuntu-24.04-arm`.

## Plan

Decided 2026-12-12 (maintainer, `/quest-plan` on aggressive Nightly/CI fixing): ✅ add narrow diff-scoped guards only: Windows/macOS hosted smoke on `.github/actions/**` edits plus a `c_char`/ARM cast check on touched FFI/plugin crates, keeping full `--all-features` in Nightly per the 2026-10-31 queue-latency decision in [CI cost and latency](/quest/0.22.0/ci/README.md) (rejected: diff-scoped `--all-features` clippy/nextest on every `main` merge-queue run; leaving CI unchanged beyond [PR #11336](https://github.com/moq-dev/moq/pull/11336)).

Motivating regressions that landed on `main` and broke Nightly [49036477014](https://github.com/moq-dev/moq/actions/runs/49036477014):
- [moq-dev/moq#11379](https://github.com/moq-dev/moq/pull/11379) broke `.github/actions/just` on Windows (`unzip: command not found`), failing 8 Nightly jobs.
- [moq-dev/moq#11026](https://github.com/moq-dev/moq/pull/11026) added `as u8` casts on `c_char` in `rs/moq-audio/src/filter/plugin/host/vst3.rs` that passed x86_64 (`i8`) and failed `ubuntu-24.04-arm` (`u8`) with `clippy::unnecessary_cast`.

Implementation guidance:
1. **Asynchronous `.github/actions/**` cross-OS smoke (`push: [main]`):** per `CONTRIBUTING.md` and `.github/workflows/queue.yml:25-30`, `main`'s merge queue runs strictly on self-hosted `public` runners and never waits on hosted runner capacity, and PRs run no CI. Add a small, read-only workflow triggered on `push: branches: [main]` path-filtered to `.github/actions/**` (matching `cache.yml`'s `push: [main]` pattern) plus `workflow_dispatch`, running `.github/actions/just` (`just --version` and `jq` LF sanity) on `windows-latest` and `macos-latest`, and register it in `.github/workflows/alert.yml` (`just gh check`). It catches broken actions within ~2 minutes of landing instead of waiting for Nightly, with zero impact on merge-queue latency.
2. **Cheap `c_char`/ARM cast guard in `just ci`:** add a fast (<1 s) static lint in `just ci` (for example a small `ast-grep` rule or script check under `sh/rs/` invoked when FFI/plugin crates such as `moq-audio`, `libmoq`, or `moq-ffi` change) that rejects raw `as u8`/`as i8` casts on `c_char` / `TUID` values in favor of portable conversions like `.to_ne_bytes()[0]`, avoiding a multi-minute cold cross-target `cargo clippy --target aarch64-unknown-linux-gnu` rebuild on the serial merge queue.

Verify each guard catches a deliberately broken variant (missing `unzip`/broken action step, `c_char as u8`) and skips cleanly on unrelated diffs. Run `just gh check` and `just ci origin/main`.

Public API: none. Wire: none.

## Related

- [Fix missing unzip in .github/actions/just on Windows](/quest/0/windows-just-unzip.md) - motivating Windows action regression
- [Fix ARM vst3.rs clippy casts and build test_plugins in rs features test](/quest/0/vst3-arm-casts-and-fixture.md) - motivating ARM `c_char` regression
- [Run diff-scoped api-diff in main's merge queue during additive phase](/quest/0.22.0/queue-api-diff.md) - sibling shift-left queue guard
