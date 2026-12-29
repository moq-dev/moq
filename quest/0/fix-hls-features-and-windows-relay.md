# [S] Fix moq-hls --no-default-features tests and Windows moq-relay supplied_sockets import

## Goal

Restore the two compilation regressions on `main` caught by Nightly ([#14947](https://github.com/moq-dev/moq/issues/14947)): `rs/moq-hls/src/export/text_tests.rs:215` failing under `just rs features crates` (`--no-default-features --all-targets`, introduced by [#14909](https://github.com/moq-dev/moq/pull/14909)) and `rs/moq-relay/tests/integration/supplied_sockets.rs:9` failing on Windows with denied `unused_imports` for `next_update` (introduced by [#14888](https://github.com/moq-dev/moq/pull/14888)).

Non-goals: changing runtime behavior of `moq-hls` WebVTT export or `moq-relay` supplied sockets, or refactoring `moq-hls` text error handling (tracked in [hls-text-opaque-decode-errors.md](/quest/0.23/hls-text-opaque-decode-errors.md)).

## Plan

Decided 2026-12-29 (maintainer, `/quest-plan` 24h PR audit):
- ✅ Plan both compilation breaks in `quest/0/` so Nightly `features / Features (crates)` and `platform / Windows` return to green immediately.

### Evidence

- Nightly run [52552891936](https://github.com/moq-dev/moq/actions/runs/52552891936) (`features / Features (crates)`):
  - `cargo check --locked -p moq-hls -p moq-rtmp -p moq-webrtc --no-default-features --all-targets` fails with:
    `error[E0599]: no method named token found for struct export::Broadcaster in the current scope` at `rs/moq-hls/src/export/text_tests.rs:215:26` (the `token()` accessor is feature-gated or test-gated only when default/server features are active, whereas `text_tests.rs` compiles unconditionally under `#[cfg(test)]`).
- Nightly run [52552891936](https://github.com/moq-dev/moq/actions/runs/52552891936) (`platform / Windows`):
  - `just rs test -p kio -p hang -p moq-tokio -p kuic-sock -p moq-relay` fails compilation under `CARGO_BUILD_WARNINGS=deny` with:
    `warning: unused import: next_update` at `rs/moq-relay/tests/integration/supplied_sockets.rs:9:34` (because the only callers of `next_update` in `supplied_sockets.rs` are `#[cfg(unix)]` / `#[cfg(target_os = "linux")]`).

### Steps

1. **Fix `rs/moq-hls/src/export/text_tests.rs` (`--no-default-features`):**
   - Check how `export::Broadcaster::token()` is gated in `rs/moq-hls/src/export/mod.rs` (e.g., `#[cfg(feature = "server")]` vs `#[cfg(any(test, feature = "server"))]`), and either gate `token()` consistently or gate/adjust the `text_tests.rs` usage so `cargo check --locked -p moq-hls --no-default-features --all-targets` and `cargo test --locked -p moq-hls --no-default-features` both compile cleanly.
2. **Fix `rs/moq-relay/tests/integration/supplied_sockets.rs` (Windows):**
   - Gate `use crate::next_update;` (and audit all imports/helpers in `supplied_sockets.rs`) with the exact `#[cfg(...)]` predicate matching its call sites so non-Unix / Windows targets emit zero unused-import or dead-code warnings under `CARGO_BUILD_WARNINGS=deny`.
3. **Verify:**
   - Run `just rs features crates`, `just rs test -p moq-hls --no-default-features`, `just rs test -p moq-relay --test integration 'test(supplied_sockets)'`, `just check`, and `just ci`.
   - On Windows (or cross-checking all `#[cfg(...)]` blocks in `supplied_sockets.rs`), confirm zero warnings in `moq-relay`'s integration test target.

Public API: none. Wire: none.

## Related

- [#14947](https://github.com/moq-dev/moq/issues/14947) - Nightly `features / Features (crates)` and `platform / Windows` failures
- [Replace TextError variant and string branching in moq-hls text export](/quest/0.23/hls-text-opaque-decode-errors.md) - sibling `moq-hls` text-export cleanup
