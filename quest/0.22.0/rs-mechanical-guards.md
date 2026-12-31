# [S] Convert remaining Rust AGENTS.md prose rules into scan.py ratchets and workspace Clippy guards

## Goal

Enforce five recurring Rust context rules mechanically in `just rs lint` / `just ci` so regressions fail at check time and their corresponding prose lines are deleted from `rs/AGENTS.md`:

1. **`sh/rs/scan.py` `host-time` ratchet (`sh/rs/host-time.allow`)**: ratchet `kio::clock::host_time()` calls across `rs/` (including test files, excluding `rs/kio/src/clock/` where `host_time` is defined and self-tested) so no new wall-clock test escape hatches land without explicit review, and remove `; add no new kio::clock::host_time() calls` from `rs/AGENTS.md`.
2. **`sh/rs/scan.py` `reqwest-client` check**: reject untimed `reqwest::get(`, `reqwest::Client::new()`, and `reqwest::Client::builder()` / `ClientBuilder::new()` lacking `.timeout(` across all non-test Rust code (libraries and binaries; `.connect_timeout(` alone does not bound a stalled response). Fix the two untimed sites inline (`rs/moq-cli/src/auth.rs:462` and `rs/moq-tokio/src/quic/backend.rs:45`) and exempt `rs/moq-auth/src/client.rs:71` with a scoped inline `// scan:allow(reqwest-client): <reason>` comment (its client deliberately omits a client-wide timeout because `connect` runs under its caller's deadline and post-handshake requests are bounded individually), so the allowlist starts empty (zero debt).
3. **`sh/rs/scan.py` binary coverage for `error-branch` and `version-branch`**: extend `error-branch` and `version-branch` from library-only files (`library_files()`) to all non-test Rust sources under `rs/` (including `main.rs` and `bin/`, closing the `rs/moq-cli` gap surfaced in `#15107`).
4. **`sh/rs/scan.py` `pin-in-kio-wait` check**: reject `pin!` inside `kio::wait` / `kio::wait_until` closures in library code, and delete `, never pin! inside kio::wait` from `rs/AGENTS.md`.
5. **Workspace `clippy::undocumented_unsafe_blocks = "warn"` + backlog ratchet**: promote `undocumented_unsafe_blocks = "warn"` (currently only in `rs/kio/Cargo.toml:112`) to root `[workspace.lints.clippy]` and the few crates with explicit `[lints.clippy]` tables (`kixel-net`, `kongest`, `kuic`, `moq-net`). Document any small remaining undocumented `unsafe` blocks in clean crates, and avoid a ~700-block rote-comment sweep by placing a single inner `#![expect(clippy::undocumented_unsafe_blocks, reason = "...")]` on frozen `rs/libmoq` and on the three large legacy-backlog crates (`rs/moq-video`, `rs/moq-audio`, `rs/kuic-sock`), paired with a counted `sh/rs/scan.py` `undocumented-unsafe` ratchet (`sh/rs/undocumented-unsafe.allow`) covering those three active crates so no new undocumented `unsafe` block can land anywhere in the workspace.

Non-goals: burning down pre-existing `host-time.allow`, `error-branch.allow`, or the ~700 legacy undocumented `unsafe` blocks in `moq-video`/`moq-audio`/`kuic-sock` (follow-up burndown under [rs-ratchet-burndown](/quest/0.24/rs-ratchet-burndown/README.md) and [strict-tests](/quest/0.24/strict-tests/README.md)); adding a Nix `$QUEST_DEV_SHELL` wrapper; adding a noisy text-based JS `DOMException` error-name linter.

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan` AGENTS.md/skills/context audit): ✅ prefer mechanical guards in `sh/rs/scan.py` and workspace Clippy over prose in `AGENTS.md` / `rs/AGENTS.md`, deleting each superseded prose rule in the same PR (rejected: leaving these rules as prose only; adding a Nix `$QUEST_DEV_SHELL` wrapper).

Steps:

1. **Extend `sh/rs/scan.py` (`host-time`, `reqwest-client`, `pin-in-kio-wait`, `undocumented-unsafe`, and binary coverage)**:
   - Add a `non_test_files(root, word)` helper beside `library_files(root, word)` in `sh/rs/spawn.py` (or `sh/rs/scan.py`) covering every non-test `rs/**/src/**/*.rs` file (including `main.rs` and `bin/`). Run `error-branch`, `version-branch`, and `reqwest-client` over `non_test_files`.
   - For `reqwest-client`, flag `reqwest::get(`, `reqwest::Client::new()`, and `reqwest::Client::builder()` / `ClientBuilder::new()` chains lacking `.timeout(` unless preceded by `// scan:allow(reqwest-client): <reason>`. Fix `rs/moq-cli/src/auth.rs:462` and `rs/moq-tokio/src/quic/backend.rs:45` (`fetch_fingerprint`) inline with `.connect_timeout(...).timeout(...)` (matching `moq-webrtc` / `moq-relay` internal HTTP timeouts), and mark `rs/moq-auth/src/client.rs:71` with `// scan:allow(reqwest-client): ...` referencing its per-request deadlines.
   - Add `host-time` over all `rs/**/*.rs` excluding `rs/kio/src/clock/` (and `target/`), seeding `sh/rs/host-time.allow` via `python3 sh/rs/scan.py --write` with concise reasons matching existing allowlists.
   - Add `pin-in-kio-wait` over `library_files` catching `pin!` inside `kio::wait` / `kio::wait_until` closures (zero debt expected).
   - Add positive and negative unit tests for each new check in `sh/rs/scan.test.py`.
2. **Promote `clippy::undocumented_unsafe_blocks = "warn"` workspace-wide without a rote-comment sweep**:
   - Add `undocumented_unsafe_blocks = "warn"` to `[workspace.lints.clippy]` in root `Cargo.toml` and mirror it into crates that override `[lints.clippy]` (`rs/kixel-net`, `rs/kongest`, `rs/kuic`, `rs/moq-net`; remove the redundant entry in `rs/kio/Cargo.toml` if inherited or keep aligned).
   - Add an inner `#![expect(clippy::undocumented_unsafe_blocks, reason = "frozen 0.22 crate")]` in `rs/libmoq/src/lib.rs`, and `#![expect(clippy::undocumented_unsafe_blocks, reason = "legacy backlog ratcheted by sh/rs/undocumented-unsafe.allow")]` in `rs/moq-video`, `rs/moq-audio`, and `rs/kuic-sock`, backed by a counted `undocumented-unsafe` ratchet in `sh/rs/scan.py` over those three active crates so new undocumented `unsafe` blocks fail immediately. Document the small number of undocumented blocks in any remaining clean crates so `just rs lint` passes under `-D warnings` (including macOS/Windows cross-lint).
3. **Delete superseded prose & verify**:
   - Remove `; add no new kio::clock::host_time() calls` and `, never pin! inside kio::wait` from `rs/AGENTS.md`.
   - Run `python3 sh/rs/scan.test.py`, `python3 sh/rs/scan.py`, and `just ci`.

Public API: none. Wire: none.

## Related

- [Work down the Rust scan.py ratchet allowlists](/quest/0.24/rs-ratchet-burndown/README.md) - burns down the pre-existing `scan.py` debt lists
- [Strict deterministic tests](/quest/0.24/strict-tests/README.md) - migrates remaining `host_time()` test suites onto simulated time
