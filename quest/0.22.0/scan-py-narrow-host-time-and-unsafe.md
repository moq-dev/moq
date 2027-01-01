# [S] Narrow scan.py host-time ratchet to non-test code and drop regex undocumented-unsafe

## Goal

Remove high-churn, low-signal lint noise introduced in [#15127](https://github.com/moq-dev/moq/pull/15127) (`9bf7750485`) while keeping its high-value workspace Clippy guards, `reqwest-client`, and `pin-in-kio-wait` ratchets intact:

1. Restrict `sh/rs/scan.py`'s `host-time` ratchet to non-test files (`non_test_files`), deleting ~120+ legitimate real-socket integration test rows from `sh/rs/host-time.allow` (leaving only non-test debt, if any).
2. Remove the brittle regex `undocumented-unsafe` ratchet and `sh/rs/undocumented-unsafe.allow` from `sh/rs/scan.py` (workspace `clippy::undocumented_unsafe_blocks = "warn"` remains enforced on all other crates, and `rs/{moq-video,moq-audio,kuic-sock}` continue using scoped crate-level `#![cfg_attr(..., expect(clippy::undocumented_unsafe_blocks))]` until their unsafe docs are completed).
3. Fix the unconditional `#![expect(clippy::undocumented_unsafe_blocks)]` trap in `rs/moq-audio/src/lib.rs:1-4` (either document the single Linux default-feature unsafe block in `rs/moq-audio/src/format.rs` and gate `#![expect(...)]` on the platform features that actually have undocumented unsafe blocks, matching `rs/moq-video/src/lib.rs`, or switch to feature-gated `cfg_attr`).
4. Fix the verified regex edge cases in `sh/rs/scan.py`:
   - Allow Rust attributes (`#[inline]`, `#[cfg(...)]`, `#[allow(...)]`) between `// scan:allow(error-branch, ...)` and the annotated item (`sh/rs/scan.py:472-477`).
   - Support turbofish methods (`.foo::<T>()`) in `timed_builder`, multi-line `let c =\n reqwest::Client::new();` markers, and aliased `ClientBuilder` / `reqwest::get` imports in `reqwest_clients` (`sh/rs/scan.py:308-351`).
   - Match bare imported `wait(...)` / `wait_until(...)` in `pin_in_kio_wait` (`sh/rs/scan.py:354-361`) when imported from `kio`.

Non-goals: reverting `#15127`'s workspace Clippy rules in `Cargo.toml` / `clippy.toml` (`await_holding_lock`, `await_holding_invalid_type`, `serde_json::Map::remove*`, `allow_attributes_without_reason`, `undocumented_unsafe_blocks`), reverting `reqwest-client` or `pin-in-kio-wait`, or documenting all legacy unsafe blocks across `moq-video` / `moq-audio` / `kuic-sock`.

## Plan

Decided 2027-01-01 (maintainer, 24h PR audit `/quest-plan`): ✅ narrow `host-time` to non-test code and drop the regex `undocumented-unsafe` ratchet while keeping `#15127`'s Clippy guards, `reqwest-client`, and `pin-in-kio-wait`, and fix `rs/moq-audio`'s `#![expect]` trap (rejected: reverting `host-time` and `undocumented-unsafe` completely; keeping `#15127` as-is).

### Steps

1. **`sh/rs/scan.py` & allowlists:**
   - Move `add("host-time", rel, host_time(text))` into the `non_test_files(root, None)` loop (skipping `rs/kio/src/clock/`), regenerate `sh/rs/host-time.allow` with `python3 sh/rs/scan.py --write` (removing all test-file rows; delete the file if empty if `ratchet` allows, or keep zero-entry header per `reqwest-client.allow`).
   - Remove the `undocumented-unsafe` ratchet entry, `UNSAFE_BLOCK`, and `undocumented_unsafe()` from `sh/rs/scan.py`, and delete `sh/rs/undocumented-unsafe.allow`.
   - Fix `marked_scope()` to skip leading `#[...]` attributes after `// scan:allow(error-branch, ...)`, fix `timed_builder()` / `reqwest_clients()` for turbofish, multi-line statements, and aliased `ClientBuilder`/`get`, and detect bare `use kio::{wait, wait_until}` in `pin_in_kio_wait()`.
2. **`rs/moq-audio/src/lib.rs`:**
   - Audit which features actually trigger `clippy::undocumented_unsafe_blocks` in `rs/moq-audio` (on Linux default features, only `rs/moq-audio/src/format.rs` currently keeps `#![expect(clippy::undocumented_unsafe_blocks)]` fulfilled).
   - Document `rs/moq-audio/src/format.rs`'s unsafe block (or scope `#![cfg_attr(..., expect(clippy::undocumented_unsafe_blocks))]` to the features that actually need it) so adding a `// SAFETY:` comment on Linux does not trigger `unfulfilled_lint_expectations`.
3. **Tests & verification:**
   - Update `sh/rs/scan.test.py` covering non-test-only `host-time`, `#[attr]` under `scan:allow(error-branch, ...)`, `reqwest-client` turbofish/aliased imports, and bare `pin_in_kio_wait`, and dropping `undocumented-unsafe` cases.
   - Run `python3 sh/rs/scan.test.py`, `python3 sh/rs/scan.py`, `just rs fast moq-audio`, and `just ci`.

Public API: none. Wire: none.

## Related

- [moq-dev/moq#15127](https://github.com/moq-dev/moq/pull/15127) - introduced `host-time`, `undocumented-unsafe`, `reqwest-client`, `pin-in-kio-wait`, and workspace Clippy guards
- [moq-dev/moq#15077](https://github.com/moq-dev/moq/pull/15077) - introduced inline `scan:allow(error-branch, ...)` markers
