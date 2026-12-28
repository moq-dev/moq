# [M] Stateful Monitor watch cursors, atomic Connection::live snapshot, and Connection::redial in moq-tokio

## Goal

Eliminate raw revision-token bugs, racing live-session getters, and downstream manual-redial wrappers on `moq_tokio::Connection` and `Monitor` (while **keeping `Connecting` intact** per [moq-dev/moq#9979](https://github.com/moq-dev/moq/pull/9979)):

1. Replace raw `u64` revision tokens on `Monitor::state_changed(after: u64)` and `Monitor::lifecycle_changed(after: u64)` (where mixing `revision` and `lifecycle_revision` silently stalls or spin-loops) with stateful watch cursor handles (`monitor.watch()` / `monitor.lifecycle()`).
2. Replace `Connection`'s six separate racing `Option` getters (`version()`, `transport()`, `observed_address()`, `peer_identity()`, `draining()`, `consume_broadcast()`) with an atomic `connection.live() -> Option<Live>` snapshot read under one lock.
3. Add `Connection::redial()` in `moq-tokio` (and mirror `redial()` on `@moq/net`'s `Connection`, clarifying its relationship to `retry()`) so callers can trigger an immediate wake/redial on network change or fresh credentials without tearing down and rebuilding `Connection`.

Non-goals: removing `Connecting` (preserving PR [moq-dev/moq#9979](https://github.com/moq-dev/moq/pull/9979)), mirroring Rust-only `Monitor` watch cursors or `Connection::live()` in `js/net` (where `Reload` already exposes reactive `Signal`s), or duplicating [reconnect-mode-enum](/quest/0.23/reconnect-mode-enum.md).

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` API & boundary redesign audit) and graduated 2026-12-28 (maintainer, `0.23` audit & roadmap plan): ✅ commit directly to stateful `Monitor` watch cursors, atomic `Connection::live() -> Option<Live>`, and `Connection::redial()` (mirrored in `js/net`) as a settled `0.23.0` implementation quest rather than a pause-for-verdict spike (rejected: removing `Connecting`; keeping raw `u64` revision tokens and six racing getters).

Steps:

1. **Stateful `Monitor` watch cursors (`rs/moq-tokio/src/connection.rs`)**:
   - Replace `state_changed(after: u64)` / `lifecycle_changed(after: u64)` and public `Observation::{revision, lifecycle_revision}` tokens with stateful cursor handles (`Monitor::watch(&self)` and `Monitor::lifecycle(&self)` exposing `.changed().await` / `.poll_changed(waiter)` alongside `.current()`), matching `Monitor::presence_changed(&mut self)`.
   - Verify no caller can mix full-state vs lifecycle-only cursors or forget to advance a token.
2. **Atomic `Connection::live() -> Option<Live>` (`rs/moq-tokio/src/connection.rs`)**:
   - Group live-session properties (`version`, `transport`, `observed_address`, `peer_identity`, `draining`, `consume_broadcast`, `stats`) onto a `Live` snapshot read under one lock from `Connection::live(&self) -> Option<Live>`, removing the six individually locking `Option` getters on `Connection` (and unifying with `Monitor::snapshot()` where overlapping).
3. **`Connection::redial(&self)` (`rs/moq-tokio/src/connection.rs`, `rs/moq-net/src/reconnect.rs`, `js/net/src/connection/pool.ts`, `js/net/src/connection/reload.ts`)**:
   - Wire a wake/redial signal into the reconnect loop so a caller observing a network change or fresh credential can interrupt backoff (or trigger a replacement handover dial) without dropping `Connection`, preserving `klaw` reconnect invariants.
   - Mirror `redial(): void` on `@moq/net`'s `Connection` (`js/net/src/connection/pool.ts`), delegating to `Reload` to wake backoff, restart an in-flight dial, or call `Reload.handover()` on an established session, clearly documenting its distinction from `retry()` (which is a no-op while connected or dialing) and its effect on sibling handles sharing the pooled connection.
4. **Migrate callers and verify**:
   - Update `moq-relay`, `moq-cli`, `moq-gst`, `moq-ffi`, `libmoq`, `moq-tokio` tests/examples, and `js/net` (`api/index.api.md` + `reload.test.ts`).
   - Mark the PR title with `!`, document every breaking change under `## Impact` for `MIGRATE.md`, and run `just check` and `just test interop --all`.

Public API: breaking in `moq-tokio` (stateful `Monitor` cursors, `Connection::live() -> Option<Live>` replacing six getters) and additive `redial()` across `moq-net`, `moq-tokio`, and `@moq/net` `Connection`. Wire: none.

## Related

- [Replace reconnect::Config.once with an explicit Mode enum](/quest/0.23/reconnect-mode-enum.md) - sibling `0.23` reconnect config cleanup
